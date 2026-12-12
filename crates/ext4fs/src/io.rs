//! Block-level backends: an image file, a raw Windows disk, and (for tests)
//! an in-memory buffer.  Everything above this layer works in bytes and only
//! sees the ext4 superblock's own block size.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Random-access byte storage.  Implementations must be seek-free and safe to
/// call from a single thread that owns the object (libext2fs is serialized by
/// the caller).
pub trait Backend: Send {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize>;
    fn size(&self) -> u64;
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn is_read_only(&self) -> bool;

    /// Hold `blocks` (whole filesystem blocks) instead of writing them to
    /// their home location yet, serving reads of them meanwhile.  Returns
    /// whether the backend took them; the default does not.
    fn defer(&mut self, _blocks: &[(u64, Vec<u8>)]) -> bool {
        false
    }

    /// Write everything held by [`Backend::defer`] to its home location and
    /// flush it.
    fn checkpoint(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Bytes currently held by [`Backend::defer`].
    fn deferred_bytes(&self) -> usize {
        0
    }

    /// Synchronous read that must fill `buf` completely.
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut done = 0;
        while done < buf.len() {
            let n = self.read_at(offset + done as u64, &mut buf[done..])?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short read from backing device",
                ));
            }
            done += n;
        }
        Ok(())
    }

    /// Synchronous write that must consume all of `buf`.
    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        let mut done = 0;
        while done < buf.len() {
            let n = self.write_at(offset + done as u64, &buf[done..])?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short write to backing device",
                ));
            }
            done += n;
        }
        Ok(())
    }
}

/// Largest device write issued by [`BlockWriter`].
///
/// Bigger runs amortise the per-call cost better, but they delay the first
/// byte of the next run; 8 MiB keeps a single `WriteFile` under ~100 ms.
pub const MAX_RUN_BYTES: usize = 8 << 20;

/// Writes whole blocks, merging contiguous runs into one device write.
///
/// A cheap USB stick needs about a millisecond to accept *any* `WriteFile`,
/// whether it carries 4 KiB or 4 MiB, so issuing a block per call caps
/// throughput at a few MB/s.  Measured on the target stick: 8 MiB as 2048
/// separate 4 KiB writes took 2436 ms, while the same 8 MiB in one call took
/// 87 ms.  Merging adjacent blocks is therefore worth ~25x.
pub struct BlockWriter<'a> {
    backend: &'a mut dyn Backend,
    block_size: u64,
    /// Blocks queued for the run that has not been issued yet.
    buf: Vec<u8>,
    /// First block of the queued run, or `None` when the run is empty.
    first: Option<u64>,
}

impl<'a> BlockWriter<'a> {
    pub fn new(backend: &'a mut dyn Backend, block_size: u32) -> Self {
        Self {
            backend,
            block_size: block_size as u64,
            buf: Vec::new(),
            first: None,
        }
    }

    /// Queue `data` for `block`, issuing the previous run if it continues
    /// somewhere else.
    pub fn push(&mut self, block: u64, data: &[u8]) -> io::Result<()> {
        if data.len() as u64 != self.block_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "block writer got a partial block",
            ));
        }
        let continues = match self.first {
            Some(first) => block == first + (self.buf.len() as u64 / self.block_size),
            None => false,
        };
        if !continues || self.buf.len() + data.len() > MAX_RUN_BYTES {
            self.flush()?;
            self.first = Some(block);
        }
        self.buf.extend_from_slice(data);
        Ok(())
    }

    /// Issue the queued run, if any.
    pub fn flush(&mut self) -> io::Result<()> {
        let Some(first) = self.first.take() else {
            return Ok(());
        };
        let result = self
            .backend
            .write_all_at(first * self.block_size, &self.buf);
        self.buf.clear();
        result
    }
}

/// An ext4 image stored in an ordinary file or on a raw block device.
pub struct FileBackend {
    file: File,
    size: u64,
    writable: bool,
    /// Required I/O alignment for raw devices; 0 for ordinary files, where
    /// any offset and length are fine.
    alignment: u64,
}

impl FileBackend {
    pub fn open(path: impl AsRef<Path>, read_only: bool) -> io::Result<Self> {
        let path = path.as_ref();
        match Self::open_path(path, read_only) {
            // A volume GUID path goes through the mount manager, which refuses
            // to open a volume whose filesystem it does not recognize (an ext4
            // volume without a drive letter).  The underlying device object is
            // still accessible, so open that instead.
            Err(e) if e.raw_os_error() == Some(ERROR_UNRECOGNIZED_VOLUME) => {
                let raw = resolve_volume_device(path).ok_or(e)?;
                Self::open_path(Path::new(&raw), read_only)
            }
            other => other,
        }
    }

    fn open_path(path: &Path, read_only: bool) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let (size, alignment) = size_and_alignment(&file)?;
        Ok(Self {
            file,
            size,
            writable: !read_only,
            alignment,
        })
    }
}

const ERROR_UNRECOGNIZED_VOLUME: i32 = 1005;

/// Translate `\\?\Volume{GUID}\` into `\\.\GLOBALROOT\Device\HarddiskVolumeN`.
#[cfg(windows)]
fn resolve_volume_device(path: &Path) -> Option<String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn QueryDosDeviceW(name: *const u16, target: *mut u16, max: u32) -> u32;
    }

    let text = path.to_string_lossy();
    let text = text.trim_end_matches('\\');
    let start = text.find("Volume{")?;
    let guid = &text[start..];
    if !guid.ends_with('}') {
        return None;
    }
    let name: Vec<u16> = guid.encode_utf16().chain(std::iter::once(0)).collect();
    let mut buffer = vec![0u16; 1024];
    let len = unsafe { QueryDosDeviceW(name.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) };
    if len == 0 {
        return None;
    }
    let target = String::from_utf16_lossy(&buffer[..len as usize]);
    let target = target.trim_end_matches('\0');
    Some(format!(r"\\.\GLOBALROOT{target}"))
}

#[cfg(not(windows))]
fn resolve_volume_device(_path: &Path) -> Option<String> {
    None
}

/// Size and I/O alignment of an open file or device.
///
/// `File::metadata()` and `GetFileSizeEx` both fail with
/// `ERROR_INVALID_FUNCTION` on a volume handle (`\\.\X:`), so device handles
/// are measured with `IOCTL_DISK_GET_LENGTH_INFO`.  Raw devices also reject
/// unaligned reads and writes with `ERROR_INVALID_PARAMETER`, hence the
/// alignment.
fn size_and_alignment(file: &File) -> io::Result<(u64, u64)> {
    match file.metadata() {
        Ok(meta) if meta.len() > 0 => Ok((meta.len(), 0)),
        _ => Ok((device_length(file)?, device_alignment(file).unwrap_or(512))),
    }
}

#[cfg(windows)]
fn device_ioctl(file: &File, code: u32, out: &mut [u8]) -> io::Result<()> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            handle: *mut c_void,
            code: u32,
            inbuf: *mut c_void,
            inlen: u32,
            outbuf: *mut c_void,
            outlen: u32,
            ret: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }

    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            std::ptr::null_mut(),
            0,
            out.as_mut_ptr().cast::<c_void>(),
            out.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn device_length(file: &File) -> io::Result<u64> {
    const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;
    let mut length = [0u8; 8];
    device_ioctl(file, IOCTL_DISK_GET_LENGTH_INFO, &mut length)?;
    Ok(u64::from_le_bytes(length))
}

#[cfg(windows)]
fn device_alignment(file: &File) -> Option<u64> {
    const IOCTL_DISK_GET_DRIVE_GEOMETRY: u32 = 0x0007_0000;
    let mut geometry = [0u8; 32];
    device_ioctl(file, IOCTL_DISK_GET_DRIVE_GEOMETRY, &mut geometry).ok()?;
    // DISK_GEOMETRY: Cylinders (i64), MediaType (u32), TracksPerCylinder (u32),
    // SectorsPerTrack (u32), BytesPerSector (u32).
    let bytes = u32::from_le_bytes(geometry[20..24].try_into().ok()?);
    (bytes > 0).then_some(bytes as u64)
}

#[cfg(not(windows))]
fn device_length(file: &File) -> io::Result<u64> {
    Ok(file.metadata()?.len())
}

#[cfg(not(windows))]
fn device_alignment(_file: &File) -> Option<u64> {
    None
}

/// Read exactly `buf.len()` bytes, looping over short transfers.
#[cfg(windows)]
fn read_fully(file: &mut File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        match file.seek_read(&mut buf[done..], offset + done as u64) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short read from backing device",
                ))
            }
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Write all of `buf`, looping over short transfers.
#[cfg(windows)]
fn write_fully(file: &mut File, offset: u64, buf: &[u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        match file.seek_write(&buf[done..], offset + done as u64) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short write to backing device",
                ))
            }
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Byte range covering `offset..offset+len`, expanded to device alignment.
#[cfg(windows)]
fn aligned_range(offset: u64, len: u64, alignment: u64, size: u64) -> (u64, u64) {
    let start = offset - offset % alignment;
    let end = (offset + len).div_ceil(alignment) * alignment;
    let end = end.min(size - size % alignment);
    (start, end.max(start))
}

#[cfg(not(windows))]
fn device_length(file: &File) -> io::Result<u64> {
    Ok(file.metadata()?.len())
}

#[cfg(windows)]
impl Backend for FileBackend {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if self.alignment == 0
            || (offset % self.alignment == 0 && buf.len() as u64 % self.alignment == 0)
        {
            read_fully(&mut self.file, offset, buf)?;
            return Ok(buf.len());
        }
        let (start, end) = aligned_range(offset, buf.len() as u64, self.alignment, self.size);
        if end - start < buf.len() as u64 || offset + buf.len() as u64 > end {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read crosses the end of the device",
            ));
        }
        let mut tmp = vec![0u8; (end - start) as usize];
        read_fully(&mut self.file, start, &mut tmp)?;
        let skip = (offset - start) as usize;
        buf.copy_from_slice(&tmp[skip..skip + buf.len()]);
        Ok(buf.len())
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        if self.alignment == 0
            || (offset % self.alignment == 0 && buf.len() as u64 % self.alignment == 0)
        {
            write_fully(&mut self.file, offset, buf)?;
            return Ok(buf.len());
        }
        let (start, end) = {
            let start = offset - offset % self.alignment;
            let end = (offset + buf.len() as u64).div_ceil(self.alignment) * self.alignment;
            let end = end.min(self.size - self.size % self.alignment);
            (start, end.max(start))
        };
        if end - start < buf.len() as u64 || offset + buf.len() as u64 > end {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "write crosses the end of the device",
            ));
        }
        let mut tmp = vec![0u8; (end - start) as usize];
        read_fully(&mut self.file, start, &mut tmp)?;
        let skip = (offset - start) as usize;
        tmp[skip..skip + buf.len()].copy_from_slice(buf);
        write_fully(&mut self.file, start, &tmp)?;
        Ok(buf.len())
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.sync_all()
    }

    fn is_read_only(&self) -> bool {
        !self.writable
    }
}

#[cfg(not(windows))]
impl Backend for FileBackend {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::unix::fs::FileExt;
        self.file.read_at(buf, offset)
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        use std::os::unix::fs::FileExt;
        self.file.write_at(buf, offset)
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.sync_all()
    }

    fn is_read_only(&self) -> bool {
        !self.writable
    }
}

/// An in-memory image, used by unit tests and by `ext4-winfsp info` on streams.
pub struct MemBackend {
    data: Vec<u8>,
    writable: bool,
}

impl MemBackend {
    pub fn new(data: Vec<u8>) -> Self {
        Self {
            data,
            writable: true,
        }
    }

    pub fn read_only(mut self) -> Self {
        self.writable = false;
        self
    }
}

impl Backend for MemBackend {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let start = offset as usize;
        if start >= self.data.len() {
            return Ok(0);
        }
        let n = buf.len().min(self.data.len() - start);
        buf[..n].copy_from_slice(&self.data[start..start + n]);
        Ok(n)
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        if !self.writable {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "read only"));
        }
        let start = offset as usize;
        if start > self.data.len() {
            self.data.resize(start, 0);
        }
        let end = start + buf.len();
        if end > self.data.len() {
            self.data.resize(end, 0);
        }
        self.data[start..end].copy_from_slice(buf);
        Ok(buf.len())
    }

    fn size(&self) -> u64 {
        self.data.len() as u64
    }

    fn is_read_only(&self) -> bool {
        !self.writable
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A view of a byte range of another backend, used for partitions.
pub struct SliceBackend {
    inner: Box<dyn Backend>,
    offset: u64,
    size: u64,
}

impl SliceBackend {
    pub fn new(inner: Box<dyn Backend>, offset: u64, size: u64) -> Self {
        Self {
            inner,
            offset,
            size,
        }
    }
}

impl Backend for SliceBackend {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.size {
            return Ok(0);
        }
        let n = buf.len().min((self.size - offset) as usize);
        self.inner.read_at(self.offset + offset, &mut buf[..n])
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        if offset >= self.size {
            return Ok(0);
        }
        let n = buf.len().min((self.size - offset) as usize);
        self.inner.write_at(self.offset + offset, &buf[..n])
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }

    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }
}

#[cfg(windows)]
pub use windows_impl::DiskBackend;

#[cfg(windows)]
mod windows_impl {
    use super::Backend;
    use std::fs::OpenOptions;
    use std::io;
    use std::os::windows::fs::FileExt;
    use std::os::windows::io::AsRawHandle;

    // CTL_CODE(FILE_DEVICE_FILE_SYSTEM=9, function, METHOD_BUFFERED=0, FILE_ANY_ACCESS=0)
    const FSCTL_LOCK_VOLUME: u32 = 0x0009_0018;
    const FSCTL_DISMOUNT_VOLUME: u32 = 0x0009_0020;

    /// A raw Windows physical drive or volume device.
    pub struct DiskBackend {
        file: std::fs::File,
        offset: u64,
        length: u64,
        writable: bool,
    }

    impl DiskBackend {
        /// Open `\\.\PhysicalDriveN` (or a volume path), restricted to the
        /// `[offset, offset+length)` byte range.
        pub fn open(
            device: &str,
            offset: u64,
            length: u64,
            writable: bool,
            exclusive: bool,
        ) -> io::Result<Self> {
            let file = OpenOptions::new().read(true).write(writable).open(device)?;
            let mut disk = Self {
                file,
                offset,
                length,
                writable,
            };
            if exclusive {
                disk.lock_volume()?;
            }
            Ok(disk)
        }

        /// Wrap a device handle that was opened elsewhere (for example one a
        /// privileged broker duplicated into this process), restricted to the
        /// `[offset, offset+length)` byte range.
        pub fn from_file(file: std::fs::File, offset: u64, length: u64, writable: bool) -> Self {
            Self {
                file,
                offset,
                length,
                writable,
            }
        }

        /// Size of a device handle that was opened elsewhere.
        pub fn file_length(file: &std::fs::File) -> io::Result<u64> {
            super::device_length(file)
        }

        /// Ask the volume to be dismounted and locked so no other process can
        /// touch it while we have it mounted read/write.
        fn lock_volume(&mut self) -> io::Result<()> {
            use windows_sys::Win32::System::IO::DeviceIoControl;
            let handle = self.file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
            for &code in &[FSCTL_LOCK_VOLUME, FSCTL_DISMOUNT_VOLUME] {
                let mut bytes: u32 = 0;
                // SAFETY: handle is valid for the lifetime of `self.file`;
                // the control codes take no in/out buffers.
                let ok = unsafe {
                    DeviceIoControl(
                        handle,
                        code,
                        std::ptr::null(),
                        0,
                        std::ptr::null_mut(),
                        0,
                        &mut bytes,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        }

        pub fn device_length(device: &str) -> io::Result<u64> {
            // GetFileSizeEx fails with ERROR_INVALID_FUNCTION on a device
            // handle; IOCTL_DISK_GET_LENGTH_INFO needs read access.
            let file = OpenOptions::new().read(true).open(device)?;
            super::device_length(&file)
        }
    }

    impl Backend for DiskBackend {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            if offset >= self.length {
                return Ok(0);
            }
            let n = buf.len().min((self.length - offset) as usize);
            self.file.seek_read(&mut buf[..n], self.offset + offset)
        }

        fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize> {
            if !self.writable {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "read only"));
            }
            if offset >= self.length {
                return Ok(0);
            }
            let n = buf.len().min((self.length - offset) as usize);
            // Raw devices only accept whole-sector writes.  The superblock sits
            // at byte 1024, so a sub-sector write must read the sectors around
            // it, patch them, and write them back.  4 KiB covers both 512 and
            // 4096-byte sectors.
            const ALIGN: u64 = 4096;
            let (abs, len) = (self.offset + offset, n as u64);
            if abs % ALIGN == 0 && len % ALIGN == 0 {
                return self.file.seek_write(&buf[..n], abs);
            }
            let start = abs - abs % ALIGN;
            let end = (abs + len).div_ceil(ALIGN) * ALIGN;
            let device_end = self.offset + self.length;
            if end > device_end - device_end % ALIGN {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "unaligned write reaches the unaligned end of the device",
                ));
            }
            let mut block = vec![0u8; (end - start) as usize];
            let mut got = 0;
            while got < block.len() {
                match self.file.seek_read(&mut block[got..], start + got as u64)? {
                    0 => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "device ended during a read-modify-write",
                        ))
                    }
                    k => got += k,
                }
            }
            let skip = (abs - start) as usize;
            block[skip..skip + n].copy_from_slice(&buf[..n]);
            let mut done = 0;
            while done < block.len() {
                match self.file.seek_write(&block[done..], start + done as u64)? {
                    0 => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                    k => done += k,
                }
            }
            Ok(n)
        }

        fn size(&self) -> u64 {
            self.length
        }

        fn flush(&mut self) -> io::Result<()> {
            self.file.sync_all()
        }

        fn is_read_only(&self) -> bool {
            !self.writable
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn aligned_ranges_cover_the_request() {
        assert_eq!(aligned_range(0, 4096, 512, 1 << 20), (0, 4096));
        // libext2fs patches s_mtime/s_mnt_count with a six-byte write at 1068.
        assert_eq!(aligned_range(1068, 6, 512, 1 << 20), (1024, 1536));
        assert_eq!(aligned_range(4095, 1, 512, 4096), (3584, 4096));
        // The aligned end is clamped to the last whole sector.
        assert_eq!(aligned_range(3000, 1096, 512, 4096), (2560, 4096));
    }

    #[test]
    fn unaligned_io_does_read_modify_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("device.img");
        let data: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();

        let mut backend = FileBackend::open(&path, false).unwrap();
        // Pretend this is a raw device with 512-byte sectors.
        backend.alignment = 512;

        backend.write_at(1068, b"ABCDEF").unwrap();

        let mut patch = [0u8; 6];
        backend.read_at(1068, &mut patch).unwrap();
        assert_eq!(&patch, b"ABCDEF");

        let mut whole = vec![0u8; 4096];
        backend.read_at(0, &mut whole).unwrap();
        assert_eq!(whole[..1024], data[..1024]);
        assert_eq!(&whole[1068..1074], b"ABCDEF");
        assert_eq!(whole[1074..], data[1074..]);
    }
}

/// Counters for what a filesystem asks of its device and what clients ask of
/// the filesystem.  All fields only ever grow; take two snapshots to get a
/// rate.  Used by `ext4-winfsp mount` when `EXT4_WINFSP_STATS` is set.
#[derive(Default)]
pub struct IoStats {
    pub device_reads: std::sync::atomic::AtomicU64,
    pub device_read_bytes: std::sync::atomic::AtomicU64,
    pub device_read_nanos: std::sync::atomic::AtomicU64,
    pub device_writes: std::sync::atomic::AtomicU64,
    pub device_write_bytes: std::sync::atomic::AtomicU64,
    pub device_write_nanos: std::sync::atomic::AtomicU64,
    pub device_flushes: std::sync::atomic::AtomicU64,
    pub device_flush_nanos: std::sync::atomic::AtomicU64,
    /// Read requests that reached the driver (what Windows asked for).
    pub client_reads: std::sync::atomic::AtomicU64,
    pub client_read_bytes: std::sync::atomic::AtomicU64,
    pub opens: std::sync::atomic::AtomicU64,
    pub dir_listings: std::sync::atomic::AtomicU64,
    /// Calls to get_security_by_name, and the time spent inside the handlers.
    pub security_calls: std::sync::atomic::AtomicU64,
    pub security_nanos: std::sync::atomic::AtomicU64,
    pub open_nanos: std::sync::atomic::AtomicU64,
    pub read_nanos: std::sync::atomic::AtomicU64,
    /// Time requests spent waiting for the filesystem lock.
    pub lock_wait_nanos: std::sync::atomic::AtomicU64,
    pub cleanups: std::sync::atomic::AtomicU64,
}

/// A backend that counts its traffic into an [`IoStats`].
pub struct StatsBackend {
    inner: Box<dyn Backend>,
    stats: std::sync::Arc<IoStats>,
}

impl StatsBackend {
    pub fn new(inner: Box<dyn Backend>, stats: std::sync::Arc<IoStats>) -> Self {
        Self { inner, stats }
    }
}

impl Backend for StatsBackend {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        use std::sync::atomic::Ordering::Relaxed;
        let t = std::time::Instant::now();
        let r = self.inner.read_at(offset, buf);
        self.stats.device_reads.fetch_add(1, Relaxed);
        self.stats
            .device_read_bytes
            .fetch_add(buf.len() as u64, Relaxed);
        self.stats
            .device_read_nanos
            .fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
        r
    }
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        use std::sync::atomic::Ordering::Relaxed;
        self.stats.device_writes.fetch_add(1, Relaxed);
        self.stats
            .device_write_bytes
            .fetch_add(buf.len() as u64, Relaxed);
        let t = std::time::Instant::now();
        let r = self.inner.write_at(offset, buf);
        self.stats
            .device_write_nanos
            .fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
        r
    }
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn flush(&mut self) -> io::Result<()> {
        use std::sync::atomic::Ordering::Relaxed;
        let t = std::time::Instant::now();
        let r = self.inner.flush();
        self.stats.device_flushes.fetch_add(1, Relaxed);
        self.stats
            .device_flush_nanos
            .fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
        r
    }
    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }
}

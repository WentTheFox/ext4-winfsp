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

/// An ext4 image stored in an ordinary file.
pub struct FileBackend {
    file: File,
    size: u64,
    writable: bool,
}

impl FileBackend {
    pub fn open(path: impl AsRef<Path>, read_only: bool) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .open(path.as_ref())?;
        let size = file.metadata()?.len();
        Ok(Self {
            file,
            size,
            writable: !read_only,
        })
    }
}

#[cfg(windows)]
impl Backend for FileBackend {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::windows::fs::FileExt;
        self.file.seek_read(buf, offset)
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        use std::os::windows::fs::FileExt;
        self.file.seek_write(buf, offset)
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

/// An in-memory image, used by unit tests and by `ext4win info` on streams.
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
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::GetFileSizeEx;
            use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
            let file = OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .open(device)?;
            let handle = file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
            let mut size: i64 = 0;
            // SAFETY: handle is valid, `size` is a valid out pointer.
            let ok = unsafe { GetFileSizeEx(handle, &mut size) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(size as u64)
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
            self.file.seek_write(&buf[..n], self.offset + offset)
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

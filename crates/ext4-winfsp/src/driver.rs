//! The WinFsp `FileSystemContext` implementation that drives an [`ext4fs::Fs`].

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use ext4fs::{DirEntry, Error as Ext4Error, Fs, Inode};
use widestring::{U16CStr, U16CString};
use winfsp::filesystem::{
    DirBuffer, DirInfo, FileInfo, FileSecurity, FileSystemContext, OpenFileInfo, StreamInfo,
    VolumeInfo, WideNameInfo,
};
use winfsp::FspError;

use crate::acl::{Acl, Ownership};
use crate::map;

const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_DELETE_ON_CLOSE: u32 = 0x0000_1000;

const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034u32 as i32;
const STATUS_OBJECT_NAME_COLLISION: i32 = 0xC000_0035u32 as i32;
const STATUS_DIRECTORY_NOT_EMPTY: i32 = 0xC000_0101u32 as i32;
const STATUS_MEDIA_WRITE_PROTECTED: i32 = 0xC000_00A2u32 as i32;
const STATUS_DISK_FULL: i32 = 0xC000_007Fu32 as i32;
const STATUS_NOT_SUPPORTED: i32 = 0xC000_00BBu32 as i32;
const STATUS_INVALID_PARAMETER: i32 = 0xC000_000Du32 as i32;
const STATUS_BUFFER_TOO_SMALL: i32 = 0xC000_0023u32 as i32;
const STATUS_NOT_A_REPARSE_POINT: i32 = 0xC000_0275u32 as i32;

/// Copy a security descriptor into the buffer WinFsp provides, when it fits.
/// WinFsp compares the size we report with its buffer and reports the
/// overflow itself.
fn copy_descriptor(out: &mut [c_void], sd: &[u8]) {
    if out.len() >= sd.len() {
        // SAFETY: both ranges are at least `sd.len()` bytes and do not overlap.
        unsafe { std::ptr::copy_nonoverlapping(sd.as_ptr(), out.as_mut_ptr().cast(), sd.len()) };
    }
}

fn nt(status: i32) -> FspError {
    FspError::NTSTATUS(status)
}

/// Map an ext4 engine error onto an NTSTATUS.  Kept as a free function because
/// both types are foreign to this crate (the orphan rule forbids a `From`
/// impl).
fn fsp_err(e: Ext4Error) -> FspError {
    match &e {
        Ext4Error::NotFound => nt(STATUS_OBJECT_NAME_NOT_FOUND),
        Ext4Error::Exists => nt(STATUS_OBJECT_NAME_COLLISION),
        Ext4Error::NotEmpty => nt(STATUS_DIRECTORY_NOT_EMPTY),
        Ext4Error::ReadOnly => nt(STATUS_MEDIA_WRITE_PROTECTED),
        Ext4Error::Unsupported(_) | Ext4Error::Unimplemented(_) => nt(STATUS_NOT_SUPPORTED),
        Ext4Error::Invalid(_) => nt(STATUS_INVALID_PARAMETER),
        Ext4Error::DirectoryFull => nt(STATUS_DISK_FULL),
        Ext4Error::Io(io) => {
            if let Some(raw) = io.raw_os_error() {
                FspError::WIN32(raw as u32)
            } else {
                FspError::IO(io.kind())
            }
        }
        Ext4Error::Ext2 { code, .. } => match *code {
            c if c == ext4fs_err(sys::EXT2_ET_FILE_NOT_FOUND) => nt(STATUS_OBJECT_NAME_NOT_FOUND),
            c if c == ext4fs_err(sys::EXT2_ET_DIR_EXISTS) => nt(STATUS_OBJECT_NAME_COLLISION),
            c if c == ext4fs_err(sys::EXT2_ET_RO_FILSYS) => nt(STATUS_MEDIA_WRITE_PROTECTED),
            c if c == ext4fs_err(sys::EXT2_ET_EA_NO_SPACE) => nt(STATUS_DISK_FULL),
            c if c == ext4fs_err(sys::EXT2_ET_BLOCK_ALLOC_FAIL)
                || c == ext4fs_err(sys::EXT2_ET_INODE_ALLOC_FAIL) =>
            {
                nt(STATUS_DISK_FULL)
            }
            _ => nt(0xC000_00E9u32 as i32), // STATUS_UNEXPECTED_IO_ERROR
        },
    }
}

use ext2fs_sys as sys;
use std::sync::MutexGuard;

fn ext4fs_err(v: u32) -> ext2fs_sys::errcode_t {
    v as ext2fs_sys::errcode_t
}

/// A locked `Fs` that converts engine errors to WinFsp errors at the call
/// site, so the trait implementation can use `?` normally.
/// Adds the time since creation to a counter when dropped.
struct Timed<'a> {
    start: std::time::Instant,
    target: Option<&'a std::sync::atomic::AtomicU64>,
}

impl Drop for Timed<'_> {
    fn drop(&mut self) {
        if let Some(t) = self.target {
            t.fetch_add(
                self.start.elapsed().as_nanos() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }
}

struct FsGuard<'a>(MutexGuard<'a, Fs>);

impl<'a> FsGuard<'a> {
    fn new(guard: MutexGuard<'a, Fs>) -> Self {
        Self(guard)
    }

    fn read_inode(&mut self, ino: u32) -> winfsp::Result<Inode> {
        self.0.read_inode(ino).map_err(fsp_err)
    }
    fn write_inode(&mut self, ino: u32, inode: &mut Inode) -> winfsp::Result<()> {
        self.0.write_inode(ino, inode).map_err(fsp_err)
    }
    fn lookup(&mut self, dir: u32, name: &[u8]) -> winfsp::Result<Option<u32>> {
        self.0.lookup(dir, name).map_err(fsp_err)
    }
    fn resolve(&mut self, components: &[&[u8]]) -> winfsp::Result<u32> {
        self.0.resolve(components).map_err(fsp_err)
    }
    fn read_dir(&mut self, dir: u32) -> winfsp::Result<Vec<DirEntry>> {
        self.0.read_dir(dir).map_err(fsp_err)
    }
    fn readlink(&mut self, ino: u32) -> winfsp::Result<Vec<u8>> {
        self.0.readlink(ino).map_err(fsp_err)
    }
    fn open_file(&mut self, ino: u32, write: bool) -> winfsp::Result<ext4fs::Ext2File> {
        self.0.open_file(ino, write).map_err(fsp_err)
    }
    fn create_file(
        &mut self,
        parent: u32,
        name: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> winfsp::Result<u32> {
        self.0
            .create_file(parent, name, mode, uid, gid)
            .map_err(fsp_err)
    }
    fn mkdir(
        &mut self,
        parent: u32,
        name: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> winfsp::Result<u32> {
        self.0
            .mkdir_owned(parent, name, mode, uid, gid)
            .map_err(fsp_err)
    }
    fn symlink(
        &mut self,
        parent: u32,
        name: &[u8],
        target: &[u8],
        uid: u32,
        gid: u32,
    ) -> winfsp::Result<u32> {
        self.0
            .symlink_owned(parent, name, target, uid, gid)
            .map_err(fsp_err)
    }
    fn unlink(&mut self, parent: u32, name: &[u8], ino: u32) -> winfsp::Result<()> {
        self.0.unlink(parent, name, ino).map_err(fsp_err)
    }
    fn rename(
        &mut self,
        old_parent: u32,
        old_name: &[u8],
        new_parent: u32,
        new_name: &[u8],
        replace: bool,
    ) -> winfsp::Result<()> {
        self.0
            .rename(old_parent, old_name, new_parent, new_name, replace)
            .map_err(fsp_err)
    }
    fn truncate(&mut self, ino: u32, size: u64) -> winfsp::Result<()> {
        self.0.truncate(ino, size).map_err(fsp_err)
    }
    fn flush(&mut self) -> winfsp::Result<()> {
        self.0.flush().map_err(fsp_err)
    }
}

impl std::ops::Deref for FsGuard<'_> {
    type Target = Fs;
    fn deref(&self) -> &Fs {
        &self.0
    }
}

impl std::ops::DerefMut for FsGuard<'_> {
    fn deref_mut(&mut self) -> &mut Fs {
        &mut self.0
    }
}

/// An open handle.  WinFsp hands this back on every subsequent operation.
pub struct FileContext {
    ino: u32,
    parent: u32,
    name: Vec<u8>,
    /// The named stream this handle is open on: an ext4 extended attribute
    /// of `ino`.  `None` for the file's own data.
    stream: Option<Vec<u8>>,
    is_dir: bool,
    delete: AtomicBool,
    deleted: AtomicBool,
    dir_buffer: DirBuffer,
}

pub struct Driver {
    /// Where this volume is mounted and what its fstab says is mounted
    /// elsewhere; absolute symlink targets are translated through it.
    links: crate::fstab::LinkMap,
    fs: std::sync::Arc<Mutex<Fs>>,
    hide_dotfiles: bool,
    uid: u32,
    gid: u32,
    read_only: bool,
    stats: Option<std::sync::Arc<ext4fs::IoStats>>,
    /// Present when security descriptors are synthesized from the mode bits.
    acl: Option<Acl>,
    /// Label to present when the filesystem's own ext label is empty (the
    /// GPT partition name): Explorer shows "Local Disk" otherwise.
    volume_label: Option<String>,
}

impl Driver {
    /// Tell the driver where it is mounted, so absolute symlink targets can
    /// be pointed back at this volume.  Only a drive letter (`R:`) names it.
    pub fn set_mount_point(&mut self, mountpoint: &str) {
        let b = mountpoint.as_bytes();
        let is_drive = b.len() >= 2
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && b[2..].iter().all(|&c| c == b'\\' || c == b'/');
        self.links.mount_root =
            is_drive.then(|| format!("{}:", (b[0] as char).to_ascii_uppercase()));
    }

    /// Read `/etc/fstab` from the volume: it says which other filesystems the
    /// Linux system mounted, so links into them can be pointed at the right
    /// Windows drive.  Missing or unreadable is not an error.
    pub fn load_fstab(&mut self) {
        let text = {
            let mut fs = FsGuard::new(self.lock_fs());
            let comps = vec![b"etc".to_vec(), b"fstab".to_vec()];
            let Ok(ino) = self.resolve_components(&mut fs, &comps) else {
                return;
            };
            let Ok(inode) = fs.read_inode(ino) else {
                return;
            };
            let len = inode.size().min(256 << 10) as usize;
            let Ok(mut file) = fs.open_file(ino, false) else {
                return;
            };
            let mut buf = vec![0u8; len];
            match file.read_at(0, &mut buf) {
                Ok(n) => buf.truncate(n),
                Err(_) => return,
            }
            String::from_utf8_lossy(&buf).into_owned()
        };
        let entries = crate::fstab::parse(&text, &crate::winvol::drive_for);
        tracing::debug!("fstab: {} link mapping(s)", entries.len());
        self.links.set_entries(entries);
    }

    /// The first ordinary user's `(uid, gid)` from `/etc/passwd` (uid >=
    /// 1000 with a home under `/home/`), used to map that Linux account to
    /// the Windows user mounting the volume.  Without a mapping their home
    /// directory is owned by a synthetic SID nobody holds, so neither they
    /// nor an elevated process can open it.  Missing/unreadable is None.
    pub fn primary_user_ids(&self) -> Option<(u32, u32)> {
        let text = {
            let mut fs = FsGuard::new(self.lock_fs());
            let comps = vec![b"etc".to_vec(), b"passwd".to_vec()];
            let ino = self.resolve_components(&mut fs, &comps).ok()?;
            let inode = fs.read_inode(ino).ok()?;
            let len = inode.size().min(256 << 10) as usize;
            let mut file = fs.open_file(ino, false).ok()?;
            let mut buf = vec![0u8; len];
            let n = file.read_at(0, &mut buf).ok()?;
            buf.truncate(n);
            String::from_utf8_lossy(&buf).into_owned()
        };
        Self::parse_primary_user_ids(&text)
    }

    fn parse_primary_user_ids(text: &str) -> Option<(u32, u32)> {
        for line in text.lines() {
            let f: Vec<&str> = line.split(':').collect();
            if f.len() < 6 {
                continue;
            }
            let Ok(uid) = f[2].parse::<u32>() else {
                continue;
            };
            let Ok(gid) = f[3].parse::<u32>() else {
                continue;
            };
            if (1000..60000).contains(&uid) && f[5].starts_with("/home/") {
                return Some((uid, gid));
            }
        }
        None
    }

    pub fn new(fs: Fs, hide_dotfiles: bool, uid: u32, gid: u32) -> Self {
        let read_only = fs.is_read_only();
        Self {
            links: Default::default(),
            fs: std::sync::Arc::new(Mutex::new(fs)),
            hide_dotfiles,
            uid,
            gid,
            read_only,
            stats: None,
            acl: None,
            volume_label: None,
        }
    }

    /// Ownership newly created files and directories are given.
    pub fn set_creator_ids(&mut self, uid: u32, gid: u32) {
        self.uid = uid;
        self.gid = gid;
    }

    /// Present `label` as the volume label when the ext label is empty.
    pub fn set_volume_label(&mut self, label: Option<String>) {
        self.volume_label = label.filter(|s| !s.is_empty());
    }

    /// Present ext4 ownership and mode bits as security descriptors, so
    /// Windows enforces them, and turn `SetSecurity` into chmod/chown.
    pub fn with_acl(mut self) -> Self {
        self.acl = Some(Acl::default());
        self
    }

    /// Whether the symlink `ino`, listed in directory `parent`, points at a
    /// directory.  Windows only follows a link to a folder if the link says it
    /// is one (as NTFS directory symlinks do).  The target is walked one name
    /// at a time, following any links met on the way (up to `MAX_LINK_HOPS`,
    /// like Linux's own limit against loops).  A target on a Windows drive is
    /// asked of Windows; one that leads nowhere counts as a file.
    fn link_is_dir(&self, fs: &mut FsGuard<'_>, parent: u32, ino: u32) -> bool {
        const MAX_LINK_HOPS: u32 = 8;
        let mut cur = parent;
        // Names still to walk, last one first.
        let mut pending: Vec<Vec<u8>> = Vec::new();
        let mut link = Some(ino);
        let mut hops = 0;
        loop {
            if let Some(l) = link.take() {
                hops += 1;
                if hops > MAX_LINK_HOPS {
                    return false;
                }
                let Ok(target) = fs.readlink(l) else {
                    return false;
                };
                if target.starts_with(b"/") {
                    match self.links.locate(&target) {
                        crate::fstab::Location::Volume(path) => {
                            cur = 2;
                            pending.extend(path.into_iter().rev());
                        }
                        crate::fstab::Location::Drive(drive, rest) => {
                            let mut path = format!("{drive}\\");
                            let names = rest.iter().chain(pending.iter().rev());
                            for (i, part) in names.enumerate() {
                                if i > 0 {
                                    path.push('\\');
                                }
                                path.push_str(&String::from_utf16_lossy(&map::name_from_ext4(
                                    part,
                                )));
                            }
                            return std::fs::metadata(path).is_ok_and(|m| m.is_dir());
                        }
                    }
                } else {
                    let names = target
                        .split(|&b| b == b'/')
                        .filter(|c| !c.is_empty() && *c != b".")
                        .map(<[u8]>::to_vec);
                    pending.extend(names.rev().collect::<Vec<_>>());
                }
            }
            let Some(step) = pending.pop() else {
                return fs.read_inode(cur).is_ok_and(|i| i.is_dir());
            };
            match fs.lookup(cur, &step) {
                Ok(Some(next)) => match fs.read_inode(next) {
                    Ok(i) if i.is_symlink() => link = Some(next),
                    Ok(_) => cur = next,
                    Err(_) => return false,
                },
                _ => return false,
            }
        }
    }

    /// The Linux link text for a symlink reparse buffer Windows sent.
    fn symlink_target_from(&self, buffer: &[u8]) -> winfsp::Result<Vec<u8>> {
        let tag = buffer
            .get(..4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()));
        if tag != Some(map::IO_REPARSE_TAG_SYMLINK) {
            return Err(nt(STATUS_NOT_SUPPORTED));
        }
        map::ext4_link_target(buffer, &self.links).ok_or_else(|| nt(STATUS_INVALID_PARAMETER))
    }

    /// Flag a link to a directory as a directory link.
    fn mark_dir_link(
        &self,
        fs: &mut FsGuard<'_>,
        parent: u32,
        ino: u32,
        inode: &Inode,
        info: &mut FileInfo,
    ) {
        if inode.is_symlink() && self.link_is_dir(fs, parent, ino) {
            info.file_attributes |= map::FILE_ATTRIBUTE_DIRECTORY;
        }
    }

    /// Describe an open stream: the file's times, the stream's own size.
    fn fill_stream_info(
        &self,
        info: &mut FileInfo,
        inode: &Inode,
        ino: u32,
        name: &[u8],
        len: u64,
    ) {
        map::fill_file_info(info, inode, ino, name, false);
        info.file_attributes = map::FILE_ATTRIBUTE_NORMAL;
        info.file_size = len;
        info.allocation_size = len;
        info.hard_links = 0;
    }

    /// The value of a stream, or `STATUS_OBJECT_NAME_NOT_FOUND`.
    fn stream_value(
        &self,
        fs: &mut FsGuard<'_>,
        ino: u32,
        stream: &[u8],
    ) -> winfsp::Result<Vec<u8>> {
        fs.xattr_get(ino, stream)
            .map_err(fsp_err)?
            .ok_or_else(|| nt(STATUS_OBJECT_NAME_NOT_FOUND))
    }

    /// Open or create `file:stream` (the file is created too if it is missing).
    fn create_stream(
        &self,
        base: &U16CStr,
        stream: Vec<u8>,
        create_options: u32,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<FileContext> {
        let mut fs = FsGuard::new(self.lock_fs());
        let (parent, name) = self.split_parent(&mut fs, base)?;
        let ino = match fs.lookup(parent, &name)? {
            Some(ino) => ino,
            None => fs.create_file(parent, &name, 0o644, self.uid, self.gid)?,
        };
        if fs.xattr_get(ino, &stream).map_err(fsp_err)?.is_some() {
            return Err(nt(STATUS_OBJECT_NAME_COLLISION));
        }
        fs.0.xattr_set(ino, &stream, b"").map_err(fsp_err)?;
        let inode = fs.read_inode(ino)?;
        self.fill_stream_info(file_info.as_mut(), &inode, ino, &name, 0);
        let mut ctx = self.context_for(&mut fs, ino, parent, name)?;
        ctx.stream = Some(stream);
        ctx.is_dir = false;
        if create_options & FILE_DELETE_ON_CLOSE != 0 {
            ctx.delete.store(true, Ordering::SeqCst);
        }
        Ok(ctx)
    }

    /// Replace a stream's value with `value` (at most what an attribute holds).
    fn store_stream(
        &self,
        fs: &mut FsGuard<'_>,
        ino: u32,
        stream: &[u8],
        value: &[u8],
    ) -> winfsp::Result<()> {
        const MAX_STREAM: usize = 64 * 1024;
        if value.len() > MAX_STREAM {
            return Err(nt(STATUS_DISK_FULL));
        }
        fs.0.xattr_set(ino, stream, value).map_err(fsp_err)
    }

    /// The security descriptor of `inode`, if descriptors are enabled.
    fn descriptor_for(&self, inode: &Inode) -> winfsp::Result<Option<std::sync::Arc<Vec<u8>>>> {
        let Some(acl) = &self.acl else {
            return Ok(None);
        };
        let owner = Ownership {
            uid: inode.uid(),
            gid: inode.gid(),
            mode: inode.mode(),
        };
        acl.descriptor(owner).map(Some).map_err(|e| {
            tracing::warn!("security descriptor: {e}");
            nt(STATUS_NOT_SUPPORTED)
        })
    }

    /// The filesystem, for code that works on it outside WinFsp's requests.
    ///
    /// Weak, so that holding it never keeps the filesystem from being closed
    /// when the mount ends.
    pub fn shared_fs(&self) -> std::sync::Weak<Mutex<Fs>> {
        std::sync::Arc::downgrade(&self.fs)
    }

    /// Count client requests into `stats` (see `EXT4_WINFSP_STATS`).
    pub fn with_stats(mut self, stats: std::sync::Arc<ext4fs::IoStats>) -> Self {
        self.stats = Some(stats);
        self
    }

    /// Lock the filesystem, recording how long the lock took to get.
    fn lock_fs(&self) -> MutexGuard<'_, Fs> {
        match &self.stats {
            None => self.fs.lock().unwrap(),
            Some(s) => {
                let t = std::time::Instant::now();
                let g = self.fs.lock().unwrap();
                s.lock_wait_nanos.fetch_add(
                    t.elapsed().as_nanos() as u64,
                    std::sync::atomic::Ordering::Relaxed,
                );
                g
            }
        }
    }

    fn count(&self, f: impl FnOnce(&ext4fs::IoStats)) {
        if let Some(s) = &self.stats {
            f(s);
        }
    }

    fn resolve_components(
        &self,
        fs: &mut FsGuard<'_>,
        components: &[Vec<u8>],
    ) -> winfsp::Result<u32> {
        let refs: Vec<&[u8]> = components.iter().map(|v| v.as_slice()).collect();
        fs.resolve(&refs)
    }

    /// Split `\a\b\c` into the parent inode and the final component.
    fn split_parent(&self, fs: &mut FsGuard<'_>, path: &U16CStr) -> winfsp::Result<(u32, Vec<u8>)> {
        let mut components = map::path_to_components(path);
        if components.is_empty() {
            return Err(nt(STATUS_INVALID_PARAMETER));
        }
        let name = components.pop().unwrap();
        if name.is_empty() || name.len() > 255 {
            return Err(nt(STATUS_INVALID_PARAMETER));
        }
        let parent = self.resolve_components(fs, &components)?;
        Ok((parent, name))
    }

    /// Whether any component of the path, the last one included, is a
    /// symlink.  Looks each one up without following it.
    fn path_has_symlink(&self, fs: &mut FsGuard<'_>, components: &[Vec<u8>]) -> bool {
        let mut cur = 2;
        for component in components {
            match fs.lookup(cur, component) {
                Ok(Some(next)) => {
                    if fs.read_inode(next).is_ok_and(|i| i.is_symlink()) {
                        return true;
                    }
                    cur = next;
                }
                _ => return false,
            }
        }
        false
    }

    fn context_for(
        &self,
        fs: &mut FsGuard<'_>,
        ino: u32,
        parent: u32,
        name: Vec<u8>,
    ) -> winfsp::Result<FileContext> {
        let inode = fs.read_inode(ino)?;
        Ok(FileContext {
            ino,
            parent,
            name,
            stream: None,
            is_dir: inode.is_dir(),
            delete: AtomicBool::new(false),
            deleted: AtomicBool::new(false),
            dir_buffer: DirBuffer::new(),
        })
    }
}

impl FileSystemContext for Driver {
    type FileContext = FileContext;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        security_descriptor: Option<&mut [c_void]>,
        reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> winfsp::Result<FileSecurity> {
        // Windows follows a relative symlink only if the file system rewrites
        // the path: WinFsp walks the path prefixes and asks
        // `get_reparse_point_by_name` about each one.  That costs a lock and a
        // path walk per prefix, on every open, so it is only worth doing for
        // the rare path that actually passes through a symlink.
        let on_a_link = {
            let (base, _) = map::split_stream(file_name);
            let components = map::path_to_components(&base);
            let mut fs = FsGuard::new(self.lock_fs());
            self.path_has_symlink(&mut fs, &components)
        };
        if on_a_link {
            if let Some(security) = reparse_point_resolver(file_name) {
                return Ok(security);
            }
        }
        self.count(|s| {
            s.security_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        let _timed = Timed {
            start: std::time::Instant::now(),
            target: self.stats.as_ref().map(|s| &s.security_nanos),
        };
        let mut fs = FsGuard::new(self.lock_fs());
        let (base, stream) = map::split_stream(file_name);
        let components = map::path_to_components(&base);
        let ino = self.resolve_components(&mut fs, &components)?;
        let name = components.last().cloned().unwrap_or_default();
        let inode: Inode = fs.read_inode(ino)?;
        // WinFsp opens what this reports as existing and creates what it
        // reports as missing, so a stream that is not there has to say so.
        if let Some(stream) = &stream {
            self.stream_value(&mut fs, ino, stream)?;
        }
        // Without descriptors a zero-sized one makes WinFsp skip access
        // checks; with them Windows enforces the ext4 mode bits.
        let descriptor = self.descriptor_for(&inode)?;
        let size = descriptor.as_ref().map_or(0, |d| d.len());
        if let (Some(out), Some(sd)) = (security_descriptor, &descriptor) {
            copy_descriptor(out, sd);
        }
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: size as u64,
            // A stream is a plain file even when it hangs off a directory.
            attributes: if stream.is_some() {
                map::FILE_ATTRIBUTE_NORMAL
            } else {
                let mut attrs = map::attributes_for(&inode, &name, self.hide_dotfiles);
                if inode.is_symlink() {
                    let parent = components
                        .split_last()
                        .map_or(Ok(2), |(_, dir)| self.resolve_components(&mut fs, dir))?;
                    if self.link_is_dir(&mut fs, parent, ino) {
                        attrs |= map::FILE_ATTRIBUTE_DIRECTORY;
                    }
                }
                attrs
            },
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        _create_options: u32,
        _granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        self.count(|s| {
            s.opens.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        let _timed = Timed {
            start: std::time::Instant::now(),
            target: self.stats.as_ref().map(|s| &s.open_nanos),
        };
        let mut fs = FsGuard::new(self.lock_fs());
        let (base, stream) = map::split_stream(file_name);
        let components = map::path_to_components(&base);
        let ino = self.resolve_components(&mut fs, &components)?;
        let name = components.last().cloned().unwrap_or_default();
        let parent = if components.is_empty() {
            ino
        } else {
            self.resolve_components(&mut fs, &components[..components.len() - 1])?
        };
        let inode = fs.read_inode(ino)?;
        if let Some(stream) = stream {
            let value = self.stream_value(&mut fs, ino, &stream)?;
            self.fill_stream_info(file_info.as_mut(), &inode, ino, &name, value.len() as u64);
            let mut ctx = self.context_for(&mut fs, ino, parent, name)?;
            ctx.stream = Some(stream);
            ctx.is_dir = false;
            return Ok(ctx);
        }
        map::fill_file_info(file_info.as_mut(), &inode, ino, &name, self.hide_dotfiles);
        self.mark_dir_link(&mut fs, parent, ino, &inode, file_info.as_mut());
        self.context_for(&mut fs, ino, parent, name)
    }

    fn close(&self, _context: Self::FileContext) {}

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: u32,
        file_attributes: u32,
        _security_descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        extra_buffer: Option<&[u8]>,
        extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        if self.read_only {
            return Err(nt(STATUS_MEDIA_WRITE_PROTECTED));
        }
        let (base, stream) = map::split_stream(file_name);
        if let Some(stream) = stream {
            return self.create_stream(&base, stream, create_options, file_info);
        }
        let mut fs = FsGuard::new(self.lock_fs());
        let (parent, name) = self.split_parent(&mut fs, file_name)?;
        // WinFsp's FSD resolves an existing name with `Open`; `Create` is only
        // sent for a name that does not exist.  Treat a hit here as a lost
        // race rather than guessing an open/overwrite disposition from
        // `create_options` (those bits are CreateOptions flags, not a
        // disposition).
        if fs.lookup(parent, &name)?.is_some() {
            return Err(nt(STATUS_OBJECT_NAME_COLLISION));
        }
        let is_dir = create_options & FILE_DIRECTORY_FILE != 0;

        let ino = if extra_buffer_is_reparse_point {
            let buffer = extra_buffer.ok_or_else(|| nt(STATUS_INVALID_PARAMETER))?;
            let target = self.symlink_target_from(buffer)?;
            fs.symlink(parent, &name, &target, self.uid, self.gid)?
        } else if is_dir {
            fs.mkdir(parent, &name, 0o755, self.uid, self.gid)?
        } else {
            let mode = if file_attributes & map::FILE_ATTRIBUTE_READONLY != 0 {
                0o444
            } else {
                0o644
            };
            fs.create_file(parent, &name, mode, self.uid, self.gid)?
        };

        // Applying READONLY/HIDDEN after creation keeps the mode consistent
        // with what Explorer just asked for (Windows sends it on create).
        if file_attributes & map::FILE_ATTRIBUTE_READONLY != 0 {
            let mut inode = fs.read_inode(ino)?;
            let mode = inode.mode() & !0o222;
            inode.set_mode(mode);
            fs.write_inode(ino, &mut inode)?;
        }

        let inode = fs.read_inode(ino)?;
        map::fill_file_info(file_info.as_mut(), &inode, ino, &name, self.hide_dotfiles);
        let ctx = self.context_for(&mut fs, ino, parent, name)?;
        if create_options & FILE_DELETE_ON_CLOSE != 0 {
            ctx.delete.store(true, Ordering::SeqCst);
        }
        Ok(ctx)
    }

    fn cleanup(&self, context: &Self::FileContext, _file_name: Option<&U16CStr>, flags: u32) {
        self.count(|s| {
            s.cleanups
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        const FSP_CLEANUP_DELETE: u32 = 0x01;
        let delete = flags & FSP_CLEANUP_DELETE != 0 || context.delete.load(Ordering::SeqCst);
        if delete && context.stream.is_some() && !context.deleted.swap(true, Ordering::SeqCst) {
            // Deleting a stream removes its attribute, never the file.
            let mut fs = FsGuard::new(self.lock_fs());
            if let Some(stream) = &context.stream {
                if let Err(e) = fs.0.xattr_remove(context.ino, stream) {
                    tracing::warn!("cleanup: removing a stream failed: {e}");
                }
            }
        } else if delete && !context.deleted.swap(true, Ordering::SeqCst) {
            let mut fs = FsGuard::new(self.lock_fs());
            if let Err(e) = fs.unlink(context.parent, &context.name, context.ino) {
                tracing::warn!(
                    "cleanup: unlink {:?} failed: {e}",
                    String::from_utf8_lossy(&context.name)
                );
            }
        }
        // Commit whatever this handle wrote.  Windows does not send a flush on
        // `close`, and the journal batches writes, so without this a crash (or
        // unplugging the stick) would silently lose recently closed files.
        // `flush_on_close` coalesces commits during a bulk copy.
        if !self.read_only {
            let mut fs = FsGuard::new(self.lock_fs());
            if let Err(e) = fs.flush_on_close() {
                tracing::warn!("cleanup: flush failed: {e}");
            }
        }
    }

    fn flush(
        &self,
        context: Option<&Self::FileContext>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let mut fs = FsGuard::new(self.lock_fs());
        fs.flush()?;
        if let Some(ctx) = context {
            let inode = fs.read_inode(ctx.ino)?;
            map::fill_file_info(file_info, &inode, ctx.ino, &ctx.name, self.hide_dotfiles);
        }
        Ok(())
    }

    fn get_security(
        &self,
        context: &Self::FileContext,
        security_descriptor: Option<&mut [c_void]>,
    ) -> winfsp::Result<u64> {
        let mut fs = FsGuard::new(self.lock_fs());
        let inode = fs.read_inode(context.ino)?;
        let Some(sd) = self.descriptor_for(&inode)? else {
            return Ok(0);
        };
        if let Some(out) = security_descriptor {
            copy_descriptor(out, &sd);
        }
        Ok(sd.len() as u64)
    }

    fn set_security(
        &self,
        context: &Self::FileContext,
        security_information: u32,
        modification_descriptor: winfsp::filesystem::ModificationDescriptor,
    ) -> winfsp::Result<()> {
        let Some(acl) = &self.acl else {
            return Err(nt(STATUS_NOT_SUPPORTED));
        };
        if self.read_only {
            return Err(nt(STATUS_MEDIA_WRITE_PROTECTED));
        }
        let mut fs = FsGuard::new(self.lock_fs());
        let mut inode = fs.read_inode(context.ino)?;
        let current = Ownership {
            uid: inode.uid(),
            gid: inode.gid(),
            mode: inode.mode(),
        };
        let updated = acl
            .apply(
                current,
                security_information,
                modification_descriptor.as_mut_ptr(),
            )
            .map_err(|e| {
                tracing::warn!("set security: {e}");
                nt(STATUS_INVALID_PARAMETER)
            })?;
        if updated != current {
            inode.set_uid(updated.uid);
            inode.set_gid(updated.gid);
            inode.set_mode(updated.mode);
            fs.write_inode(context.ino, &mut inode)?;
        }
        Ok(())
    }

    fn get_file_info(
        &self,
        context: &Self::FileContext,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let mut fs = FsGuard::new(self.lock_fs());
        let inode = fs.read_inode(context.ino)?;
        if let Some(stream) = &context.stream {
            let len = self.stream_value(&mut fs, context.ino, stream)?.len();
            self.fill_stream_info(file_info, &inode, context.ino, &context.name, len as u64);
            return Ok(());
        }
        map::fill_file_info(
            file_info,
            &inode,
            context.ino,
            &context.name,
            self.hide_dotfiles,
        );
        self.mark_dir_link(&mut fs, context.parent, context.ino, &inode, file_info);
        Ok(())
    }

    fn overwrite(
        &self,
        context: &Self::FileContext,
        file_attributes: u32,
        _replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        if self.read_only {
            return Err(nt(STATUS_MEDIA_WRITE_PROTECTED));
        }
        let mut fs = FsGuard::new(self.lock_fs());
        if let Some(stream) = &context.stream {
            self.store_stream(&mut fs, context.ino, stream, b"")?;
            let inode = fs.read_inode(context.ino)?;
            self.fill_stream_info(file_info, &inode, context.ino, &context.name, 0);
            return Ok(());
        }
        fs.truncate(context.ino, 0)?;
        let mut inode = fs.read_inode(context.ino)?;
        // `0xFFFF_FFFF` (INVALID_FILE_ATTRIBUTES) means "do not change them".
        if file_attributes != u32::MAX {
            let mode = map::mode_with_readonly(
                inode.mode(),
                file_attributes & map::FILE_ATTRIBUTE_READONLY != 0,
            );
            inode.set_mode(mode);
            fs.write_inode(context.ino, &mut inode)?;
        }
        let inode = fs.read_inode(context.ino)?;
        map::fill_file_info(
            file_info,
            &inode,
            context.ino,
            &context.name,
            self.hide_dotfiles,
        );
        Ok(())
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        _pattern: Option<&U16CStr>,
        marker: winfsp::filesystem::DirMarker,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        let mut fs = FsGuard::new(self.lock_fs());
        if marker.is_none() {
            self.count(|s| {
                s.dir_listings
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            });
            let entries: Vec<DirEntry> = fs.read_dir(context.ino)?;
            let lock = context.dir_buffer.acquire(true, None)?;
            for entry in entries {
                let inode = match fs.read_inode(entry.ino) {
                    Ok(i) => i,
                    Err(_) => continue,
                };
                let mut info: DirInfo = DirInfo::new();
                map::fill_file_info(
                    info.file_info_mut(),
                    &inode,
                    entry.ino,
                    &entry.name,
                    self.hide_dotfiles,
                );
                self.mark_dir_link(
                    &mut fs,
                    context.ino,
                    entry.ino,
                    &inode,
                    info.file_info_mut(),
                );
                let wide = U16CString::from_vec(map::name_from_ext4(&entry.name))
                    .map_err(|_| nt(STATUS_INVALID_PARAMETER))?;
                WideNameInfo::set_name_cstr(&mut info, &wide)?;
                if let Err(e) = lock.write(&mut info) {
                    tracing::warn!("read_directory: buffer write failed: {e:?}");
                    break;
                }
            }
        }
        Ok(context.dir_buffer.read(marker, buffer))
    }

    /// WinFsp's contract: `file_name` is the *current* name and `new_file_name`
    /// is the new one (see FSP_FILE_SYSTEM_INTERFACE::Rename).
    fn rename(
        &self,
        context: &Self::FileContext,
        file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> winfsp::Result<()> {
        if self.read_only {
            return Err(nt(STATUS_MEDIA_WRITE_PROTECTED));
        }
        if context.stream.is_some() {
            return Err(nt(STATUS_NOT_SUPPORTED));
        }
        let mut fs = FsGuard::new(self.lock_fs());
        let (old_parent, old_name) = self.split_parent(&mut fs, file_name)?;
        let (new_parent, new_name) = self.split_parent(&mut fs, new_file_name)?;
        fs.rename(
            old_parent,
            &old_name,
            new_parent,
            &new_name,
            replace_if_exists,
        )?;
        Ok(())
    }

    fn set_basic_info(
        &self,
        context: &Self::FileContext,
        file_attributes: u32,
        creation_time: u64,
        last_access_time: u64,
        last_write_time: u64,
        last_change_time: u64,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        if self.read_only {
            return Err(nt(STATUS_MEDIA_WRITE_PROTECTED));
        }
        let mut fs = FsGuard::new(self.lock_fs());
        let mut inode = fs.read_inode(context.ino)?;
        // WinFsp sends `0xFFFF_FFFF` (INVALID_FILE_ATTRIBUTES) when the
        // attributes are untouched, and 0 for "no attributes" (FILE_ATTRIBUTE_NORMAL
        // is normalised away).  Both used to be mishandled: 0 skipped the update
        // so a read-only file stayed read-only, and 0xFFFF_FFFF looked like a
        // full mask including READONLY, which turned every `Copy-Item`
        // destination read-only.
        if file_attributes != u32::MAX {
            let mode = map::mode_with_readonly(
                inode.mode(),
                file_attributes & map::FILE_ATTRIBUTE_READONLY != 0,
            );
            inode.set_mode(mode);
        }
        // `0xFFFF_FFFF` (INVALID_FILE_ATTRIBUTES) means "do not change them";
        // WinFsp passes it for every SetBasicInformation call that only updates
        // timestamps.  Treating it as a real mask used to strip the write bits,
        // which made every `Copy-Item` destination read-only.
        if file_attributes != 0 && file_attributes != u32::MAX {
            let mode = map::mode_with_readonly(
                inode.mode(),
                file_attributes & map::FILE_ATTRIBUTE_READONLY != 0,
            );
            inode.set_mode(mode);
        }
        if last_access_time != 0 {
            inode.set_atime(map::filetime_to_timestamp(last_access_time));
        }
        if last_write_time != 0 {
            inode.set_mtime(map::filetime_to_timestamp(last_write_time));
        }
        if last_change_time != 0 {
            inode.set_ctime(map::filetime_to_timestamp(last_change_time));
        }
        if creation_time != 0 {
            inode.set_crtime(map::filetime_to_timestamp(creation_time));
        }
        fs.write_inode(context.ino, &mut inode)?;
        let inode = fs.read_inode(context.ino)?;
        map::fill_file_info(
            file_info,
            &inode,
            context.ino,
            &context.name,
            self.hide_dotfiles,
        );
        Ok(())
    }

    fn set_delete(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        delete_file: bool,
    ) -> winfsp::Result<()> {
        if delete_file && self.read_only {
            return Err(nt(STATUS_MEDIA_WRITE_PROTECTED));
        }
        if delete_file && context.is_dir {
            let mut fs = FsGuard::new(self.lock_fs());
            let children = fs.read_dir(context.ino)?;
            if !children.is_empty() {
                return Err(nt(STATUS_DIRECTORY_NOT_EMPTY));
            }
        }
        context.delete.store(delete_file, Ordering::SeqCst);
        Ok(())
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        if self.read_only {
            return Err(nt(STATUS_MEDIA_WRITE_PROTECTED));
        }
        let mut fs = FsGuard::new(self.lock_fs());
        if let Some(stream) = &context.stream {
            let mut value = self.stream_value(&mut fs, context.ino, stream)?;
            if !set_allocation_size || (new_size as usize) < value.len() {
                value.resize(new_size as usize, 0);
                self.store_stream(&mut fs, context.ino, stream, &value)?;
            }
            let inode = fs.read_inode(context.ino)?;
            self.fill_stream_info(
                file_info,
                &inode,
                context.ino,
                &context.name,
                value.len() as u64,
            );
            return Ok(());
        }
        // An allocation size is only a reservation: it may shrink the file
        // but must never grow it (Windows rounds it up to the cluster size,
        // which would otherwise inflate the file to a block multiple).
        let resize = if set_allocation_size {
            new_size < fs.read_inode(context.ino)?.size()
        } else {
            true
        };
        if resize {
            fs.truncate(context.ino, new_size)?;
        }
        let inode = fs.read_inode(context.ino)?;
        map::fill_file_info(
            file_info,
            &inode,
            context.ino,
            &context.name,
            self.hide_dotfiles,
        );
        Ok(())
    }

    fn read(
        &self,
        context: &Self::FileContext,
        buffer: &mut [u8],
        offset: u64,
    ) -> winfsp::Result<u32> {
        self.count(|s| {
            use std::sync::atomic::Ordering::Relaxed;
            s.client_reads.fetch_add(1, Relaxed);
            s.client_read_bytes.fetch_add(buffer.len() as u64, Relaxed);
        });
        let _timed = Timed {
            start: std::time::Instant::now(),
            target: self.stats.as_ref().map(|s| &s.read_nanos),
        };
        let mut fs = FsGuard::new(self.lock_fs());
        if let Some(stream) = &context.stream {
            let value = self.stream_value(&mut fs, context.ino, stream)?;
            let start = (offset as usize).min(value.len());
            let n = buffer.len().min(value.len() - start);
            buffer[..n].copy_from_slice(&value[start..start + n]);
            return Ok(n as u32);
        }
        let mut fs = fs;
        let mut file = fs.open_file(context.ino, false)?;
        let n = file.read_at(offset, buffer).map_err(fsp_err)?;
        Ok(n as u32)
    }

    fn write(
        &self,
        context: &Self::FileContext,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        _constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<u32> {
        if self.read_only {
            return Err(nt(STATUS_MEDIA_WRITE_PROTECTED));
        }
        let mut fs = FsGuard::new(self.lock_fs());
        if let Some(stream) = &context.stream {
            let mut value = self.stream_value(&mut fs, context.ino, stream)?;
            let at = if write_to_eof {
                value.len()
            } else {
                offset as usize
            };
            if at + buffer.len() > value.len() {
                value.resize(at + buffer.len(), 0);
            }
            value[at..at + buffer.len()].copy_from_slice(buffer);
            self.store_stream(&mut fs, context.ino, stream, &value)?;
            let inode = fs.read_inode(context.ino)?;
            self.fill_stream_info(
                file_info,
                &inode,
                context.ino,
                &context.name,
                value.len() as u64,
            );
            return Ok(buffer.len() as u32);
        }
        let offset = if write_to_eof {
            fs.read_inode(context.ino)?.size()
        } else {
            offset
        };
        let mut file = fs.open_file(context.ino, true)?;
        let n = file.write_at(offset, buffer).map_err(fsp_err)?;
        drop(file);
        let inode = fs.read_inode(context.ino)?;
        map::fill_file_info(
            file_info,
            &inode,
            context.ino,
            &context.name,
            self.hide_dotfiles,
        );
        Ok(n as u32)
    }

    fn get_stream_info(
        &self,
        context: &Self::FileContext,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        let mut fs = FsGuard::new(self.lock_fs());
        let inode = fs.read_inode(context.ino)?;
        let mut cursor = 0u32;
        let mut info: StreamInfo = StreamInfo::new();
        if !inode.is_dir() {
            // The file's own data comes first, as on NTFS.
            let name: Vec<u16> = Vec::new();
            WideNameInfo::set_name_raw(&mut info, name.as_slice())?;
            info.stream_size = inode.size();
            info.stream_alloc_size = inode.blocks() * 512;
            if !info.append_to_buffer(buffer, &mut cursor) {
                return Ok(cursor);
            }
        }
        for (name, len) in fs.xattr_list(context.ino).map_err(fsp_err)? {
            info.reset();
            WideNameInfo::set_name_raw(&mut info, map::stream_display_name(&name).as_slice())?;
            info.stream_size = len as u64;
            info.stream_alloc_size = len as u64;
            if !info.append_to_buffer(buffer, &mut cursor) {
                return Ok(cursor);
            }
        }
        <StreamInfo as WideNameInfo>::finalize_buffer(buffer, &mut cursor);
        Ok(cursor)
    }

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> winfsp::Result<()> {
        let fs = FsGuard::new(self.lock_fs());
        let (blocks, free, inodes, free_inodes) = fs.statfs();
        let _ = (inodes, free_inodes);
        let bs = fs.block_size() as u64;
        out_volume_info.total_size = blocks.saturating_mul(bs);
        out_volume_info.free_size = free.saturating_mul(bs);
        let label = self
            .volume_label
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&fs.superblock().volume_name);
        out_volume_info.set_volume_label(label);
        Ok(())
    }

    fn get_reparse_point_by_name(
        &self,
        file_name: &U16CStr,
        _is_directory: bool,
        buffer: &mut [u8],
    ) -> winfsp::Result<u64> {
        let mut fs = FsGuard::new(self.lock_fs());
        let components = map::path_to_components(file_name);
        let ino = self.resolve_components(&mut fs, &components)?;
        // WinFsp asks about every prefix of a path, nearly all of them plain
        // files and directories.
        if !fs.read_inode(ino)?.is_symlink() {
            return Err(nt(STATUS_NOT_A_REPARSE_POINT));
        }
        let target = fs.readlink(ino)?;
        let data = map::symlink_reparse_buffer(&target, &self.links);
        if buffer.len() < data.len() {
            return Err(nt(STATUS_BUFFER_TOO_SMALL));
        }
        buffer[..data.len()].copy_from_slice(&data);
        Ok(data.len() as u64)
    }

    fn get_reparse_point(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        buffer: &mut [u8],
    ) -> winfsp::Result<u64> {
        let mut fs = FsGuard::new(self.lock_fs());
        let target = fs.readlink(context.ino)?;
        let data = map::symlink_reparse_buffer(&target, &self.links);
        if buffer.len() < data.len() {
            return Err(nt(STATUS_BUFFER_TOO_SMALL));
        }
        buffer[..data.len()].copy_from_slice(&data);
        Ok(data.len() as u64)
    }

    fn set_reparse_point(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        buffer: &[u8],
    ) -> winfsp::Result<()> {
        if self.read_only {
            return Err(nt(STATUS_MEDIA_WRITE_PROTECTED));
        }
        let target = self.symlink_target_from(buffer)?;
        let mut fs = FsGuard::new(self.lock_fs());
        // Replace the placeholder regular file with a symlink.
        let _ = fs.unlink(context.parent, &context.name, context.ino);
        fs.symlink(context.parent, &context.name, &target, self.uid, self.gid)?;
        Ok(())
    }

    fn delete_reparse_point(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        _buffer: &[u8],
    ) -> winfsp::Result<()> {
        if self.read_only {
            return Err(nt(STATUS_MEDIA_WRITE_PROTECTED));
        }
        let mut fs = FsGuard::new(self.lock_fs());
        fs.unlink(context.parent, &context.name, context.ino)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn image() -> Option<PathBuf> {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("tests")
            .join("images")
            .join("generated")
            .join("default.img");
        p.exists().then_some(p)
    }

    fn driver_on_copy() -> Option<(tempfile::TempDir, Driver)> {
        let src = image()?;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("driver.img");
        std::fs::copy(&src, &path).unwrap();
        let backend = ext4fs::FileBackend::open(&path, false).unwrap();
        let fs = Fs::open(
            Box::new(backend),
            ext4fs::MountOptions {
                read_only: false,
                force: false,
            },
        )
        .unwrap();
        Some((dir, Driver::new(fs, false, 0, 0)))
    }

    fn create(
        driver: &Driver,
        path: &str,
        options: u32,
        attributes: u32,
    ) -> winfsp::Result<FileContext> {
        let name = U16CString::from_str(path).unwrap();
        // OpenFileInfo has no public constructor; the driver only writes the
        // embedded FileInfo and a null normalized name is valid.
        let mut info: OpenFileInfo = unsafe { std::mem::zeroed() };
        driver.create(
            &name, options, 0, attributes, None, 0, None, false, &mut info,
        )
    }

    #[test]
    fn create_directory_at_root() {
        let Some((_dir, driver)) = driver_on_copy() else {
            return;
        };
        create(&driver, "\\ext4-winfsp-test", FILE_DIRECTORY_FILE, 0)
            .expect("create directory at root");
    }

    #[test]
    fn primary_user_parsing() {
        let passwd = "root:x:0:0::/root:/bin/bash\n\
                      systemd:x:979:979::/var/lib/systemd:/usr/sbin/nologin\n\
                      went:x:1000:1000:WentTheFox:/home/went:/bin/fish\n\
                      other:x:1001:1001::/home/other:/bin/bash\n";
        assert_eq!(Driver::parse_primary_user_ids(passwd), Some((1000, 1000)));
        assert_eq!(
            Driver::parse_primary_user_ids("root:x:0:0::/root:/bin/sh\n"),
            None
        );
        assert_eq!(Driver::parse_primary_user_ids(""), None);
    }

    #[test]
    fn create_file_at_root() {
        let Some((_dir, driver)) = driver_on_copy() else {
            return;
        };
        create(&driver, "\\hello.txt", 0, 0).expect("create file at root");
    }
}

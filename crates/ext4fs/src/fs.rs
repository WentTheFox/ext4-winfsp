//! The safe wrapper around an open libext2fs filesystem.
//!
//! One `Fs` owns one `ext2_filsys`.  libext2fs is not thread-safe, so callers
//! must serialize access (the driver wraps this in a `Mutex`).  Every method
//! takes `&mut self` for that reason.

use std::ffi::{c_char, c_int, c_void, CString};
use std::ptr;

use ext2fs_sys as sys;

use crate::error::{check, Error, Result};
use crate::inode::{Inode, Timestamp};
use crate::io::Backend;
use crate::iomanager;
use crate::superblock::{
    self, Superblock, EXT2_VALID_FS, INCOMPAT_CASEFOLD, INCOMPAT_ENCRYPT, INCOMPAT_JOURNAL_DEV,
    RO_COMPAT_VERITY,
};

/// How a filesystem should be opened.
#[derive(Debug, Clone, Copy, Default)]
pub struct MountOptions {
    /// Ask for read/write.  The final mode may still fall back to read-only;
    /// see [`Fs::decision`].
    pub read_only: bool,
    /// Open even if the superblock magic / checksums look wrong.  Requires
    /// `read_only` unless the caller really knows what it is doing.
    pub force: bool,
}

/// The result of the mount-time safety check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountDecision {
    ReadWrite,
    ReadOnly(String),
    Refuse(String),
}

impl MountDecision {
    pub fn is_rw(&self) -> bool {
        matches!(self, MountDecision::ReadWrite)
    }
}

/// A directory entry returned by [`Fs::read_dir`].
#[derive(Debug, Clone)]
pub struct DirEntry {
    pub ino: u32,
    pub name: Vec<u8>,
    pub file_type: u8,
}

/// One open filesystem.
pub struct Fs {
    raw: sys::ext2_filsys,
    read_only: bool,
    inode_size: u32,
    blocksize: u32,
    superblock: Superblock,
    decision: MountDecision,
    backend_size: u64,
    /// Set when the superblock was marked dirty by this mount.
    marked_dirty: bool,
}

// SAFETY: libext2fs is not thread-safe.  `Fs` is only ever accessed through
// the single mutex the driver holds; nothing here hands the raw pointer to
// another thread on its own.
unsafe impl Send for Fs {}

impl Fs {
    /// Apply the mount-time safety policy without opening the filesystem.
    pub fn decide(sb: &Superblock, want_rw: bool) -> MountDecision {
        let unknown_incompat = sb.feature_incompat & !sys::EXT2_LIB_FEATURE_INCOMPAT_SUPP;
        if unknown_incompat != 0 {
            return MountDecision::Refuse(format!(
                "filesystem has unknown incompat features 0x{unknown_incompat:x}; \
                 refusing to mount"
            ));
        }
        if sb.feature_incompat & INCOMPAT_JOURNAL_DEV != 0 {
            return MountDecision::Refuse(
                "this is an external journal device, not a filesystem".into(),
            );
        }
        if !want_rw {
            return MountDecision::ReadOnly("mounted read-only".into());
        }
        if sb.feature_incompat & INCOMPAT_ENCRYPT != 0 {
            return MountDecision::ReadOnly(
                "encrypted files are not decrypted by this driver".into(),
            );
        }
        if sb.feature_incompat & INCOMPAT_CASEFOLD != 0 {
            return MountDecision::ReadOnly(
                "casefolded directories lookups are not supported".into(),
            );
        }
        if sb.feature_ro_compat & RO_COMPAT_VERITY != 0 {
            return MountDecision::ReadOnly("fs-verity files are not supported".into());
        }
        let unknown_ro = sb.feature_ro_compat & !sys::EXT2_LIB_FEATURE_RO_COMPAT_SUPP;
        if unknown_ro != 0 {
            return MountDecision::ReadOnly(format!(
                "filesystem has ro_compat features 0x{unknown_ro:x} this driver cannot write \
                 safely; mounting read-only"
            ));
        }
        if sb.needs_recovery() {
            return MountDecision::Refuse(
                "the journal needs recovery (unclean shutdown); run e2fsck on it first \
                 (e.g. `wsl e2fsck -fy <image>`)"
                    .into(),
            );
        }
        if !sb.is_clean() {
            return MountDecision::Refuse(
                "the filesystem was not cleanly unmounted (superblock marked in use); \
                 run e2fsck on it first"
                    .into(),
            );
        }
        MountDecision::ReadWrite
    }

    /// Open a filesystem on `backend`.
    pub fn open(backend: Box<dyn Backend>, opts: MountOptions) -> Result<Self> {
        let backend_size = backend.size();
        // Peek at the superblock ourselves so the refusal messages are useful
        // and so `info` has data even if libext2fs refuses the mount.
        let mut probe = ProbeBackend(backend);
        let sb = superblock::read_superblock(&mut probe)?;
        let decision = Self::decide(&sb, !opts.read_only);
        if let MountDecision::Refuse(_) = &decision {
            return Err(Error::Unsupported(
                if let MountDecision::Refuse(msg) = decision {
                    msg
                } else {
                    unreachable!()
                },
            ));
        }
        let read_only = !matches!(decision, MountDecision::ReadWrite);

        let (id, name) = iomanager::register(probe.0);
        let cname = CString::new(name.clone()).map_err(|_| Error::Invalid("device name".into()))?;

        let mut flags = sys::EXT2_FLAG_64BITS as c_int;
        if !read_only {
            flags |= sys::EXT2_FLAG_RW as c_int;
        }
        if opts.force {
            flags |= sys::EXT2_FLAG_FORCE as c_int;
        }

        let mut raw: sys::ext2_filsys = ptr::null_mut();
        // SAFETY: cname is a valid NUL-terminated string, manager() returns a
        // static vtable, and raw is a valid out pointer.
        let ec = unsafe {
            sys::ext2fs_open2(
                cname.as_ptr(),
                ptr::null(),
                flags,
                0,
                0,
                iomanager::manager(),
                &mut raw,
            )
        };
        if ec != 0 {
            iomanager::unregister(id);
            return Err(Error::from_errcode(ec));
        }

        let blocksize = unsafe { iomanager::block_size(raw) };
        let inode_size = unsafe { (*raw).super_.as_ref().map(|s| s.s_inode_size as u32) }
            .unwrap_or(128)
            .max(128);

        let mut fs = Fs {
            raw,
            read_only,
            inode_size,
            blocksize,
            superblock: sb,
            decision,
            backend_size,
            marked_dirty: false,
        };

        if !read_only {
            check(unsafe { sys::ext2fs_read_bitmaps(raw) })?;
            fs.mark_mounted();
        }
        Ok(fs)
    }

    /// Mark the filesystem in use: clear `EXT2_VALID_FS`, bump the mount
    /// count and write the superblock immediately.  If the process dies, the
    /// next mount on any OS sees an unclean filesystem.
    fn mark_mounted(&mut self) {
        let now = Timestamp::now();
        unsafe {
            let sb = (*self.raw).super_;
            if sb.is_null() {
                return;
            }
            (*sb).s_state &= !EXT2_VALID_FS;
            (*sb).s_mnt_count = (*sb).s_mnt_count.saturating_add(1);
            (*sb).s_mtime = now.secs as u32;
            self.mark_super_dirty();
        }
        if let Err(e) = check(unsafe { sys::ext2fs_flush(self.raw) }) {
            tracing::warn!("failed to mark the filesystem dirty: {e}");
        }
        self.marked_dirty = true;
    }

    /// Flush dirty metadata to the backing device.
    pub fn flush(&mut self) -> Result<()> {
        check(unsafe { sys::ext2fs_flush(self.raw) })
    }

    /// Equivalent of the `ext2fs_mark_super_dirty()` inline helper, which
    /// bindgen cannot see.
    fn mark_super_dirty(&mut self) {
        unsafe {
            (*self.raw).flags |= (sys::EXT2_FLAG_DIRTY | sys::EXT2_FLAG_CHANGED) as c_int;
        }
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn superblock(&self) -> &Superblock {
        &self.superblock
    }

    pub fn decision(&self) -> &MountDecision {
        &self.decision
    }

    pub fn block_size(&self) -> u32 {
        self.blocksize
    }

    pub fn inode_size(&self) -> u32 {
        self.inode_size
    }

    pub fn backend_size(&self) -> u64 {
        self.backend_size
    }

    /// Total and free space/inodes, in filesystem units.
    pub fn statfs(&self) -> (u64, u64, u64, u64) {
        let sb = unsafe { (*self.raw).super_ };
        unsafe {
            (
                superblock_blocks(sb),
                superblock_free_blocks(sb),
                (*sb).s_inodes_count as u64,
                superblock_free_inodes(sb),
            )
        }
    }

    fn has_feature_incompat(&self, bit: u32) -> bool {
        self.superblock.feature_incompat & bit != 0
    }

    fn has_extents(&self) -> bool {
        self.has_feature_incompat(superblock::INCOMPAT_EXTENTS)
    }

    // ---- inodes ------------------------------------------------------------

    pub fn read_inode(&mut self, ino: u32) -> Result<Inode> {
        let mut inode = Inode::zeroed(self.inode_size as usize);
        let ec = unsafe {
            sys::ext2fs_read_inode_full(self.raw, ino, inode.as_ptr(), self.inode_size as c_int)
        };
        check(ec)?;
        Ok(inode)
    }

    pub fn write_inode(&mut self, ino: u32, inode: &mut Inode) -> Result<()> {
        let ec = unsafe {
            sys::ext2fs_write_inode_full(self.raw, ino, inode.as_ptr(), self.inode_size as c_int)
        };
        check(ec)
    }

    // ---- names -------------------------------------------------------------

    /// Look up one name in `dir`.  Returns `None` if it does not exist.
    pub fn lookup(&mut self, dir: u32, name: &[u8]) -> Result<Option<u32>> {
        if name.is_empty() || name.len() > 255 || name.contains(&0) {
            return Err(Error::Invalid("bad name".into()));
        }
        let mut buf = vec![0u8; self.blocksize as usize];
        let mut ino: u32 = 0;
        let ec = unsafe {
            sys::ext2fs_lookup(
                self.raw,
                dir,
                name.as_ptr().cast(),
                name.len() as c_int,
                buf.as_mut_ptr().cast(),
                &mut ino,
            )
        };
        if ec == sys::EXT2_ET_FILE_NOT_FOUND as crate::error::Errcode {
            Ok(None)
        } else {
            check(ec)?;
            Ok(Some(ino))
        }
    }

    /// Walk an absolute path (components without separators) from the root.
    pub fn resolve(&mut self, components: &[&[u8]]) -> Result<u32> {
        let mut ino = sys::EXT2_ROOT_INO;
        for comp in components {
            ino = self.lookup(ino, comp)?.ok_or(Error::NotFound)?;
        }
        Ok(ino)
    }

    pub fn read_dir(&mut self, dir: u32) -> Result<Vec<DirEntry>> {
        let mut entries: Vec<DirEntry> = Vec::new();
        let mut buf = vec![0u8; self.blocksize as usize];
        let ec = unsafe {
            sys::ext2fs_dir_iterate2(
                self.raw,
                dir,
                0,
                buf.as_mut_ptr().cast(),
                Some(collect_dir_entry),
                (&mut entries as *mut Vec<DirEntry>).cast(),
            )
        };
        check(ec)?;
        entries.retain(|e| {
            let n = e.name.as_slice();
            !(n == b"." || n == b"..")
        });
        Ok(entries)
    }

    /// Read a symlink's target.
    pub fn readlink(&mut self, ino: u32) -> Result<Vec<u8>> {
        let inode = self.read_inode(ino)?;
        if !inode.is_symlink() {
            return Err(Error::Invalid("not a symlink".into()));
        }
        if let Some(target) = inode.fast_symlink_target() {
            return Ok(target);
        }
        let size = inode.size();
        let mut out = vec![0u8; size.min(1 << 20) as usize];
        let mut file = self.open_file(ino, false)?;
        file.read_at(0, &mut out)?;
        Ok(out)
    }

    // ---- files -------------------------------------------------------------

    /// Open a file handle for reading and/or writing.
    pub fn open_file(&mut self, ino: u32, write: bool) -> Result<Ext2File> {
        let flags = if write {
            if self.read_only {
                return Err(Error::ReadOnly);
            }
            sys::EXT2_FILE_WRITE as c_int
        } else {
            0
        };
        let mut file: sys::ext2_file_t = ptr::null_mut();
        let ec =
            unsafe { sys::ext2fs_file_open2(self.raw, ino, ptr::null_mut(), flags, &mut file) };
        check(ec)?;
        Ok(Ext2File { file })
    }

    // ---- creation and deletion --------------------------------------------

    /// Create a regular file and link it into `parent`.
    pub fn create_file(
        &mut self,
        parent: u32,
        name: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<u32> {
        self.require_rw()?;
        if self.lookup(parent, name)?.is_some() {
            return Err(Error::Exists);
        }
        let mut ino: u32 = 0;
        let ec = unsafe {
            sys::ext2fs_new_inode(
                self.raw,
                parent,
                (mode & 0o7777) as c_int,
                ptr::null_mut(),
                &mut ino,
            )
        };
        check(ec)?;

        let res = (|| -> Result<()> {
            let mut inode = Inode::zeroed(self.inode_size as usize);
            let now = Timestamp::now();
            inode.set_mode(sys::LINUX_S_IFREG | (mode & 0o7777));
            inode.set_uid(uid);
            inode.set_gid(gid);
            inode.set_links_count(1);
            inode.set_size(0);
            inode.set_atime(now);
            inode.set_mtime(now);
            inode.set_ctime(now);
            inode.set_crtime(now);
            if self.has_extents() {
                inode.set_uses_extents();
            }
            unsafe {
                check(sys::ext2fs_write_new_inode(self.raw, ino, inode.as_ptr()))?;
                sys::ext2fs_inode_alloc_stats2(self.raw, ino, 1, 0);
            }
            self.link(parent, name, ino, sys::EXT2_FT_REG_FILE)?;
            Ok(())
        })();

        if let Err(e) = res {
            unsafe {
                sys::ext2fs_inode_alloc_stats2(self.raw, ino, -1, 0);
            }
            return Err(e);
        }
        Ok(ino)
    }

    /// Create a directory (the library handles `.`, `..`, link counts and
    /// bitmap accounting).
    pub fn mkdir(&mut self, parent: u32, name: &[u8], mode: u32) -> Result<u32> {
        self.require_rw()?;
        if self.lookup(parent, name)?.is_some() {
            return Err(Error::Exists);
        }
        let cname = c_name(name)?;
        let mode = sys::LINUX_S_IFDIR | (mode & 0o7777);
        let ec = unsafe { sys::ext2fs_mkdir(self.raw, parent, 0, cname.as_ptr()) };
        // ext2fs_mkdir does not return the inode number; look it up.
        check(ec)?;
        let ino = self.lookup(parent, name)?.ok_or(Error::NotFound)?;
        // Apply the requested mode (ext2fs_mkdir uses 0755 & ~umask).
        let mut inode = self.read_inode(ino)?;
        inode.set_mode(mode);
        self.write_inode(ino, &mut inode)?;
        Ok(ino)
    }

    /// Create a symlink.
    pub fn symlink(&mut self, parent: u32, name: &[u8], target: &[u8]) -> Result<u32> {
        self.require_rw()?;
        if self.lookup(parent, name)?.is_some() {
            return Err(Error::Exists);
        }
        let cname = c_name(name)?;
        let ctarget = c_name(target)?;
        let ec =
            unsafe { sys::ext2fs_symlink(self.raw, parent, 0, cname.as_ptr(), ctarget.as_ptr()) };
        check(ec)?;
        self.lookup(parent, name)?.ok_or(Error::NotFound)
    }

    /// Remove a directory entry.  If this was the last link, free the inode
    /// and its blocks.
    pub fn unlink(&mut self, parent: u32, name: &[u8], ino: u32) -> Result<()> {
        self.require_rw()?;
        let inode = self.read_inode(ino)?;
        let is_dir = inode.is_dir();
        if is_dir {
            let children = self.read_dir(ino)?;
            if !children.is_empty() {
                return Err(Error::NotEmpty);
            }
        }

        let cname = c_name(name)?;
        let ec = unsafe { sys::ext2fs_unlink(self.raw, parent, cname.as_ptr(), ino, 0) };
        check(ec)?;

        let mut inode = inode;
        let links = if is_dir {
            // Removing the parent's entry deletes an empty directory
            // outright: its "." link disappears with the data blocks.
            0
        } else {
            inode.links_count().saturating_sub(1)
        };
        if links == 0 {
            self.free_inode_data(ino, &mut inode)?;
            unsafe {
                sys::ext2fs_inode_alloc_stats2(self.raw, ino, -1, is_dir as c_int);
            }
        } else {
            inode.set_links_count(links);
            inode.set_ctime(Timestamp::now());
            self.write_inode(ino, &mut inode)?;
        }

        if is_dir {
            let mut parent_inode = self.read_inode(parent)?;
            parent_inode.set_links_count(parent_inode.links_count().saturating_sub(1));
            parent_inode.set_mtime(Timestamp::now());
            parent_inode.set_ctime(Timestamp::now());
            self.write_inode(parent, &mut parent_inode)?;
        }
        Ok(())
    }

    /// Free every block of an inode (used when its link count hits zero).
    fn free_inode_data(&mut self, ino: u32, inode: &mut Inode) -> Result<()> {
        tracing::debug!(
            "free_inode_data: ino={ino} size={} blocks={} flags=0x{:x}",
            inode.size(),
            inode.blocks(),
            inode.flags()
        );
        if inode.blocks() > 0 {
            let ec = unsafe {
                sys::ext2fs_punch(self.raw, ino, inode.as_ptr(), ptr::null_mut(), 0, u64::MAX)
            };
            if ec != 0 && ec != sys::EXT2_ET_FILE_NOT_FOUND as crate::error::Errcode {
                return Err(Error::from_errcode(ec));
            }
        }
        // No blocks (or none left): a fast symlink, a special file or an
        // already-empty inode.  i_block may hold the symlink target, so it
        // must be cleared rather than interpreted as block pointers.
        inode.set_size(0);
        inode.set_blocks(0);
        unsafe {
            inode.raw_mut().i_block = [0; 15];
        }
        inode.set_dtime(Timestamp::now().secs as u32);
        inode.set_links_count(0);
        inode.set_flags(0);
        self.write_inode(ino, inode)?;
        Ok(())
    }

    /// Rename within or across directories.
    pub fn rename(
        &mut self,
        old_parent: u32,
        old_name: &[u8],
        new_parent: u32,
        new_name: &[u8],
        replace: bool,
    ) -> Result<()> {
        self.require_rw()?;
        let ino = self.lookup(old_parent, old_name)?.ok_or(Error::NotFound)?;
        let inode = self.read_inode(ino)?;
        let is_dir = inode.is_dir();

        if old_parent == new_parent && old_name == new_name {
            return Ok(());
        }
        if is_dir && self.is_descendant(new_parent, ino)? {
            return Err(Error::Invalid(
                "cannot move a directory into its own subtree".into(),
            ));
        }

        if let Some(target) = self.lookup(new_parent, new_name)? {
            if target == ino {
                return Ok(());
            }
            let target_inode = self.read_inode(target)?;
            if is_dir != target_inode.is_dir() {
                return Err(Error::Invalid(
                    "cannot replace a file with a directory".into(),
                ));
            }
            if !replace {
                return Err(Error::Exists);
            }
            self.unlink(new_parent, new_name, target)?;
        }

        let ft = if is_dir {
            sys::EXT2_FT_DIR
        } else {
            sys::EXT2_FT_REG_FILE
        };
        self.link(new_parent, new_name, ino, ft)?;
        // If unlinking the old name fails we are left with two names; that is
        // still a consistent filesystem and the caller can retry the unlink.
        let cname = c_name(old_name)?;
        unsafe {
            check(sys::ext2fs_unlink(
                self.raw,
                old_parent,
                cname.as_ptr(),
                ino,
                0,
            ))?;
        }

        if is_dir && old_parent != new_parent {
            self.set_dotdot(ino, new_parent)?;
            let mut old_p = self.read_inode(old_parent)?;
            old_p.set_links_count(old_p.links_count().saturating_sub(1));
            old_p.set_mtime(Timestamp::now());
            self.write_inode(old_parent, &mut old_p)?;
            let mut new_p = self.read_inode(new_parent)?;
            new_p.set_links_count(new_p.links_count().saturating_add(1));
            new_p.set_mtime(Timestamp::now());
            self.write_inode(new_parent, &mut new_p)?;
        }
        let mut moved = self.read_inode(ino)?;
        moved.set_ctime(Timestamp::now());
        self.write_inode(ino, &mut moved)?;
        Ok(())
    }

    /// Is `ancestor` equal to or above `ino`?
    fn is_descendant(&mut self, ino: u32, ancestor: u32) -> Result<bool> {
        let mut cur = ino;
        for _ in 0..4096 {
            if cur == ancestor {
                return Ok(true);
            }
            if cur == sys::EXT2_ROOT_INO {
                return Ok(false);
            }
            cur = self.dotdot(cur)?;
        }
        Err(Error::Invalid("directory loop".into()))
    }

    fn dotdot(&mut self, dir: u32) -> Result<u32> {
        let entries = self.raw_dir_entries(dir)?;
        for e in entries {
            if e.name == b".." {
                return Ok(e.ino);
            }
        }
        Ok(sys::EXT2_ROOT_INO)
    }

    fn set_dotdot(&mut self, dir: u32, new_parent: u32) -> Result<()> {
        let mut ctx = DotdotCtx {
            new_parent,
            found: false,
        };
        let ec = unsafe {
            sys::ext2fs_dir_iterate2(
                self.raw,
                dir,
                0,
                ptr::null_mut(),
                Some(set_dotdot_cb),
                (&mut ctx as *mut DotdotCtx).cast(),
            )
        };
        check(ec)?;
        if !ctx.found {
            return Err(Error::Invalid("directory has no '..' entry".into()));
        }
        Ok(())
    }

    fn raw_dir_entries(&mut self, dir: u32) -> Result<Vec<DirEntry>> {
        let mut entries: Vec<DirEntry> = Vec::new();
        let mut buf = vec![0u8; self.blocksize as usize];
        let ec = unsafe {
            sys::ext2fs_dir_iterate2(
                self.raw,
                dir,
                0,
                buf.as_mut_ptr().cast(),
                Some(collect_dir_entry),
                (&mut entries as *mut Vec<DirEntry>).cast(),
            )
        };
        check(ec)?;
        Ok(entries)
    }

    fn link(&mut self, parent: u32, name: &[u8], ino: u32, file_type: u32) -> Result<()> {
        let cname = c_name(name)?;
        let flags = (file_type & sys::EXT2FS_LINK_FT_MASK) | sys::EXT2FS_LINK_EXPAND;
        let ec = unsafe { sys::ext2fs_link(self.raw, parent, cname.as_ptr(), ino, flags as c_int) };
        if ec == sys::EXT2_ET_DIR_NO_SPACE as crate::error::Errcode {
            unsafe {
                check(sys::ext2fs_expand_dir(self.raw, parent))?;
            }
            let ec =
                unsafe { sys::ext2fs_link(self.raw, parent, cname.as_ptr(), ino, flags as c_int) };
            check(ec)
        } else {
            check(ec)
        }
    }

    // ---- attributes --------------------------------------------------------

    /// Resize a file, freeing or allocating blocks as needed.
    pub fn truncate(&mut self, ino: u32, size: u64) -> Result<()> {
        self.require_rw()?;
        let mut file = self.open_file(ino, true)?;
        file.set_size(size)?;
        Ok(())
    }

    /// Update mode/uid/gid/timestamps in one read-modify-write.
    #[allow(clippy::too_many_arguments)]
    pub fn set_attributes(
        &mut self,
        ino: u32,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        atime: Option<Timestamp>,
        mtime: Option<Timestamp>,
        ctime: Option<Timestamp>,
    ) -> Result<()> {
        self.require_rw()?;
        let mut inode = self.read_inode(ino)?;
        if let Some(mode) = mode {
            let kind = inode.mode() & sys::LINUX_S_IFMT;
            inode.set_mode(kind | (mode & 0o7777));
        }
        if let Some(uid) = uid {
            inode.set_uid(uid);
        }
        if let Some(gid) = gid {
            inode.set_gid(gid);
        }
        if let Some(t) = atime {
            inode.set_atime(t);
        }
        if let Some(t) = mtime {
            inode.set_mtime(t);
        }
        if let Some(t) = ctime {
            inode.set_ctime(t);
        }
        self.write_inode(ino, &mut inode)
    }

    fn require_rw(&self) -> Result<()> {
        if self.read_only {
            Err(Error::ReadOnly)
        } else {
            Ok(())
        }
    }
}

impl Drop for Fs {
    fn drop(&mut self) {
        if self.raw.is_null() {
            return;
        }
        if !self.read_only && self.marked_dirty {
            unsafe {
                let sb = (*self.raw).super_;
                if !sb.is_null() {
                    (*sb).s_state |= EXT2_VALID_FS;
                    (*sb).s_wtime = Timestamp::now().secs as u32;
                }
                self.mark_super_dirty();
                if let Err(e) = check(sys::ext2fs_flush(self.raw)) {
                    tracing::warn!("failed to mark the filesystem clean: {e}");
                }
            }
        }
        unsafe {
            sys::ext2fs_close2(self.raw, 0);
        }
        self.raw = ptr::null_mut();
    }
}

/// An open file handle.  libext2fs keeps the file position inside it.
pub struct Ext2File {
    file: sys::ext2_file_t,
}

impl Ext2File {
    pub fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let mut pos: u64 = 0;
        check(unsafe { sys::ext2fs_file_llseek(self.file, offset, 0, &mut pos) })?;
        let mut done = 0usize;
        while done < buf.len() {
            let mut got: u32 = 0;
            let ec = unsafe {
                sys::ext2fs_file_read(
                    self.file,
                    buf[done..].as_mut_ptr().cast(),
                    (buf.len() - done).min(u32::MAX as usize) as u32,
                    &mut got,
                )
            };
            check(ec)?;
            if got == 0 {
                break;
            }
            done += got as usize;
        }
        Ok(done)
    }

    pub fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<usize> {
        let mut pos: u64 = 0;
        check(unsafe { sys::ext2fs_file_llseek(self.file, offset, 0, &mut pos) })?;
        let mut done = 0usize;
        while done < buf.len() {
            let mut written: u32 = 0;
            let ec = unsafe {
                sys::ext2fs_file_write(
                    self.file,
                    buf[done..].as_ptr().cast(),
                    (buf.len() - done).min(u32::MAX as usize) as u32,
                    &mut written,
                )
            };
            check(ec)?;
            if written == 0 {
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "no progress writing file",
                )));
            }
            done += written as usize;
        }
        Ok(done)
    }

    pub fn set_size(&mut self, size: u64) -> Result<()> {
        check(unsafe { sys::ext2fs_file_set_size2(self.file, size as i64) })
    }
}

impl Drop for Ext2File {
    fn drop(&mut self) {
        if !self.file.is_null() {
            unsafe {
                sys::ext2fs_file_close(self.file);
            }
            self.file = ptr::null_mut();
        }
    }
}

// ---- helpers ---------------------------------------------------------------

struct ProbeBackend(Box<dyn Backend>);

impl Backend for ProbeBackend {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read_at(offset, buf)
    }
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write_at(offset, buf)
    }
    fn size(&self) -> u64 {
        self.0.size()
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
    fn is_read_only(&self) -> bool {
        self.0.is_read_only()
    }
}

fn c_name(bytes: &[u8]) -> Result<CString> {
    if bytes.contains(&0) {
        return Err(Error::Invalid("name contains NUL".into()));
    }
    CString::new(bytes.to_vec()).map_err(|_| Error::Invalid("name contains NUL".into()))
}

unsafe extern "C" fn collect_dir_entry(
    _dir: sys::ext2_ino_t,
    _entry: c_int,
    dirent: *mut sys::ext2_dir_entry,
    _offset: c_int,
    _blocksize: c_int,
    _buf: *mut c_char,
    priv_data: *mut c_void,
) -> c_int {
    if dirent.is_null() || priv_data.is_null() {
        return 0;
    }
    let d = &*dirent;
    if d.inode == 0 {
        return 0;
    }
    let name_len = (d.name_len & 0xFF) as usize;
    let file_type = (d.name_len >> 8) as u8;
    if name_len > 255 {
        return 0;
    }
    let name = std::slice::from_raw_parts(d.name.as_ptr().cast::<u8>(), name_len).to_vec();
    let out = &mut *(priv_data as *mut Vec<DirEntry>);
    out.push(DirEntry {
        ino: d.inode,
        name,
        file_type,
    });
    0
}

struct DotdotCtx {
    new_parent: u32,
    found: bool,
}

unsafe extern "C" fn set_dotdot_cb(
    _dir: sys::ext2_ino_t,
    _entry: c_int,
    dirent: *mut sys::ext2_dir_entry,
    _offset: c_int,
    _blocksize: c_int,
    _buf: *mut c_char,
    priv_data: *mut c_void,
) -> c_int {
    if dirent.is_null() || priv_data.is_null() {
        return 0;
    }
    let d = &mut *dirent;
    let ctx = &mut *(priv_data as *mut DotdotCtx);
    let name_len = (d.name_len & 0xFF) as usize;
    if name_len == 2 {
        let name = std::slice::from_raw_parts(d.name.as_ptr().cast::<u8>(), 2);
        if name == b".." {
            d.inode = ctx.new_parent;
            ctx.found = true;
            return (sys::DIRENT_CHANGED | sys::DIRENT_ABORT) as c_int;
        }
    }
    0
}

fn superblock_blocks(sb: *const sys::ext2_super_block) -> u64 {
    unsafe {
        let mut n = (*sb).s_blocks_count as u64;
        if (*sb).s_feature_incompat & superblock::INCOMPAT_64BIT != 0 {
            n |= (superblock_hi(sb, 0x150) as u64) << 32;
        }
        n
    }
}

fn superblock_free_blocks(sb: *const sys::ext2_super_block) -> u64 {
    unsafe {
        let mut n = (*sb).s_free_blocks_count as u64;
        if (*sb).s_feature_incompat & superblock::INCOMPAT_64BIT != 0 {
            n |= (superblock_hi(sb, 0x154) as u64) << 32;
        }
        n
    }
}

fn superblock_free_inodes(sb: *const sys::ext2_super_block) -> u64 {
    unsafe { (*sb).s_free_inodes_count as u64 }
}

/// Read a high 32-bit superblock word.  The bindgen struct in 1.47 stops at
/// the 1 KiB superblock layout, so the few high words we need are fetched
/// through the raw pointer instead of adding a second struct.
fn superblock_hi(sb: *const sys::ext2_super_block, offset: usize) -> u32 {
    unsafe {
        let p = (sb as *const u8).add(offset);
        u32::from_le_bytes([*p, *p.add(1), *p.add(2), *p.add(3)])
    }
}

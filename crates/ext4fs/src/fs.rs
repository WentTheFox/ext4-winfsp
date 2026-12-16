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
use crate::journal::Journal;
use crate::superblock::{
    self, Superblock, EXT2_VALID_FS, INCOMPAT_CASEFOLD, INCOMPAT_ENCRYPT, INCOMPAT_JOURNAL_DEV,
    INCOMPAT_RECOVER, RO_COMPAT_VERITY,
};

extern "C" {
    /// Journal replay, from e2fsprogs' `debugfs/journal.c` (see the
    /// `ext2fs-sys` build).  It reopens the filesystem, so the caller must
    /// refresh everything it cached.
    fn ext2fs_run_ext3_journal(fs: *mut sys::ext2_filsys) -> sys::errcode_t;
}

/// Commit buffered writes once this many bytes are waiting.  Small
/// operations are batched; a crash then loses at most this much recent work,
/// while the filesystem stays consistent.
///
/// Larger batches mean fewer device cache drains: a cheap USB stick needs a
/// full `SYNCHRONIZE CACHE` per journal commit, so the whole batch is written
/// at the stick's sustained rate once rather than in many small pieces.
const COMMIT_THRESHOLD: usize = 32 * 1024 * 1024;

/// How long a handle close may leave writes buffered before they are
/// committed.  A bulk copy closes a handle per file; draining the device once
/// per file costs more than the copy itself, while Windows never promises
/// durability on close (only `FlushFileBuffers` does).
const CLOSE_COMMIT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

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

/// Every directory gets its names indexed after the first lookup; even one
/// block of names is worth caching because a mounted directory is usually
/// looked up many times.
///
/// Directories kept in the name cache at once.
const DIR_CACHE_MAX_DIRS: usize = 32;
/// Largest directory (in entries) worth caching.
const DIR_CACHE_MAX_ENTRIES: usize = 500_000;
const EXT4_CASEFOLD_FL: u32 = 0x4000_0000;

/// Complete name -> inode maps of recently used directories.
///
/// libext2fs resolves a name by scanning the directory linearly, which made
/// every open in a directory with thousands of entries cost milliseconds.
/// The cache holds a directory's full listing, so a lookup is one hash probe,
/// and every operation that changes a directory updates or drops its entry.
#[derive(Default)]
struct DirCache {
    maps: std::collections::HashMap<u32, std::collections::HashMap<Vec<u8>, u32>>,
    order: std::collections::VecDeque<u32>,
    /// Directories that cannot be cached (not a directory, casefolded, or too
    /// many entries), so lookups in them skip rebuilding a map every time.
    small: std::collections::HashSet<u32>,
}

impl DirCache {
    fn get(&self, dir: u32, name: &[u8]) -> Option<Option<u32>> {
        self.maps.get(&dir).map(|m| m.get(name).copied())
    }

    fn insert_dir(&mut self, dir: u32, map: std::collections::HashMap<Vec<u8>, u32>) {
        self.forget(dir);
        while self.order.len() >= DIR_CACHE_MAX_DIRS {
            if let Some(old) = self.order.pop_front() {
                self.maps.remove(&old);
            }
        }
        self.maps.insert(dir, map);
        self.order.push_back(dir);
    }

    fn is_small(&self, dir: u32) -> bool {
        self.small.contains(&dir)
    }

    fn mark_small(&mut self, dir: u32) {
        if self.small.len() >= 4096 {
            self.small.clear();
        }
        self.small.insert(dir);
    }

    fn forget(&mut self, dir: u32) {
        self.small.remove(&dir);
        if self.maps.remove(&dir).is_some() {
            self.order.retain(|d| *d != dir);
        }
    }

    fn add(&mut self, dir: u32, name: &[u8], ino: u32) {
        self.small.remove(&dir);
        if let Some(m) = self.maps.get_mut(&dir) {
            m.insert(name.to_vec(), ino);
        }
    }

    fn remove(&mut self, dir: u32, name: &[u8]) {
        if let Some(m) = self.maps.get_mut(&dir) {
            m.remove(name);
        }
    }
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
    /// Registry slot of the backend behind `raw`.
    id: u64,
    /// Whether transactions are being written to the journal.
    journaled: bool,
    /// When the last commit drained the device, used to coalesce the flushes
    /// that handle closes would otherwise trigger.
    last_commit: Option<std::time::Instant>,
    dir_cache: DirCache,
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
            if sb.needs_recovery() {
                return MountDecision::Refuse(
                    "the journal needs recovery; mount read/write once to replay it, \
                     or run e2fsck on it"
                        .into(),
                );
            }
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
            if !sb.has_journal() {
                return MountDecision::Refuse(
                    "the superblock claims the journal needs recovery but there is no journal"
                        .into(),
                );
            }
            // `open` replays the journal before the first write.
            return MountDecision::ReadWrite;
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
            id,
            journaled: false,
            last_commit: None,
            dir_cache: DirCache::default(),
        };
        unsafe { iomanager::set_block_size(fs.raw, blocksize) };

        if !read_only {
            if fs.superblock.needs_recovery() {
                fs.replay_journal()?;
            }
            check(unsafe { sys::ext2fs_read_bitmaps(fs.raw) })?;
            // Only the primary superblock and group descriptor block need to
            // be written; backup copies are not worth the I/O here.
            unsafe {
                (*fs.raw).flags |= sys::EXT2_FLAG_MASTER_SB_ONLY as c_int;
            }
            fs.configure_journal();
            fs.mark_mounted();
        }
        Ok(fs)
    }

    /// Replay a journal left behind by an unclean shutdown.
    ///
    /// `ext2fs_run_ext3_journal` rewrites the filesystem and reopens it, so
    /// the handle, the cached superblock and the bitmaps all have to be
    /// refreshed afterwards.
    fn replay_journal(&mut self) -> Result<()> {
        // e2fsprogs' recovery code keeps its revoke table in process-wide
        // globals (and asserts on re-initialisation), so two replays running
        // at once in one process -- tests, or a future multi-mount host --
        // would abort.  Replays are rare; serialise them.
        static REPLAY: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = REPLAY.lock().unwrap_or_else(|e| e.into_inner());
        let mut raw = self.raw;
        // SAFETY: `raw` is an open RW filesystem built on our io_manager.
        let ec = unsafe { ext2fs_run_ext3_journal(&mut raw) };
        self.raw = raw;
        if ec != 0 {
            return Err(Error::Unsupported(format!(
                "journal recovery failed (error {ec}); run e2fsck on the filesystem"
            )));
        }
        unsafe { iomanager::set_block_size(self.raw, self.blocksize) };
        self.superblock = read_superblock_from(self.raw, self.blocksize)?;
        Ok(())
    }

    /// Set up journal writing, if the filesystem has a journal.
    ///
    /// A failure here is not fatal: the driver still flushes all metadata at
    /// commit points, only crash recovery then needs `e2fsck`.
    fn configure_journal(&mut self) {
        let ino = unsafe {
            let sb = (*self.raw).super_;
            if sb.is_null() {
                return;
            }
            (*sb).s_journal_inum
        };
        if ino == 0 || !self.superblock.has_journal() {
            return;
        }
        match self.load_journal(ino) {
            Ok(journal) => {
                tracing::debug!("journal enabled, next transaction {}", journal.sequence());
                self.journaled = true;
                unsafe { iomanager::set_journal(self.raw, journal) };
            }
            Err(e) => {
                tracing::warn!("journaling disabled: {e}");
            }
        }
    }

    fn load_journal(&mut self, ino: u32) -> Result<Journal> {
        let blocksize = self.blocksize as usize;
        let mut jsb = vec![0u8; blocksize];
        // The journal superblock is journal block zero and starts with the same
        // magic as a transaction block header.
        let first_block = self.journal_block(ino, 0)?;
        unsafe { iomanager::read_raw(self.raw, first_block, &mut jsb) }.map_err(Error::Io)?;
        let maxlen = u32::from_be_bytes([jsb[0x10], jsb[0x11], jsb[0x12], jsb[0x13]]) as u64;
        if maxlen == 0 || maxlen > 16 << 20 {
            return Err(Error::Invalid("journal size is not sane".into()));
        }
        // Enumerate the inode's blocks in one pass: calling `ext2fs_bmap2` per
        // journal block would re-read the extent tree 65536 times and make
        // mounting a large journal take a minute on a USB stick.
        let mut map = vec![0u64; maxlen as usize];
        let mut ctx = JournalMap {
            map: &mut map,
            ok: true,
        };
        let ec = unsafe {
            sys::ext2fs_block_iterate3(
                self.raw,
                ino,
                0,
                ptr::null_mut(),
                Some(collect_journal_block),
                (&mut ctx as *mut JournalMap).cast(),
            )
        };
        check(ec)?;
        if !ctx.ok || map.contains(&0) {
            return Err(Error::Invalid("journal blocks are not contiguous".into()));
        }
        Journal::new(self.blocksize, jsb, map).map_err(Error::Io)
    }

    fn journal_block(&mut self, ino: u32, block: u64) -> Result<u64> {
        let mut phys: u64 = 0;
        let ec = unsafe {
            sys::ext2fs_bmap2(
                self.raw,
                ino,
                ptr::null_mut(),
                ptr::null_mut(),
                0,
                block,
                ptr::null_mut(),
                &mut phys,
            )
        };
        check(ec)?;
        if phys == 0 {
            return Err(Error::Invalid("journal block is not mapped".into()));
        }
        Ok(phys)
    }

    /// Mark the filesystem in use: clear `EXT2_VALID_FS`, bump the mount
    /// count, and (when journaling) leave the "needs recovery" bit set so a
    /// crash or a Linux mount knows to replay the log.
    fn mark_mounted(&mut self) {
        let now = Timestamp::now();
        unsafe {
            let sb = (*self.raw).super_;
            if sb.is_null() {
                return;
            }
            (*sb).s_state &= !EXT2_VALID_FS;
            if self.journaled {
                (*sb).s_feature_incompat |= INCOMPAT_RECOVER;
            }
            (*sb).s_mnt_count = (*sb).s_mnt_count.saturating_add(1);
            (*sb).s_mtime = now.secs as u32;
            self.mark_super_dirty();
        }
        // `ext2fs_flush` writes the superblock without the recovery bit (the
        // kernel would only set it while the log is open), so put it back
        // afterwards.
        if let Err(e) = check(unsafe { sys::ext2fs_flush2(self.raw, 0) }) {
            tracing::warn!("failed to mark the filesystem dirty: {e}");
        } else if self.journaled {
            if let Err(e) = self.write_recover_flag(true) {
                tracing::warn!("failed to set the journal recovery flag: {e}");
            }
        }
        self.marked_dirty = true;
    }

    /// Read-modify-write the primary superblock's "needs recovery" bit.
    fn write_recover_flag(&mut self, set: bool) -> Result<()> {
        let (block, offset) = superblock_location(self.blocksize);
        let mut buf = vec![0u8; self.blocksize as usize];
        unsafe { iomanager::read_raw(self.raw, block, &mut buf) }.map_err(Error::Io)?;
        let at = offset + 0x60;
        let mut bits = u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]]);
        if set {
            bits |= INCOMPAT_RECOVER;
        } else {
            bits &= !INCOMPAT_RECOVER;
        }
        buf[at..at + 4].copy_from_slice(&bits.to_le_bytes());
        // SAFETY: the superblock occupies a 1 KiB region inside `buf`.
        unsafe {
            check(sys::ext2fs_superblock_csum_set(
                self.raw,
                buf[offset..].as_mut_ptr().cast(),
            ))?
        };
        unsafe { iomanager::write_raw(self.raw, block, &buf) }.map_err(Error::Io)?;
        unsafe { iomanager::flush_device(self.raw) }.map_err(Error::Io)
    }

    /// Push everything libext2fs has cached into the pending transaction, then
    /// journal and checkpoint it.
    fn commit_pending(&mut self) -> Result<()> {
        self.last_commit = Some(std::time::Instant::now());
        commit_pending_raw(self.raw)
    }

    /// Enter a filesystem operation; nested operations share a transaction.
    fn begin_op(&mut self) {
        if !self.read_only {
            unsafe { iomanager::begin(self.raw) };
        }
    }

    /// Leave an operation, committing when the batch has grown large enough.
    fn end_op(&mut self) -> Result<()> {
        if self.read_only {
            return Ok(());
        }
        op_end(self.raw)
    }

    /// Run one filesystem operation inside a transaction.
    fn op<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.begin_op();
        let result = f(self);
        let ended = self.end_op();
        result.and_then(|value| {
            ended?;
            Ok(value)
        })
    }

    /// Flush dirty metadata to the backing device (and commit the journal).
    pub fn flush(&mut self) -> Result<()> {
        if self.read_only {
            return Ok(());
        }
        // When nothing is buffered the previous commit already flushed, so
        // closing a read-only or untouched handle stays cheap.
        if !unsafe { iomanager::has_pending(self.raw) } {
            return Ok(());
        }
        self.commit_pending()
    }

    /// Flush when a handle is closed.
    ///
    /// Committing on every close costs one full device cache drain per file
    /// (`fsync` measured at ~50 ms here, ~10 ms on the test stick), which
    /// dominates a bulk copy: 200 tiny files took 13 s on an SSD image where
    /// the data itself is a few hundred kilobytes.  Windows does not promise
    /// that closing a handle makes it durable, so commits are coalesced within
    /// [`CLOSE_COMMIT_INTERVAL`]; an explicit flush, unmount, or
    /// [`COMMIT_THRESHOLD`] bytes of pending work still commit immediately.
    pub fn flush_on_close(&mut self) -> Result<()> {
        if self.read_only {
            return Ok(());
        }
        if !unsafe { iomanager::has_pending(self.raw) } {
            return Ok(());
        }
        if self
            .last_commit
            .is_some_and(|at| at.elapsed() < CLOSE_COMMIT_INTERVAL)
        {
            return Ok(());
        }
        self.flush()
    }

    /// Test hook: make the next commit stop after its log entry is durable but
    /// before the checkpoint, which is what a crash looks like.  Pair it with
    /// `std::mem::forget` so `Drop` does not tidy up.
    #[doc(hidden)]
    pub fn set_crash_after_commit(&mut self, on: bool) {
        unsafe { iomanager::set_crash_after_commit(self.raw, on) };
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

    /// Whether metadata writes go through the journal.
    pub fn journaling(&self) -> bool {
        self.journaled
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
        self.op(|fs| {
            let ec = unsafe {
                sys::ext2fs_write_inode_full(fs.raw, ino, inode.as_ptr(), fs.inode_size as c_int)
            };
            check(ec)
        })
    }

    // ---- names -------------------------------------------------------------

    /// Look up one name in `dir`.  Returns `None` if it does not exist.
    pub fn lookup(&mut self, dir: u32, name: &[u8]) -> Result<Option<u32>> {
        if name.is_empty() || name.len() > 255 || name.contains(&0) {
            return Err(Error::Invalid("bad name".into()));
        }
        if let Some(found) = self.cached_lookup(dir, name) {
            return Ok(found);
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

    /// Answer a lookup from the directory name cache, building the cache for
    /// large directories on first use.  `None` means "not cacheable, scan".
    fn cached_lookup(&mut self, dir: u32, name: &[u8]) -> Option<Option<u32>> {
        if name == b"." || name == b".." {
            return None; // not part of the cached listing
        }
        if let Some(hit) = self.dir_cache.get(dir, name) {
            return Some(hit);
        }
        if self.dir_cache.is_small(dir) {
            return None;
        }
        let inode = self.read_inode(dir).ok()?;
        if !inode.is_dir() || inode.flags() & EXT4_CASEFOLD_FL != 0 {
            self.dir_cache.mark_small(dir);
            return None;
        }
        let entries = self.read_dir(dir).ok()?;
        if entries.len() > DIR_CACHE_MAX_ENTRIES {
            return None;
        }
        let map: std::collections::HashMap<Vec<u8>, u32> =
            entries.into_iter().map(|e| (e.name, e.ino)).collect();
        let found = map.get(name).copied();
        self.dir_cache.insert_dir(dir, map);
        Some(found)
    }

    /// Walk an absolute path (components without separators) from the root.
    pub fn resolve(&mut self, components: &[&[u8]]) -> Result<u32> {
        let mut ino = sys::EXT2_ROOT_INO;
        for comp in components {
            ino = self.lookup(ino, comp)?.ok_or(Error::NotFound)?;
        }
        Ok(ino)
    }

    /// Walk an absolute path and return its inode and its parent directory.
    pub fn resolve_with_parent(&mut self, components: &[&[u8]]) -> Result<(u32, u32)> {
        let mut parent = sys::EXT2_ROOT_INO;
        let mut ino = parent;
        for comp in components {
            parent = ino;
            ino = self.lookup(ino, comp)?.ok_or(Error::NotFound)?;
        }
        Ok((ino, parent))
    }

    /// Walk a path until the first symlink component, returning the inode
    /// reached (the symlink's inode when one is found), its data and whether
    /// any component is a symlink.  Non-link paths are resolved in one pass.
    pub fn resolve_for_security(&mut self, components: &[&[u8]]) -> Result<(u32, Inode, bool)> {
        let mut ino = sys::EXT2_ROOT_INO;
        let mut last = None;
        for comp in components {
            ino = self.lookup(ino, comp)?.ok_or(Error::NotFound)?;
            let inode = self.read_inode(ino)?;
            if inode.is_symlink() {
                return Ok((ino, inode, true));
            }
            last = Some(inode);
        }
        let inode = match last {
            Some(inode) => inode,
            None => self.read_inode(ino)?,
        };
        Ok((ino, inode, false))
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
        Ok(Ext2File {
            file,
            fs: self.raw,
            writable: write,
        })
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
        self.op(|fs| fs.create_file_inner(parent, name, mode, uid, gid))
    }

    fn create_file_inner(
        &mut self,
        parent: u32,
        name: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<u32> {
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
        self.op(|fs| fs.mkdir_inner(parent, name, mode))
    }

    fn mkdir_inner(&mut self, parent: u32, name: &[u8], mode: u32) -> Result<u32> {
        if self.lookup(parent, name)?.is_some() {
            return Err(Error::Exists);
        }
        let cname = c_name(name)?;
        let mode = sys::LINUX_S_IFDIR | (mode & 0o7777);
        // ext2fs_mkdir links the entry itself, behind the cache's back.
        self.dir_cache.forget(parent);
        let mut ec = unsafe { sys::ext2fs_mkdir(self.raw, parent, 0, cname.as_ptr()) };
        if ec == sys::EXT2_ET_DIR_NO_SPACE as crate::error::Errcode {
            // The parent is full (or is an inline-data directory outgrowing
            // its inode).  ext2fs_mkdir rolls back its allocations when the
            // link fails, so grow the parent and try again, as debugfs does.
            check(unsafe { sys::ext2fs_expand_dir(self.raw, parent) })?;
            ec = unsafe { sys::ext2fs_mkdir(self.raw, parent, 0, cname.as_ptr()) };
        }
        // ext2fs_mkdir does not return the inode number; look it up.
        check(ec)?;
        let ino = self.lookup(parent, name)?.ok_or(Error::NotFound)?;
        // Apply the requested mode (ext2fs_mkdir uses 0755 & ~umask).
        let mut inode = self.read_inode(ino)?;
        inode.set_mode(mode);
        self.write_inode(ino, &mut inode)?;
        Ok(ino)
    }

    /// `mkdir`, owned by `uid`/`gid` instead of root.
    pub fn mkdir_owned(
        &mut self,
        parent: u32,
        name: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<u32> {
        self.require_rw()?;
        self.op(|fs| {
            let ino = fs.mkdir_inner(parent, name, mode)?;
            fs.set_attributes_inner(ino, None, Some(uid), Some(gid), None, None, None)?;
            Ok(ino)
        })
    }

    /// `symlink`, owned by `uid`/`gid` instead of root.
    pub fn symlink_owned(
        &mut self,
        parent: u32,
        name: &[u8],
        target: &[u8],
        uid: u32,
        gid: u32,
    ) -> Result<u32> {
        self.require_rw()?;
        self.op(|fs| {
            let ino = fs.symlink_inner(parent, name, target)?;
            fs.set_attributes_inner(ino, None, Some(uid), Some(gid), None, None, None)?;
            Ok(ino)
        })
    }

    /// Create a symlink.
    pub fn symlink(&mut self, parent: u32, name: &[u8], target: &[u8]) -> Result<u32> {
        self.require_rw()?;
        self.op(|fs| fs.symlink_inner(parent, name, target))
    }

    fn symlink_inner(&mut self, parent: u32, name: &[u8], target: &[u8]) -> Result<u32> {
        if self.lookup(parent, name)?.is_some() {
            return Err(Error::Exists);
        }
        let cname = c_name(name)?;
        let ctarget = c_name(target)?;
        // ext2fs_symlink links the entry itself, behind the cache's back.
        self.dir_cache.forget(parent);
        let mut ec =
            unsafe { sys::ext2fs_symlink(self.raw, parent, 0, cname.as_ptr(), ctarget.as_ptr()) };
        if ec == sys::EXT2_ET_DIR_NO_SPACE as crate::error::Errcode {
            // Same as mkdir: grow the parent directory and retry.
            check(unsafe { sys::ext2fs_expand_dir(self.raw, parent) })?;
            ec = unsafe {
                sys::ext2fs_symlink(self.raw, parent, 0, cname.as_ptr(), ctarget.as_ptr())
            };
        }
        check(ec)?;
        self.lookup(parent, name)?.ok_or(Error::NotFound)
    }

    /// Remove a directory entry.  If this was the last link, free the inode
    /// and its blocks.
    pub fn unlink(&mut self, parent: u32, name: &[u8], ino: u32) -> Result<()> {
        self.require_rw()?;
        self.op(|fs| fs.unlink_inner(parent, name, ino))
    }

    fn unlink_inner(&mut self, parent: u32, name: &[u8], ino: u32) -> Result<()> {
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
        self.dir_cache.remove(parent, name);
        if is_dir {
            self.dir_cache.forget(ino);
        }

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
            unsafe { iomanager::note_blocks_freed(self.raw) };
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
        self.op(|fs| fs.rename_inner(old_parent, old_name, new_parent, new_name, replace))
    }

    fn rename_inner(
        &mut self,
        old_parent: u32,
        old_name: &[u8],
        new_parent: u32,
        new_name: &[u8],
        replace: bool,
    ) -> Result<()> {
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
        self.dir_cache.remove(old_parent, old_name);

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
        let result = if ec == sys::EXT2_ET_DIR_NO_SPACE as crate::error::Errcode {
            unsafe {
                check(sys::ext2fs_expand_dir(self.raw, parent))?;
            }
            let ec =
                unsafe { sys::ext2fs_link(self.raw, parent, cname.as_ptr(), ino, flags as c_int) };
            check(ec)
        } else {
            check(ec)
        };
        match &result {
            Ok(()) => self.dir_cache.add(parent, name, ino),
            Err(_) => self.dir_cache.forget(parent),
        }
        result
    }

    /// Add another name for an existing file.
    ///
    /// Directories cannot be hard linked, and a name that is already taken is
    /// an error.  The file keeps one inode, so the new name and the old share
    /// their contents and every later change.
    pub fn hard_link(&mut self, parent: u32, name: &[u8], ino: u32) -> Result<()> {
        // ext4 stores the link count in 16 bits and reserves the top for
        // "too many"; stay well below it.
        const MAX_LINKS: u16 = 65_000;
        self.require_rw()?;
        self.op(|fs| {
            let mut inode = fs.read_inode(ino)?;
            if inode.is_dir() {
                return Err(Error::Invalid("a directory cannot be hard linked".into()));
            }
            if inode.links_count() >= MAX_LINKS {
                return Err(Error::Invalid("the file has too many links".into()));
            }
            if fs.lookup(parent, name)?.is_some() {
                return Err(Error::Exists);
            }
            let file_type = match inode.file_type() {
                t if t == sys::LINUX_S_IFLNK => sys::EXT2_FT_SYMLINK,
                t if t == sys::LINUX_S_IFCHR => sys::EXT2_FT_CHRDEV,
                t if t == sys::LINUX_S_IFBLK => sys::EXT2_FT_BLKDEV,
                t if t == sys::LINUX_S_IFIFO => sys::EXT2_FT_FIFO,
                t if t == sys::LINUX_S_IFSOCK => sys::EXT2_FT_SOCK,
                _ => sys::EXT2_FT_REG_FILE,
            };
            fs.link(parent, name, ino, file_type)?;
            inode.set_links_count(inode.links_count() + 1);
            inode.set_ctime(Timestamp::now());
            fs.write_inode(ino, &mut inode)
        })
    }

    // ---- attributes --------------------------------------------------------

    /// Resize a file, freeing or allocating blocks as needed.
    pub fn truncate(&mut self, ino: u32, size: u64) -> Result<()> {
        self.require_rw()?;
        self.op(|fs| {
            let mut file = fs.open_file(ino, true)?;
            file.set_size(size)
        })
    }

    /// Names and value sizes of an inode's extended attributes.
    ///
    /// `system.data` is left out: it holds an inline-data file's contents and
    /// is not something a user attached.
    pub fn xattr_list(&mut self, ino: u32) -> Result<Vec<(Vec<u8>, usize)>> {
        unsafe extern "C" fn collect(
            name: *mut c_char,
            _value: *mut c_char,
            value_len: usize,
            data: *mut c_void,
        ) -> c_int {
            let out = &mut *(data as *mut Vec<(Vec<u8>, usize)>);
            let name = std::ffi::CStr::from_ptr(name).to_bytes().to_vec();
            if name != b"system.data" {
                out.push((name, value_len));
            }
            0
        }
        self.with_xattrs(ino, |handle| {
            let mut out: Vec<(Vec<u8>, usize)> = Vec::new();
            check(unsafe {
                sys::ext2fs_xattrs_iterate(handle, Some(collect), (&mut out as *mut Vec<_>).cast())
            })?;
            Ok(out)
        })
    }

    /// The value of one extended attribute, or `None` if it is not set.
    pub fn xattr_get(&mut self, ino: u32, name: &[u8]) -> Result<Option<Vec<u8>>> {
        let key = xattr_key(name)?;
        self.with_xattrs(ino, |handle| {
            let mut value: *mut c_void = ptr::null_mut();
            let mut len: usize = 0;
            let ec = unsafe { sys::ext2fs_xattr_get(handle, key.as_ptr(), &mut value, &mut len) };
            if ec == sys::EXT2_ET_EA_KEY_NOT_FOUND as sys::errcode_t {
                return Ok(None);
            }
            check(ec)?;
            let bytes = if value.is_null() {
                Vec::new()
            } else {
                // SAFETY: libext2fs returned `len` bytes at `value`, allocated
                // with malloc; we copy them and release the original.
                let copy = unsafe { std::slice::from_raw_parts(value as *const u8, len) }.to_vec();
                unsafe { libc::free(value) };
                copy
            };
            Ok(Some(bytes))
        })
    }

    /// Set (create or replace) an extended attribute.
    pub fn xattr_set(&mut self, ino: u32, name: &[u8], value: &[u8]) -> Result<()> {
        self.require_rw()?;
        let key = xattr_key(name)?;
        self.op(|fs| {
            fs.with_xattrs(ino, |handle| {
                check(unsafe {
                    sys::ext2fs_xattr_set(handle, key.as_ptr(), value.as_ptr().cast(), value.len())
                })?;
                check(unsafe { sys::ext2fs_xattrs_write(handle) })
            })
        })
    }

    /// Remove an extended attribute.  Removing one that is not set succeeds.
    pub fn xattr_remove(&mut self, ino: u32, name: &[u8]) -> Result<()> {
        self.require_rw()?;
        let key = xattr_key(name)?;
        self.op(|fs| {
            fs.with_xattrs(ino, |handle| {
                let ec = unsafe { sys::ext2fs_xattr_remove(handle, key.as_ptr()) };
                if ec != 0 && ec != sys::EXT2_ET_EA_KEY_NOT_FOUND as sys::errcode_t {
                    return check(ec);
                }
                check(unsafe { sys::ext2fs_xattrs_write(handle) })
            })
        })
    }

    /// Open and read an inode's attribute handle for `f`, then close it.
    fn with_xattrs<T>(
        &mut self,
        ino: u32,
        f: impl FnOnce(*mut sys::ext2_xattr_handle) -> Result<T>,
    ) -> Result<T> {
        let mut handle: *mut sys::ext2_xattr_handle = ptr::null_mut();
        check(unsafe { sys::ext2fs_xattrs_open(self.raw, ino, &mut handle) })?;
        let result = check(unsafe { sys::ext2fs_xattrs_read(handle) }).and_then(|()| f(handle));
        unsafe { sys::ext2fs_xattrs_close(&mut handle) };
        result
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
        self.op(|fs| fs.set_attributes_inner(ino, mode, uid, gid, atime, mtime, ctime))
    }

    #[allow(clippy::too_many_arguments)]
    fn set_attributes_inner(
        &mut self,
        ino: u32,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        atime: Option<Timestamp>,
        mtime: Option<Timestamp>,
        ctime: Option<Timestamp>,
    ) -> Result<()> {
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
            // `ext2fs_run_ext3_journal` nulls the handle when reopening fails.
            iomanager::unregister(self.id);
            return;
        }
        if !self.read_only && self.marked_dirty {
            if let Err(e) = self.commit_pending() {
                tracing::warn!("failed to commit before unmounting: {e}");
            }
            unsafe {
                if let Err(e) = iomanager::empty_journal(self.raw) {
                    tracing::warn!("failed to empty the journal: {e}");
                }
                let sb = (*self.raw).super_;
                if !sb.is_null() {
                    (*sb).s_state |= EXT2_VALID_FS;
                    (*sb).s_feature_incompat &= !INCOMPAT_RECOVER;
                    (*sb).s_wtime = Timestamp::now().secs as u32;
                }
                self.mark_super_dirty();
                // Write the clean superblock straight to the device: the log
                // has already been emptied, so this must not go through it.
                if let Err(e) = check(sys::ext2fs_flush2(
                    self.raw,
                    sys::EXT2_FLAG_FLUSH_NO_SYNC as c_int,
                )) {
                    tracing::warn!("failed to mark the filesystem clean: {e}");
                }
                if let Err(e) = iomanager::flush_device(self.raw) {
                    tracing::warn!("failed to flush the device: {e}");
                }
            }
        }
        unsafe {
            sys::ext2fs_close2(self.raw, 0);
        }
        self.raw = ptr::null_mut();
        // The backend was parked in the registry by `io_close`; drop it.
        iomanager::unregister(self.id);
    }
}

/// An open file handle.  libext2fs keeps the file position inside it.
pub struct Ext2File {
    file: sys::ext2_file_t,
    fs: sys::ext2_filsys,
    writable: bool,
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
        // File contents go to disk without being journalled, so they must not
        // land on a block whose previous owner's deletion is not durable yet:
        // after a crash that owner would reappear holding these bytes.  Make
        // the freeing transaction durable first (ext4 instead refuses to reuse
        // such blocks until their transaction commits).
        if self.writable
            && !self.fs.is_null()
            && unsafe { iomanager::blocks_freed_pending(self.fs) }
        {
            commit_pending_raw(self.fs)?;
        }
        self.begin();
        // With extents (the only layout ext4 writes) `ext2fs_file_write` only
        // touches the file's own data blocks: new extents and the inode are
        // staged in memory and written by `ext2fs_file_flush` below.  Those
        // data blocks can go straight to the device instead of through the
        // journal, which halves the bytes a large write moves.  Legacy
        // block-mapped inodes also write indirect blocks here, so keep them on
        // the fully journalled path.
        let direct = self.uses_extents();
        if direct {
            unsafe { iomanager::begin_data(self.fs) };
        }
        let result = self.write_at_inner(offset, buf);
        // Realise the trailing partial block and the inode update while the
        // transaction is still open.  The data section stays active through
        // the flush so the last block can join the same direct write run as
        // the blocks before it; metadata still goes to the transaction.
        let flushed = check(unsafe { sys::ext2fs_file_flush(self.file) });
        if direct {
            unsafe { iomanager::end_data(self.fs) };
        }
        if direct && flushed.is_ok() {
            if let Ok(n) = &result {
                if *n > 0 {
                    self.mark_last_block_data(offset + *n as u64 - 1);
                }
            }
        }
        let ended = self.end();
        result.and_then(|n| {
            flushed?;
            ended?;
            Ok(n)
        })
    }

    /// The flush above wrote the block holding byte `last` outside the data
    /// section; it is file data, so let it bypass the journal like the rest.
    fn mark_last_block_data(&mut self, last: u64) {
        let bs = unsafe { iomanager::block_size(self.fs) } as u64;
        if bs == 0 {
            return;
        }
        let mut phys: u64 = 0;
        let ec = unsafe {
            sys::ext2fs_bmap2(
                self.fs,
                sys::ext2fs_file_get_inode_num(self.file),
                sys::ext2fs_file_get_inode(self.file),
                ptr::null_mut(),
                0,
                last / bs,
                ptr::null_mut(),
                &mut phys,
            )
        };
        if ec == 0 && phys != 0 {
            unsafe { iomanager::mark_data(self.fs, phys) };
        }
    }

    /// Does this inode use the extent tree layout?
    fn uses_extents(&self) -> bool {
        if self.file.is_null() || self.fs.is_null() {
            return false;
        }
        let inode = unsafe { sys::ext2fs_file_get_inode(self.file) };
        if inode.is_null() {
            return false;
        }
        unsafe { (*inode).i_flags & sys::EXT4_EXTENTS_FL != 0 }
    }

    fn write_at_inner(&mut self, offset: u64, buf: &[u8]) -> Result<usize> {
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
        if self.writable && !self.fs.is_null() {
            // A shrink frees blocks; see `iomanager::blocks_freed_pending`.
            unsafe { iomanager::note_blocks_freed(self.fs) };
        }
        self.begin();
        let result = check(unsafe { sys::ext2fs_file_set_size2(self.file, size as i64) });
        let ended = self.end();
        result.and(ended)
    }

    fn begin(&self) {
        if self.writable && !self.fs.is_null() {
            unsafe { iomanager::begin(self.fs) };
        }
    }

    fn end(&self) -> Result<()> {
        if self.writable {
            op_end(self.fs)
        } else {
            Ok(())
        }
    }
}

impl Drop for Ext2File {
    fn drop(&mut self) {
        if !self.file.is_null() {
            self.begin();
            let ec = unsafe { sys::ext2fs_file_close(self.file) };
            self.file = ptr::null_mut();
            if let Err(e) = self.end() {
                tracing::warn!("failed to commit a closed file: {e}");
            }
            if ec != 0 {
                tracing::warn!("closing a file handle failed: {ec}");
            }
        }
    }
}

/// Finish an operation started with [`iomanager::begin`].
fn op_end(fs: sys::ext2_filsys) -> Result<()> {
    unsafe {
        if iomanager::end(fs) && iomanager::pending_bytes(fs) >= COMMIT_THRESHOLD {
            return commit_pending_raw(fs);
        }
    }
    Ok(())
}

/// Flush libext2fs' caches into the transaction and commit it.
fn commit_pending_raw(fs: sys::ext2_filsys) -> Result<()> {
    unsafe {
        if fs.is_null() {
            return Ok(());
        }
        if !iomanager::has_pending(fs) {
            // Drop any empty transaction.  Otherwise later direct writes (the
            // clean superblock on unmount, for instance) would be buffered in
            // a transaction that nobody commits.
            return iomanager::commit(fs).map_err(Error::Io);
        }
        // Make sure the superblock is part of the transaction: it carries the
        // recovery bit, which has to survive a crash mid-checkpoint.
        (*fs).flags |= (sys::EXT2_FLAG_DIRTY | sys::EXT2_FLAG_CHANGED) as c_int;
        check(sys::ext2fs_flush2(
            fs,
            sys::EXT2_FLAG_FLUSH_NO_SYNC as c_int,
        ))?;
        if iomanager::journal_sequence(fs).is_some() {
            iomanager::force_recover_bit(fs);
        }
        iomanager::commit(fs).map_err(Error::Io)
    }
}

// ---- helpers ---------------------------------------------------------------

/// Collect the journal inode's data blocks into logical order.
struct JournalMap<'a> {
    map: &'a mut [u64],
    ok: bool,
}

unsafe extern "C" fn collect_journal_block(
    _fs: sys::ext2_filsys,
    blocknr: *mut u64,
    blockcnt: i64,
    _ref_blk: u64,
    _ref_offset: c_int,
    priv_data: *mut c_void,
) -> c_int {
    if blocknr.is_null() || priv_data.is_null() {
        return 0;
    }
    let ctx = &mut *(priv_data as *mut JournalMap);
    // Negative counts are indirect/extent metadata blocks, which are part of
    // the inode's mapping rather than the journal itself.
    if blockcnt >= 0 {
        match ctx.map.get_mut(blockcnt as usize) {
            Some(slot) => *slot = *blocknr,
            None => ctx.ok = false,
        }
    }
    0
}

/// Block and offset of the primary superblock.
fn superblock_location(blocksize: u32) -> (u64, usize) {
    if blocksize == 1024 {
        (1, 0)
    } else {
        (0, superblock::SUPERBLOCK_OFFSET as usize)
    }
}

/// Read the primary superblock through libext2fs' channel.
fn read_superblock_from(raw: sys::ext2_filsys, blocksize: u32) -> Result<Superblock> {
    let (block, offset) = superblock_location(blocksize);
    let mut buf = vec![0u8; blocksize as usize];
    unsafe { iomanager::read_raw(raw, block, &mut buf) }.map_err(Error::Io)?;
    let mut sb = [0u8; superblock::SUPERBLOCK_SIZE];
    sb.copy_from_slice(&buf[offset..offset + superblock::SUPERBLOCK_SIZE]);
    Superblock::parse(&sb)
}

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

/// A C string for an attribute name, which cannot contain a NUL.
fn xattr_key(name: &[u8]) -> Result<CString> {
    CString::new(name).map_err(|_| Error::Invalid("attribute name contains a NUL".into()))
}

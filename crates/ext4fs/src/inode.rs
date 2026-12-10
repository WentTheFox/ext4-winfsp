//! An ext4 inode, read at its full on-disk size so the extra (nanosecond and
//! 64-bit time) fields survive a read/modify/write cycle.

use ext2fs_sys as sys;

/// Byte offset of the I-node extra area inside `struct ext2_inode_large`.
const EXTRA_OFFSET: usize = 128;
const EXTRA_ISIZE_OFFSET: usize = 128;
const EXTRA_CTIME: usize = 132;
const EXTRA_MTIME: usize = 136;
const EXTRA_ATIME: usize = 140;
const EXTRA_CRTIME: usize = 144;
const EXTRA_CRTIME_EXTRA: usize = 148;

/// A file timestamp split the way ext4 stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Timestamp {
    pub secs: i64,
    pub nsecs: u32,
}

impl Timestamp {
    pub fn from_unix(secs: i64, nsecs: u32) -> Self {
        Self { secs, nsecs }
    }

    pub fn now() -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            secs: now.as_secs() as i64,
            nsecs: now.subsec_nanos(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Inode {
    /// Full on-disk inode, at least `inode_size` bytes.
    data: Vec<u8>,
    inode_size: usize,
}

impl Inode {
    pub fn zeroed(inode_size: usize) -> Self {
        Self {
            data: vec![0u8; inode_size.max(128)],
            inode_size: inode_size.max(128),
        }
    }

    pub fn from_bytes(data: Vec<u8>) -> Self {
        let inode_size = data.len();
        Self { data, inode_size }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    pub fn as_ptr(&mut self) -> *mut sys::ext2_inode {
        self.data.as_mut_ptr().cast()
    }

    /// # Safety
    ///
    /// The caller must ensure the backing bytes are at least
    /// `size_of::<sys::ext2_inode>()` long and correctly aligned; both hold
    /// because the buffer comes from libext2fs's own inode read path.
    pub unsafe fn raw(&self) -> &sys::ext2_inode {
        &*self.data.as_ptr().cast()
    }

    /// # Safety
    ///
    /// Same requirements as [`Inode::raw`]. In addition, no other reference
    /// into the buffer may be live while the returned reference is used.
    pub unsafe fn raw_mut(&mut self) -> &mut sys::ext2_inode {
        &mut *self.data.as_mut_ptr().cast()
    }

    pub fn mode(&self) -> u32 {
        unsafe { self.raw().i_mode as u32 }
    }

    pub fn set_mode(&mut self, mode: u32) {
        unsafe { self.raw_mut().i_mode = mode as u16 }
    }

    pub fn file_type(&self) -> u32 {
        self.mode() & sys::LINUX_S_IFMT
    }

    pub fn is_dir(&self) -> bool {
        self.file_type() == sys::LINUX_S_IFDIR
    }

    pub fn is_reg(&self) -> bool {
        self.file_type() == sys::LINUX_S_IFREG
    }

    pub fn is_symlink(&self) -> bool {
        self.file_type() == sys::LINUX_S_IFLNK
    }

    pub fn is_special(&self) -> bool {
        matches!(
            self.file_type(),
            sys::LINUX_S_IFIFO | sys::LINUX_S_IFCHR | sys::LINUX_S_IFBLK | sys::LINUX_S_IFSOCK
        )
    }

    pub fn uid(&self) -> u32 {
        unsafe { self.raw().i_uid as u32 | ((self.osd2_uid_high() as u32) << 16) }
    }

    pub fn gid(&self) -> u32 {
        unsafe { self.raw().i_gid as u32 | ((self.osd2_gid_high() as u32) << 16) }
    }

    fn osd2_uid_high(&self) -> u16 {
        // osd2.linux2.l_i_uid_high is at offset 120 within the base inode.
        if self.inode_size >= 128 {
            u16::from_le_bytes([self.data[120], self.data[121]])
        } else {
            0
        }
    }

    fn osd2_gid_high(&self) -> u16 {
        if self.inode_size >= 128 {
            u16::from_le_bytes([self.data[122], self.data[123]])
        } else {
            0
        }
    }

    pub fn set_uid(&mut self, uid: u32) {
        unsafe { self.raw_mut().i_uid = uid as u16 };
        if self.inode_size >= 128 {
            self.data[120..122].copy_from_slice(&((uid >> 16) as u16).to_le_bytes());
        }
    }

    pub fn set_gid(&mut self, gid: u32) {
        unsafe { self.raw_mut().i_gid = gid as u16 };
        if self.inode_size >= 128 {
            self.data[122..124].copy_from_slice(&((gid >> 16) as u16).to_le_bytes());
        }
    }

    pub fn links_count(&self) -> u16 {
        unsafe { self.raw().i_links_count }
    }

    pub fn set_links_count(&mut self, n: u16) {
        unsafe { self.raw_mut().i_links_count = n }
    }

    pub fn flags(&self) -> u32 {
        unsafe { self.raw().i_flags }
    }

    pub fn set_flags(&mut self, flags: u32) {
        unsafe { self.raw_mut().i_flags = flags }
    }

    pub fn size(&self) -> u64 {
        unsafe {
            let raw = self.raw();
            let mut size = raw.i_size as u64;
            if self.is_reg() {
                size |= (raw.i_size_high as u64) << 32;
            }
            size
        }
    }

    pub fn set_size(&mut self, size: u64) {
        unsafe {
            let raw = self.raw_mut();
            raw.i_size = size as u32;
            raw.i_size_high = (size >> 32) as u32;
        }
    }

    pub fn blocks(&self) -> u64 {
        unsafe { self.raw().i_blocks as u64 }
    }

    pub fn set_blocks(&mut self, blocks: u64) {
        unsafe { self.raw_mut().i_blocks = blocks as u32 }
    }

    fn extra_isize(&self) -> Option<usize> {
        if self.inode_size <= EXTRA_OFFSET {
            return None;
        }
        let isize = u16::from_le_bytes([
            self.data[EXTRA_ISIZE_OFFSET],
            self.data[EXTRA_ISIZE_OFFSET + 1],
        ]) as usize;
        if isize == 0 {
            None
        } else {
            Some(isize.min(self.inode_size - EXTRA_OFFSET))
        }
    }

    fn extra_u32(&self, off: usize) -> Option<u32> {
        let isize = self.extra_isize()?;
        if off + 4 <= EXTRA_OFFSET + isize {
            Some(u32::from_le_bytes(
                self.data[off..off + 4].try_into().unwrap(),
            ))
        } else {
            None
        }
    }

    fn set_extra_u32(&mut self, off: usize, value: u32) {
        if self.extra_isize().is_some() && off + 4 <= self.data.len() {
            self.data[off..off + 4].copy_from_slice(&value.to_le_bytes());
        }
    }

    fn unpack_time(&self, base_off: usize, extra_off: usize) -> Timestamp {
        let base = u32::from_le_bytes(self.data[base_off..base_off + 4].try_into().unwrap()) as i64;
        let (secs, nsecs) = match self.extra_u32(extra_off) {
            Some(extra) => {
                let epoch = (extra & 0x3) as i64;
                let nsecs = extra >> 2;
                (base | (epoch << 32), nsecs)
            }
            None => (base, 0),
        };
        Timestamp { secs, nsecs }
    }

    fn pack_time(&mut self, base_off: usize, extra_off: usize, ts: Timestamp) {
        let secs = ts.secs;
        self.data[base_off..base_off + 4].copy_from_slice(&(secs as u32).to_le_bytes());
        if self.extra_isize().is_some() {
            let epoch = ((secs >> 32) & 0x3) as u32;
            let extra = (ts.nsecs.min(999_999_999) << 2) | epoch;
            self.set_extra_u32(extra_off, extra);
        }
    }

    pub fn atime(&self) -> Timestamp {
        self.unpack_time(8, EXTRA_ATIME)
    }

    pub fn set_atime(&mut self, ts: Timestamp) {
        self.pack_time(8, EXTRA_ATIME, ts)
    }

    pub fn mtime(&self) -> Timestamp {
        self.unpack_time(16, EXTRA_MTIME)
    }

    pub fn set_mtime(&mut self, ts: Timestamp) {
        self.pack_time(16, EXTRA_MTIME, ts)
    }

    pub fn ctime(&self) -> Timestamp {
        self.unpack_time(12, EXTRA_CTIME)
    }

    pub fn set_ctime(&mut self, ts: Timestamp) {
        self.pack_time(12, EXTRA_CTIME, ts)
    }

    pub fn crtime(&self) -> Option<Timestamp> {
        self.extra_u32(EXTRA_CRTIME)?;
        Some(self.unpack_time(EXTRA_CRTIME, EXTRA_CRTIME_EXTRA))
    }

    pub fn set_crtime(&mut self, ts: Timestamp) {
        if self.extra_isize().is_some() {
            self.pack_time(EXTRA_CRTIME, EXTRA_CRTIME_EXTRA, ts);
        }
    }

    pub fn dtime(&self) -> u32 {
        unsafe { self.raw().i_dtime }
    }

    pub fn set_dtime(&mut self, t: u32) {
        unsafe { self.raw_mut().i_dtime = t }
    }

    /// Whether the inode uses extent-mapped blocks.
    pub fn uses_extents(&self) -> bool {
        self.flags() & sys::EXT4_EXTENTS_FL != 0
    }

    pub fn set_uses_extents(&mut self) {
        self.set_flags(self.flags() | sys::EXT4_EXTENTS_FL);
        // A fresh inode needs an empty but valid extent header in i_block
        // (magic 0xF30A, 0 entries, room for 4, depth 0, generation 0).
        // All zeros is not valid: e2fsck reports "corrupt extent header" for
        // files that never got a block.  Words are little-endian on disk.
        unsafe {
            let mut blk = [0u32; 15];
            blk[0] = u32::to_le(0xF30A);
            blk[1] = u32::to_le(4);
            self.raw_mut().i_block = blk;
        }
    }

    pub fn is_inline_data(&self) -> bool {
        self.flags() & sys::EXT4_INLINE_DATA_FL != 0
    }

    pub fn is_encrypted(&self) -> bool {
        const EXT4_ENCRYPT_FL: u32 = 0x800;
        self.flags() & EXT4_ENCRYPT_FL != 0
    }

    /// Target of a *fast* symlink (stored inside `i_block`).
    pub fn fast_symlink_target(&self) -> Option<Vec<u8>> {
        if !self.is_symlink() {
            return None;
        }
        let size = self.size() as usize;
        if size == 0 || size > 60 {
            return None;
        }
        Some(self.data[40..40 + size].to_vec())
    }

    pub fn set_fast_symlink_target(&mut self, target: &[u8]) {
        let n = target.len().min(60);
        self.data[40..100].fill(0);
        self.data[40..40 + n].copy_from_slice(&target[..n]);
        self.set_size(n as u64);
    }

    /// Block pointers (or inline symlink data) as the raw `i_block` words.
    pub fn i_block(&self) -> [u32; 15] {
        unsafe { self.raw().i_block }
    }

    pub fn inode_size(&self) -> usize {
        self.inode_size
    }

    pub fn set_inode_size(&mut self, size: usize) {
        self.inode_size = size;
        self.data.resize(size.max(128), 0);
    }
}

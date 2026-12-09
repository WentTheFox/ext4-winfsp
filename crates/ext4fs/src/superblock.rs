//! Reading the ext4 superblock directly from the backend, before libext2fs is
//! involved.  This is what `ext4win info` and `ext4win list` use, and what the
//! mount-time safety gate is based on.

use crate::error::{Error, Result};
use crate::io::Backend;

pub const SUPERBLOCK_OFFSET: u64 = 1024;
pub const SUPERBLOCK_SIZE: usize = 1024;
pub const EXT2_SUPER_MAGIC: u16 = 0xEF53;

// s_feature_compat
pub const COMPAT_HAS_JOURNAL: u32 = 0x4;
pub const COMPAT_ORPHAN_FILE: u32 = 0x1000;
// s_feature_incompat
pub const INCOMPAT_RECOVER: u32 = 0x4;
pub const INCOMPAT_JOURNAL_DEV: u32 = 0x8;
pub const INCOMPAT_META_BG: u32 = 0x10;
pub const INCOMPAT_EXTENTS: u32 = 0x40;
pub const INCOMPAT_64BIT: u32 = 0x80;
pub const INCOMPAT_MMP: u32 = 0x100;
pub const INCOMPAT_FLEX_BG: u32 = 0x200;
pub const INCOMPAT_EA_INODE: u32 = 0x400;
pub const INCOMPAT_CSUM_SEED: u32 = 0x2000;
pub const INCOMPAT_LARGEDIR: u32 = 0x4000;
pub const INCOMPAT_INLINE_DATA: u32 = 0x8000;
pub const INCOMPAT_ENCRYPT: u32 = 0x10000;
pub const INCOMPAT_CASEFOLD: u32 = 0x20000;
// s_feature_ro_compat
pub const RO_COMPAT_SPARSE_SUPER: u32 = 0x1;
pub const RO_COMPAT_LARGE_FILE: u32 = 0x2;
pub const RO_COMPAT_BTREE_DIR: u32 = 0x4;
pub const RO_COMPAT_HUGE_FILE: u32 = 0x8;
pub const RO_COMPAT_GDT_CSUM: u32 = 0x10;
pub const RO_COMPAT_DIR_NLINK: u32 = 0x20;
pub const RO_COMPAT_EXTRA_ISIZE: u32 = 0x40;
pub const RO_COMPAT_QUOTA: u32 = 0x100;
pub const RO_COMPAT_BIGALLOC: u32 = 0x200;
pub const RO_COMPAT_METADATA_CSUM: u32 = 0x400;
pub const RO_COMPAT_READONLY: u32 = 0x1000;
pub const RO_COMPAT_PROJECT: u32 = 0x2000;
pub const RO_COMPAT_VERITY: u32 = 0x8000;

/// `ext2fs_open` (and our gate) expect the filesystem to be clean.
pub const EXT2_VALID_FS: u16 = 1;
pub const EXT2_ERRORS_CONTINUE: u16 = 1;
pub const EXT2_ERRORS_RO: u16 = 2;
pub const EXT2_ERRORS_PANIC: u16 = 3;

/// A decoded superblock, limited to the fields the driver needs before it
/// opens the filesystem through libext2fs.
#[derive(Debug, Clone, Default)]
pub struct Superblock {
    pub inodes_count: u32,
    pub blocks_count: u64,
    pub free_blocks_count: u64,
    pub free_inodes_count: u32,
    pub first_data_block: u32,
    pub block_size: u32,
    pub blocks_per_group: u32,
    pub inodes_per_group: u32,
    pub mount_time: u32,
    pub write_time: u32,
    pub mount_count: u16,
    pub max_mount_count: u16,
    pub magic: u16,
    pub state: u16,
    pub errors: u16,
    pub last_check: u32,
    pub check_interval: u32,
    pub creator_os: u32,
    pub rev_level: u32,
    pub inode_size: u16,
    pub feature_compat: u32,
    pub feature_incompat: u32,
    pub feature_ro_compat: u32,
    pub uuid: [u8; 16],
    pub volume_name: String,
    pub last_mounted: String,
}

impl Superblock {
    pub fn parse(buf: &[u8; SUPERBLOCK_SIZE]) -> Result<Self> {
        let magic = u16::from_le_bytes([buf[0x38], buf[0x39]]);
        if magic != EXT2_SUPER_MAGIC {
            return Err(Error::Invalid(format!(
                "not an ext2/3/4 filesystem (magic 0x{magic:04x} at offset 0x438)"
            )));
        }
        let log_block_size = u32::from_le_bytes(buf[0x18..0x1C].try_into().unwrap());
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&buf[0x68..0x78]);
        let mut sb = Superblock {
            inodes_count: le32(buf, 0x00),
            blocks_count: le32(buf, 0x04) as u64,
            free_blocks_count: le32(buf, 0x0C) as u64,
            free_inodes_count: le32(buf, 0x10),
            first_data_block: le32(buf, 0x14),
            block_size: 1024u32 << log_block_size.min(6),
            blocks_per_group: le32(buf, 0x20),
            inodes_per_group: le32(buf, 0x28),
            mount_time: le32(buf, 0x2C),
            write_time: le32(buf, 0x30),
            mount_count: le16(buf, 0x34),
            max_mount_count: le16(buf, 0x36),
            magic,
            state: le16(buf, 0x3A),
            errors: le16(buf, 0x3C),
            last_check: le32(buf, 0x40),
            check_interval: le32(buf, 0x44),
            creator_os: le32(buf, 0x48),
            rev_level: le32(buf, 0x4C),
            inode_size: le16(buf, 0x58),
            feature_compat: le32(buf, 0x5C),
            feature_incompat: le32(buf, 0x60),
            feature_ro_compat: le32(buf, 0x64),
            uuid,
            volume_name: c_string(&buf[0x78..0x88]),
            last_mounted: c_string(&buf[0x88..0xC8]),
            ..Default::default()
        };
        if sb.feature_incompat & INCOMPAT_64BIT != 0 {
            let hi = le32(buf, 0x150);
            sb.blocks_count |= (hi as u64) << 32;
            let hi = le32(buf, 0x154);
            sb.free_blocks_count |= (hi as u64) << 32;
        }
        Ok(sb)
    }

    pub fn needs_recovery(&self) -> bool {
        self.feature_incompat & INCOMPAT_RECOVER != 0
    }

    pub fn is_clean(&self) -> bool {
        self.state & EXT2_VALID_FS != 0
    }

    pub fn has_journal(&self) -> bool {
        self.feature_compat & COMPAT_HAS_JOURNAL != 0
    }

    pub fn uuid_string(&self) -> String {
        let u = self.uuid;
        format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            u[0], u[1], u[2], u[3], u[4], u[5], u[6], u[7], u[8], u[9], u[10], u[11], u[12],
            u[13], u[14], u[15]
        )
    }

    /// Human-readable feature list, like `dumpe2fs` prints.
    pub fn feature_strings(&self) -> Vec<&'static str> {
        const INCOMPAT: &[(u32, &str)] = &[
            (0x1, "compression"),
            (0x2, "filetype"),
            (INCOMPAT_RECOVER, "needs_recovery"),
            (INCOMPAT_JOURNAL_DEV, "journal_dev"),
            (INCOMPAT_META_BG, "meta_bg"),
            (0x40, "extent"),
            (INCOMPAT_64BIT, "64bit"),
            (INCOMPAT_MMP, "mmp"),
            (INCOMPAT_FLEX_BG, "flex_bg"),
            (INCOMPAT_EA_INODE, "ea_inode"),
            (0x1000, "dirdata"),
            (INCOMPAT_CSUM_SEED, "metadata_csum_seed"),
            (INCOMPAT_LARGEDIR, "large_dir"),
            (INCOMPAT_INLINE_DATA, "inline_data"),
            (INCOMPAT_ENCRYPT, "encrypt"),
            (INCOMPAT_CASEFOLD, "casefold"),
        ];
        const RO_COMPAT: &[(u32, &str)] = &[
            (RO_COMPAT_SPARSE_SUPER, "sparse_super"),
            (RO_COMPAT_LARGE_FILE, "large_file"),
            (RO_COMPAT_BTREE_DIR, "dir_index"),
            (RO_COMPAT_HUGE_FILE, "huge_file"),
            (RO_COMPAT_GDT_CSUM, "uninit_bg"),
            (RO_COMPAT_DIR_NLINK, "dir_nlink"),
            (RO_COMPAT_EXTRA_ISIZE, "extra_isize"),
            (RO_COMPAT_QUOTA, "quota"),
            (RO_COMPAT_BIGALLOC, "bigalloc"),
            (RO_COMPAT_METADATA_CSUM, "metadata_csum"),
            (RO_COMPAT_READONLY, "read-only"),
            (RO_COMPAT_PROJECT, "project"),
            (RO_COMPAT_VERITY, "verity"),
        ];
        const COMPAT: &[(u32, &str)] = &[
            (0x1, "dir_prealloc"),
            (0x2, "imagic_inodes"),
            (COMPAT_HAS_JOURNAL, "has_journal"),
            (0x8, "ext_attr"),
            (0x10, "resize_inode"),
            (0x20, "dir_index"),
            (0x40, "lazy_bg"),
            (0x80, "exclude_inode"),
            (0x100, "exclude_bitmap"),
            (0x200, "sparse_super2"),
            (0x400, "fast_commit"),
            (0x800, "stable_inodes"),
            (COMPAT_ORPHAN_FILE, "orphan_file"),
        ];
        let mut out = Vec::new();
        for (bit, name) in COMPAT {
            if self.feature_compat & bit != 0 {
                out.push(*name);
            }
        }
        for (bit, name) in INCOMPAT {
            if self.feature_incompat & bit != 0 {
                out.push(*name);
            }
        }
        for (bit, name) in RO_COMPAT {
            if self.feature_ro_compat & bit != 0 {
                out.push(*name);
            }
        }
        out
    }
}

/// Read and decode the primary superblock.
pub fn read_superblock(backend: &mut dyn Backend) -> Result<Superblock> {
    let mut buf = [0u8; SUPERBLOCK_SIZE];
    backend
        .read_exact_at(SUPERBLOCK_OFFSET, &mut buf)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                Error::Invalid("file is too small to contain an ext4 superblock".into())
            } else {
                Error::Io(e)
            }
        })?;
    Superblock::parse(&buf)
}

fn le16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn le32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn c_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

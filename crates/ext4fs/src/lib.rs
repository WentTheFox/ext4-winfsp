//! A safe, serialized Rust interface to libext2fs, plus a Windows-friendly
//! block backend and a libext2fs `io_manager` that routes I/O through it.
//!
//! The driver crate (`ext4-winfsp`) owns exactly one [`Fs`] and serializes
//! every operation through a mutex, because libext2fs has no locking of its
//! own.

pub mod error;
pub mod fs;
pub mod inode;
pub mod io;
pub mod iomanager;
pub mod journal;
pub mod parttab;
pub mod superblock;

pub use error::{Error, Result};
pub use fs::{DirEntry, Ext2File, Fs, MountDecision, MountOptions};
pub use inode::{Inode, Timestamp};
pub use io::{Backend, FileBackend, IoStats, MemBackend, SliceBackend, StatsBackend};
pub use parttab::{Partition, TableKind};
pub use superblock::Superblock;

#[cfg(windows)]
pub use io::DiskBackend;

/// Build a zero-filled in-memory image, for tests that do not want to shell
/// out to `mke2fs`.
pub fn empty_image(size: u64) -> MemBackend {
    MemBackend::new(vec![0u8; size as usize])
}

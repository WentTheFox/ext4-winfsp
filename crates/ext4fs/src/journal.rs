//! Writing JBD2 transactions for ext3/ext4 journals.
//!
//! libext2fs ships journal *replay* (e2fsprogs builds `debugfs/journal.c`,
//! `e2fsck/recovery.c` and `e2fsck/revoke.c` into fuse2fs) but has no public
//! API for writing a transaction, so this module implements the small writer
//! side of the protocol.  Replay is delegated to libext2fs; see
//! [`crate::fs::Fs::open`].
//!
//! The writer works in a deliberately simple way: every transaction is
//! committed to the log and then immediately checkpointed to its final
//! location, so the log never holds more than one transaction.  That removes
//! the need for revoke records and for a log ring buffer, while still leaving
//! the filesystem recoverable if the process dies in the middle of the
//! checkpoint: the log contains a complete transaction and the journal
//! superblock points at it.
//!
//! The invariants the format itself requires are:
//!
//! * descriptor, data and commit blocks carry the transaction sequence number;
//! * a data block whose first four bytes look like the journal magic is
//!   escaped (those bytes are zeroed and the tag has `JBD2_FLAG_ESCAPE`);
//! * tags after the first one in a descriptor set `JBD2_FLAG_SAME_UUID`, the
//!   first one is followed by the journal UUID;
//! * with journal checksums enabled (csum v2/v3), the descriptor, each tag and
//!   the commit block carry CRC32C values seeded with the journal UUID;
//! * the journal superblock is written last, pointing `s_start` at the first
//!   block of the transaction and `s_sequence` at its id, before any of the
//!   transaction is checkpointed.

use std::io;

use ext2fs_sys as sys;

use crate::io::{Backend, BlockWriter};

const JBD2_MAGIC: u32 = 0xc03b_3998;
const JBD2_DESCRIPTOR_BLOCK: u32 = 1;
const JBD2_COMMIT_BLOCK: u32 = 2;
const JBD2_SUPERBLOCK_V1: u32 = 3;
const JBD2_SUPERBLOCK_V2: u32 = 4;

const FLAG_ESCAPE: u16 = 1;
const FLAG_SAME_UUID: u16 = 2;
const FLAG_LAST_TAG: u16 = 8;

const FEATURE_COMPAT_CHECKSUM: u32 = 0x1;
const FEATURE_INCOMPAT_64BIT: u32 = 0x2;
const FEATURE_INCOMPAT_CSUM_V2: u32 = 0x8;
const FEATURE_INCOMPAT_CSUM_V3: u32 = 0x10;

/// Incompat bit the filesystem superblock carries while the log may need
/// replay.  Kept in step with `superblock::INCOMPAT_RECOVER`.
pub const FS_FEATURE_RECOVER: u32 = 0x4;

/// Offsets inside `journal_superblock_t` (all fields big-endian).
mod sb {
    pub const MAXLEN: usize = 0x10;
    pub const FIRST: usize = 0x14;
    pub const SEQUENCE: usize = 0x18;
    pub const START: usize = 0x1c;
    pub const FEATURE_COMPAT: usize = 0x24;
    pub const FEATURE_INCOMPAT: usize = 0x28;
    pub const UUID: usize = 0x30;
    pub const CHECKSUM_TYPE: usize = 0x50;
    pub const CHECKSUM: usize = 0xfc;
    pub const SIZE: usize = 0x400;
}

/// On-disk tag layout, which depends on the journal's feature bits.  The
/// widths match `journal_tag_bytes()` in kernel-jbd.h.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagFormat {
    /// 8 bytes: blocknr, flags.
    Bits32,
    /// 12 bytes: blocknr, flags, blocknr_high.
    Bits64,
    /// 10 bytes: blocknr, checksum (16-bit), flags.
    Csum2_32,
    /// 14 bytes: blocknr, checksum (16-bit), flags, blocknr_high.
    Csum2_64,
    /// 16 bytes: blocknr, flags (stored as a 32-bit word, value in the low
    /// half like the kernel), blocknr_high, checksum (32-bit).
    Csum3,
}

impl TagFormat {
    fn bytes(self) -> usize {
        match self {
            TagFormat::Bits32 => 8,
            TagFormat::Bits64 => 12,
            TagFormat::Csum2_32 => 10,
            TagFormat::Csum2_64 => 14,
            TagFormat::Csum3 => 16,
        }
    }

    fn csum(self) -> Option<u8> {
        match self {
            TagFormat::Csum2_32 | TagFormat::Csum2_64 => Some(2),
            TagFormat::Csum3 => Some(4),
            _ => None,
        }
    }
}

/// How much checkpoint work a backend may hold back before it must be written.
const MAX_DEFERRED_BYTES: usize = 16 << 20;

/// A parsed, writable journal.
#[derive(Debug)]
pub struct Journal {
    blocksize: u32,
    uuid: [u8; 16],
    /// First log block (blocks before it hold the journal superblock).
    first: u64,
    /// Total blocks in the journal inode.
    maxlen: u64,
    /// Id of the next transaction.
    sequence: u32,
    /// Where the next transaction's log blocks go.  Transactions are laid
    /// out one after another instead of all starting at `first`: reusing the
    /// start of the log would overwrite the previous (already checkpointed)
    /// transaction while the journal superblock still points at it, and a
    /// power cut could then leave its old commit record next to the new
    /// transaction's data blocks, which recovery would replay as garbage.
    head: u64,
    tags: TagFormat,
    csum_seed: u32,
    /// The journal superblock, kept up to date and written back on commit.
    superblock: Vec<u8>,
    /// Journal-relative block number to filesystem block number.
    map: Vec<u64>,
    /// Filesystem blocks the transactions still pointed at by the journal
    /// superblock carry.  Only meaningful while `live_unknown` is false.
    live_blocks: std::collections::HashSet<u64>,
    /// The log was already live when it was opened, so what it holds is not
    /// known.
    live_unknown: bool,
}

impl Journal {
    /// Parse the journal superblock and remember how its blocks are mapped.
    ///
    /// `superblock` must be the first block of the journal inode and `map`
    /// must contain `maxlen` filesystem block numbers.
    pub fn new(blocksize: u32, superblock: Vec<u8>, map: Vec<u64>) -> io::Result<Self> {
        let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg.to_string());
        if blocksize < 1024 || superblock.len() < sb::SIZE {
            return Err(invalid("journal superblock is too small"));
        }
        if be32(&superblock, 0) != JBD2_MAGIC {
            return Err(invalid("journal superblock magic is missing"));
        }
        let blocktype = be32(&superblock, 4);
        if blocktype != JBD2_SUPERBLOCK_V2 && blocktype != JBD2_SUPERBLOCK_V1 {
            return Err(invalid("journal superblock has an unknown version"));
        }
        if be32(&superblock, 0x0c) != blocksize {
            return Err(invalid("journal block size does not match the filesystem"));
        }
        let compat = be32(&superblock, sb::FEATURE_COMPAT);
        if compat & FEATURE_COMPAT_CHECKSUM != 0 {
            // Checksum v1 is ancient and uses a different (transaction-wide)
            // scheme; refusing to write it is better than guessing.
            return Err(invalid("journal uses the unsupported checksum v1 format"));
        }
        let incompat = be32(&superblock, sb::FEATURE_INCOMPAT);
        let tags = if incompat & FEATURE_INCOMPAT_CSUM_V3 != 0 {
            TagFormat::Csum3
        } else if incompat & FEATURE_INCOMPAT_CSUM_V2 != 0 {
            if incompat & FEATURE_INCOMPAT_64BIT != 0 {
                TagFormat::Csum2_64
            } else {
                TagFormat::Csum2_32
            }
        } else if incompat & FEATURE_INCOMPAT_64BIT != 0 {
            TagFormat::Bits64
        } else {
            TagFormat::Bits32
        };

        let maxlen = be32(&superblock, sb::MAXLEN) as u64;
        let first = be32(&superblock, sb::FIRST) as u64;
        let sequence = be32(&superblock, sb::SEQUENCE);
        if maxlen < 8 || first == 0 || first >= maxlen {
            return Err(invalid("journal geometry is invalid"));
        }
        if map.len() < maxlen as usize || map.iter().take(maxlen as usize).any(|&b| b == 0) {
            return Err(invalid("journal blocks could not be mapped"));
        }

        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&superblock[sb::UUID..sb::UUID + 16]);
        let csum_seed = if tags.csum().is_some() {
            crc32c(!0, &uuid)
        } else {
            0
        };

        let journal = Journal {
            blocksize,
            uuid,
            first,
            maxlen,
            sequence,
            head: first,
            tags,
            csum_seed,
            live_unknown: be32(&superblock, sb::START) != 0,
            superblock,
            map,
            live_blocks: std::collections::HashSet::new(),
        };
        if journal.tags.csum().is_some() {
            let provided = be32(&journal.superblock, sb::CHECKSUM);
            let computed = journal.superblock_csum();
            if provided != computed {
                return Err(invalid("journal superblock checksum is invalid"));
            }
            if journal.superblock[sb::CHECKSUM_TYPE] != 4 {
                return Err(invalid("journal uses an unsupported checksum type"));
            }
        }
        Ok(journal)
    }

    pub fn sequence(&self) -> u32 {
        self.sequence
    }

    /// Maximum number of blocks that can be stored in one transaction.
    fn blocks_per_transaction(&self) -> usize {
        let per_desc = self.tags_per_descriptor();
        if per_desc == 0 {
            return 0;
        }
        let usable = (self.maxlen - self.first) as usize;
        if usable < 2 {
            return 0;
        }
        // Each data block costs one log block; every `per_desc` blocks add a
        // descriptor block; the commit block takes one more.
        let per = per_desc;
        let mut n = (usable - 1) * per / (per + 1);
        while n + n.div_ceil(per) + 1 > usable {
            n -= 1;
        }
        n
    }

    fn tags_per_descriptor(&self) -> usize {
        let bs = self.blocksize as usize;
        let tail = self.tags.csum().map_or(0, |_| 4);
        // 12-byte header, space for the trailing checksum, and the UUID that
        // follows the first tag.
        (bs - 12 - tail - 16) / self.tags.bytes()
    }

    /// Write `blocks` as one or more committed transactions and checkpoint
    /// them.  `blocks` is a list of (filesystem block, contents) pairs.
    ///
    /// `crash_after_commit` is a test hook: it stops after the log entry is
    /// durable, leaving the checkpoint undone, exactly as a crash would.
    pub fn commit(
        &mut self,
        backend: &mut dyn Backend,
        blocks: &[(u64, Vec<u8>)],
        crash_after_commit: bool,
    ) -> io::Result<()> {
        if blocks.is_empty() {
            return Ok(());
        }
        let per_trans = self.blocks_per_transaction();
        if per_trans == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "journal is too small for a transaction",
            ));
        }
        for chunk in blocks.chunks(per_trans) {
            self.commit_one(backend, chunk, crash_after_commit)?;
        }
        Ok(())
    }

    fn commit_one(
        &mut self,
        backend: &mut dyn Backend,
        blocks: &[(u64, Vec<u8>)],
        crash_after_commit: bool,
    ) -> io::Result<()> {
        let bs = self.blocksize as usize;
        let tid = self.sequence;

        // Make room: the transaction needs its descriptors, its data blocks
        // and a commit block, contiguously.  When it would run off the end of
        // the log, empty the log (everything before this point is already
        // checkpointed and durable) and start again from the beginning.
        let descriptors = blocks.len().div_ceil(self.tags_per_descriptor());
        let needed = (blocks.len() + descriptors + 1) as u64;
        if self.head + needed > self.maxlen {
            self.mark_empty(backend)?;
        }
        let start = self.head;
        let mut log = start;
        // Log blocks are contiguous in the inode, so the whole transaction
        // body usually leaves as a handful of large writes.
        let mut log_writer = BlockWriter::new(backend, self.blocksize);

        // 1. Descriptor and data blocks.
        for group in blocks.chunks(self.tags_per_descriptor()) {
            let mut desc = vec![0u8; bs];
            put_be32(&mut desc, 0, JBD2_MAGIC);
            put_be32(&mut desc, 4, JBD2_DESCRIPTOR_BLOCK);
            put_be32(&mut desc, 8, tid);

            let mut off = 12;
            let mut escaped: Vec<bool> = Vec::with_capacity(group.len());
            for (i, (block, data)) in group.iter().enumerate() {
                let mut flags = 0u16;
                if i > 0 {
                    flags |= FLAG_SAME_UUID;
                }
                if i + 1 == group.len() {
                    flags |= FLAG_LAST_TAG;
                }
                let escape = data.len() >= 4 && data[0..4] == JBD2_MAGIC.to_be_bytes();
                if escape {
                    flags |= FLAG_ESCAPE;
                }
                escaped.push(escape);
                self.write_tag(&mut desc, off, *block, flags, data, tid);
                off += self.tags.bytes();
                if i == 0 {
                    desc[off..off + 16].copy_from_slice(&self.uuid);
                    off += 16;
                }
            }
            self.set_block_csum(&mut desc);
            log_writer.push(self.map[log as usize], &desc)?;
            log += 1;

            for ((_, data), escape) in group.iter().zip(escaped.iter()) {
                if *escape {
                    let mut buf = data.clone();
                    buf[0..4].fill(0);
                    log_writer.push(self.map[log as usize], &buf)?;
                } else {
                    log_writer.push(self.map[log as usize], data)?;
                }
                log += 1;
            }
        }
        log_writer.flush()?;

        // The transaction body must reach the disk before its commit record.
        backend.flush()?;

        // 2. Commit block.
        let mut commit = vec![0u8; bs];
        put_be32(&mut commit, 0, JBD2_MAGIC);
        put_be32(&mut commit, 4, JBD2_COMMIT_BLOCK);
        put_be32(&mut commit, 8, tid);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        commit[48..56].copy_from_slice(&now.to_be_bytes());
        if self.tags.csum().is_some() {
            commit[16..20].fill(0);
            let csum = crc32c(self.csum_seed, &commit);
            commit[16..20].copy_from_slice(&csum.to_be_bytes());
        }
        write_block(backend, self.map[log as usize], &commit, bs)?;

        // 3. Point the journal at the transaction before checkpointing it, so
        //    a crash during the checkpoint is recoverable.  When the log is
        //    already live, this transaction directly follows the previous one
        //    and recovery will find it from the existing start; only a log
        //    that was empty (or whose contents are unknown) needs repointing.
        if be32(&self.superblock, sb::START) == 0 || self.live_unknown {
            put_be32(&mut self.superblock, sb::SEQUENCE, tid);
            put_be32(&mut self.superblock, sb::START, start as u32);
            self.superblock_csum_set();
            write_block(
                backend,
                self.map[0],
                &self.superblock,
                self.superblock.len(),
            )?;
            self.live_unknown = false;
        }
        backend.flush()?;

        if crash_after_commit {
            return Err(io::Error::other("simulated crash before checkpoint"));
        }

        // 4. Checkpoint, then make it durable before the log is reused.  A
        //    backend that can hold the blocks does so, and the copy home
        //    happens once for many transactions (see `Overlay`).
        if backend.defer(blocks) {
            self.live_blocks.extend(blocks.iter().map(|(b, _)| *b));
            self.sequence = tid.wrapping_add(1);
            self.head = log + 1;
            if backend.deferred_bytes() >= MAX_DEFERRED_BYTES {
                backend.checkpoint()?;
            }
            return Ok(());
        }
        let mut checkpoint = BlockWriter::new(backend, self.blocksize);
        for (block, data) in blocks {
            checkpoint.push(*block, data)?;
        }
        checkpoint.flush()?;
        backend.flush()?;

        self.live_blocks.extend(blocks.iter().map(|(b, _)| *b));
        self.sequence = tid.wrapping_add(1);
        // `log` is the commit block; the next transaction follows it.
        self.head = log + 1;
        Ok(())
    }

    /// Does the journal superblock still point at a transaction?  After a
    /// commit it does, even once that transaction has been checkpointed.
    pub fn is_live(&self) -> bool {
        be32(&self.superblock, sb::START) != 0
    }

    /// Empty the log if it still points at an already-checkpointed
    /// transaction.
    ///
    /// Recovery replays whatever the log holds, and a replay is only
    /// harmless while every block in it still has the role it had when it was
    /// journalled.  File contents are written in place without a journal
    /// record, so once one of them lands on a block that an old transaction
    /// journalled as metadata (a freed directory or extent block, say), a
    /// crash would let recovery overwrite the new file contents with that old
    /// metadata.  jbd2 uses revoke records for this; emptying the log before
    /// the first in-place data write achieves the same without them.
    ///
    /// Only blocks a live transaction carries can be replayed over new data,
    /// so the log is left alone (saving a write and a flush, each of which
    /// costs ~100 ms on a USB stick) unless one of `targets` is among them.
    pub fn empty_if_live(
        &mut self,
        backend: &mut dyn Backend,
        mut targets: impl Iterator<Item = u64>,
    ) -> io::Result<()> {
        if !self.is_live() {
            return Ok(());
        }
        if self.live_unknown || targets.any(|b| self.live_blocks.contains(&b)) {
            self.mark_empty(backend)?;
        }
        Ok(())
    }

    /// Mark the log empty (clean unmount): the last transaction is fully
    /// checkpointed and the next one gets a fresh id.
    pub fn mark_empty(&mut self, backend: &mut dyn Backend) -> io::Result<()> {
        // Everything the log still covers has to be home before it is dropped.
        backend.checkpoint()?;
        put_be32(&mut self.superblock, sb::SEQUENCE, self.sequence);
        put_be32(&mut self.superblock, sb::START, 0);
        self.superblock_csum_set();
        write_block(
            backend,
            self.map[0],
            &self.superblock,
            self.superblock.len(),
        )?;
        backend.flush()?;
        self.head = self.first;
        self.live_blocks.clear();
        self.live_unknown = false;
        Ok(())
    }

    fn write_tag(
        &self,
        desc: &mut [u8],
        off: usize,
        block: u64,
        flags: u16,
        data: &[u8],
        tid: u32,
    ) {
        let tag = &mut desc[off..off + self.tags.bytes()];
        tag.fill(0);
        put_be32(tag, 0, block as u32);
        match self.tags {
            TagFormat::Csum3 => {
                // The kernel writes t_flags as a 32-bit word; the low 16 bits
                // are the flags, which is exactly what e2fsprogs' recovery
                // reads as a 16-bit field at offset 6.
                put_be32(tag, 4, flags as u32);
                put_be32(tag, 8, (block >> 32) as u32);
            }
            TagFormat::Csum2_64 => {
                put_be16(tag, 6, flags);
                put_be32(tag, 8, (block >> 32) as u32);
            }
            TagFormat::Csum2_32 | TagFormat::Bits32 => put_be16(tag, 6, flags),
            TagFormat::Bits64 => {
                put_be16(tag, 6, flags);
                put_be32(tag, 8, (block >> 32) as u32);
            }
        }
        match self.tags.csum() {
            Some(2) => {
                let mut csum = crc32c(self.csum_seed, &tid.to_be_bytes());
                csum = crc32c(csum, data);
                put_be16(tag, 4, csum as u16);
            }
            Some(4) => {
                let mut csum = crc32c(self.csum_seed, &tid.to_be_bytes());
                csum = crc32c(csum, data);
                put_be32(tag, 12, csum);
            }
            _ => {}
        }
    }

    /// Descriptor/revoke block checksum, stored in the last four bytes.
    fn set_block_csum(&self, block: &mut [u8]) {
        if self.tags.csum().is_none() {
            return;
        }
        let end = block.len();
        block[end - 4..].fill(0);
        let csum = crc32c(self.csum_seed, block);
        block[end - 4..].copy_from_slice(&csum.to_be_bytes());
    }

    fn superblock_csum(&self) -> u32 {
        let mut copy = self.superblock[..sb::SIZE].to_vec();
        copy[sb::CHECKSUM..sb::CHECKSUM + 4].fill(0);
        crc32c(!0, &copy)
    }

    fn superblock_csum_set(&mut self) {
        if self.tags.csum().is_none() {
            return;
        }
        let csum = self.superblock_csum();
        self.superblock[sb::CHECKSUM..sb::CHECKSUM + 4].copy_from_slice(&csum.to_be_bytes());
    }
}

fn write_block(backend: &mut dyn Backend, block: u64, data: &[u8], bs: usize) -> io::Result<()> {
    if data.len() != bs {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "journal block has the wrong size",
        ));
    }
    backend.write_all_at(block * bs as u64, data)
}

fn crc32c(seed: u32, data: &[u8]) -> u32 {
    unsafe { sys::ext2fs_crc32c_le(seed, data.as_ptr(), data.len()) }
}

fn be32(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn put_be32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_be_bytes());
}

fn put_be16(buf: &mut [u8], off: usize, value: u16) {
    buf[off..off + 2].copy_from_slice(&value.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn journal(blocksize: u32, incompat: u32) -> Journal {
        let mut sb = vec![0u8; blocksize as usize];
        put_be32(&mut sb, 0, JBD2_MAGIC);
        put_be32(&mut sb, 4, JBD2_SUPERBLOCK_V2);
        put_be32(&mut sb, 0x0c, blocksize);
        put_be32(&mut sb, sb::MAXLEN, 64);
        put_be32(&mut sb, sb::FIRST, 1);
        put_be32(&mut sb, sb::SEQUENCE, 7);
        put_be32(&mut sb, sb::FEATURE_INCOMPAT, incompat);
        sb[sb::UUID..sb::UUID + 16].copy_from_slice(&[0x11; 16]);
        if incompat & FEATURE_INCOMPAT_CSUM_V3 != 0 {
            sb[sb::CHECKSUM_TYPE] = 4;
            let mut copy = sb[..sb::SIZE].to_vec();
            copy[sb::CHECKSUM..sb::CHECKSUM + 4].fill(0);
            let csum = crc32c(!0, &copy);
            sb[sb::CHECKSUM..sb::CHECKSUM + 4].copy_from_slice(&csum.to_be_bytes());
        }
        Journal::new(blocksize, sb, (100..164).collect()).unwrap()
    }

    #[test]
    fn tag_sizes_match_jbd2() {
        assert_eq!(TagFormat::Bits32.bytes(), 8);
        assert_eq!(TagFormat::Bits64.bytes(), 12);
        assert_eq!(TagFormat::Csum2_32.bytes(), 10);
        assert_eq!(TagFormat::Csum2_64.bytes(), 14);
        assert_eq!(TagFormat::Csum3.bytes(), 16);
    }

    #[test]
    fn parses_supported_feature_sets() {
        for incompat in [0, FEATURE_INCOMPAT_64BIT, FEATURE_INCOMPAT_CSUM_V3] {
            let _ = journal(1024, incompat);
        }
    }

    #[test]
    fn rejects_bad_magic() {
        let mut sb = vec![0u8; 1024];
        put_be32(&mut sb, 0, 0);
        assert!(Journal::new(1024, sb, vec![1; 64]).is_err());
    }

    #[test]
    fn transaction_capacity_fits_the_log() {
        let j = journal(1024, 0);
        let n = j.blocks_per_transaction();
        assert!(n > 0);
        let desc = n.div_ceil(j.tags_per_descriptor());
        assert!(n + desc < (j.maxlen - j.first) as usize);
    }
}

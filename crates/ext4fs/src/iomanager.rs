//! A libext2fs `io_manager` implemented in Rust over a [`Backend`].
//!
//! libext2fs reaches the disk only through this vtable, so the C side needs
//! no Windows-specific code and every byte that hits the device goes through
//! Rust.  The semantics deliberately mirror `unix_io.c`:
//!
//! * `read_blk`/`write_blk` with a *negative* `count` mean "access `-count`
//!   bytes at offset `block * block_size`" (openfs.c reads the superblock that
//!   way before the real block size is known);
//! * a short transfer is an error, not a partial success.
//!
//! The channel also carries the write-back state: when a journal is
//! configured, writes are collected in a transaction and handed to
//! [`crate::journal::Journal`] on commit instead of going straight to the
//! device.  Reads see the pending blocks, so libext2fs never observes stale
//! metadata.
//!
//! libext2fs is not thread-safe, so the channel and its backend are only
//! touched while the caller holds the single `Fs` mutex.

use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_ulong, c_void, CStr, CString};
use std::io;
use std::sync::{Mutex, OnceLock};

use ext2fs_sys as sys;

use crate::error::Errcode;
use crate::io::{Backend, BlockWriter};
use crate::journal::Journal;

/// The `name` we pass to `ext2fs_open2` encodes the registry slot holding the
/// backend for this mount.  libext2fs copies the string into `fs->device_name`,
/// which keeps error messages meaningful.
const PREFIX: &str = "ext4-winfsp:";

/// Incompat feature bit marking a log that may still need replay.
const FS_FEATURE_RECOVER: u32 = 0x4;

struct Registry {
    next_id: u64,
    backends: BTreeMap<u64, Box<dyn Backend>>,
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        Mutex::new(Registry {
            next_id: 1,
            backends: BTreeMap::new(),
        })
    })
}

/// Hand a backend to the io_manager before calling `ext2fs_open2`.
///
/// Returns the id and the `device_name` to pass to libext2fs.  If opening
/// fails, the caller must call [`unregister`] to get the backend back (and
/// drop it).
pub fn register(backend: Box<dyn Backend>) -> (u64, String) {
    let mut reg = registry().lock().unwrap();
    let id = reg.next_id;
    reg.next_id += 1;
    reg.backends.insert(id, backend);
    (id, format!("{PREFIX}{id}"))
}

/// Remove a backend from the registry, whether or not libext2fs consumed it.
pub fn unregister(id: u64) -> Option<Box<dyn Backend>> {
    registry().lock().unwrap().backends.remove(&id)
}

/// The device, plus the metadata blocks whose write to their home location is
/// being put off.
///
/// A committed transaction is durable once its log entry is on disk; copying
/// its blocks home (the checkpoint) only has to happen before the log space is
/// reused.  Doing it per transaction costs a scattered write for every bitmap,
/// inode-table and directory block each time, on devices where every command
/// costs ~100 ms.  Holding them here lets many transactions share one sorted
/// batch, and a block changed by several of them is written once.  Reads see
/// the held copies, so nothing above notices.
struct Overlay {
    inner: Box<dyn Backend>,
    block_size: u64,
    held: BTreeMap<u64, Vec<u8>>,
}

impl Overlay {
    fn new(inner: Box<dyn Backend>) -> Self {
        Self {
            inner,
            block_size: 0,
            held: BTreeMap::new(),
        }
    }

    /// Run `f(held block, its offset in the request)` for each held block that
    /// overlaps `offset..offset+len`.
    fn overlapping(&mut self, offset: u64, len: usize, mut f: impl FnMut(&mut Vec<u8>, i64)) {
        if self.held.is_empty() || self.block_size == 0 || len == 0 {
            return;
        }
        let bs = self.block_size;
        let (first, last) = (offset / bs, (offset + len as u64 - 1) / bs);
        for (block, data) in self.held.range_mut(first..=last) {
            f(data, (block * bs) as i64 - offset as i64);
        }
    }
}

impl Overlay {
    fn into_inner(self) -> Box<dyn Backend> {
        self.inner
    }
}

impl Backend for Overlay {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read_at(offset, buf)?;
        let bs = self.block_size as i64;
        self.overlapping(offset, n, |data, rel| {
            // `rel` is where the block starts relative to the request.
            let from = (-rel).max(0) as usize;
            let to = (n as i64 - rel).min(bs).max(0) as usize;
            if to > from {
                let dst = (rel + from as i64) as usize;
                buf[dst..dst + (to - from)].copy_from_slice(&data[from..to]);
            }
        });
        Ok(n)
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write_at(offset, buf)?;
        let bs = self.block_size as i64;
        // A newer write supersedes what is held for the blocks it touches.
        self.overlapping(offset, n, |data, rel| {
            let from = (-rel).max(0) as usize;
            let to = (n as i64 - rel).min(bs).max(0) as usize;
            if to > from {
                let src = (rel + from as i64) as usize;
                data[from..to].copy_from_slice(&buf[src..src + (to - from)]);
            }
        });
        Ok(n)
    }

    fn size(&self) -> u64 {
        self.inner.size()
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }

    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }

    fn defer(&mut self, blocks: &[(u64, Vec<u8>)]) -> bool {
        if self.block_size == 0
            || blocks
                .iter()
                .any(|(_, d)| d.len() as u64 != self.block_size)
        {
            return false;
        }
        for (block, data) in blocks {
            self.held.insert(*block, data.clone());
        }
        true
    }

    fn checkpoint(&mut self) -> io::Result<()> {
        if self.held.is_empty() {
            return Ok(());
        }
        let mut writer = BlockWriter::new(&mut *self.inner, self.block_size as u32);
        for (block, data) in &self.held {
            writer.push(*block, data)?;
        }
        writer.flush()?;
        self.inner.flush()?;
        self.held.clear();
        Ok(())
    }

    fn deferred_bytes(&self) -> usize {
        self.held.len() * self.block_size as usize
    }
}

/// Blocks written during the current operation but not yet on disk.
#[derive(Default)]
struct Transaction {
    blocks: BTreeMap<u64, Vec<u8>>,
    /// Blocks that hold file data rather than metadata.  They are written
    /// straight to their final location instead of being journalled first,
    /// exactly like ext4's default `data=ordered` mode: the data is flushed
    /// before the metadata transaction that references it commits, so a crash
    /// can lose a write but never expose a half-updated extent tree.
    data: std::collections::BTreeSet<u64>,
}

impl Transaction {
    fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Merge `buf` into the pending copy of the blocks it covers.
    ///
    /// `is_data` decides, per block, whether the contents can bypass the
    /// journal; the callback also gets a veto for blocks that belong to the
    /// filesystem's metadata.
    fn write(
        &mut self,
        backend: &mut dyn Backend,
        block_size: u32,
        offset: u64,
        buf: &[u8],
        is_data: impl Fn(u64) -> bool,
    ) -> io::Result<()> {
        let bs = block_size as u64;
        let mut done = 0usize;
        while done < buf.len() {
            let abs = offset + done as u64;
            let block = abs / bs;
            let start = (abs % bs) as usize;
            let n = (bs as usize - start).min(buf.len() - done);
            if start == 0 && n == bs as usize {
                self.blocks.insert(block, buf[done..done + n].to_vec());
            } else {
                let mut current = match self.blocks.get(&block) {
                    Some(data) => data.clone(),
                    None => {
                        let mut data = vec![0u8; bs as usize];
                        backend.read_exact_at(block * bs, &mut data)?;
                        data
                    }
                };
                current[start..start + n].copy_from_slice(&buf[done..done + n]);
                self.blocks.insert(block, current);
            }
            // A block that was data and is later rewritten as metadata in the
            // same transaction has to be journalled.
            if is_data(block) {
                self.data.insert(block);
            } else {
                self.data.remove(&block);
            }
            done += n;
        }
        Ok(())
    }

    fn overlaps(&self, offset: u64, len: usize, block_size: u32) -> bool {
        if self.blocks.is_empty() || len == 0 {
            return false;
        }
        let bs = block_size as u64;
        let first = offset / bs;
        let last = (offset + len as u64 - 1) / bs;
        self.blocks.range(first..=last).next().is_some()
    }
}

/// Sequential read-ahead window.
///
/// libext2fs reads one block per `read_blk` call, and a single 4 KiB device
/// read costs about a millisecond on the target stick, which caps sequential
/// reads at a few MB/s.  When reads arrive in order the window doubles (up to
/// [`ReadCache::MAX_BLOCKS`]) so a 2 MiB device read serves a whole run of
/// blocks; a random access drops back to the blocks actually requested.
#[derive(Default)]
struct ReadCache {
    /// First block held in `buf`.
    start: u64,
    /// Number of valid blocks in `buf`; zero means the window is empty.
    blocks: u64,
    buf: Vec<u8>,
}

impl ReadCache {
    /// Bytes of read-ahead to keep.  A bigger window means fewer device
    /// turnarounds while reading a large file, and it also survives longer
    /// when a file copy interleaves reads with writes.
    const MAX_BYTES: u64 = 8 << 20;
    const MIN_PREFETCH: u64 = 32;

    fn clear(&mut self) {
        self.blocks = 0;
    }
}

/// Recently read blocks, so metadata is read from the device once.
///
/// The read-ahead window above holds one contiguous run, which suits streaming
/// a file but not walking a tree: resolving a deep path touches a directory
/// block and an inode block per component, all in different places, and each
/// miss is a device read (about a millisecond on a USB stick).  Measured on a
/// real system, a file in a deep directory cost 72 device reads and 1 MB of
/// traffic before this cache existed.
///
/// Only small random reads are remembered (what metadata looks like); big
/// streaming reads would just push the useful blocks out.  Every device write
/// evicts the blocks it covers, so a hit is always current.
struct BlockCache {
    map: std::collections::HashMap<u64, CachedBlock>,
    tick: u64,
    max_blocks: usize,
}

struct CachedBlock {
    data: Box<[u8]>,
    stamp: u64,
}

impl BlockCache {
    /// Memory budget for remembered blocks.
    const BYTES: u64 = 64 << 20;
    /// Reads larger than this many blocks are streaming, not metadata.
    const MAX_READ_BLOCKS: u64 = 16;
    /// Reads of at most this many blocks are widened to a whole chunk.
    const WIDEN_BELOW_BLOCKS: u64 = 2;
    /// Size of that chunk.
    const CHUNK_BYTES: u64 = 32 << 10;

    fn new() -> Self {
        BlockCache {
            map: std::collections::HashMap::new(),
            tick: 0,
            max_blocks: 0,
        }
    }

    /// Serve `buf` from the cache if every block it touches is present.
    fn read(&mut self, bs: u64, offset: u64, buf: &mut [u8]) -> bool {
        if self.map.is_empty() || buf.is_empty() {
            return false;
        }
        let first = offset / bs;
        let last = (offset + buf.len() as u64).div_ceil(bs);
        if last - first > Self::MAX_READ_BLOCKS || (first..last).any(|b| !self.map.contains_key(&b))
        {
            return false;
        }
        self.tick += 1;
        let mut done = 0usize;
        for b in first..last {
            let skip = if b == first {
                (offset % bs) as usize
            } else {
                0
            };
            let n = (bs as usize - skip).min(buf.len() - done);
            let e = self.map.get_mut(&b).expect("checked above");
            e.stamp = self.tick;
            buf[done..done + n].copy_from_slice(&e.data[skip..skip + n]);
            done += n;
        }
        true
    }

    /// Remember the blocks of a freshly read range, if it looks like metadata.
    fn remember_read(&mut self, bs: u64, first_block: u64, data: &[u8]) {
        let blocks = data.len() as u64 / bs;
        if blocks == 0 || blocks > Self::CHUNK_BYTES / bs.min(Self::CHUNK_BYTES) {
            return;
        }
        if self.max_blocks == 0 {
            self.max_blocks = ((Self::BYTES / bs) as usize).max(16);
        }
        if self.map.len() + blocks as usize > self.max_blocks {
            self.evict_oldest();
        }
        self.tick += 1;
        for i in 0..blocks {
            let at = (i * bs) as usize;
            self.map.insert(
                first_block + i,
                CachedBlock {
                    data: data[at..at + bs as usize].into(),
                    stamp: self.tick,
                },
            );
        }
    }

    /// Drop the least recently used eighth of the cache.
    fn evict_oldest(&mut self) {
        let mut stamps: Vec<u64> = self.map.values().map(|e| e.stamp).collect();
        stamps.sort_unstable();
        let cut = stamps[stamps.len() / 8];
        self.map.retain(|_, e| e.stamp > cut);
    }

    fn evict_range(&mut self, bs: u64, offset: u64, len: u64) {
        if self.map.is_empty() || len == 0 || bs == 0 {
            return;
        }
        let first = offset / bs;
        let last = (offset + len).div_ceil(bs);
        if last - first > self.map.len() as u64 {
            self.map.retain(|b, _| *b < first || *b >= last);
        } else {
            for b in first..last {
                self.map.remove(&b);
            }
        }
    }

    fn clear(&mut self) {
        self.map.clear();
    }
}

/// Where the filesystem's own metadata lives, so a write issued while file
/// contents are being written can still be recognised as metadata and go
/// through the journal.
///
/// This matters because `ext2fs_file_write` is not purely a data-block writer:
/// growing a file makes it call `ext2fs_file_set_size2` and
/// `ext2fs_extent_set_bmap`, and both write the inode (and extent tree blocks)
/// immediately.  Those blocks must not skip the journal.
#[derive(Default)]
struct MetadataMap {
    first_data_block: u64,
    blocks_per_group: u64,
    blocks_count: u64,
    /// Superblock plus group descriptor table, i.e. everything below this
    /// block is metadata.
    gdt_end: u64,
    /// Blocks per bitmap (they are usually one block each).
    bitmap_blocks: u64,
    /// Blocks per inode table.
    itable_blocks: u64,
    /// Per group: (block bitmap, inode bitmap, inode table) locations.
    groups: Vec<(u64, u64, u64)>,
    /// Group descriptor blocks, which with `meta_bg` sit at the start of
    /// certain groups instead of right after the superblock.
    descriptor_blocks: std::collections::HashSet<u64>,
}

impl MetadataMap {
    /// Build the map from an open filesystem.  Returns `None` only when the
    /// geometry is unusable, in which case the caller journals everything.
    unsafe fn new(fs: sys::ext2_filsys) -> Option<Self> {
        if fs.is_null() || (*fs).super_.is_null() {
            return None;
        }
        let sb = (*fs).super_;
        let bs = (*fs).blocksize as u64;
        let first_data_block = (*sb).s_first_data_block as u64;
        let blocks_per_group = (*sb).s_blocks_per_group as u64;
        let inodes_per_group = (*sb).s_inodes_per_group as u64;
        let inode_size = (*sb).s_inode_size as u64;
        let blocks_count = sys::ext2fs_blocks_count(sb);
        if bs == 0 || blocks_per_group == 0 || inodes_per_group == 0 || inode_size == 0 {
            return None;
        }
        let groups = blocks_count
            .saturating_sub(first_data_block)
            .div_ceil(blocks_per_group) as u32;
        let desc_size = {
            let size = (*sb).s_desc_size as u64;
            if size == 0 {
                32
            } else {
                size
            }
        };
        let desc_blocks = (groups as u64 * desc_size).div_ceil(bs);
        let mut map = MetadataMap {
            first_data_block,
            blocks_per_group,
            blocks_count,
            // For a 1 KiB block size the superblock occupies block 1 and the
            // descriptors start at block 2; otherwise both live in block 1.
            gdt_end: first_data_block + 1 + desc_blocks,
            bitmap_blocks: (blocks_per_group / 8).div_ceil(bs).max(1),
            itable_blocks: (inodes_per_group * inode_size).div_ceil(bs),
            groups: Vec::with_capacity(groups as usize),
            descriptor_blocks: (0..desc_blocks as u32)
                .map(|i| sys::ext2fs_descriptor_block_loc2(fs, first_data_block, i))
                .collect(),
        };
        for group in 0..groups {
            map.groups.push((
                sys::ext2fs_block_bitmap_loc(fs, group),
                sys::ext2fs_inode_bitmap_loc(fs, group),
                sys::ext2fs_inode_table_loc(fs, group),
            ));
        }
        Some(map)
    }

    fn contains(&self, block: u64) -> bool {
        if block < self.gdt_end
            || block >= self.blocks_count
            || self.descriptor_blocks.contains(&block)
        {
            return true;
        }
        let group = (block - self.first_data_block) / self.blocks_per_group;
        let Some(&(bitmap, inode_bitmap, inode_table)) = self.groups.get(group as usize) else {
            return true;
        };
        let in_range = |start: u64, len: u64| start != 0 && block >= start && block < start + len;
        in_range(bitmap, self.bitmap_blocks)
            || in_range(inode_bitmap, self.bitmap_blocks)
            || in_range(inode_table, self.itable_blocks)
    }
}

struct ChannelState {
    id: u64,
    backend: Overlay,
    name: CString,
    /// Filesystem block size, used to slice byte ranges into blocks.  Zero
    /// until libext2fs has told us (or until `set_journal` runs).
    block_size: u32,
    journal: Option<Journal>,
    transaction: Option<Transaction>,
    /// Nesting depth of operations; a transaction is committed at zero.
    depth: u32,
    /// Greater than zero while the caller is writing file contents rather than
    /// filesystem metadata; those blocks skip the journal.
    data_depth: u32,
    /// Blocks were freed since the last commit.  Their new owner's contents
    /// must not be written in place until the freeing transaction is durable:
    /// file data skips the journal, so a crash in between would bring the old
    /// file back with the new file's bytes in it.  See [`blocks_freed_pending`].
    freed_since_commit: bool,
    /// Locations of fs metadata blocks, or `None` when the data fast path must
    /// not be used.
    metadata: Option<std::sync::Arc<MetadataMap>>,
    read_cache: ReadCache,
    block_cache: BlockCache,
    /// A contiguous run of file data blocks written ahead of the metadata
    /// transaction, waiting to be issued in one device write.
    direct_first: Option<u64>,
    direct_buf: Vec<u8>,
    /// Last content we know to be on disk for a block, so `finish_transaction`
    /// can tell whether libext2fs really changed a block without re-reading
    /// it.  libext2fs rewrites every initialised bitmap on each flush, and a
    /// device read costs milliseconds, so without this one small file write
    /// spends most of its time comparing bitmaps.
    shadow: std::collections::HashMap<u64, Vec<u8>>,
    /// Test hook: stop after the commit record and skip the checkpoint, so a
    /// test can check that replay recovers the transaction.
    crash_after_commit: bool,
}

impl ChannelState {
    /// Write the queued run of file data to its final location.
    fn flush_direct(&mut self) -> io::Result<()> {
        let Some(first) = self.direct_first else {
            return Ok(());
        };
        let bs = self.block_size as u64;
        let count = self.direct_buf.len() as u64 / bs;

        if let Some(journal) = self.journal.as_mut() {
            journal.empty_if_live(&mut self.backend, first..first + count)?;
        }
        // Before the write: even a failed one may have changed the blocks.
        self.forget(first..first + count);
        self.backend.write_all_at(first * bs, &self.direct_buf)?;
        self.direct_first = None;
        self.direct_buf.clear();
        Ok(())
    }

    /// Queue one whole data block, coalescing contiguous blocks into one write.
    fn push_direct(&mut self, block: u64, data: &[u8]) -> io::Result<()> {
        let bs = self.block_size as u64;
        if let Some(first) = self.direct_first {
            let slots = self.direct_buf.len() as u64 / bs;
            if block >= first && block < first + slots {
                // libext2fs allocates a block by writing zeros and then writes
                // the data over it; keep only the newest contents in the run.
                let at = ((block - first) * bs) as usize;
                self.direct_buf[at..at + data.len()].copy_from_slice(data);
                return Ok(());
            }
            if block == first + slots
                && self.direct_buf.len() + data.len() <= crate::io::MAX_RUN_BYTES
            {
                self.direct_buf.extend_from_slice(data);
                return Ok(());
            }
        }
        self.flush_direct()?;
        self.direct_first = Some(block);
        self.direct_buf.extend_from_slice(data);
        Ok(())
    }

    fn read(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if let Some(first) = self.direct_first {
            let bs = self.block_size as u64;
            let start = first * bs;
            let end = start + self.direct_buf.len() as u64;
            let read_end = offset + buf.len() as u64;
            if offset < end && read_end > start {
                self.flush_direct()?;
            }
        }
        let bs = self.block_size;
        let pending = match &self.transaction {
            Some(tx) if bs != 0 => tx.overlaps(offset, buf.len(), bs),
            _ => false,
        };
        if !pending {
            if bs != 0 {
                return self.read_prefetched(offset, buf);
            }
            return self.backend.read_exact_at(offset, buf);
        }
        let bs = bs as u64;
        let mut done = 0usize;
        while done < buf.len() {
            let abs = offset + done as u64;
            let block = abs / bs;
            let start = (abs % bs) as usize;
            let n = (bs as usize - start).min(buf.len() - done);
            if let Some(data) = self
                .transaction
                .as_ref()
                .and_then(|tx| tx.blocks.get(&block))
            {
                buf[done..done + n].copy_from_slice(&data[start..start + n]);
            } else {
                let mut data = vec![0u8; bs as usize];
                self.backend.read_exact_at(block * bs, &mut data)?;
                buf[done..done + n].copy_from_slice(&data[start..start + n]);
            }
            done += n;
        }
        Ok(())
    }

    /// Read through the read-ahead window, refilling it on a miss.
    fn read_prefetched(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let bs = self.block_size as u64;
        if self.block_cache.read(bs, offset, buf) {
            return Ok(());
        }
        let first = offset / bs;
        let last = (offset + buf.len() as u64).div_ceil(bs);
        let window_end = self.read_cache.start + self.read_cache.blocks;
        if self.read_cache.blocks > 0 && first >= self.read_cache.start && last <= window_end {
            let base = (first - self.read_cache.start) as usize * bs as usize;
            let skip = (offset % bs) as usize;
            buf.copy_from_slice(&self.read_cache.buf[base + skip..base + skip + buf.len()]);
            return Ok(());
        }

        // Size the new window: keep doubling while the caller walks forward;
        // a small random read (an inode or directory block) is widened to the
        // aligned chunk around it, because one device seek costs the same for
        // 4 KiB or 32 KiB and its neighbours are likely wanted next (the
        // inodes of a directory's entries sit side by side); anything else
        // fetches just what was asked for.
        let wanted = last - first;
        let sequential = self.read_cache.blocks > 0 && first == window_end;
        let max_blocks = (ReadCache::MAX_BYTES / bs).max(1);
        let device_blocks = self.backend.size() / bs;
        let (start, blocks) = if sequential {
            let n = (self.read_cache.blocks * 2)
                .max(ReadCache::MIN_PREFETCH)
                .min(max_blocks)
                .max(wanted);
            (first, n)
        } else if wanted <= BlockCache::WIDEN_BELOW_BLOCKS {
            let chunk = (BlockCache::CHUNK_BYTES / bs).max(wanted);
            let start = first - first % chunk;
            let end = (start + chunk).max(last).min(device_blocks);
            (start, end.saturating_sub(start))
        } else {
            (first, wanted)
        };
        // Never read past the end of the device.
        let blocks = blocks.min(device_blocks.saturating_sub(start));
        if start + blocks < last {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read crosses the end of the device",
            ));
        }

        if let Some(direct_first) = self.direct_first {
            let dstart = direct_first * bs;
            let dend = dstart + self.direct_buf.len() as u64;
            if start * bs < dend && (start + blocks) * bs > dstart {
                self.flush_direct()?;
            }
        }
        let len = (blocks * bs) as usize;
        self.read_cache.blocks = 0;
        self.read_cache.buf.resize(len, 0);
        let mut window = std::mem::take(&mut self.read_cache.buf);
        let result = self.backend.read_exact_at(start * bs, &mut window);
        self.read_cache.buf = window;
        result?;
        // Only publish the window once the read actually succeeded.
        self.read_cache.start = start;
        self.read_cache.blocks = blocks;

        let base = ((first - start) * bs) as usize;
        let skip = (offset % bs) as usize;
        buf.copy_from_slice(&self.read_cache.buf[base + skip..base + skip + buf.len()]);
        // Remember small random reads (not sequential read-ahead).
        if !sequential && wanted <= BlockCache::MAX_READ_BLOCKS {
            let kept = if wanted <= BlockCache::WIDEN_BELOW_BLOCKS {
                blocks
            } else {
                wanted
            };
            let from = if wanted <= BlockCache::WIDEN_BELOW_BLOCKS {
                0
            } else {
                base
            };
            let first_kept = if wanted <= BlockCache::WIDEN_BELOW_BLOCKS {
                start
            } else {
                first
            };
            let bytes = (kept * bs) as usize;
            self.block_cache.remember_read(
                bs,
                first_kept,
                &self.read_cache.buf[from..from + bytes],
            );
        }
        Ok(())
    }

    /// Drop the prefetched window if it covers part of `offset..offset+len`.
    fn invalidate_read_cache(&mut self, offset: u64, len: u64) {
        if self.read_cache.blocks == 0 || len == 0 {
            return;
        }
        let bs = self.block_size as u64;
        if bs == 0 {
            self.read_cache.clear();
            return;
        }
        let first = offset / bs;
        let last = (offset + len).div_ceil(bs);
        let start = self.read_cache.start;
        let end = start + self.read_cache.blocks;
        if first < end && last > start {
            self.read_cache.clear();
        }
    }

    fn write(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        // Only a write that lands inside the prefetched window can make it
        // stale; dropping the whole window on every write would defeat
        // read-ahead whenever reads and writes interleave (a file copy).
        self.invalidate_read_cache(offset, buf.len() as u64);
        self.block_cache
            .evict_range(self.block_size as u64, offset, buf.len() as u64);
        let is_data = self.data_depth > 0;
        let bs = self.block_size as u64;

        if is_data && bs != 0 && offset % bs == 0 && !buf.is_empty() && buf.len() as u64 % bs == 0 {
            let first = offset / bs;
            let count = buf.len() as u64 / bs;
            let all_data = self
                .metadata
                .as_ref()
                .is_some_and(|map| (first..first + count).all(|block| !map.contains(block)));
            let no_pending = self.transaction.as_ref().map_or(true, |tx| {
                tx.blocks.range(first..first + count).next().is_none()
            });
            if all_data && no_pending {
                let block_size = bs as usize;
                for (i, block) in (first..first + count).enumerate() {
                    let at = i * block_size;
                    self.push_direct(block, &buf[at..at + block_size])?;
                }
                return Ok(());
            }
        }
        if let Some(first) = self.direct_first {
            let bs = self.block_size as u64;
            let start = first * bs;
            let end = start + self.direct_buf.len() as u64;
            let write_end = offset + buf.len() as u64;
            if offset < end && write_end > start {
                self.flush_direct()?;
            }
        }
        match (&mut self.transaction, self.block_size) {
            (Some(tx), bs) if bs != 0 => {
                let metadata = self.metadata.clone();
                tx.write(&mut self.backend, bs, offset, buf, move |block| {
                    // Without a map nothing can be told apart, so nothing may
                    // skip the journal.
                    is_data && metadata.as_ref().is_some_and(|map| !map.contains(block))
                })
            }
            _ => {
                if bs != 0 && !buf.is_empty() {
                    self.forget(offset / bs..(offset + buf.len() as u64).div_ceil(bs));
                }
                self.backend.write_all_at(offset, buf)
            }
        }
    }

    /// Drop what is known about blocks that are written around the
    /// transaction.  A stale entry makes a later commit skip a real change.
    fn forget(&mut self, blocks: std::ops::Range<u64>) {
        for block in blocks {
            self.shadow.remove(&block);
        }
    }

    /// Remember the content a block now has on disk.
    fn remember(&mut self, block: u64, data: &[u8]) {
        const MAX_BLOCKS: usize = 8192;
        if self.shadow.len() >= MAX_BLOCKS && !self.shadow.contains_key(&block) {
            // The working set of metadata blocks is small; a plain reset keeps
            // this bounded without an eviction policy.
            self.shadow.clear();
        }
        self.shadow.insert(block, data.to_vec());
    }

    /// Write everything pending: the data blocks straight to their final
    /// location, then the metadata through the journal.
    ///
    /// Blocks whose contents did not actually change are dropped before
    /// committing.  libext2fs rewrites every initialized bitmap and the group
    /// descriptors on each flush; on a USB stick that turns one small write
    /// into dozens of scattered 4 KiB writes, which can each cost seconds.
    fn finish_transaction(&mut self) -> io::Result<()> {
        let had_direct = self.direct_first.is_some();
        self.flush_direct()?;
        let Some(tx) = self.transaction.take() else {
            if had_direct {
                self.backend.flush()?;
            }
            return Ok(());
        };
        if tx.is_empty() {
            if had_direct {
                self.backend.flush()?;
            }
            return Ok(());
        }
        // Frees recorded so far are part of this transaction.
        self.freed_since_commit = false;
        // Whatever this transaction wrote is about to change on disk, so no
        // prefetched block may be served from the old contents afterwards.
        self.read_cache.clear();
        let bs = self.block_size as u64;
        for block in tx.blocks.keys() {
            self.block_cache.evict_range(bs, block * bs, bs);
        }
        let mut direct: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut changed: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut on_disk = Vec::new();
        for (block, data) in tx.blocks {
            if tx.data.contains(&block) {
                direct.push((block, data));
                continue;
            }
            match self.shadow.get(&block) {
                Some(cached) => {
                    if cached != &data {
                        changed.push((block, data));
                    }
                }
                None => {
                    on_disk.resize(self.block_size as usize, 0);
                    let same = self.backend.read_exact_at(block * bs, &mut on_disk).is_ok()
                        && on_disk == data;
                    if same {
                        // Remember it so the next flush compares in memory.
                        self.remember(block, &on_disk);
                    } else {
                        changed.push((block, data));
                    }
                }
            }
        }
        if !direct.is_empty() {
            // In-place data is about to land; make sure no old transaction in
            // the log can be replayed over it.  See `Journal::empty_if_live`.
            if let Some(journal) = self.journal.as_mut() {
                journal.empty_if_live(&mut self.backend, direct.iter().map(|(b, _)| *b))?;
            }
            {
                let mut writer = BlockWriter::new(&mut self.backend, self.block_size);
                for (block, data) in &direct {
                    writer.push(*block, data)?;
                }
                writer.flush()?;
            }
            // The journal's pre-commit flush is what makes the data durable,
            // so do not flush twice when metadata follows.
            if changed.is_empty() {
                self.backend.flush()?;
            }
            for (block, data) in &direct {
                self.remember(*block, data);
            }
        }
        if changed.is_empty() {
            return Ok(());
        }
        if let Some(journal) = &mut self.journal {
            // The journal's own pre-commit flush also makes `direct` durable.
            journal.commit(&mut self.backend, &changed, self.crash_after_commit)?;
        } else {
            let mut writer = BlockWriter::new(&mut self.backend, self.block_size);
            for (block, data) in &changed {
                writer.push(*block, data)?;
            }
            writer.flush()?;
            self.backend.flush()?;
        }
        for (block, data) in &changed {
            self.remember(*block, data);
        }
        Ok(())
    }
}

/// The process-wide io_manager vtable.  A single instance serves every mount;
/// all mutable state lives in the per-channel `ChannelState`.
struct ManagerHolder(sys::struct_io_manager);
// SAFETY: the table is immutable.  The only pointer in it points at a static
// C string, and libext2fs never mutates a manager.
unsafe impl Sync for ManagerHolder {}

static MANAGER: ManagerHolder = ManagerHolder(sys::struct_io_manager {
    magic: sys::EXT2_ET_MAGIC_IO_MANAGER as Errcode,
    name: c"ext4-winfsp io manager".as_ptr(),
    open: Some(io_open),
    close: Some(io_close),
    set_blksize: Some(io_set_blksize),
    read_blk: Some(io_read_blk),
    write_blk: Some(io_write_blk),
    flush: Some(io_flush),
    write_byte: Some(io_write_byte),
    set_option: None,
    get_stats: None,
    read_blk64: Some(io_read_blk64),
    write_blk64: Some(io_write_blk64),
    discard: None,
    cache_readahead: Some(io_cache_readahead),
    zeroout: Some(io_zeroout),
    reserved: [0; 14],
});

/// The `io_manager` pointer to hand to `ext2fs_open2`.
pub fn manager() -> sys::io_manager {
    (&MANAGER.0 as *const sys::struct_io_manager).cast_mut()
}

unsafe extern "C" fn io_open(
    name: *const c_char,
    _flags: c_int,
    channel: *mut sys::io_channel,
) -> Errcode {
    if name.is_null() || channel.is_null() {
        return sys::EXT2_ET_INVALID_ARGUMENT as Errcode;
    }
    let name_str = match CStr::from_ptr(name).to_str() {
        Ok(s) => s,
        Err(_) => return sys::EXT2_ET_INVALID_ARGUMENT as Errcode,
    };
    let Some(rest) = name_str.strip_prefix(PREFIX) else {
        return sys::EXT2_ET_INVALID_ARGUMENT as Errcode;
    };
    let Ok(id) = rest.parse::<u64>() else {
        return sys::EXT2_ET_INVALID_ARGUMENT as Errcode;
    };
    let Some(backend) = unregister(id) else {
        return sys::EXT2_ET_INVALID_ARGUMENT as Errcode;
    };

    let state = Box::new(ChannelState {
        id,
        backend: Overlay::new(backend),
        name: CString::new(name_str).unwrap_or_default(),
        block_size: 0,
        journal: None,
        transaction: None,
        depth: 0,
        data_depth: 0,
        freed_since_commit: false,
        metadata: None,
        read_cache: ReadCache::default(),
        block_cache: BlockCache::new(),
        direct_first: None,
        direct_buf: Vec::new(),
        shadow: std::collections::HashMap::new(),
        crash_after_commit: false,
    });
    let state_name = state.name.as_ptr() as *mut c_char;
    let state_ptr = Box::into_raw(state).cast::<c_void>();

    let chan = Box::new(sys::struct_io_channel {
        magic: sys::EXT2_ET_MAGIC_IO_CHANNEL as Errcode,
        manager: manager(),
        name: state_name,
        block_size: 1024,
        read_error: None,
        write_error: None,
        refcount: 1,
        flags: 0,
        reserved: [0; 14],
        private_data: state_ptr,
        app_data: std::ptr::null_mut(),
        align: 0,
    });
    *channel = Box::into_raw(chan);
    0
}

unsafe extern "C" fn io_close(channel: sys::io_channel) -> Errcode {
    if channel.is_null() {
        return sys::EXT2_ET_INVALID_ARGUMENT as Errcode;
    }
    let chan = Box::from_raw(channel);
    if !chan.private_data.is_null() {
        let mut state = Box::from_raw(chan.private_data.cast::<ChannelState>());
        // Held metadata has to reach its home location before the device is
        // handed back; the log still has it if this fails.
        if let Err(e) = state.backend.checkpoint() {
            tracing::warn!("failed to checkpoint on close: {e}");
        }
        // libext2fs can reopen the same device under the same name (journal
        // recovery does that after it has rewritten the filesystem).  Park the
        // backend in the registry so the next `open` finds it again.
        registry()
            .lock()
            .unwrap()
            .backends
            .insert(state.id, state.backend.into_inner());
    }
    0
}

unsafe extern "C" fn io_set_blksize(channel: sys::io_channel, blksize: c_int) -> Errcode {
    if channel.is_null() || blksize <= 0 {
        return sys::EXT2_ET_INVALID_ARGUMENT as Errcode;
    }
    (*channel).block_size = blksize;
    0
}

/// Decode the (block, count) pair the way unix_io.c does.
fn byte_range(block: u64, count: c_int, block_size: u32) -> (u64, usize) {
    let bs = block_size as u64;
    if count < 0 {
        (block * bs, (-count) as usize)
    } else {
        (block * bs, count as usize * bs as usize)
    }
}

unsafe fn state<'a>(channel: sys::io_channel) -> &'a mut ChannelState {
    &mut *(*channel).private_data.cast::<ChannelState>()
}

/// The channel state of an open filesystem, or `None` if `fs` is not ours.
unsafe fn state_of<'a>(fs: sys::ext2_filsys) -> Option<&'a mut ChannelState> {
    if fs.is_null() || (*fs).io.is_null() {
        return None;
    }
    let private = (*((*fs).io)).private_data;
    if private.is_null() {
        return None;
    }
    Some(&mut *private.cast::<ChannelState>())
}

unsafe extern "C" fn io_read_blk64(
    channel: sys::io_channel,
    block: u64,
    count: c_int,
    data: *mut c_void,
) -> Errcode {
    if channel.is_null() || data.is_null() {
        return sys::EXT2_ET_INVALID_ARGUMENT as Errcode;
    }
    let (offset, size) = byte_range(block, count, (*channel).block_size as u32);
    let buf = std::slice::from_raw_parts_mut(data.cast::<u8>(), size);
    match state(channel).read(offset, buf) {
        Ok(()) => 0,
        _ => sys::EXT2_ET_SHORT_READ as Errcode,
    }
}

unsafe extern "C" fn io_read_blk(
    channel: sys::io_channel,
    block: c_ulong,
    count: c_int,
    data: *mut c_void,
) -> Errcode {
    io_read_blk64(channel, block as u64, count, data)
}

unsafe extern "C" fn io_write_blk64(
    channel: sys::io_channel,
    block: u64,
    count: c_int,
    data: *const c_void,
) -> Errcode {
    if channel.is_null() || data.is_null() {
        return sys::EXT2_ET_INVALID_ARGUMENT as Errcode;
    }
    let (offset, size) = byte_range(block, count, (*channel).block_size as u32);
    let buf = std::slice::from_raw_parts(data.cast::<u8>(), size);
    match state(channel).write(offset, buf) {
        Ok(()) => 0,
        _ => sys::EXT2_ET_SHORT_WRITE as Errcode,
    }
}

unsafe extern "C" fn io_write_blk(
    channel: sys::io_channel,
    block: c_ulong,
    count: c_int,
    data: *const c_void,
) -> Errcode {
    io_write_blk64(channel, block as u64, count, data)
}

unsafe extern "C" fn io_flush(channel: sys::io_channel) -> Errcode {
    if channel.is_null() {
        return sys::EXT2_ET_INVALID_ARGUMENT as Errcode;
    }
    let state = state(channel);
    match state.flush_direct().and_then(|()| state.backend.flush()) {
        Ok(()) => 0,
        Err(_) => sys::EXT2_ET_SHORT_WRITE as Errcode,
    }
}

unsafe extern "C" fn io_write_byte(
    channel: sys::io_channel,
    offset: c_ulong,
    count: c_int,
    data: *const c_void,
) -> Errcode {
    if channel.is_null() || data.is_null() || count <= 0 {
        return sys::EXT2_ET_INVALID_ARGUMENT as Errcode;
    }
    let buf = std::slice::from_raw_parts(data.cast::<u8>(), count as usize);
    match state(channel).write(offset as u64, buf) {
        Ok(()) => 0,
        _ => sys::EXT2_ET_SHORT_WRITE as Errcode,
    }
}

unsafe extern "C" fn io_zeroout(channel: sys::io_channel, block: u64, count: u64) -> Errcode {
    if channel.is_null() {
        return sys::EXT2_ET_INVALID_ARGUMENT as Errcode;
    }
    let bs = (*channel).block_size as usize;
    let zeros = vec![0u8; bs];
    let st = state(channel);
    let end = block.saturating_add(count);
    let mut cur = block;
    while cur < end {
        match st.write(cur * bs as u64, &zeros) {
            Ok(()) => {}
            Err(_) => return sys::EXT2_ET_SHORT_WRITE as Errcode,
        }
        cur += 1;
    }
    0
}

unsafe extern "C" fn io_cache_readahead(
    _channel: sys::io_channel,
    _block: u64,
    _count: u64,
) -> Errcode {
    0
}

// ---- the transaction interface used by `Fs` ---------------------------------

/// Start (or join) an operation.  Nested operations share one transaction.
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn begin(fs: sys::ext2_filsys) {
    let Some(state) = state_of(fs) else { return };
    state.depth += 1;
    if state.transaction.is_none() {
        state.transaction = Some(Transaction::default());
    }
}

/// Leave an operation.  Returns true when the outermost operation ended and
/// the caller should flush libext2fs and commit the transaction.
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn end(fs: sys::ext2_filsys) -> bool {
    let Some(state) = state_of(fs) else {
        return false;
    };
    state.depth = state.depth.saturating_sub(1);
    state.depth == 0
}

/// Are there writes waiting to be committed?
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn has_pending(fs: sys::ext2_filsys) -> bool {
    state_of(fs).is_some_and(|state| {
        state.direct_first.is_some() || state.transaction.as_ref().is_some_and(|tx| !tx.is_empty())
    })
}

/// Number of bytes buffered in the current transaction.
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn pending_bytes(fs: sys::ext2_filsys) -> usize {
    state_of(fs)
        .map(|state| {
            state.direct_buf.len()
                + state
                    .transaction
                    .as_ref()
                    .map(|tx| tx.blocks.values().map(Vec::len).sum::<usize>())
                    .unwrap_or(0)
        })
        .unwrap_or(0)
}

/// Commit the pending transaction (journal + checkpoint, or a plain write).
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn commit(fs: sys::ext2_filsys) -> io::Result<()> {
    match state_of(fs) {
        Some(state) => state.finish_transaction(),
        None => Ok(()),
    }
}

/// Record that an operation freed data blocks (unlink, truncate).
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn note_blocks_freed(fs: sys::ext2_filsys) {
    if let Some(state) = state_of(fs) {
        state.freed_since_commit = true;
    }
}

/// Have blocks been freed since the last commit?  If so the next write of
/// file contents must commit first, so that a block can only be handed to a
/// new file once the transaction that freed it is durable.
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn blocks_freed_pending(fs: sys::ext2_filsys) -> bool {
    state_of(fs).is_some_and(|state| state.freed_since_commit)
}

/// Mark the next writes as file contents rather than filesystem metadata.
///
/// Data blocks skip the journal and are written straight to their final
/// location, but [`commit`] still makes them durable before the metadata that
/// points at them (ext4's `data=ordered` guarantee).  Nested calls are fine.
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn begin_data(fs: sys::ext2_filsys) {
    if let Some(state) = state_of(fs) {
        state.data_depth += 1;
    }
}

/// Leave a [`begin_data`] section.
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn end_data(fs: sys::ext2_filsys) {
    if let Some(state) = state_of(fs) {
        state.data_depth = state.data_depth.saturating_sub(1);
    }
}

/// Treat `block` as file data in the open transaction, if it is pending and
/// is not filesystem metadata.
///
/// `ext2fs_file_flush` writes a file's last, partly buffered block outside the
/// data section, so it would otherwise be journalled: three commands for one
/// block, which on a device that charges ~100 ms per command costs as much as
/// the megabyte of data before it.
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn mark_data(fs: sys::ext2_filsys, block: u64) {
    if let Some(state) = state_of(fs) {
        // No map means nothing can be told apart: treat the block as metadata.
        let is_metadata = state
            .metadata
            .as_ref()
            .map_or(true, |map| map.contains(block));
        if let Some(tx) = state.transaction.as_mut() {
            if !is_metadata && tx.blocks.contains_key(&block) {
                tx.data.insert(block);
            }
        }
    }
}

/// Install the journal once the filesystem is open.
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn set_journal(fs: sys::ext2_filsys, journal: Journal) {
    if let Some(state) = state_of(fs) {
        state.journal = Some(journal);
    }
}

/// Tell the channel the filesystem block size (needed to slice byte ranges).
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn set_block_size(fs: sys::ext2_filsys, block_size: u32) {
    if let Some(state) = state_of(fs) {
        state.block_size = block_size;
        state.backend.block_size = block_size as u64;
    }
    // Rebuild the metadata map here too: journal replay reopens the
    // filesystem, so group descriptors move to a new allocation.
    if let Some(state) = state_of(fs) {
        state.metadata = MetadataMap::new(fs).map(std::sync::Arc::new);
    }
}

/// Id of the next journal transaction, if journaling is active.
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn journal_sequence(fs: sys::ext2_filsys) -> Option<u32> {
    state_of(fs).and_then(|state| state.journal.as_ref().map(Journal::sequence))
}

/// Mark the journal empty on a clean unmount.
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn empty_journal(fs: sys::ext2_filsys) -> io::Result<()> {
    match state_of(fs) {
        Some(state) => {
            state.read_cache.clear();
            state.block_cache.clear();
            match &mut state.journal {
                Some(journal) => journal.mark_empty(&mut state.backend),
                None => Ok(()),
            }
        }
        None => Ok(()),
    }
}

/// Make sure the on-disk superblock keeps the "needs recovery" bit set.
///
/// `ext2fs_flush` deliberately clears `EXT2_FEATURE_INCOMPAT_RECOVER` in the
/// copy it writes (the kernel sets it only for the whole mount), but a crash
/// in the middle of our checkpoint needs it: e2fsck and the Linux kernel only
/// replay a log when this bit is set.  The superblock is part of the
/// transaction that is about to be committed, so flip the bit (and refresh
/// the metadata checksum) there.
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn force_recover_bit(fs: sys::ext2_filsys) {
    let Some(state) = state_of(fs) else { return };
    let Some(tx) = state.transaction.as_mut() else {
        return;
    };
    let (block, offset) = if state.block_size == 1024 {
        (1, 0usize)
    } else {
        (0, 1024usize)
    };
    let Some(data) = tx.blocks.get_mut(&block) else {
        return;
    };
    let Some(sb) = data.get_mut(offset..offset + 1024) else {
        return;
    };
    if sb.len() < 0x64 {
        return;
    }
    // s_feature_incompat is a little-endian 32-bit word at offset 0x60.
    let mut bits = u32::from_le_bytes([sb[0x60], sb[0x61], sb[0x62], sb[0x63]]);
    if bits & FS_FEATURE_RECOVER != 0 {
        return;
    }
    bits |= FS_FEATURE_RECOVER;
    sb[0x60..0x64].copy_from_slice(&bits.to_le_bytes());
    let _ = sys::ext2fs_superblock_csum_set(fs, sb.as_mut_ptr().cast());
}

/// Flush everything the backend has buffered.
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn flush_device(fs: sys::ext2_filsys) -> io::Result<()> {
    match state_of(fs) {
        Some(state) => state.backend.flush(),
        None => Ok(()),
    }
}

/// Test hook: make commits stop after their durable log entry and skip the
/// checkpoint, so a test can exercise journal replay.
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn set_crash_after_commit(fs: sys::ext2_filsys, on: bool) {
    if let Some(state) = state_of(fs) {
        state.crash_after_commit = on;
    }
}

/// Read a whole filesystem block, bypassing the transaction buffer.
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn read_raw(fs: sys::ext2_filsys, block: u64, buf: &mut [u8]) -> io::Result<()> {
    let Some(state) = state_of(fs) else {
        return Err(io::Error::new(io::ErrorKind::NotConnected, "no channel"));
    };
    state
        .backend
        .read_exact_at(block * state.block_size as u64, buf)
}

/// Write a whole filesystem block, bypassing the transaction buffer.
///
/// # Safety
///
/// `fs` must be an open filesystem that uses this io_manager.
pub unsafe fn write_raw(fs: sys::ext2_filsys, block: u64, buf: &[u8]) -> io::Result<()> {
    let Some(state) = state_of(fs) else {
        return Err(io::Error::new(io::ErrorKind::NotConnected, "no channel"));
    };
    state.flush_direct()?;
    let bs = state.block_size as u64;
    state.invalidate_read_cache(block * bs, buf.len() as u64);
    state
        .block_cache
        .evict_range(bs, block * bs, buf.len() as u64);
    // Keep the shadow honest: a later transaction that writes this block must
    // not be compared against a stale copy.
    if buf.len() as u64 == bs {
        state.remember(block, buf);
    } else {
        state.shadow.remove(&block);
    }
    state.backend.write_all_at(block * bs, buf)
}

// ---- helpers used by `Fs` ---------------------------------------------------

/// libext2fs block size for a mount, read back from the open filesystem.
///
/// # Safety
///
/// `fs` must be a filesystem handle returned by libext2fs that is still open.
pub unsafe fn block_size(fs: sys::ext2_filsys) -> u32 {
    (*fs).blocksize
}

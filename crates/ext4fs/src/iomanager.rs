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
//! libext2fs is not thread-safe, so the channel and its backend are only
//! touched while the caller holds the single `Fs` mutex.

use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_ulong, c_void, CStr, CString};
use std::sync::{Mutex, OnceLock};

use ext2fs_sys as sys;

use crate::error::Errcode;
use crate::io::Backend;

/// The `name` we pass to `ext2fs_open2` encodes the registry slot holding the
/// backend for this mount.  libext2fs copies the string into `fs->device_name`,
/// which keeps error messages meaningful.
const PREFIX: &str = "ext4win:";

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

struct ChannelState {
    backend: Box<dyn Backend>,
    name: CString,
}

/// The process-wide io_manager vtable.  A single instance serves every mount;
/// all mutable state lives in the per-channel `ChannelState`.
struct ManagerHolder(sys::struct_io_manager);
// SAFETY: the table is immutable.  The only pointer in it points at a static
// C string, and libext2fs never mutates a manager.
unsafe impl Sync for ManagerHolder {}

static MANAGER: ManagerHolder = ManagerHolder(sys::struct_io_manager {
    magic: sys::EXT2_ET_MAGIC_IO_MANAGER as Errcode,
    name: c"ext4win io manager".as_ptr(),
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
        backend,
        name: CString::new(name_str).unwrap_or_default(),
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
        // Drops the backend and the manager box; `chan.name` points into the
        // ChannelState's CString, so it must not be freed separately.
        drop(Box::from_raw(chan.private_data.cast::<ChannelState>()));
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
    match state(channel).backend.read_at(offset, buf) {
        Ok(n) if n == size => 0,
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
    match state(channel).backend.write_at(offset, buf) {
        Ok(n) if n == size => 0,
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
    match state(channel).backend.flush() {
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
    match state(channel).backend.write_at(offset as u64, buf) {
        Ok(n) if n == count as usize => 0,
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
        match st.backend.write_at(cur * bs as u64, &zeros) {
            Ok(n) if n == bs => {}
            _ => return sys::EXT2_ET_SHORT_WRITE as Errcode,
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

/// libext2fs block size for a mount, read back from the open filesystem.
///
/// # Safety
///
/// `fs` must be a filesystem handle returned by libext2fs that is still open.
pub unsafe fn block_size(fs: sys::ext2_filsys) -> u32 {
    (*fs).blocksize
}

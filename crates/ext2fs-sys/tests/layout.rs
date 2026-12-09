//! Verify that the pre-generated (Linux) bindings have the same layout as the
//! MSVC-compiled C structures.  This is the safety net that lets us generate
//! bindings without libclang on Windows.

use std::mem::size_of;

use ext2fs_sys as sys;

extern "C" {
    fn ext2win_sizeof_filsys() -> u64;
    fn ext2win_sizeof_io_channel() -> u64;
    fn ext2win_sizeof_io_manager() -> u64;
    fn ext2win_sizeof_inode() -> u64;
    fn ext2win_sizeof_inode_large() -> u64;
    fn ext2win_sizeof_super_block() -> u64;
    fn ext2win_sizeof_group_desc() -> u64;
}

macro_rules! layout {
    ($rust:ty, $c:ident) => {
        assert_eq!(
            size_of::<$rust>() as u64,
            unsafe { $c() },
            concat!("layout mismatch for ", stringify!($rust))
        );
    };
}

#[test]
fn c_structs_match_bindings() {
    layout!(sys::struct_ext2_filsys, ext2win_sizeof_filsys);
    layout!(sys::struct_io_channel, ext2win_sizeof_io_channel);
    layout!(sys::struct_io_manager, ext2win_sizeof_io_manager);
    layout!(sys::ext2_inode, ext2win_sizeof_inode);
    layout!(sys::ext2_inode_large, ext2win_sizeof_inode_large);
    layout!(sys::ext2_super_block, ext2win_sizeof_super_block);
    layout!(sys::ext2_group_desc, ext2win_sizeof_group_desc);
}

#[test]
fn inode_layout_is_stable() {
    // ext4's on-disk inode is exactly 128 bytes and the superblock is 1024.
    assert_eq!(size_of::<sys::ext2_inode>(), 128);
    assert_eq!(size_of::<sys::ext2_super_block>(), 1024);
}

#[test]
fn error_tables_are_registered() {
    let msg = ext4fs_error_message(sys::EXT2_ET_UNSUPP_FEATURE as sys::errcode_t);
    assert!(!msg.is_empty());
}

fn ext4fs_error_message(code: sys::errcode_t) -> String {
    unsafe {
        let p = sys::error_message(code);
        if p.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

//! New directories and symlinks take the owner they are given instead of
//! root, so a mount that enforces permissions can write into what it creates.

use std::io::Read;
use std::path::Path;

use ext4fs::{Fs, MountOptions};

fn image() -> Vec<u8> {
    let file = std::fs::File::open(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/images/crash-small.img.gz"),
    )
    .expect("committed test image");
    let mut image = Vec::new();
    flate2::read::GzDecoder::new(file)
        .read_to_end(&mut image)
        .unwrap();
    image
}

#[test]
fn new_directories_and_symlinks_are_owned_by_the_requested_user() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.img");
    std::fs::write(&path, image()).unwrap();
    let backend = ext4fs::FileBackend::open(&path, false).unwrap();
    let mut fs = Fs::open(
        Box::new(backend),
        MountOptions {
            read_only: false,
            force: false,
        },
    )
    .unwrap();

    let d = fs.mkdir_owned(2, b"mine", 0o755, 1000, 1001).unwrap();
    let l = fs.symlink_owned(2, b"link", b"mine", 1000, 1001).unwrap();
    let f = fs.create_file(2, b"file", 0o644, 1000, 1001).unwrap();
    for ino in [d, l, f] {
        let inode = fs.read_inode(ino).unwrap();
        assert_eq!((inode.uid(), inode.gid()), (1000, 1001), "inode {ino}");
    }
    assert_eq!(fs.read_inode(d).unwrap().mode() & 0o7777, 0o755);

    // The plain forms still make root-owned objects.
    let root = fs.mkdir(2, b"rootdir", 0o755).unwrap();
    assert_eq!(fs.read_inode(root).unwrap().uid(), 0);
}

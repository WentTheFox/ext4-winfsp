//! Extended attributes: set, replace, list and remove, including a value too
//! big for the inode body, and that they survive a flush and remount.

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

fn open(path: &Path) -> Fs {
    let backend = ext4fs::FileBackend::open(path, false).unwrap();
    Fs::open(
        Box::new(backend),
        MountOptions {
            read_only: false,
            force: false,
        },
    )
    .expect("mount")
}

#[test]
fn attributes_round_trip_and_persist() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.img");
    std::fs::write(&path, image()).unwrap();

    let ino;
    {
        let mut fs = open(&path);
        ino = fs.create_file(2, b"tagged.txt", 0o644, 0, 0).unwrap();
        assert!(fs.xattr_list(ino).unwrap().is_empty());
        assert_eq!(fs.xattr_get(ino, b"user.note").unwrap(), None);

        fs.xattr_set(ino, b"user.note", b"hello").unwrap();
        fs.xattr_set(ino, b"user.empty", b"").unwrap();
        let big = vec![0xabu8; 700];
        fs.xattr_set(ino, b"user.big", &big).unwrap();

        assert_eq!(
            fs.xattr_get(ino, b"user.note").unwrap().as_deref(),
            Some(&b"hello"[..])
        );
        assert_eq!(fs.xattr_get(ino, b"user.big").unwrap(), Some(big.clone()));
        assert_eq!(fs.xattr_get(ino, b"user.empty").unwrap(), Some(vec![]));

        // Replacing keeps one entry.
        fs.xattr_set(ino, b"user.note", b"goodbye, longer").unwrap();
        let mut listed = fs.xattr_list(ino).unwrap();
        listed.sort();
        assert_eq!(
            listed,
            vec![
                (b"user.big".to_vec(), 700),
                (b"user.empty".to_vec(), 0),
                (b"user.note".to_vec(), 15),
            ]
        );

        fs.xattr_remove(ino, b"user.empty").unwrap();
        fs.xattr_remove(ino, b"user.never-set").unwrap();
        assert_eq!(fs.xattr_get(ino, b"user.empty").unwrap(), None);
        fs.flush().unwrap();
    }

    // A fresh mount sees what was written.
    let mut fs = open(&path);
    assert_eq!(
        fs.xattr_get(ino, b"user.note").unwrap().as_deref(),
        Some(&b"goodbye, longer"[..])
    );
    assert_eq!(
        fs.xattr_get(ino, b"user.big").unwrap().map(|v| v.len()),
        Some(700)
    );
    assert_eq!(fs.xattr_get(ino, b"user.empty").unwrap(), None);
}

#[test]
fn a_read_only_mount_refuses_to_change_attributes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ro.img");
    std::fs::write(&path, image()).unwrap();
    let backend = ext4fs::FileBackend::open(&path, true).unwrap();
    let mut fs = Fs::open(
        Box::new(backend),
        MountOptions {
            read_only: true,
            force: false,
        },
    )
    .unwrap();
    assert!(fs.xattr_set(2, b"user.x", b"1").is_err());
    assert!(fs.xattr_remove(2, b"user.x").is_err());
    assert_eq!(fs.xattr_get(2, b"user.x").unwrap(), None);
}

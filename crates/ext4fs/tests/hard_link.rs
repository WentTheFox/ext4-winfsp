//! Hard links: a second name for one inode, kept in step with the link count
//! and freed only when the last name goes.

use std::io::Read;
use std::path::Path;

use ext4fs::{Fs, MountOptions};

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

fn read_all(fs: &mut Fs, ino: u32) -> Vec<u8> {
    let size = fs.read_inode(ino).unwrap().size() as usize;
    let mut file = fs.open_file(ino, false).unwrap();
    let mut out = vec![0u8; size];
    let mut done = 0;
    while done < size {
        let n = file.read_at(done as u64, &mut out[done..]).unwrap();
        assert!(n > 0);
        done += n;
    }
    out
}

#[test]
fn a_hard_link_shares_the_file_and_outlives_the_original_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("l.img");
    let mut image = Vec::new();
    flate2::read::GzDecoder::new(
        std::fs::File::open(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/images/crash-small.img.gz"),
        )
        .unwrap(),
    )
    .read_to_end(&mut image)
    .unwrap();
    std::fs::write(&path, image).unwrap();

    let (ino, sub);
    {
        let mut fs = open(&path);
        ino = fs.create_file(2, b"original", 0o644, 0, 0).unwrap();
        let mut file = fs.open_file(ino, true).unwrap();
        file.write_at(0, b"shared contents").unwrap();
        drop(file);
        sub = fs.mkdir(2, b"sub", 0o755).unwrap();

        // A second name in the same directory and one in another.
        fs.hard_link(2, b"alias", ino).unwrap();
        fs.hard_link(sub, b"deep", ino).unwrap();
        assert_eq!(fs.read_inode(ino).unwrap().links_count(), 3);
        assert_eq!(fs.lookup(2, b"alias").unwrap(), Some(ino));
        assert_eq!(fs.lookup(sub, b"deep").unwrap(), Some(ino));

        // Writing through one name shows through the others.
        let mut file = fs.open_file(ino, true).unwrap();
        file.write_at(0, b"SHARED").unwrap();
        drop(file);
        assert_eq!(read_all(&mut fs, ino), b"SHARED contents");

        // Refusals: a directory, a taken name.
        assert!(fs.hard_link(2, b"dirlink", sub).is_err());
        assert!(fs.hard_link(2, b"alias", ino).is_err());
        assert_eq!(fs.read_inode(ino).unwrap().links_count(), 3);

        // Removing names keeps the data until the last one.
        fs.unlink(2, b"original", ino).unwrap();
        fs.unlink(2, b"alias", ino).unwrap();
        assert_eq!(fs.read_inode(ino).unwrap().links_count(), 1);
        assert_eq!(read_all(&mut fs, ino), b"SHARED contents");
        fs.flush().unwrap();
    }

    // It is still there after a remount, under the one remaining name.
    let mut fs = open(&path);
    assert_eq!(fs.lookup(sub, b"deep").unwrap(), Some(ino));
    assert_eq!(read_all(&mut fs, ino), b"SHARED contents");
    fs.unlink(sub, b"deep", ino).unwrap();
    assert_eq!(fs.lookup(sub, b"deep").unwrap(), None);
}

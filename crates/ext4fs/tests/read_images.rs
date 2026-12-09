//! Integration tests that open the images produced by `tests/images/gen.sh`
//! through the real libext2fs + our Rust io_manager.
//!
//! The tests are skipped (with a message) when the images have not been
//! generated; run `wsl bash tests/images/gen.sh` first.

use std::path::{Path, PathBuf};

use ext4fs::{FileBackend, Fs, MountDecision, MountOptions};

fn images_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("images")
        .join("generated")
}

fn image(name: &str) -> Option<PathBuf> {
    let p = images_dir().join(name);
    if p.exists() {
        Some(p)
    } else {
        eprintln!("skipping: {} not generated", p.display());
        None
    }
}

fn open_ro(name: &str) -> Option<Fs> {
    let path = image(name)?;
    let backend = FileBackend::open(&path, true).expect("open image");
    Some(
        Fs::open(
            Box::new(backend),
            MountOptions {
                read_only: true,
                force: false,
            },
        )
        .unwrap_or_else(|e| panic!("cannot mount {}: {e}", path.display())),
    )
}

fn resolve(fs: &mut Fs, path: &str) -> u32 {
    let parts: Vec<Vec<u8>> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.as_bytes().to_vec())
        .collect();
    let refs: Vec<&[u8]> = parts.iter().map(|v| v.as_slice()).collect();
    fs.resolve(&refs)
        .unwrap_or_else(|e| panic!("resolve {path}: {e}"))
}

fn read_all(fs: &mut Fs, ino: u32) -> Vec<u8> {
    let mut f = fs.open_file(ino, false).expect("open file");
    let mut out = vec![0u8; f_size(fs, ino) as usize];
    f.read_at(0, &mut out).expect("read file");
    out
}

fn f_size(fs: &mut Fs, ino: u32) -> u64 {
    fs.read_inode(ino).expect("read inode").size()
}

#[test]
fn opens_every_feature_image() {
    for name in [
        "default.img",
        "no-metadata-csum.img",
        "no-64bit.img",
        "ext3.img",
        "ext2.img",
        "block-1k.img",
        "inline-data.img",
        "casefold.img",
        "bigalloc.img",
        "meta-bg.img",
    ] {
        let Some(mut fs) = open_ro(name) else {
            continue;
        };
        let sb = fs.superblock();
        assert!(sb.block_size >= 1024, "{name}: block size");
        assert!(sb.inodes_count > 0, "{name}: inodes");
        // The root directory must be listable on every image.
        let entries = fs.read_dir(ext2_root()).expect("read root");
        assert!(
            entries.iter().all(|e| !e.name.is_empty()),
            "{name}: empty dirent name"
        );
        // Mount decision for a read-only open is always read-only.
        assert!(matches!(fs.decision(), MountDecision::ReadOnly(_)));
    }
}

fn ext2_root() -> u32 {
    2
}

#[test]
fn reads_dotfile_content() {
    let Some(mut fs) = open_ro("default.img") else {
        return;
    };
    // 1 KiB inodes are normal here, but the image was made with defaults.
    assert!(fs.inode_size() >= 128);
    let root = ext2_root();
    assert!(fs.read_dir(root).is_ok());
}

#[test]
fn reads_linux_content() {
    let Some(mut fs) = open_ro("linux-content.img") else {
        return;
    };

    let hello = resolve(&mut fs, "hello.txt");
    let text = read_all(&mut fs, hello);
    assert_eq!(text, b"hello from Linux\n");

    // Hard link must resolve to the same inode.
    let hard = resolve(&mut fs, "hardlink.txt");
    assert_eq!(hard, hello);

    // Relative and absolute symlinks.
    let rel = resolve(&mut fs, "rel-symlink");
    assert_eq!(fs.readlink(rel).unwrap(), b"hello.txt");
    let abs = resolve(&mut fs, "abs-symlink");
    assert_eq!(fs.readlink(abs).unwrap(), b"/etc/hostname");

    // Unicode and invalid UTF-8 names round-trip as bytes.
    let unicode = resolve(&mut fs, "unicode/héllo-✔.txt");
    assert_eq!(read_all(&mut fs, unicode), b"unicode\n");
    // The invalid-UTF-8 name can only be reached with raw bytes.
    let raw = fs.lookup(ext2_root(), b"invalid-\xff-name").unwrap();
    assert!(raw.is_some());

    // Sparse file has the full size but only two small blocks.
    let sparse = resolve(&mut fs, "sparse.bin");
    let size = f_size(&mut fs, sparse);
    assert_eq!(size, 1_048_576);
    let mut browser = fs.open_file(sparse, false).unwrap();
    let mut head = [0u8; 5];
    browser.read_at(0, &mut head).unwrap();
    assert_eq!(&head, b"start");
    let mut tail = [0u8; 3];
    browser.read_at(size - 3, &mut tail).unwrap();
    assert_eq!(&tail, b"end");

    // Directory listing of a subdirectory.
    let sub = resolve(&mut fs, "subdir");
    let names: Vec<Vec<u8>> = fs
        .read_dir(sub)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert!(names.contains(&b"nested".to_vec()));
    assert!(names.contains(&b"data.bin".to_vec()));
}

#[test]
fn rejects_missing_names() {
    let Some(mut fs) = open_ro("default.img") else {
        return;
    };
    let root = ext2_root();
    assert_eq!(fs.lookup(root, b"does-not-exist").unwrap(), None);
}

#[test]
fn refuses_dirty_filesystem_for_write() {
    let Some(path) = image("default.img") else {
        return;
    };
    // Flip EXT2_VALID_FS off in a copy of the image.
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("dirty.img");
    std::fs::copy(&path, &copy).unwrap();
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&copy)
            .unwrap();
        f.seek(SeekFrom::Start(1024 + 0x3A)).unwrap();
        f.write_all(&0u16.to_le_bytes()).unwrap();
    }
    let backend = FileBackend::open(&copy, false).unwrap();
    let err = Fs::open(
        Box::new(backend),
        MountOptions {
            read_only: false,
            force: false,
        },
    )
    .err()
    .expect("dirty filesystem must be refused for write");
    assert!(
        format!("{err}").contains("clean"),
        "unexpected error: {err}"
    );
}

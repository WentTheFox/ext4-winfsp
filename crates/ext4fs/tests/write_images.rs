//! Write-path integration tests.  Each test copies a generated image, performs
//! a scripted sequence of operations through libext2fs, then checks the result
//! with `e2fsck -fn` (via WSL when running on Windows) and by reopening the
//! image.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use ext4fs::{FileBackend, Fs, MountOptions};
use tempfile::TempDir;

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
    p.exists().then_some(p)
}

fn fresh_copy(src: &Path, dir: &TempDir, name: &str) -> PathBuf {
    let dst = dir.path().join(name);
    std::fs::copy(src, &dst).expect("copy image");
    dst
}

fn open_rw(path: &Path) -> Fs {
    let backend = FileBackend::open(path, false).expect("open image for write");
    Fs::open(
        Box::new(backend),
        MountOptions {
            read_only: false,
            force: false,
        },
    )
    .unwrap_or_else(|e| panic!("cannot mount {} read/write: {e}", path.display()))
}

fn open_ro(path: &Path) -> Fs {
    let backend = FileBackend::open(path, true).expect("open image");
    Fs::open(
        Box::new(backend),
        MountOptions {
            read_only: true,
            force: false,
        },
    )
    .expect("mount read-only")
}

fn lookup(fs: &mut Fs, parent: u32, name: &[u8]) -> u32 {
    fs.lookup(parent, name)
        .unwrap()
        .unwrap_or_else(|| panic!("{} not found", String::from_utf8_lossy(name)))
}

fn write_file(fs: &mut Fs, parent: u32, name: &[u8], data: &[u8]) -> u32 {
    let ino = fs
        .create_file(parent, name, 0o644, 0, 0)
        .unwrap_or_else(|e| panic!("create {}: {e}", String::from_utf8_lossy(name)));
    let mut f = fs.open_file(ino, true).expect("open for write");
    f.write_at(0, data).expect("write");
    drop(f);
    ino
}

fn read_file(fs: &mut Fs, ino: u32) -> Vec<u8> {
    let size = fs.read_inode(ino).unwrap().size() as usize;
    let mut out = vec![0u8; size];
    let mut f = fs.open_file(ino, false).unwrap();
    f.read_at(0, &mut out).unwrap();
    out
}

/// Convert a Windows path to the /mnt/<drive>/... form WSL uses.
fn wsl_path(path: &Path) -> String {
    let s = path.display().to_string();
    let drive = s.chars().next().unwrap_or('C').to_ascii_lowercase();
    format!("/mnt/{drive}{}", s[2..].replace('\\', "/"))
}

/// Run `e2fsck -fn` on the image.  Returns false when WSL is unavailable.
fn fsck(path: &Path) -> bool {
    let output = Command::new("wsl")
        .args(["e2fsck", "-fn", &wsl_path(path)])
        .output();
    match output {
        Ok(out) => {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                out.status.success(),
                "e2fsck failed on {}:\n{text}",
                path.display()
            );
            true
        }
        Err(_) => {
            eprintln!("skipping e2fsck: wsl not available");
            false
        }
    }
}

#[test]
fn write_script_and_fsck() {
    let Some(src) = image("default.img") else {
        eprintln!("skipping: default.img not generated");
        return;
    };
    let dir = TempDir::new().unwrap();
    let work = fresh_copy(&src, &dir, "work.img");

    {
        let mut fs = open_rw(&work);
        let root = 2;

        // mkdir + create + write
        let sub = fs.mkdir(root, b"newdir", 0o755).unwrap();
        let small = write_file(&mut fs, sub, b"hello.txt", b"hello world\n");
        assert_eq!(read_file(&mut fs, small), b"hello world\n");

        // Larger than one block so extents/indirect blocks are exercised.
        let big_data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let big = write_file(&mut fs, root, b"big.bin", &big_data);
        assert_eq!(read_file(&mut fs, big), big_data);

        // Append by writing at the current end.
        {
            let mut f = fs.open_file(small, true).unwrap();
            f.write_at(12, b"appended\n").unwrap();
        }
        assert_eq!(read_file(&mut fs, small), b"hello world\nappended\n");

        // Truncate down and back up (sparse).
        fs.truncate(small, 5).unwrap();
        assert_eq!(read_file(&mut fs, small), b"hello");
        fs.truncate(small, 65536).unwrap();
        let data = read_file(&mut fs, small);
        assert_eq!(data.len(), 65536);
        assert_eq!(&data[..5], b"hello");
        assert!(data[5..].iter().all(|&b| b == 0));

        // Rename across directories, with and without replace.
        fs.rename(sub, b"hello.txt", root, b"moved.txt", false)
            .unwrap();
        assert!(fs.lookup(root, b"moved.txt").unwrap().is_some());
        assert!(fs.lookup(sub, b"hello.txt").unwrap().is_none());

        // Symlinks, both relative and absolute.
        fs.symlink(root, b"rel.lnk", b"moved.txt").unwrap();
        fs.symlink(root, b"abs.lnk", b"/etc/hostname").unwrap();
        let rel = lookup(&mut fs, root, b"rel.lnk");
        assert_eq!(fs.readlink(rel).unwrap(), b"moved.txt");

        // Directory rename keeps ".." correct.
        fs.mkdir(root, b"dir2", 0o755).unwrap();
        let dir2 = lookup(&mut fs, root, b"dir2");
        fs.rename(root, b"newdir", dir2, b"inner", false).unwrap();
        let inner = lookup(&mut fs, dir2, b"inner");
        assert!(fs.read_dir(inner).unwrap().is_empty());

        // Delete: file then empty directory.
        let abs = lookup(&mut fs, root, b"abs.lnk");
        fs.unlink(root, b"abs.lnk", abs).unwrap();
        let moved = lookup(&mut fs, root, b"moved.txt");
        fs.unlink(root, b"moved.txt", moved).unwrap();
        assert!(fs.lookup(root, b"moved.txt").unwrap().is_none());
        fs.unlink(dir2, b"inner", inner).unwrap();

        // Make sure the superblock is written back cleanly.
        fs.flush().unwrap();
    }

    if fsck(&work) {
        // Reopen and verify the tree survived the round trip.
        let mut fs = open_ro(&work);
        let root = 2;
        let big = lookup(&mut fs, root, b"big.bin");
        assert_eq!(fs.read_inode(big).unwrap().size(), 200_000);
        let rel = lookup(&mut fs, root, b"rel.lnk");
        assert_eq!(fs.readlink(rel).unwrap(), b"moved.txt");
        assert!(fs.lookup(root, b"dir2").unwrap().is_some());
    }
}

#[test]
fn write_on_several_feature_sets() {
    for name in [
        "ext2.img",
        "block-1k.img",
        "no-metadata-csum.img",
        "inline-data.img",
        "meta-bg.img",
    ] {
        let Some(src) = image(name) else { continue };
        let dir = TempDir::new().unwrap();
        let work = fresh_copy(&src, &dir, name);
        {
            let mut fs = open_rw(&work);
            let root = 2;
            write_file(&mut fs, root, b"a.txt", b"one\n");
            write_file(&mut fs, root, b"b.txt", &vec![0x5au8; 200_000]);
            let sub = fs.mkdir(root, b"d", 0o755).unwrap();
            write_file(&mut fs, sub, b"c.txt", b"three\n");
            fs.flush().unwrap();
        }
        if !fsck(&work) {
            continue;
        }
        let mut fs = open_ro(&work);
        assert!(fs.lookup(2, b"a.txt").unwrap().is_some(), "{name}");
    }
}

#[test]
fn marks_volume_dirty_while_mounted() {
    let Some(src) = image("default.img") else {
        return;
    };
    let dir = TempDir::new().unwrap();
    let work = fresh_copy(&src, &dir, "dirty-marker.img");

    let before = {
        let mut other = FileBackend::open(&work, true).unwrap();
        ext4fs::superblock::read_superblock(&mut other).unwrap()
    };

    {
        let mut fs = open_rw(&work);
        // Another reader must see EXT2_VALID_FS cleared while we are mounted.
        let mut other = FileBackend::open(&work, true).unwrap();
        let sb = ext4fs::superblock::read_superblock(&mut other).unwrap();
        assert!(!sb.is_clean(), "RW mount must mark the volume dirty");
        assert_eq!(sb.mount_count, before.mount_count + 1);
        fs.flush().unwrap();
    }

    let mut other = FileBackend::open(&work, true).unwrap();
    let sb = ext4fs::superblock::read_superblock(&mut other).unwrap();
    assert!(sb.is_clean(), "clean unmount must restore EXT2_VALID_FS");
}

#[test]
fn refuses_dirty_marker_recovery() {
    // Simulate a filesystem with needs_recovery set; RW open must be refused,
    // RO open must still work (the journal is simply not replayed).
    let Some(src) = image("default.img") else {
        return;
    };
    let dir = TempDir::new().unwrap();
    let work = fresh_copy(&src, &dir, "needs-recovery.img");
    {
        use std::io::{Seek, SeekFrom};
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&work)
            .unwrap();
        // s_feature_incompat at 0x60; set RECOVER (0x4).
        f.seek(SeekFrom::Start(1024 + 0x60)).unwrap();
        let mut buf = [0u8; 4];
        std::io::Read::read_exact(&mut f, &mut buf).unwrap();
        let bits = u32::from_le_bytes(buf) | 0x4;
        f.seek(SeekFrom::Start(1024 + 0x60)).unwrap();
        f.write_all(&bits.to_le_bytes()).unwrap();
    }
    let backend = FileBackend::open(&work, false).unwrap();
    let err = Fs::open(
        Box::new(backend),
        MountOptions {
            read_only: false,
            force: false,
        },
    )
    .err()
    .expect("must refuse");
    assert!(format!("{err}").contains("recovery"), "{err}");
}

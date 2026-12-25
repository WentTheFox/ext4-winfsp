//! Write-path integration tests.  Each test copies a generated image, performs
//! a scripted sequence of operations through libext2fs, then checks the result
//! with `e2fsck -fn` (via WSL when running on Windows) and by reopening the
//! image.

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
    fsck_with(path, "-fn", false)
}

/// Run `e2fsck -fy` (i.e. allow repairs, including journal replay).
fn fsck_repair(path: &Path) -> bool {
    fsck_with(path, "-fy", true)
}

/// `wsl.exe` sometimes fails when several instances are started at once, and
/// every test in this file shells out to `e2fsck`, so serialise them.
static WSL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn fsck_with(path: &Path, flag: &str, may_repair: bool) -> bool {
    let _guard = WSL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let output = Command::new("wsl")
        .args(["e2fsck", flag, &wsl_path(path)])
        .output();
    match output {
        Ok(out) => {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            // e2fsck exits 1 when it corrected something (`-fy` after a
            // journal replay always does); 0 is "nothing to do", and 2 also
            // means corrected (with a reboot request).
            let acceptable = |code: i32| code == 0 || (may_repair && (code == 1 || code == 2));
            assert!(
                out.status.code().is_some_and(acceptable),
                "e2fsck {flag} failed on {}:\n{text}",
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

/// A file that never receives data must still carry a valid (empty) extent
/// header; all zeros makes e2fsck report "corrupt extent header".
#[test]
fn empty_files_have_a_valid_extent_header() {
    let Some(src) = image("default.img") else {
        eprintln!("skipping: default.img not generated");
        return;
    };
    let dir = TempDir::new().unwrap();
    let work = fresh_copy(&src, &dir, "work.img");
    {
        let mut fs = open_rw(&work);
        let empty = write_file(&mut fs, 2, b"empty.bin", b"");
        // Also: data written, then truncated back to nothing.
        let shrunk = write_file(&mut fs, 2, b"shrunk.bin", &[7u8; 10_000]);
        fs.truncate(shrunk, 0).unwrap();
        assert_eq!(fs.read_inode(empty).unwrap().size(), 0);
        assert_eq!(fs.read_inode(shrunk).unwrap().size(), 0);
        fs.flush().unwrap();
    }
    // fsck() fails the test if e2fsck finds any error.
    fsck(&work);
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
        // Leave work pending so the drop path has to commit it (the WinFsp
        // mount only ever exits through `Drop`, without an explicit flush).
        fs.create_file(2, b"pending.txt", 0o644, 0, 0).unwrap();
    }

    let mut other = FileBackend::open(&work, true).unwrap();
    let sb = ext4fs::superblock::read_superblock(&mut other).unwrap();
    assert!(sb.is_clean(), "clean unmount must restore EXT2_VALID_FS");
}

#[test]
fn replays_a_journal_that_needs_recovery() {
    // A filesystem marked "needs recovery" used to be refused; it now gets
    // its journal replayed at mount.  Produce that state the way a crash
    // would: mount RW (which sets the flag) and vanish without unmounting.
    let Some(src) = image("default.img") else {
        return;
    };
    let dir = TempDir::new().unwrap();
    let work = fresh_copy(&src, &dir, "needs-recovery.img");
    let fs = open_rw(&work);
    std::mem::forget(fs);

    let sb = {
        let mut backend = FileBackend::open(&work, true).unwrap();
        ext4fs::superblock::read_superblock(&mut backend).unwrap()
    };
    assert!(
        sb.needs_recovery(),
        "a crash must leave the recovery flag set"
    );
    assert!(!sb.is_clean(), "a crash must leave the fs marked in use");

    let mut fs = open_rw(&work);
    assert_eq!(fs.lookup(2, b"lost+found").unwrap(), Some(11));
    fs.flush().unwrap();
    drop(fs);
    if fsck(&work) {
        let sb = {
            let mut backend = FileBackend::open(&work, true).unwrap();
            ext4fs::superblock::read_superblock(&mut backend).unwrap()
        };
        assert!(sb.is_clean(), "a clean unmount must leave the fs clean");
        assert!(!sb.needs_recovery());
    }
}

#[test]
fn a_large_data_write_survives_a_crash() {
    // File contents take a shortcut straight to their final blocks (ext4
    // `data=ordered`), while everything `ext2fs_file_write` touches as
    // metadata -- notably the inode table block and extent tree blocks -- is
    // still journalled.  Crash after the commit record and let e2fsck replay
    // it: the metadata must be consistent and the data must be there.
    for image_name in ["default.img", "block-4k.img"] {
        let Some(src) = image(image_name) else {
            continue;
        };
        let dir = TempDir::new().unwrap();
        let work = fresh_copy(&src, &dir, "big.img");

        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let mut fs = open_rw(&work);
        let ino = fs.create_file(2, b"big.bin", 0o644, 0, 0).unwrap();
        {
            let mut file = fs.open_file(ino, true).unwrap();
            // Several calls, so the file grows across several transactions and
            // the later ones are pure data writes into existing extents.
            for chunk in data.chunks(70_000) {
                let offset = (chunk.as_ptr() as usize - data.as_ptr() as usize) as u64;
                file.write_at(offset, chunk).unwrap();
            }
        }
        fs.set_crash_after_commit(true);
        assert!(
            fs.flush().is_err(),
            "the simulated crash must surface as an error"
        );
        std::mem::forget(fs);

        if !fsck_repair(&work) {
            return;
        }
        assert!(fsck(&work), "replayed image is still not clean");
        let mut fs = open_ro(&work);
        let ino = lookup(&mut fs, 2, b"big.bin");
        assert_eq!(read_file(&mut fs, ino), data);
    }
}

#[test]
fn a_committed_but_uncheckpointed_transaction_is_replayed() {
    // Simulate a crash: write a file, let the transaction reach the journal,
    // and skip the checkpoint.  e2fsck must recover it.  Both superblock
    // locations are exercised (1 KiB blocks put it at block 1, 4 KiB blocks
    // at offset 1024 inside block 0).
    for image_name in ["default.img", "block-4k.img"] {
        let Some(src) = image(image_name) else {
            continue;
        };
        let dir = TempDir::new().unwrap();
        let work = fresh_copy(&src, &dir, "crash.img");

        let mut fs = open_rw(&work);
        let ino = fs.create_file(2, b"survivor.txt", 0o644, 0, 0).unwrap();
        {
            let mut file = fs.open_file(ino, true).unwrap();
            file.write_at(0, b"written before the crash\n").unwrap();
        }
        fs.set_crash_after_commit(true);
        let result = fs.flush();
        assert!(
            result.is_err(),
            "the simulated crash must surface as an error"
        );
        // Leave the filesystem exactly as the crashed process would: no
        // clean unmount, no second chance to checkpoint.
        std::mem::forget(fs);

        if !fsck_repair(&work) {
            return;
        }
        // After the replay the image must be completely clean.
        assert!(fsck(&work), "replayed image is still not clean");

        let mut fs = open_ro(&work);
        let ino = lookup(&mut fs, 2, b"survivor.txt");
        assert_eq!(read_file(&mut fs, ino), b"written before the crash\n");
    }
}

/// File contents bypass the journal, so what the driver remembers about a
/// block's on-disk bytes must be dropped when they do.  Otherwise a block that
/// goes directory -> file data -> identical directory loses the last write.
#[test]
fn a_directory_block_reused_after_file_data_is_written_again() {
    for image_name in ["default.img", "block-4k.img"] {
        let Some(src) = image(image_name) else {
            continue;
        };
        let dir = TempDir::new().unwrap();
        let work = fresh_copy(&src, &dir, "work.img");
        {
            let mut fs = open_rw(&work);
            let first = fs.mkdir(2, b"d", 0o755).unwrap();
            fs.flush().unwrap();
            fs.unlink(2, b"d", first).unwrap();
            fs.flush().unwrap();
            let data = vec![0xAA; fs.block_size() as usize];
            let file = write_file(&mut fs, 2, b"f", &data);
            fs.flush().unwrap();
            fs.unlink(2, b"f", file).unwrap();
            fs.flush().unwrap();
            fs.mkdir(2, b"d", 0o755).unwrap();
            fs.flush().unwrap();
        }
        {
            let mut fs = open_ro(&work);
            let again = lookup(&mut fs, 2, b"d");
            assert!(fs.read_dir(again).unwrap().is_empty(), "{image_name}");
        }
        fsck(&work);
    }
}

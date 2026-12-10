//! The directory name cache must never disagree with the directory.
//!
//! Directories of 16 KiB or more get their listing cached on first lookup.
//! This fills one well past that and mixes every kind of change, checking each
//! lookup (present names, absent names, and the full listing) against a model
//! after every phase.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

use ext4fs::{Fs, MemBackend, MountOptions};

fn open() -> Fs {
    let file = std::fs::File::open(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/images/crash-small.img.gz"),
    )
    .expect("committed test image");
    let mut image = Vec::new();
    flate2::read::GzDecoder::new(file)
        .read_to_end(&mut image)
        .unwrap();
    Fs::open(
        Box::new(MemBackend::new(image)),
        MountOptions {
            read_only: false,
            force: false,
        },
    )
    .expect("mount")
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

/// Every name in `model` resolves to its inode, names that should not exist
/// do not, and a fresh listing equals the model.
fn check(fs: &mut Fs, dir: u32, model: &BTreeMap<Vec<u8>, u32>, absent: &[Vec<u8>], what: &str) {
    for (name, ino) in model {
        assert_eq!(
            fs.lookup(dir, name).unwrap(),
            Some(*ino),
            "{what}: lookup of {}",
            String::from_utf8_lossy(name)
        );
    }
    for name in absent {
        assert_eq!(
            fs.lookup(dir, name).unwrap(),
            None,
            "{what}: {} should be absent",
            String::from_utf8_lossy(name)
        );
    }
    let listed: BTreeSet<Vec<u8>> = fs
        .read_dir(dir)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    let expect: BTreeSet<Vec<u8>> = model.keys().cloned().collect();
    assert_eq!(listed, expect, "{what}: listing");
}

#[test]
fn lookups_stay_consistent_through_every_kind_of_change() {
    let mut fs = open();
    let big = fs.mkdir(2, b"big", 0o755).unwrap();
    let other = fs.mkdir(2, b"other", 0o755).unwrap();
    let mut model: BTreeMap<Vec<u8>, u32> = BTreeMap::new();
    let mut gone: Vec<Vec<u8>> = Vec::new();
    let mut rng = Rng(42);

    // Grow well past the caching threshold (16 KiB).
    for i in 0..1500 {
        let name = format!("file-{i:05}").into_bytes();
        let ino = fs.create_file(big, &name, 0o644, 0, 0).unwrap();
        model.insert(name, ino);
    }
    assert!(
        fs.read_inode(big).unwrap().size() >= 16 * 1024,
        "the directory is too small to exercise the cache"
    );
    check(&mut fs, big, &model, &[b"nope".to_vec()], "after creates");

    // Unlink a few hundred (some of them looked up first, so they are cached).
    for _ in 0..300 {
        let keys: Vec<Vec<u8>> = model.keys().cloned().collect();
        let name = keys[rng.below(keys.len() as u64) as usize].clone();
        let ino = fs.lookup(big, &name).unwrap().unwrap();
        fs.unlink(big, &name, ino).unwrap();
        model.remove(&name);
        gone.push(name);
    }
    check(&mut fs, big, &model, &gone, "after unlinks");

    // Rename within the directory, over an existing name, and across directories.
    for i in 0..150 {
        let keys: Vec<Vec<u8>> = model.keys().cloned().collect();
        let old = keys[rng.below(keys.len() as u64) as usize].clone();
        let new = format!("renamed-{i:04}").into_bytes();
        let ino = model.remove(&old).unwrap();
        fs.rename(big, &old, big, &new, false).unwrap();
        model.insert(new, ino);
        gone.push(old);
    }
    check(&mut fs, big, &model, &gone, "after renames");

    let mut other_model: BTreeMap<Vec<u8>, u32> = BTreeMap::new();
    for _ in 0..60 {
        let keys: Vec<Vec<u8>> = model.keys().cloned().collect();
        let old = keys[rng.below(keys.len() as u64) as usize].clone();
        let ino = model.remove(&old).unwrap();
        fs.rename(big, &old, other, &old, false).unwrap();
        other_model.insert(old.clone(), ino);
        gone.push(old);
    }
    check(&mut fs, big, &model, &gone, "after moving out");
    check(&mut fs, other, &other_model, &[], "other directory");
    // ... and back again.
    let moved: Vec<Vec<u8>> = other_model.keys().cloned().collect();
    for name in moved {
        let ino = other_model.remove(&name).unwrap();
        fs.rename(other, &name, big, &name, false).unwrap();
        model.insert(name.clone(), ino);
        gone.retain(|g| g != &name);
    }
    check(&mut fs, big, &model, &gone, "after moving back");
    check(&mut fs, other, &other_model, &[], "other, emptied");

    // mkdir and symlink insert entries behind the cache's back in C.
    for i in 0..40 {
        let d = format!("sub-{i:03}").into_bytes();
        let ino = fs.mkdir(big, &d, 0o755).unwrap();
        model.insert(d, ino);
        let l = format!("link-{i:03}").into_bytes();
        let ino = fs.symlink(big, &l, b"file-00000").unwrap();
        model.insert(l, ino);
    }
    check(&mut fs, big, &model, &gone, "after mkdir and symlink");

    // Replace an existing name by renaming over it.
    let keys: Vec<Vec<u8>> = model
        .iter()
        .filter(|(n, _)| n.starts_with(b"file-") || n.starts_with(b"renamed-"))
        .map(|(n, _)| n.clone())
        .collect();
    let (src, dst) = (keys[0].clone(), keys[1].clone());
    let ino = model.remove(&src).unwrap();
    fs.rename(big, &src, big, &dst, true).unwrap();
    model.insert(dst, ino);
    gone.push(src);
    check(&mut fs, big, &model, &gone, "after rename over");

    // Remove a subdirectory and recreate a name with a different inode.
    let sub = b"sub-000".to_vec();
    let ino = model.remove(&sub).unwrap();
    fs.unlink(big, &sub, ino).unwrap();
    let again = fs.create_file(big, &sub, 0o644, 0, 0).unwrap();
    model.insert(sub, again);
    check(&mut fs, big, &model, &gone, "after recreate");

    // Names that exist, are looked up, are changed and looked up once more.
    fs.flush().unwrap();
    check(&mut fs, big, &model, &gone, "after flush");
}

//! The io manager remembers recently read blocks.  Reads after every kind of
//! write must still see the new contents, so this runs a random mix of
//! operations and checks the whole tree against a model after each one.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use ext4fs::{Fs, MemBackend, MountOptions};

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) % n as u64) as usize
    }
}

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

fn read_all(fs: &mut Fs, dir: u32, name: &[u8]) -> Option<Vec<u8>> {
    let ino = fs.lookup(dir, name).unwrap()?;
    let size = fs.read_inode(ino).unwrap().size() as usize;
    let mut f = fs.open_file(ino, false).unwrap();
    let mut out = vec![0u8; size];
    let mut done = 0;
    while done < size {
        let n = f.read_at(done as u64, &mut out[done..]).unwrap();
        assert!(n > 0, "short read");
        done += n;
    }
    Some(out)
}

fn verify(fs: &mut Fs, dir: u32, model: &BTreeMap<Vec<u8>, Vec<u8>>, step: usize, what: &str) {
    let mut listed: Vec<Vec<u8>> = fs
        .read_dir(dir)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    listed.sort();
    let expect: Vec<Vec<u8>> = model.keys().cloned().collect();
    assert_eq!(listed, expect, "step {step} ({what}): listing");
    for (name, content) in model {
        let got = read_all(fs, dir, name).expect("file vanished");
        assert!(
            &got == content,
            "step {step} ({what}): {} differs (len {} vs {})",
            String::from_utf8_lossy(name),
            got.len(),
            content.len()
        );
    }
}

#[test]
fn reads_always_see_the_latest_writes() {
    let mut fs = open();
    let dir = fs.mkdir(2, b"work", 0o755).unwrap();
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut rng = Rng(99);
    let mut serial = 0usize;

    for step in 0..400 {
        let names: Vec<Vec<u8>> = model.keys().cloned().collect();
        let what = match (rng.below(10), names.is_empty()) {
            (0..=2, _) | (_, true) => {
                serial += 1;
                let name = format!("f{serial:04}").into_bytes();
                let ino = fs.create_file(dir, &name, 0o644, 0, 0).unwrap();
                let len = rng.below(20_000);
                let data: Vec<u8> = (0..len).map(|i| (i * 7 + serial) as u8).collect();
                if len > 0 {
                    fs.open_file(ino, true).unwrap().write_at(0, &data).unwrap();
                }
                model.insert(name, data);
                "create"
            }
            (3..=5, _) => {
                let name = names[rng.below(names.len())].clone();
                let ino = fs.lookup(dir, &name).unwrap().unwrap();
                let content = model.get_mut(&name).unwrap();
                let off = rng.below(content.len() + 3000);
                let len = 1 + rng.below(6000);
                let patch: Vec<u8> = (0..len).map(|i| (i + step) as u8 ^ 0x5A).collect();
                fs.open_file(ino, true)
                    .unwrap()
                    .write_at(off as u64, &patch)
                    .unwrap();
                if content.len() < off + len {
                    content.resize(off + len, 0);
                }
                content[off..off + len].copy_from_slice(&patch);
                "write"
            }
            (6, _) => {
                let name = names[rng.below(names.len())].clone();
                let ino = fs.lookup(dir, &name).unwrap().unwrap();
                let content = model.get_mut(&name).unwrap();
                let new_len = rng.below(content.len() + 1);
                fs.truncate(ino, new_len as u64).unwrap();
                content.truncate(new_len);
                "truncate"
            }
            (7, _) => {
                let name = names[rng.below(names.len())].clone();
                let ino = fs.lookup(dir, &name).unwrap().unwrap();
                fs.unlink(dir, &name, ino).unwrap();
                model.remove(&name);
                "unlink"
            }
            (8, _) => {
                let name = names[rng.below(names.len())].clone();
                serial += 1;
                let new = format!("r{serial:04}").into_bytes();
                fs.rename(dir, &name, dir, &new, false).unwrap();
                let c = model.remove(&name).unwrap();
                model.insert(new, c);
                "rename"
            }
            _ => {
                fs.flush().unwrap();
                "flush"
            }
        };
        verify(&mut fs, dir, &model, step, what);
    }
}

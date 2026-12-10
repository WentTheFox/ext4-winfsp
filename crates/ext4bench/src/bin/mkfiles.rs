//! Make a test image full of small files: `mkfiles OUT.img [FILES]`.
//!
//! Unpacks the bench image and fills it with directories of 4 KiB files, so a
//! mount of it can be walked without involving a real disk.

use std::io::Read;

use ext4fs::{FileBackend, Fs, MountOptions};

fn main() {
    let mut a = std::env::args().skip(1);
    let out = a.next().expect("OUT.img");
    let total: usize = a.next().map(|v| v.parse().unwrap()).unwrap_or(6000);
    let gz =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/images/bench.img.gz");
    let mut image = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(gz).unwrap())
        .read_to_end(&mut image)
        .unwrap();
    std::fs::write(&out, &image).unwrap();

    let mut fs = Fs::open(
        Box::new(FileBackend::open(&out, false).unwrap()),
        MountOptions {
            read_only: false,
            force: false,
        },
    )
    .expect("mount");
    let payload = vec![0x42u8; 4096];
    let mut made = 0;
    let mut d = 0;
    while made < total {
        let dir = fs.mkdir(2, format!("dir{d:03}").as_bytes(), 0o755).unwrap();
        for i in 0..100.min(total - made) {
            let ino = fs
                .create_file(dir, format!("file{i:03}").as_bytes(), 0o644, 0, 0)
                .unwrap();
            fs.open_file(ino, true)
                .unwrap()
                .write_at(0, &payload)
                .unwrap();
            made += 1;
        }
        d += 1;
    }
    fs.flush().unwrap();
    println!("{made} files in {d} directories -> {out}");
}

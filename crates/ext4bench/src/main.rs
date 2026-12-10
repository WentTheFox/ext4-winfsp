//! Performance measurements of the filesystem layer.
//!
//! Runs a fixed set of workloads against an in-memory copy of a committed
//! 256 MiB ext4 image (`tests/images/bench.img.gz`), so no disk, WSL or WinFsp
//! is involved and results depend only on the code and the machine.  Each
//! workload is repeated on a fresh copy and the *best* time is kept, which is
//! the least noisy estimate of what the code can do.
//!
//! Output is one JSON document on stdout, human-readable table on stderr:
//!
//! ```text
//! ext4bench [--repeat N] [--label TEXT]
//! ```
//!
//! Compare two result files with `scripts/bench-compare.py`.  Only the public
//! API of `ext4fs` is used, so the same program can be built against older
//! commits to measure a change before and after.

use std::io::Read;
use std::time::Instant;

use ext4fs::{Fs, MemBackend, MountOptions};

const ROOT: u32 = 2;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn load_image() -> Vec<u8> {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/images/bench.img.gz");
    let file = std::fs::File::open(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(file)
        .read_to_end(&mut out)
        .expect("decompress the bench image");
    out
}

fn mount(image: &[u8]) -> Fs {
    Fs::open(
        Box::new(MemBackend::new(image.to_vec())),
        MountOptions {
            read_only: false,
            force: false,
        },
    )
    .expect("mount the bench image")
}

fn name(prefix: &str, i: usize) -> Vec<u8> {
    format!("{prefix}-{i:06}").into_bytes()
}

struct Metric {
    name: &'static str,
    /// What one unit of work is, for the report ("op", "MiB").
    per: &'static str,
    /// Seconds for the best run.
    seconds: f64,
    /// Units of work done in a run.
    units: f64,
}

impl Metric {
    fn per_unit_us(&self) -> f64 {
        self.seconds / self.units * 1e6
    }
    fn rate(&self) -> f64 {
        self.units / self.seconds
    }
}

/// Run `setup` (untimed) then `work` (timed) `repeat` times on a fresh image
/// each time, keeping the best time of `work`.
fn measure<S, T>(
    name: &'static str,
    per: &'static str,
    units: f64,
    image: &[u8],
    repeat: usize,
    setup: impl Fn(&mut Fs) -> S,
    work: impl Fn(&mut Fs, S) -> T,
) -> Metric {
    let mut best = f64::MAX;
    for _ in 0..repeat {
        let mut fs = mount(image);
        let state = setup(&mut fs);
        let t = Instant::now();
        let out = work(&mut fs, state);
        fs.flush().expect("flush");
        let dt = t.elapsed().as_secs_f64();
        std::hint::black_box(out);
        best = best.min(dt);
    }
    Metric {
        name,
        per,
        seconds: best,
        units,
    }
}

fn populate(fs: &mut Fs, dir: u32, n: usize) -> Vec<Vec<u8>> {
    (0..n)
        .map(|i| {
            let nm = name("f", i);
            fs.create_file(dir, &nm, 0o644, 0, 0).unwrap();
            nm
        })
        .collect()
}

fn main() {
    let mut repeat = 3usize;
    let mut label = String::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--repeat" => {
                repeat = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .expect("--repeat N")
            }
            "--label" => label = args.next().expect("--label TEXT"),
            other => panic!("unknown argument {other}"),
        }
    }
    let image = load_image();
    let mut results: Vec<Metric> = Vec::new();

    // Looking up names in a directory of 5,000 entries (the shape of
    // /usr/lib on a real system).
    const BIG: usize = 5000;
    results.push(measure(
        "lookup_in_big_dir",
        "lookup",
        4000.0,
        &image,
        repeat,
        |fs| {
            let d = fs.mkdir(ROOT, b"big", 0o755).unwrap();
            let names = populate(fs, d, BIG);
            fs.flush().unwrap();
            (d, names)
        },
        |fs, (d, names)| {
            let mut rng = Rng(7);
            let mut found = 0u32;
            for _ in 0..4000 {
                let n = &names[rng.below(names.len())];
                found += fs.lookup(d, n).unwrap().is_some() as u32;
            }
            found
        },
    ));

    results.push(measure(
        "lookup_in_small_dir",
        "lookup",
        20000.0,
        &image,
        repeat,
        |fs| {
            let d = fs.mkdir(ROOT, b"small", 0o755).unwrap();
            let names = populate(fs, d, 40);
            fs.flush().unwrap();
            (d, names)
        },
        |fs, (d, names)| {
            let mut rng = Rng(8);
            let mut found = 0u32;
            for _ in 0..20000 {
                let n = &names[rng.below(names.len())];
                found += fs.lookup(d, n).unwrap().is_some() as u32;
            }
            found
        },
    ));

    results.push(measure(
        "list_big_dir",
        "listing",
        20.0,
        &image,
        repeat,
        |fs| {
            let d = fs.mkdir(ROOT, b"big", 0o755).unwrap();
            populate(fs, d, BIG);
            fs.flush().unwrap();
            d
        },
        |fs, d| {
            (0..20)
                .map(|_| fs.read_dir(d).unwrap().len())
                .sum::<usize>()
        },
    ));

    results.push(measure(
        "create_empty_files",
        "create",
        2000.0,
        &image,
        repeat,
        |fs| fs.mkdir(ROOT, b"d", 0o755).unwrap(),
        |fs, d| populate(fs, d, 2000).len(),
    ));

    results.push(measure(
        "create_in_big_dir",
        "create",
        1000.0,
        &image,
        repeat,
        |fs| {
            let d = fs.mkdir(ROOT, b"big", 0o755).unwrap();
            populate(fs, d, BIG);
            fs.flush().unwrap();
            d
        },
        |fs, d| {
            for i in 0..1000 {
                fs.create_file(d, &name("new", i), 0o644, 0, 0).unwrap();
            }
        },
    ));

    results.push(measure(
        "unlink_files",
        "unlink",
        2000.0,
        &image,
        repeat,
        |fs| {
            let d = fs.mkdir(ROOT, b"d", 0o755).unwrap();
            let names = populate(fs, d, 2000);
            fs.flush().unwrap();
            (d, names)
        },
        |fs, (d, names)| {
            for n in &names {
                let ino = fs.lookup(d, n).unwrap().unwrap();
                fs.unlink(d, n, ino).unwrap();
            }
        },
    ));

    results.push(measure(
        "rename_in_big_dir",
        "rename",
        1000.0,
        &image,
        repeat,
        |fs| {
            let d = fs.mkdir(ROOT, b"big", 0o755).unwrap();
            let names = populate(fs, d, BIG);
            fs.flush().unwrap();
            (d, names)
        },
        |fs, (d, names)| {
            for (i, n) in names.iter().take(1000).enumerate() {
                fs.rename(d, n, d, &name("renamed", i), false).unwrap();
            }
        },
    ));

    // Many small files: create + write 4 KiB each, then read them all back.
    const SMALL: usize = 1000;
    let payload = vec![0xA5u8; 4096];
    results.push(measure(
        "write_small_files",
        "file",
        SMALL as f64,
        &image,
        repeat,
        |fs| fs.mkdir(ROOT, b"s", 0o755).unwrap(),
        |fs, d| {
            for i in 0..SMALL {
                let ino = fs.create_file(d, &name("s", i), 0o644, 0, 0).unwrap();
                let mut f = fs.open_file(ino, true).unwrap();
                f.write_at(0, &payload).unwrap();
            }
        },
    ));
    results.push(measure(
        "read_small_files",
        "file",
        SMALL as f64,
        &image,
        repeat,
        |fs| {
            let d = fs.mkdir(ROOT, b"s", 0o755).unwrap();
            for i in 0..SMALL {
                let ino = fs.create_file(d, &name("s", i), 0o644, 0, 0).unwrap();
                let mut f = fs.open_file(ino, true).unwrap();
                f.write_at(0, &payload).unwrap();
            }
            fs.flush().unwrap();
            d
        },
        |fs, d| {
            let mut buf = vec![0u8; 4096];
            let mut total = 0usize;
            for i in 0..SMALL {
                let ino = fs.lookup(d, &name("s", i)).unwrap().unwrap();
                let mut f = fs.open_file(ino, false).unwrap();
                total += f.read_at(0, &mut buf).unwrap();
            }
            total
        },
    ));

    // Large sequential I/O: 64 MiB in 128 KiB requests (what Windows issues
    // for buffered copies).
    const MIB: usize = 64;
    let chunk = vec![0x5Au8; 128 * 1024];
    results.push(measure(
        "sequential_write",
        "MiB",
        MIB as f64,
        &image,
        repeat,
        |fs| fs.create_file(ROOT, b"big.bin", 0o644, 0, 0).unwrap(),
        |fs, ino| {
            let mut f = fs.open_file(ino, true).unwrap();
            for i in 0..(MIB * 8) {
                f.write_at((i * chunk.len()) as u64, &chunk).unwrap();
            }
        },
    ));
    results.push(measure(
        "sequential_read",
        "MiB",
        MIB as f64,
        &image,
        repeat,
        |fs| {
            let ino = fs.create_file(ROOT, b"big.bin", 0o644, 0, 0).unwrap();
            let mut f = fs.open_file(ino, true).unwrap();
            for i in 0..(MIB * 8) {
                f.write_at((i * chunk.len()) as u64, &chunk).unwrap();
            }
            drop(f);
            fs.flush().unwrap();
            ino
        },
        |fs, ino| {
            let mut f = fs.open_file(ino, false).unwrap();
            let mut buf = vec![0u8; 128 * 1024];
            let mut total = 0usize;
            for i in 0..(MIB * 8) {
                total += f.read_at((i * buf.len()) as u64, &mut buf).unwrap();
            }
            total
        },
    ));

    // Mount time (the image is clean, so no journal replay).  `measure`
    // mounts outside the timed region, hence the direct timing.
    {
        let mut best = f64::MAX;
        for _ in 0..repeat.max(3) {
            let backend = Box::new(MemBackend::new(image.clone()));
            let t = Instant::now();
            let fs = Fs::open(
                backend,
                MountOptions {
                    read_only: false,
                    force: false,
                },
            )
            .expect("mount");
            best = best.min(t.elapsed().as_secs_f64());
            drop(fs);
        }
        results.push(Metric {
            name: "mount",
            per: "mount",
            seconds: best,
            units: 1.0,
        });
    }

    // ---- report -----------------------------------------------------------
    eprintln!("{:<22} {:>12} {:>14}", "workload", "time/unit", "rate");
    for m in &results {
        let (t, r) = if m.per == "MiB" {
            (
                format!("{:.1} ms/MiB", m.per_unit_us() / 1000.0),
                format!("{:.0} MiB/s", m.rate()),
            )
        } else {
            (
                format!("{:.1} us/{}", m.per_unit_us(), m.per),
                format!("{:.0} {}/s", m.rate(), m.per),
            )
        };
        eprintln!("{:<22} {:>12} {:>14}", m.name, t, r);
    }

    let mut json = String::from("{\n");
    json += &format!("  \"label\": {:?},\n", label);
    json += &format!("  \"repeat\": {repeat},\n  \"metrics\": {{\n");
    for (i, m) in results.iter().enumerate() {
        json += &format!(
            "    \"{}\": {{\"seconds\": {:.6}, \"units\": {}, \"per\": \"{}\", \"us_per_unit\": {:.2}}}{}\n",
            m.name,
            m.seconds,
            m.units,
            m.per,
            m.per_unit_us(),
            if i + 1 < results.len() { "," } else { "" }
        );
    }
    json += "  }\n}\n";
    print!("{json}");
}

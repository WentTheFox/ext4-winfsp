//! Walk part of a real image the way the Windows driver does, and count what
//! reaches the device.
//!
//! ```text
//! walk IMAGE START_DIR [MAX_DIRS]
//! ```
//!
//! For every file this resolves the full path three times (the driver does it
//! for get_security_by_name, open, and the parent in open), lists the
//! directory, reads every entry's inode, and reads the first 64 KiB.  The
//! backend is wrapped to count device reads, bytes and time spent in them, so
//! the output shows whether a slow walk is I/O bound and why.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ext4fs::{Backend, FileBackend, Fs, MountOptions};

#[derive(Default)]
struct Counters {
    reads: u64,
    bytes: u64,
    nanos: u128,
}

struct Counting {
    inner: FileBackend,
    c: Arc<Mutex<Counters>>,
}

impl Backend for Counting {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let t = Instant::now();
        let r = self.inner.read_at(offset, buf);
        let mut c = self.c.lock().unwrap();
        c.reads += 1;
        c.bytes += buf.len() as u64;
        c.nanos += t.elapsed().as_nanos();
        r
    }
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        self.inner.write_at(offset, buf)
    }
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
    fn is_read_only(&self) -> bool {
        true
    }
}

fn components(path: &str) -> Vec<Vec<u8>> {
    path.split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.as_bytes().to_vec())
        .collect()
}

fn main() {
    let mut a = std::env::args().skip(1);
    let image = a.next().expect("IMAGE");
    let start = a.next().expect("START_DIR");
    let max_dirs: usize = a.next().map(|v| v.parse().unwrap()).unwrap_or(500);

    let c = Arc::new(Mutex::new(Counters::default()));
    let backend = Counting {
        inner: FileBackend::open(&image, true).expect("open image"),
        c: c.clone(),
    };
    let mut fs = Fs::open(
        Box::new(backend),
        MountOptions {
            read_only: true,
            force: false,
        },
    )
    .expect("mount");

    let mut stack = vec![start.trim_end_matches('/').to_string()];
    let (mut dirs, mut files, mut resolves) = (0usize, 0usize, 0usize);
    let t0 = Instant::now();
    let mut buf = vec![0u8; 65536];
    let mut last = (0u64, 0u64, 0u128, Instant::now());
    while let Some(dir) = stack.pop() {
        if dirs >= max_dirs {
            break;
        }
        dirs += 1;
        let comps = components(&dir);
        let refs: Vec<&[u8]> = comps.iter().map(|v| v.as_slice()).collect();
        let ino = match fs.resolve(&refs) {
            Ok(i) => i,
            Err(e) => {
                eprintln!("resolve {dir}: {e}");
                continue;
            }
        };
        let Ok(entries) = fs.read_dir(ino) else {
            continue;
        };
        for e in entries {
            let Ok(inode) = fs.read_inode(e.ino) else {
                continue;
            };
            let child = format!("{dir}/{}", String::from_utf8_lossy(&e.name));
            if inode.is_dir() {
                stack.push(child);
            } else if !inode.is_symlink() {
                files += 1;
                // What the driver does per file: resolve for the security
                // query, resolve for open, and resolve the parent.
                let cc = components(&child);
                let r: Vec<&[u8]> = cc.iter().map(|v| v.as_slice()).collect();
                for _ in 0..2 {
                    let _ = fs.resolve(&r);
                    resolves += 1;
                }
                let _ = fs.resolve(&r[..r.len() - 1]);
                resolves += 1;
                if inode.size() > 0 {
                    if let Ok(mut f) = fs.open_file(e.ino, false) {
                        let _ = f.read_at(0, &mut buf);
                    }
                }
            }
        }
        if dirs % 100 == 0 {
            let cs = c.lock().unwrap();
            let dt = last.3.elapsed().as_secs_f64();
            eprintln!(
                "dirs={dirs:5} files={files:6}  last100: {:.1}s, {} device reads, {:.1} MB, {:.0}% of time in reads",
                dt,
                cs.reads - last.0,
                (cs.bytes - last.1) as f64 / 1e6,
                (cs.nanos - last.2) as f64 / 1e9 / dt * 100.0
            );
            last = (cs.reads, cs.bytes, cs.nanos, Instant::now());
        }
    }
    let cs = c.lock().unwrap();
    let t = t0.elapsed().as_secs_f64();
    println!(
        "{dirs} dirs, {files} files, {resolves} path resolutions in {t:.1}s\n\
         device: {} reads, {:.1} MB, {:.1}s inside reads ({:.0}% of the run)\n\
         per file: {:.1} reads, {:.1} KB",
        cs.reads,
        cs.bytes as f64 / 1e6,
        cs.nanos as f64 / 1e9,
        cs.nanos as f64 / 1e9 / t * 100.0,
        cs.reads as f64 / files.max(1) as f64,
        cs.bytes as f64 / 1e3 / files.max(1) as f64
    );
}

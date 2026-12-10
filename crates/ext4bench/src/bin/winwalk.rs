//! Walk a mounted drive the way the earlier PowerShell script did, but native,
//! and say where the time goes.
//!
//! ```text
//! winwalk ROOT [MAX_DIRS] [MAX_SECONDS]
//! ```
//!
//! Depth-first, same order as `real-ro.ps1`: list a directory, then for each
//! file open it and read its first 64 KiB.  The report splits the wall time
//! into listing, opening and reading so a slow mount can be attributed.

use std::fs;
use std::io::Read;
use std::time::{Duration, Instant};

fn main() {
    let mut a = std::env::args().skip(1);
    let root = a.next().expect("ROOT");
    let max_dirs: usize = a.next().map(|v| v.parse().unwrap()).unwrap_or(5000);
    let max_secs: u64 = a.next().map(|v| v.parse().unwrap()).unwrap_or(540);

    let mut stack = vec![std::path::PathBuf::from(root)];
    let (mut dirs, mut files, mut links, mut errs) = (0usize, 0usize, 0usize, 0usize);
    let (mut t_list, mut t_open, mut t_read) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
    let mut buf = vec![0u8; 65536];
    let start = Instant::now();
    let mut slow: Vec<(Duration, String, usize)> = Vec::new();

    while let Some(dir) = stack.pop() {
        if dirs >= max_dirs || start.elapsed().as_secs() >= max_secs {
            break;
        }
        dirs += 1;
        let dstart = Instant::now();
        let t = Instant::now();
        let rd = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => {
                errs += 1;
                continue;
            }
        };
        // DirEntry::metadata on Windows comes from the listing itself.
        let entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
        t_list += t.elapsed();
        let n = entries.len();
        for e in entries {
            let Ok(md) = e.metadata() else {
                errs += 1;
                continue;
            };
            if md.file_type().is_symlink() {
                links += 1;
                continue;
            }
            if md.is_dir() {
                stack.push(e.path());
                continue;
            }
            files += 1;
            if md.len() > 0 && md.len() < 64 << 20 {
                let t = Instant::now();
                match fs::File::open(e.path()) {
                    Ok(mut f) => {
                        t_open += t.elapsed();
                        let t = Instant::now();
                        let _ = f.read(&mut buf);
                        t_read += t.elapsed();
                    }
                    Err(_) => {
                        t_open += t.elapsed();
                        errs += 1;
                    }
                }
            }
        }
        let took = dstart.elapsed();
        if took > Duration::from_secs(3) {
            slow.push((took, dir.display().to_string(), n));
        }
        if dirs % 500 == 0 {
            eprintln!(
                "dirs={dirs} files={files} t={:.0}s",
                start.elapsed().as_secs_f64()
            );
        }
    }
    let total = start.elapsed().as_secs_f64();
    println!(
        "RESULT dirs={dirs} files={files} links={links} errs={errs} in {total:.1}s ({:.0} files/s)",
        files as f64 / total
    );
    println!(
        "  listing {:.1}s | open {:.1}s ({:.2} ms/file) | read {:.1}s ({:.2} ms/file) | other {:.1}s",
        t_list.as_secs_f64(),
        t_open.as_secs_f64(),
        t_open.as_secs_f64() * 1e3 / files.max(1) as f64,
        t_read.as_secs_f64(),
        t_read.as_secs_f64() * 1e3 / files.max(1) as f64,
        total - (t_list + t_open + t_read).as_secs_f64()
    );
    slow.sort_by_key(|s| std::cmp::Reverse(s.0));
    for (d, p, n) in slow.iter().take(5) {
        println!("  slow dir {:.1}s ({n} entries): {p}", d.as_secs_f64());
    }
}

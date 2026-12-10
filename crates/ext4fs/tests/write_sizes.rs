//! How many commands a large sequential write turns into.  Some devices
//! (USB sticks) charge ~100 ms per command whatever its size, so a file
//! written as many small runs is slow however fast the device is.

use std::io::Read;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

use ext4fs::{Backend, Fs, IoStats, MemBackend, MountOptions, StatsBackend};

type Entry = (u64, usize, bool, [u8; 4]);

struct Log {
    inner: MemBackend,
    log: Arc<std::sync::Mutex<Vec<Entry>>>,
}
impl Backend for Log {
    fn read_at(&mut self, o: u64, b: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read_at(o, b)
    }
    fn write_at(&mut self, o: u64, b: &[u8]) -> std::io::Result<usize> {
        let mut h = [0u8; 4];
        let k = b.len().min(4);
        h[..k].copy_from_slice(&b[..k]);
        self.log.lock().unwrap().push((o, b.len(), false, h));
        self.inner.write_at(o, b)
    }
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.log.lock().unwrap().push((0, 0, true, [0; 4]));
        Ok(())
    }
    fn is_read_only(&self) -> bool {
        false
    }
}

#[test]
fn large_file_is_written_in_few_commands() {
    let file = std::fs::File::open(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/images/bench.img.gz"),
    )
    .unwrap();
    let mut image = Vec::new();
    flate2::read::GzDecoder::new(file)
        .read_to_end(&mut image)
        .unwrap();
    let stats = Arc::new(IoStats::default());
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let backend = StatsBackend::new(
        Box::new(Log {
            inner: MemBackend::new(image),
            log: log.clone(),
        }),
        stats.clone(),
    );
    let mut fs = Fs::open(
        Box::new(backend),
        MountOptions {
            read_only: false,
            force: false,
        },
    )
    .unwrap();
    let ino = fs.create_file(2, b"big.bin", 0o644, 0, 0).unwrap();
    let mut f = fs.open_file(ino, true).unwrap();
    let chunk = vec![0x5au8; 1 << 20];
    let (w0, b0) = (
        stats.device_writes.load(Relaxed),
        stats.device_write_bytes.load(Relaxed),
    );
    log.lock().unwrap().clear();
    for i in 0..64u64 {
        f.write_at(i << 20, &chunk).unwrap();
    }
    fs.flush().unwrap();
    let (w, b) = (
        stats.device_writes.load(Relaxed) - w0,
        stats.device_write_bytes.load(Relaxed) - b0,
    );
    for (o, l, fl, h) in log.lock().unwrap().iter() {
        if *fl {
            eprintln!("  FLUSH");
        } else {
            eprintln!(
                "  write @{:>9} KiB  len {:>6} KiB  head {:02x?}",
                o / 1024,
                l / 1024,
                h
            );
        }
    }
    eprintln!(
        "64 MiB file: {w} device writes, {} KiB each on average",
        b / w.max(1) / 1024
    );
    // ...and it must read back intact, including the last block of each write.
    let mut back = vec![0u8; 1 << 20];
    for i in 0..64u64 {
        let n = f.read_at(i << 20, &mut back).unwrap();
        assert_eq!(n, back.len());
        assert!(back.iter().all(|&b| b == 0x5a), "MiB {i} differs");
    }
    assert!(w <= 40, "{w} device writes for 64 MiB is too many");
}

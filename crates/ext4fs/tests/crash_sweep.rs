//! Power-loss sweep.
//!
//! A deterministic workload (create / append / overwrite / truncate / mkdir /
//! rename / unlink, with explicit sync points) runs against a simulated disk.
//! The disk "loses power" at every device event in turn -- each write call and
//! each flush -- and the test then mounts what survived with our own driver
//! (which replays the journal) and checks:
//!
//! * the volume mounts read/write and every file can be read back;
//! * the tree is exactly the state after some operation `k` that lies between
//!   the last *completed* sync point and the operation that was in flight
//!   (so nothing synced is lost, and nothing is half-applied);
//! * file contents match that state, except for files the workload modified in
//!   place (overwrite/truncate) since the last sync, which ext4 `data=ordered`
//!   does not make atomic;
//! * the recovered volume accepts new writes and re-reads them after a clean
//!   unmount;
//! * on a sample of crash points, `e2fsck -fn` (through WSL, when present)
//!   finds the recovered image clean.
//!
//! Two disk models are swept: `Ordered` (no volatile cache: everything issued
//! before the crash is durable, the crashing write may be torn at a sector
//! boundary) and `Reorder` (a volatile write cache: sectors written since the
//! last flush survive independently at random, seeded for reproducibility).
//! `Reorder` is the harsh one; it fails if the driver ever relies on write
//! ordering without a flush barrier in between.
//!
//! Knobs (environment): `EXT4_CRASH_STRIDE` (default 1, test every event),
//! `EXT4_CRASH_SEEDS` (reorder seeds per event, default 3),
//! `EXT4_CRASH_FSCK` (`all` to run e2fsck at every point, default a sample).

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use ext4fs::{Backend, Fs, MountOptions};

/// Atomic unit of the simulated disk.  4 KiB is the physical sector size of
/// current drives (512-byte logical sectors are emulated on top), so a power
/// cut never splits one; the 1 KiB superblock and its checksum therefore
/// cannot be torn, which real ext4 does not defend against either.
const SECTOR: usize = 4096;

// ---------------------------------------------------------------------------
// Simulated disk
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Model {
    Ordered,
    Reorder(u64),
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03 | 1)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

struct Disk {
    base: Arc<Vec<u8>>,
    durable: HashMap<u64, Box<[u8; SECTOR]>>,
    /// Written but not yet flushed (only used by `Model::Reorder`).
    pending: HashMap<u64, Box<[u8; SECTOR]>>,
    model: Model,
    events: u64,
    crash_at: Option<u64>,
    dead: bool,
    /// Sector writes issued since the disk was created (for sizing the sweep).
    writes: u64,
    /// Event log, kept only when tracing a single crash point.
    trace: Option<Vec<String>>,
}

impl Disk {
    fn new(base: Arc<Vec<u8>>, model: Model) -> Self {
        Disk {
            base,
            durable: HashMap::new(),
            pending: HashMap::new(),
            model,
            events: 0,
            crash_at: None,
            dead: false,
            writes: 0,
            trace: None,
        }
    }

    fn sector(&self, s: u64) -> [u8; SECTOR] {
        if let Some(p) = self.pending.get(&s) {
            return **p;
        }
        if let Some(d) = self.durable.get(&s) {
            return **d;
        }
        let mut out = [0u8; SECTOR];
        let start = (s as usize) * SECTOR;
        if start < self.base.len() {
            let end = (start + SECTOR).min(self.base.len());
            out[..end - start].copy_from_slice(&self.base[start..end]);
        }
        out
    }

    /// Does this event crash the machine?  Applies the power-loss policy.
    fn tick(&mut self, incoming: &[(u64, [u8; SECTOR])]) -> bool {
        self.events += 1;
        if let Some(t) = self.trace.as_mut() {
            let list: Vec<String> = incoming.iter().map(|(s, _)| s.to_string()).collect();
            let what = if incoming.is_empty() {
                "FLUSH".to_string()
            } else {
                format!("write sectors [{}]", list.join(","))
            };
            t.push(format!("#{} {what}", self.events));
        }
        if self.crash_at != Some(self.events) {
            return false;
        }
        match self.model {
            Model::Ordered => {
                // Everything before this event is already durable; the write
                // in flight may land partly (torn at a sector boundary).
                let mut rng = Rng::new(self.events);
                let keep = rng.below(incoming.len() as u64 + 1) as usize;
                for (s, data) in &incoming[..keep] {
                    self.durable.insert(*s, Box::new(*data));
                }
            }
            Model::Reorder(seed) => {
                let mut rng = Rng::new(self.events ^ seed.wrapping_mul(0xA24B_AED4_963E_E407));
                for (s, data) in incoming {
                    self.pending.insert(*s, Box::new(*data));
                }
                let mut sectors: Vec<u64> = self.pending.keys().copied().collect();
                sectors.sort_unstable();
                let mut kept = Vec::new();
                let mut lost = Vec::new();
                for s in sectors {
                    if rng.below(2) == 0 {
                        let data = self.pending.remove(&s).unwrap();
                        self.durable.insert(s, data);
                        kept.push(s);
                    } else {
                        lost.push(s);
                    }
                }
                if let Some(t) = self.trace.as_mut() {
                    t.push(format!(
                        "CRASH: kept sectors {kept:?}, lost sectors {lost:?}"
                    ));
                }
                self.pending.clear();
            }
        }
        self.dead = true;
        true
    }
}

fn power_loss() -> io::Error {
    io::Error::other("simulated power loss")
}

struct CrashBackend {
    disk: Arc<Mutex<Disk>>,
    size: u64,
}

impl Backend for CrashBackend {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let d = self.disk.lock().unwrap();
        if d.dead {
            return Err(power_loss());
        }
        if offset >= self.size {
            return Ok(0);
        }
        let n = buf.len().min((self.size - offset) as usize);
        let mut done = 0;
        while done < n {
            let pos = offset + done as u64;
            let s = pos / SECTOR as u64;
            let within = (pos % SECTOR as u64) as usize;
            let data = d.sector(s);
            let take = (SECTOR - within).min(n - done);
            buf[done..done + take].copy_from_slice(&data[within..within + take]);
            done += take;
        }
        Ok(n)
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let mut d = self.disk.lock().unwrap();
        if d.dead {
            return Err(power_loss());
        }
        // Split into whole sectors (read-modify-write at the edges).
        let mut sectors: Vec<(u64, [u8; SECTOR])> = Vec::new();
        let mut done = 0;
        while done < buf.len() {
            let pos = offset + done as u64;
            let s = pos / SECTOR as u64;
            let within = (pos % SECTOR as u64) as usize;
            let take = (SECTOR - within).min(buf.len() - done);
            let mut data = d.sector(s);
            data[within..within + take].copy_from_slice(&buf[done..done + take]);
            sectors.push((s, data));
            done += take;
        }
        d.writes += sectors.len() as u64;
        if d.tick(&sectors) {
            return Err(power_loss());
        }
        let ordered = d.model == Model::Ordered;
        for (s, data) in sectors {
            if ordered {
                d.durable.insert(s, Box::new(data));
            } else {
                d.pending.insert(s, Box::new(data));
            }
        }
        Ok(buf.len())
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut d = self.disk.lock().unwrap();
        if d.dead {
            return Err(power_loss());
        }
        if d.tick(&[]) {
            return Err(power_loss());
        }
        let pending = std::mem::take(&mut d.pending);
        d.durable.extend(pending);
        Ok(())
    }

    fn is_read_only(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// Workload and model
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Node {
    Dir,
    File { id: u32, data: Arc<Vec<u8>> },
}

type Tree = BTreeMap<String, Node>;

#[derive(Clone)]
enum Op {
    Mkdir(String),
    Create(String, u32),
    /// Append (`off` == current length) or overwrite in place.
    Write {
        path: String,
        off: u64,
        data: Vec<u8>,
        in_place: bool,
    },
    Truncate(String, u64),
    Rename(String, String),
    Unlink(String),
    Sync,
}

fn fnv(data: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn pattern(rng: &mut Rng, len: usize) -> Vec<u8> {
    // Position-dependent so misplaced or stale blocks are noticed.
    let salt = rng.next() as u8;
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(salt) ^ (i >> 8) as u8)
        .collect()
}

/// Build a deterministic op list together with the model state after each op.
fn generate(seed: u64, n_ops: usize) -> (Vec<Op>, Vec<Tree>) {
    let mut rng = Rng::new(seed);
    let mut tree: Tree = BTreeMap::new();
    let mut states = vec![tree.clone()];
    let mut ops = Vec::new();
    let mut next_id = 1u32;
    let mut counter = 0u32;

    let files = |t: &Tree| -> Vec<String> {
        t.iter()
            .filter(|(_, n)| matches!(n, Node::File { .. }))
            .map(|(p, _)| p.clone())
            .collect()
    };
    let dirs = |t: &Tree| -> Vec<String> {
        let mut d: Vec<String> = t
            .iter()
            .filter(|(_, n)| matches!(n, Node::Dir))
            .map(|(p, _)| p.clone())
            .collect();
        d.push(String::new());
        d
    };
    let join = |dir: &str, name: &str| {
        if dir.is_empty() {
            name.to_string()
        } else {
            format!("{dir}/{name}")
        }
    };

    while ops.len() < n_ops {
        let choice = rng.below(100);
        let f = files(&tree);
        let op = if choice < 8 || tree.is_empty() {
            counter += 1;
            let d = dirs(&tree);
            let parent = d[rng.below(d.len() as u64) as usize].clone();
            Some(Op::Mkdir(join(&parent, &format!("d{counter}"))))
        } else if choice < 30 || f.is_empty() {
            counter += 1;
            let d = dirs(&tree);
            let parent = d[rng.below(d.len() as u64) as usize].clone();
            let id = next_id;
            next_id += 1;
            Some(Op::Create(join(&parent, &format!("f{counter}")), id))
        } else if choice < 55 {
            let p = f[rng.below(f.len() as u64) as usize].clone();
            let Node::File { data, .. } = &tree[&p] else {
                unreachable!()
            };
            let len = *[1usize, 100, 511, 512, 4096, 5000, 70_000, 200_000]
                .get(rng.below(8) as usize)
                .unwrap();
            Some(Op::Write {
                path: p,
                off: data.len() as u64,
                data: pattern(&mut rng, len),
                in_place: false,
            })
        } else if choice < 68 {
            let p = f[rng.below(f.len() as u64) as usize].clone();
            let Node::File { data, .. } = &tree[&p] else {
                unreachable!()
            };
            if data.is_empty() {
                None
            } else {
                let len = (rng.below(3000) as usize + 1).min(data.len());
                let off = rng.below((data.len() - len + 1) as u64);
                Some(Op::Write {
                    path: p,
                    off,
                    data: pattern(&mut rng, len),
                    in_place: true,
                })
            }
        } else if choice < 75 {
            let p = f[rng.below(f.len() as u64) as usize].clone();
            let Node::File { data, .. } = &tree[&p] else {
                unreachable!()
            };
            let len = if rng.below(4) == 0 {
                data.len() as u64 + rng.below(9000)
            } else {
                rng.below(data.len() as u64 + 1)
            };
            Some(Op::Truncate(p, len))
        } else if choice < 83 {
            let p = f[rng.below(f.len() as u64) as usize].clone();
            counter += 1;
            let d = dirs(&tree);
            let parent = d[rng.below(d.len() as u64) as usize].clone();
            Some(Op::Rename(p, join(&parent, &format!("r{counter}"))))
        } else if choice < 90 {
            // Unlink a file, or an empty directory.
            let p = f[rng.below(f.len() as u64) as usize].clone();
            Some(Op::Unlink(p))
        } else {
            Some(Op::Sync)
        };
        let Some(op) = op else { continue };
        apply_model(&mut tree, &op);
        states.push(tree.clone());
        ops.push(op);
    }
    (ops, states)
}

fn apply_model(tree: &mut Tree, op: &Op) {
    match op {
        Op::Mkdir(p) => {
            tree.insert(p.clone(), Node::Dir);
        }
        Op::Create(p, id) => {
            tree.insert(
                p.clone(),
                Node::File {
                    id: *id,
                    data: Arc::new(Vec::new()),
                },
            );
        }
        Op::Write {
            path, off, data, ..
        } => {
            let Node::File { id, data: old } = tree[path].clone() else {
                unreachable!()
            };
            let mut v = (*old).clone();
            let end = *off as usize + data.len();
            if v.len() < end {
                v.resize(end, 0);
            }
            v[*off as usize..end].copy_from_slice(data);
            tree.insert(
                path.clone(),
                Node::File {
                    id,
                    data: Arc::new(v),
                },
            );
        }
        Op::Truncate(p, len) => {
            let Node::File { id, data: old } = tree[p].clone() else {
                unreachable!()
            };
            let mut v = (*old).clone();
            v.resize(*len as usize, 0);
            tree.insert(
                p.clone(),
                Node::File {
                    id,
                    data: Arc::new(v),
                },
            );
        }
        Op::Rename(from, to) => {
            let n = tree.remove(from).unwrap();
            tree.insert(to.clone(), n);
        }
        Op::Unlink(p) => {
            tree.remove(p);
        }
        Op::Sync => {}
    }
}

fn resolve(fs: &mut Fs, path: &str) -> ext4fs::Result<u32> {
    let mut ino = 2;
    for part in path.split('/').filter(|p| !p.is_empty()) {
        ino = fs
            .lookup(ino, part.as_bytes())?
            .ok_or(ext4fs::Error::NotFound)?;
    }
    Ok(ino)
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn apply_fs(fs: &mut Fs, op: &Op) -> ext4fs::Result<()> {
    match op {
        Op::Mkdir(p) => {
            let (dir, name) = split(p);
            let parent = resolve(fs, dir)?;
            fs.mkdir(parent, name.as_bytes(), 0o755)?;
        }
        Op::Create(p, _) => {
            let (dir, name) = split(p);
            let parent = resolve(fs, dir)?;
            fs.create_file(parent, name.as_bytes(), 0o644, 0, 0)?;
        }
        Op::Write {
            path, off, data, ..
        } => {
            let ino = resolve(fs, path)?;
            let mut f = fs.open_file(ino, true)?;
            f.write_at(*off, data)?;
        }
        Op::Truncate(p, len) => {
            let ino = resolve(fs, p)?;
            fs.truncate(ino, *len)?;
        }
        Op::Rename(from, to) => {
            let (fd, fname) = split(from);
            let (td, tname) = split(to);
            let fp = resolve(fs, fd)?;
            let tp = resolve(fs, td)?;
            fs.rename(fp, fname.as_bytes(), tp, tname.as_bytes(), false)?;
        }
        Op::Unlink(p) => {
            let (dir, name) = split(p);
            let parent = resolve(fs, dir)?;
            let ino = resolve(fs, p)?;
            fs.unlink(parent, name.as_bytes(), ino)?;
        }
        Op::Sync => fs.flush()?,
    }
    Ok(())
}

struct RunResult {
    /// Operations that returned success.
    completed: usize,
    /// `completed` as of the last sync that returned success.
    last_sync: usize,
    /// Did the workload stop on an error (the simulated power loss)?
    crashed: bool,
    /// The operation that failed and why, for the dry run's diagnostics.
    failure: Option<String>,
}

fn open_rw(disk: &Arc<Mutex<Disk>>, size: u64) -> ext4fs::Result<Fs> {
    Fs::open(
        Box::new(CrashBackend {
            disk: disk.clone(),
            size,
        }),
        MountOptions {
            read_only: false,
            force: false,
        },
    )
}

fn run_workload(fs: &mut Fs, ops: &[Op]) -> RunResult {
    let mut r = RunResult {
        completed: 0,
        last_sync: 0,
        crashed: false,
        failure: None,
    };
    for op in ops {
        match apply_fs(fs, op) {
            Ok(()) => {
                r.completed += 1;
                if matches!(op, Op::Sync) {
                    r.last_sync = r.completed;
                }
            }
            Err(e) => {
                r.crashed = true;
                r.failure = Some(format!("op #{} ({}): {e}", r.completed, describe(op)));
                return r;
            }
        }
    }
    // A final sync, like an unmount would do.
    match fs.flush() {
        Ok(()) => r.last_sync = r.completed,
        Err(e) => {
            r.crashed = true;
            r.failure = Some(format!("final flush: {e}"));
        }
    }
    r
}

fn describe(op: &Op) -> String {
    match op {
        Op::Mkdir(p) => format!("mkdir {p}"),
        Op::Create(p, _) => format!("create {p}"),
        Op::Write {
            path,
            off,
            data,
            in_place,
        } => format!(
            "write {path} at {off} len {} in_place={in_place}",
            data.len()
        ),
        Op::Truncate(p, l) => format!("truncate {p} to {l}"),
        Op::Rename(a, b) => format!("rename {a} -> {b}"),
        Op::Unlink(p) => format!("unlink {p}"),
        Op::Sync => "sync".into(),
    }
}

// ---------------------------------------------------------------------------
// Reading the recovered volume back
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Dir,
    File { size: u64, hash: u64, data: Vec<u8> },
}

fn snapshot(fs: &mut Fs) -> Result<BTreeMap<String, Seen>, String> {
    fn walk(
        fs: &mut Fs,
        ino: u32,
        prefix: &str,
        out: &mut BTreeMap<String, Seen>,
        depth: usize,
    ) -> Result<(), String> {
        if depth > 16 {
            return Err("directory nesting too deep (loop?)".into());
        }
        for e in fs
            .read_dir(ino)
            .map_err(|e| format!("read_dir {prefix}: {e}"))?
        {
            let name = String::from_utf8_lossy(&e.name).into_owned();
            if name == "." || name == ".." || (ino == 2 && name == "lost+found") {
                continue;
            }
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let inode = fs
                .read_inode(e.ino)
                .map_err(|e| format!("read_inode {path}: {e}"))?;
            if inode.is_dir() {
                out.insert(path.clone(), Seen::Dir);
                walk(fs, e.ino, &path, out, depth + 1)?;
            } else {
                let size = inode.size();
                let mut buf = vec![0u8; size as usize];
                let mut f = fs
                    .open_file(e.ino, false)
                    .map_err(|e| format!("open {path}: {e}"))?;
                let mut got = 0usize;
                while got < buf.len() {
                    let n = f
                        .read_at(got as u64, &mut buf[got..])
                        .map_err(|e| format!("read {path}: {e}"))?;
                    if n == 0 {
                        return Err(format!("short read of {path} at {got}/{size}"));
                    }
                    got += n;
                }
                out.insert(
                    path,
                    Seen::File {
                        size,
                        hash: fnv(&buf),
                        data: buf,
                    },
                );
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    walk(fs, 2, "", &mut out, 0)?;
    Ok(out)
}

/// Does the recovered tree equal model state `k`?  Contents are compared
/// except for the files in `exempt`.
fn matches_state(
    seen: &BTreeMap<String, Seen>,
    state: &Tree,
    exempt: &dyn Fn(u32) -> bool,
) -> Result<(), String> {
    let mut diffs: Vec<String> = Vec::new();
    for (p, n) in state {
        match (seen.get(p), n) {
            (None, _) => diffs.push(format!("missing {p}")),
            (Some(Seen::Dir), Node::Dir) => {}
            (
                Some(Seen::File {
                    size,
                    hash,
                    data: got,
                }),
                Node::File { id, data },
            ) => {
                if *size != data.len() as u64 {
                    diffs.push(format!("{p}: size {size}, expected {}", data.len()));
                } else if !exempt(*id) && *hash != fnv(data) {
                    let first = got.iter().zip(data.iter()).position(|(a, b)| a != b);
                    let bad = got.iter().zip(data.iter()).filter(|(a, b)| a != b).count();
                    diffs.push(format!(
                        "{p}: contents differ (size {size}, first at byte {first:?}, {bad} bytes differ)"
                    ));
                }
            }
            _ => diffs.push(format!("{p}: wrong type")),
        }
    }
    for p in seen.keys() {
        if !state.contains_key(p) {
            diffs.push(format!("unexpected {p}"));
        }
    }
    if diffs.is_empty() {
        Ok(())
    } else {
        let n = diffs.len();
        diffs.truncate(5);
        Err(format!("{n} differences: {}", diffs.join("; ")))
    }
}

// ---------------------------------------------------------------------------
// e2fsck (optional, through WSL)
// ---------------------------------------------------------------------------

static WSL_LOCK: Mutex<()> = Mutex::new(());
static FSCK_RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn wsl_path(path: &Path) -> String {
    let s = path.display().to_string().replace('\\', "/");
    match s.split_once(':') {
        Some((drive, rest)) if drive.len() == 1 => {
            format!("/mnt/{}{}", drive.to_lowercase(), rest)
        }
        _ => s,
    }
}

/// `Some(clean)` if e2fsck could run, `None` if it is unavailable.
fn e2fsck_clean(image: &Path) -> Option<(bool, String)> {
    let _g = WSL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let out = Command::new("wsl")
        .args([
            "-u",
            "root",
            "-e",
            "bash",
            "-c",
            &format!("e2fsck -fn '{}' 2>&1", wsl_path(image)),
        ])
        .output()
        .ok()?;
    // wsl.exe reports its own problems (no distribution installed, as on CI
    // runners) as UTF-16 text, so drop the NULs before looking at the text.
    let text = (String::from_utf8_lossy(&out.stdout).into_owned()
        + &String::from_utf8_lossy(&out.stderr))
        .replace('\0', "");
    // Only real e2fsck output counts; anything else means "not available".
    if !text.contains("Pass 1") && !text.contains("e2fsck") {
        return None;
    }
    FSCK_RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Exit code 0 is clean; anything else (including "optimize" hints, which
    // do not change the code) is reported.
    Some((out.status.code() == Some(0), text))
}

fn materialise(disk: &Disk, size: u64, dst: &Path) {
    let mut image = (*disk.base).clone();
    image.resize(size as usize, 0);
    for (s, data) in &disk.durable {
        let start = (*s as usize) * SECTOR;
        if start + SECTOR <= image.len() {
            image[start..start + SECTOR].copy_from_slice(&**data);
        }
    }
    std::fs::write(dst, image).unwrap();
}

// ---------------------------------------------------------------------------
// The sweep
// ---------------------------------------------------------------------------

fn images_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/images/generated")
}

/// A generated image (needs WSL's mke2fs; see `tests/images/gen.sh`) or, for
/// names ending in `.gz`, an image committed to the repository, so the sweep
/// always has something to run on.
fn load_image(name: &str) -> Option<Vec<u8>> {
    if let Some(_stem) = name.strip_suffix(".gz") {
        use std::io::Read;
        let file = std::fs::File::open(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/images")
                .join(name),
        )
        .expect("committed test image is missing");
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(file)
            .read_to_end(&mut out)
            .expect("decompress test image");
        return Some(out);
    }
    std::fs::read(images_dir().join(name)).ok()
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Run one crash point.  Returns a description of the failure, if any.
fn crash_point(
    base: &Arc<Vec<u8>>,
    model: Model,
    crash_at: u64,
    ops: &[Op],
    states: &[Tree],
    scratch: &Path,
    run_fsck: bool,
) -> Result<Option<String>, String> {
    let size = base.len() as u64;
    let disk = Arc::new(Mutex::new(Disk::new(base.clone(), model)));
    let mut fs = open_rw(&disk, size).map_err(|e| format!("initial mount: {e}"))?;
    {
        let mut d = disk.lock().unwrap();
        d.events = 0; // count from the start of the workload
        d.crash_at = Some(crash_at);
        if std::env::var("EXT4_CRASH_TRACE").is_ok() {
            d.trace = Some(Vec::new());
        }
    }
    let result = run_workload(&mut fs, ops);
    // The crashed process never unmounts.
    std::mem::forget(fs);
    if !result.crashed {
        // The crash point lies beyond the workload's last event.
        return Ok(None);
    }

    if let Some(t) = disk.lock().unwrap().trace.as_ref() {
        eprintln!("--- trace {model:?} crash_at={crash_at}");
        for line in t {
            eprintln!("    {line}");
        }
        eprintln!(
            "    workload: completed {}, last sync {}",
            result.completed, result.last_sync
        );
    }
    // What survived becomes a new disk, mounted by a "rebooted" machine.
    let durable = {
        let d = disk.lock().unwrap();
        assert!(d.dead);
        let mut s = Disk::new(base.clone(), Model::Ordered);
        s.durable = d.durable.clone();
        s
    };
    let recovered = Arc::new(Mutex::new(durable));
    let label = format!("{model:?} crash_at={crash_at}");

    // The operation in flight may or may not have reached the journal.
    let lo = result.last_sync;
    let hi = (result.completed + 1).min(states.len() - 1);
    // Files modified in place or truncated after the last sync are exempt
    // from content checks; track them by id.
    let mut exempt_ids: Vec<u32> = Vec::new();
    for (i, op) in ops.iter().enumerate().take(hi).skip(lo) {
        let path = match op {
            Op::Write {
                path,
                in_place: true,
                ..
            } => path,
            Op::Truncate(path, _) => path,
            _ => continue,
        };
        // State before op i holds the file under `path`.
        if let Some(Node::File { id, .. }) = states[i].get(path) {
            exempt_ids.push(*id);
        }
    }
    let exempt = |id: u32| exempt_ids.contains(&id);

    let mut fs2 = match open_rw(&recovered, size) {
        Ok(fs) => fs,
        Err(e) => return Ok(Some(format!("{label}: recovery mount failed: {e}"))),
    };
    let seen = match snapshot(&mut fs2) {
        Ok(s) => s,
        Err(e) => return Ok(Some(format!("{label}: reading recovered tree: {e}"))),
    };
    let mut last_err = String::new();
    let mut ok = false;
    for k in (lo..=hi).rev() {
        match matches_state(&seen, &states[k], &exempt) {
            Ok(()) => {
                ok = true;
                break;
            }
            Err(e) => {
                if true {
                    last_err = format!("{last_err}\n    vs state {k}: {e}");
                }
            }
        }
    }
    if !ok {
        return Ok(Some(format!(
            "{label}: recovered tree matches no state in [{lo}, {hi}] \
             (completed {}, last sync {}){last_err}",
            result.completed, result.last_sync
        )));
    }

    // The recovered volume must be usable: write, unmount cleanly, re-read.
    let (ino, payload) = {
        let ino = fs2
            .create_file(2, b"after-crash.bin", 0o644, 0, 0)
            .map_err(|e| format!("{label}: create after recovery: {e}"))?;
        let payload = vec![0xA5u8; 12_345];
        let mut f = fs2.open_file(ino, true).map_err(|e| e.to_string())?;
        f.write_at(0, &payload).map_err(|e| e.to_string())?;
        (ino, payload)
    };
    let _ = ino;
    drop(fs2);
    let mut fs3 = Fs::open(
        Box::new(CrashBackend {
            disk: recovered.clone(),
            size,
        }),
        MountOptions {
            read_only: true,
            force: false,
        },
    )
    .map_err(|e| format!("{label}: remount after clean unmount: {e}"))?;
    let after = match snapshot(&mut fs3) {
        Ok(s) => s,
        Err(e) => return Ok(Some(format!("{label}: re-reading after unmount: {e}"))),
    };
    match after.get("after-crash.bin") {
        Some(Seen::File { size, hash, .. })
            if *size == payload.len() as u64 && *hash == fnv(&payload) => {}
        other => {
            return Ok(Some(format!(
                "{label}: file written after recovery did not survive: {other:?}"
            )))
        }
    }
    drop(fs3);

    if run_fsck {
        let path = scratch.join(format!("crash-{crash_at}.img"));
        materialise(&recovered.lock().unwrap(), size, &path);
        let verdict = e2fsck_clean(&path);
        let _ = std::fs::remove_file(&path);
        if let Some((false, text)) = verdict {
            let tail: Vec<&str> = text.lines().rev().take(12).collect();
            return Ok(Some(format!(
                "{label}: e2fsck reports problems after recovery:\n{}",
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            )));
        }
    }
    Ok(None)
}

fn sweep(image_name: &str, workload_seed: u64, n_ops: usize) {
    let Some(bytes) = load_image(image_name) else {
        eprintln!("skipping: {image_name} not generated");
        return;
    };
    let base = Arc::new(bytes);
    let size = base.len() as u64;
    let (ops, states) = generate(workload_seed, n_ops);

    // Dry run: how many device events does the workload produce?
    let total_events = {
        let disk = Arc::new(Mutex::new(Disk::new(base.clone(), Model::Ordered)));
        let mut fs = open_rw(&disk, size).expect("mount");
        disk.lock().unwrap().events = 0;
        let r = run_workload(&mut fs, &ops);
        assert!(
            !r.crashed,
            "the dry run must not crash: {}",
            r.failure.as_deref().unwrap_or("?")
        );
        // Same as the crashing runs: nothing after this point is "committed".
        std::mem::forget(fs);
        let d = disk.lock().unwrap();
        d.events
    };
    let stride = env_u64("EXT4_CRASH_STRIDE", 1).max(1);
    let seeds = env_u64("EXT4_CRASH_SEEDS", 3);
    let fsck_all = std::env::var("EXT4_CRASH_FSCK").is_ok_and(|v| v == "all");
    let scratch = tempfile::TempDir::new().unwrap();
    eprintln!(
        "{image_name}: {} ops, {total_events} device events, stride {stride}",
        ops.len()
    );

    let mut models = vec![Model::Ordered];
    models.extend((1..=seeds).map(Model::Reorder));

    let mut failures = Vec::new();
    let mut points = 0u64;
    let only: Option<(u64, u64)> = std::env::var("EXT4_CRASH_ONLY").ok().and_then(|v| {
        // "<model>:<event>" with model 0 = Ordered, N = Reorder seed N.
        let (m, e) = v.split_once(':')?;
        Some((m.parse().ok()?, e.parse().ok()?))
    });
    for model in models {
        let model_id = match model {
            Model::Ordered => 0,
            Model::Reorder(s) => s,
        };
        let mut at = 1;
        while at <= total_events {
            if only.is_some_and(|(m, e)| m != model_id || e != at) {
                at += 1;
                continue;
            }
            let run_fsck = fsck_all || at % 53 == 1;
            match crash_point(&base, model, at, &ops, &states, scratch.path(), run_fsck) {
                Ok(None) => {}
                Ok(Some(f)) => failures.push(f),
                Err(e) => failures.push(format!("{model:?} crash_at={at}: {e}")),
            }
            points += 1;
            at += stride;
        }
    }
    eprintln!(
        "{image_name}: {points} crash points, e2fsck ran {} times, {} failures",
        FSCK_RUNS.load(std::sync::atomic::Ordering::Relaxed),
        failures.len()
    );
    if !failures.is_empty() {
        for f in failures.iter().take(8) {
            eprintln!("FAIL {f}");
        }
        panic!(
            "{} of {points} crash points failed on {image_name}; first: {}",
            failures.len(),
            failures[0]
        );
    }
}

/// Runs everywhere, including CI: the image is committed.
#[test]
fn power_loss_sweep_committed_image() {
    sweep("crash-small.img.gz", 11, 60);
}

#[test]
fn power_loss_sweep_committed_image_other_workload() {
    sweep("crash-small.img.gz", 12, 90);
}

/// `meta_bg` moves the group descriptors around.  The metadata map used to
/// give up on it, and everything written during a file write was then treated
/// as file data and skipped the journal, so a new size could reach the disk
/// before the data it described.
#[test]
fn power_loss_sweep_meta_bg_committed_image() {
    sweep("crash-small-metabg.img.gz", 21, 60);
}

#[test]
fn power_loss_sweep_meta_bg_committed_image_other_workload() {
    sweep("crash-small-metabg.img.gz", 22, 90);
}

/// Many more workloads and image layouts.  Slow (minutes); run with
/// `cargo test -p ext4fs --test crash_sweep -- --ignored`.
#[test]
#[ignore]
fn power_loss_exhaustive() {
    let images = [
        "crash-small.img.gz",
        "default.img",
        "block-4k.img",
        "ext3.img",
        "no-metadata-csum.img",
        "inline-data.img",
        "meta-bg.img",
    ];
    for image in images {
        for seed in 20..26 {
            sweep(image, seed, 80);
        }
    }
}

#[test]
fn power_loss_sweep_default_image() {
    sweep("default.img", 1, 60);
}

#[test]
fn power_loss_sweep_4k_blocks() {
    sweep("block-4k.img", 2, 60);
}

#[test]
fn power_loss_sweep_other_workload() {
    // A different operation mix, to vary which blocks are journalled together.
    sweep("default.img", 7, 90);
}

#[test]
#[ignore]
fn power_loss_one() {
    let image = std::env::var("EXT4_CRASH_IMAGE").unwrap_or_else(|_| "default.img".into());
    let seed = env_u64("EXT4_CRASH_WORKLOAD_SEED", 1);
    let ops = env_u64("EXT4_CRASH_OPS", 80) as usize;
    sweep(&image, seed, ops);
}

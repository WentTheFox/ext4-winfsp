//! `ext4win`: mount ext4 filesystems on Windows.

mod acl;
mod control;
mod driver;
mod fstab;
mod map;
mod winvol;

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use ext4fs::superblock::{self, Superblock};
use ext4fs::{Backend, DiskBackend, FileBackend, Fs, MountDecision, MountOptions, SliceBackend};
use winfsp::host::FileSystemHost;

use crate::driver::Driver;

#[derive(Parser)]
#[command(
    name = "ext4win",
    version,
    about = "Mount ext2/3/4 filesystems on Windows"
)]
struct Cli {
    /// Verbose logging (repeat for more).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show the superblock and mount verdict for an image or partition.
    Info(SourceArgs),
    /// Enumerate physical disks and their ext4 partitions.
    List,
    /// Mount a filesystem.
    Mount {
        #[command(flatten)]
        source: SourceArgs,

        /// Drive letter (X:) or an empty directory to mount on.
        mountpoint: Option<String>,

        /// Mount read-only even if the filesystem is clean.
        #[arg(long)]
        ro: bool,

        /// Show dotfiles with the HIDDEN attribute.
        #[arg(long)]
        hide_dotfiles: bool,

        /// ext4 uid to report as the current Windows user.
        #[arg(long, default_value_t = 0)]
        uid: u32,

        /// ext4 gid to report as the current Windows group.
        #[arg(long, default_value_t = 0)]
        gid: u32,

        /// Which Windows account an ext4 uid or gid stands for, as
        /// `ID=ACCOUNT` (an account name or a SID such as `S-1-5-21-...`).
        /// Repeat for several.  `--uid` and `--gid` already stand for the
        /// account that runs the mount; ids that are not mapped get SIDs no
        /// real account has, so only the "other" permission bits reach them.
        #[arg(long = "uid-map", value_name = "ID=ACCOUNT", value_parser = acl::parse_mapping)]
        uid_map: Vec<acl::IdMapping>,

        /// Do not enforce ext4 owners and permission bits: every file is open
        /// to every Windows user (the behaviour before permissions existed).
        #[arg(long)]
        no_permissions: bool,
    },
    /// Give an existing file a second name on a mounted ext4 volume.
    ///
    /// Windows has no request for hard links that a filesystem like this one
    /// can receive, so the running mount is asked directly.
    Link {
        /// The file that already exists.
        existing: PathBuf,
        /// The new name, in an existing folder of the same mount.
        new: PathBuf,
    },
    /// Stop a mounted filesystem cleanly (flushes and marks it clean).
    Unmount {
        /// Process id printed by `ext4win mount`; omit if only one is running.
        pid: Option<u32>,
    },
}

#[derive(Args, Clone)]
struct SourceArgs {
    /// Path to an ext4 image file.
    image: Option<PathBuf>,

    /// Physical disk number (as shown by `ext4win list`).
    #[arg(long, value_name = "N")]
    disk: Option<u32>,

    /// Partition number on the disk (or inside an image).
    #[arg(long, value_name = "P")]
    partition: Option<u32>,

    /// Get the raw disk handle from the privileged `ext4win-broker` instead of
    /// opening it directly, so no administrator rights are needed here.
    #[arg(long, requires = "disk")]
    broker: bool,
}

impl SourceArgs {
    fn validate(&self) -> Result<()> {
        match (&self.image, self.disk) {
            (Some(_), None) => Ok(()),
            (None, Some(_)) => Ok(()),
            (Some(_), Some(_)) => bail!("pass either an image path or --disk, not both"),
            (None, None) => bail!("pass an image path or --disk N --partition P"),
        }
    }

    fn open(&self, write: bool) -> Result<Box<dyn Backend>> {
        self.validate()?;
        if let Some(image) = &self.image {
            let file = FileBackend::open(image, !write)
                .with_context(|| format!("cannot open {}", image.display()))?;
            // A full-disk image needs the partition table parsed exactly like a
            // real disk, so the filesystem can be mounted straight out of a
            // backup.
            let Some(partition) = self.partition else {
                return Ok(Box::new(file));
            };
            let mut table = file;
            let (kind, parts) = ext4fs::parttab::parse(&mut table).with_context(|| {
                format!("cannot read the partition table of {}", image.display())
            })?;
            let part = parts
                .iter()
                .find(|p| p.number == partition)
                .with_context(|| {
                    format!(
                        "{} has no partition {partition} ({kind:?})",
                        image.display()
                    )
                })?;
            let (offset, size) = (part.offset, part.size);
            return Ok(Box::new(SliceBackend::new(Box::new(table), offset, size)));
        }
        let disk = self.disk.unwrap();
        let device = format!(r"\\.\PhysicalDrive{disk}");
        let partition = self
            .partition
            .context("--partition is required with --disk")?;
        if self.broker {
            // The broker hands over a handle to this one partition, so the
            // filesystem starts at offset 0 and there is nothing to parse.
            let handle = broker_open(disk, partition, write)?;
            let length = DiskBackend::file_length(&handle)
                .with_context(|| format!("cannot query {device} partition {partition}"))?;
            return Ok(Box::new(DiskBackend::from_file(handle, 0, length, write)));
        }
        let length = DiskBackend::device_length(&device)
            .with_context(|| format!("cannot query {device} (are you an administrator?)"))?;
        let mut table = DiskBackend::open(&device, 0, length, false, false)
            .with_context(|| format!("cannot open {device} (are you an administrator?)"))?;
        let (kind, parts) = ext4fs::parttab::parse(&mut table)
            .with_context(|| format!("cannot read the partition table of {device}"))?;
        let part = parts
            .iter()
            .find(|p| p.number == partition)
            .with_context(|| format!("{device} has no partition {partition} ({kind:?})"))?;
        let raw = DiskBackend::open(&device, part.offset, part.size, write, write)
            .with_context(|| format!("cannot open partition {partition} of {device}"))?;
        Ok(Box::new(raw))
    }

    fn describe(&self) -> String {
        if let Some(image) = &self.image {
            match self.partition {
                Some(p) => format!("{} partition {p}", image.display()),
                None => image.display().to_string(),
            }
        } else {
            format!(
                r"\\.\PhysicalDrive{} partition {}",
                self.disk.unwrap(),
                self.partition.unwrap_or(0)
            )
        }
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let level = match cli.verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level)),
        )
        .with_writer(std::io::stderr)
        .init();

    match cli.command {
        Command::Info(args) => cmd_info(&args),
        Command::List => cmd_list(),
        Command::Mount {
            mut source,
            mut mountpoint,
            ro,
            hide_dotfiles,
            uid,
            gid,
            uid_map,
            no_permissions,
        } => {
            // `mount --disk 2 --partition 2 H:` has no image path, so clap
            // hands the lone positional to `image`; it is the mount point.
            if source.disk.is_some() && mountpoint.is_none() {
                if let Some(image) = source.image.take() {
                    mountpoint = Some(image.to_string_lossy().into_owned());
                }
            }
            cmd_mount(
                &source,
                mountpoint
                    .as_deref()
                    .context("mount needs a drive letter or directory")?,
                ro,
                hide_dotfiles,
                uid,
                gid,
                &uid_map,
                !no_permissions,
            )
        }
        Command::Link { existing, new } => cmd_link(&existing, &new),
        Command::Unmount { pid } => cmd_unmount(pid),
    }
}

/// Ask the privileged broker for a handle to one partition of a disk.  The
/// reply carries the handle's value inside this process.
fn broker_open(disk: u32, partition: u32, write: bool) -> Result<std::fs::File> {
    use std::io::{Read, Write};
    use std::os::windows::io::{FromRawHandle, RawHandle};

    let mut pipe = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(r"\\.\pipe\ext4win-broker")
        .context("cannot reach ext4win-broker (is it running?)")?;
    let mode = if write { "rw" } else { "ro" };
    pipe.write_all(format!("OPEN {disk} {partition} {mode}\n").as_bytes())?;
    // Read up to the newline.  The broker disconnects its end after replying,
    // and a read after that fails with ERROR_PIPE_NOT_CONNECTED (233) rather
    // than reporting end-of-file, so 233 and ERROR_BROKEN_PIPE (109) both
    // just end the reply.
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 256];
    while !bytes.contains(&b'\n') {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.raw_os_error(), Some(109) | Some(233)) => break,
            Err(e) => return Err(e).context("cannot read the broker's reply"),
        }
    }
    let reply = String::from_utf8_lossy(&bytes);
    let reply = reply.trim();
    let Some(rest) = reply.strip_prefix("OK ") else {
        bail!("broker refused: {reply}");
    };
    let value: usize = rest
        .split_whitespace()
        .next()
        .and_then(|v| v.parse().ok())
        .context("malformed broker reply")?;
    // SAFETY: the broker duplicated this handle into our process and told us
    // its value; nothing else in the process owns it.
    Ok(unsafe { std::fs::File::from_raw_handle(value as RawHandle) })
}

fn cmd_info(args: &SourceArgs) -> Result<()> {
    let mut backend = args.open(false)?;
    let sb = superblock::read_superblock(backend.as_mut())
        .with_context(|| format!("cannot read a superblock from {}", args.describe()))?;
    print_superblock(&sb, backend.size());
    let decision = Fs::decide(&sb, true);
    match &decision {
        MountDecision::ReadWrite => println!("mount verdict: read/write"),
        MountDecision::ReadOnly(reason) => println!("mount verdict: read-only ({reason})"),
        MountDecision::Refuse(reason) => println!("mount verdict: REFUSE ({reason})"),
    }
    Ok(())
}

fn print_superblock(sb: &Superblock, backend_size: u64) {
    println!("device size:      {} bytes", backend_size);
    println!("block size:       {}", sb.block_size);
    println!(
        "blocks:           {} ({} free)",
        sb.blocks_count, sb.free_blocks_count
    );
    println!(
        "inodes:           {} ({} free)",
        sb.inodes_count, sb.free_inodes_count
    );
    println!("inode size:       {} bytes", sb.inode_size);
    println!("blocks/group:     {}", sb.blocks_per_group);
    println!("revision:         {}", sb.rev_level);
    println!(
        "state:            {}",
        if sb.is_clean() { "clean" } else { "not clean" }
    );
    println!(
        "errors:           {}",
        match sb.errors {
            superblock::EXT2_ERRORS_CONTINUE => "continue",
            superblock::EXT2_ERRORS_RO => "remount-ro",
            superblock::EXT2_ERRORS_PANIC => "panic",
            other => return println!("errors:           unknown ({other})"),
        }
    );
    println!("uuid:             {}", sb.uuid_string());
    println!(
        "volume name:      {}",
        if sb.volume_name.is_empty() {
            "<none>"
        } else {
            &sb.volume_name
        }
    );
    println!(
        "last mounted on:  {}",
        if sb.last_mounted.is_empty() {
            "<none>"
        } else {
            &sb.last_mounted
        }
    );
    println!("mount count:      {}", sb.mount_count);
    println!(
        "journal:          {}",
        if sb.has_journal() {
            if sb.needs_recovery() {
                "present, needs recovery"
            } else {
                "present, clean"
            }
        } else {
            "none (ext2)"
        }
    );
    println!("features:         {}", sb.feature_strings().join(" "));
}

fn cmd_list() -> Result<()> {
    let mut found = 0usize;
    for index in 0..16u32 {
        let device = format!(r"\\.\PhysicalDrive{index}");
        let Ok(length) = DiskBackend::device_length(&device) else {
            continue;
        };
        if length == 0 {
            continue;
        }
        let Ok(mut disk) = DiskBackend::open(&device, 0, length, false, false) else {
            continue;
        };
        println!(
            "PhysicalDrive{index}  {} GiB",
            length / (1024 * 1024 * 1024)
        );
        let (kind, parts) = match ext4fs::parttab::parse(&mut disk) {
            Ok(v) => v,
            Err(e) => {
                println!("  <cannot read partition table: {e}>");
                continue;
            }
        };
        println!("  partition table: {kind:?}");
        for part in &parts {
            let label = if part.name.is_empty() {
                String::new()
            } else {
                format!(" \"{}\"", part.name)
            };
            print!(
                "  #{:<2} {:<24} {:>10} MiB  {}{}",
                part.number,
                format!("offset {:#x}", part.offset),
                part.size / (1024 * 1024),
                part.type_id,
                label
            );
            // Probe for an ext4 superblock inside the partition.
            let mut slice = SliceBackend::new(
                Box::new(
                    DiskBackend::open(&device, part.offset, part.size, false, false)
                        .context("cannot open partition")?,
                ),
                0,
                part.size,
            );
            match superblock::read_superblock(&mut slice) {
                Ok(sb) => {
                    found += 1;
                    println!(
                        "  ext4: label=\"{}\" uuid={} {}",
                        sb.volume_name,
                        sb.uuid_string(),
                        if sb.needs_recovery() {
                            "(needs recovery)"
                        } else {
                            ""
                        }
                    );
                }
                Err(_) => println!(),
            }
        }
    }
    if found == 0 {
        println!("no ext4 partitions found");
    }
    Ok(())
}

/// Print the change in `stats` every `secs` seconds, on stderr.
fn spawn_stats_reporter(stats: std::sync::Arc<ext4fs::IoStats>, secs: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    std::thread::spawn(move || {
        let mut last = [0u64; 20];
        loop {
            std::thread::sleep(std::time::Duration::from_secs(secs));
            let now = [
                stats.device_reads.load(Relaxed),
                stats.device_read_bytes.load(Relaxed),
                stats.device_read_nanos.load(Relaxed),
                stats.device_writes.load(Relaxed),
                stats.device_write_bytes.load(Relaxed),
                stats.client_reads.load(Relaxed),
                stats.client_read_bytes.load(Relaxed),
                stats.opens.load(Relaxed),
                stats.dir_listings.load(Relaxed),
                stats.security_calls.load(Relaxed),
                stats.security_nanos.load(Relaxed),
                stats.open_nanos.load(Relaxed),
                stats.read_nanos.load(Relaxed),
                stats.lock_wait_nanos.load(Relaxed),
                stats.cleanups.load(Relaxed),
                stats.device_write_bytes.load(Relaxed),
                stats.device_write_nanos.load(Relaxed),
                stats.device_flushes.load(Relaxed),
                stats.device_flush_nanos.load(Relaxed),
                0,
            ];
            let d: Vec<u64> = now.iter().zip(last).map(|(n, l)| n - l).collect();
            last = now;
            if d.iter().all(|v| *v == 0) {
                continue;
            }
            let us = |n: u64, c: u64| n as f64 / 1e3 / c.max(1) as f64;
            eprintln!(
                "stats/{secs}s: opens={} security={} cleanups={} listings={} | client reads={} ({} KB) | device reads={} ({} KB, {:.1} ms avg, {:.0}% busy) | writes={} ({} KB, {:.1} ms avg) flushes={} ({:.1} ms avg) | in driver: open {:.0} us, security {:.0} us, read {:.0} us, lock wait {:.0} us/request",
                d[7],
                d[9],
                d[14],
                d[8],
                d[5],
                d[6] / 1024,
                d[0],
                d[1] / 1024,
                d[2] as f64 / 1e6 / d[0].max(1) as f64,
                d[2] as f64 / 1e9 / secs as f64 * 100.0,
                d[3],
                d[15] / 1024,
                d[16] as f64 / 1e6 / d[3].max(1) as f64,
                d[17],
                d[18] as f64 / 1e6 / d[17].max(1) as f64,
                us(d[11], d[7]),
                us(d[10], d[9]),
                us(d[12], d[5]),
                us(d[13], d[7] + d[9] + d[5]),
            );
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn cmd_mount(
    source: &SourceArgs,
    mountpoint: &str,
    read_only: bool,
    hide_dotfiles: bool,
    uid: u32,
    gid: u32,
    uid_map: &[acl::IdMapping],
    permissions: bool,
) -> Result<()> {
    ensure_winfsp_dll()?;
    let mut backend = source.open(!read_only)?;
    // EXT4WIN_STATS=<seconds> prints what Windows asks for and what reaches the
    // device every that many seconds, to find out why a workload is slow.
    let stats = std::env::var("EXT4WIN_STATS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map(|secs| {
            let stats = std::sync::Arc::new(ext4fs::IoStats::default());
            backend = Box::new(ext4fs::StatsBackend::new(
                std::mem::replace(&mut backend, Box::new(ext4fs::MemBackend::new(Vec::new()))),
                stats.clone(),
            ));
            spawn_stats_reporter(stats.clone(), secs);
            stats
        });
    let fs = Fs::open(
        backend,
        MountOptions {
            read_only,
            force: false,
        },
    )
    .with_context(|| format!("cannot mount {}", source.describe()))?;

    match fs.decision() {
        MountDecision::ReadWrite => {
            tracing::info!("mounted read/write: {}", source.describe());
        }
        MountDecision::ReadOnly(reason) => {
            tracing::warn!("mounted read-only: {reason}");
        }
        MountDecision::Refuse(reason) => {
            bail!("refusing to mount: {reason}");
        }
    }

    let read_only = fs.is_read_only();
    let journaling = fs.journaling();
    let sb = fs.superblock().clone();
    let mut driver = Driver::new(fs, hide_dotfiles, uid, gid);
    driver.set_mount_point(mountpoint);
    driver.load_fstab();
    if permissions {
        // The ids this mount presents as "you" stand for the account running
        // it; explicit mappings win over that.
        let me = acl::current_user_sid()?;
        let mut accounts: std::collections::BTreeMap<u32, String> =
            std::collections::BTreeMap::new();
        accounts.insert(uid, me.clone());
        accounts.insert(gid, me);
        for entry in uid_map {
            accounts.insert(entry.id, entry.account.clone());
        }
        let entries: Vec<acl::IdMapping> = accounts
            .into_iter()
            .map(|(id, account)| acl::IdMapping { id, account })
            .collect();
        acl::install_id_map(&entries)?;
        driver = driver.with_acl();
    }
    if let Some(stats) = stats {
        driver = driver.with_stats(stats);
    }

    let mut volume_params = winfsp::host::VolumeParams::new();
    volume_params
        .sector_size(sb.block_size.min(u16::MAX as u32) as u16)
        .volume_serial_number(volume_serial(&sb))
        .case_sensitive_search(true)
        .case_preserved_names(true)
        .unicode_on_disk(true)
        .persistent_acls(permissions)
        .named_streams(true)
        .reparse_points(true)
        .read_only_volume(read_only)
        .flush_and_purge_on_cleanup(true)
        .filesystem_name(if sb.has_journal() { "ext4" } else { "ext2" });

    let shared_fs = driver.shared_fs();
    let mut host =
        FileSystemHost::new(volume_params, driver).context("WinFsp initialisation failed")?;
    host.mount(mountpoint)
        .with_context(|| format!("cannot mount on {mountpoint}"))?;

    if let Err(e) = control::serve(shared_fs, mountpoint_root(mountpoint)) {
        tracing::warn!("hard links will not be available: {e:#}");
    }
    let stop = stop_signals();
    let pid = std::process::id();
    println!(
        "mounted {}{} on {mountpoint} (pid {pid}{}; Ctrl+C or `ext4win unmount {pid}` to stop)",
        source.describe(),
        if read_only { " (read-only)" } else { "" },
        if journaling { ", journaling" } else { "" }
    );
    FileSystemHost::<Driver>::start(&mut host).context("WinFsp dispatcher failed")?;
    let _ = stop.recv();
    host.stop();
    host.unmount();
    println!("unmounted {}", source.describe());
    Ok(())
}

/// Signals that a mount should stop: Ctrl+C, or `ext4win unmount <pid>`.
///
/// The WinFsp dispatcher runs on its own threads and `start` returns
/// immediately, so the mount process must block on something.  Both paths
/// only poke a channel; the teardown happens on the main thread so the
/// filesystem is flushed and marked clean.
fn stop_signals() -> std::sync::mpsc::Receiver<()> {
    use std::sync::mpsc;
    use std::sync::OnceLock;

    static SIGNAL: OnceLock<mpsc::Sender<()>> = OnceLock::new();

    unsafe extern "system" fn handler(_ctrl: u32) -> i32 {
        if let Some(tx) = SIGNAL.get() {
            let _ = tx.send(());
        }
        1 // handled; keep the process alive long enough to unmount
    }

    let (tx, rx) = mpsc::channel();
    let _ = SIGNAL.set(tx.clone());
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(handler), 1);
        // Ask to be told about logoff/shutdown before most other processes,
        // and do not let Windows display a "blocked shutdown" prompt: the
        // teardown is quick, and a hard kill is now survivable thanks to the
        // journal.
        windows_sys::Win32::System::Threading::SetProcessShutdownParameters(0x3FF, 0x1);
    }

    if let Some(handle) = create_stop_event() {
        let tx = tx.clone();
        // The wait is on a dedicated thread; it returns when `unmount` sets
        // the event or the process exits.  The handle is moved as an
        // integer because raw Win32 handles are not `Send`.
        let handle = handle as usize;
        std::thread::spawn(move || {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::Threading::{WaitForSingleObject, INFINITE};
            let handle = handle as windows_sys::Win32::Foundation::HANDLE;
            unsafe {
                WaitForSingleObject(handle, INFINITE);
                CloseHandle(handle);
            }
            let _ = tx.send(());
        });
    }
    rx
}

fn stop_event_name(pid: u32) -> String {
    format!("Local\\ext4win-stop-{pid}")
}

fn wide_name(name: &str) -> Vec<u16> {
    name.encode_utf16().chain(std::iter::once(0)).collect()
}

fn create_stop_event() -> Option<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::System::Threading::CreateEventW;
    let name = wide_name(&stop_event_name(std::process::id()));
    let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };
    (!handle.is_null()).then_some(handle)
}

/// `ext4win link EXISTING NEW`: try each running mount until one owns the paths.
fn cmd_link(existing: &Path, new: &Path) -> Result<()> {
    // Not `canonicalize`: it asks the volume for its final path, which a
    // WinFsp volume cannot answer.  The mount checks that the files exist.
    let existing = std::path::absolute(existing).context("cannot resolve the existing path")?;
    let new = std::path::absolute(new).context("cannot resolve the new path")?;
    let (existing, new) = (existing.to_string_lossy(), new.to_string_lossy());

    let mounts = running_mounts();
    if mounts.is_empty() {
        bail!("no mounted ext4win process found");
    }
    let mut last = None;
    for pid in mounts {
        match control::request_link(pid, &existing, &new) {
            Ok(()) => {
                println!("linked {new} -> {existing}");
                return Ok(());
            }
            // "not on this mount" from one mount is not final: another may own it.
            Err(e) => last = Some(e),
        }
    }
    Err(last.expect("at least one mount was tried"))
}

fn cmd_unmount(pid: Option<u32>) -> Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Threading::{
        OpenEventW, OpenProcess, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE,
    };

    // PROCESS_ACCESS_RIGHTS has no named SYNCHRONIZE constant in windows-sys;
    // the value is shared with file access rights.
    const SYNCHRONIZE: u32 = 0x0010_0000;

    let pid = match pid {
        Some(pid) => pid,
        None => match running_mounts().as_slice() {
            [] => bail!("no mounted ext4win process found"),
            [pid] => *pid,
            pids => bail!("several mounts are running ({pids:?}); pass one of the pids"),
        },
    };

    let name = wide_name(&stop_event_name(pid));
    let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
    if event.is_null() {
        bail!("no mounted ext4win process with pid {pid}");
    }
    unsafe {
        SetEvent(event);
        CloseHandle(event);
    }
    // Wait for the mount process to finish its clean teardown.
    let process: HANDLE = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    if !process.is_null() {
        unsafe {
            WaitForSingleObject(process, INFINITE);
            CloseHandle(process);
        }
    }
    println!("unmounted pid {pid}");
    Ok(())
}

/// Pids of running `ext4win.exe` processes that have a stop event.
///
/// The event name is derived from the pid and exists only while that process
/// has a mounted filesystem, which keeps this from picking up short-lived
/// `info`/`list` invocations.
fn running_mounts() -> Vec<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{OpenEventW, EVENT_MODIFY_STATE};

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Vec::new();
    }

    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

    let mut pids = Vec::new();
    let mut ok = unsafe { Process32FirstW(snapshot, &mut entry) };
    while ok != 0 {
        let exe = String::from_utf16_lossy(&entry.szExeFile);
        let exe = exe.trim_end_matches('\0');
        if exe.eq_ignore_ascii_case("ext4win.exe") && entry.th32ProcessID != std::process::id() {
            let name = wide_name(&stop_event_name(entry.th32ProcessID));
            let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
            if !event.is_null() {
                unsafe { CloseHandle(event) };
                pids.push(entry.th32ProcessID);
            }
        }
        ok = unsafe { Process32NextW(snapshot, &mut entry) };
    }
    unsafe { CloseHandle(snapshot) };
    pids
}

/// Load the delay-loaded WinFsp DLL before touching the filesystem.
///
/// Without this, a missing DLL aborts the process at the first WinFsp call
/// after the volume was already marked dirty, so the next mount would demand
/// `e2fsck`.
fn ensure_winfsp_dll() -> Result<()> {
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;

    let load = |path: &str| -> bool {
        let Ok(name) = widestring::U16CString::from_str(path) else {
            return false;
        };
        !unsafe { LoadLibraryW(name.as_ptr()) }.is_null()
    };
    // Next to this exe (the installer ships it there), or anywhere the
    // standard search finds it.
    if load("winfsp-x64.dll") {
        return Ok(());
    }
    // WinFsp's bin directory is not necessarily on PATH (the tray spawns
    // mounts with the logon environment, which does not have it), but the
    // installer records it.  Fall back to that absolute path so a mount
    // started from anywhere works.
    for key in [r"SOFTWARE\WOW6432Node\WinFsp", r"SOFTWARE\WinFsp"] {
        if let Some(dir) = registry_string(key, "InstallDir") {
            let dll = format!(r"{}\bin\winfsp-x64.dll", dir.trim_end_matches('\\'));
            if load(&dll) {
                return Ok(());
            }
        }
    }
    bail!("cannot load winfsp-x64.dll; install WinFsp or put the DLL next to ext4win.exe");
}

/// One `REG_SZ` value under HKLM, for locating the WinFsp install dir.
fn registry_string(subkey: &str, value: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY_LOCAL_MACHINE, KEY_READ,
    };

    let key_wide: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let mut hkey = std::ptr::null_mut();
    // SAFETY: valid key name and out pointer.
    if unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            key_wide.as_ptr(),
            0,
            KEY_READ,
            &mut hkey,
        )
    } != 0
    {
        return None;
    }
    let name_wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
    let mut size = 0u32;
    // SAFETY: size query with a null buffer.
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            name_wide.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if rc != 0 || size == 0 {
        // SAFETY: ours.
        unsafe { RegCloseKey(hkey) };
        return None;
    }
    let mut buf = vec![0u16; (size as usize) / 2 + 1];
    let mut written = (buf.len() * 2) as u32;
    // SAFETY: buffer sized by the query.
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            name_wide.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut written,
        )
    };
    // SAFETY: ours.
    unsafe { RegCloseKey(hkey) };
    if rc != 0 {
        return None;
    }
    Some(
        String::from_utf16_lossy(&buf)
            .trim_end_matches('\0')
            .to_string(),
    )
}

/// The mount point as a path prefix: `X:` for a drive letter, the directory
/// otherwise.
fn mountpoint_root(mountpoint: &str) -> String {
    std::path::absolute(mountpoint)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| mountpoint.to_string())
}

fn volume_serial(sb: &Superblock) -> u32 {
    // The volume serial is a display value; derive it from the UUID so two
    // mounts of the same filesystem look the same.
    let mut words = [0u8; 4];
    words.copy_from_slice(&sb.uuid[..4]);
    u32::from_le_bytes(words).max(1)
}

/// Keep clippy quiet about the unused import when the binary is built without
/// the disk backend on a non-Windows host.
#[allow(dead_code)]
fn _assert_send_sync() {
    fn check<T: Send + Sync>() {}
    check::<Mutex<Fs>>();
    check::<PathBuf>();
    check::<&Path>();
}

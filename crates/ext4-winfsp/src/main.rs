//! `ext4-winfsp`: mount ext4 filesystems on Windows.

mod acl;
mod control;
mod driver;
mod fstab;
mod map;
mod session;
mod winvol;

use std::io::Write as _;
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
    name = "ext4-winfsp",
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

        /// Show dotfiles with the HIDDEN attribute (the default; accepted
        /// for compatibility with older scripts).
        #[arg(long)]
        hide_dotfiles: bool,

        /// Show dotfiles as ordinary visible files instead of marking
        /// them HIDDEN.
        #[arg(long, conflicts_with = "hide_dotfiles")]
        show_dotfiles: bool,

        /// ext4 uid to report as the current Windows user.  Unset: the
        /// volume's primary user (from /etc/passwd) is auto-detected, and
        /// uid 0 is mapped as well so root-owned files stay accessible.
        #[arg(long)]
        uid: Option<u32>,

        /// ext4 gid to report as the current Windows group.  Unset:
        /// auto-detected like `--uid`.
        #[arg(long)]
        gid: Option<u32>,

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
    /// Show the real ext4 mode, owner and group of files on a mounted volume.
    ///
    /// Windows programs (Python, Node, git, the C runtime) only see 666 or
    /// 444 here; this asks the mount for the permission bits on disk.
    Stat {
        /// Files or folders on a mounted ext4 volume.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Change the ext4 permission bits of files on a mounted volume.
    ///
    /// MODE is octal (`755`, `4755`) or symbolic (`u+x`, `go-w`, `a=rX`).
    Chmod {
        mode: String,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Change the ext4 owner and group of files on a mounted volume.
    ///
    /// OWNER is `UID`, `UID:GID`, `:GID` or `UID:` (numeric ids; the group is
    /// left alone when omitted).
    Chown {
        owner: String,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Stop a mounted filesystem cleanly (flushes and marks it clean).
    Unmount {
        /// Process id printed by `ext4-winfsp mount`; omit if only one is running.
        pid: Option<u32>,
    },
}

#[derive(Args, Clone)]
struct SourceArgs {
    /// Path to an ext4 image file.
    image: Option<PathBuf>,

    /// Physical disk number (as shown by `ext4-winfsp list`).
    #[arg(long, value_name = "N")]
    disk: Option<u32>,

    /// Partition number on the disk (or inside an image).
    #[arg(long, value_name = "P")]
    partition: Option<u32>,

    /// Get the raw disk handle from the privileged `ext4-winfsp-broker` instead of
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

    /// Open the source.  The returned label is what Explorer should show
    /// when the filesystem itself has no ext label: the GPT partition name
    /// (from the broker's `OPEN` reply, or parsed here for direct mounts).
    fn open(&self, write: bool) -> Result<(Box<dyn Backend>, Option<String>)> {
        self.validate()?;
        if let Some(image) = &self.image {
            let file = FileBackend::open(image, !write)
                .with_context(|| format!("cannot open {}", image.display()))?;
            // A full-disk image needs the partition table parsed exactly like a
            // real disk, so the filesystem can be mounted straight out of a
            // backup.
            let Some(partition) = self.partition else {
                return Ok((Box::new(file), None));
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
            let name = (!part.name.is_empty()).then(|| part.name.clone());
            return Ok((
                Box::new(SliceBackend::new(Box::new(table), offset, size)),
                name,
            ));
        }
        let disk = self.disk.unwrap();
        let device = format!(r"\\.\PhysicalDrive{disk}");
        let partition = self
            .partition
            .context("--partition is required with --disk")?;
        if self.broker {
            // The broker hands over a handle to this one partition, so the
            // filesystem starts at offset 0 and there is nothing to parse.
            let (handle, label) = broker_open(disk, partition, write)?;
            let length = DiskBackend::file_length(&handle)
                .with_context(|| format!("cannot query {device} partition {partition}"))?;
            return Ok((
                Box::new(DiskBackend::from_file(handle, 0, length, write)),
                label,
            ));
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
        let name = (!part.name.is_empty()).then(|| part.name.clone());
        Ok((Box::new(raw), name))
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
            hide_dotfiles: _,
            show_dotfiles,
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
                !show_dotfiles,
                uid,
                gid,
                &uid_map,
                !no_permissions,
            )
        }
        Command::Link { existing, new } => cmd_link(&existing, &new),
        Command::Stat { paths } => cmd_stat(&paths),
        Command::Chmod { mode, paths } => cmd_chmod(&mode, &paths),
        Command::Chown { owner, paths } => cmd_chown(&owner, &paths),
        Command::Unmount { pid } => cmd_unmount(pid),
    }
}

/// Ask the privileged broker for a handle to one partition of a disk.  The
/// reply carries the handle's value inside this process, plus the label
/// Explorer should show (ext label, else GPT partition name) as hex.
fn broker_open(disk: u32, partition: u32, write: bool) -> Result<(std::fs::File, Option<String>)> {
    use std::io::{Read, Write};
    use std::os::windows::io::{FromRawHandle, RawHandle};

    let mut pipe = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(r"\\.\pipe\ext4-winfsp-broker")
        .context("cannot reach ext4-winfsp-broker (is it running?)")?;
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
    let mut tokens = rest.split_whitespace();
    let value: usize = tokens
        .next()
        .and_then(|v| v.parse().ok())
        .context("malformed broker reply")?;
    // Reply tokens: <handle> <length> <uuid> <label-as-hex|->.  The label
    // is absent from older brokers; treat that as no fallback name.
    let label = tokens.nth(2).filter(|t| *t != "-").and_then(|hex| {
        let bytes: Option<Vec<u8>> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
            .collect();
        bytes
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .filter(|s| !s.is_empty())
    });
    // SAFETY: the broker duplicated this handle into our process and told us
    // its value; nothing else in the process owns it.
    Ok((
        unsafe { std::fs::File::from_raw_handle(value as RawHandle) },
        label,
    ))
}

fn cmd_info(args: &SourceArgs) -> Result<()> {
    let (mut backend, _) = args.open(false)?;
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
    uid: Option<u32>,
    gid: Option<u32>,
    uid_map: &[acl::IdMapping],
    permissions: bool,
) -> Result<()> {
    ensure_winfsp_dll()?;
    let (mut backend, fallback_label) = source.open(!read_only)?;
    // EXT4_WINFSP_STATS=<seconds> prints what Windows asks for and what reaches the
    // device every that many seconds, to find out why a workload is slow.
    let stats = std::env::var("EXT4_WINFSP_STATS")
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
    let mut driver = Driver::new(fs, hide_dotfiles, uid.unwrap_or(0), gid.unwrap_or(0));
    // Explorer shows "Local Disk" for an empty volume label.  When the
    // filesystem has no ext label, present the partition name instead
    // (the GPT name the broker/tray found); the filesystem is untouched.
    if sb.volume_name.is_empty() {
        driver.set_volume_label(fallback_label);
    }
    driver.set_mount_point(mountpoint);
    driver.load_fstab();
    if permissions {
        // The ids this mount presents as "you" stand for the account running
        // it; explicit mappings win over that.  Unset ids fall back to the
        // volume's primary user (from /etc/passwd) — without that mapping
        // their home directory would be owned by a synthetic SID and be
        // inaccessible even elevated — plus id 0, as before, so root-owned
        // files stay accessible too.
        let me = acl::current_user_sid()?;
        let detected = driver.primary_user_ids();
        let resolved_uid = uid.or(detected.map(|(u, _)| u)).unwrap_or(0);
        let resolved_gid = gid.or(detected.map(|(_, g)| g)).unwrap_or(0);
        driver.set_creator_ids(resolved_uid, resolved_gid);
        let mut accounts: std::collections::BTreeMap<u32, String> =
            std::collections::BTreeMap::new();
        let map_me = |accounts: &mut std::collections::BTreeMap<u32, String>, id: u32| {
            accounts.entry(id).or_insert_with(|| me.clone());
        };
        match uid {
            Some(u) => map_me(&mut accounts, u),
            None => {
                if let Some((du, _)) = detected {
                    map_me(&mut accounts, du);
                }
                map_me(&mut accounts, 0);
            }
        }
        match gid {
            Some(g) => map_me(&mut accounts, g),
            None => {
                if let Some((_, dg)) = detected {
                    map_me(&mut accounts, dg);
                }
                map_me(&mut accounts, 0);
            }
        }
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
    // A drive letter mounted through WinFsp's Mount Manager integration is a
    // real Windows volume: mountvol and Win32_Volume see it, fsutil and
    // GetVolumePathName/GetFinalPathNameByHandle work, and SQL Server-style
    // volume consumers accept it.  (Get-Volume's MSFT_Volume provider still
    // only lists disk-backed volumes.)  WinFsp spells that mount point
    // `\\.\X:`.  It needs WinFsp's MountUseMountmgrFromFSD setting (the
    // installer sets it) or an elevated process; fall back to a plain drive
    // letter so mounting still works without either.
    let mut mounted_via_mountmgr = false;
    if let Some(target) = mountmgr_mountpoint(mountpoint) {
        match host.mount(target.as_str()) {
            Ok(()) => mounted_via_mountmgr = true,
            Err(e) => tracing::warn!(
                "Mount Manager mount on {target} failed ({e}); \
                 falling back to a plain drive letter (not a Windows volume)"
            ),
        }
    }
    if !mounted_via_mountmgr {
        host.mount(mountpoint)
            .with_context(|| format!("cannot mount on {mountpoint}"))?;
    }

    // Mark the drive with our icon in Explorer (best-effort; the mount
    // itself does not depend on it).
    let icon_letter = drive_letter(mountpoint);
    if let Some(letter) = icon_letter {
        if let Err(e) = apply_drive_icon(letter) {
            tracing::warn!("drive icon not applied: {e:#}");
        }
    }

    if let Err(e) = control::serve(shared_fs, mountpoint_root(mountpoint)) {
        tracing::warn!("hard links will not be available: {e:#}");
    }
    let stop = stop_signals();
    let pid = std::process::id();
    println!(
        "mounted {}{} on {mountpoint} (pid {pid}{}; Ctrl+C or `ext4-winfsp unmount {pid}` to stop)",
        source.describe(),
        if read_only { " (read-only)" } else { "" },
        if journaling { ", journaling" } else { "" }
    );
    FileSystemHost::<Driver>::start(&mut host).context("WinFsp dispatcher failed")?;
    let _ = stop.recv();
    host.stop();
    host.unmount();
    if let Some(letter) = icon_letter {
        remove_drive_icon(letter);
    }
    // Dropping the host closes the filesystem, which marks the volume clean.
    drop(host);
    // Not `println!`: at shutdown whoever reads our output may be gone.
    let _ = writeln!(std::io::stdout(), "unmounted {}", source.describe());
    session::closed();
    Ok(())
}

/// Signals that a mount should stop: Ctrl+C, `ext4-winfsp unmount <pid>`, or
/// the end of the Windows session.
///
/// The WinFsp dispatcher runs on its own threads and `start` returns
/// immediately, so the mount process must block on something.  All of these
/// only poke a channel; the teardown happens on the main thread so the
/// filesystem is flushed and marked clean.
fn stop_signals() -> std::sync::mpsc::Receiver<()> {
    use std::sync::mpsc;
    use std::sync::OnceLock;

    static SIGNAL: OnceLock<mpsc::Sender<()>> = OnceLock::new();

    unsafe extern "system" fn handler(ctrl: u32) -> i32 {
        use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};
        if let Some(tx) = SIGNAL.get() {
            let _ = tx.send(());
        }
        // For anything but Ctrl+C and Ctrl+Break (a closed console window,
        // say) returning ends the process, so wait for the unmount first.
        if ctrl != CTRL_C_EVENT && ctrl != CTRL_BREAK_EVENT {
            session::wait_until_closed();
        }
        1 // handled; keep the process alive long enough to unmount
    }

    let (tx, rx) = mpsc::channel();
    let _ = SIGNAL.set(tx.clone());
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(handler), 1);
        // Be told about logoff/shutdown after other programs (0x100 is the
        // last application level), so they can still save to the volume, and
        // do not let Windows display a "blocked shutdown" prompt: the teardown
        // is quick, and a hard kill is survivable thanks to the journal.
        windows_sys::Win32::System::Threading::SetProcessShutdownParameters(0x100, 0x1);
    }
    session::watch(tx.clone());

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
    format!("Local\\ext4-winfsp-stop-{pid}")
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

/// `ext4-winfsp link EXISTING NEW`: try each running mount until one owns the paths.
fn cmd_link(existing: &Path, new: &Path) -> Result<()> {
    // Not `canonicalize`: it asks the volume for its final path, which a
    // WinFsp volume cannot answer.  The mount checks that the files exist.
    let existing = std::path::absolute(existing).context("cannot resolve the existing path")?;
    let new = std::path::absolute(new).context("cannot resolve the new path")?;
    let (existing, new) = (existing.to_string_lossy(), new.to_string_lossy());

    let mounts = running_mounts();
    if mounts.is_empty() {
        bail!("no mounted ext4-winfsp process found");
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

/// Run `ask` against each running mount until one owns `path`.
fn on_mount<T>(path: &Path, ask: impl Fn(u32, &str) -> Result<T>) -> Result<T> {
    let path = std::path::absolute(path).with_context(|| format!("cannot resolve {path:?}"))?;
    let path = path.to_string_lossy();
    let mounts = running_mounts();
    if mounts.is_empty() {
        bail!("no mounted ext4-winfsp process found");
    }
    let mut last = None;
    for pid in mounts {
        match ask(pid, &path) {
            Ok(value) => return Ok(value),
            // "not on this mount" from one mount is not final: another may own it.
            Err(e) => last = Some(e),
        }
    }
    Err(last.expect("at least one mount was tried"))
}

/// Run `each` over `paths`, reporting every failure; fails if any did.
fn for_each_path(paths: &[PathBuf], each: impl Fn(&Path) -> Result<()>) -> Result<()> {
    let mut failed = 0;
    for path in paths {
        if let Err(e) = each(path) {
            eprintln!("{}: {e:#}", path.display());
            failed += 1;
        }
    }
    if failed > 0 {
        bail!("{failed} of {} paths failed", paths.len());
    }
    Ok(())
}

fn cmd_stat(paths: &[PathBuf]) -> Result<()> {
    for_each_path(paths, |path| {
        let line = on_mount(path, control::request_stat)?;
        // "0644 1000 1000 100644"
        let mut parts = line.split(' ');
        let (mode, uid, gid, full) = (
            parts.next().unwrap_or("?"),
            parts.next().unwrap_or("?"),
            parts.next().unwrap_or("?"),
            parts.next().unwrap_or("0"),
        );
        let kind = match u32::from_str_radix(full, 8).unwrap_or(0) & 0o170000 {
            0o040000 => 'd',
            0o120000 => 'l',
            0o100000 => '-',
            _ => '?',
        };
        println!("{kind} {mode} {uid}:{gid} {}", path.display());
        Ok(())
    })
}

fn cmd_chmod(mode: &str, paths: &[PathBuf]) -> Result<()> {
    for_each_path(paths, |path| {
        let applied = on_mount(path, |pid, p| control::request_chmod(pid, p, mode))?;
        println!("{applied} {}", path.display());
        Ok(())
    })
}

fn cmd_chown(owner: &str, paths: &[PathBuf]) -> Result<()> {
    let (uid, gid) = match owner.split_once(':') {
        Some((u, g)) => (u, g),
        None => (owner, ""),
    };
    let or_dash = |s: &str| {
        if s.is_empty() {
            "-".to_string()
        } else {
            s.to_string()
        }
    };
    let (uid, gid) = (or_dash(uid), or_dash(gid));
    if uid == "-" && gid == "-" {
        bail!("name an owner, a group, or both");
    }
    for_each_path(paths, |path| {
        let applied = on_mount(path, |pid, p| control::request_chown(pid, p, &uid, &gid))?;
        println!("{applied} {}", path.display());
        Ok(())
    })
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
            [] => bail!("no mounted ext4-winfsp process found"),
            [pid] => *pid,
            pids => bail!("several mounts are running ({pids:?}); pass one of the pids"),
        },
    };

    let name = wide_name(&stop_event_name(pid));
    let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
    if event.is_null() {
        bail!("no mounted ext4-winfsp process with pid {pid}");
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

/// Pids of running `ext4-winfsp.exe` processes that have a stop event.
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
        if exe.eq_ignore_ascii_case("ext4-winfsp.exe") && entry.th32ProcessID != std::process::id()
        {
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
    bail!("cannot load winfsp-x64.dll; install WinFsp or put the DLL next to ext4-winfsp.exe");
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

// ---- Explorer drive icon ---------------------------------------------------
//
// Explorer shows a generic drive glyph for every mount.  To mark ours as
// ext4 we take the system's own drive icon for the target letter at mount
// time (extracted on this machine, so no Microsoft artwork is shipped or
// redistributed; C:\ is only a fallback source),
// composite a small penguin badge onto its lower-right corner, and point
// Explorer's per-user DriveIcons entry for the letter at the result.  The
// badge is drawn here from primitive shapes — a generic penguin silhouette,
// not the copyrighted Tux illustration.  Everything is best-effort: any
// failure just leaves the default icon in place.

fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The drive letter of a mountpoint like `L:` or `L:\`, uppercased.
fn drive_letter(mountpoint: &str) -> Option<char> {
    let b = mountpoint.as_bytes();
    let is_drive = b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && b[2..].iter().all(|&c| c == b'\\' || c == b'/');
    is_drive.then(|| (b[0] as char).to_ascii_uppercase())
}

/// WinFsp's Mount Manager spelling of a drive-letter mount point (`\\.\X:`).
/// Directories and anything already in another form return `None`.
fn mountmgr_mountpoint(mountpoint: &str) -> Option<String> {
    drive_letter(mountpoint).map(|letter| format!(r"\\.\{letter}:"))
}

fn drive_icon_path(letter: char) -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| {
        PathBuf::from(d)
            .join("ext4-winfsp")
            .join(format!("drive-{letter}.ico"))
    })
}

const DRIVE_ICONS_KEY: &str = r"Software\Classes\Applications\Explorer.exe\Drives";

/// The current per-user DefaultIcon value for `letter`, if any.
fn default_icon_value(letter: char) -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    };

    let subkey = wide_nul(&format!(r"{DRIVE_ICONS_KEY}\{letter}\DefaultIcon"));
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: valid key name and out pointer.
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) } != 0 {
        return None;
    }
    let mut size = 0u32;
    // SAFETY: size query with a null buffer; null name reads the (Default) value.
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    let mut buf = vec![0u16; (size as usize) / 2 + 1];
    let mut written = (buf.len() * 2) as u32;
    let rc = if rc == 0 && size > 0 {
        // SAFETY: buffer sized by the query.
        unsafe {
            RegQueryValueExW(
                hkey,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut written,
            )
        }
    } else {
        rc
    };
    // SAFETY: ours.
    unsafe { RegCloseKey(hkey) };
    (rc == 0).then(|| {
        String::from_utf16_lossy(&buf)
            .trim_end_matches('\0')
            .to_string()
    })
}

/// Point Explorer at our generated icon for `letter`.  Existing Explorer
/// windows keep their cached icon; new ones pick this up.  Idempotent: if
/// the registry already points at our generated file (e.g. a previous
/// mount process was killed before it could clean up), do nothing rather
/// than extracting our own badged icon and drawing over it again.
fn apply_drive_icon(letter: char) -> Result<()> {
    let path = drive_icon_path(letter).context("LOCALAPPDATA is not set")?;
    if path.exists()
        && default_icon_value(letter)
            .is_some_and(|v| v.eq_ignore_ascii_case(&path.to_string_lossy()))
    {
        return Ok(());
    }
    let ico = build_drive_icon(letter).context("cannot extract the system drive icon")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, &ico).with_context(|| format!("cannot write {}", path.display()))?;
    set_default_icon(letter, &path)
}

fn set_default_icon(letter: char, path: &Path) -> Result<()> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE,
        REG_SZ,
    };

    let subkey = wide_nul(&format!(r"{DRIVE_ICONS_KEY}\{letter}\DefaultIcon"));
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: valid key name and out pointer.
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        bail!("cannot create the DriveIcons key (error {rc})");
    }
    let text = wide_nul(&path.to_string_lossy());
    // SAFETY: valid handle/data; a null value name sets the (Default) value.
    let rc = unsafe {
        RegSetValueExW(
            hkey,
            std::ptr::null(),
            0,
            REG_SZ,
            text.as_ptr().cast(),
            (text.len() * 2) as u32,
        )
    };
    // SAFETY: ours.
    unsafe { RegCloseKey(hkey) };
    if rc != 0 {
        bail!("cannot set the drive icon (error {rc})");
    }
    Ok(())
}

/// Remove our DriveIcons entry for `letter`, but only if it still points at
/// the icon we generated (the user may have set their own since).
fn remove_drive_icon(letter: char) {
    use windows_sys::Win32::System::Registry::{RegDeleteTreeW, HKEY_CURRENT_USER};

    let Some(path) = drive_icon_path(letter) else {
        return;
    };
    let Some(current) = default_icon_value(letter) else {
        return;
    };
    if !current.eq_ignore_ascii_case(&path.to_string_lossy()) {
        return;
    }
    let parent = wide_nul(&format!(r"{DRIVE_ICONS_KEY}\{letter}"));
    // SAFETY: valid key name.
    // RegDeleteTreeW (unlike RegDeleteKeyExW here) reliably removes the
    // key with its DefaultIcon subkey.
    unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, parent.as_ptr()) };
}

/// Build a multi-size .ico: the system drive icon with our badge composited
/// at each size.  BGRA pixels, top-down.
fn build_drive_icon(letter: char) -> Option<Vec<u8>> {
    let large = extract_system_drive_icon(false, letter)?;
    let small = extract_system_drive_icon(true, letter);
    let mut entries: Vec<(u32, Vec<u8>)> = Vec::new();
    for size in [16u32, 32, 48, 256] {
        let src = if size <= 16 {
            small.as_ref().unwrap_or(&large)
        } else {
            &large
        };
        let mut img = resize_bgra(src, size, size);
        composite_badge(&mut img, size, size);
        entries.push((size, img));
    }
    Some(write_ico(&entries))
}

/// The system drive icon (as Explorer shows it for a fixed disk), taken
/// from the target letter itself: queried before our registry entry is
/// written, that yields the plain fixed-drive glyph — unlike C:\, whose
/// icon is the system-drive variant with the Windows logo baked in.
/// (If a stale entry from a killed mount is still present, we simply
/// composite onto our own previous result, which looks the same.)
type BgraImage = (u32, u32, Vec<u8>);

fn extract_system_drive_icon(small: bool, letter: char) -> Option<BgraImage> {
    let target = format!(r"{letter}:\");
    extract_drive_icon_from(&target, small).or_else(|| extract_drive_icon_from(r"C:\", small))
}

fn extract_drive_icon_from(path: &str, small: bool) -> Option<BgraImage> {
    use windows_sys::Win32::UI::Shell::{
        SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_SMALLICON,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon;

    let path = wide_nul(path);
    let mut fi: SHFILEINFOW = unsafe { std::mem::zeroed() };
    let flags = SHGFI_ICON
        | if small {
            SHGFI_SMALLICON
        } else {
            SHGFI_LARGEICON
        };
    // SAFETY: valid path/buffer; the returned HICON is ours to destroy.
    let ok = unsafe {
        SHGetFileInfoW(
            path.as_ptr(),
            0,
            &mut fi,
            std::mem::size_of::<SHFILEINFOW>() as u32,
            flags,
        )
    };
    if ok == 0 || fi.hIcon.is_null() {
        return None;
    }
    let img = icon_to_bgra(fi.hIcon);
    // SAFETY: ours from SHGetFileInfoW.
    unsafe { DestroyIcon(fi.hIcon) };
    img
}

/// Copy an HICON's color bitmap into a top-down BGRA buffer.
fn icon_to_bgra(hicon: windows_sys::Win32::UI::WindowsAndMessaging::HICON) -> Option<BgraImage> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, DIB_RGB_COLORS,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetIconInfo, ICONINFO};

    let mut info: ICONINFO = unsafe { std::mem::zeroed() };
    // SAFETY: valid out pointer.
    if unsafe { GetIconInfo(hicon, &mut info) } == 0 {
        return None;
    }
    let (hbm_color, hbm_mask) = (info.hbmColor, info.hbmMask);
    let result = (|| {
        let mut bm: BITMAP = unsafe { std::mem::zeroed() };
        // SAFETY: valid buffer for the object's size.
        if unsafe {
            GetObjectW(
                hbm_color,
                std::mem::size_of::<BITMAP>() as i32,
                &mut bm as *mut BITMAP as *mut std::ffi::c_void,
            )
        } == 0
        {
            return None;
        }
        let (w, h) = (bm.bmWidth as u32, bm.bmHeight as u32);
        if w == 0 || h == 0 || w > 1024 || h > 1024 {
            return None;
        }
        // SAFETY: a null DC means "compatible with the screen".
        let dc = unsafe { CreateCompatibleDC(std::ptr::null_mut()) };
        if dc.is_null() {
            return None;
        }
        let get_bits = |bitmap: windows_sys::Win32::Graphics::Gdi::HBITMAP,
                        bit_count: u16,
                        buf: &mut [u8]|
         -> bool {
            let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: bit_count,
                biCompression: 0,
                ..unsafe { std::mem::zeroed() }
            };
            // SAFETY: buffers sized above; top-down DIB.
            let lines = unsafe {
                GetDIBits(
                    dc,
                    bitmap,
                    0,
                    h,
                    buf.as_mut_ptr().cast(),
                    &mut bmi,
                    DIB_RGB_COLORS,
                )
            };
            lines == h as i32
        };
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        let ok = get_bits(hbm_color, 32, &mut pixels);
        if ok && pixels.iter().skip(3).step_by(4).all(|&a| a == 0) {
            // No alpha channel (older-style icon): derive it from the mask
            // (1 = transparent).  Rows are padded to 32 bits.
            let stride = (w.div_ceil(32) * 4) as usize;
            let mut mask = vec![0u8; stride * h as usize];
            if get_bits(hbm_mask, 1, &mut mask) {
                for y in 0..h as usize {
                    for x in 0..w as usize {
                        let bit = (mask[y * stride + x / 8] >> (7 - (x % 8))) & 1;
                        pixels[(y * w as usize + x) * 4 + 3] = if bit == 1 { 0 } else { 255 };
                    }
                }
            }
        }
        // SAFETY: ours from CreateCompatibleDC.
        unsafe { DeleteDC(dc) };
        ok.then_some((w, h, pixels))
    })();
    for bmp in [hbm_color, hbm_mask] {
        if !bmp.is_null() {
            // SAFETY: ours from GetIconInfo.
            unsafe { DeleteObject(bmp as HANDLE) };
        }
    }
    result
}

/// Bilinear resize of a top-down BGRA buffer.
fn resize_bgra(src: &BgraImage, dw: u32, dh: u32) -> Vec<u8> {
    let (sw, sh, pixels) = src;
    let (sw, sh) = (*sw as usize, *sh as usize);
    if sw == dw as usize && sh == dh as usize {
        return pixels.clone();
    }
    let at = |x: usize, y: usize| -> [f32; 4] {
        let i = (y * sw + x) * 4;
        [
            pixels[i] as f32,
            pixels[i + 1] as f32,
            pixels[i + 2] as f32,
            pixels[i + 3] as f32,
        ]
    };
    let mut out = vec![0u8; (dw * dh * 4) as usize];
    for dy in 0..dh as usize {
        let fy = ((dy as f32 + 0.5) * sh as f32 / dh as f32 - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let ty = fy - y0 as f32;
        for dx in 0..dw as usize {
            let fx = ((dx as f32 + 0.5) * sw as f32 / dw as f32 - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let tx = fx - x0 as f32;
            let mut acc = [0f32; 4];
            for (cx, cy, wgt) in [
                (x0, y0, (1.0 - tx) * (1.0 - ty)),
                (x1, y0, tx * (1.0 - ty)),
                (x0, y1, (1.0 - tx) * ty),
                (x1, y1, tx * ty),
            ] {
                let c = at(cx, cy);
                for ch in 0..4 {
                    acc[ch] += c[ch] * wgt;
                }
            }
            let i = (dy * dw as usize + dx) * 4;
            for ch in 0..4 {
                out[i + ch] = acc[ch].round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

fn in_ellipse(x: f32, y: f32, cx: f32, cy: f32, rx: f32, ry: f32) -> bool {
    rx > 0.0 && ry > 0.0 && ((x - cx) / rx).powi(2) + ((y - cy) / ry).powi(2) <= 1.0
}

fn in_triangle(x: f32, y: f32, a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> bool {
    let sign = |p: (f32, f32), q: (f32, f32), r: (f32, f32)| {
        (p.0 - r.0) * (q.1 - r.1) - (q.0 - r.0) * (p.1 - r.1)
    };
    let d1 = sign((x, y), a, b);
    let d2 = sign((x, y), b, c);
    let d3 = sign((x, y), c, a);
    let neg = (d1 < 0.0) || (d2 < 0.0) || (d3 < 0.0);
    let pos = (d1 > 0.0) || (d2 > 0.0) || (d3 > 0.0);
    !(neg && pos)
}

/// Composite the ext4 badge (green disc, white ring, simple penguin) onto
/// the lower-right corner of a top-down BGRA buffer.  Every pixel is
/// supersampled (SS x SS) so all edges — disc, ring, body, belly, eyes,
/// beak, feet — are antialiased, not just the outer rim.
fn composite_badge(pixels: &mut [u8], w: u32, h: u32) {
    // BGRA channel order as stored.
    const GREEN: [u8; 3] = [0x4F, 0x9E, 0x2E]; // #2E9E4F
    const WHITE: [u8; 3] = [255, 255, 255];
    const BLACK: [u8; 3] = [39, 24, 17]; // #111827
    const ORANGE: [u8; 3] = [22, 115, 249]; // #F97316
    const SS: u32 = 8;

    let (wf, hf) = (w as f32, h as f32);
    let cx = wf * 0.74;
    let cy = hf * 0.74;
    let r = wf.min(hf) * 0.27;
    if r < 1.5 {
        return;
    }

    // Colour of the badge at (px, py), or None outside the disc.
    let sample = |px: f32, py: f32| -> Option<[u8; 3]> {
        let d = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
        if d > r {
            return None;
        }
        let mut color = if d > r * 0.86 { WHITE } else { GREEN };
        if in_ellipse(px, py, cx - 0.24 * r, cy + 0.55 * r, 0.17 * r, 0.09 * r)
            || in_ellipse(px, py, cx + 0.24 * r, cy + 0.55 * r, 0.17 * r, 0.09 * r)
        {
            color = ORANGE; // feet
        }
        if in_ellipse(px, py, cx, cy + 0.03 * r, 0.47 * r, 0.61 * r) {
            color = BLACK; // body
        }
        if in_ellipse(px, py, cx, cy + 0.20 * r, 0.27 * r, 0.40 * r) {
            color = WHITE; // belly
        }
        let eye = |ex: f32| in_ellipse(px, py, ex, cy - 0.24 * r, 0.10 * r, 0.14 * r);
        if eye(cx - 0.17 * r) || eye(cx + 0.17 * r) {
            color = WHITE;
        }
        if r >= 14.0 {
            let pupil = |ex: f32| in_ellipse(px, py, ex, cy - 0.22 * r, 0.05 * r, 0.08 * r);
            if pupil(cx - 0.17 * r) || pupil(cx + 0.17 * r) {
                color = BLACK;
            }
        }
        if in_triangle(
            px,
            py,
            (cx - 0.15 * r, cy - 0.14 * r),
            (cx + 0.15 * r, cy - 0.14 * r),
            (cx, cy + 0.03 * r),
        ) {
            color = ORANGE; // beak
        }
        Some(color)
    };

    // Only pixels near the disc can be touched.
    let x0 = ((cx - r - 1.0).floor().max(0.0)) as u32;
    let x1 = ((cx + r + 1.0).ceil().min(wf)) as u32;
    let y0 = ((cy - r - 1.0).floor().max(0.0)) as u32;
    let y1 = ((cy + r + 1.0).ceil().min(hf)) as u32;
    for y in y0..y1 {
        for x in x0..x1 {
            let mut acc = [0f32; 3];
            let mut covered = 0u32;
            for sy in 0..SS {
                for sx in 0..SS {
                    let px = x as f32 + (sx as f32 + 0.5) / SS as f32;
                    let py = y as f32 + (sy as f32 + 0.5) / SS as f32;
                    if let Some(c) = sample(px, py) {
                        covered += 1;
                        for ch in 0..3 {
                            acc[ch] += c[ch] as f32;
                        }
                    }
                }
            }
            if covered == 0 {
                continue;
            }
            let t = covered as f32 / (SS * SS) as f32;
            let i = ((y * w + x) * 4) as usize;
            for ch in 0..3 {
                let badge = acc[ch] / covered as f32;
                let old = pixels[i + ch] as f32;
                pixels[i + ch] = (badge * t + old * (1.0 - t)).round() as u8;
            }
            pixels[i + 3] = (255.0 * t + pixels[i + 3] as f32 * (1.0 - t)).round() as u8;
        }
    }
}

/// Serialize top-down BGRA images as a .ico file (BITMAP entries + AND mask).
fn write_ico(entries: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * entries.len();
    let mut images = Vec::new();
    for (size, pixels) in entries {
        let size = *size;
        let byte = if size >= 256 { 0 } else { size as u8 };
        out.push(byte);
        out.push(byte);
        out.push(0); // palette colors
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        let xor_len = (size * size * 4) as usize;
        let and_row = (size.div_ceil(32) * 4) as usize;
        let and_len = and_row * size as usize;
        out.extend_from_slice(&((xor_len + and_len) as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += 40 + xor_len + and_len;

        let mut img = Vec::with_capacity(40 + xor_len + and_len);
        img.extend_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER size
        img.extend_from_slice(&(size as i32).to_le_bytes());
        img.extend_from_slice(&((size * 2) as i32).to_le_bytes()); // XOR + AND
        img.extend_from_slice(&1u16.to_le_bytes());
        img.extend_from_slice(&32u16.to_le_bytes());
        img.extend_from_slice(&0u32.to_le_bytes()); // compression
        img.extend_from_slice(&((xor_len + and_len) as u32).to_le_bytes());
        img.extend_from_slice(&[0u8; 16]); // resolution + palette counts
                                           // XOR mask is bottom-up.
        for row in (0..size).rev() {
            let start = (row * size * 4) as usize;
            img.extend_from_slice(&pixels[start..start + (size * 4) as usize]);
        }
        img.extend_from_slice(&vec![0u8; and_len]);
        images.push(img);
    }
    for img in images {
        out.extend_from_slice(&img);
    }
    out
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

#[cfg(test)]
mod icon_tests {
    use super::*;

    fn px(buf: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * w + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }

    #[test]
    fn badge_covers_lower_right_and_leaves_rest() {
        let (w, h) = (64u32, 64u32);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        composite_badge(&mut buf, w, h);
        // Center of the badge is the penguin's white belly.
        let cx = (w as f32 * 0.74) as u32;
        let cy = (h as f32 * 0.74) as u32;
        assert_eq!(px(&buf, w, cx, cy + 4), [255, 255, 255, 255]);
        // Upper-left of the badge is the black body.
        assert_eq!(px(&buf, w, cx, cy - 8), [39, 24, 17, 255]);
        // Far corner untouched (still transparent).
        assert_eq!(px(&buf, w, 2, 2), [0, 0, 0, 0]);
        // Badge edge is opaque.
        assert_eq!(px(&buf, w, cx + 14, cy)[3], 255);
    }

    #[test]
    fn mountmgr_mountpoint_only_for_drive_letters() {
        assert_eq!(mountmgr_mountpoint("L:").as_deref(), Some(r"\\.\L:"));
        assert_eq!(mountmgr_mountpoint("l:\\").as_deref(), Some(r"\\.\L:"));
        assert_eq!(mountmgr_mountpoint(r"C:\mnt\linux"), None);
        assert_eq!(mountmgr_mountpoint(r"\\.\L:"), None);
        assert_eq!(drive_letter("L:"), Some('L'));
        assert_eq!(drive_letter(r"C:\mnt\linux"), None);
    }

    #[test]
    fn resize_and_ico_shapes() {
        let src: BgraImage = (
            2,
            2,
            vec![
                10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
            ],
        );
        let out = resize_bgra(&src, 4, 4);
        assert_eq!(out.len(), 4 * 4 * 4);
        assert_eq!(resize_bgra(&src, 2, 2), src.2);

        let ico = write_ico(&[(16, vec![0u8; 16 * 16 * 4]), (32, vec![0u8; 32 * 32 * 4])]);
        assert_eq!(u16::from_le_bytes(ico[2..4].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(ico[4..6].try_into().unwrap()), 2);
        assert_eq!(ico[6], 16);
        assert_eq!(ico[6 + 16], 32);
        // First image starts right after the directory (offset is the last
        // field of an ICONDIRENTRY, at +12).
        let off = u32::from_le_bytes(ico[6 + 12..6 + 16].try_into().unwrap());
        assert_eq!(off, 6 + 32);
    }
}

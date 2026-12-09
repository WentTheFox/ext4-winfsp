//! `ext4win`: mount ext4 filesystems on Windows.

mod driver;
mod map;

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
    },
}

#[derive(Args, Clone)]
struct SourceArgs {
    /// Path to an ext4 image file.
    image: Option<PathBuf>,

    /// Physical disk number (as shown by `ext4win list`).
    #[arg(long, conflicts_with = "image", value_name = "N")]
    disk: Option<u32>,

    /// Partition number on the disk.
    #[arg(long, requires = "disk", value_name = "P")]
    partition: Option<u32>,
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
            return Ok(Box::new(
                FileBackend::open(image, !write)
                    .with_context(|| format!("cannot open {}", image.display()))?,
            ));
        }
        let disk = self.disk.unwrap();
        let device = format!(r"\\.\PhysicalDrive{disk}");
        let partition = self
            .partition
            .context("--partition is required with --disk")?;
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
            image.display().to_string()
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
            source,
            mountpoint,
            ro,
            hide_dotfiles,
            uid,
            gid,
        } => cmd_mount(
            &source,
            mountpoint
                .as_deref()
                .context("mount needs a drive letter or directory")?,
            ro,
            hide_dotfiles,
            uid,
            gid,
        ),
    }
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

fn cmd_mount(
    source: &SourceArgs,
    mountpoint: &str,
    read_only: bool,
    hide_dotfiles: bool,
    uid: u32,
    gid: u32,
) -> Result<()> {
    let backend = source.open(!read_only)?;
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
    let sb = fs.superblock().clone();
    let driver = Driver::new(fs, hide_dotfiles, uid, gid);

    let mut volume_params = winfsp::host::VolumeParams::new();
    volume_params
        .sector_size(sb.block_size.min(u16::MAX as u32) as u16)
        .volume_serial_number(volume_serial(&sb))
        .case_sensitive_search(true)
        .case_preserved_names(true)
        .unicode_on_disk(true)
        .persistent_acls(false)
        .read_only_volume(read_only)
        .flush_and_purge_on_cleanup(true)
        .filesystem_name(if sb.has_journal() { "ext4" } else { "ext2" });

    let mut host =
        FileSystemHost::new(volume_params, driver).context("WinFsp initialisation failed")?;
    host.mount(mountpoint)
        .with_context(|| format!("cannot mount on {mountpoint}"))?;
    println!(
        "mounted {}{} on {mountpoint} (ctrl+c to stop)",
        source.describe(),
        if read_only { " (read-only)" } else { "" }
    );
    FileSystemHost::<Driver>::start(&mut host).context("WinFsp dispatcher failed")?;
    println!("unmounted {}", source.describe());
    Ok(())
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

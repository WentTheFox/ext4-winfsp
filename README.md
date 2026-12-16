# ext4-winfsp

Read/write ext4 on Windows, in user mode. It uses [WinFsp](https://winfsp.dev)
for the filesystem interface and the real e2fsprogs `libext2fs` for ext4 itself.

Windows cannot mount ext4, and `wsl --mount` takes a whole disk and is slow over
9P. This gives an ext4 partition, or an image file, a drive letter. It runs as a
normal user process, so a crash kills the mount, not the machine.

```
ext4-winfsp list                          # find ext4 partitions on physical disks
ext4-winfsp info disk.img                 # superblock, features, mount verdict
ext4-winfsp mount disk.img X:             # read/write drive letter
ext4-winfsp mount disk.img X: --ro        # read-only
ext4-winfsp mount disk.img X: --partition 2   # a partition inside a full-disk image
ext4-winfsp mount \\.\G: X:               # a volume/partition handle (no admin needed)
ext4-winfsp mount --disk 1 --partition 2 Y:
ext4-winfsp unmount                       # stop the running mount (Ctrl+C works too)
```

## Download

Get `ext4-winfsp-setup-<version>.exe` (with its `.sha256`) from the
[latest release](https://github.com/WentTheFox/ext4-winfsp/releases/latest).
It needs Windows 10/11 64-bit. If the WinFsp driver is not installed, the
installer installs it. To build from source instead, see [Building](#building).

## Screenshots

![Tray menu](https://raw.githubusercontent.com/WentTheFox/ext4-winfsp/main/docs/assets/tray-menu.png)

![Tray menu with a volume mounted](https://raw.githubusercontent.com/WentTheFox/ext4-winfsp/main/docs/assets/tray-mounted-menu.png)

![Explorer, showing root (L:)](https://raw.githubusercontent.com/WentTheFox/ext4-winfsp/main/docs/assets/explorer-root-drive.png)

## Status

Mounting, writing, journal replay, the broker service, the installer and the
tray app are implemented. The write tests run `e2fsck -fn` after every scripted
operation, on ext2, ext3 and ext4 images with various feature combinations. See
`tests/images/gen.sh` and `crates/ext4fs/tests/`.

## Building

You need Rust (stable, MSVC toolchain) with the MSVC build tools, and WinFsp
with the *Developer* component, or an extracted WinFsp SDK pointed to by
`WINFSP_INSTALL_DIR`. The tests also need WSL or Linux with e2fsprogs ≥ 1.47.

```powershell
# If WinFsp is installed normally, nothing else is needed:
cargo build --release

# If you only extracted the MSI (`msiexec /a winfsp.msi TARGETDIR=...`):
$env:WINFSP_INSTALL_DIR = "C:\path\to\winfsp-sdk"
cargo build --release
```

The WinFsp Rust bindings normally run clang at build time. This project uses
`winfsp-sys`'s committed bindings instead, so libclang is not required; the link
arguments come from `crates/ext4-winfsp/build.rs`. The build also copies
`winfsp-x64.dll` next to the binary. The import is delay-loaded and WinFsp's
`bin` directory is not always on `PATH`.

To actually mount, the WinFsp driver must be installed. It needs administrator
rights to install. `ext4-winfsp` only links against `winfsp-x64.dll` and talks
to the installed driver.

## Releasing

Releases are made by [release-please](https://github.com/googleapis/release-please)
from Conventional Commits on `main` (`feat:`, `fix:`, `docs:`, `chore:`, ...).
It keeps a release PR open that bumps the version in `Cargo.toml` and updates
`CHANGELOG.md`. Merging it publishes the GitHub release, with the installer
from that commit's CI run attached.

## How it works

There are three main crates, plus a benchmark tool (`crates/ext4bench`).

- `crates/ext2fs-sys` builds the vendored `libext2fs` (e2fsprogs v1.47.4, a git
  submodule) with MSVC, from a hand-written `config.h`, a few POSIX shims and
  the source workarounds documented in `crates/ext2fs-sys/patches/README.md`.
  The bindings were generated once on Linux with `scripts/gen-bindings.sh` and
  are committed. A layout test checks that the committed (Linux) bindings
  reproduce the MSVC layout.
- `crates/ext4fs` wraps one `ext2_filsys`. All block I/O goes through a Rust
  io_manager over a `Backend` trait (image file, raw disk, slice, in-memory),
  including the negative-`count` reads `openfs.c` uses for the first superblock.
  It also does path resolution, directory iteration, file handles, create,
  rename (including fixing up `..`), unlink and block freeing.
- `crates/ext4-winfsp` implements WinFsp's `FileSystemContext` and the
  `ext4-winfsp` command line tool.

Mount-time policy in `ext4fs`:

- Unknown `incompat` feature bits: refuse the mount.
- Unknown `ro_compat` bits, `encrypt`, `casefold` or `verity`: mount read-only.
- A volume marked `needs_recovery` is replayed at mount (see Journaling). An
  unclean volume without a replayable journal refuses read/write until `e2fsck`
  has run.
- A read/write mount clears `EXT2_VALID_FS` and flushes the superblock at once,
  so a crash leaves the volume marked dirty and the next mount replays the
  journal. A clean unmount sets the flag again.

Details of the WinFsp layer (`crates/ext4-winfsp`):

- ext4 names are UTF-8. Bytes that are invalid UTF-8, illegal in Windows names,
  trailing dots and spaces, the first letter of a reserved device name (`CON`,
  `NUL.txt`, `COM1` — Windows would open the device instead of the file), and a
  real private-use character in that range are mapped to `U+F000 + byte`. This
  is the Cygwin/WSL convention and it is reversible.
- Drive letters are mounted through WinFsp's Mount Manager support (`\\.\X:`),
  so `mountvol`, `Win32_Volume`, `fsutil`, `GetVolumePathName` and
  `GetFinalPathNameByHandle` treat the drive as a real volume. PowerShell's
  `Get-Volume` still does not list it: its `MSFT_Volume` provider only
  enumerates disk-backed volumes. `Get-PSDrive`, `Get-CimInstance
  Win32_LogicalDisk`/`Win32_Volume`, `DriveInfo` and Explorer work. The
  installer sets WinFsp's `MountUseMountmgrFromFSD` setting so this works
  without elevation; without it, or on an older WinFsp, the mount falls back
  to a plain drive letter.
- ext4 timestamps (seconds, nanoseconds and the extra-epoch bits) convert to
  FILETIME. The inode number is the file index, and hard link counts are
  reported.
- Symlinks are `IO_REPARSE_TAG_SYMLINK` reparse points. Directories are
  case-sensitive and case-preserving. FIFOs, sockets and device nodes appear as
  read-only SYSTEM files.
- All filesystem operations are serialized through one mutex. libext2fs is not
  thread-safe.

## Mounting without administrator rights (the broker)

Opening a raw disk needs administrator rights, but the mount has to run in the
user's own session or the drive does not appear in their Explorer. The installer
registers `ext4-winfsp-broker`, a small Windows service. It opens one partition
and duplicates the handle into the requesting process, so
`ext4-winfsp mount --disk N --partition P --broker H:` runs unprivileged.

For each request the broker checks, in order:

1. The client is an interactive user, and the process receiving the handle
   belongs to the same user and session as the connection.
2. The disk is not the one holding the Windows system volume.
3. The handle is for the partition device itself. Windows then confines the
   client to that partition's bytes, never the whole disk or its partition
   table.
4. The partition holds an ext2/3/4 superblock. NTFS, BitLocker, swap and similar
   are refused.
5. Read/write is granted only for volumes whose UUID is listed in
   `%ProgramData%\ext4-winfsp\rw-allowed.txt`, which only administrators can
   change. Any ext volume may be mounted read-only.

```powershell
ext4-winfsp-broker trust <uuid>      # as administrator: allow read/write for a volume
ext4-winfsp-broker untrust <uuid>
ext4-winfsp-broker trusted           # list them
```

`ext4-winfsp info --disk N --partition P --broker` shows the UUID, and so does
the broker's refusal message. A `LIST` request (used by the tray app) enumerates
every ext partition: disk, partition, size, UUID, label, trusted flag, GPT
partition name and disk model. `LIST` grants no handle and skips the system
disk. `OPEN` replies also carry a label to present: the ext volume label, or the
GPT partition name when the filesystem has none. That is what Explorer shows
instead of "Local Disk". Every grant and refusal goes to the Windows
Application event log (source `ext4-winfsp-broker`).
`installer/test-broker.ps1` tests all of this against a virtual disk.

## Using a fixed drive letter

Windows gives the raw partition its own drive letter, and ext4 cannot be
mounted on a letter that is already taken. To put the ext4 filesystem itself on
a letter such as `G:` (clickable in Explorer like a system drive), free the
letter once, from an elevated prompt.

The disk and partition numbers below (`3` and `1`) are examples. Find yours
from the letter Windows gave the partition:

```powershell
Get-Partition -DriveLetter G | Select-Object DiskNumber, PartitionNumber
```

or list everything and pick the disk by size and name:

```powershell
Get-Disk                                   # the Number column is the disk number
Get-Partition -DiskNumber 3                # the PartitionNumber column
```

Check the size and friendly name before continuing, because a wrong number
changes the wrong disk. Then:

```powershell
Set-Partition -DiskNumber 3 -PartitionNumber 1 -NoDefaultDriveLetter $true
Remove-PartitionAccessPath -DiskNumber 3 -PartitionNumber 1 -AccessPath 'G:\'
```

The `diskpart` equivalent is `gpt attributes=0x8000000000000000`, then
`remove letter=G`. The GPT attribute stops Windows taking the letter back when
the stick is replugged. The partition keeps its volume GUID access path, and
`ext4-winfsp` can open it even though Windows cannot mount the filesystem. It
falls back to the raw `\Device\HarddiskVolumeN` object:

```powershell
$vol = (Get-Partition -DiskNumber 3 -PartitionNumber 1).AccessPaths[0]
ext4-winfsp mount $vol G:
```

For a mount that comes back at every logon, use the tray app instead. It
remembers the volume by UUID and restores it, letter included.

## Tray app and mounting at logon

`ext4-winfsp-tray` sits next to `ext4-winfsp.exe` and in the Start menu. Click
its notification-area icon to mount and unmount volumes from a menu. No
terminal, and no administrator rights for disk partitions, because tray mounts
go through the broker like the CLI does.

Each ext2/3/4 partition the broker can see is listed flat in the menu, with its
label or GPT partition name, disk model, size and trusted flag. Clicking one
mounts it on its remembered letter, or the first free letter if it has none.
`A:`, `B:` and `C:` are never offered. A mounted volume appears at the top of
the menu with Open and Unmount entries. **Mount an image...** picks an image
file and a letter, with read-only and "remember at logon" choices.

Volumes mounted from the tray are remembered by filesystem UUID in
`%LOCALAPPDATA%\ext4-winfsp\mounts.ini` (image mounts by path), together with
their letter and read-only choice. Disk numbers are kept only as a hint, so a
stick that shows up as a different disk number still mounts.

In Explorer the drive shows its ext label, or its GPT partition name when the
filesystem has none. It also gets the system's own drive icon with a small
penguin badge, composed at mount time on that machine. Microsoft's artwork is
not shipped, and the badge is removed again at unmount. Already-open Explorer
windows pick the icon up on refresh.

Dotfiles (names starting with `.`) get the Windows HIDDEN attribute by default,
so they follow Explorer's hidden-files setting. Untick **Hide dotfiles** in the
tray menu to show them normally. The choice is stored as `hide_dotfiles` under
`[settings]` in `mounts.ini` and applies to mounts started after the change.
Remount a running volume to change it.

Tick **Start tray at logon** to get an `HKCU\...\Run` entry for the current
user. The installer never sets this, because it runs elevated and a mount must
belong to the interactive session. From then on, each logon the tray looks for
its remembered volumes and mounts the ones present. A disk that is not plugged
in yet shows as "waiting for ..." in the tray tooltip and mounts when it
arrives. A volume that is not trusted for read/write mounts read-only at logon,
with a balloon tip naming the `ext4-winfsp-broker trust <uuid>` command.
Clicking such a volume in the menu instead asks for administrator approval to
trust it, then mounts it read/write. Declining offers read-only explicitly. A
manual pick is never silently downgraded.

Unmounting a remembered volume, from the menu or with `ext4-winfsp unmount`,
keeps it unmounted for the rest of the tray session. The next logon restores it
again if its autostart is still ticked. Each volume appears once in the menu: a
detected remembered volume is its flat row (mounting uses its remembered letter
and read-only choice), and a mounted one carries its **Start automatically at
logon** tick and a **Forget this volume** entry at the top. The *Remembered
volumes* section is only for volumes not represented above: a disk that has not
arrived yet, and image mounts. Forgetting does not unmount.

The tray watches the mounts it started and reports failures with their reason.
Mounts started from the CLI are listed by pid and can be unmounted from the
menu, but their letter and source are not tracked. **Exit** leaves mounts
running, so unmount them from the menu first for a clean stop. Mount output and
tray errors go to `%LOCALAPPDATA%\ext4-winfsp\tray.log`.

## Journaling and crash safety

A read/write mount keeps `EXT2_FEATURE_INCOMPAT_RECOVER` set for the whole
session and writes metadata changes as JBD2 transactions.

`crates/ext4fs/src/journal.rs` implements the writer side of JBD2: descriptor,
data and commit blocks, escape tags, UUIDs and optional v2/v3 checksums.
libext2fs has no public API for this, so it is written in Rust. Replay reuses
e2fsprogs' own code (`debugfs/journal.c`, `e2fsck/recovery.c` and `revoke.c`,
compiled into `ext2fs_journal`), the same way fuse2fs does.

A commit is durable as soon as its log entry is written. Writing the blocks to
their final places (the checkpoint) is deferred and batched, with at most 16
MiB held in memory. The log is emptied when it wraps, when a direct data write
would hit a block the log still carries, or at unmount. Until then the log, not
the disk, holds the newest metadata, and a crash replays it.

File data bypasses the log (ext4's default `data=ordered`): contents go straight
to their final blocks, but are flushed before the metadata transaction that
points at them commits. Block metadata (bitmaps, inode tables, extent-tree
blocks, group descriptors, superblock) is always journalled, including when
libext2fs writes it from inside a file write.

A `needs_recovery` volume is replayed instead of refused, so a crash, a killed
process or an unplugged stick recovers at the next read/write mount. A read-only
mount of a recovery-pending volume still refuses.

Commit points are an explicit flush (`FlushFileBuffers`), an unmount, or 32 MiB
of pending work. Handle closes coalesce into at most one commit per second.
Windows does not promise durability on `close`, and one device cache drain per
file dominates a bulk copy.

A clean unmount empties the log, clears `RECOVER`, sets `EXT2_VALID_FS` and
flushes the superblock.

## Performance

The I/O path is tuned for cheap flash. A USB stick needs about a millisecond per
`WriteFile` regardless of size, stalls for seconds when a write jumps to a fresh
erase block, and a single `SYNCHRONIZE CACHE` can cost milliseconds to seconds.
So the driver:

- coalesces block writes into runs of up to 8 MiB (`io::BlockWriter`). 8 MiB as
  2048 separate 4 KiB writes took 2436 ms on the test stick; the same bytes in
  one call took 87 ms;
- skips unchanged blocks. libext2fs rewrites every initialised bitmap on each
  flush, and an in-memory shadow of the last on-disk contents
  (`iomanager::ChannelState::shadow`) makes that comparison free instead of one
  device read per block;
- reads ahead sequentially up to 8 MiB, turning libext2fs' one-block `read_blk`
  calls into large device reads;
- batches commits (32 MiB / 1 s), so a bulk copy does not pay a journal flush
  per file.

Measured through the driver on the test stick (4 KiB blocks, 62 GB):

| operation | before | after |
|---|---|---|
| create a small file (create + write + close) | 55.2 s | 64 ms |
| write 1 MiB + close | 72.5 s | 83 ms |
| write 8 MiB + close | — | 190 ms |
| read 8 MiB | — | 110 ms |
| write 128 MiB (1 MiB chunks) | — | 8.3 s (≈16 MB/s; the raw device does ≈36 MB/s) |
| read 128 MiB | — | 1.1 s (≈117 MB/s; raw device ≈126 MB/s) |
| 200 small files | > 600 s (timed out) | 8.9 s, before commit batching was added |

On an SSD image the same build creates 200 tiny files in 389 ms (13.4 s before
commit batching), reads at about 1 GB/s and copies at about 35 MB/s, which is
that disk's own write speed. The remaining large-file limit is the device, not
the driver.

## Comparison with other free ext4 drivers

Snapshot of the free/open-source ext4-on-Windows options tested on one
machine in December 2026. Feature notes come from each project's
documentation and our mount checks; performance was measured on throwaway
ext4 images with the method below.

| Project (tested version) | License | Implementation | Read/write and recovery | ext4 coverage | Mounting and Windows integration | Caveats |
|---|---|---|---|---|---|---|
| **[ext4-winfsp 0.3.1](https://github.com/WentTheFox/ext4-winfsp)** | GPL-3.0 | User mode: Rust + WinFsp + vendored `libext2fs` (e2fsprogs 1.47.4) | RW; JBD2 writer and replay, crash-safe checkpoints; unknown incompat features refused | ext2/3/4 via e2fsprogs; 64-bit, extents, `metadata_csum`; encrypt/casefold/verity mount read-only | Images and raw partitions; raw disks through broker without admin; Mount Manager drive letters; tray and logon autostart; symlinks as reparse points; POSIX permissions mapped to Windows ACLs; xattrs as alternate data streams; hard links reported, created with `ext4-winfsp link` | One serialized dispatcher (libext2fs is not thread-safe); extended attribute value must fit one block; no external journals; WinFsp cannot create hard links from Explorer (`mklink /H`) |
| **[Pengwin 0.3.2](https://github.com/althk/pengwin)** | MIT | User mode: Rust `ext4-core` + WinFsp | Read-only by default; `--rw`; journal replay, allocator, cleanup on unmount | Pure-Rust ext4 parser; 4 KiB-block image tested; no documented xattr/ACL/hard-link support | Images and raw disks; drive letter or directory junction; on-disk LRU sector cache; CLI only | Raw disks and directory junctions need admin; a 1 KiB-block test image failed write with `journal block 32 is out of range`; no tray/installer; minimal Windows permission integration |
| **[Ext4Windows 1.3.0](https://github.com/Mateuscruz19/Ext4Windows)** | GPL-2.0 | User mode: C++17 + WinFsp + lwext4 | Read-only by default; `--rw`; journal recovery and write transactions (project changelog), read-only orphan check before RW mount | ext4 extents, 64-bit block arithmetic, large files, symlinks; 1.3.0 handles `metadata_csum_seed` and `orphan_file`; mode bits mapped to Windows attributes | Images and raw partitions (`scan`); background server and tray with named-pipe IPC; multiple simultaneous mounts | Global lwext4 mutex; no documented xattr, POSIX-owner or hard-link integration; raw partitions use an elevated helper |
| **[ext4-win-driver 0.3.1](https://github.com/antimatter-studios/ext4-win-driver)** | GPL-3.0 | User mode: Rust `fs-ext4` (`rust-fs-ext4`) + WinFsp | RW by default; `--ro`; JBD2-journalled writes and replay; experimental read-only LUKS2 | ext2/3/4 including extents, 64-bit, inline data, metadata checksums, xattrs/ACLs, symlinks and hard links; CLI browser with `audit`, `readlink`, `listxattr` | Images, raw devices and whole-disk `--part` slices; `ExtFsWatcher` service auto-mounts arriving disks; right-click `.img` verb; no tray UI | Very slow create/metadata path in our measurements (especially on USB); unsigned installer trips SmartScreen; LUKS2 is read-only and behind `--experimental` |
| **[Ext4Fsd 0.71](https://github.com/bobranten/Ext4Fsd)** | GPL-2.0 | Kernel-mode C filesystem driver (Ext2Fsd fork) + Ext2Mgr/Ext2Srv tools | RW; internal journal replay only (no log-based writes or external journal); bigalloc/quota/project/verity/orphan_present force read-only; EA_INODE/MMP/inline_data/encrypt/casefold/largedir refused | ext2/3/4 extents (extend/shrink), 64-bit block numbers, metadata checksums, htree, symlinks, hard links, mount-as-user uid/gid; no xattr/ACL support | Windows volumes/partitions only, no direct image-file mount (VHD/VHDX works); drive letters through DefineDosDevice or MountMgr; Ext2Mgr GUI | Kernel driver needs admin install (signed 0.71 build); upstream README warns of crash/data-loss risk; older code base; mounted VHDs are held open by the filesystem driver |

### Performance on throwaway images

Measured on Windows 11 Pro (build 10.0.28000), on a Samsung SSD 860 EVO
500 GB SATA SSD (`C:`) and a Kingston DataTraveler 3.0 62 GB USB stick
(`G:`, reformatted NTFS for the test). Each tool and medium got a fresh
512 MiB ext4 image (4 KiB blocks, default e2fsprogs 1.47 features).
Ext4Fsd cannot mount an image file directly, so its filesystem was a
512 MiB ext4 partition in a 514 MiB fixed VHD attached as a Windows
volume; the VHD adds a block-device layer to that row. Every sequential
write ended with `FlushFileBuffers`; reads were run after purging the
Windows standby list. Three runs per row, median shown (MiB/s are binary
MiB; files/s and ops/s are per second).

| Tool | Seq write 128 MiB (MiB/s) | Seq read 128 MiB (MiB/s) | 4 KiB create/write (files/s) | 4 KiB read (files/s) | Empty file create / delete (ops/s) |
|---|---:|---:|---:|---:|---:|
| **`C:` SSD** | | | | | |
| ext4-winfsp 0.3.1 | 191.0 | 461.6 | 981 | 1,165 | 4,086 / 3,672 |
| Pengwin 0.3.2 | 33.9 | 182.3 | 550 | 1,345 | 1,876 / 1,686 |
| Ext4Windows 1.3.0 | 212.2 | 1,456.1 | 505 | 796 | 1,057 / 1,109 |
| ext4-win-driver 0.3.1 | 39.0 | 359.6 | 36 | 1,318 | 68 / 59 |
| Ext4Fsd 0.71 (VHD) | 156.6 | 455.4 | 3,012 | 7,186 | 8,103 / 11,297 |
| **Kingston USB (NTFS)** | | | | | |
| ext4-winfsp 0.3.1 | 13.3 | 117.4 | 733 | 1,172 | 4,032 / 3,470 |
| Pengwin 0.3.2 | 6.5 | 37.2 | 374 | 1,309 | 1,244 / 1,214 |
| Ext4Windows 1.3.0 | 14.6 | 101.1 | 443 | 762 | 901 / 1,028 |
| ext4-win-driver 0.3.1 | 2.9 | 118.6 | 4 | 1,219 | 11 / 13 |
| Ext4Fsd 0.71 (VHD) | 13.0 | 125.4 | 84 | 3,759 | 7,930 / 10,400 |

Workloads: 128 MiB sequential write in 1 MiB chunks; sequential read of
the same file; 200 files of 4 KiB each created/written/closed and then
read; 500 empty files created and deleted in separate directories (each
run uses fresh directories because the image is not cleaned during the
benchmark: 512 MiB holds all three runs). `ext4-win-driver` USB has only
two complete repeats; the third exceeded the 15-minute timeout during
the 4 KiB file workload. The USB stick has severe stalls on many small
random writes, so small-file and metadata numbers on USB vary more than
the sequential ones. Results are a snapshot of these builds on this
machine, not a general ranking.

## Permissions, streams and links

### Permissions

Windows enforces the ext4 owner and mode bits. Each file gets a security
descriptor built from its uid, gid and mode. A file that is `0600` and owned by
someone else is denied to you, and `icacls`, `takeown` and Explorer's Security
tab turn into chmod and chown.

A Windows account is not an ext4 uid, so a table says who is who:

```powershell
ext4-winfsp mount --disk 2 --partition 2 H: --uid 1000 --gid 1000
ext4-winfsp mount --disk 2 --partition 2 H: --uid 1000 --uid-map 0=Administrators --uid-map 1001=S-1-5-21-...
```

`--uid` and `--gid` stand for the account that runs the mount, and new files get
that owner. `--uid-map ID=ACCOUNT` (a name or a SID, repeatable) adds others.
Left unset, the mount auto-detects the volume's primary user from `/etc/passwd`
and maps that id, plus 0, to the mounting account. Without this the primary
user's home directory would be owned by a synthetic SID and inaccessible even
elevated. Ids left out get SIDs no account has, so only the "other" bits reach
them. `--no-permissions` goes back to showing every file as open to every user.
Dotfiles are marked HIDDEN by default (`--show-dotfiles` turns that off), so
they follow Explorer's hidden-files setting.

When the owner and group are one account (a private group, uid 1000 gid 1000),
their entries merge in a Windows ACL, so changing the owner's permissions
leaves the group bits as they were.

### Extended attributes

Extended attributes are alternate data streams. `file:name` is the ext4
attribute `name` of `file`, for files and folders:

```powershell
Set-Content H:\work\note.txt -Stream user.origin -Value 'from the laptop'
Get-Item H:\work\note.txt -Stream *      # the file's data, then each attribute
cmd /c copy H:\work\note.txt C:\tmp\    # copies the attributes too
```

An attribute value has to fit in one block (about 4 KiB, less on a 1 KiB-block
volume). That is the same limit Linux ext4 has without the `ea_inode` feature.
A larger value fails as "disk full". Streams cannot be renamed, because WinFsp
does not support that. Copy the value to the new name and delete the old stream
instead.

### Hard links

WinFsp has no request for creating a hard link, so `mklink /H` and
`fsutil hardlink create` cannot reach this filesystem. Ask the running mount
instead:

```powershell
ext4-winfsp link H:\data\report.pdf H:\data\report-copy.pdf
```

Both names must be on the same mount, and folders cannot be linked. Existing
hard links are reported and kept. Deleting one name keeps the data until the
last name goes.

### Symlinks

Windows is told where a link points in its own terms, because ext4 stores the
text exactly as `ln -s` was given it. A relative link keeps its meaning (`/`
becomes `\`). An absolute link is placed using the volume's `/etc/fstab`: a path
under an NTFS, FAT or exFAT mount leads to that drive (the volume is found by
UUID or label, so `/mnt/d` is only `D:` if the fstab says so), a bind mount
leads where the bind points, and anything else is on this volume, so the drive
must be mounted on a letter for those to resolve. Links to other machines
(sshfs and the like) cannot be followed. A link to a folder is shown as a folder
link, including a link that leads through other links (up to eight hops, as a
loop guard).

Links made from Windows (`mklink`) are stored the other way round: a relative
target stays relative, `X:\...` on the mounted drive becomes `/...`, and
another drive becomes its fstab mount point, or `/mnt/x` when the fstab does
not name it. `installer/test-links.ps1` checks all of this, and awkward names,
on a mounted image in CI.

## Limitations

- Unmount before unplugging a USB drive (`ext4-winfsp unmount`, or Ctrl+C). Both
  flush everything and mark the volume clean. A killed process or a pulled
  stick is treated as a crash: the volume stays dirty with a replayable log and
  the next read/write mount replays it, but the last seconds of writes may be
  lost. Committed metadata reaches its final place in batches (at most 16 MiB
  held), so the log holds the newest changes until then.
- Raw disks need the broker, or elevation. Without the broker the mount process
  has to be elevated. The driver parses MBR/GPT itself and needs the partition
  number.
- The tray tracks only its own mounts in detail. Mounts started from the CLI
  appear by pid: unmountable, but without letter or source. Exiting the tray
  deliberately leaves its mounts running.
- All operations go through one serialized dispatcher thread, because libext2fs
  is not thread-safe.
- POSIX ACLs (`system.posix_acl_access`) are carried along as attributes but not
  interpreted. Windows sees only the owner, group and other mode bits.
- An attribute value has to fit in one block, as on Linux ext4 without the
  `ea_inode` feature. Streams cannot be renamed: WinFsp does not support
  renaming a stream, so Windows refuses before the driver is asked.
- Encrypted (`encrypt`) and casefolded images mount read-only. `fs-verity`
  files are read-only.
- Rare journal setups are limited: the obsolete v1 journal checksum is not
  written (such images fall back to plain synchronous writes with a warning),
  and external journals are not supported. Journals made by current `mke2fs`
  (v2/v3 checksums, or none) are fully supported.

## Tests

```bash
wsl bash tests/images/gen.sh      # build the feature-matrix images
cargo test --workspace            # layout, name mapping, read and write paths
```

The write tests copy an image, run the scripted operations, then `wsl e2fsck
-fn` the result and reopen it. `write_images.rs` also covers journal replay: it
commits a transaction and skips the checkpoint on purpose, then checks that
`e2fsck -fy` recovers both a small file and a 300 KB multi-block file. Run them
after changing anything in `crates/ext4fs`.

## License

GPL-3.0-only. The binary links two GPL-3.0 dependencies (`winfsp-rs`) and LGPL-2.0
`libext2fs` (vendored as a submodule); see `NOTICE`. The effective license of a
distributed binary is therefore GPL-3.0-only.

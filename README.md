# ext4-winfsp

A user-mode **read/write ext4 driver for Windows**, built on
[WinFsp](https://winfsp.dev) and the real e2fsprogs `libext2fs`.

Windows cannot mount ext4. `wsl --mount` takes a whole disk, is awkward with USB
drives and is slow over 9P. `ext4-win` gives an ext4 partition (or an image file)
a real drive letter, in a normal user process: a bug crashes the mount, not the
machine.

```
ext4win list                          # find ext4 partitions on physical disks
ext4win info disk.img                 # superblock, features, mount verdict
ext4win mount disk.img X:             # read/write drive letter
ext4win mount disk.img X: --ro        # read-only
ext4win mount disk.img X: --partition 2   # a partition inside a full-disk image
ext4win mount \\.\G: X:               # a volume/partition handle (no admin needed)
ext4win mount --disk 1 --partition 2 Y:
ext4win unmount                       # stop the running mount (Ctrl+C works too)
```

## Download

Get the installer (`ext4win-setup-<version>.exe`, with its `.sha256`
alongside) from the [latest release](https://github.com/WentTheFox/ext4-winfsp/releases/latest),
or build from source as below. You need Windows 10/11 64-bit and
[WinFsp](https://winfsp.dev) installed (the installer bundles
`winfsp-x64.dll`; the WinFsp driver itself comes from the WinFsp MSI).

## Screenshots

![Tray menu: mounted volume at the top, discovered partitions flat in the menu, and the Hide dotfiles tick](https://raw.githubusercontent.com/WentTheFox/ext4-winfsp/main/docs/assets/tray-menu.png)

![Explorer: the ext4 drive appears as "root (L:)" with the system drive icon and a penguin badge](https://raw.githubusercontent.com/WentTheFox/ext4-winfsp/main/docs/assets/explorer-root-drive.png)

## Status

| Phase | What | State |
|---|---|---|
| 0 | vendored libext2fs builds with MSVC, Rust `io_manager`, `info` | done |
| 1 | read-only mount, directory/file reads, symlinks, disk backend | done |
| 2 | create/write/truncate/rename/delete/mkdir/symlink, dirty-volume model | done |
| 3 | jbd2 transactional writes and replay, batching, read-ahead | done |
| 4 | permissions, xattrs as streams, hard links, installer + broker | done |
| 5 | tray UI and automatic mount at logon | done |

The `ext4fs` crate and its write path are covered by tests that run `e2fsck -fn`
after every scripted operation, on ext2, ext3, ext4, 1 KiB-block, no-64bit,
no-metadata_csum, inline_data, bigalloc and meta_bg images. See
`tests/images/gen.sh` and `crates/ext4fs/tests/`.

## Building

Requirements:

* Rust (stable, MSVC toolchain) and the MSVC build tools,
* **WinFsp** with the *Developer* component, **or** an extracted WinFsp SDK
  (`WINFSP_INSTALL_DIR`),
* for the tests only: WSL or Linux with e2fsprogs ≥ 1.47.

```powershell
# If WinFsp is installed normally, nothing else is needed:
cargo build --release

# If you only extracted the MSI (`msiexec /a winfsp.msi TARGETDIR=...`):
$env:WINFSP_INSTALL_DIR = "C:\path\to\winfsp-sdk"
cargo build --release
```

The WinFsp Rust bindings normally run clang at build time. This project enables
`winfsp-sys`'s committed bindings instead, so **libclang is not required**; the
link arguments are emitted by `crates/ext4-winfsp/build.rs`. The build also
copies `winfsp-x64.dll` next to the binary: the import is delay-loaded and
WinFsp's `bin` directory is not always on `PATH`.

To mount, the WinFsp **driver** must be installed (the MSI installs it; it needs
administrator rights). `ext4win` only links against `winfsp-x64.dll` and talks to
the installed driver.

## Releasing

Releases are driven by [release-please](https://github.com/googleapis/release-please)
from Conventional Commits on `main` (`feat:`, `fix:`, `docs:`, `chore:`, …).
It maintains a release PR that bumps the workspace version in `Cargo.toml`
and updates `CHANGELOG.md`; merging publishes the GitHub Release, and the
installer built and tested by that commit's CI run is attached to it.

## How it works

* **`crates/ext2fs-sys`** — builds the vendored `libext2fs` (e2fsprogs v1.47.4,
  a git submodule) with MSVC from a hand-written `config.h`, a few POSIX shims
  and a handful of source workarounds (documented in
  `crates/ext2fs-sys/patches/README.md`). Bindings are generated once on Linux
  with `scripts/gen-bindings.sh` and committed, and a layout test proves the
  pre-generated (Linux) bindings reproduce the MSVC layout. That is why building
  needs no libclang.

* **`crates/ext4fs`** — a safe wrapper around one `ext2_filsys`:
  * a libext2fs **io_manager written in Rust** over a `Backend` trait
    (image file, raw disk, slice, in-memory). All block I/O goes through it,
    including the negative-`count` reads `openfs.c` uses to read the initial
    superblock.
  * mount-time policy: unknown `incompat` bits refuse; unknown `ro_compat` bits,
    `encrypt`, `casefold` or `verity` downgrade to read-only; `needs_recovery`
    or an unclean superblock refuse a read/write mount until `e2fsck` has run.
  * ext2-style crash safety: a read/write mount clears `EXT2_VALID_FS` and
    flushes the superblock immediately, so a crash forces `e2fsck` on the next
    mount; a clean unmount sets it again.
  * path resolution, directory iteration, file handles, creation, rename
    (including rewriting `..` and parent link counts), unlink and block freeing.

* **`crates/ext4-winfsp`** — the `FileSystemContext` implementation and `ext4win`
  CLI:
  * ext4 names are UTF-8; invalid bytes and Windows-illegal characters map to the
    private-use area (`U+F000 + byte`, the Cygwin/WSL convention), reversibly.
    So do trailing dots and spaces, the first letter of a reserved device name
    (`CON`, `NUL.txt`, `COM1`: on an ordinary path Windows would open the device
    instead of the file) and a real private-use character in that range.
  * ext4 seconds/nanoseconds (including the extra-epoch bits) ↔ FILETIME.
  * inode number = file index; hard link counts are reported.
  * symlinks are `IO_REPARSE_TAG_SYMLINK` reparse points.
  * directories are case-sensitive and case-preserving.
  * FIFOs, sockets and device nodes appear as read-only SYSTEM files.
  * all filesystem operations are serialized through one mutex, because
    libext2fs is not thread-safe.

## Mounting without administrator rights (the broker)

Opening a raw disk needs administrator rights, but the mount has to run in the
user's own session or the drive never appears in their Explorer.  The installer
therefore registers `ext4win-broker`, a small Windows service that does one
job: it opens a *single partition* and duplicates the handle into the
requesting process.  `ext4win mount --disk N --partition P --broker H:` then
runs unprivileged.  What the broker checks, in order:

1. the client is an interactive user, and the process receiving the handle
   belongs to the same user and session as the connection;
2. the disk is not the one holding the Windows system volume;
3. the handle is for the partition device itself, so Windows confines the
   client to that partition's bytes (never the whole disk or its partition
   table);
4. the partition holds an ext2/3/4 superblock; NTFS, BitLocker, swap and the
   like are refused;
5. read/write is granted only for volumes whose UUID is in
   `%ProgramData%\ext4win\rw-allowed.txt`, which only administrators can
   change.  Everyone may mount any ext volume read-only.

```powershell
ext4win-broker trust <uuid>      # as administrator: allow read/write for a volume
ext4win-broker untrust <uuid>
ext4win-broker trusted           # list them
```

The UUID is shown by `ext4win info --disk N --partition P --broker`, and in the
broker's refusal message.  A `LIST` request enumerates every ext partition
(disk, partition, size, UUID, label, trusted, GPT partition name, disk model)
for the tray app; it grants no
handle and skips the system disk.  `OPEN` replies also carry the presented
label (the ext volume label, or the GPT partition name when the filesystem
has none), which is what Explorer shows for the drive instead of a bare
"Local Disk".  Every grant and refusal is written to the Windows
Application event log (source `ext4win-broker`).
`installer/test-broker.ps1` tests all of this against a virtual disk.

## As a fixed drive letter

Windows assigns the partition's own drive letter to the *raw* volume, and an
ext4 filesystem cannot be mounted on a letter that is already taken. To make
the ext4 filesystem itself appear on a drive letter (say `G:`, clickable in
Explorer, like a system drive), free the letter once, from an elevated prompt.

The disk and partition numbers below (`3` and `1`) are examples. Find yours by
looking up the drive letter Windows gave the partition:

```powershell
Get-Partition -DriveLetter G | Select-Object DiskNumber, PartitionNumber
```

or list everything and pick the disk by its size and name:

```powershell
Get-Disk                                   # the Number column is the disk number
Get-Partition -DiskNumber 3                # the PartitionNumber column
```

Check the size and friendly name before continuing, since these commands change
the wrong disk if the number is wrong. Then:

```powershell
Set-Partition -DiskNumber 3 -PartitionNumber 1 -NoDefaultDriveLetter $true
Remove-PartitionAccessPath -DiskNumber 3 -PartitionNumber 1 -AccessPath 'G:\'
```

`diskpart` equivalent: `gpt attributes=0x8000000000000000` then
`remove letter=G`. The GPT attribute stops Windows from taking the letter back
when the stick is replugged. The partition keeps its volume GUID access path,
and `ext4win` can open it even though Windows cannot mount the filesystem (it
falls back to the raw `\Device\HarddiskVolumeN` object:

```powershell
$vol = (Get-Partition -DiskNumber 3 -PartitionNumber 1).AccessPaths[0]
ext4win mount $vol G:
```

For a mount that comes back at every logon, use the tray app instead (next
section): it remembers the volume by UUID and restores it, free letter and
all, without a hand-written launcher.

## Tray app and mounting at logon

`ext4win-tray` (installed next to `ext4win.exe`, with a Start-menu entry)
puts an icon in the notification area. Click it to mount and unmount from a
menu — no terminal, and no administrator rights for disk partitions, because
the mounts it starts go through the broker like the CLI does:

* Every ext2/3/4 partition the broker can see is listed by name right in
  the tray menu (label or GPT partition name, disk model, size, and whether
  read/write is trusted for it). Clicking one mounts it on its remembered
  letter, or the first free letter if it has none (A:, B: and C: are never
  offered). Already-mounted volumes appear at the top of the menu with
  Open/Unmount instead.
* **Mount an image…** picks an image file, then a letter from the same kind
  of menu (with read-only and "remember at logon" choices).
* Volumes mounted from the tray are **remembered by filesystem UUID** in
  `%LOCALAPPDATA%\ext4win\mounts.ini` (image mounts by path), with their
  letter and read-only choice. Disk numbers are kept only as a hint, so a
  stick that lands on a different disk number still mounts.
* In Explorer the drive shows its ext label — or its GPT partition name
  when the filesystem has none, instead of a bare "Local Disk" — and the
  system's own drive icon with a small penguin badge in the corner, so
  ext4 mounts are recognisable at a glance. The icon is composited at
  mount time from the system drive icon on that machine (nothing of
  Microsoft's is shipped) and the badge is removed again on unmount;
  already-open Explorer windows pick the icon up on refresh.
* Dotfiles carry the Windows HIDDEN attribute by default; tick
  **Hide dotfiles (HIDDEN attribute)** off in the tray menu to show them
  normally. The choice (also `hide_dotfiles` under `[settings]` in
  `mounts.ini`) applies to mounts started after the change — remount a
  running volume to change it.

Tick **Start tray at logon** in the menu (an `HKCU\…\Run` entry for the
current user; the installer never sets it, because it runs elevated and a
mount must belong to the interactive session). From then on, each logon the
tray scans for its remembered volumes and mounts the ones present. A volume
whose disk is not plugged in yet shows as "waiting for …" in the tray
tooltip and mounts when the disk arrives; an untrusted-for-write volume
mounts read-only at logon with a balloon tip naming the
`ext4win-broker trust <uuid>` command. Clicking such a volume in the menu
instead asks for administrator approval to trust it (the same command,
elevated), then mounts it read/write; declining offers read-only
explicitly — a manual pick is never silently downgraded. Unmounting a
remembered volume (from the menu, or with `ext4win unmount`) keeps it
unmounted for the rest of the tray session; the next logon restores it
again if its autostart is still ticked. Each volume appears once in the
menu: a detected remembered volume is just its flat row (mounting uses its
remembered letter and read-only choice), a mounted one carries its
**Start automatically at logon** tick and **Forget this volume** in its
top entry, and the *Remembered volumes* section is kept for what is not
represented above — a disk that has not arrived yet, and image mounts.
Forgetting does not unmount.

The tray watches the mounts it started (it is told when each one mounts,
fails, or exits) and reports failures with their reason. Mounts started
from the CLI are listed by pid and can be unmounted from the menu, but
their letter and source are not tracked. **Exit** leaves mounts running —
unmount them from the menu first for a clean stop. Mount output and tray
errors go to `%LOCALAPPDATA%\ext4win\tray.log`.

## Journaling and crash safety

A read/write mount keeps `EXT2_FEATURE_INCOMPAT_RECOVER` set for the whole
session and writes every metadata change as a real JBD2 transaction:

* **Writing** — `crates/ext4fs/src/journal.rs` implements the writer side of the
  JBD2 format (descriptor, data, commit blocks, escape tags, UUID, optional
  v2/v3 checksums). libext2fs has no public API for this, so it is written in
  Rust; **replay** reuses e2fsprogs' own code (`debugfs/journal.c` plus
  `e2fsck/recovery.c` and `revoke.c`, compiled into `ext2fs_journal`), the same
  way fuse2fs does.
* **Commits and checkpoints** — each commit is durable as soon as its log entry
  is written. Writing the blocks to their final places (the checkpoint) is
  deferred and batched, at most 16 MiB held in memory, and the log is only
  emptied when it wraps, when a direct data write would hit a block the log
  still carries, or at unmount. Until then the log, not the disk proper, holds
  the newest metadata, and a crash replays it.
* **Data blocks bypass the log** (ext4's default `data=ordered`): file contents
  go straight to their final blocks, but are flushed before the metadata
  transaction that points at them commits. Block-level metadata (bitmaps, inode
  tables, extent-tree blocks, group descriptors, superblock) is always
  journalled, even when libext2fs writes it from inside a file write.
* **Mount** — a `needs_recovery` volume is replayed instead of refused, so a
  crash, a killed process or an unplugged stick recovers automatically; a
  read-only mount of a recovery-pending volume still refuses.
* **Commit points** — an explicit flush (`FlushFileBuffers`), an unmount, or
  32 MiB of pending work. Handle closes coalesce into at most one commit per
  second, because Windows never promises durability on `close` and one device
  cache drain per file dominates a bulk copy.
* **Clean unmount** empties the log, clears `RECOVER`, sets `EXT2_VALID_FS` and
  flushes the superblock.

## Performance

The I/O path is shaped by cheap-flash behaviour rather than by libext2fs:
a USB stick needs about a millisecond per `WriteFile` regardless of size, stalls
for seconds when a write jumps to a fresh erase block, and a single
`SYNCHRONIZE CACHE` costs milliseconds to seconds. The driver therefore:

* **coalesces block writes** into runs of up to 8 MiB (`io::BlockWriter`); 8 MiB
  of data as 2048 separate 4 KiB writes took 2436 ms on the test stick, the same
  bytes in one call took 87 ms;
* **skips unchanged blocks** — libext2fs rewrites every initialised bitmap on
  each flush, and an in-memory shadow of the last on-disk contents
  (`iomanager::ChannelState::shadow`) makes that comparison free instead of one
  device read per block;
* **reads ahead sequentially** up to 8 MiB, which turns libext2fs' one-block
  `read_blk` calls into large device reads;
* **batches commits** (32 MiB / 1 s) so a bulk copy does not pay a journal flush
  per file.

Measured through the driver on the target stick (4 KiB blocks, 62 GB):

| operation | before | after |
|---|---|---|
| create a small file (create + write + close) | 55.2 s | 64 ms |
| write 1 MiB + close | 72.5 s | 83 ms |
| write 8 MiB + close | — | 190 ms |
| read 8 MiB | — | 110 ms |
| write 128 MiB (1 MiB chunks) | — | 8.3 s (≈16 MB/s; the raw device does ≈36 MB/s) |
| read 128 MiB | — | 1.1 s (≈117 MB/s; raw device ≈126 MB/s) |
| 200 small files | > 600 s (timed out) | 8.9 s, before commit batching was added |

On an SSD image the same build does 200 tiny files in 389 ms (13.4 s before
commit batching), reads at ~1 GB/s and copies at ~35 MB/s (that disk's own write
speed), so the remaining large-file limit is the device, not the driver.

## Permissions, streams and links

**Permissions.** Windows enforces the ext4 owner and mode bits. Each file gets
a security descriptor built from its uid, gid and mode, so a file that is
`0600` and owned by someone else is denied to you, and `icacls`, `takeown` and
Explorer's Security tab turn into chmod and chown. A Windows account is not an
ext4 uid, so a table says who is who:

```powershell
ext4win mount --disk 2 --partition 2 H: --uid 1000 --gid 1000
ext4win mount --disk 2 --partition 2 H: --uid 1000 --uid-map 0=Administrators --uid-map 1001=S-1-5-21-...
```

`--uid` and `--gid` stand for the account that runs the mount (new files get
that owner), and `--uid-map ID=ACCOUNT` (a name or a SID, repeatable) adds
others. Left unset, the mount auto-detects the volume's primary user from
`/etc/passwd` and maps that id (plus 0, so root-owned files stay accessible)
to the mounting account — otherwise the primary user's home directory would
be owned by a synthetic SID and inaccessible even elevated. Ids left out get
SIDs no account has, so only the "other" bits reach them.
`--no-permissions` goes back to showing every file as open to every user.
Dotfiles (names starting with `.`) are marked with the Windows HIDDEN
attribute by default (`--show-dotfiles` turns that off), so they follow
Explorer's hidden-files setting like native dotfiles would.
When the owner and group are one account (a private group, uid 1000 gid 1000)
their entries merge in a Windows ACL, so changing the owner's permissions
leaves the group bits as they were.

**Extended attributes are alternate data streams.** `file:name` is the ext4
attribute `name` of `file` (files and folders):

```powershell
Set-Content H:\work\note.txt -Stream user.origin -Value 'from the laptop'
Get-Item H:\work\note.txt -Stream *      # the file's data, then each attribute
cmd /c copy H:\work\note.txt C:\tmp\    # copies the attributes too
```

An attribute's value has to fit in one block (about 4 KiB, less on a 1 KiB-block
volume), the same limit Linux ext4 has without the `ea_inode` feature; a larger
one fails as "disk full". Streams cannot be renamed, because WinFsp does not
support that; copy the value to the new name and delete the old stream instead.

**Hard links.** WinFsp has no request for creating one, so `mklink /H` and
`fsutil hardlink create` cannot reach this filesystem. Ask the running mount
instead:

```powershell
ext4win link H:\data\report.pdf H:\data\report-copy.pdf
```

Both names must be on the same mount; folders cannot be linked. Existing hard
links are reported and kept, and deleting one name keeps the data until the
last goes.

**Symlinks.** Windows is told where a link points in its own terms, because
ext4 stores the text exactly as `ln -s` was given it. A relative link keeps its
meaning (`/` becomes `\`). An absolute link is placed using the volume's own
`/etc/fstab`: a path under an NTFS, FAT or exFAT mount leads to that drive (the
volume is found by UUID or label, so `/mnt/d` is only D: if the fstab says so),
a bind mount leads where the bind points, and anything else is on this volume
(so the drive must be mounted on a drive letter for those to resolve). Links to
other machines (sshfs and the like) cannot be followed. A link to a folder is
shown as a folder link, including a link that leads through other links (up to
eight hops, as a loop guard). Links made from Windows (`mklink`) are stored the
other way round: a relative target stays relative, `X:\...` on the mounted
drive becomes `/...`, and another drive becomes its fstab mount point, or
`/mnt/x` when the fstab does not name it. `installer/test-links.ps1` checks all
of this, and awkward names, on a mounted image in CI.

## Limitations

* **Unmount before unplugging a USB drive** (`ext4win unmount`, or Ctrl+C). Both
  flush everything and mark the volume clean. A killed process or a pulled
  stick is treated as a crash: the volume stays marked dirty with a replayable
  log and the next read/write mount replays it, but the last seconds of writes
  may be lost. Committed metadata reaches its final place in batches (at most
  16 MiB held), so the log, not the disk proper, holds the newest changes until
  then.
* **Raw disks need the broker, or elevation.** The privileged broker (see above)
  lets a normal user mount a partition; without it the mount process has to be
  elevated. The driver parses MBR/GPT itself and needs the partition number.
* **The tray tracks only its own mounts in detail.** Mounts started from the
  CLI appear by pid (unmountable, but without letter or source), and exiting
  the tray deliberately leaves its mounts running.
* All operations go through one serialized dispatcher thread, because libext2fs
  is not thread-safe.
* POSIX ACLs (`system.posix_acl_access`) are carried along as attributes but not
  interpreted: Windows sees only the owner, group and other mode bits.
* An attribute value has to fit in one block, as on Linux ext4 without the
  `ea_inode` feature. Streams cannot be renamed: WinFsp does not support
  renaming a stream, so Windows refuses before the driver is asked.
* Encrypted (`encrypt`) and casefolded images mount read-only; `fs-verity`
  files are read-only.
* Rare journal setups: the obsolete v1 journal checksum is not written (such
  images fall back to plain synchronous writes with a warning), and external
  journals are not supported. Journals made by current `mke2fs` (v2/v3
  checksums, or none) are fully supported.

## Tests

```bash
wsl bash tests/images/gen.sh      # build the feature-matrix images
cargo test --workspace            # layout, name mapping, read and write paths
```

The write tests copy an image, run the scripted operations, then
`wsl e2fsck -fn` the result and reopen it. `write_images.rs` also covers journal
replay: it commits a transaction and skips the checkpoint on purpose, then
checks that `e2fsck -fy` recovers both a small file and a 300 KB multi-block
file. Run them after changing anything in `crates/ext4fs`.

## License

GPL-3.0-only. The binary links two GPL-3.0 dependencies (`winfsp-rs`) and
LGPL-2.0 `libext2fs` (vendored as a submodule); see `NOTICE`. The effective
license of a distributed binary is therefore GPL-3.0-only.

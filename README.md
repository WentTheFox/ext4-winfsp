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
ext4win mount \\.\G: X:               # a volume/partition handle (no admin needed)
ext4win mount --disk 1 --partition 2 Y:
ext4win unmount                       # stop the running mount (Ctrl+C works too)
```

## Status

| Phase | What | State |
|---|---|---|
| 0 | vendored libext2fs builds with MSVC, Rust `io_manager`, `info` | done |
| 1 | read-only mount, directory/file reads, symlinks, disk backend | done |
| 2 | create/write/truncate/rename/delete/mkdir/symlink, dirty-volume model | done |
| 3 | block cache, >1 dispatcher thread, packaging | partial (serialized single-threaded dispatcher; no cache yet) |
| 4 | jbd2 transactional writes, xattrs as streams, installer | not started |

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
  * ext4 seconds/nanoseconds (including the extra-epoch bits) ↔ FILETIME.
  * inode number = file index; hard link counts are reported.
  * symlinks are `IO_REPARSE_TAG_SYMLINK` reparse points.
  * directories are case-sensitive and case-preserving.
  * FIFOs, sockets and device nodes appear as read-only SYSTEM files.
  * all filesystem operations are serialized through one mutex, because
    libext2fs is not thread-safe.

## As a fixed drive letter

Windows assigns the partition's own drive letter to the *raw* volume, and an
ext4 filesystem cannot be mounted on a letter that is already taken. To make
the ext4 filesystem itself appear as `G:` (clickable in Explorer, like a system
drive), free the letter once, from an elevated prompt:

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

For a logon mount, put a hidden launcher in `shell:startup` that resolves the
volume by disk serial and runs the command above; `ext4win unmount` (no
arguments) stops it again.

## Limitations (v1)

* **No transaction/journal writes.** Metadata is written in place; a crash can
  leave the filesystem needing `e2fsck`, which the driver forces by leaving the
  volume marked dirty. Journal replay is not implemented.
* **ACLs are not synthesized.** `get_security_by_name` returns a zero-length
  descriptor, which makes WinFsp skip access checks. `--uid`/`--gid` only set
  ownership of newly created files.
* `--uid-map` is not implemented yet.
* Encrypted (`encrypt`) and casefolded images mount read-only; `fs-verity`
  files are read-only.
* Hard-link creation is not exposed (WinFsp has no API for it); existing hard
  links are reported correctly and preserved.
* xattrs are preserved untouched but not exposed as alternate data streams.
* The raw-disk backend needs an elevated process and a partition number; the
  driver parses MBR/GPT itself. A single partition can instead be passed as a
  volume handle (`\\.\G:`), which Windows lets the interactive user open
  without elevation; the driver then does read-modify-write for the unaligned
  metadata writes raw volumes reject.
* `ext4win unmount` (or `unmount <pid>`) stops a mount through a named event;
  Ctrl+C also stops it. Both flush everything and mark the volume clean. If the
  process is killed instead, the volume stays marked dirty and the next
  read/write mount requires `e2fsck` first. **Unmount before unplugging a USB
  drive**: pulling a mounted filesystem is treated as a crash.
* Performance is modest: one serialized dispatcher thread and no block cache.

## Tests

```bash
wsl bash tests/images/gen.sh      # build the feature-matrix images
cargo test --workspace            # layout, name mapping, read and write paths
```

The write tests copy an image, run the scripted operations, then
`wsl e2fsck -fn` the result and reopen it. Run them after changing anything in
`crates/ext4fs`.

## License

GPL-3.0-only. The binary links two GPL-3.0 dependencies (`winfsp-rs`) and
LGPL-2.0 `libext2fs` (vendored as a submodule); see `NOTICE`. The effective
license of a distributed binary is therefore GPL-3.0-only.

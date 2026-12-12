# Performance tracking

`crates/ext4bench` times the filesystem layer (lookups, listings, create,
unlink, rename, small and large file I/O, mount) on an in-memory copy of
`tests/images/bench.img.gz`.  No disk, WSL or WinFsp is involved, so a result
depends only on the code and the machine.  Each workload runs on a fresh image
and the best of N runs is kept.

```
cargo run --release -p ext4bench -- --repeat 5 --label my-change > new.json
python scripts/bench-compare.py compare old.json new.json
```

Results are only comparable on the same machine.  To measure a change, build
the benchmark at both commits (it uses only the public `ext4fs` API, so copy
`crates/ext4bench` and the image into a worktree of the older commit).

* `bench/results/` holds results worth keeping, named `date-commit-what`.
  The first pair measures the directory name cache: lookups in a 5,000-entry
  directory went from 56 us to 0.13 us and opening small files from 12.6 to
  1.0 us.
* CI runs the benchmark on every push, prints a comparison against the
  previous run in the job summary, and fails the build only if something is
  more than twice as slow (shared runners are noisy).  Runs on `main` are
  appended to `history.jsonl` on the `bench-history` branch, one line per
  commit.

## Finding where a real mount spends its time

`ext4bench` measures the filesystem layer in memory.  Three more tools in the
same crate, plus a driver switch, cover the rest:

* `walk IMAGE START_DIR [MAX_DIRS]` walks part of a real image through the
  filesystem layer the way the driver does and counts device reads.  This
  found that a file in a deep directory cost 72 device reads and 1 MB of
  traffic before the block cache (now 0.2 reads, 13 KB).
* `winwalk ROOT [MAX_DIRS] [MAX_SECONDS]` walks a *mounted* drive natively and
  splits wall time into listing, opening and reading.
* `mkfiles OUT.img [FILES]` builds an image of many small files for a mount
  that needs no real disk.
* `EXT4_WINFSP_STATS=<seconds> ext4-winfsp mount ...` prints, on stderr every
  interval, what Windows asked for, what reached the device, how busy it was,
  and the time spent inside each driver handler and waiting for the lock.

On the real 460 GB disk (a spinning drive: a random read costs 5.5 ms for
4 KB or 64 KB alike) the first 5,000 directories (56,896 files) took 560 s
before the block cache and 289 s after.  What remains is not the driver: the
device is 3% busy, the driver spends about 0.25 ms per file, yet each open
takes about 3 ms as seen from the client, against 0.9 ms on a small cached
image and 6.6 ms for never-opened files on plain NTFS.  That points at
Windows (on-access scanning or the I/O stack), not at ext4-winfsp.

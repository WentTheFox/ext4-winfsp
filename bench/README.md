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

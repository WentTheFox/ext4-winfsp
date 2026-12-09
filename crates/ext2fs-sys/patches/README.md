# Build-time patches to e2fsprogs

`libext2fs` is built unmodified from the pinned submodule wherever possible.
The `cc` build script copies each compiled C file and each header into
`OUT_DIR` first and applies the small textual substitutions listed in
`SOURCE_PATCHES` in `crates/ext2fs-sys/build.rs`.  The vendor tree is never
written to.

This keeps the changes reviewable as a table instead of maintaining hundreds of
lines of duplicated source.

| Patch | Files | Why |
|---|---|---|
| `", a...)"` → `", ...)"` | alloc.c, fallocate.c, punch.c (and any other DEBUG helper) | GNU named variadic macro parameters; MSVC only understands `...`.  These are all inside `dbg_printf` helpers. |
| `#define EXT2_QSORT_TYPE int __cdecl` → `int` | ext2fs.h | MSVC's C parser rejects a calling convention between the return type and a function-pointer declarator inside a parameter list.  `cdecl` is already the default. |
| remove `#include "e2p/e2p.h"` | mkjournal.c | Provides `ext2fs_zero_blocks2()`, which the allocator needs, but includes lib/e2p only for debugfs helpers we do not build. |
| remove `#include <arpa/inet.h>` | jfs_compat.h | Included unconditionally by the kernel journal header, but every byte-order helper in that header is redefined in terms of `ext2fs_cpu_to_*`. |

## Other things that are *not* patches

* `include/config.h` is a hand-written replacement for the `configure` output.
* `generated/ext2fs/ext2_types.h` spells the fixed-width types directly
  because the generated one uses GCC's `__signed__`.
* `generated/ext2fs/{ext2_err.h,ext2_err.c}` and
  `generated/ext2fs/crc32c_table.h` are generated once by
  `scripts/gen-bindings.sh` and committed.
* `shim/` supplies MSVC versions of `<unistd.h>`, `<sys/time.h>` and a few
  missing libc calls.
* `crates/ext2fs-sys/src/bindings.rs` is generated on Linux and committed; see
  `scripts/gen-bindings.sh` and `tests/layout.rs` for why that is safe.

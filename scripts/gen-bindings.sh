#!/usr/bin/env bash
# Regenerate crates/ext2fs-sys/src/bindings.rs.
#
# Run this in WSL (or on Linux) from the repository root.  It needs `bindgen`
# and libclang; the resulting file is committed so that normal builds only
# need a C compiler.
#
# The bindings are generated with *Linux* headers, but that does not matter:
# every struct field has an explicit fixed-width type or a C `long`/`unsigned
# long`, which bindgen maps to `c_long`/`c_ulong`; Rust's repr(C) layout rules
# then reproduce the MSVC layout exactly.  Layout tests are therefore disabled
# here and replaced by `crates/ext2fs-sys/tests/layout.rs`, which compares the
# Rust view against the C compiler's own view.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$(pwd)
out=crates/ext2fs-sys/src/bindings.rs

bindgen crates/ext2fs-sys/bindgen-wrapper.h \
    --output "$out" \
    --no-layout-tests \
    --no-prepend-enum-name \
    --with-derive-default \
    --use-core \
    -- \
    -DHAVE_CONFIG_H=1 \
    -I"$root/crates/ext2fs-sys/generated" \
    -I"$root/crates/ext2fs-sys/include" \
    -I"$root/vendor/e2fsprogs/lib" \
    -I"$root/vendor/e2fsprogs/lib/ext2fs" \
    -I"$root/vendor/e2fsprogs/lib/et"

# Keep the file self-contained: it is included from src/lib.rs, not compiled
# as a separate crate.
echo "regenerated $out ($(wc -l < "$out") lines)"

# MSVC's time_t is always 64-bit, while `long` is 32-bit.  Clang on Linux
# resolves time_t to long, so fix the alias up after generation.
sed -i 's/pub type __time_t = ::core::ffi::c_long;/pub type __time_t = i64; \/* MSVC: time_t is 64-bit even though long is 32-bit *\//' "$out"

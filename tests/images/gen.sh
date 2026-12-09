#!/usr/bin/env bash
# Generate the ext4 test images.  Run from the repository root with:
#
#     wsl bash tests/images/gen.sh
#
# or on any Linux box.  Requires e2fsprogs >= 1.47 (mke2fs with -d).
#
# Output: tests/images/generated/*.img plus manifest.txt
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
out="$here/generated"
rm -rf "$out"
mkdir -p "$out"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

mke2fs_v=$(mke2fs -V 2>&1 | sed -n 1p || true)
echo "using: $mke2fs_v"

image() {
    local name=$1 size=$2; shift 2
    truncate -s "$size" "$out/$name.img"
    mke2fs -q -F "$@" "$out/$name.img"
    printf '%-24s %s\n' "$name" "$(dumpe2fs -h "$out/$name.img" 2>/dev/null | grep -E '^Filesystem features:' | cut -d: -f2- | xargs)"
}

# One image per feature set the driver claims to handle.
image default        64M -t ext4
image no-metadata-csum 64M -t ext4 -O ^metadata_csum
image no-64bit       64M -t ext4 -O ^64bit
image ext3           64M -t ext3
image ext2           32M -t ext2
image block-1k       64M -t ext4 -b 1024
image block-4k       64M -t ext4 -b 4096
image inline-data    64M -t ext4 -O inline_data
image casefold       64M -t ext4 -O casefold
image bigalloc       128M -t ext4 -O bigalloc -C 16384
image meta-bg        64M -t ext4 -O meta_bg,^resize_inode

# A directory with awkward but legal content, populated with mke2fs -d.
content="$tmp/content"
mkdir -p "$content/subdir/nested" "$content/empty" "$content/unicode"
printf 'hello from Linux\n' > "$content/hello.txt"
printf 'nested\n' > "$content/subdir/nested/deep.txt"
head -c 100000 /dev/urandom > "$content/subdir/data.bin"
ln "$content/hello.txt" "$content/hardlink.txt"
ln -s hello.txt "$content/rel-symlink"
ln -s /etc/hostname "$content/abs-symlink"
ln -s "$(printf 'a%.0s' $(seq 1 100))" "$content/long-symlink"
printf '' > "$content/empty-file"
# Sparse file: 1 MiB hole with data at both ends.
dd if=/dev/zero of="$content/sparse.bin" bs=1 count=0 seek=1048576 status=none
printf 'start' | dd of="$content/sparse.bin" bs=1 seek=0 conv=notrunc status=none
printf 'end' | dd of="$content/sparse.bin" bs=1 seek=1048573 conv=notrunc status=none
# Unicode, a name with a space/dot at the end, and an invalid-UTF-8 name.
printf 'unicode\n' > "$content/unicode/héllo-✔.txt"
printf 'trailing\n' > "$content/trailing space. "
python3 - "$content" <<'PY'
import os, sys
root = sys.argv[1].encode()
name = b"invalid-\xff-name"
with open(os.path.join(root, name), "wb") as f:
    f.write(b"invalid utf8 name\n")
PY
chmod 640 "$content/hello.txt"
chmod 755 "$content/subdir"
chmod 444 "$content/subdir/nested/deep.txt"
touch -d '2020-02-29 12:34:56.123456789' "$content/hello.txt"
touch -d '2021-01-01 00:00:00' "$content/subdir"

image linux-content 64M -t ext4 -d "$content"

# Manifest: mode, size, mtime (ns), sha256, path.  Symlinks record the target.
(
    cd "$content"
    find . -mindepth 1 -printf '%y %m %s %T@ %p\0' |
    while IFS= read -r -d '' line; do
        type=${line%% *}; rest=${line#* }
        mode=${rest%% *}; rest=${rest#* }
        size=${rest%% *}; rest=${rest#* }
        mtime=${rest%% *}; path=${rest#* }
        if [ "$type" = l ]; then
            sum="-> $(readlink "$path")"
        elif [ "$type" = f ]; then
            sum=$(sha256sum "$path" | cut -d' ' -f1)
        else
            sum="-"
        fi
        printf '%s %s %s %s %s %s\n' "$type" "$mode" "$size" "$mtime" "$sum" "$path"
    done
) | LC_ALL=C sort > "$out/linux-content.manifest"

echo
echo "wrote $(ls "$out"/*.img | wc -l) images and a manifest to $out"


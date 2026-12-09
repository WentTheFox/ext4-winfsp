use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Source-level workarounds applied to the vendored tree on the way into the
/// compiler.  Each entry is (original, replacement) and applies to every
/// compiled C file.  See `patches/README.md` for why each one is needed.
const SOURCE_PATCHES: &[(&str, &str)] = &[
    // GNU named variadic macro parameters (`#define f(fmt, args...)`) are not
    // understood by MSVC.  Only used in dbg_printf() helpers for DEBUG builds.
    (", a...)", ", ...)"),
    // mkjournal.c provides ext2fs_zero_blocks2(), which alloc.c and friends
    // need even when we never create a journal.  It includes lib/e2p only for
    // debugfs helpers, which we do not build.
    ("#include \"e2p/e2p.h\"", "/* e2p not needed here */"),
    // jfs_compat.h includes arpa/inet.h unconditionally, but all of its
    // byte-order helpers are redefined in terms of ext2fs_cpu_to_* below.
    ("#include <arpa/inet.h>", "/* arpa/inet.h not needed */"),
    // MSVC's C parser does not accept a calling convention between the return
    // type and a function-pointer declarator (`int __cdecl (*fp)(void)`); the
    // default convention is already cdecl, so spelling it out is unnecessary.
    (
        "#define EXT2_QSORT_TYPE int __cdecl",
        "#define EXT2_QSORT_TYPE int",
    ),
    // debugfs/journal.c and e2fsck/jfs_user.h include libblkid for the
    // external-journal case, which this build cannot use (no libblkid); the
    // branch itself is patched out below.
    ("#include \"blkid/blkid.h\"", "/* blkid.h not needed */"),
    ("#include \"blkid.h\"", "/* blkid.h not needed */"),
    // kernel-jbd.h gates its debug macro on __STDC__, which MSVC does not
    // define, and then uses the GNU `printk(f, ## a)` extension.  Neither is
    // needed: journal debugging is off (journal_enable_debug is -1).
    ("#ifdef __STDC__", "#if 1"),
    ("printk (f, ## a);", "printk (f);"),
    // MSVC spells the alignment operator __alignof, without the trailing
    // underscores.
    ("__alignof__(struct __struct)", "__alignof(struct __struct)"),
    // debugfs/journal.c can load a journal from a separate device, which needs
    // libblkid.  This build only ever sees an in-inode journal, so drop that
    // branch (the file still compiles, `ext_journal` just stays zero).
    (
        "	} else {\n		ext_journal = 1;\n		if (!fs->journal_name) {\n			char uuid[37];\n			blkid_cache blkid;\n\n			blkid_get_cache(&blkid, NULL);\n			uuid_unparse(sb->s_journal_uuid, uuid);\n			fs->journal_name = blkid_get_devname(blkid,\n							      \"UUID\", uuid);\n			if (!fs->journal_name)\n				fs->journal_name = blkid_devno_to_devname(sb->s_journal_dev);\n			blkid_put_cache(blkid);\n		}\n		journal_name = fs->journal_name;\n\n		if (!journal_name) {\n			retval = EXT2_ET_LOAD_EXT_JOURNAL;\n			goto errout;\n		}\n\n		jfs_debug(1, \"Using journal file %s\\n\", journal_name);\n		io_ptr = unix_io_manager;\n	}\n",
        "	} else {\n		/* External journals are not supported by this build. */\n		retval = EXT2_ET_LOAD_EXT_JOURNAL;\n		goto errout;\n	}\n",
    ),
];

/// C sources from lib/ext2fs that make up the part of the library the driver
/// needs.  The list is the e2fsprogs `OBJS` list minus:
///
///   * test programs (tst_*.c),
///   * the POSIX/NT-native io managers (unix_io.c, nt_io.c) - we supply our
///     own io_manager from Rust,
///   * optional io managers that pull in other libraries (sparse_io.c,
///     qcow2.c, tdb.c) or that we simply do not need (imager.c, undo_io.c,
///     test_io.c, inode_io.c),
///   * debugfs/e2fsck-only helpers (dosio.c, swapfs.c is kept).
const EXT2FS_SOURCES: &[&str] = &[
    "alloc.c",
    "alloc_sb.c",
    "alloc_stats.c",
    "alloc_tables.c",
    "atexit.c",
    "badblocks.c",
    "bb_compat.c",
    "bb_inode.c",
    "bitmaps.c",
    "bitops.c",
    "blkmap64_ba.c",
    "blkmap64_rb.c",
    "blknum.c",
    "block.c",
    "bmap.c",
    "brel_ma.c",
    "check_desc.c",
    "closefs.c",
    "crc16.c",
    "crc32c.c",
    "csum.c",
    "dblist.c",
    "dblist_dir.c",
    "digest_encode.c",
    "dirblock.c",
    "dirhash.c",
    "dir_iterate.c",
    "dupfs.c",
    "expanddir.c",
    "ext_attr.c",
    "extent.c",
    "fallocate.c",
    "fileio.c",
    "flushb.c",
    "freefs.c",
    "gen_bitmap.c",
    "gen_bitmap64.c",
    "get_num_dirs.c",
    "getenv.c",
    "getsectsize.c",
    "getsize.c",
    "hashmap.c",
    "i_block.c",
    "icount.c",
    "ind_block.c",
    "initialize.c",
    "inline.c",
    "inline_data.c",
    "inode.c",
    "io_manager.c",
    "ismounted.c",
    "link.c",
    "llseek.c",
    "lookup.c",
    "mkdir.c",
    "mkjournal.c",
    "mmp.c",
    "namei.c",
    "native.c",
    "newdir.c",
    "nls_utf8.c",
    "openfs.c",
    "orphan.c",
    "progress.c",
    "punch.c",
    "read_bb.c",
    "read_bb_file.c",
    "res_gdt.c",
    "rw_bitmaps.c",
    "sha256.c",
    "sha512.c",
    "symlink.c",
    "unlink.c",
    "valid_blk.c",
    "version.c",
    "write_bb_file.c",
    "rbtree.c",
];

const ET_SOURCES: &[&str] = &[
    "com_err.c",
    "com_right.c",
    "error_message.c",
    "et_name.c",
    "init_et.c",
    "vfprintf.c",
];

/// Sources that live outside lib/ext2fs but are needed for journal replay.
/// e2fsprogs builds these into fuse2fs (see misc/Makefile.in) and debugfs, so
/// they only ever consumed the public libext2fs API.
const JOURNAL_SOURCES: &[(&str, &str)] = &[
    ("debugfs", "journal.c"),
    ("e2fsck", "recovery.c"),
    ("e2fsck", "revoke.c"),
];

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let crate_dir = manifest_dir.clone();
    let vendor = manifest_dir
        .join("..")
        .join("..")
        .join("vendor")
        .join("e2fsprogs");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=shim");
    println!("cargo:rerun-if-changed=include");
    println!("cargo:rerun-if-changed=generated");
    for src in EXT2FS_SOURCES.iter().chain(ET_SOURCES.iter()) {
        println!(
            "cargo:rerun-if-changed={}",
            vendor.join("lib").join("ext2fs").join(src).display()
        );
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let patched = out_dir.join("patched");
    let headers = out_dir.join("headers");
    fs::create_dir_all(&patched).unwrap();
    fs::create_dir_all(&headers).unwrap();
    stage_headers(&vendor, &headers);
    // These two headers are included with `"..."` from the copied .c files, so
    // putting patched copies next to them shadows the vendor versions.
    for (dir, name) in [("e2fsck", "jfs_user.h"), ("debugfs", "journal.h")] {
        let src = vendor.join(dir).join(name);
        let mut data = normalize_newlines(&fs::read(&src).unwrap());
        for (from, to) in SOURCE_PATCHES {
            data = replace_bytes(&data, from.as_bytes(), to.as_bytes());
        }
        fs::write(patched.join(name), data).unwrap();
    }

    let mut build = cc::Build::new();
    build
        .include(&patched)
        .include(manifest_dir.join("generated"))
        .include(manifest_dir.join("generated").join("ext2fs"))
        .include(&headers)
        .include(headers.join("ext2fs"))
        .include(headers.join("et"))
        .include(manifest_dir.join("include"))
        .include(manifest_dir.join("shim"))
        .include(vendor.join("lib"))
        .include(vendor.join("lib").join("ext2fs"))
        .include(vendor.join("lib").join("et"))
        .include(&vendor)
        .define("HAVE_CONFIG_H", None)
        .define("_CRT_SECURE_NO_WARNINGS", None)
        .define("_CRT_NONSTDC_NO_DEPRECATE", None)
        .define("_FILE_OFFSET_BITS", "64")
        .warnings(false)
        .extra_warnings(false)
        .flag_if_supported("/std:c17")
        .flag(format!(
            "/FI{}",
            crate_dir.join("include").join("config.h").display()
        ))
        // MSVC otherwise warns about nonstandard extensions we rely on
        .flag_if_supported("/wd4996");

    // e2fsprogs assumes `long` is pointer sized in a handful of printf
    // format strings; there is no supported way to make MSVC agree, so the
    // affected sites are compiled with warnings disabled and audited.

    for src in EXT2FS_SOURCES {
        let file = patch_source(&vendor.join("lib").join("ext2fs").join(src), &patched);
        build.file(file);
    }
    build.file(patch_source(
        &manifest_dir
            .join("generated")
            .join("ext2fs")
            .join("ext2_err.c"),
        &patched,
    ));
    for src in ET_SOURCES {
        let file = patch_source(&vendor.join("lib").join("et").join(src), &patched);
        build.file(file);
    }
    build.file(manifest_dir.join("shim").join("shim.c"));

    build.compile("ext2fs");

    // Journal replay.  e2fsprogs compiles these three files with -DDEBUGFS
    // (debugfs/Makefile.in), which selects the userspace jfs_users.h shims;
    // keeping them in their own archive keeps that define away from the main
    // library.
    let mut journal = cc::Build::new();
    journal
        .include(&patched)
        .include(manifest_dir.join("generated"))
        .include(manifest_dir.join("generated").join("ext2fs"))
        .include(&headers)
        .include(headers.join("ext2fs"))
        .include(headers.join("et"))
        .include(manifest_dir.join("include"))
        .include(manifest_dir.join("shim"))
        .include(vendor.join("lib"))
        .include(vendor.join("lib").join("ext2fs"))
        .include(vendor.join("lib").join("et"))
        .include(vendor.join("e2fsck"))
        .include(vendor.join("debugfs"))
        .include(&vendor)
        .define("HAVE_CONFIG_H", None)
        .define("DEBUGFS", None)
        .define("_CRT_SECURE_NO_WARNINGS", None)
        .define("_CRT_NONSTDC_NO_DEPRECATE", None)
        .define("_FILE_OFFSET_BITS", "64")
        .warnings(false)
        .extra_warnings(false)
        .flag_if_supported("/std:c17")
        .flag(format!(
            "/FI{}",
            crate_dir.join("include").join("config.h").display()
        ))
        .flag_if_supported("/wd4996");
    for (dir, src) in JOURNAL_SOURCES {
        let file = patch_source(&vendor.join(dir).join(src), &patched);
        journal.file(file);
    }
    journal.compile("ext2fs_journal");

    println!("cargo:include={}", vendor.join("lib").display());
}

/// Copy `src` into `out_dir`, applying [`SOURCE_PATCHES`], and return the copy.
/// Copying also keeps the vendor tree (a git submodule) read-only.
fn patch_source(src: &Path, out_dir: &Path) -> PathBuf {
    let mut patched = normalize_newlines(&fs::read(src).unwrap_or_else(|e| {
        panic!("cannot read {}: {e}", src.display());
    }));
    for (from, to) in SOURCE_PATCHES {
        patched = replace_bytes(&patched, from.as_bytes(), to.as_bytes());
    }
    // The external-journal branch is patched out because this build has no
    // libblkid.  Fail loudly if the pattern ever stops matching (it is
    // multi-line, so a CRLF checkout used to slip through and only fail later
    // in cl.exe).
    if src.file_name().and_then(|n| n.to_str()) == Some("journal.c") {
        assert!(
            !String::from_utf8_lossy(&patched).contains("blkid_cache"),
            "the external-journal patch no longer applies to {}",
            src.display()
        );
    }
    let dst = out_dir.join(src.file_name().unwrap());
    fs::write(&dst, patched).unwrap_or_else(|e| {
        panic!("cannot write {}: {e}", dst.display());
    });
    dst
}

/// Rewrite CRLF to LF.  Submodules are checked out with the runner's
/// `core.autocrlf`, and several patches are multi-line literals.
fn normalize_newlines(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i] == b'\r' && data.get(i + 1) == Some(&b'\n') {
            i += 1;
            continue;
        }
        out.push(data[i]);
        i += 1;
    }
    out
}

fn replace_bytes(haystack: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(haystack.len());
    let mut i = 0;
    while i < haystack.len() {
        if haystack[i..].starts_with(from) {
            out.extend_from_slice(to);
            i += from.len();
        } else {
            out.push(haystack[i]);
            i += 1;
        }
    }
    out
}

/// Copy the public headers of libext2fs and lib/et into `dst`, applying
/// [`SOURCE_PATCHES`], and preserving the `ext2fs/` and `et/` include layout
/// the sources expect.  The staged copies shadow the vendor headers because
/// `dst` comes first on the include path.
fn stage_headers(vendor: &Path, dst: &Path) {
    for (src_dir, sub) in [
        (vendor.join("lib").join("ext2fs"), "ext2fs"),
        (vendor.join("lib").join("et"), "et"),
    ] {
        let out_dir = dst.join(sub);
        fs::create_dir_all(&out_dir).unwrap();
        for entry in fs::read_dir(&src_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("h") {
                continue;
            }
            let mut data = fs::read(&path).unwrap();
            for (from, to) in SOURCE_PATCHES {
                data = replace_bytes(&data, from.as_bytes(), to.as_bytes());
            }
            fs::write(out_dir.join(path.file_name().unwrap()), data).unwrap();
        }
    }
}

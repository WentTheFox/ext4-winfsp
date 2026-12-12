//! Translation between the ext4 on-disk world and what WinFsp/Windows expects:
//! names, timestamps, attributes and reparse points.

use crate::fstab::{LinkMap, Location};
use ext4fs::Inode;
use widestring::{U16CStr, U16CString};

use winfsp::filesystem::FileInfo;

/// Windows forbids these characters in a file name.  `/` and NUL cannot occur
/// in an ext4 directory entry, but `\` and friends can.  Only ASCII can be
/// illegal: testing a truncated code point would flag, say, U+013A (`\u{13a}`)
/// because its low byte is a colon.
fn is_windows_illegal(c: u32) -> bool {
    c < 0x80
        && (matches!(
            c as u8,
            b'\\' | b':' | b'*' | b'?' | b'"' | b'<' | b'>' | b'|'
        ) || c < 0x20
            || c == 0x7f)
}

const PUA_BASE: u32 = 0xF000;

/// Map one ext4 name byte to a UTF-16 unit, using the private-use area for
/// bytes that are not valid UTF-8 and for characters Windows cannot store.
fn escape_byte(b: u8) -> u16 {
    (PUA_BASE + b as u32) as u16
}

/// Append one character of a valid-UTF-8 name.
///
/// A real private-use character from U+F000 to U+F0FF would read as an escape
/// (and open the wrong file), so it is escaped itself, byte by byte.
fn push_char(out: &mut Vec<u16>, ch: char) {
    let cp = ch as u32;
    if (PUA_BASE..=PUA_BASE + 0xFF).contains(&cp) {
        let mut buf = [0u8; 4];
        out.extend(ch.encode_utf8(&mut buf).bytes().map(escape_byte));
    } else if is_windows_illegal(cp) {
        out.push(escape_byte(cp as u8));
    } else {
        let mut buf = [0u16; 2];
        out.extend_from_slice(ch.encode_utf16(&mut buf));
    }
}

/// Device names Windows reserves, with or without an extension (`CON.txt`).
fn is_reserved_device(base: &[u16]) -> bool {
    let upper: String = base
        .iter()
        .map(|&u| char::from_u32(u as u32).unwrap_or('?').to_ascii_uppercase())
        .collect();
    let upper = upper.trim_end_matches(' ');
    if matches!(upper, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return true;
    }
    // COM1-9 and LPT1-9, which Windows also reads with a superscript digit.
    let mut chars = upper.chars();
    let head: String = chars.by_ref().take(3).collect();
    matches!(head.as_str(), "COM" | "LPT")
        && matches!(
            chars.next(),
            Some('1'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}')
        )
        && chars.next().is_none()
}

/// Convert an ext4 directory-entry name into a UTF-16 name Windows can use.
///
/// The mapping is reversible (`name_to_ext4` undoes it): bytes that are not
/// UTF-8, characters Windows forbids, trailing dots and spaces, reserved device
/// names and look-alike private-use characters all become `U+F000 + byte`.
pub fn name_from_ext4(name: &[u8]) -> Vec<u16> {
    let mut out = Vec::with_capacity(name.len());
    let mut rest = name;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                s.chars().for_each(|ch| push_char(&mut out, ch));
                break;
            }
            Err(e) => {
                let valid = e.valid_up_to();
                std::str::from_utf8(&rest[..valid])
                    .unwrap()
                    .chars()
                    .for_each(|ch| push_char(&mut out, ch));
                // Escape the first invalid byte, then continue after it.
                out.push(escape_byte(rest[valid]));
                rest = &rest[valid + 1..];
            }
        }
    }

    // Windows silently strips trailing dots and spaces, so escape them.
    for unit in out.iter_mut().rev() {
        match *unit as u32 {
            0x2E | 0x20 => *unit = escape_byte(*unit as u8),
            _ => break,
        }
    }

    // `CON`, `NUL.txt`, ... open the device, not the file, on any ordinary
    // path.  Every such name starts with an ASCII letter, so escaping that
    // letter is exact and reversible.
    let base_end = out.iter().position(|&u| u == 0x2E).unwrap_or(out.len());
    if is_reserved_device(&out[..base_end]) {
        out[0] = escape_byte(out[0] as u8);
    }
    out
}

/// Convert a WinFsp name back into ext4 bytes.
pub fn name_to_ext4(wide: &U16CStr) -> Vec<u8> {
    units_to_ext4(wide.as_slice())
}

/// Convert a UTF-16 code unit slice (without a NUL terminator) to ext4 bytes.
///
/// WinFsp path components are plain slices, not C strings, so this is the
/// function the path walker uses.
fn units_to_ext4(units: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        let cp = units[i] as u32;
        if (PUA_BASE..=PUA_BASE + 0xFF).contains(&cp) {
            out.push((cp - PUA_BASE) as u8);
            i += 1;
            continue;
        }
        // Decode a surrogate pair into one scalar; a bare surrogate is
        // dropped rather than encoded as an invalid code point.
        if (0xD800..=0xDBFF).contains(&cp) && i + 1 < units.len() {
            let lo = units[i + 1] as u32;
            if (0xDC00..=0xDFFF).contains(&lo) {
                let scalar = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                if let Some(ch) = char::from_u32(scalar) {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
                i += 2;
                continue;
            }
        }
        if let Some(ch) = char::from_u32(cp) {
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
        i += 1;
    }
    out
}

/// Split a WinFsp path (`\foo\bar`) into ext4 path components.
pub fn path_to_components(path: &U16CStr) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for part in path.as_slice().split(|&u| u == b'\\' as u16) {
        if part.is_empty() {
            continue;
        }
        out.push(units_to_ext4(part));
    }
    out
}

// ---- timestamps ------------------------------------------------------------

/// Seconds between 1601-01-01 and 1970-01-01.
const EPOCH_DIFF: i64 = 11_644_473_600;

/// Split `\dir\file:stream:$DATA` into the file path and the stream name.
///
/// The unnamed data stream (`file`, `file::$DATA`) and a directory's index
/// (`dir::$INDEX_ALLOCATION`) have no stream name.  A stream's name is also
/// the name of the ext4 extended attribute that holds it.
pub fn split_stream(path: &U16CStr) -> (U16CString, Option<Vec<u8>>) {
    let units = path.as_slice();
    let start = units
        .iter()
        .rposition(|&c| c == u16::from(b'\\'))
        .map_or(0, |i| i + 1);
    let Some(rel) = units[start..].iter().position(|&c| c == u16::from(b':')) else {
        return (path.to_owned(), None);
    };
    let colon = start + rel;
    let base = U16CString::from_vec_truncate(units[..colon].to_vec());
    let rest = &units[colon + 1..];
    // `name:$DATA` is the stream `name`; anything after a second colon is the
    // stream type.
    let name = rest
        .iter()
        .position(|&c| c == u16::from(b':'))
        .map_or(rest, |end| &rest[..end]);
    if name.is_empty() {
        return (base, None);
    }
    let name = U16CString::from_vec_truncate(name.to_vec());
    (base, Some(name_to_ext4(&name)))
}

/// The name a stream is listed under (WinFsp adds the `:` and `:$DATA`).
pub fn stream_display_name(name: &[u8]) -> Vec<u16> {
    name_from_ext4(name)
}

pub fn timestamp_to_filetime(secs: i64, nsecs: u32) -> u64 {
    let t = secs.saturating_add(EPOCH_DIFF);
    (t as u64)
        .saturating_mul(10_000_000)
        .saturating_add((nsecs / 100) as u64)
}

pub fn filetime_to_timestamp(ft: u64) -> ext4fs::Timestamp {
    let secs = (ft / 10_000_000) as i64 - EPOCH_DIFF;
    let nsecs = ((ft % 10_000_000) * 100) as u32;
    ext4fs::Timestamp { secs, nsecs }
}

// ---- attributes ------------------------------------------------------------

pub const FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
pub const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
pub const FILE_ATTRIBUTE_SYSTEM: u32 = 0x0000_0004;
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
pub const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

/// Compute Windows attributes for an inode.  `name` is the ext4 name (used for
/// the dotfile/hidden rule).
pub fn attributes_for(inode: &Inode, name: &[u8], hide_dotfiles: bool) -> u32 {
    let mut attrs = 0;
    if inode.is_dir() {
        attrs |= FILE_ATTRIBUTE_DIRECTORY;
    }
    if inode.is_symlink() {
        attrs |= FILE_ATTRIBUTE_REPARSE_POINT;
    }
    if inode.is_special() {
        attrs |= FILE_ATTRIBUTE_SYSTEM;
    }
    if inode.mode() & 0o222 == 0 || inode.is_special() {
        attrs |= FILE_ATTRIBUTE_READONLY;
    }
    if hide_dotfiles && name.first() == Some(&b'.') {
        attrs |= FILE_ATTRIBUTE_HIDDEN;
    }
    if attrs == 0 {
        attrs = FILE_ATTRIBUTE_NORMAL;
    }
    attrs
}

/// What Windows is told a Linux symlink points at: the substitute name, the
/// print name, and whether the link is relative.
///
/// ext4 stores the link text exactly as `ln -s` was given it, so it has to be
/// translated: Windows only follows `\` separators, and only understands an
/// absolute target as a full NT path.
///
/// * Relative targets keep their meaning with `\` separators.
/// * An absolute target is placed by the volume's fstab (see `fstab`): on the
///   Windows drive it mounts, through a bind mount, or on this volume, which
///   needs a drive-letter mount to be named (`X:\...`).  Without a drive
///   letter the link keeps its Linux path with `\` separators.
pub fn windows_link_target(target: &[u8], links: &LinkMap) -> (Vec<u16>, Vec<u16>, bool) {
    let backslash = u16::from(b'\\');
    let join = |parts: &[Vec<u8>]| -> Vec<u16> {
        let mut out = Vec::new();
        for (i, p) in parts.iter().enumerate() {
            if i > 0 {
                out.push(backslash);
            }
            // `..` is a path step, not a name: escaping its dots would turn
            // it into a file called "..".
            if p == b".." {
                out.extend("..".encode_utf16());
            } else {
                out.extend(name_from_ext4(p));
            }
        }
        out
    };
    if !target.starts_with(b"/") {
        // `..` must survive, so split by hand instead of normalising.
        let parts: Vec<Vec<u8>> = target
            .split(|&b| b == b'/')
            .filter(|c| !c.is_empty() && *c != b".")
            .map(<[u8]>::to_vec)
            .collect();
        let path = join(&parts);
        return (path.clone(), path, true);
    }
    let (drive, rest) = match links.locate(target) {
        Location::Drive(drive, rest) => (Some(drive), rest),
        Location::Volume(rest) => (links.mount_root.clone(), rest),
    };
    let Some(drive) = drive else {
        let mut path = vec![backslash];
        path.extend(join(&rest));
        return (path.clone(), path, false);
    };
    let mut print: Vec<u16> = drive.encode_utf16().collect();
    print.push(backslash);
    print.extend(join(&rest));
    let mut substitute: Vec<u16> = r"\??\".encode_utf16().collect();
    substitute.extend_from_slice(&print);
    (substitute, print, false)
}

/// The Linux link text for a symlink Windows asks to create, the opposite of
/// `windows_link_target`.  `None` when the buffer is not a symlink buffer.
///
/// * A relative target keeps its meaning with `/` separators.
/// * An absolute `\??\X:\...` target on this volume's own drive becomes
///   `/...`; on another drive it becomes that drive's mount point in the
///   volume's fstab, or `/mnt/x` (the usual place) when the fstab does not say.
pub fn ext4_link_target(buf: &[u8], links: &LinkMap) -> Option<Vec<u8>> {
    if buf.len() < 20 || u32::from_le_bytes(buf[0..4].try_into().ok()?) != IO_REPARSE_TAG_SYMLINK {
        return None;
    }
    let sub_off = u16::from_le_bytes(buf[8..10].try_into().ok()?) as usize;
    let sub_len = u16::from_le_bytes(buf[10..12].try_into().ok()?) as usize;
    let relative = u32::from_le_bytes(buf[16..20].try_into().ok()?) & 1 != 0;
    let start = 20 + sub_off;
    let units: Vec<u16> = buf
        .get(start..start + sub_len)?
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let backslash = u16::from(b'\\');
    let prefix: Vec<u16> = r"\??\".encode_utf16().collect();
    let path = if !relative && units.starts_with(&prefix) {
        &units[prefix.len()..]
    } else {
        &units[..]
    };
    let mut parts: Vec<&[u16]> = path
        .split(|&u| u == backslash)
        .filter(|p| !p.is_empty())
        .collect();
    let step = |p: &[u16]| -> Vec<u8> {
        if p == [u16::from(b'.'), u16::from(b'.')] {
            b"..".to_vec()
        } else {
            units_to_ext4(p)
        }
    };
    let mut names: Vec<Vec<u8>> = Vec::new();
    if relative {
        names.extend(
            parts
                .iter()
                .filter(|p| **p != [u16::from(b'.')])
                .map(|p| step(p)),
        );
        return Some(if names.is_empty() {
            b".".to_vec()
        } else {
            names.join(&b'/')
        });
    }
    if let Some(first) = parts.first() {
        if first.len() == 2 && first[1] == u16::from(b':') && first[0] < 0x80 {
            let letter = (first[0] as u8 as char).to_ascii_uppercase();
            if letter.is_ascii_alphabetic() {
                let drive = format!("{letter}:");
                if links.mount_root.as_deref() != Some(drive.as_str()) {
                    match links.mountpoint_of_drive(&drive) {
                        Some(mp) => names.extend(mp.iter().cloned()),
                        None => {
                            names.push(b"mnt".to_vec());
                            names.push(letter.to_ascii_lowercase().to_string().into_bytes());
                        }
                    }
                }
                parts.remove(0);
            }
        }
    }
    names.extend(parts.iter().map(|p| step(p)));
    let mut out = Vec::new();
    for n in &names {
        out.push(b'/');
        out.extend_from_slice(n);
    }
    if out.is_empty() {
        out.push(b'/');
    }
    Some(out)
}

/// The reparse buffer for a symlink (`IO_REPARSE_TAG_SYMLINK`).
pub fn symlink_reparse_buffer(target: &[u8], links: &LinkMap) -> Vec<u8> {
    let (substitute, print, relative) = windows_link_target(target, links);
    let sub_bytes = substitute.len() * 2;
    let print_bytes = print.len() * 2;
    // SymbolicLinkReparseBuffer: four u16 offsets/lengths and a u32 of flags
    // (12 bytes), then the two names back to back.
    let data_len = 12 + sub_bytes + print_bytes;
    let mut buf = Vec::with_capacity(8 + data_len);
    buf.extend_from_slice(&IO_REPARSE_TAG_SYMLINK.to_le_bytes());
    buf.extend_from_slice(&(data_len as u16).to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&(sub_bytes as u16).to_le_bytes());
    buf.extend_from_slice(&(sub_bytes as u16).to_le_bytes());
    buf.extend_from_slice(&(print_bytes as u16).to_le_bytes());
    buf.extend_from_slice(&u32::from(relative).to_le_bytes()); // SYMLINK_FLAG_RELATIVE
    for u in substitute.iter().chain(print.iter()) {
        buf.extend_from_slice(&u.to_le_bytes());
    }
    buf
}

/// Fill a `FileInfo` from an inode.
pub fn fill_file_info(
    info: &mut FileInfo,
    inode: &Inode,
    ino: u32,
    name: &[u8],
    hide_dotfiles: bool,
) {
    info.file_attributes = attributes_for(inode, name, hide_dotfiles);
    info.reparse_tag = if inode.is_symlink() {
        IO_REPARSE_TAG_SYMLINK
    } else {
        0
    };
    info.file_size = inode.size();
    info.allocation_size = inode.blocks() * 512;
    info.creation_time = timestamp_to_filetime(
        inode.crtime().unwrap_or_else(|| inode.mtime()).secs,
        inode.crtime().unwrap_or_else(|| inode.mtime()).nsecs,
    );
    let atime = inode.atime();
    let mtime = inode.mtime();
    let ctime = inode.ctime();
    info.last_access_time = timestamp_to_filetime(atime.secs, atime.nsecs);
    info.last_write_time = timestamp_to_filetime(mtime.secs, mtime.nsecs);
    info.change_time = timestamp_to_filetime(ctime.secs, ctime.nsecs);
    info.index_number = ino as u64;
    info.hard_links = inode.links_count() as u32;
    info.ea_size = 0;
}

/// Apply a Windows READONLY attribute to an ext4 mode.
pub fn mode_with_readonly(mode: u32, readonly: bool) -> u32 {
    if readonly {
        mode & !0o222
    } else {
        mode | 0o200
    }
}

#[cfg(test)]
mod tests {
    use crate::fstab::{components, Entry, Target};
    fn split(path: &str) -> (String, Option<Vec<u8>>) {
        let (base, stream) = split_stream(&U16CString::from_str(path).unwrap());
        (base.to_string_lossy(), stream)
    }

    #[test]
    fn stream_names_are_split_off_the_path() {
        let bs = char::from(92u8);
        let p = |s: &str| s.replace('/', &bs.to_string());
        assert_eq!(split(&p("/dir/file.txt")), (p("/dir/file.txt"), None));
        assert_eq!(
            split(&p("/dir/file.txt::$DATA")),
            (p("/dir/file.txt"), None)
        );
        assert_eq!(
            split(&p("/dir/file.txt:note")),
            (p("/dir/file.txt"), Some(b"note".to_vec()))
        );
        assert_eq!(
            split(&p("/dir/file.txt:user.note:$DATA")),
            (p("/dir/file.txt"), Some(b"user.note".to_vec()))
        );
        // A directory's index is not a stream.
        assert_eq!(split(&p("/dir::$INDEX_ALLOCATION")), (p("/dir"), None));
        // A colon in an earlier component is not a stream separator.
        assert_eq!(split(&p("/a:b/c")), (p("/a:b/c"), None).clone());
        assert_eq!(
            stream_display_name(b"user.note"),
            "user.note".encode_utf16().collect::<Vec<u16>>()
        );
    }

    use super::*;
    use widestring::U16CString;

    fn roundtrip(bytes: &[u8]) -> Vec<u8> {
        let wide = name_from_ext4(bytes);
        let c = U16CString::from_vec(wide).unwrap();
        name_to_ext4(&c)
    }

    #[test]
    fn ascii_names_roundtrip() {
        assert_eq!(roundtrip(b"hello.txt"), b"hello.txt");
        assert_eq!(roundtrip(b"a b c"), b"a b c");
    }

    #[test]
    fn unicode_names_roundtrip() {
        for name in ["héllo-✔.txt", "日本語.txt", "emoji-😀.bin"] {
            assert_eq!(roundtrip(name.as_bytes()), name.as_bytes());
        }
    }

    #[test]
    fn invalid_utf8_is_reversible() {
        let name = b"invalid-\xff-name";
        assert_eq!(roundtrip(name), name);
        let escaped = name_from_ext4(name);
        // The invalid byte is represented in the private use area.
        assert!(escaped.contains(&0xF0FF));
    }

    #[test]
    fn windows_illegal_characters_are_escaped() {
        let name = b"a\\b:c*d?e\"f<g>h|i";
        let wide = name_from_ext4(name);
        assert_eq!(roundtrip(name), name);
        // No Windows-illegal character survives in the wide form.
        for u in &wide {
            let cp = *u as u32;
            if cp < 0x100 {
                assert!(!matches!(
                    cp as u8,
                    b'\\' | b':' | b'*' | b'?' | b'"' | b'<' | b'>' | b'|'
                ));
            }
        }
    }

    #[test]
    fn trailing_dot_and_space_are_escaped() {
        for name in [&b"trailing."[..], &b"trailing "[..], &b"two..  "[..]] {
            assert_eq!(roundtrip(name), name);
        }
    }

    #[test]
    fn filetime_roundtrip() {
        let ts = ext4fs::Timestamp {
            secs: 1_700_000_000,
            nsecs: 123_456_789,
        };
        let ft = timestamp_to_filetime(ts.secs, ts.nsecs);
        let back = filetime_to_timestamp(ft);
        assert_eq!(back.secs, ts.secs);
        // FILETIME has 100ns resolution.
        assert!((back.nsecs as i64 - ts.nsecs as i64).abs() < 100);
    }

    #[test]
    fn pre_1970_timestamps_work() {
        let ts = ext4fs::Timestamp {
            secs: -1_000_000,
            nsecs: 0,
        };
        let ft = timestamp_to_filetime(ts.secs, ts.nsecs);
        let back = filetime_to_timestamp(ft);
        assert_eq!(back.secs, ts.secs);
    }

    fn text(w: &[u16]) -> String {
        String::from_utf16_lossy(w)
    }

    fn links() -> LinkMap {
        LinkMap::new(
            Some("R:".into()),
            vec![
                Entry {
                    mountpoint: components(b"/mnt/d"),
                    target: Target::Drive("D:".into()),
                },
                Entry {
                    mountpoint: components(b"/mnt/d/Backups/Claude"),
                    target: Target::Bind(components(b"/home/went/Claude")),
                },
            ],
        )
    }

    #[test]
    fn symlink_reparse_buffer_layout() {
        let buf = symlink_reparse_buffer(b"target/file", &LinkMap::default());
        assert_eq!(&buf[0..4], &IO_REPARSE_TAG_SYMLINK.to_le_bytes());
        let data_len = u16::from_le_bytes([buf[4], buf[5]]) as usize;
        assert_eq!(buf.len(), 8 + data_len);
        let u16_at = |i: usize| u16::from_le_bytes([buf[i], buf[i + 1]]) as usize;
        // Substitute name first, print name right after it.
        let (so, sl, po, pl) = (u16_at(8), u16_at(10), u16_at(12), u16_at(14));
        assert_eq!((so, sl), (0, "target\\file".len() * 2));
        assert_eq!((po, pl), (sl, sl));
        let flags = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);
        assert_eq!(flags, 1, "relative");
        assert_eq!(buf[20..].len(), sl + pl);
    }

    #[test]
    fn relative_links_use_backslashes_and_keep_dot_dot() {
        let (sub, print, rel) = windows_link_target(b"../lib/./libfoo.so.1", &links());
        assert_eq!(text(&sub), "..\\lib\\libfoo.so.1");
        assert_eq!(text(&print), text(&sub));
        assert!(rel);
    }

    #[test]
    fn a_link_into_a_mounted_windows_volume_names_its_drive() {
        let (sub, print, rel) = windows_link_target(b"/mnt/d/Games/x.txt", &links());
        assert_eq!(text(&sub), "\\??\\D:\\Games\\x.txt");
        assert_eq!(text(&print), "D:\\Games\\x.txt");
        assert!(!rel);
    }

    #[test]
    fn links_made_on_windows_come_back_as_linux_paths() {
        let l = links();
        // What Windows would store reads back as the same Linux text.
        for target in [
            &b"../lib/libfoo.so.1"[..],
            b"sub/dir/file",
            b"../..",
            b"/home/went/.steam/steam.pid",
            b"/mnt/d/Backups/Claude/Linux/.claude.json",
            b"a\xff/b",
        ] {
            let buf = symlink_reparse_buffer(target, &l);
            let back = ext4_link_target(&buf, &l).unwrap();
            // A bind mount resolves to the volume path it stands for.
            let expect: &[u8] = if target.starts_with(b"/mnt/d/Backups") {
                b"/home/went/Claude/Linux/.claude.json"
            } else {
                target
            };
            assert_eq!(back, expect, "{}", String::from_utf8_lossy(target));
        }
        // A drive with no fstab entry goes to the usual /mnt/<letter>.
        let mut buf = symlink_reparse_buffer(b"x", &l);
        let sub: Vec<u8> = "\\??\\Q:\\data\\f"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        buf.truncate(20);
        buf.extend_from_slice(&sub);
        buf[10..12].copy_from_slice(&(sub.len() as u16).to_le_bytes());
        buf[8..10].copy_from_slice(&0u16.to_le_bytes());
        buf[16..20].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(ext4_link_target(&buf, &l).unwrap(), b"/mnt/q/data/f");
        assert!(ext4_link_target(b"junk", &l).is_none());
    }

    #[test]
    fn a_bind_mount_is_followed_to_this_volume() {
        let (sub, _, _) =
            windows_link_target(b"/mnt/d/Backups/Claude/Linux/.claude.json", &links());
        assert_eq!(
            text(&sub),
            "\\??\\R:\\home\\went\\Claude\\Linux\\.claude.json"
        );
    }

    #[test]
    fn absolute_links_stay_on_the_volume() {
        let (sub, print, rel) = windows_link_target(b"/home/went/.steam/steam.pid", &links());
        assert_eq!(text(&sub), "\\??\\R:\\home\\went\\.steam\\steam.pid");
        assert_eq!(text(&print), "R:\\home\\went\\.steam\\steam.pid");
        assert!(!rel);
        // Without a drive letter the volume cannot be named.
        let (sub, _, _) = windows_link_target(b"/etc/hosts", &LinkMap::default());
        assert_eq!(text(&sub), "\\etc\\hosts");
    }

    #[test]
    fn link_text_keeps_non_ascii_and_escapes_illegal_names() {
        let (sub, _, _) = windows_link_target("日本語/a:b".as_bytes(), &links());
        let s = text(&sub);
        assert!(s.starts_with("日本語\\a"));
        assert!(!s.contains(':'), "a colon in a name is escaped: {s}");
    }

    fn round_trip(name: &[u8]) -> Vec<u16> {
        let wide = name_from_ext4(name);
        let back = units_to_ext4(&wide);
        assert_eq!(
            back,
            name,
            "{:?} did not round-trip via {wide:04X?}",
            String::from_utf8_lossy(name)
        );
        wide
    }

    fn shown(w: &[u16]) -> String {
        w.iter()
            .map(|&u| {
                if (0xF000..=0xF0FF).contains(&u) {
                    format!("<{u:04X}>")
                } else {
                    String::from_utf16_lossy(&[u])
                }
            })
            .collect()
    }

    #[test]
    fn reserved_device_names_are_escaped_and_round_trip() {
        for name in [
            "CON",
            "con",
            "Prn",
            "AUX",
            "NUL",
            "COM1",
            "com9",
            "LPT5",
            "CON.txt",
            "nul.tar.gz",
            "CON .txt",
            "COM\u{b9}",
            "CONIN$",
        ] {
            let wide = round_trip(name.as_bytes());
            assert!(
                (0xF000..=0xF0FF).contains(&wide[0]),
                "{name} should start escaped: {}",
                shown(&wide)
            );
        }
        // Not reserved: look-alikes keep their names.
        for name in [
            "CONSOLE", "COM0", "COM10", "LPT", "NULL", "xCON", "CO", "my.CON",
        ] {
            let wide = round_trip(name.as_bytes());
            assert_eq!(shown(&wide), name, "{name}");
        }
    }

    #[test]
    fn a_real_private_use_character_round_trips() {
        // U+F03A written literally in the ext4 name: it must not turn into ':'.
        let name = "pua\u{f03a}".as_bytes();
        let wide = round_trip(name);
        assert_ne!(wide, "pua\u{f03a}".encode_utf16().collect::<Vec<_>>());
        // ...and it is a different file from the one really named `pua:`.
        assert_ne!(name_from_ext4(b"pua:"), wide);
        // Also next to an invalid byte.
        round_trip(b"x\xef\x80\xba\xff");
    }

    #[test]
    fn characters_whose_low_byte_looks_illegal_are_left_alone() {
        // U+013A has a low byte of 0x3A (':'), U+015C of 0x5C ('\').
        for name in ["\u{13a}", "\u{15c}", "a\u{12a}b", "\u{17c}"] {
            let wide = round_trip(name.as_bytes());
            assert_eq!(shown(&wide), name);
        }
    }

    #[test]
    fn exotic_names_round_trip() {
        let cases: &[&[u8]] = &[
            b"C:",
            b"d:",
            b"a\\b",
            b"a\\\\b",
            b"star*",
            b"q?",
            b"lt<gt>",
            b"pipe|",
            b"quote\"d",
            b"trail.",
            b"trail..",
            b"trail ",
            b" lead",
            b"...",
            b". dot",
            b" ",
            b"new\nline",
            b"tab\there",
            b"del\x7f",
            b"bad\xffbyte",
            b"latin\xe9",
            "日本語".as_bytes(),
            "😀".as_bytes(),
            b"e\xcc\x81",
            b"Foo",
            b"foo",
            &[b'x'; 255],
        ];
        for case in cases {
            round_trip(case);
        }
        // Distinct names stay distinct.
        let wides: std::collections::HashSet<Vec<u16>> =
            cases.iter().map(|c| name_from_ext4(c)).collect();
        assert_eq!(wides.len(), cases.len());
    }

    #[test]
    fn path_components_roundtrip() {
        let p = U16CString::from_str("\\ext4-winfsp-test").unwrap();
        assert_eq!(
            path_to_components(p.as_ucstr()),
            vec![b"ext4-winfsp-test".to_vec()]
        );
        let nested = U16CString::from_str("\\a\\bc\\d e").unwrap();
        assert_eq!(
            path_to_components(nested.as_ucstr()),
            vec![b"a".to_vec(), b"bc".to_vec(), b"d e".to_vec()]
        );
        let unicode = U16CString::from_str("\\日本語").unwrap();
        assert_eq!(
            path_to_components(unicode.as_ucstr()),
            vec!["日本語".as_bytes().to_vec()]
        );
    }
}

//! Translation between the ext4 on-disk world and what WinFsp/Windows expects:
//! names, timestamps, attributes and reparse points.

use ext4fs::Inode;
use widestring::{U16CStr, U16CString};

use winfsp::filesystem::FileInfo;

/// Windows forbids these characters in a file name.  `/` and NUL cannot occur
/// in an ext4 directory entry, but `\` and friends can.
fn is_windows_illegal(c: u32) -> bool {
    matches!(
        c as u8,
        b'\\' | b':' | b'*' | b'?' | b'"' | b'<' | b'>' | b'|'
    ) || c < 0x20
        || c == 0x7f
}

const PUA_BASE: u32 = 0xF000;

/// Map one ext4 name byte to a UTF-16 unit, using the private-use area for
/// bytes that are not valid UTF-8 and for characters Windows cannot store.
fn escape_byte(b: u8) -> u16 {
    (PUA_BASE + b as u32) as u16
}

/// Convert an ext4 directory-entry name into a UTF-16 name Windows can use.
pub fn name_from_ext4(name: &[u8]) -> Vec<u16> {
    let mut out = Vec::with_capacity(name.len());
    let mut rest = name;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                for ch in s.chars() {
                    let cp = ch as u32;
                    if (PUA_BASE..=PUA_BASE + 0xFF).contains(&cp) {
                        // Keep the escape range unambiguous by mapping a real
                        // private-use character through as itself only if it
                        // came from a valid UTF-8 name; the driver prefers
                        // round-tripping real names.
                        out.push(cp as u16);
                    } else if is_windows_illegal(cp) {
                        debug_assert!(cp < 0x100);
                        out.push(escape_byte(cp as u8));
                    } else {
                        let mut buf = [0u16; 2];
                        for u in ch.encode_utf16(&mut buf) {
                            out.push(*u);
                        }
                    }
                }
                break;
            }
            Err(e) => {
                let valid = e.valid_up_to();
                if valid > 0 {
                    let s = std::str::from_utf8(&rest[..valid]).unwrap();
                    for ch in s.chars() {
                        let cp = ch as u32;
                        if is_windows_illegal(cp) {
                            out.push(escape_byte(cp as u8));
                        } else {
                            let mut buf = [0u16; 2];
                            for u in ch.encode_utf16(&mut buf) {
                                out.push(*u);
                            }
                        }
                    }
                }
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

/// Build a self-relative `REPARSE_DATA_BUFFER` for a symlink.
pub fn symlink_reparse_buffer(target: &[u8]) -> Vec<u8> {
    let target_wide: Vec<u16> = target.iter().map(|&b| b as u16).collect();
    let is_relative = !target.starts_with(b"/");
    // Header: tag(4), data length(2), reserved(2) = 8
    // SymbolicLinkReparseBuffer: sub name offset(2), len(2), print offset(2),
    //   print len(2), flags(4) = 12, then the path buffer.
    let path_bytes = target_wide.len() * 2;
    let data_len = 12 + path_bytes + 2; // trailing NUL
    let mut buf = Vec::with_capacity(8 + data_len);
    buf.extend_from_slice(&IO_REPARSE_TAG_SYMLINK.to_le_bytes());
    buf.extend_from_slice(&(data_len as u16).to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    // Substitute name: the target as-is.
    buf.extend_from_slice(&0u16.to_le_bytes()); // offset
    buf.extend_from_slice(&(path_bytes as u16).to_le_bytes());
    // Print name: same location.
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&(path_bytes as u16).to_le_bytes());
    buf.extend_from_slice(&(is_relative as u32).to_le_bytes()); // SYMLINK_FLAG_RELATIVE
    for u in &target_wide {
        buf.extend_from_slice(&u.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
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

    #[test]
    fn symlink_reparse_buffer_layout() {
        let buf = symlink_reparse_buffer(b"target/file");
        assert_eq!(&buf[0..4], &IO_REPARSE_TAG_SYMLINK.to_le_bytes());
        let data_len = u16::from_le_bytes([buf[4], buf[5]]) as usize;
        assert_eq!(buf.len(), 8 + data_len);
        // Substitute name offset + length cover the whole target.
        let off = u16::from_le_bytes([buf[8], buf[9]]) as usize;
        let len = u16::from_le_bytes([buf[10], buf[11]]) as usize;
        assert_eq!(len, "target/file".len() * 2);
        assert_eq!(off, 0);
    }

    #[test]
    fn path_components_roundtrip() {
        let p = U16CString::from_str("\\ext4win-test").unwrap();
        assert_eq!(
            path_to_components(p.as_ucstr()),
            vec![b"ext4win-test".to_vec()]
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

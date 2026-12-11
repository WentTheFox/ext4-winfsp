//! Finding the Windows drive that an fstab device spec stands for.
//!
//! Linux names an NTFS volume by its 64-bit serial (`UUID=C09C63AB9C639AA4`),
//! a FAT/exFAT one by its 32-bit serial (`UUID=4C09-4F26`), or by label.
//! Windows knows all three, so every drive-lettered volume is asked for them.

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{
    FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetVolumeInformationW,
    GetVolumePathNamesForVolumeNameW,
};
struct Volume {
    drive: String,
    label: String,
    serials: Vec<String>,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn volumes() -> Vec<Volume> {
    let mut out = Vec::new();
    let mut name = [0u16; 64];
    let find = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
    if find == INVALID_HANDLE_VALUE {
        return out;
    }
    loop {
        if let Some(v) = describe(&from_wide(&name)) {
            out.push(v);
        }
        if unsafe { FindNextVolumeW(find, name.as_mut_ptr(), name.len() as u32) } == 0 {
            break;
        }
    }
    unsafe { FindVolumeClose(find) };
    out
}

fn describe(volume: &str) -> Option<Volume> {
    let volume_w = wide(volume);
    // Only volumes with a drive letter can be addressed by a link.
    let mut paths = [0u16; 512];
    let mut len = 0u32;
    let ok = unsafe {
        GetVolumePathNamesForVolumeNameW(volume_w.as_ptr(), paths.as_mut_ptr(), 512, &mut len)
    };
    if ok == 0 {
        return None;
    }
    let first = from_wide(&paths);
    let b = first.as_bytes();
    if b.len() < 2 || !b[0].is_ascii_alphabetic() || b[1] != b':' {
        return None;
    }
    let drive = format!("{}:", (b[0] as char).to_ascii_uppercase());

    let mut label = [0u16; 261];
    let mut serial = 0u32;
    let ok = unsafe {
        GetVolumeInformationW(
            volume_w.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            &mut serial,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        return None;
    }
    // FAT/exFAT UUIDs are `XXXX-XXXX`.  An NTFS UUID is a 64-bit serial whose
    // low half is the serial Windows reports, so that half is what is kept.
    let serials = vec![
        format!("{:04X}-{:04X}", serial >> 16, serial & 0xFFFF),
        format!("{serial:08X}"),
    ];
    Some(Volume {
        drive,
        label: from_wide(&label),
        serials,
    })
}

/// The drive (`D:`) holding the volume that an fstab device spec names.
pub fn drive_for(spec: &str) -> Option<String> {
    let by = |prefix: &str| spec.strip_prefix(prefix);
    let (kind, value) = by("UUID=")
        .or_else(|| by("/dev/disk/by-uuid/"))
        .map(|v| ("uuid", v))
        .or_else(|| {
            by("LABEL=")
                .or_else(|| by("/dev/disk/by-label/"))
                .map(|v| ("label", v))
        })?;
    let value = value.trim_matches('"');
    volumes()
        .into_iter()
        .find(|v| match kind {
            "uuid" => {
                // A 16-digit NTFS UUID is matched by its low 8 digits.
                let key = if value.len() == 16 && value.is_ascii() {
                    &value[8..]
                } else {
                    value
                };
                v.serials.iter().any(|s| s.eq_ignore_ascii_case(key))
            }
            _ => !v.label.is_empty() && v.label == value,
        })
        .map(|v| v.drive)
}

#[cfg(test)]
mod tests {
    /// Lists what the lookup sees on this PC; run with `--nocapture`.
    #[test]
    fn lists_volumes() {
        for v in super::volumes() {
            eprintln!("{} label={:?} serials={:?}", v.drive, v.label, v.serials);
        }
    }
}

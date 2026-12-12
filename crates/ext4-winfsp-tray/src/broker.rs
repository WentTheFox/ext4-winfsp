//! Asking the privileged broker which ext volumes exist (`LIST`).
//!
//! The scan runs on a background thread; only the reply parsing is pure.

use std::io::{Read, Write};

/// One ext2/3/4 partition the broker found on a non-system disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedVolume {
    pub disk: u32,
    pub partition: u32,
    pub length: u64,
    pub uuid: String,
    pub label: String,
    /// The volume's UUID is in the broker's read/write allow list.
    pub trusted: bool,
    /// GPT partition name, when the broker reported one.
    pub partition_name: String,
    /// Disk vendor + model, when the broker could read it.
    pub disk_name: String,
}

impl DetectedVolume {
    /// The friendliest name available: ext label first; otherwise the GPT
    /// partition name and the disk model together ("root (Samsung SSD 980
    /// PRO 500GB partition 2)"), because neither alone is recognisable to
    /// everyone; then either on its own; then plain disk/partition numbers.
    /// Never a UUID fragment — nobody recognises their volume as
    /// "volume 5ad1ee2f".
    pub fn display_name(&self) -> String {
        if !self.label.is_empty() {
            self.label.clone()
        } else if !self.partition_name.is_empty() && !self.disk_name.is_empty() {
            format!(
                "{} ({} partition {})",
                self.partition_name, self.disk_name, self.partition
            )
        } else if !self.disk_name.is_empty() {
            format!("{} partition {}", self.disk_name, self.partition)
        } else if !self.partition_name.is_empty() {
            self.partition_name.clone()
        } else {
            format!("disk {} partition {}", self.disk, self.partition)
        }
    }
}

/// Scan for ext volumes through the broker.  Blocking; call off the UI
/// thread.
pub fn list_volumes() -> Result<Vec<DetectedVolume>, String> {
    let mut pipe = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(r"\\.\pipe\ext4-winfsp-broker")
        .map_err(|e| {
            format!("cannot reach ext4-winfsp-broker ({e}); is it installed and running?")
        })?;
    pipe.write_all(b"LIST\n")
        .map_err(|e| format!("cannot ask ext4-winfsp-broker: {e}"))?;
    // The broker hangs up after its reply, and a read after that reports
    // ERROR_PIPE_NOT_CONNECTED (233) / ERROR_BROKEN_PIPE (109) instead of
    // end-of-file, exactly as in `ext4-winfsp`'s broker client.
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.raw_os_error(), Some(109) | Some(233)) => break,
            Err(e) => return Err(format!("cannot read the broker's reply: {e}")),
        }
    }
    parse_list_reply(&String::from_utf8_lossy(&bytes))
}

/// Parse a `LIST` reply:
///
/// ```text
/// OK
/// VOL <disk> <partition> <length> <uuid> <label-hex|-> <trusted>
///     [<partition-name-hex|-> [<disk-name-hex|->]]
/// ```
///
/// The two name fields were added after the first release; a reply without
/// them (older broker) still parses.  Malformed `VOL` lines are skipped (a
/// scan result is advisory; the mount itself is still checked by the
/// broker), but a missing `OK` is an error.
pub fn parse_list_reply(text: &str) -> Result<Vec<DetectedVolume>, String> {
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let Some(first) = lines.next() else {
        return Err("empty reply from ext4-winfsp-broker".into());
    };
    let first = first.trim();
    if let Some(message) = first.strip_prefix("ERR ") {
        return Err(message.to_string());
    }
    if first != "OK" {
        return Err(format!("unexpected broker reply: {first}"));
    }
    let mut out = Vec::new();
    for line in lines {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if !(7..=9).contains(&parts.len()) || parts[0] != "VOL" {
            continue;
        }
        let (Ok(disk), Ok(partition), Ok(length)) =
            (parts[1].parse(), parts[2].parse(), parts[3].parse())
        else {
            continue;
        };
        out.push(DetectedVolume {
            disk,
            partition,
            length,
            uuid: parts[4].to_ascii_lowercase(),
            label: decode_label(parts[5]),
            trusted: parts[6] == "1",
            partition_name: parts.get(7).map_or_else(String::new, |h| decode_label(h)),
            disk_name: parts.get(8).map_or_else(String::new, |h| decode_label(h)),
        });
    }
    Ok(out)
}

fn decode_label(hex: &str) -> String {
    if hex == "-" {
        return String::new();
    }
    let bytes: Option<Vec<u8>> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect();
    bytes.map_or_else(String::new, |b| String::from_utf8_lossy(&b).into_owned())
}

/// `67108864000` -> `62.5 GiB`; small values stay in MiB.
pub fn human_size(bytes: u64) -> String {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.0} MiB", bytes as f64 / MIB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_reply() {
        // First line is the pre-names 7-field form; second carries names.
        let text = "OK\n\
            VOL 3 1 67108864000 01234567-89AB-CDEF-0123-456789ABCDEF 6d7920737469636b 1\n\
            VOL 2 4 1048576 aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee - 0 6c696e7578 53616d73756e6720535344\n\
            garbage\n";
        let v = parse_list_reply(text).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].disk, 3);
        assert_eq!(v[0].label, "my stick");
        assert!(v[0].trusted);
        assert_eq!(v[0].uuid, "01234567-89ab-cdef-0123-456789abcdef");
        assert_eq!(v[0].partition_name, "");
        assert_eq!(v[0].disk_name, "");
        assert!(!v[1].trusted);
        assert_eq!(v[1].label, "");
        assert_eq!(v[1].partition_name, "linux");
        assert_eq!(v[1].disk_name, "Samsung SSD");
        assert_eq!(v[0].display_name(), "my stick");
        assert_eq!(v[1].display_name(), "linux (Samsung SSD partition 4)");
    }

    #[test]
    fn display_names_never_show_a_uuid() {
        let bare = DetectedVolume {
            disk: 2,
            partition: 2,
            length: 1,
            uuid: "5ad1ee2f-0e7e-4af8-ad17-8d5cbc843006".into(),
            label: String::new(),
            trusted: false,
            partition_name: String::new(),
            disk_name: "Samsung SSD 980 PRO 500GB".into(),
        };
        assert_eq!(bare.display_name(), "Samsung SSD 980 PRO 500GB partition 2");
        let anonymous = DetectedVolume {
            disk_name: String::new(),
            ..bare
        };
        assert_eq!(anonymous.display_name(), "disk 2 partition 2");
    }

    #[test]
    fn refusals_and_garbage_are_errors() {
        assert_eq!(
            parse_list_reply("ERR the client process does not match\n").unwrap_err(),
            "the client process does not match"
        );
        assert!(parse_list_reply("").is_err());
        assert!(parse_list_reply("HELLO\n").is_err());
        assert_eq!(parse_list_reply("OK\n").unwrap().len(), 0);
    }

    #[test]
    fn sizes_read_sensibly() {
        assert_eq!(human_size(62_500_000_000), "58.2 GiB");
        assert_eq!(human_size(300 << 20), "300 MiB");
        assert_eq!(human_size(512), "512 B");
    }
}

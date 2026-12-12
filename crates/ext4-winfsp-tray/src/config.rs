//! Remembered mounts: what the tray brings back at the next logon.
//!
//! Stored as a small human-editable INI file in
//! `%LOCALAPPDATA%\ext4-winfsp\mounts.ini` (the same no-dependencies style as the
//! broker's `rw-allowed.txt`).  A disk mount is keyed by the filesystem UUID,
//! never by disk number alone — disk numbers change when hardware does — but
//! the last disk/partition seen is kept as a hint for display.  An image
//! mount is keyed by its path.

use std::path::PathBuf;

/// Where a remembered mount's bytes come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A partition of a physical disk, last seen as this disk/partition.
    /// The UUID in the profile is the identity; these numbers are a hint
    /// that may be stale after hardware changes.
    Disk { disk: u32, partition: u32 },
    /// An image file on disk.
    Image { path: PathBuf },
}

/// One remembered mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    /// Filesystem UUID (canonical lowercase), or empty for an image whose
    /// UUID was never read.
    pub uuid: String,
    /// Volume label at the time it was remembered (display only).
    pub label: String,
    /// Preferred drive letter.
    pub letter: char,
    pub read_only: bool,
    /// Mount automatically when the tray starts at logon.
    pub autostart: bool,
    pub source: Source,
}

impl Profile {
    /// Stable key for matching a profile to a running mount or a detection.
    pub fn key(&self) -> String {
        match &self.source {
            Source::Disk { .. } => format!("disk:{}", self.uuid),
            Source::Image { path } => format!("image:{}", path.display()),
        }
    }

    /// Short human name for menus and balloons.  A stored label from an
    /// older tray could be the generated `volume <uuid-prefix>` fallback;
    /// treat that as no label rather than showing it forever.
    pub fn display_name(&self) -> String {
        if !self.label.is_empty() && !looks_like_uuid_fallback(&self.label) {
            self.label.clone()
        } else {
            match &self.source {
                Source::Image { path } => path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string()),
                Source::Disk { disk, partition } => {
                    format!("disk {disk} partition {partition}")
                }
            }
        }
    }
}

/// `volume 5ad1ee2f` — the old UUID-prefix fallback, never a real label a
/// user would have chosen.
fn looks_like_uuid_fallback(label: &str) -> bool {
    label
        .strip_prefix("volume ")
        .is_some_and(|rest| rest.len() == 8 && rest.chars().all(|c| c.is_ascii_hexdigit()))
}

/// `%LOCALAPPDATA%\ext4-winfsp\mounts.ini`, if `LOCALAPPDATA` is set.
pub fn config_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|d| d.join("ext4-winfsp").join("mounts.ini"))
}

/// Global tray preferences (the `[settings]` stanza of mounts.ini).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// Present dotfiles with the Windows HIDDEN attribute (default).
    pub hide_dotfiles: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            hide_dotfiles: true,
        }
    }
}

/// `%LOCALAPPDATA%\ext4win\mounts.ini`, the pre-rename location.
fn legacy_config_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|d| d.join("ext4win").join("mounts.ini"))
}

/// One-time migration from the pre-rename (`ext4win`) config location:
/// copy (not move) so the old file stays behind as a backup.
fn migrate_legacy_config() {
    let (Some(new), Some(old)) = (config_path(), legacy_config_path()) else {
        return;
    };
    if new.exists() || !old.exists() {
        return;
    }
    if let Some(dir) = new.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::copy(&old, &new);
}

pub fn load() -> Vec<Profile> {
    migrate_legacy_config();
    let Some(path) = config_path() else {
        return Vec::new();
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text),
        Err(_) => Vec::new(),
    }
}

pub fn load_settings() -> Settings {
    migrate_legacy_config();
    let Some(path) = config_path() else {
        return Settings::default();
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => parse_settings(&text),
        Err(_) => Settings::default(),
    }
}

/// Write the profiles atomically (temp file + rename), creating the
/// directory.  Hand edits between runs survive as long as they parse.
pub fn save(profiles: &[Profile], settings: &Settings) -> Result<(), String> {
    let path = config_path().ok_or("LOCALAPPDATA is not set")?;
    let dir = path.parent().ok_or("config path has no directory")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let tmp = path.with_extension("ini.tmp");
    std::fs::write(&tmp, serialize(profiles, settings))
        .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("cannot replace {}: {e}", path.display()))?;
    Ok(())
}

#[derive(Default)]
struct Builder {
    uuid: String,
    label: String,
    letter: Option<char>,
    read_only: bool,
    autostart: bool,
    disk: Option<u32>,
    partition: Option<u32>,
    image: Option<PathBuf>,
}

impl Builder {
    fn build(self) -> Option<Profile> {
        let letter = self.letter?;
        let source = match (self.disk, self.partition, &self.image) {
            (Some(disk), Some(partition), _) => Source::Disk { disk, partition },
            (_, _, Some(path)) => Source::Image { path: path.clone() },
            _ => return None,
        };
        // A disk profile without a UUID can never be found again reliably.
        if matches!(source, Source::Disk { .. }) && self.uuid.is_empty() {
            return None;
        }
        Some(Profile {
            uuid: self.uuid,
            label: self.label,
            letter,
            read_only: self.read_only,
            autostart: self.autostart,
            source,
        })
    }
}

fn parse_bool(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "true" | "yes" | "1" | "on"
    )
}

/// Parse the INI text.  Unknown keys, comments and malformed stanzas are
/// skipped rather than failing the whole file: it is hand-editable, and a
/// typo should not lose every remembered mount.
pub fn parse(text: &str) -> Vec<Profile> {
    let mut out = Vec::new();
    let mut cur = Builder::default();
    let mut in_mount = false;
    let flush = |cur: &mut Builder, in_mount: &mut bool, out: &mut Vec<Profile>| {
        if *in_mount {
            if let Some(p) = std::mem::take(cur).build() {
                out.push(p);
            } else {
                *cur = Builder::default();
            }
        }
        *in_mount = false;
    };
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            flush(&mut cur, &mut in_mount, &mut out);
            in_mount = line.eq_ignore_ascii_case("[mount]");
            continue;
        }
        if !in_mount {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        match key.to_ascii_lowercase().as_str() {
            "uuid" => cur.uuid = value.to_ascii_lowercase(),
            "label" => cur.label = value.to_string(),
            "letter" => {
                cur.letter = value
                    .chars()
                    .find(|c| c.is_ascii_alphabetic())
                    .map(|c| c.to_ascii_uppercase())
            }
            "read_only" => cur.read_only = parse_bool(value),
            "autostart" => cur.autostart = parse_bool(value),
            "disk" => cur.disk = value.parse().ok(),
            "partition" => cur.partition = value.parse().ok(),
            "image" if !value.is_empty() => {
                cur.image = Some(PathBuf::from(value));
            }
            _ => {}
        }
    }
    flush(&mut cur, &mut in_mount, &mut out);
    out
}

/// Parse the `[settings]` stanza; absent keys keep their defaults.
pub fn parse_settings(text: &str) -> Settings {
    let mut settings = Settings::default();
    let mut in_settings = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            in_settings = line.eq_ignore_ascii_case("[settings]");
            continue;
        }
        if !in_settings {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            if key.trim().eq_ignore_ascii_case("hide_dotfiles") {
                settings.hide_dotfiles = parse_bool(value);
            }
        }
    }
    settings
}

pub fn serialize(profiles: &[Profile], settings: &Settings) -> String {
    let mut out = String::from(
        "# Remembered ext4-winfsp mounts.  The tray rewrites this file; hand edits\n\
         # are picked up at the next tray start.  Disk mounts are found again\n\
         # by filesystem UUID, so the disk/partition numbers may go stale.\n",
    );
    out.push_str(&format!(
        "\n[settings]\nhide_dotfiles={}\n",
        if settings.hide_dotfiles {
            "true"
        } else {
            "false"
        }
    ));
    for p in profiles {
        out.push_str("\n[mount]\n");
        if !p.uuid.is_empty() {
            out.push_str(&format!("uuid={}\n", p.uuid));
        }
        if !p.label.is_empty() {
            out.push_str(&format!("label={}\n", p.label));
        }
        out.push_str(&format!("letter={}:\n", p.letter));
        out.push_str(&format!(
            "read_only={}\n",
            if p.read_only { "true" } else { "false" }
        ));
        out.push_str(&format!(
            "autostart={}\n",
            if p.autostart { "true" } else { "false" }
        ));
        match &p.source {
            Source::Disk { disk, partition } => {
                out.push_str(&format!("disk={disk}\npartition={partition}\n"));
            }
            Source::Image { path } => {
                out.push_str(&format!("image={}\n", path.display()));
            }
        }
    }
    out
}

/// The directory holding the config and the tray log.
pub fn data_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|d| d.join("ext4-winfsp"))
}

pub fn log_path() -> Option<PathBuf> {
    data_dir().map(|d| d.join("tray.log"))
}

/// Append a line to the tray log (best effort; the tray has no console).
pub fn log_line(message: &str) {
    let Some(path) = log_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        use std::io::Write;
        let _ = writeln!(f, "[{stamp}] {message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk_profile() -> Profile {
        Profile {
            uuid: "01234567-89ab-cdef-0123-456789abcdef".into(),
            label: "my stick".into(),
            letter: 'G',
            read_only: false,
            autostart: true,
            source: Source::Disk {
                disk: 3,
                partition: 1,
            },
        }
    }

    #[test]
    fn round_trip() {
        let image = Profile {
            uuid: String::new(),
            label: String::new(),
            letter: 'H',
            read_only: true,
            autostart: false,
            source: Source::Image {
                path: PathBuf::from(r"C:\images\disk=1.img"),
            },
        };
        let profiles = vec![disk_profile(), image];
        assert_eq!(parse(&serialize(&profiles, &Settings::default())), profiles);
    }

    #[test]
    fn settings_round_trip_and_default() {
        assert!(Settings::default().hide_dotfiles);
        assert!(parse_settings("").hide_dotfiles);
        assert!(parse_settings("[settings]\nhide_dotfiles=true\n").hide_dotfiles);
        assert!(!parse_settings("[settings]\nhide_dotfiles=false\n").hide_dotfiles);
        // A hide_dotfiles key inside a [mount] stanza is not a setting.
        assert!(parse_settings("[mount]\nhide_dotfiles=false\n").hide_dotfiles);
        let off = Settings {
            hide_dotfiles: false,
        };
        assert_eq!(parse_settings(&serialize(&[], &off)), off);
    }

    #[test]
    fn malformed_stanzas_are_skipped_not_fatal() {
        let text = "\
# comment\n\
[mount]\n\
uuid=AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE\n\
letter=g:\n\
disk=2\n\
partition=3\n\
unknown_key=whatever\n\
garbage line\n\
\n\
[mount]\n\
letter=Q:\n\
image=C:\\img\\x.img\n\
\n\
[mount]\n\
disk=1\n\
\n\
[other]\n\
uuid=ignored\n\
";
        let profiles = parse(text);
        assert_eq!(profiles.len(), 2);
        assert_eq!(profiles[0].uuid, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
        assert_eq!(profiles[0].letter, 'G');
        assert!(!profiles[0].autostart);
        assert_eq!(profiles[1].letter, 'Q');
        assert!(matches!(profiles[1].source, Source::Image { .. }));
    }

    #[test]
    fn display_name_skips_legacy_uuid_labels() {
        let mut p = disk_profile();
        p.label = "volume 01234567".into();
        assert_eq!(p.display_name(), "disk 3 partition 1");
        p.label = "Samsung SSD 980 PRO 500GB partition 1".into();
        assert_eq!(p.display_name(), "Samsung SSD 980 PRO 500GB partition 1");
        p.label = "volume of data".into();
        assert_eq!(p.display_name(), "volume of data");
    }

    #[test]
    fn a_disk_profile_needs_a_uuid() {
        let text = "[mount]\nletter=G:\ndisk=1\npartition=1\n";
        assert!(parse(text).is_empty());
    }
}

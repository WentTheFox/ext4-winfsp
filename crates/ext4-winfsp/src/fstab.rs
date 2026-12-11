//! Where a Linux symlink's absolute target really lives.
//!
//! ext4 stores a link's text as `ln -s` was given it, e.g.
//! `/mnt/d/Backups/x`.  What that means depends on what the Linux system had
//! mounted, and the volume says so itself in `/etc/fstab`:
//!
//! * an NTFS / FAT / exFAT entry is a Windows volume, so the link leads to that
//!   volume's drive letter on this PC;
//! * a bind mount makes one directory appear at another path, so the link
//!   leads where the bind points;
//! * anything else (tmpfs, sshfs, other ext4) cannot be reached from here, and
//!   a path no entry covers is on the volume itself.

/// A path as components, without the separators.
pub type Path = Vec<Vec<u8>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Another filesystem of this PC, by drive (`D:`).
    Drive(String),
    /// A directory of the Linux system that appears under the mount point.
    Bind(Path),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub mountpoint: Path,
    pub target: Target,
}

/// Where an absolute Linux path leads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    /// On a Windows drive (`D:`), at this path below its root.
    Drive(String, Path),
    /// On the volume being mounted.
    Volume(Path),
}

/// What the driver knows about the Linux system the volume belongs to.
#[derive(Debug, Default)]
pub struct LinkMap {
    /// `X:` when this volume is mounted on a drive letter.
    pub mount_root: Option<String>,
    entries: Vec<Entry>,
}

/// Filesystem types that are volumes Windows has too.
const WINDOWS_TYPES: &[&str] = &[
    "ntfs", "ntfs3", "ntfs-3g", "fuseblk", "vfat", "exfat", "msdos",
];

/// How many binds one path may go through (they can be chained or loop).
const MAX_BINDS: usize = 8;

pub fn components(path: &[u8]) -> Path {
    let mut out: Path = Vec::new();
    for part in path.split(|&b| b == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                out.pop();
            }
            p => out.push(p.to_vec()),
        }
    }
    out
}

/// Undo fstab's `\040`-style octal escapes (a space in a path is `\040`).
fn unescape(field: &str) -> String {
    let b = field.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 4 <= b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Read the entries that matter from an fstab.  `drive_for` turns a device
/// spec (`UUID=...`, `LABEL=...`, `/dev/disk/by-uuid/...`) into a drive
/// letter of this PC, if that volume is attached.
pub fn parse(text: &str, drive_for: &dyn Fn(&str) -> Option<String>) -> Vec<Entry> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 3 {
            continue;
        }
        let (spec, mountpoint, fstype) = (unescape(fields[0]), unescape(fields[1]), fields[2]);
        let options = fields.get(3).copied().unwrap_or("");
        if !mountpoint.starts_with('/') || mountpoint == "/" {
            continue;
        }
        let is_bind = options.split(',').any(|o| matches!(o, "bind" | "rbind"))
            || matches!(fstype, "bind" | "rbind");
        let target = if is_bind {
            if !spec.starts_with('/') {
                continue;
            }
            Target::Bind(components(spec.as_bytes()))
        } else if WINDOWS_TYPES.contains(&fstype) {
            match drive_for(&spec) {
                Some(drive) => Target::Drive(drive),
                None => continue,
            }
        } else {
            continue;
        };
        entries.push(Entry {
            mountpoint: components(mountpoint.as_bytes()),
            target,
        });
    }
    entries
}

impl LinkMap {
    #[cfg(test)]
    pub fn new(mount_root: Option<String>, entries: Vec<Entry>) -> Self {
        let mut map = LinkMap {
            mount_root,
            entries: Vec::new(),
        };
        map.set_entries(entries);
        map
    }

    /// Where the Linux system mounted the Windows volume `drive` (`D:`), if
    /// the fstab says.
    pub fn mountpoint_of_drive(&self, drive: &str) -> Option<&Path> {
        self.entries.iter().find_map(|e| match &e.target {
            Target::Drive(d) if d.eq_ignore_ascii_case(drive) => Some(&e.mountpoint),
            _ => None,
        })
    }

    pub fn set_entries(&mut self, mut entries: Vec<Entry>) {
        // Longest mount point first, so the most specific one wins.
        entries.sort_by_key(|e| std::cmp::Reverse(e.mountpoint.len()));
        self.entries = entries;
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Where the absolute Linux path `path` leads.
    pub fn locate(&self, path: &[u8]) -> Location {
        let mut comps = components(path);
        for _ in 0..=MAX_BINDS {
            let hit = self
                .entries
                .iter()
                .find(|e| comps.starts_with(&e.mountpoint));
            match hit {
                Some(Entry {
                    target: Target::Drive(drive),
                    mountpoint,
                }) => return Location::Drive(drive.clone(), comps[mountpoint.len()..].to_vec()),
                Some(Entry {
                    target: Target::Bind(source),
                    mountpoint,
                }) => {
                    let mut next = source.clone();
                    next.extend_from_slice(&comps[mountpoint.len()..]);
                    comps = next;
                }
                None => return Location::Volume(comps),
            }
        }
        // A bind loop: give up and say it is on the volume.
        Location::Volume(comps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drives(spec: &str) -> Option<String> {
        match spec {
            "UUID=C09C63AB9C639AA4" => Some("D:".into()),
            "UUID=56084E44084E237B" => Some("C:".into()),
            "LABEL=Games" => Some("G:".into()),
            _ => None,
        }
    }

    const FSTAB: &str = "
# <file system> <mount point> <type> <options> <dump> <pass>
UUID=4C09-4F26                            /boot          vfat    defaults,umask=0077 0 2
UUID=5ad1ee2f-0e7e-4af8-ad17-8d5cbc843006 /              ext4    defaults,noatime 0 1
tmpfs                                     /tmp           tmpfs   defaults,noatime,mode=1777 0 0
UUID=C09C63AB9C639AA4                      /mnt/d         ntfs-3g uid=1000,gid=1000,nofail 0 0
UUID=56084E44084E237B                      /mnt/c         ntfs-3g uid=1000,gid=1000,nofail 0 0
went@rpi5.local:/mnt/XS1000  /mnt/XS1000  fuse.sshfs  _netdev,nofail,reconnect  0 0
/home/went/Claude /mnt/d/Backups/Claude none bind,nofail 0 0
LABEL=Games /mnt/with\\040space exfat defaults 0 0
";

    fn map() -> LinkMap {
        LinkMap::new(Some("R:".into()), parse(FSTAB, &drives))
    }

    #[test]
    fn only_windows_volumes_and_binds_are_kept() {
        // d, c, the bind and exfat; /boot's vfat is not attached (no drive),
        // and tmpfs, sshfs and the root itself are ignored.
        assert_eq!(map().len(), 4);
    }

    #[test]
    fn a_mounted_ntfs_volume_leads_to_its_drive() {
        assert_eq!(
            map().locate(b"/mnt/d/Games/x.txt"),
            Location::Drive("D:".into(), components(b"Games/x.txt"))
        );
        assert_eq!(
            map().locate(b"/mnt/c"),
            Location::Drive("C:".into(), vec![])
        );
    }

    #[test]
    fn a_bind_mount_wins_over_the_volume_it_sits_on() {
        // On the Linux system /mnt/d/Backups/Claude *is* /home/went/Claude.
        assert_eq!(
            map().locate(b"/mnt/d/Backups/Claude/Linux/.claude.json"),
            Location::Volume(components(b"/home/went/Claude/Linux/.claude.json"))
        );
        // The rest of D: is still D:.
        assert_eq!(
            map().locate(b"/mnt/d/Backups/Other"),
            Location::Drive("D:".into(), components(b"Backups/Other"))
        );
    }

    #[test]
    fn unlisted_paths_and_lookalikes_stay_on_the_volume() {
        assert_eq!(
            map().locate(b"/home/went/.steam/steam.pid"),
            Location::Volume(components(b"/home/went/.steam/steam.pid"))
        );
        // /mnt/e is not in the fstab, so it is not assumed to be a drive.
        assert_eq!(
            map().locate(b"/mnt/e/x"),
            Location::Volume(components(b"/mnt/e/x"))
        );
        // A component that merely starts like a mount point is not inside it.
        assert_eq!(
            map().locate(b"/mnt/dd/x"),
            Location::Volume(components(b"/mnt/dd/x"))
        );
    }

    #[test]
    fn escaped_spaces_and_labels_work() {
        assert_eq!(
            map().locate(b"/mnt/with space/a"),
            Location::Drive("G:".into(), components(b"a"))
        );
    }

    #[test]
    fn dot_dot_cannot_escape_a_mount_point_lexically() {
        assert_eq!(
            map().locate(b"/mnt/d/x/../../c/y"),
            Location::Drive("C:".into(), components(b"y"))
        );
    }

    #[test]
    fn a_bind_loop_terminates() {
        let text = "/a /b none bind 0 0\n/b /a none bind 0 0\n";
        let m = LinkMap::new(None, parse(text, &drives));
        assert!(matches!(m.locate(b"/a/x"), Location::Volume(_)));
    }

    #[test]
    fn an_empty_map_puts_everything_on_the_volume() {
        assert_eq!(
            LinkMap::default().locate(b"/etc/hosts"),
            Location::Volume(components(b"/etc/hosts"))
        );
    }
}

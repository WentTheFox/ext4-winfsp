//! A private pipe into a running mount, for what WinFsp has no request for.
//!
//! Windows has no way to ask a filesystem driver for a hard link through
//! WinFsp (there is no such request), so `ext4-winfsp link` asks the mount
//! process directly.  The pipe is named after the process id and only the
//! account that runs the mount may open it.
//!
//! The same pipe carries `stat`, `chmod` and `chown`: Windows APIs (the C
//! runtime, Python, Node, git) cannot read or write POSIX modes, only the
//! ACL tools can, so these ask the mount for the real ext4 values.
//!
//! Request (text, one item per line), full Windows paths:
//!   `LINK`, the existing file, the new name
//!   `STAT`, the path
//!   `CHMOD`, the path, the mode (octal or symbolic, see [`apply_mode`])
//!   `CHOWN`, the path, the uid or `-`, the gid or `-`
//! Reply: `OK` or `OK <text>`, or `ERR <message>`.

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::sync::{Mutex, Weak};

use anyhow::{bail, Context, Result};
use ext4fs::Fs;

use crate::map;

pub fn pipe_path(pid: u32) -> String {
    format!(r"\\.\pipe\ext4-winfsp-link-{pid}")
}

/// Normalise a path for comparing: no `\\?\` prefix, lower case, no trailing
/// separator.
fn normal(path: &str) -> String {
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    path.trim_end_matches('\\').to_lowercase()
}

/// `path` relative to the mount root, starting with a separator, or `None`
/// when it is somewhere else.
fn under_root(root: &str, path: &str) -> Option<String> {
    let (root, path_lower) = (normal(root), normal(path));
    let rest = path_lower.strip_prefix(&root)?;
    if !rest.is_empty() && !rest.starts_with('\\') {
        return None;
    }
    // Keep the caller's capitalisation for the part below the root.
    let original = path.strip_prefix(r"\\?\").unwrap_or(path);
    let tail = &original[root.len().min(original.len())..];
    Some(if tail.is_empty() {
        "\\".to_string()
    } else {
        tail.to_string()
    })
}

/// Make the hard link `new` -> `existing`, both full Windows paths on this mount.
fn link(fs: &Mutex<Fs>, root: &str, existing: &str, new: &str) -> Result<()> {
    let Some(existing) = under_root(root, existing) else {
        bail!("{existing} is not on this mount");
    };
    let Some(new) = under_root(root, new) else {
        bail!("{new} is not on this mount");
    };
    let to_components = |path: &str| -> Result<Vec<Vec<u8>>> {
        let wide = widestring::U16CString::from_str(path).context("invalid path")?;
        Ok(map::path_to_components(&wide))
    };
    let existing = to_components(&existing)?;
    let mut new = to_components(&new)?;
    let Some(name) = new.pop() else {
        bail!("the new name is the mount root");
    };
    let mut fs = fs.lock().unwrap();
    let refs: Vec<&[u8]> = existing.iter().map(Vec::as_slice).collect();
    let ino = fs
        .resolve(&refs)
        .context("the existing file was not found")?;
    let refs: Vec<&[u8]> = new.iter().map(Vec::as_slice).collect();
    let parent = fs
        .resolve(&refs)
        .context("the folder for the new name was not found")?;
    fs.hard_link(parent, &name, ino)?;
    fs.flush()?;
    Ok(())
}

/// How many lines a request with this first line has.
fn request_lines(verb: &str) -> usize {
    match verb {
        "STAT" => 2,
        "CHOWN" => 4,
        _ => 3,
    }
}

/// Resolve `path` (a full Windows path) to its inode number on this mount.
fn resolve_path(fs: &mut Fs, root: &str, path: &str) -> Result<u32> {
    let Some(rel) = under_root(root, path) else {
        bail!("{path} is not on this mount");
    };
    let wide = widestring::U16CString::from_str(&rel).context("invalid path")?;
    let components = map::path_to_components(&wide);
    let refs: Vec<&[u8]> = components.iter().map(Vec::as_slice).collect();
    let ino = fs.resolve(&refs).context("the file was not found")?;
    Ok(ino)
}

/// The permission bits (`0o7777`) that `spec` turns `current` into.
///
/// `spec` is octal (`640`, `0755`, `4755`) or a comma separated list of
/// symbolic clauses `[ugoa]*[+-=][rwxst]*` (`u+x`, `go-w`, `a=rX`).  `X` sets
/// execute only on folders or when some execute bit is already set.
pub fn apply_mode(current: u32, is_dir: bool, spec: &str) -> Result<u32, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("the mode is empty".into());
    }
    if spec.bytes().all(|b| b.is_ascii_digit()) {
        let value =
            u32::from_str_radix(spec, 8).map_err(|_| format!("{spec:?} is not an octal mode"))?;
        if value > 0o7777 {
            return Err(format!("{spec:?} is out of range"));
        }
        return Ok(value);
    }
    let mut mode = current & 0o7777;
    for clause in spec.split(',') {
        let op_at = clause
            .find(['+', '-', '='])
            .ok_or_else(|| format!("{clause:?} has no + - or ="))?;
        let (who, rest) = clause.split_at(op_at);
        let op = rest.as_bytes()[0];
        let perms = &rest[1..];
        let mut who_mask = 0u32;
        for c in who.chars() {
            who_mask |= match c {
                'u' => 0o4700,
                'g' => 0o2070,
                'o' => 0o1007,
                'a' => 0o7777,
                _ => return Err(format!("{c:?} is not u, g, o or a")),
            };
        }
        // No class named means all, like chmod without a umask.
        let who_mask = if who_mask == 0 { 0o7777 } else { who_mask };
        let mut bits = 0u32;
        for c in perms.chars() {
            bits |= match c {
                'r' => 0o444,
                'w' => 0o222,
                'x' => 0o111,
                'X' if is_dir || current & 0o111 != 0 => 0o111,
                'X' => 0,
                's' => 0o6000,
                't' => 0o1000,
                _ => return Err(format!("{c:?} is not r, w, x, X, s or t")),
            };
        }
        let bits = bits & who_mask;
        match op {
            b'+' => mode |= bits,
            b'-' => mode &= !bits,
            _ => mode = (mode & !who_mask) | bits,
        }
    }
    Ok(mode)
}

fn stat(fs: &Mutex<Fs>, root: &str, path: &str) -> Result<String> {
    let mut fs = fs.lock().unwrap();
    let ino = resolve_path(&mut fs, root, path)?;
    let inode = fs.read_inode(ino)?;
    Ok(format!(
        "{:04o} {} {} {:06o}",
        inode.mode() & 0o7777,
        inode.uid(),
        inode.gid(),
        inode.mode()
    ))
}

fn chmod(fs: &Mutex<Fs>, root: &str, path: &str, spec: &str) -> Result<String> {
    let mut fs = fs.lock().unwrap();
    let ino = resolve_path(&mut fs, root, path)?;
    let mut inode = fs.read_inode(ino)?;
    if inode.is_symlink() {
        bail!("{path} is a symlink; its mode cannot be changed");
    }
    let perms = apply_mode(inode.mode(), inode.is_dir(), spec).map_err(anyhow::Error::msg)?;
    inode.set_mode((inode.mode() & !0o7777) | perms);
    fs.write_inode(ino, &mut inode)?;
    fs.flush()?;
    Ok(format!("{perms:04o}"))
}

fn chown(fs: &Mutex<Fs>, root: &str, path: &str, uid: &str, gid: &str) -> Result<String> {
    let parse = |text: &str| -> Result<Option<u32>> {
        if text == "-" {
            return Ok(None);
        }
        text.parse::<u32>()
            .map(Some)
            .map_err(|_| anyhow::anyhow!("{text:?} is not a numeric id"))
    };
    let (uid, gid) = (parse(uid)?, parse(gid)?);
    let mut fs = fs.lock().unwrap();
    let ino = resolve_path(&mut fs, root, path)?;
    let mut inode = fs.read_inode(ino)?;
    if let Some(uid) = uid {
        inode.set_uid(uid);
    }
    if let Some(gid) = gid {
        inode.set_gid(gid);
    }
    let reply = format!("{} {}", inode.uid(), inode.gid());
    fs.write_inode(ino, &mut inode)?;
    fs.flush()?;
    Ok(reply)
}

fn handle(fs: &Mutex<Fs>, root: &str, request: &str) -> Result<String> {
    let mut lines = request.lines();
    match (lines.next(), lines.next(), lines.next(), lines.next()) {
        (Some("LINK"), Some(existing), Some(new), _) => {
            link(fs, root, existing, new).map(|()| String::new())
        }
        (Some("STAT"), Some(path), _, _) => stat(fs, root, path),
        (Some("CHMOD"), Some(path), Some(spec), _) => chmod(fs, root, path, spec),
        (Some("CHOWN"), Some(path), Some(uid), Some(gid)) => chown(fs, root, path, uid, gid),
        _ => bail!("unknown request"),
    }
}

/// Serve the pipe on a background thread for as long as the process lives.
///
/// The thread only borrows the filesystem for the length of a request.  If it
/// kept a strong reference, the filesystem would outlive the mount and never
/// be closed cleanly (journal emptied, volume marked clean).
pub fn serve(fs: Weak<Mutex<Fs>>, root: String) -> Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        FlushFileBuffers, ReadFile, WriteFile, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    // Only the account running the mount (and SYSTEM) may talk to it.
    let sddl = format!(
        "D:P(A;;GA;;;{})(A;;GA;;;SY)",
        crate::acl::current_user_sid()?
    );
    let sddl: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: standard conversion; the result is freed when the thread ends.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    } == 0
    {
        bail!("cannot build the pipe's security descriptor");
    }
    let name: Vec<u16> = pipe_path(std::process::id())
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // Raw pointers cannot cross threads; carry the address.
    let descriptor_addr = descriptor as usize;

    std::thread::Builder::new()
        .name("ext4-winfsp-control".into())
        .spawn(move || {
            let attributes = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor_addr as *mut _,
                bInheritHandle: 0,
            };
            loop {
                // SAFETY: plain pipe calls on a handle this loop owns.
                let pipe = unsafe {
                    CreateNamedPipeW(
                        name.as_ptr(),
                        PIPE_ACCESS_DUPLEX,
                        PIPE_TYPE_BYTE
                            | PIPE_READMODE_BYTE
                            | PIPE_WAIT
                            | PIPE_REJECT_REMOTE_CLIENTS,
                        1,
                        4096,
                        4096,
                        0,
                        &attributes,
                    )
                };
                if pipe == INVALID_HANDLE_VALUE {
                    tracing::warn!("control pipe: cannot be created; links are unavailable");
                    break;
                }
                // ERROR_PIPE_CONNECTED (a client got in first) is also success.
                unsafe { ConnectNamedPipe(pipe, std::ptr::null_mut()) };
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                // The request is a few newline-ended lines (the first names
                // how many), then the client waits.
                loop {
                    let first = request.split(|&b| b == b'\n').next().unwrap_or(&[]);
                    let wanted = request_lines(&String::from_utf8_lossy(first));
                    let have = request.iter().filter(|&&b| b == b'\n').count();
                    if (have >= wanted && have > 0) || request.len() >= 16384 {
                        break;
                    }
                    let mut got = 0u32;
                    let ok = unsafe {
                        ReadFile(
                            pipe,
                            buf.as_mut_ptr().cast(),
                            buf.len() as u32,
                            &mut got,
                            std::ptr::null_mut(),
                        )
                    };
                    if ok == 0 || got == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..got as usize]);
                }
                let outcome = match fs.upgrade() {
                    Some(fs) => handle(&fs, &root, &String::from_utf8_lossy(&request)),
                    None => Err(anyhow::anyhow!("the volume is being unmounted")),
                };
                let reply = match outcome {
                    Ok(text) if text.is_empty() => "OK\n".to_string(),
                    Ok(text) => format!("OK {text}\n"),
                    Err(e) => format!("ERR {e:#}\n"),
                };
                let mut written = 0u32;
                unsafe {
                    WriteFile(
                        pipe,
                        reply.as_ptr().cast(),
                        reply.len() as u32,
                        &mut written,
                        std::ptr::null_mut(),
                    );
                    FlushFileBuffers(pipe);
                    DisconnectNamedPipe(pipe);
                    CloseHandle(pipe);
                }
            }
            // SAFETY: allocated by the conversion above.
            unsafe { LocalFree(descriptor_addr as *mut _) };
        })
        .context("cannot start the control thread")?;
    Ok(())
}

/// Send one request to the mount process `pid`; the text after `OK`.
fn ask(pid: u32, request: &str) -> Result<String> {
    let mut pipe = OpenOptions::new()
        .read(true)
        .write(true)
        .open(pipe_path(pid))
        .with_context(|| format!("cannot reach mount {pid}"))?;
    pipe.write_all(request.as_bytes())?;
    pipe.flush()?;
    // One line: reading to the end would also see the server hang up.
    let mut reply = String::new();
    BufReader::new(pipe).read_line(&mut reply)?;
    let reply = reply.trim();
    match reply.strip_prefix("ERR ") {
        Some(message) => bail!("{message}"),
        None if reply == "OK" => Ok(String::new()),
        None => match reply.strip_prefix("OK ") {
            Some(text) => Ok(text.to_string()),
            None => bail!("unexpected reply {reply:?}"),
        },
    }
}

/// Ask the mount process `pid` to hard link `new` to `existing`.
pub fn request_link(pid: u32, existing: &str, new: &str) -> Result<()> {
    ask(pid, &format!("LINK\n{existing}\n{new}\n")).map(drop)
}

/// `mode uid gid fullmode` of `path`, as text.
pub fn request_stat(pid: u32, path: &str) -> Result<String> {
    // The blank line keeps an older mount, which waits for three lines, from
    // hanging on a two-line request; it answers `unknown request` instead.
    ask(pid, &format!("STAT\n{path}\n\n"))
}

/// Set the permission bits of `path`; returns the resulting octal mode.
pub fn request_chmod(pid: u32, path: &str, spec: &str) -> Result<String> {
    ask(pid, &format!("CHMOD\n{path}\n{spec}\n"))
}

/// Set the owner and/or group (`-` leaves one alone); returns `uid gid`.
pub fn request_chown(pid: u32, path: &str, uid: &str, gid: &str) -> Result<String> {
    ask(pid, &format!("CHOWN\n{path}\n{uid}\n{gid}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_apply_like_chmod() {
        assert_eq!(apply_mode(0o644, false, "600"), Ok(0o600));
        assert_eq!(apply_mode(0o644, false, "4755"), Ok(0o4755));
        assert_eq!(apply_mode(0o644, false, "u+x"), Ok(0o744));
        assert_eq!(apply_mode(0o644, false, "+x"), Ok(0o755));
        assert_eq!(apply_mode(0o777, false, "go-w"), Ok(0o755));
        assert_eq!(apply_mode(0o644, false, "a=rx"), Ok(0o555));
        assert_eq!(apply_mode(0o644, false, "u=rwx,go="), Ok(0o700));
        assert_eq!(apply_mode(0o644, false, "a+X"), Ok(0o644));
        assert_eq!(apply_mode(0o644, true, "a+X"), Ok(0o755));
        assert_eq!(apply_mode(0o644, false, "u+s"), Ok(0o4644));
        assert!(apply_mode(0o644, false, "u+q").is_err());
        assert!(apply_mode(0o644, false, "888").is_err());
        assert!(apply_mode(0o644, false, "17777").is_err());
        assert!(apply_mode(0o644, false, "").is_err());
    }

    #[test]
    fn paths_below_the_root_are_made_relative() {
        assert_eq!(
            under_root("X:", r"X:\a\b.txt").as_deref(),
            Some(r"\a\b.txt")
        );
        assert_eq!(
            under_root("X:", r"\\?\x:\A\b.txt").as_deref(),
            Some(r"\A\b.txt")
        );
        assert_eq!(under_root(r"X:\", r"X:\").as_deref(), Some("\\"));
        assert_eq!(
            under_root(r"C:\mnt\linux", r"C:\mnt\linux\f").as_deref(),
            Some(r"\f")
        );
        assert_eq!(under_root("X:", r"Y:\a"), None);
        // A sibling that merely starts with the same letters is elsewhere.
        assert_eq!(under_root(r"C:\mnt\linux", r"C:\mnt\linux2\f"), None);
    }
}

//! A private pipe into a running mount, for what WinFsp has no request for.
//!
//! Windows has no way to ask a filesystem driver for a hard link through
//! WinFsp (there is no such request), so `ext4-winfsp link` asks the mount
//! process directly.  The pipe is named after the process id and only the
//! account that runs the mount may open it.
//!
//! Request (text, one item per line):  `LINK`, the existing file, the new name
//! (full Windows paths).  Reply: `OK`, or `ERR <message>`.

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

fn handle(fs: &Mutex<Fs>, root: &str, request: &str) -> Result<()> {
    let mut lines = request.lines();
    match (lines.next(), lines.next(), lines.next()) {
        (Some("LINK"), Some(existing), Some(new)) => link(fs, root, existing, new),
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
                // The request is three newline-ended lines, then the client waits.
                while request.iter().filter(|&&b| b == b'\n').count() < 3 && request.len() < 16384 {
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
                    Ok(()) => "OK\n".to_string(),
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

/// Ask the mount process `pid` to hard link `new` to `existing`.
pub fn request_link(pid: u32, existing: &str, new: &str) -> Result<()> {
    let mut pipe = OpenOptions::new()
        .read(true)
        .write(true)
        .open(pipe_path(pid))
        .with_context(|| format!("cannot reach mount {pid}"))?;
    write!(pipe, "LINK\n{existing}\n{new}\n")?;
    pipe.flush()?;
    // One line: reading to the end would also see the server hang up.
    let mut reply = String::new();
    BufReader::new(pipe).read_line(&mut reply)?;
    match reply.trim().strip_prefix("ERR ") {
        Some(message) => bail!("{message}"),
        None if reply.trim() == "OK" => Ok(()),
        None => bail!("unexpected reply {reply:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

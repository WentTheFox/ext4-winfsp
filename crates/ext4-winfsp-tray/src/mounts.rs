//! Running `ext4-winfsp mount` as a hidden child, and reading its mind.
//!
//! A mount is a console process that prints `mounted ... on X:` once WinFsp
//! accepted it, then says nothing until it unmounts.  The tray spawns it with
//! stdout+stderr on one pipe and a reader thread blocks on that pipe — no
//! polling: a line means "mounted", end-of-file means "the child is gone",
//! and a broker refusal in the output means "retry read-only".

use std::path::PathBuf;

// ---- pure helpers (unit tested) ----------------------------------------------

/// Quote one command-line argument the way `CreateProcessW` consumers
/// (the CRT startup of `ext4-winfsp.exe`) expect.
pub fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.bytes().any(|b| b == b' ' || b == b'"') {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                // The runs themselves are doubled, plus one to escape the
                // quote, per CommandLineToArgvW/MSVC rules.
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
                out.push(c);
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// Drive letters not present in a `GetLogicalDrives` mask, excluding A:, B:
/// and C:.  A:/B: are the legacy floppy letters (Windows does not offer them
/// for volumes, and software treats them specially), and C: is Windows'
/// own system letter — offering it as a mount target is never useful.  The
/// tray therefore never proposes them (`ext4-winfsp mount` on the command line
/// still accepts any letter if asked explicitly).
pub fn free_letters(mask: u32) -> Vec<char> {
    ('D'..='Z')
        .filter(|c| mask & (1u32 << (*c as u32 - 'A' as u32)) == 0)
        .collect()
}

/// Why a mount child died before mounting, as far as its output shows.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// The broker refused read/write because the volume is not trusted.
    TrustDenied {
        uuid: Option<String>,
    },
    Other,
}

pub fn classify_failure(output: &str) -> Failure {
    match trust_uuid(output) {
        Some(uuid) => Failure::TrustDenied { uuid: Some(uuid) },
        None if output.contains("read/write is not enabled") => Failure::TrustDenied { uuid: None },
        None => Failure::Other,
    }
}

/// The UUID in the broker's "read/write is not enabled for volume <uuid>".
pub fn trust_uuid(output: &str) -> Option<String> {
    let at = output.find("read/write is not enabled for volume ")?;
    let rest = &output[at + "read/write is not enabled for volume ".len()..];
    let token: String = rest
        .chars()
        .take_while(|c| c.is_ascii_hexdigit() || *c == '-')
        .collect();
    is_uuid(&token).then_some(token.to_ascii_lowercase())
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && [8, 13, 18, 23].iter().all(|&i| b[i] == b'-')
        && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// The last two non-empty output lines, joined, capped for a balloon tip.
pub fn tail_summary(output: &str) -> String {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let start = lines.len().saturating_sub(2);
    let joined = lines[start..].join(" — ");
    if joined.chars().count() > 180 {
        let taken: String = joined.chars().take(177).collect();
        format!("{taken}…")
    } else {
        joined
    }
}

// ---- process handling --------------------------------------------------------

/// A spawned `ext4-winfsp` child plus the raw handles the tray keeps.
pub struct Spawned {
    pub pid: u32,
    /// Process handle (`HANDLE` as `usize`, so it can cross threads).
    pub process: usize,
    /// Read end of the child's stdout/stderr pipe.
    pub pipe_read: usize,
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn command_line(exe: &std::path::Path, args: &[String]) -> Vec<u16> {
    let mut line = quote_arg(&exe.to_string_lossy());
    for a in args {
        line.push(' ');
        line.push_str(&quote_arg(a));
    }
    wide(&line)
}

/// A `SECURITY_ATTRIBUTES` whose handles children may inherit.  Without
/// `bInheritHandle` the std handles we hand to `CreateProcessW` are not
/// inheritable and the child starts with no stdout at all.
#[cfg(windows)]
fn inheritable() -> windows_sys::Win32::Security::SECURITY_ATTRIBUTES {
    windows_sys::Win32::Security::SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<windows_sys::Win32::Security::SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    }
}

#[cfg(windows)]
fn nul_handle(access: u32) -> Option<usize> {
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let nul = wide("NUL");
    let sa = inheritable();
    let h = unsafe {
        CreateFileW(
            nul.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &sa,
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    (!h.is_null() && h as isize != -1).then_some(h as usize)
}

/// Run `exe args` with std handles taken from the given handles (0 = inherit
/// nothing usable — always pass real ones), `CREATE_NO_WINDOW`, and return
/// `(process handle, pid, thread handle)`.
#[cfg(windows)]
fn spawn(
    exe: &std::path::Path,
    args: &[String],
    stdin: usize,
    stdout: usize,
    stderr: usize,
) -> Result<(usize, u32, usize), String> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, CREATE_NO_WINDOW, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
    };

    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    startup.dwFlags = STARTF_USESTDHANDLES;
    startup.hStdInput = stdin as HANDLE;
    startup.hStdOutput = stdout as HANDLE;
    startup.hStdError = stderr as HANDLE;
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let mut cmdline = command_line(exe, args);
    // SAFETY: all pointers are valid for the call; handles are inheritable
    // (CreatePipe/CreateFileW handles are inheritable by default here).
    let ok = unsafe {
        CreateProcessW(
            std::ptr::null(),
            cmdline.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            CREATE_NO_WINDOW,
            std::ptr::null_mut(),
            std::ptr::null(),
            &startup,
            &mut info,
        )
    };
    if ok == 0 {
        return Err(format!(
            "cannot start {}: {}",
            exe.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok((
        info.hProcess as usize,
        info.dwProcessId,
        info.hThread as usize,
    ))
}

/// Spawn `ext4-winfsp mount ...` with a pipe for its output (stdout+stderr on the
/// same handle).  The caller owns `pipe_read` and the process handle.
#[cfg(windows)]
pub fn spawn_mount(exe: &std::path::Path, args: &[String]) -> Result<Spawned, String> {
    use windows_sys::Win32::Foundation::GENERIC_READ;
    use windows_sys::Win32::System::Pipes::CreatePipe;

    let (mut read_end, mut write_end) = (std::ptr::null_mut(), std::ptr::null_mut());
    let sa = inheritable();
    // SAFETY: plain pipe creation into two out handles.
    if unsafe { CreatePipe(&mut read_end, &mut write_end, &sa, 0) } == 0 {
        return Err(format!(
            "cannot create a pipe: {}",
            std::io::Error::last_os_error()
        ));
    }
    let nul_in = nul_handle(GENERIC_READ).unwrap_or(0);
    let result = spawn(exe, args, nul_in, write_end as usize, write_end as usize);
    // The write end (and the NUL input) are the child's now.
    close_handle(write_end as usize);
    if nul_in != 0 {
        close_handle(nul_in);
    }
    match result {
        Ok((process, pid, thread)) => {
            close_handle(thread);
            Ok(Spawned {
                pid,
                process,
                pipe_read: read_end as usize,
            })
        }
        Err(e) => {
            close_handle(read_end as usize);
            Err(e)
        }
    }
}

/// Spawn `ext4-winfsp unmount <pid>` detached, output to NUL, and forget it.
#[cfg(windows)]
pub fn spawn_detached(exe: &std::path::Path, args: &[String]) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};

    let nul_in = nul_handle(GENERIC_READ).unwrap_or(0);
    let nul_out = nul_handle(GENERIC_WRITE).unwrap_or(0);
    let result = spawn(exe, args, nul_in, nul_out, nul_out);
    if nul_in != 0 {
        close_handle(nul_in);
    }
    if nul_out != 0 {
        close_handle(nul_out);
    }
    match result {
        Ok((process, _pid, thread)) => {
            close_handle(process);
            close_handle(thread);
            Ok(())
        }
        Err(e) => Err(e),
    }
}

#[cfg(windows)]
pub fn close_handle(handle: usize) {
    if handle != 0 {
        // SAFETY: the handle is ours.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(handle as _) };
    }
}

/// One blocking read from a pipe handle; `None` at end-of-file or on error.
#[cfg(windows)]
pub fn read_some(handle: usize, buf: &mut [u8]) -> Option<usize> {
    use windows_sys::Win32::Storage::FileSystem::ReadFile;

    let mut got = 0u32;
    // SAFETY: valid handle and buffer.
    let ok = unsafe {
        ReadFile(
            handle as _,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            &mut got,
            std::ptr::null_mut(),
        )
    };
    (ok != 0 && got > 0).then_some(got as usize)
}

/// The exit code of a finished process handle (259 = still running).
#[cfg(windows)]
pub fn exit_code(handle: usize) -> Option<u32> {
    use windows_sys::Win32::System::Threading::GetExitCodeProcess;

    let mut code = 0u32;
    // SAFETY: valid process handle.
    let ok = unsafe { GetExitCodeProcess(handle as _, &mut code) };
    (ok != 0).then_some(code)
}

/// Pids of running `ext4-winfsp.exe` mounts (identified by their stop event),
/// mirroring `ext4-winfsp unmount` with no argument.
#[cfg(windows)]
pub fn running_mount_pids() -> Vec<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{OpenEventW, EVENT_MODIFY_STATE};

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut pids = Vec::new();
    let mut ok = unsafe { Process32FirstW(snapshot, &mut entry) };
    while ok != 0 {
        let exe = String::from_utf16_lossy(&entry.szExeFile);
        let exe = exe.trim_end_matches('\0');
        if exe.eq_ignore_ascii_case("ext4-winfsp.exe") {
            let name = wide(&format!("Local\\ext4-winfsp-stop-{}", entry.th32ProcessID));
            let event: HANDLE = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
            if !event.is_null() {
                unsafe { CloseHandle(event) };
                pids.push(entry.th32ProcessID);
            }
        }
        ok = unsafe { Process32NextW(snapshot, &mut entry) };
    }
    unsafe { CloseHandle(snapshot) };
    pids
}

/// This executable's full path.
#[cfg(windows)]
pub fn current_exe_path() -> PathBuf {
    use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;

    let mut buf = vec![0u16; 1024];
    // SAFETY: null module = this process; buffer sized above.
    let len =
        unsafe { GetModuleFileNameW(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 {
        return PathBuf::from("ext4-winfsp-tray.exe");
    }
    buf.truncate(len as usize);
    PathBuf::from(String::from_utf16_lossy(&buf))
}

/// This executable's directory (`ext4-winfsp.exe` sits next to the tray in the
/// installer layout; fall back to the bare name so `PATH` is searched).
#[cfg(windows)]
pub fn ext4_winfsp_path() -> PathBuf {
    let me = current_exe_path();
    match me.parent() {
        Some(dir) => {
            let candidate = dir.join("ext4-winfsp.exe");
            if candidate.exists() {
                candidate
            } else {
                PathBuf::from("ext4-winfsp.exe")
            }
        }
        None => PathBuf::from("ext4-winfsp.exe"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(quote_arg("mount"), "mount");
        assert_eq!(quote_arg("G:"), "G:");
        assert_eq!(quote_arg(r"C:\my images\a.img"), r#""C:\my images\a.img""#);
        assert_eq!(quote_arg(""), r#""""#);
        assert_eq!(quote_arg(r"a\\"), r"a\\");
        assert_eq!(quote_arg(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(quote_arg(r"trail space \"), r#""trail space \\""#);
    }

    #[test]
    fn letters() {
        // A and C used.
        assert_eq!(free_letters(0b101).first(), Some(&'D'));
        // A:, B: and C: are never offered, even when the mask says free.
        assert!(free_letters(0).len() == 23);
        assert!(!free_letters(0).contains(&'A'));
        assert!(!free_letters(0).contains(&'B'));
        assert!(!free_letters(0).contains(&'C'));
        assert!(free_letters(u32::MAX).is_empty());
    }

    /// End to end with the real `ext4-winfsp`: spawn a mount the tray way
    /// (hidden, output on a pipe), see its `mounted` line, see the drive,
    /// then unmount it detached and see the pipe reach EOF.  Skips itself
    /// when the generated test image or a built `ext4-winfsp.exe` is absent,
    /// like the image tests in `ext4fs`.
    #[cfg(windows)]
    #[test]
    fn tray_spawned_mount_round_trip() {
        use std::path::Path;
        use std::sync::mpsc;
        use std::time::Duration;

        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let image = root.join("tests/images/generated/default.img");
        if !image.exists() {
            return;
        }
        let exe = ["debug", "release"]
            .iter()
            .map(|p| root.join("target").join(p).join("ext4-winfsp.exe"))
            .find(|p| p.exists());
        let Some(exe) = exe else {
            return;
        };
        let Some(letter) =
            free_letters(unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() })
                .into_iter()
                .find(|c| *c >= 'E')
                .or_else(|| {
                    free_letters(unsafe {
                        windows_sys::Win32::Storage::FileSystem::GetLogicalDrives()
                    })
                    .into_iter()
                    .next()
                })
        else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("tray-mount.img");
        std::fs::copy(&image, &copy).unwrap();

        let spawned = spawn_mount(
            &exe,
            &[
                "mount".to_string(),
                copy.to_string_lossy().into_owned(),
                format!("{letter}:"),
            ],
        )
        .expect("spawn ext4-winfsp mount");
        let pid = spawned.pid;
        let (tx, rx) = mpsc::channel::<String>();
        let pipe = spawned.pipe_read;
        std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            let mut pending: Vec<u8> = Vec::new();
            while let Some(n) = read_some(pipe, &mut buf) {
                pending.extend_from_slice(&buf[..n]);
                while let Some(at) = pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = pending.drain(..=at).collect();
                    let text = String::from_utf8_lossy(&line).trim_end().to_string();
                    if tx.send(text).is_err() {
                        return;
                    }
                }
            }
            close_handle(pipe);
        });

        let mounted = loop {
            match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(line) if line.starts_with("mounted ") => break true,
                Ok(_) => continue,
                Err(_) => break false,
            }
        };
        let drive_seen = mounted && Path::new(&format!(r"{letter}:\")).exists();
        // Unmount detached the way the tray does, then wait for EOF (the
        // reader thread ends when the child exits and drops the sender).
        let _ = spawn_detached(&exe, &["unmount".to_string(), pid.to_string()]);
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(_) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if std::time::Instant::now() > deadline {
                        panic!("mount {pid} did not exit after unmount");
                    }
                }
            }
        }
        let code = exit_code(spawned.process);
        close_handle(spawned.process);
        assert!(mounted, "child never printed its mounted line");
        assert!(drive_seen, "drive {letter}: never appeared");
        assert_ne!(code, Some(259), "child still running after unmount");
    }

    #[test]
    fn trust_failures_are_recognised() {
        let out = "Error: broker refused: read/write is not enabled for volume \
            01234567-89ab-cdef-0123-456789abcdef; run `ext4-winfsp-broker trust \
            01234567-89ab-cdef-0123-456789abcdef` as administrator\n";
        assert_eq!(
            classify_failure(out),
            Failure::TrustDenied {
                uuid: Some("01234567-89ab-cdef-0123-456789abcdef".into())
            }
        );
        assert_eq!(classify_failure("cannot mount on G:\n"), Failure::Other);
        assert_eq!(tail_summary("one\n\ntwo\nthree\n"), "two — three");
    }
}

//! `ext4win-broker`: the only privileged piece of ext4win.
//!
//! Opening a raw disk needs administrator rights, but mounting must happen in
//! the user's own session or the drive letter never shows up in their
//! Explorer.  The broker therefore does one narrow job: it opens **one
//! partition** after checking a policy and duplicates the handle into the
//! requesting process.  All ext4 parsing and the WinFsp mount stay
//! unprivileged.
//!
//! Protocol (one request per connection, newline terminated):
//!
//! ```text
//! request:  OPEN <disk> <partition> <ro|rw>
//! reply:    OK <handle-in-the-client> <length-in-bytes> <uuid>
//!           ERR <message>
//! ```
//!
//! What the broker enforces, in order:
//!
//! 1. The client is an interactive user: its token's user and session match
//!    the process the handle would be duplicated into.
//! 2. The disk is not the one holding the Windows system volume.
//! 3. The handle is for the *partition* device
//!    (`\\?\GLOBALROOT\Device\Harddisk<d>\Partition<p>`), not the whole disk,
//!    so the kernel confines the client to that partition's bytes.
//! 4. The partition carries an ext2/3/4 superblock.  Anything else (NTFS,
//!    BitLocker, a swap partition) is refused: the broker is not a general
//!    raw-disk opener.
//! 5. Read/write is granted only for volumes whose UUID is in
//!    `%ProgramData%\ext4win\rw-allowed.txt`, a file only administrators can
//!    change (`ext4win-broker trust <uuid>`).  Read-only is open to all.
//!
//! Every decision is written to the Windows Application event log under the
//! source `ext4win-broker`.

#[cfg(not(windows))]
fn main() {
    eprintln!("ext4win-broker only runs on Windows");
}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        // `--service` is what the installer registers; without it the broker
        // runs in the foreground (handy for debugging from an elevated shell).
        Some("--service") => {
            if let Err(e) = win::run_as_service() {
                eprintln!("ext4win-broker: {e}");
                std::process::exit(1);
            }
        }
        Some("trust") | Some("untrust") | Some("trusted") => {
            if let Err(e) = win::trust_command(&args) {
                eprintln!("ext4win-broker: {e}");
                std::process::exit(1);
            }
        }
        Some("--help") | Some("-h") => {
            println!(
                "ext4win-broker [--service]\n\
                 ext4win-broker trust <uuid>     allow read/write mounts of this volume (run as administrator)\n\
                 ext4win-broker untrust <uuid>\n\
                 ext4win-broker trusted          list the allowed volumes"
            );
        }
        _ => {
            if let Err(e) = win::run() {
                eprintln!("ext4win-broker: {e}");
                std::process::exit(1);
            }
        }
    }
}

/// Parsing and policy that do not touch Windows, so they can be unit tested.
#[cfg_attr(not(windows), allow(dead_code))]
mod policy {
    /// A parsed `OPEN` request.
    #[derive(Debug, PartialEq, Eq)]
    pub struct Request {
        pub disk: u32,
        pub partition: u32,
        pub write: bool,
    }

    pub fn parse_request(line: &str) -> Result<Request, String> {
        let parts: Vec<&str> = line.split_whitespace().collect();
        match parts.as_slice() {
            ["OPEN", disk, part, mode @ ("ro" | "rw")] => Ok(Request {
                disk: disk.parse().map_err(|_| "bad disk number".to_string())?,
                partition: part
                    .parse()
                    .map_err(|_| "bad partition number".to_string())?,
                write: *mode == "rw",
            }),
            _ => Err("expected: OPEN <disk> <partition> <ro|rw>".into()),
        }
    }

    /// What an ext2/3/4 superblock tells the broker.
    #[derive(Debug, PartialEq, Eq)]
    pub struct ExtInfo {
        pub uuid: [u8; 16],
    }

    /// Recognise an ext superblock in the first 2 KiB of a partition.
    pub fn probe_ext(head: &[u8]) -> Option<ExtInfo> {
        const SB: usize = 1024;
        if head.len() < SB + 0x78 {
            return None;
        }
        let sb = &head[SB..];
        if u16::from_le_bytes([sb[0x38], sb[0x39]]) != 0xEF53 {
            return None;
        }
        // Sanity: the block-size exponent must be one libext2fs accepts
        // (1 KiB .. 64 KiB), so random data that happens to hold the magic
        // is not taken for a filesystem.
        let log_block = u32::from_le_bytes(sb[0x18..0x1C].try_into().unwrap());
        if log_block > 6 {
            return None;
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&sb[0x68..0x78]);
        Some(ExtInfo { uuid })
    }

    pub fn format_uuid(u: &[u8; 16]) -> String {
        let h: Vec<String> = u.iter().map(|b| format!("{b:02x}")).collect();
        format!(
            "{}-{}-{}-{}-{}",
            h[0..4].concat(),
            h[4..6].concat(),
            h[6..8].concat(),
            h[8..10].concat(),
            h[10..16].concat()
        )
    }

    pub fn parse_uuid(s: &str) -> Option<[u8; 16]> {
        let hex: String = s.trim().chars().filter(|c| *c != '-').collect();
        if hex.len() != 32 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let mut out = [0u8; 16];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
        }
        Some(out)
    }

    /// One UUID per line; `#` starts a comment; bad lines are ignored.
    pub fn parse_allow_list(text: &str) -> Vec<[u8; 16]> {
        text.lines()
            .map(|l| l.split('#').next().unwrap_or("").trim())
            .filter(|l| !l.is_empty())
            .filter_map(parse_uuid)
            .collect()
    }

    /// Decide a request given what was found on the partition.
    pub fn decide(
        req: &Request,
        ext: Option<&ExtInfo>,
        allowed: &[[u8; 16]],
    ) -> Result<(), String> {
        let Some(ext) = ext else {
            return Err("that partition does not hold an ext2/3/4 filesystem".into());
        };
        if req.write && !allowed.contains(&ext.uuid) {
            return Err(format!(
                "read/write is not enabled for volume {}; run `ext4win-broker trust {}` as administrator",
                format_uuid(&ext.uuid),
                format_uuid(&ext.uuid)
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn head_with(magic: u16, log_block: u32, uuid: [u8; 16]) -> Vec<u8> {
            let mut h = vec![0u8; 2048];
            h[1024 + 0x38..1024 + 0x3A].copy_from_slice(&magic.to_le_bytes());
            h[1024 + 0x18..1024 + 0x1C].copy_from_slice(&log_block.to_le_bytes());
            h[1024 + 0x68..1024 + 0x78].copy_from_slice(&uuid);
            h
        }

        #[test]
        fn requests() {
            assert_eq!(
                parse_request("OPEN 2 3 rw\n").unwrap(),
                Request {
                    disk: 2,
                    partition: 3,
                    write: true
                }
            );
            assert!(!parse_request("OPEN 0 1 ro").unwrap().write);
            for bad in [
                "",
                "OPEN",
                "OPEN 1 ro",
                "OPEN a 1 ro",
                "OPEN 1 b ro",
                "OPEN 1 1 rw extra",
                "OPEN 1 1 w",
                "open 1 1 ro",
                "OPEN -1 1 ro",
                "OPEN 1 1 ro; format",
            ] {
                assert!(parse_request(bad).is_err(), "{bad:?} must be refused");
            }
        }

        #[test]
        fn recognises_ext_only() {
            let uuid = [7u8; 16];
            let info = probe_ext(&head_with(0xEF53, 2, uuid)).unwrap();
            assert_eq!(info.uuid, uuid);
            assert!(
                probe_ext(&head_with(0x1234, 2, uuid)).is_none(),
                "wrong magic"
            );
            assert!(
                probe_ext(&head_with(0xEF53, 99, uuid)).is_none(),
                "absurd block size"
            );
            assert!(probe_ext(&[0u8; 2048]).is_none(), "zeros");
            assert!(probe_ext(&[0u8; 100]).is_none(), "too short");
            // NTFS starts with a boot sector, not an ext superblock.
            let mut ntfs = vec![0u8; 2048];
            ntfs[3..11].copy_from_slice(b"NTFS    ");
            assert!(probe_ext(&ntfs).is_none());
        }

        #[test]
        fn uuids_round_trip() {
            let u = *b"\x01\x23\x45\x67\x89\xab\xcd\xef\x01\x23\x45\x67\x89\xab\xcd\xef";
            let s = format_uuid(&u);
            assert_eq!(s, "01234567-89ab-cdef-0123-456789abcdef");
            assert_eq!(parse_uuid(&s), Some(u));
            assert_eq!(parse_uuid("0123456789ABCDEF0123456789abcdef"), Some(u));
            assert_eq!(parse_uuid("nope"), None);
            assert_eq!(parse_uuid("0123456789abcdef0123456789abcde"), None);
            assert_eq!(parse_uuid("0123456789abcdef0123456789abcdeg"), None);
        }

        #[test]
        fn allow_list_parsing() {
            let text = "# trusted\n01234567-89ab-cdef-0123-456789abcdef  # my stick\n\nnot a uuid\n  \nffffffff-ffff-ffff-ffff-ffffffffffff\n";
            let list = parse_allow_list(text);
            assert_eq!(list.len(), 2);
            assert_eq!(list[1], [0xff; 16]);
        }

        #[test]
        fn decisions() {
            let ext = ExtInfo { uuid: [1; 16] };
            let ro = Request {
                disk: 1,
                partition: 1,
                write: false,
            };
            let rw = Request {
                write: true,
                ..Request {
                    disk: 1,
                    partition: 1,
                    write: false,
                }
            };
            // Read-only: any ext volume.
            assert!(decide(&ro, Some(&ext), &[]).is_ok());
            // Not ext: refused, read-only or not.
            assert!(decide(&ro, None, &[[1; 16]]).is_err());
            assert!(decide(&rw, None, &[[1; 16]]).is_err());
            // Read/write only for allowed volumes.
            assert!(decide(&rw, Some(&ext), &[]).is_err());
            assert!(decide(&rw, Some(&ext), &[[2; 16]]).is_err());
            assert!(decide(&rw, Some(&ext), &[[2; 16], [1; 16]]).is_ok());
            let msg = decide(&rw, Some(&ext), &[]).unwrap_err();
            assert!(msg.contains("01010101-0101-0101-0101-010101010101"));
        }
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Seek, SeekFrom};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{
        CloseHandle, DuplicateHandle, LocalFree, FALSE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        EqualSid, GetTokenInformation, RevertToSelf, SetFileSecurityW, TokenSessionId, TokenUser,
        DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SECURITY_ATTRIBUTES,
        TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateDirectoryW, FlushFileBuffers, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE,
        FILE_GENERIC_READ, FILE_GENERIC_WRITE, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::EventLog::{
        DeregisterEventSource, RegisterEventSourceW, ReportEventW, EVENTLOG_ERROR_TYPE,
        EVENTLOG_INFORMATION_TYPE, EVENTLOG_WARNING_TYPE,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
        ImpersonateNamedPipeClient, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
        PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE,
        REG_DWORD, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE,
    };
    use windows_sys::Win32::System::Services::{
        RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
        SERVICE_ACCEPT_STOP, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING,
        SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW,
        SERVICE_WIN32_OWN_PROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, OpenProcess, OpenProcessToken, OpenThreadToken,
        PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    use super::policy::{self, ExtInfo, Request};

    const SERVICE_NAME: &str = "ext4win-broker";
    const EVENT_SOURCE: &str = "ext4win-broker";
    static STATUS_HANDLE: AtomicIsize = AtomicIsize::new(0);

    fn set_state(state: u32, accepts: u32) {
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: accepts,
            dwWin32ExitCode: 0,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: 0,
        };
        let handle = STATUS_HANDLE.load(Ordering::SeqCst) as SERVICE_STATUS_HANDLE;
        // SAFETY: handle came from RegisterServiceCtrlHandlerExW.
        unsafe { SetServiceStatus(handle, &status) };
    }

    unsafe extern "system" fn control_handler(
        control: u32,
        _event: u32,
        _data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        if control == SERVICE_CONTROL_STOP {
            set_state(SERVICE_STOPPED, 0);
            std::process::exit(0);
        }
        0 // NO_ERROR
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
        let name = wide(SERVICE_NAME);
        let handle = RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(control_handler), null());
        if handle.is_null() {
            return;
        }
        STATUS_HANDLE.store(handle as isize, Ordering::SeqCst);
        set_state(SERVICE_START_PENDING, 0);
        std::thread::spawn(|| {
            if let Err(e) = run() {
                log(Level::Error, &format!("broker stopped: {e}"));
                set_state(SERVICE_STOPPED, 0);
                std::process::exit(1);
            }
        });
        set_state(SERVICE_RUNNING, SERVICE_ACCEPT_STOP);
    }

    pub fn run_as_service() -> io::Result<()> {
        let mut name = wide(SERVICE_NAME);
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: name.as_mut_ptr(),
                lpServiceProc: Some(service_main),
            },
            SERVICE_TABLE_ENTRYW {
                lpServiceName: null_mut(),
                lpServiceProc: None,
            },
        ];
        // SAFETY: the table is NUL-terminated and outlives the call, which
        // blocks until the service stops.
        if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    const PIPE_NAME: &str = r"\\.\pipe\ext4win-broker";
    const IOCTL_STORAGE_GET_DEVICE_NUMBER: u32 = 0x002D_1080;
    /// A client that has not sent its request in this long is dropped, so one
    /// stalled connection cannot hold the broker up.
    const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
    /// Connections served at once; more are refused rather than queued.
    const MAX_CONCURRENT: usize = 8;

    // SYSTEM and Administrators: full; interactively logged-on users: read +
    // write on the pipe (so they can send a request and read the reply).
    // Network and service logons are not granted access.
    const PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)";
    // The configuration directory and files: SYSTEM and Administrators change
    // them, ordinary users may only read.  Protected, so nothing is inherited.
    const CONFIG_SDDL: &str = "D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;BU)";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    // ---- event log ---------------------------------------------------------

    #[derive(Clone, Copy)]
    pub enum Level {
        Info,
        Warning,
        Error,
    }

    /// Register the source so Event Viewer can show our strings: EventCreate.exe
    /// carries generic messages that print their first insertion string.
    fn register_event_source() {
        let key = wide(&format!(
            r"SYSTEM\CurrentControlSet\Services\EventLog\Application\{EVENT_SOURCE}"
        ));
        let mut hkey: HKEY = null_mut();
        // SAFETY: valid NUL-terminated key name and out pointer.
        let rc = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                null(),
                &mut hkey,
                null_mut(),
            )
        };
        if rc != 0 {
            return;
        }
        let file = wide(r"%SystemRoot%\System32\EventCreate.exe");
        let name = wide("EventMessageFile");
        let types = wide("TypesSupported");
        let supported: u32 = 7;
        // SAFETY: hkey is open; buffers are valid for the sizes given.
        unsafe {
            RegSetValueExW(
                hkey,
                name.as_ptr(),
                0,
                REG_EXPAND_SZ,
                file.as_ptr().cast(),
                (file.len() * 2) as u32,
            );
            RegSetValueExW(
                hkey,
                types.as_ptr(),
                0,
                REG_DWORD,
                (&supported as *const u32).cast(),
                4,
            );
            RegCloseKey(hkey);
        }
    }

    /// Write to the Application log (event id 1 prints the string verbatim) and
    /// to stderr for a foreground run.
    pub fn log(level: Level, message: &str) {
        eprintln!("ext4win-broker: {message}");
        let source = wide(EVENT_SOURCE);
        // SAFETY: valid NUL-terminated source name.
        let h = unsafe { RegisterEventSourceW(null(), source.as_ptr()) };
        if h.is_null() {
            return;
        }
        let text = wide(message);
        let strings = [text.as_ptr()];
        let kind = match level {
            Level::Info => EVENTLOG_INFORMATION_TYPE,
            Level::Warning => EVENTLOG_WARNING_TYPE,
            Level::Error => EVENTLOG_ERROR_TYPE,
        };
        // SAFETY: the handle is valid and the string array outlives the call.
        unsafe {
            ReportEventW(h, kind, 0, 1, null_mut(), 1, 0, strings.as_ptr(), null());
            DeregisterEventSource(h);
        }
    }

    // ---- configuration -----------------------------------------------------

    fn config_dir() -> std::path::PathBuf {
        let base = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
        std::path::Path::new(&base).join("ext4win")
    }

    fn allow_list_path() -> std::path::PathBuf {
        config_dir().join("rw-allowed.txt")
    }

    /// Apply the protected, admin-only-write ACL to `path`.
    fn lock_down(path: &std::path::Path) -> io::Result<()> {
        let sddl = wide(CONFIG_SDDL);
        let mut sd: *mut c_void = null_mut();
        // SAFETY: valid string and out pointer.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let p = wide(&path.to_string_lossy());
        // SAFETY: valid path and descriptor.
        let ok = unsafe {
            SetFileSecurityW(
                p.as_ptr(),
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                sd,
            )
        };
        let err = io::Error::last_os_error();
        // SAFETY: allocated by the conversion above.
        unsafe { LocalFree(sd) };
        if ok == 0 {
            Err(err)
        } else {
            Ok(())
        }
    }

    /// Create the configuration directory and (re)apply its ACL.  Run at every
    /// start so a directory somebody made writable is put right.
    fn prepare_config() -> io::Result<()> {
        let dir = config_dir();
        let d = wide(&dir.to_string_lossy());
        // SAFETY: valid path; a failure because it exists is fine.
        unsafe { CreateDirectoryW(d.as_ptr(), null()) };
        lock_down(&dir)?;
        let list = allow_list_path();
        if !list.exists() {
            std::fs::write(
                &list,
                "# Volumes (by filesystem UUID) that may be mounted read/write.\n\
                 # Add one with:  ext4win-broker trust <uuid>   (as administrator)\n",
            )?;
        }
        lock_down(&list)
    }

    fn read_allow_list() -> Vec<[u8; 16]> {
        std::fs::read_to_string(allow_list_path())
            .map(|t| policy::parse_allow_list(&t))
            .unwrap_or_default()
    }

    /// `trust <uuid>`, `untrust <uuid>`, `trusted`.
    pub fn trust_command(args: &[String]) -> io::Result<()> {
        prepare_config().map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "cannot prepare {} (run as administrator): {e}",
                    config_dir().display()
                ),
            )
        })?;
        let path = allow_list_path();
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidInput, m.to_string());
        match args[0].as_str() {
            "trusted" => {
                for u in policy::parse_allow_list(&text) {
                    println!("{}", policy::format_uuid(&u));
                }
            }
            verb => {
                let uuid = args
                    .get(1)
                    .and_then(|s| policy::parse_uuid(s))
                    .ok_or_else(|| {
                        bad("expected a UUID like 01234567-89ab-cdef-0123-456789abcdef")
                    })?;
                let canonical = policy::format_uuid(&uuid);
                let kept: Vec<&str> = text
                    .lines()
                    .filter(|l| policy::parse_uuid(l.split('#').next().unwrap_or("")) != Some(uuid))
                    .collect();
                let mut out = kept.join("\n");
                if verb == "trust" {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&canonical);
                }
                out.push('\n');
                std::fs::write(&path, out)?;
                lock_down(&path)?;
                println!("{verb}ed {canonical}");
                log(
                    Level::Info,
                    &format!(
                        "read/write {verb}: volume {canonical} (changed from the command line)"
                    ),
                );
            }
        }
        Ok(())
    }

    // ---- the pipe server ---------------------------------------------------

    pub fn run() -> io::Result<()> {
        register_event_source();
        if let Err(e) = prepare_config() {
            // Read-only service still works; read/write stays disabled.
            log(
                Level::Warning,
                &format!("cannot secure {}: {e}", config_dir().display()),
            );
        }
        let sddl = wide(PIPE_SDDL);
        let mut sd: *mut c_void = null_mut();
        // SAFETY: valid NUL-terminated string, valid out pointer.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: FALSE,
        };
        let name = wide(PIPE_NAME);
        let mut first = true;
        let active = Arc::new(AtomicUsize::new(0));
        log(Level::Info, &format!("listening on {PIPE_NAME}"));
        loop {
            // FIRST_PIPE_INSTANCE stops another process squatting the name.
            let flags = PIPE_ACCESS_DUPLEX
                | if first {
                    FILE_FLAG_FIRST_PIPE_INSTANCE
                } else {
                    0
                };
            // SAFETY: all pointers are valid for the call.
            let pipe = unsafe {
                CreateNamedPipeW(
                    name.as_ptr(),
                    flags,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    PIPE_UNLIMITED_INSTANCES,
                    512,
                    512,
                    0,
                    &sa,
                )
            };
            if pipe == INVALID_HANDLE_VALUE {
                let e = io::Error::last_os_error();
                // SAFETY: allocated by the SDDL conversion.
                unsafe { LocalFree(sd) };
                return Err(e);
            }
            first = false;
            // SAFETY: pipe is a valid server handle.
            let connected = unsafe { ConnectNamedPipe(pipe, null_mut()) } != 0
                || io::Error::last_os_error().raw_os_error() == Some(535); // ERROR_PIPE_CONNECTED
            if !connected {
                // SAFETY: pipe handle is ours.
                unsafe { CloseHandle(pipe) };
                continue;
            }
            if active.load(Ordering::SeqCst) >= MAX_CONCURRENT {
                reply_and_close(pipe, "ERR broker busy, try again");
                continue;
            }
            active.fetch_add(1, Ordering::SeqCst);
            let active = active.clone();
            let pipe_value = pipe as isize;
            std::thread::spawn(move || {
                handle_connection(pipe_value as HANDLE);
                active.fetch_sub(1, Ordering::SeqCst);
            });
        }
    }

    fn reply_and_close(pipe: HANDLE, reply: &str) {
        let bytes = format!("{reply}\n");
        let mut written = 0u32;
        // SAFETY: buffer and out pointer are valid; the handle is ours.
        unsafe {
            WriteFile(
                pipe,
                bytes.as_ptr(),
                bytes.len() as u32,
                &mut written,
                null_mut(),
            );
            FlushFileBuffers(pipe);
            DisconnectNamedPipe(pipe);
            CloseHandle(pipe);
        }
    }

    fn handle_connection(pipe: HANDLE) {
        // A watchdog drops a client that connects and then says nothing:
        // disconnecting the pipe makes the blocked ReadFile below fail.
        let done = Arc::new(AtomicBool::new(false));
        {
            let done = done.clone();
            let v = pipe as isize;
            std::thread::spawn(move || {
                std::thread::sleep(REQUEST_TIMEOUT);
                if !done.load(Ordering::SeqCst) {
                    // SAFETY: the handle stays open until `done` is set and
                    // the connection thread has finished with it.
                    unsafe { DisconnectNamedPipe(v as HANDLE) };
                }
            });
        }
        let outcome = serve(pipe, &done);
        done.store(true, Ordering::SeqCst);
        let reply = match outcome {
            Ok(r) => r,
            Err(e) => format!("ERR {e}"),
        };
        reply_and_close(pipe, &reply);
    }

    /// Who is on the other end of the pipe.
    struct Client {
        pid: u32,
        sid_text: String,
        session: u32,
    }

    fn token_user_and_session(token: HANDLE) -> Option<(Vec<u8>, u32)> {
        let mut needed = 0u32;
        // SAFETY: size query with a null buffer.
        unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut needed) };
        if needed == 0 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        // SAFETY: buffer is `needed` bytes.
        if unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return None;
        }
        let mut session = 0u32;
        let mut got = 0u32;
        // SAFETY: out buffer is a u32.
        if unsafe {
            GetTokenInformation(
                token,
                TokenSessionId,
                (&mut session as *mut u32).cast(),
                4,
                &mut got,
            )
        } == 0
        {
            return None;
        }
        Some((buf, session))
    }

    fn sid_ptr(token_user: &[u8]) -> *mut c_void {
        // SAFETY: the buffer holds a TOKEN_USER filled in by Windows.
        unsafe { (*(token_user.as_ptr() as *const TOKEN_USER)).User.Sid }
    }

    fn sid_to_string(sid: *mut c_void) -> String {
        let mut p: *mut u16 = null_mut();
        // SAFETY: valid SID, valid out pointer.
        if unsafe { ConvertSidToStringSidW(sid, &mut p) } == 0 || p.is_null() {
            return "?".into();
        }
        let mut len = 0;
        // SAFETY: NUL-terminated string returned by Windows.
        unsafe {
            while *p.add(len) != 0 {
                len += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
            LocalFree(p.cast());
            s
        }
    }

    /// Identify the pipe client by impersonating it, and make sure the process
    /// the handle would be duplicated into belongs to the same user and
    /// session (a recycled process id must not receive somebody's handle).
    fn identify(pipe: HANDLE) -> Result<(Client, HANDLE), String> {
        let mut pid = 0u32;
        // SAFETY: valid pipe handle and out pointer.
        if unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) } == 0 {
            return Err("cannot identify the client".into());
        }
        // SAFETY: valid pipe handle.
        if unsafe { ImpersonateNamedPipeClient(pipe) } == 0 {
            return Err("cannot impersonate the client".into());
        }
        let mut token: HANDLE = null_mut();
        // SAFETY: OpenAsSelf = TRUE so the check uses our own rights.
        let have = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) } != 0;
        // SAFETY: always undo the impersonation.
        unsafe { RevertToSelf() };
        if !have {
            return Err("cannot read the client's identity".into());
        }
        let pipe_identity = token_user_and_session(token);
        // SAFETY: ours.
        unsafe { CloseHandle(token) };
        let (pipe_user, pipe_session) = pipe_identity.ok_or("cannot read the client's identity")?;

        // SAFETY: plain Win32 calls with valid arguments.
        let target = unsafe {
            OpenProcess(
                PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION,
                FALSE,
                pid,
            )
        };
        if target.is_null() {
            return Err(format!(
                "cannot open client process {pid}: {}",
                io::Error::last_os_error()
            ));
        }
        let mut ptoken: HANDLE = null_mut();
        // SAFETY: valid process handle.
        if unsafe { OpenProcessToken(target, TOKEN_QUERY, &mut ptoken) } == 0 {
            // SAFETY: ours.
            unsafe { CloseHandle(target) };
            return Err("cannot read the client process's identity".into());
        }
        let proc_identity = token_user_and_session(ptoken);
        // SAFETY: ours.
        unsafe { CloseHandle(ptoken) };
        let Some((proc_user, proc_session)) = proc_identity else {
            // SAFETY: ours.
            unsafe { CloseHandle(target) };
            return Err("cannot read the client process's identity".into());
        };
        // SAFETY: both pointers reference SIDs inside the buffers above.
        let same_user = unsafe { EqualSid(sid_ptr(&pipe_user), sid_ptr(&proc_user)) } != 0;
        if !same_user || pipe_session != proc_session {
            // SAFETY: ours.
            unsafe { CloseHandle(target) };
            return Err("the client process does not match the connection".into());
        }
        if pipe_session == 0 {
            // SAFETY: ours.
            unsafe { CloseHandle(target) };
            return Err("requests from non-interactive sessions are not accepted".into());
        }
        Ok((
            Client {
                pid,
                sid_text: sid_to_string(sid_ptr(&pipe_user)),
                session: pipe_session,
            },
            target,
        ))
    }

    fn serve(pipe: HANDLE, done: &AtomicBool) -> Result<String, String> {
        let mut buf = [0u8; 128];
        let mut n = 0u32;
        // SAFETY: buffer and out pointer are valid.
        let ok = unsafe { ReadFile(pipe, buf.as_mut_ptr(), buf.len() as u32, &mut n, null_mut()) };
        if ok == 0 || done.load(Ordering::SeqCst) {
            return Err("no request received".into());
        }
        let line = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
        let req = policy::parse_request(&line)?;

        let (client, target) = identify(pipe)?;
        let who = format!(
            "user {} (session {}, pid {})",
            client.sid_text, client.session, client.pid
        );
        let what = format!(
            "disk {} partition {} {}",
            req.disk,
            req.partition,
            if req.write { "read/write" } else { "read-only" }
        );
        let result = grant(&req, target);
        // SAFETY: ours.
        unsafe { CloseHandle(target) };
        match &result {
            Ok(reply) => log(Level::Info, &format!("granted {what} to {who}: {reply}")),
            Err(e) => log(Level::Warning, &format!("refused {what} for {who}: {e}")),
        }
        result
    }

    /// Open the partition, check the policy, and duplicate the handle.
    fn grant(req: &Request, target: HANDLE) -> Result<String, String> {
        check_not_system_disk(req.disk)?;

        let device = if req.partition == 0 {
            format!(r"\\.\PhysicalDrive{}", req.disk)
        } else {
            format!(
                r"\\?\GLOBALROOT\Device\Harddisk{}\Partition{}",
                req.disk, req.partition
            )
        };
        let mut file: File = OpenOptions::new()
            .read(true)
            .write(req.write)
            .share_mode(3) // FILE_SHARE_READ | FILE_SHARE_WRITE
            .open(&device)
            .map_err(|e| format!("cannot open {device}: {e}"))?;

        // The first 2 KiB decide whether this is ext at all.
        let mut head = vec![0u8; 4096];
        file.seek(SeekFrom::Start(0))
            .and_then(|_| file.read_exact(&mut head))
            .map_err(|e| format!("cannot read {device}: {e}"))?;
        let ext: Option<ExtInfo> = policy::probe_ext(&head);
        policy::decide(req, ext.as_ref(), &read_allow_list())?;
        let ext = ext.expect("decide refuses a missing superblock");

        let length = partition_length(&file)
            .ok_or_else(|| format!("cannot determine the size of {device}"))?;

        let access = FILE_GENERIC_READ | if req.write { FILE_GENERIC_WRITE } else { 0 };
        let mut remote: HANDLE = null_mut();
        // SAFETY: duplicating our own valid handle into the client process.
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                file.as_raw_handle() as HANDLE,
                target,
                &mut remote,
                access,
                FALSE,
                0,
            )
        };
        if ok == 0 {
            return Err(format!(
                "cannot duplicate the handle: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(format!(
            "OK {} {} {}",
            remote as usize,
            length,
            policy::format_uuid(&ext.uuid)
        ))
    }

    fn partition_length(file: &File) -> Option<u64> {
        const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;
        let mut out = [0u8; 8];
        let mut ret = 0u32;
        // SAFETY: valid handle and buffers.
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle() as HANDLE,
                IOCTL_DISK_GET_LENGTH_INFO,
                null(),
                0,
                out.as_mut_ptr().cast(),
                out.len() as u32,
                &mut ret,
                null_mut(),
            )
        };
        (ok != 0).then(|| u64::from_le_bytes(out))
    }

    /// Which disk the system volume lives on.
    fn system_disk() -> Option<u32> {
        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let file = OpenOptions::new()
            .access_mode(0)
            .share_mode(7)
            .open(format!(r"\\.\{drive}"))
            .ok()?;
        let mut out = [0u8; 12]; // STORAGE_DEVICE_NUMBER
        let mut ret = 0u32;
        // SAFETY: valid handle and buffers.
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle() as HANDLE,
                IOCTL_STORAGE_GET_DEVICE_NUMBER,
                null(),
                0,
                out.as_mut_ptr().cast(),
                out.len() as u32,
                &mut ret,
                null_mut(),
            )
        };
        (ok != 0).then(|| u32::from_le_bytes(out[4..8].try_into().unwrap()))
    }

    fn check_not_system_disk(disk: u32) -> Result<(), String> {
        match system_disk() {
            Some(s) if s == disk => Err(format!("disk {disk} holds the Windows system volume")),
            Some(_) => Ok(()),
            // Fail closed: if we cannot tell, do not hand out a disk.
            None => Err("cannot determine the system disk".into()),
        }
    }
}

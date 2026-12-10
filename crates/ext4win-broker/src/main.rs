//! `ext4win-broker`: the only privileged piece of ext4win.
//!
//! Opening a raw disk needs administrator rights, but mounting must happen in
//! the user's own session or the drive letter never shows up in their
//! Explorer.  The broker therefore does one narrow job: it opens a physical
//! drive after checking a small policy and duplicates the handle into the
//! requesting process.  All ext4 parsing and the WinFsp mount stay
//! unprivileged.
//!
//! Protocol (one request per connection, newline terminated):
//!   request:  `OPEN <disk-number> <ro|rw>`
//!   reply:    `OK <handle-value-in-the-client-process>` or `ERR <message>`
//!
//! Prototype limits (see the notes at the end of this file).

#[cfg(not(windows))]
fn main() {
    eprintln!("ext4win-broker only runs on Windows");
}

#[cfg(windows)]
fn main() {
    // `--service` is what the installer registers; without it the broker
    // runs in the foreground (handy for debugging from an elevated shell).
    if std::env::args().any(|a| a == "--service") {
        if let Err(e) = win::run_as_service() {
            eprintln!("ext4win-broker: {e}");
            std::process::exit(1);
        }
        return;
    }
    if let Err(e) = win::run() {
        eprintln!("ext4win-broker: {e}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::ptr::{null, null_mut};

    use std::sync::atomic::{AtomicIsize, Ordering};
    use windows_sys::Win32::Foundation::{
        CloseHandle, DuplicateHandle, LocalFree, FALSE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        FlushFileBuffers, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_GENERIC_READ,
        FILE_GENERIC_WRITE, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
        PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows_sys::Win32::System::Services::{
        RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
        SERVICE_ACCEPT_STOP, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING,
        SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW,
        SERVICE_WIN32_OWN_PROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const SERVICE_NAME: &str = "ext4win-broker";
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
                eprintln!("ext4win-broker: {e}");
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

    // SYSTEM and Administrators: full; interactively logged-on users: read +
    // write on the pipe (so they can send a request and read the reply).
    // Network and service logons are not granted access.
    const PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn run() -> io::Result<()> {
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
        eprintln!("ext4win-broker: listening on {PIPE_NAME}");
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
                    1,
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
            if connected {
                let reply = match serve(pipe) {
                    Ok(r) => r,
                    Err(e) => format!("ERR {e}"),
                };
                eprintln!("ext4win-broker: {reply}");
                let bytes = format!("{reply}\n");
                let mut written = 0u32;
                // SAFETY: buffer and out pointer are valid.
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
                }
            }
            // SAFETY: pipe handle is ours.
            unsafe { CloseHandle(pipe) };
        }
    }

    fn serve(pipe: HANDLE) -> Result<String, String> {
        let mut buf = [0u8; 128];
        let mut n = 0u32;
        // SAFETY: buffer and out pointer are valid.
        let ok = unsafe { ReadFile(pipe, buf.as_mut_ptr(), buf.len() as u32, &mut n, null_mut()) };
        if ok == 0 {
            return Err("cannot read request".into());
        }
        let line = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
        let parts: Vec<&str> = line.split_whitespace().collect();
        let (disk, write) = match parts.as_slice() {
            ["OPEN", d, mode @ ("ro" | "rw")] => (
                d.parse::<u32>()
                    .map_err(|_| "bad disk number".to_string())?,
                *mode == "rw",
            ),
            _ => return Err("expected: OPEN <disk> <ro|rw>".into()),
        };

        let mut pid = 0u32;
        // SAFETY: valid pipe handle and out pointer.
        if unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) } == 0 {
            return Err("cannot identify the client".into());
        }

        policy(disk, write)?;

        let device = format!(r"\\.\PhysicalDrive{disk}");
        let file: File = OpenOptions::new()
            .read(true)
            .write(write)
            .share_mode(3) // FILE_SHARE_READ | FILE_SHARE_WRITE
            .open(&device)
            .map_err(|e| format!("cannot open {device}: {e}"))?;

        // SAFETY: plain Win32 calls with valid arguments.
        let target = unsafe { OpenProcess(PROCESS_DUP_HANDLE, FALSE, pid) };
        if target.is_null() {
            return Err(format!(
                "cannot open client process {pid}: {}",
                io::Error::last_os_error()
            ));
        }
        let access = FILE_GENERIC_READ | if write { FILE_GENERIC_WRITE } else { 0 };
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
        let err = io::Error::last_os_error();
        // SAFETY: ours.
        unsafe { CloseHandle(target) };
        if ok == 0 {
            return Err(format!("cannot duplicate the handle: {err}"));
        }
        Ok(format!(
            "OK {} (disk {disk}, {}, client pid {pid})",
            remote as usize,
            if write { "rw" } else { "ro" }
        ))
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

    fn policy(disk: u32, write: bool) -> Result<(), String> {
        match system_disk() {
            Some(s) if s == disk => {
                return Err(format!("disk {disk} holds the Windows system volume"))
            }
            Some(_) => {}
            // Fail closed: if we cannot tell, do not hand out a disk.
            None => return Err("cannot determine the system disk".into()),
        }
        let _ = write; // read/write is allowed per request in the prototype
        Ok(())
    }
}

// Prototype limits, to resolve before this is a product:
//  * Runs as a console process; it should become a Windows service.
//  * The client is identified by pid only (race with pid reuse); impersonate
//    the pipe client and compare its token/session instead.
//  * Policy is just "not the system disk": it should also require the target
//    partition to carry an ext2/3/4 superblock, offer per-user allow lists,
//    and log every grant to the event log.
//  * Write access should need an explicit opt-in separate from read.
//  * Handles are duplicated for the whole disk; the broker does not confine
//    the client to one partition's byte range.

//! Unmount cleanly when Windows ends the session (shutdown, restart, logoff).
//!
//! A console control handler is not enough: Windows does not send the logoff
//! and shutdown events to a console process that has loaded `user32.dll`, which
//! this one has.  Such a process is told through `WM_QUERYENDSESSION` and
//! `WM_ENDSESSION` on a top-level window instead, and may be terminated as soon
//! as it has answered, so the answer waits for the teardown to finish.

use std::sync::mpsc::Sender;
use std::sync::{Condvar, Mutex, OnceLock};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW, MSG,
    WM_ENDSESSION, WM_QUERYENDSESSION, WNDCLASSW, WS_POPUP,
};

const CLASS_NAME: &str = "ext4-winfspSessionWindow";

static STOP: OnceLock<Sender<()>> = OnceLock::new();
static CLOSED: Mutex<bool> = Mutex::new(false);
static CLOSED_CHANGED: Condvar = Condvar::new();

/// Say that the filesystem has been flushed, marked clean and closed.
pub fn closed() {
    *CLOSED.lock().unwrap_or_else(|e| e.into_inner()) = true;
    CLOSED_CHANGED.notify_all();
}

/// Block until [`closed`] has been called.
pub fn wait_until_closed() {
    let mut done = CLOSED.lock().unwrap_or_else(|e| e.into_inner());
    while !*done {
        done = CLOSED_CHANGED.wait(done).unwrap_or_else(|e| e.into_inner());
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_QUERYENDSESSION => 1,
        // A zero wparam means the shutdown was called off.
        WM_ENDSESSION if wparam != 0 => {
            if let Some(stop) = STOP.get() {
                let _ = stop.send(());
                wait_until_closed();
            }
            0
        }
        // SAFETY: the arguments are the ones Windows passed in.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

/// Send on `stop` when the session ends.  The hidden window lives on its own
/// thread for the rest of the process.
pub fn watch(stop: Sender<()>) {
    let _ = STOP.set(stop);
    std::thread::spawn(|| {
        let class: Vec<u16> = CLASS_NAME.encode_utf16().chain([0]).collect();
        // SAFETY: a zeroed WNDCLASSW is valid; the fields used are set below
        // and `class` outlives the message loop.
        unsafe {
            let mut wc: WNDCLASSW = std::mem::zeroed();
            wc.lpfnWndProc = Some(window_proc);
            wc.lpszClassName = class.as_ptr();
            // Top-level and never shown: message-only windows are not told
            // about the end of the session.
            let window = if RegisterClassW(&wc) == 0 {
                std::ptr::null_mut()
            } else {
                CreateWindowExW(
                    0,
                    class.as_ptr(),
                    class.as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            };
            if window.is_null() {
                tracing::warn!(
                    "cannot watch for shutdown ({}); unmount before shutting down",
                    std::io::Error::last_os_error()
                );
                return;
            }
            let mut message: MSG = std::mem::zeroed();
            while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
                DispatchMessageW(&message);
            }
        }
    });
}

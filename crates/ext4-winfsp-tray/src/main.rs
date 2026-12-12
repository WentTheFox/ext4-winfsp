//! `ext4-winfsp-tray`: the system-tray face of ext4-winfsp.
//!
//! The tray runs in the logged-on user's session (a mount's drive letter
//! only exists there), starts at logon when its owner ticks "Start tray at
//! logon", and restores every remembered mount — by filesystem UUID, so a
//! disk that moved ports or renumbered is still found.  Mounts it starts are
//! ordinary hidden `ext4-winfsp mount` children, watched through a pipe.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod broker;
mod config;
mod mounts;

#[cfg(windows)]
mod ui;

fn main() -> std::process::ExitCode {
    #[cfg(windows)]
    {
        let args: Vec<String> = std::env::args().skip(1).collect();
        match args.first().map(String::as_str) {
            Some("--help" | "-h") => {
                show_help();
                std::process::ExitCode::SUCCESS
            }
            Some("--selftest") => match ui::selftest() {
                0 => std::process::ExitCode::SUCCESS,
                _ => std::process::ExitCode::FAILURE,
            },
            Some("--autostart-on") => match ui::set_tray_autostart(true) {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(e) => {
                    config::log_line(&format!("--autostart-on failed: {e}"));
                    std::process::ExitCode::FAILURE
                }
            },
            Some("--autostart-off") => match ui::set_tray_autostart(false) {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(e) => {
                    config::log_line(&format!("--autostart-off failed: {e}"));
                    std::process::ExitCode::FAILURE
                }
            },
            _ => match ui::run() {
                0 => std::process::ExitCode::SUCCESS,
                _ => std::process::ExitCode::FAILURE,
            },
        }
    }
    #[cfg(not(windows))]
    {
        eprintln!("ext4-winfsp-tray only runs on Windows");
        std::process::ExitCode::FAILURE
    }
}

#[cfg(windows)]
fn show_help() {
    use windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW;

    let text: Vec<u16> = format!(
        "ext4-winfsp-tray {}\n\n\
         Run with no arguments for the tray icon.\n\n\
         --autostart-on    start the tray at logon (also in its menu)\n\
         --autostart-off   stop starting at logon\n\
         --selftest        check the tray's own logic; result is written to\n\
         {}",
        env!("CARGO_PKG_VERSION"),
        config::data_dir()
            .map(|d| d.join("tray-selftest.txt").display().to_string())
            .unwrap_or_else(|| "?".into()),
    )
    .encode_utf16()
    .chain(std::iter::once(0))
    .collect();
    let title: Vec<u16> = "ext4-winfsp tray"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: valid strings, no owner window.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            0x0000_0040, // MB_ICONINFORMATION
        )
    };
}

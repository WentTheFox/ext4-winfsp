//! The tray window: icon, menus, and the mount bookkeeping behind them.
//!
//! Everything is event-driven, per the no-polling rule: a broker `LIST`
//! scan runs on a thread and posts its result back, a mount child's pipe
//! reader blocks and posts each output line, and `WM_DEVICECHANGE` (volume
//! interface notifications) triggers rescans when a disk arrives.  The only
//! work done "just in case" is the scan when the menu is built — it is
//! triggered by the click that opens the menu.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

use windows_sys::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO,
    NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, GetWindowLongPtrW, LoadCursorW, LoadIconW,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
    TrackPopupMenu, TranslateMessage, GWLP_USERDATA, HMENU, IDC_ARROW, IDI_APPLICATION, MF_CHECKED,
    MF_DISABLED, MF_POPUP, MF_SEPARATOR, MF_STRING, SW_HIDE, SW_SHOW, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU, WM_CREATE, WM_DESTROY,
    WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_POPUP,
};

use crate::broker::{human_size, DetectedVolume};
use crate::config::{self, Profile, Source};
use crate::mounts::{self, Failure};

const CLASS_NAME: &str = "ext4-winfspTrayWindow";
const TITLE: &str = "ext4-winfsp tray";
const TRAY_ID: u32 = 1;

const WM_TRAYICON: u32 = WM_APP + 1;
const WM_CHILD_LINE: u32 = WM_APP + 2;
const WM_CHILD_EXIT: u32 = WM_APP + 3;
const WM_SCAN_DONE: u32 = WM_APP + 4;
const WM_SHOW_MENU: u32 = WM_APP + 5;
const WM_TRUST_DONE: u32 = WM_APP + 6;

const FIRST_MENU_ID: u32 = 41000;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn set_wide(dst: &mut [u16], s: &str) {
    let mut chars = s.encode_utf16();
    for slot in dst.iter_mut() {
        *slot = chars.next().unwrap_or(0);
    }
    if let Some(last) = dst.last_mut() {
        *last = 0;
    }
}

// ---- what to mount -------------------------------------------------------------

#[derive(Debug, Clone)]
enum SpawnSpec {
    Disk {
        disk: u32,
        partition: u32,
        uuid: String,
        label: String,
    },
    Image {
        path: PathBuf,
    },
}

impl SpawnSpec {
    fn profile_key(&self) -> String {
        match self {
            SpawnSpec::Disk { uuid, .. } => format!("disk:{uuid}"),
            SpawnSpec::Image { path } => format!("image:{}", path.display()),
        }
    }

    fn args(&self, letter: char, read_only: bool, hide_dotfiles: bool) -> Vec<String> {
        let mut args = vec!["mount".to_string()];
        match self {
            SpawnSpec::Disk {
                disk, partition, ..
            } => {
                args.push("--disk".into());
                args.push(disk.to_string());
                args.push("--partition".into());
                args.push(partition.to_string());
                args.push("--broker".into());
            }
            SpawnSpec::Image { path } => {
                args.push(path.to_string_lossy().into_owned());
            }
        }
        if read_only {
            args.push("--ro".into());
        }
        // Dotfiles get the Windows HIDDEN attribute unless the user
        // turned that off in the tray menu.
        args.push(if hide_dotfiles {
            "--hide-dotfiles".into()
        } else {
            "--show-dotfiles".into()
        });
        args.push(format!("{letter}:"));
        args
    }

    fn label(&self) -> String {
        match self {
            SpawnSpec::Disk {
                label,
                disk,
                partition,
                ..
            } => {
                if !label.is_empty() {
                    label.clone()
                } else {
                    format!("disk {disk} partition {partition}")
                }
            }
            SpawnSpec::Image { path } => path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
        }
    }
}

struct SpawnRequest {
    spec: SpawnSpec,
    letter: char,
    /// What this attempt actually asks for.
    effective_read_only: bool,
    /// What the user/profile asked for; remembered across a ro fallback.
    desired_read_only: bool,
    /// UUID to name in the "mount read-only until trusted" balloon.
    trust_notice: Option<String>,
    /// Create/update a remembered profile on success.
    remember: bool,
    from_autostart: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChildState {
    Starting,
    Mounted,
}

/// One mounted child as copied out for menu building (the profile fields
/// let a mounted remembered volume carry its autostart/forget controls in
/// its one menu appearance).
struct MountedEntry {
    pid: u32,
    text: String,
    state: ChildState,
    profile_key: Option<String>,
    profile_autostart: Option<bool>,
}

struct Child {
    pid: u32,
    process: usize,
    letter: char,
    label: String,
    spec: SpawnSpec,
    effective_read_only: bool,
    desired_read_only: bool,
    trust_notice: Option<String>,
    remember: bool,
    from_autostart: bool,
    state: ChildState,
    /// We asked this child to unmount; its exit is expected.
    unmount_requested: bool,
    output: String,
}

impl Child {
    fn profile_key(&self) -> Option<String> {
        Some(self.spec.profile_key())
    }
}

#[derive(Clone)]
enum MenuAction {
    /// A discovered volume picked straight from the tray menu; mounts on
    /// its remembered letter, or the first free letter.
    MountVolumeFlat {
        volume: DetectedVolume,
    },
    MountImage,
    /// A letter picked in the mount-image cascade (its own popup loop, so
    /// the remembered choice can be toggled and the menu reshown).
    MountImageLetter {
        path: PathBuf,
        letter: char,
        read_only: bool,
        remember: bool,
    },
    ToggleImageRemember,
    Cancel,
    OpenLetter(char),
    UnmountPid(u32),
    MountProfile(String),
    ToggleProfileAutostart(String),
    ForgetProfile(String),
    ToggleTrayAutostart,
    ToggleHideDotfiles,
    Refresh,
    About,
    Exit,
}

// ---- the app state --------------------------------------------------------------

struct App {
    hwnd: HWND,
    profiles: Vec<Profile>,
    detected: Option<Vec<DetectedVolume>>,
    scan_error: Option<String>,
    scanning: bool,
    scan_pending: bool,
    /// Sequence number of the most recently started scan.  Results carry
    /// theirs back, so a scan started before a trust grant cannot be
    /// mistaken for a fresh one afterwards (see `trust_ready_seq`).
    scan_seq: u64,
    children: Vec<Child>,
    actions: Vec<MenuAction>,
    /// HICON values (as usize), loaded once.
    icon: usize,
    icon_idle: usize,
    notify_handle: usize,
    taskbar_created: u32,
    ext4_winfsp: PathBuf,
    /// Last balloon per profile key, to avoid nagging on repeated failures.
    balloon_at: HashMap<String, Instant>,
    /// A read/write mount waiting for administrator trust approval (the
    /// elevated `ext4-winfsp-broker trust` is running or its rescan is).
    pending_trust: Option<PendingMount>,
    /// The elevated trust process has exited successfully; the pending
    /// mount resumes at the next scan.  (A device-change rescan while the
    /// UAC prompt is still up must not consume it early.)
    trust_ready: bool,
    /// Scans with a sequence number at or below this started before the
    /// trust grant, so their results cannot resolve the pending mount
    /// (they would report the pre-trust state).
    trust_ready_seq: u64,
    /// Profiles the user explicitly unmounted in this tray session.  A
    /// WinFsp unmount looks like a volume removal to `WM_DEVICECHANGE`, and
    /// the rescan that follows must not immediately undo the unmount by
    /// restoring the autostart profile.  Cleared by a manual mount (or by
    /// re-enabling the profile's autostart); a tray restart starts clean,
    /// which is the "mount at logon" the profile actually asked for.
    autostart_suppressed: HashSet<String>,
    /// Present dotfiles with the Windows HIDDEN attribute on mounts this
    /// tray starts (persisted in mounts.ini `[settings]`).
    hide_dotfiles: bool,
}

/// A mount the user asked for read/write that first needs trust.
struct PendingMount {
    volume: DetectedVolume,
    letter: char,
}

impl App {
    fn new(hwnd: HWND) -> Self {
        App {
            hwnd,
            profiles: config::load(),
            detected: None,
            scan_error: None,
            scanning: false,
            scan_pending: false,
            scan_seq: 0,
            children: Vec::new(),
            actions: Vec::new(),
            icon: load_icon(include_bytes!("../ext4-winfsp.ico")),
            icon_idle: load_icon(include_bytes!("../ext4-winfsp-idle.ico")),
            notify_handle: 0,
            taskbar_created: register_taskbar_created(),
            ext4_winfsp: mounts::ext4_winfsp_path(),
            balloon_at: HashMap::new(),
            pending_trust: None,
            trust_ready: false,
            trust_ready_seq: 0,
            autostart_suppressed: HashSet::new(),
            hide_dotfiles: config::load_settings().hide_dotfiles,
        }
    }

    fn settings(&self) -> config::Settings {
        config::Settings {
            hide_dotfiles: self.hide_dotfiles,
        }
    }

    // -- tray icon --

    fn tray_data(&self, tip: &str, info: Option<(&str, &str, u32)>) -> NOTIFYICONDATAW {
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.hwnd;
        data.uID = TRAY_ID;
        data.uCallbackMessage = WM_TRAYICON;
        data.hIcon = if self.children.is_empty() {
            self.icon_idle as _
        } else {
            self.icon as _
        };
        set_wide(&mut data.szTip, tip);
        if let Some((title, text, flags)) = info {
            data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_INFO;
            data.dwInfoFlags = flags;
            set_wide(&mut data.szInfoTitle, title);
            set_wide(&mut data.szInfo, text);
        } else {
            data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        }
        data
    }

    fn add_tray_icon(&self) {
        let tip = self.tooltip_text();
        let data = self.tray_data(&tip, None);
        // SAFETY: the struct is fully initialised above.
        unsafe { Shell_NotifyIconW(NIM_ADD, &data) };
    }

    fn refresh_tray(&self) {
        let tip = self.tooltip_text();
        let data = self.tray_data(&tip, None);
        // SAFETY: same as above.
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    fn balloon(&mut self, title: &str, text: &str, flags: u32) {
        let tip = self.tooltip_text();
        let data = self.tray_data(&tip, Some((title, text, flags)));
        // SAFETY: same as above.
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    /// A modal error for failures the user just asked for.  Balloons are
    /// too easy to miss entirely (they expire in seconds and follow the
    /// system's notification settings); a mount the user clicked for
    /// should say so until dismissed.  Autostart failures keep balloons.
    fn report_error(&self, title: &str, text: &str) {
        let text_w = wide(text);
        let title_w = wide(title);
        // SAFETY: valid strings and window.  0x10 = MB_ICONERROR.
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
                self.hwnd,
                text_w.as_ptr(),
                title_w.as_ptr(),
                0x0000_0010,
            )
        };
    }

    fn balloon_once(&mut self, key: &str, title: &str, text: &str, flags: u32) {
        let now = Instant::now();
        if let Some(at) = self.balloon_at.get(key) {
            if now.duration_since(*at).as_secs() < 60 {
                return;
            }
        }
        self.balloon_at.insert(key.to_string(), now);
        self.balloon(title, text, flags);
    }

    fn tooltip_text(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for c in &self.children {
            let mode = match c.state {
                ChildState::Starting => "starting…",
                ChildState::Mounted if c.effective_read_only => "read-only",
                ChildState::Mounted => "read/write",
            };
            parts.push(format!("{}: {} ({mode})", c.letter, c.label));
        }
        for p in &self.profiles {
            if !p.autostart
                || self.autostart_suppressed.contains(&p.key())
                || self.child_for_key(&p.key()).is_some()
            {
                continue;
            }
            if let Source::Disk { .. } = &p.source {
                let present = self
                    .detected
                    .as_ref()
                    .is_some_and(|d| d.iter().any(|v| v.uuid == p.uuid));
                if !present {
                    parts.push(format!("waiting for {}…", p.display_name()));
                }
            }
        }
        if parts.is_empty() {
            "ext4-winfsp tray — click to mount an ext4 volume".to_string()
        } else {
            let text = format!("ext4-winfsp: {}", parts.join(", "));
            text.chars().take(120).collect()
        }
    }

    fn child_for_key(&self, key: &str) -> Option<&Child> {
        self.children
            .iter()
            .find(|c| c.profile_key().as_deref() == Some(key))
    }

    // -- scanning and autostart restore --

    fn start_scan(&mut self) {
        if self.scanning {
            self.scan_pending = true;
            return;
        }
        self.scanning = true;
        self.scan_seq += 1;
        let seq = self.scan_seq;
        let hwnd = self.hwnd as usize;
        std::thread::spawn(move || {
            let result = crate::broker::list_volumes();
            let boxed = Box::into_raw(Box::new((seq, result))) as isize;
            // SAFETY: hwnd is the tray window, alive for the process; if the
            // post fails the box leaks (a few hundred bytes, once).
            unsafe {
                PostMessageW(hwnd as HWND, WM_SCAN_DONE, 0, boxed as LPARAM);
            }
        });
    }

    fn on_scan_done(&mut self, seq: u64, result: Result<Vec<DetectedVolume>, String>) {
        self.scanning = false;
        match result {
            Ok(volumes) => {
                self.detected = Some(volumes);
                self.scan_error = None;
            }
            Err(e) => {
                config::log_line(&format!("scan failed: {e}"));
                self.scan_error = Some(e);
                self.detected = None;
            }
        }
        self.restore_autostart_mounts();
        // A mount that was waiting on administrator trust: if the rescan
        // now shows the volume trusted, restore_autostart may already have
        // mounted it (read/write, from the fresh scan).  Otherwise mount
        // it here, or offer read-only if trust still did not take effect.
        if self.trust_ready && seq <= self.trust_ready_seq {
            // This scan started before the trust grant, so its result
            // still shows the old state.  Keep the mount pending and scan
            // again; only a scan started after the grant may resolve it.
            self.start_scan();
        } else if self.trust_ready {
            self.trust_ready = false;
            if let Some(pending) = self.pending_trust.take() {
                let key = format!("disk:{}", pending.volume.uuid);
                if self.child_for_key(&key).is_none() {
                    let fresh = self.detected.as_ref().and_then(|d| {
                        d.iter()
                            .find(|v| v.uuid.eq_ignore_ascii_case(&pending.volume.uuid))
                            .cloned()
                    });
                    match fresh {
                        Some(volume) if volume.trusted => {
                            self.spawn_detected(volume, pending.letter, false);
                        }
                        _ => {
                            self.offer_read_only_mount(
                                &pending.volume,
                                pending.letter,
                                "the trust did not take effect",
                            );
                        }
                    }
                }
            }
        }
        self.refresh_tray();
        if self.scan_pending {
            self.scan_pending = false;
            self.start_scan();
        }
    }

    fn restore_autostart_mounts(&mut self) {
        let profiles: Vec<Profile> = self.profiles.clone();
        for profile in &profiles {
            if !profile.autostart
                || self.autostart_suppressed.contains(&profile.key())
                || self.child_for_key(&profile.key()).is_some()
            {
                continue;
            }
            match &profile.source {
                Source::Disk { .. } => {
                    let Some(detected) = self.detected.as_ref() else {
                        continue;
                    };
                    let Some(volume) = detected
                        .iter()
                        .find(|v| v.uuid.eq_ignore_ascii_case(&profile.uuid))
                        .cloned()
                    else {
                        continue; // not plugged in yet; WM_DEVICECHANGE retries
                    };
                    let Some(letter) = self.choose_letter(profile.letter) else {
                        self.balloon_once(
                            &profile.key(),
                            "ext4-winfsp",
                            &format!("no free drive letter for {}", profile.display_name()),
                            NIIF_WARNING,
                        );
                        continue;
                    };
                    let effective_ro = profile.read_only || !volume.trusted;
                    let trust_notice =
                        (!profile.read_only && !volume.trusted).then(|| volume.uuid.clone());
                    let request = SpawnRequest {
                        spec: SpawnSpec::Disk {
                            disk: volume.disk,
                            partition: volume.partition,
                            uuid: volume.uuid.clone(),
                            label: volume.display_name(),
                        },
                        letter,
                        effective_read_only: effective_ro,
                        desired_read_only: profile.read_only,
                        trust_notice,
                        remember: true,
                        from_autostart: true,
                    };
                    if let Err(e) = self.spawn_child(request) {
                        config::log_line(&format!("autostart spawn failed: {e}"));
                    }
                }
                Source::Image { path } => {
                    if !path.exists() {
                        continue;
                    }
                    let Some(letter) = self.choose_letter(profile.letter) else {
                        continue;
                    };
                    let request = SpawnRequest {
                        spec: SpawnSpec::Image { path: path.clone() },
                        letter,
                        effective_read_only: profile.read_only,
                        desired_read_only: profile.read_only,
                        trust_notice: None,
                        remember: true,
                        from_autostart: true,
                    };
                    if let Err(e) = self.spawn_child(request) {
                        config::log_line(&format!("autostart spawn failed: {e}"));
                    }
                }
            }
        }
    }

    fn choose_letter(&self, preferred: char) -> Option<char> {
        let used = unsafe { GetLogicalDrives() };
        let mut taken = used;
        for c in &self.children {
            taken |= 1u32 << (c.letter as u32 - 'A' as u32);
        }
        let free: Vec<char> = mounts::free_letters(taken);
        free.contains(&preferred)
            .then_some(preferred)
            .or_else(|| free.into_iter().next())
    }

    // -- spawning and watching mount children --

    /// Mount a volume clicked in the flat discovered-volumes list: on its
    /// remembered letter and read-only choice if it has a profile, else on
    /// the first free letter, read/write.  (The flat row is the only entry
    /// for a detected remembered volume, so it has to carry the profile's
    /// choices the old remembered entry used to.)
    fn mount_volume_flat(&mut self, volume: DetectedVolume) {
        let (preferred, read_only) = self
            .profiles
            .iter()
            .find(|p| p.uuid.eq_ignore_ascii_case(&volume.uuid))
            .map(|p| (p.letter, p.read_only))
            .unwrap_or(('D', false));
        let Some(letter) = self.choose_letter(preferred) else {
            self.balloon("ext4-winfsp", "no free drive letter", NIIF_WARNING);
            return;
        };
        self.mount_detected(volume, letter, read_only);
    }

    /// Mount a detected disk volume the user picked in a menu.
    ///
    /// Read/write on a volume the broker does not yet trust cannot just
    /// proceed (the broker would refuse it), and silently downgrading to
    /// read-only is how users end up thinking the mount is broken.  So a
    /// manual read/write pick on an untrusted volume raises the elevation
    /// prompt to trust it first — the user explicitly asked for writable,
    /// an administrator explicitly approves, then it mounts read/write.
    /// Autostart never does this (no interactive prompt at logon); it keeps
    /// the read-only fallback with its balloon.
    fn mount_detected(&mut self, volume: DetectedVolume, letter: char, read_only: bool) {
        if !read_only && !volume.trusted {
            if self.pending_trust.is_some() {
                self.balloon(
                    "ext4-winfsp",
                    "Waiting for administrator approval for another volume first…",
                    NIIF_WARNING,
                );
                return;
            }
            self.pending_trust = Some(PendingMount {
                volume: volume.clone(),
                letter,
            });
            match self.launch_elevated_trust(&volume.uuid) {
                Ok(()) => {
                    self.balloon(
                        "ext4-winfsp",
                        &format!(
                            "Waiting for administrator approval to enable read/write for {}…",
                            volume.display_name()
                        ),
                        NIIF_INFO,
                    );
                }
                Err(e) => {
                    self.pending_trust = None;
                    self.offer_read_only_mount(&volume, letter, &e);
                }
            }
            return;
        }
        self.spawn_detected(volume, letter, read_only);
    }

    /// Spawn a detected-volume mount directly (already trusted, or the
    /// user picked read-only).
    fn spawn_detected(&mut self, volume: DetectedVolume, letter: char, read_only: bool) {
        let request = SpawnRequest {
            spec: SpawnSpec::Disk {
                disk: volume.disk,
                partition: volume.partition,
                uuid: volume.uuid.clone(),
                label: volume.display_name(),
            },
            letter,
            effective_read_only: read_only,
            desired_read_only: read_only,
            trust_notice: None,
            remember: true,
            from_autostart: false,
        };
        if let Err(e) = self.spawn_child(request) {
            self.report_error("ext4-winfsp: mount failed", &e);
        }
    }

    /// Ask for elevation to run `ext4-winfsp-broker trust <uuid>`, then report
    /// its exit code back on WM_TRUST_DONE from a blocking wait thread.
    fn launch_elevated_trust(&self, uuid: &str) -> Result<(), String> {
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SHELLEXECUTEINFOW};

        let broker = match self.ext4_winfsp.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.join("ext4-winfsp-broker.exe"),
            _ => PathBuf::from("ext4-winfsp-broker.exe"),
        };
        let verb = wide("runas");
        let file = wide(&broker.to_string_lossy());
        let params = wide(&format!("trust {uuid}"));
        let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = 0x0000_0400; // SEE_MASK_NOCLOSEPROCESS
        info.hwnd = self.hwnd;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = params.as_ptr();
        info.nShow = 0; // SW_HIDE: the UAC prompt is the interface
                        // SAFETY: fully initialised struct; strings live until the call.
        if unsafe { ShellExecuteExW(&mut info) } == 0 {
            return Err(format!(
                "administrator approval could not be shown ({})",
                std::io::Error::last_os_error()
            ));
        }
        let process = info.hProcess as usize;
        let hwnd = self.hwnd as usize;
        std::thread::spawn(move || {
            // SAFETY: blocking wait on our own process handle.
            unsafe { WaitForSingleObject(process as _, u32::MAX) };
            let code = mounts::exit_code(process).unwrap_or(1);
            mounts::close_handle(process);
            // SAFETY: tray window outlives this wait.
            unsafe { PostMessageW(hwnd as HWND, WM_TRUST_DONE, code as usize, 0) };
        });
        Ok(())
    }

    fn on_trust_done(&mut self, exit_code: u32) {
        if exit_code == 0 {
            // Trust may now be in effect; the rescan resumes the mount.
            // Any scan already in flight started before the grant and must
            // not resolve it with stale state.
            self.trust_ready = true;
            self.trust_ready_seq = self.scan_seq;
            self.start_scan();
            return;
        }
        if let Some(pending) = self.pending_trust.take() {
            self.offer_read_only_mount(
                &pending.volume,
                pending.letter,
                "administrator approval was declined or failed",
            );
        }
    }

    /// Read/write could not be (or was not) enabled: say so plainly and
    /// let the user choose read-only instead of guessing for them.
    fn offer_read_only_mount(&mut self, volume: &DetectedVolume, letter: char, reason: &str) {
        let text = format!(
            "{} is not enabled for read/write mount ({reason}).\n\n\
             An administrator must trust this volume first:\n\
             ext4-winfsp-broker trust {}\n\n\
             Mount it read-only on {letter}: instead?",
            volume.display_name(),
            volume.uuid,
            letter = letter,
        );
        let text_w = wide(&text);
        let title_w = wide("ext4-winfsp: read/write not enabled");
        // SAFETY: valid strings/window.  4 = MB_YESNO, 0x30 = MB_ICONWARNING.
        let answer = unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
                self.hwnd,
                text_w.as_ptr(),
                title_w.as_ptr(),
                0x0000_0034,
            )
        };
        if answer == 6 {
            // IDYES
            self.spawn_detected(volume.clone(), letter, true);
        }
    }

    fn spawn_child(&mut self, request: SpawnRequest) -> Result<(), String> {
        let label = request.spec.label();
        let args = request.spec.args(
            request.letter,
            request.effective_read_only,
            self.hide_dotfiles,
        );
        let spawned = mounts::spawn_mount(&self.ext4_winfsp, &args)?;
        let pid = spawned.pid;
        let hwnd = self.hwnd as usize;
        let pipe = spawned.pipe_read;
        std::thread::spawn(move || {
            // Block on the pipe: lines arrive as the child prints them, EOF
            // when it exits.  No polling anywhere.
            let mut pending: Vec<u8> = Vec::new();
            let mut buf = [0u8; 1024];
            while let Some(n) = mounts::read_some(pipe, &mut buf) {
                pending.extend_from_slice(&buf[..n]);
                while let Some(at) = pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = pending.drain(..=at).collect();
                    let text = String::from_utf8_lossy(&line).trim_end().to_string();
                    let boxed = Box::into_raw(Box::new(text)) as isize;
                    // SAFETY: tray window outlives its children handling.
                    unsafe {
                        PostMessageW(hwnd as HWND, WM_CHILD_LINE, pid as usize, boxed as LPARAM);
                    }
                }
            }
            if !pending.is_empty() {
                let text = String::from_utf8_lossy(&pending).trim_end().to_string();
                let boxed = Box::into_raw(Box::new(text)) as isize;
                // SAFETY: see above.
                unsafe {
                    PostMessageW(hwnd as HWND, WM_CHILD_LINE, pid as usize, boxed as LPARAM);
                }
            }
            mounts::close_handle(pipe);
            // SAFETY: see above.
            unsafe { PostMessageW(hwnd as HWND, WM_CHILD_EXIT, pid as usize, 0) };
        });
        if !request.from_autostart {
            // A manual mount is the user reversing an earlier explicit
            // unmount; lift its session suppression.
            self.autostart_suppressed
                .remove(&request.spec.profile_key());
            // Immediate feedback: the menu has already disappeared by the
            // time anything else can report, and a balloon nobody notices
            // (focus assist, a glance away) must not be the only signal.
            self.balloon(
                "ext4-winfsp",
                &format!("Mounting {} on {}:…", label, request.letter),
                NIIF_INFO,
            );
        }
        self.children.push(Child {
            pid,
            process: spawned.process,
            letter: request.letter,
            label,
            spec: request.spec,
            effective_read_only: request.effective_read_only,
            desired_read_only: request.desired_read_only,
            trust_notice: request.trust_notice,
            remember: request.remember,
            from_autostart: request.from_autostart,
            state: ChildState::Starting,
            unmount_requested: false,
            output: String::new(),
        });
        self.refresh_tray();
        Ok(())
    }

    fn unmount_pid(&mut self, pid: u32) {
        if let Some(child) = self.children.iter_mut().find(|c| c.pid == pid) {
            child.unmount_requested = true;
            if let Some(key) = child.profile_key() {
                self.autostart_suppressed.insert(key);
            }
        }
        if let Err(e) =
            mounts::spawn_detached(&self.ext4_winfsp, &["unmount".to_string(), pid.to_string()])
        {
            self.balloon("ext4-winfsp", &e, NIIF_ERROR);
        }
    }

    fn on_child_line(&mut self, pid: u32, line: String) {
        config::log_line(&format!("mount {pid}: {line}"));
        let Some(child) = self.children.iter_mut().find(|c| c.pid == pid) else {
            return;
        };
        if child.output.len() > 32768 {
            let drop = child.output.len() / 2;
            child.output.drain(..drop);
        }
        child.output.push_str(&line);
        child.output.push('\n');
        if !line.starts_with("mounted ") || child.state != ChildState::Starting {
            return;
        }
        child.state = ChildState::Mounted;
        let (letter, label, trust_notice, from_autostart) = (
            child.letter,
            child.label.clone(),
            child.trust_notice.clone(),
            child.from_autostart,
        );
        self.remember_mount(pid);
        if let Some(uuid) = trust_notice {
            self.balloon(
                "ext4-winfsp",
                &format!(
                    "{letter}: {label} mounted read-only. For read/write, run as \
                     administrator: ext4-winfsp-broker trust {uuid}"
                ),
                NIIF_WARNING,
            );
        } else if !from_autostart {
            self.balloon(
                "ext4-winfsp",
                &format!("{letter}: {label} mounted"),
                NIIF_INFO,
            );
        }
        self.refresh_tray();
    }

    /// Create or refresh the remembered profile for a mount that just came
    /// up, and persist it.
    fn remember_mount(&mut self, pid: u32) {
        let Some(child) = self.children.iter().find(|c| c.pid == pid) else {
            return;
        };
        let (uuid, source) = match &child.spec {
            SpawnSpec::Disk {
                disk,
                partition,
                uuid,
                ..
            } => (
                uuid.clone(),
                Source::Disk {
                    disk: *disk,
                    partition: *partition,
                },
            ),
            SpawnSpec::Image { path } => (String::new(), Source::Image { path: path.clone() }),
        };
        let key = match &source {
            Source::Disk { .. } => format!("disk:{uuid}"),
            Source::Image { path } => format!("image:{}", path.display()),
        };
        let label = child.label.clone();
        let letter = child.letter;
        let desired_ro = child.desired_read_only;
        let remember = child.remember;
        if let Some(p) = self.profiles.iter_mut().find(|p| p.key() == key) {
            p.letter = letter;
            if matches!(p.source, Source::Disk { .. }) {
                p.source = source;
                p.uuid = uuid;
            }
            if !label.is_empty() && !matches!(p.source, Source::Image { .. }) {
                p.label = label;
            }
            p.read_only = desired_ro;
        } else if remember {
            self.profiles.push(Profile {
                uuid,
                label: if matches!(source, Source::Disk { .. }) {
                    label
                } else {
                    String::new()
                },
                letter,
                read_only: desired_ro,
                autostart: true,
                source,
            });
        } else {
            return;
        }
        if let Err(e) = config::save(&self.profiles, &self.settings()) {
            config::log_line(&format!("cannot save mounts.ini: {e}"));
        }
    }

    fn on_child_exit(&mut self, pid: u32) {
        let Some(at) = self.children.iter().position(|c| c.pid == pid) else {
            return;
        };
        let child = self.children.remove(at);
        let code = mounts::exit_code(child.process);
        mounts::close_handle(child.process);
        match child.state {
            ChildState::Starting => {
                let failure = mounts::classify_failure(&child.output);
                if let Failure::TrustDenied { uuid } = failure {
                    if !child.effective_read_only && !child.desired_read_only {
                        let notice = uuid.or_else(|| child.trust_notice.clone());
                        if let Ok(()) = self.spawn_child(SpawnRequest {
                            spec: child.spec.clone(),
                            letter: child.letter,
                            effective_read_only: true,
                            desired_read_only: false,
                            trust_notice: notice,
                            remember: child.remember,
                            from_autostart: child.from_autostart,
                        }) {
                            return;
                        }
                    }
                }
                config::log_line(&format!(
                    "mount {pid} ({}) failed:\n{}",
                    child.label, child.output
                ));
                let summary = mounts::tail_summary(&child.output);
                let text = if summary.is_empty() {
                    format!(
                        "could not mount {} on {}: (exit {})",
                        child.label,
                        child.letter,
                        code.map_or("?".into(), |c| c.to_string())
                    )
                } else {
                    format!(
                        "could not mount {} on {}: {summary}",
                        child.label, child.letter
                    )
                };
                if child.from_autostart {
                    let key = child.profile_key().unwrap_or_else(|| child.label.clone());
                    self.balloon_once(&key, "ext4-winfsp: mount failed", &text, NIIF_ERROR);
                } else {
                    let log = config::log_path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "the tray log".into());
                    self.report_error(
                        "ext4-winfsp: mount failed",
                        &format!("{text}\n\nDetails were written to {log}."),
                    );
                }
            }
            ChildState::Mounted => {
                // A clean `unmounted ...` exit is somebody's explicit
                // unmount (ours set the flag above; the CLI's is visible in
                // the output).  Suppress autostart for the rest of this
                // session so the device-change rescan it triggers does not
                // instantly remount the volume.
                let clean_unmount = code == Some(0)
                    && child
                        .output
                        .lines()
                        .any(|l| l.trim_start().starts_with("unmounted "));
                if child.unmount_requested || clean_unmount {
                    if let Some(key) = child.profile_key() {
                        self.autostart_suppressed.insert(key);
                    }
                } else {
                    config::log_line(&format!(
                        "mount {pid} ({}) exited unexpectedly (code {}):\n{}",
                        child.label,
                        code.map_or("?".into(), |c| c.to_string()),
                        child.output
                    ));
                    self.balloon(
                        "ext4-winfsp",
                        &format!("{}: {} unmounted unexpectedly", child.letter, child.label),
                        NIIF_WARNING,
                    );
                }
            }
        }
        self.refresh_tray();
    }

    // -- menus --

    fn add_action(&mut self, menu: HMENU, text: &str, action: MenuAction, checked: bool) {
        let id = FIRST_MENU_ID + self.actions.len() as u32;
        self.actions.push(action);
        let wide = wide(text);
        let flags = MF_STRING | if checked { MF_CHECKED } else { 0 };
        // SAFETY: valid menu, NUL-terminated text.
        unsafe { AppendMenuW(menu, flags, id as usize, wide.as_ptr()) };
    }

    fn add_disabled(&self, menu: HMENU, text: &str) {
        let wide = wide(text);
        // SAFETY: valid menu, NUL-terminated text.
        unsafe { AppendMenuW(menu, MF_STRING | MF_DISABLED, 0, wide.as_ptr()) };
    }

    fn add_separator(&self, menu: HMENU) {
        // SAFETY: valid menu.
        unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null()) };
    }

    fn add_submenu(&self, menu: HMENU, text: &str, sub: HMENU) {
        let wide = wide(text);
        // SAFETY: valid menus, NUL-terminated text.
        unsafe { AppendMenuW(menu, MF_POPUP, sub as usize, wide.as_ptr()) };
    }

    /// Show `menu` at the cursor and return the chosen action, if any.
    /// `self.actions` must hold the actions in the order they were added.
    /// Destroying the menu here keeps every caller from leaking submenus.
    fn popup(&mut self, menu: HMENU) -> Option<MenuAction> {
        let mut point = POINT { x: 0, y: 0 };
        // SAFETY: valid out pointer.
        unsafe { GetCursorPos(&mut point) };
        // SAFETY: our window.
        unsafe { SetForegroundWindow(self.hwnd) };
        // SAFETY: valid menu and window; returns the chosen id.
        let chosen = unsafe {
            TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                point.x,
                point.y,
                0,
                self.hwnd,
                std::ptr::null(),
            )
        };
        // Standard dismissal fix: a foreground-changing message after track.
        // SAFETY: valid window.
        unsafe { PostMessageW(self.hwnd, WM_NULL, 0, 0) };
        // SAFETY: ours.
        unsafe { DestroyMenu(menu) };
        if chosen > 0 {
            let chosen = chosen as u32;
            if (FIRST_MENU_ID..FIRST_MENU_ID + self.actions.len() as u32).contains(&chosen) {
                return Some(self.actions[(chosen - FIRST_MENU_ID) as usize].clone());
            }
        }
        None
    }

    fn show_menu(&mut self) {
        self.actions.clear();
        // SAFETY: plain menu creation.
        let menu = unsafe { CreatePopupMenu() };
        if menu.is_null() {
            return;
        }
        self.build_menu(menu);
        if let Some(action) = self.popup(menu) {
            self.dispatch(action);
        }
    }

    /// Free drive letters right now (logical drives minus our children's).
    fn free_letters_now(&self) -> Vec<char> {
        let mut taken = unsafe { GetLogicalDrives() };
        for c in &self.children {
            taken |= 1u32 << (c.letter as u32 - 'A' as u32);
        }
        mounts::free_letters(taken)
    }

    fn build_menu(&mut self, menu: HMENU) {
        let external: Vec<u32> = mounts::running_mount_pids()
            .into_iter()
            .filter(|pid| !self.children.iter().any(|c| c.pid == *pid))
            .collect();

        // Mounted by (or starting under) this tray.
        if self.children.is_empty() {
            self.add_disabled(menu, "(no mounts)");
        } else {
            let children: Vec<MountedEntry> = self
                .children
                .iter()
                .map(|c| {
                    let key = c.profile_key();
                    let autostart = key.as_deref().and_then(|k| {
                        self.profiles
                            .iter()
                            .find(|p| p.key() == k)
                            .map(|p| p.autostart)
                    });
                    MountedEntry {
                        pid: c.pid,
                        text: format!(
                            "{}: {} ({})",
                            c.letter,
                            c.label,
                            match c.state {
                                ChildState::Starting => "starting…",
                                ChildState::Mounted if c.effective_read_only => "read-only",
                                ChildState::Mounted => "read/write",
                            }
                        ),
                        state: c.state,
                        profile_key: key,
                        profile_autostart: autostart,
                    }
                })
                .collect();
            for entry in children {
                // SAFETY: plain menu creation.
                let sub = unsafe { CreatePopupMenu() };
                let letter = self
                    .children
                    .iter()
                    .find(|c| c.pid == entry.pid)
                    .map(|c| c.letter)
                    .unwrap_or('?');
                if entry.state == ChildState::Mounted {
                    self.add_action(
                        sub,
                        "Open in Explorer",
                        MenuAction::OpenLetter(letter),
                        false,
                    );
                } else {
                    self.add_disabled(sub, "(starting…)");
                }
                self.add_action(sub, "Unmount", MenuAction::UnmountPid(entry.pid), false);
                if let (Some(key), Some(autostart)) = (&entry.profile_key, entry.profile_autostart)
                {
                    self.add_action(
                        sub,
                        "Start automatically at logon",
                        MenuAction::ToggleProfileAutostart(key.clone()),
                        autostart,
                    );
                    self.add_action(
                        sub,
                        "Forget this volume",
                        MenuAction::ForgetProfile(key.clone()),
                        false,
                    );
                }
                self.add_submenu(menu, &entry.text, sub);
            }
        }
        for pid in &external {
            // SAFETY: plain menu creation.
            let sub = unsafe { CreatePopupMenu() };
            self.add_action(
                sub,
                &format!("Unmount (pid {pid})"),
                MenuAction::UnmountPid(*pid),
                false,
            );
            self.add_submenu(
                menu,
                &format!("ext4-winfsp mount (pid {pid}, started elsewhere)"),
                sub,
            );
        }

        self.add_separator(menu);

        // Discovered volumes, flat in this menu: one click mounts on the
        // remembered letter (or the first free one).  No second submenu
        // level to hover across.  Already-mounted volumes are omitted —
        // they are listed above with their Open/Unmount actions.
        match (&self.detected, &self.scan_error) {
            (Some(volumes), _) => {
                let volumes = volumes.clone();
                let mut mountable = 0usize;
                for volume in &volumes {
                    let already_mounted = self.children.iter().any(|c| {
                        matches!(&c.spec, SpawnSpec::Disk { uuid, .. } if uuid.eq_ignore_ascii_case(&volume.uuid))
                    });
                    // With a label or partition name the name comes first and
                    // the numbers locate it; with only the disk model the
                    // display name already says disk + partition, so don't
                    // repeat them ("…500GB partition 2 — disk 2 partition 2").
                    let suffix = if volume.trusted {
                        ""
                    } else {
                        " (read-only until trusted)"
                    };
                    // Compose without repeating the disk/partition numbers
                    // that display_name() already carries: a label or GPT
                    // name locates the volume by name, so follow it with the
                    // numbers; a disk-model name already ends with them.
                    let size = human_size(volume.length);
                    let base = if !volume.label.is_empty() {
                        format!(
                            "{} — disk {} partition {}, {}{}",
                            volume.label, volume.disk, volume.partition, size, suffix
                        )
                    } else if !volume.partition_name.is_empty() && !volume.disk_name.is_empty() {
                        format!(
                            "{} — {} partition {}, {}{}",
                            volume.partition_name, volume.disk_name, volume.partition, size, suffix
                        )
                    } else if !volume.partition_name.is_empty() {
                        format!(
                            "{} — disk {} partition {}, {}{}",
                            volume.partition_name, volume.disk, volume.partition, size, suffix
                        )
                    } else {
                        // display_name() is "… partition N" or "disk D partition N".
                        format!("{}, {}{}", volume.display_name(), size, suffix)
                    };
                    if already_mounted {
                        continue;
                    }
                    mountable += 1;
                    self.add_action(
                        menu,
                        &base,
                        MenuAction::MountVolumeFlat {
                            volume: volume.clone(),
                        },
                        false,
                    );
                }
                if mountable == 0 && volumes.is_empty() {
                    // When every detected volume is mounted the top section
                    // already lists them; a disabled placeholder here would
                    // just repeat that.
                    self.add_disabled(menu, "(no ext4 partitions found)");
                }
            }
            (None, Some(error)) => {
                let short: String = error.chars().take(60).collect();
                self.add_disabled(menu, &format!("cannot scan disks: {short}"));
                self.add_action(menu, "Try again", MenuAction::Refresh, false);
            }
            (None, None) => {
                self.add_disabled(menu, "(scanning disks…)");
            }
        }
        self.add_action(menu, "Mount an image…", MenuAction::MountImage, false);

        // Remembered volumes not already listed above.  A remembered disk
        // volume that has been detected appears as its flat row (and, once
        // mounted, in the top section — with its autostart/forget controls
        // there), so listing it again here shows the same partition twice.
        // What belongs here is only what is not represented above: a disk
        // that has not arrived yet, and unmounted image profiles.
        let remembered_visible: Vec<Profile> = self
            .profiles
            .iter()
            .filter(|p| {
                self.child_for_key(&p.key()).is_none()
                    && !(matches!(&p.source, Source::Disk { .. })
                        && self.detected.as_ref().is_some_and(|d| {
                            d.iter().any(|v| v.uuid.eq_ignore_ascii_case(&p.uuid))
                        }))
            })
            .cloned()
            .collect();
        if self.profiles.is_empty() {
            self.add_separator(menu);
            self.add_disabled(menu, "(no remembered volumes)");
        } else if !remembered_visible.is_empty() {
            self.add_separator(menu);
            for profile in &remembered_visible {
                // SAFETY: plain menu creation.
                let sub = unsafe { CreatePopupMenu() };
                let key = profile.key();
                // Copied out: add_action below needs &mut self.
                let mounted = self.child_for_key(&key).map(|c| (c.pid, c.letter, c.state));
                let state = match mounted {
                    Some((_, _, ChildState::Starting)) => "starting…".to_string(),
                    Some((_, letter, ChildState::Mounted)) => format!("mounted on {letter}:"),
                    None if !profile.autostart => "not mounted".to_string(),
                    None => match &profile.source {
                        Source::Disk { .. } => {
                            let present = self.detected.as_ref().is_some_and(|d| {
                                d.iter().any(|v| v.uuid.eq_ignore_ascii_case(&profile.uuid))
                            });
                            if present {
                                "not mounted".into()
                            } else {
                                "waiting for disk…".into()
                            }
                        }
                        Source::Image { path } => {
                            if path.exists() {
                                "not mounted".into()
                            } else {
                                "image not found".into()
                            }
                        }
                    },
                };
                match mounted {
                    Some((pid, letter, child_state)) => {
                        if child_state == ChildState::Mounted {
                            self.add_action(
                                sub,
                                "Open in Explorer",
                                MenuAction::OpenLetter(letter),
                                false,
                            );
                        }
                        self.add_action(sub, "Unmount", MenuAction::UnmountPid(pid), false);
                    }
                    None => {
                        // Only disabled states worth a line of their own;
                        // plain "not mounted" needs none — Mount now says it.
                        if state == "waiting for disk…" || state == "image not found" {
                            self.add_disabled(sub, &format!("({state})"));
                        }
                        self.add_action(
                            sub,
                            "Mount now",
                            MenuAction::MountProfile(key.clone()),
                            false,
                        );
                    }
                }
                self.add_action(
                    sub,
                    "Start automatically at logon",
                    MenuAction::ToggleProfileAutostart(key.clone()),
                    profile.autostart,
                );
                self.add_action(
                    sub,
                    "Forget this volume",
                    MenuAction::ForgetProfile(key),
                    false,
                );
                // Just the name.  The mounted section at the top already
                // shows the letter and mode, and repeating
                // "name (L:) — mounted on L:" here (plus a disabled copy
                // inside) was saying one thing three times.
                self.add_submenu(menu, &profile.display_name(), sub);
            }
        }

        self.add_separator(menu);
        self.add_action(
            menu,
            "Start tray at logon",
            MenuAction::ToggleTrayAutostart,
            tray_autostart_enabled(),
        );
        self.add_action(
            menu,
            "Hide dotfiles (HIDDEN attribute)",
            MenuAction::ToggleHideDotfiles,
            self.hide_dotfiles,
        );
        self.add_action(menu, "Refresh disks", MenuAction::Refresh, false);
        self.add_action(menu, "About ext4-winfsp tray…", MenuAction::About, false);
        self.add_separator(menu);
        self.add_action(menu, "Exit (keep mounts running)", MenuAction::Exit, false);
    }

    fn dispatch(&mut self, action: MenuAction) {
        match action {
            MenuAction::MountVolumeFlat { volume } => self.mount_volume_flat(volume),
            MenuAction::MountImage => self.mount_image_flow(),
            MenuAction::MountImageLetter {
                path,
                letter,
                read_only,
                remember,
            } => {
                let _ = self.spawn_child(SpawnRequest {
                    spec: SpawnSpec::Image { path },
                    letter,
                    effective_read_only: read_only,
                    desired_read_only: read_only,
                    trust_notice: None,
                    remember,
                    from_autostart: false,
                });
            }
            // Only meaningful inside mount_image_flow's popup loop.
            MenuAction::ToggleImageRemember | MenuAction::Cancel => {}
            MenuAction::OpenLetter(letter) => {
                let path = wide(&format!("{letter}:\\"));
                // SAFETY: plain shell call; the return value is an HINSTANCE
                // that encodes success (> 32).
                let result = unsafe {
                    windows_sys::Win32::UI::Shell::ShellExecuteW(
                        self.hwnd,
                        wide("open").as_ptr(),
                        path.as_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        SW_SHOW,
                    )
                };
                if result as isize <= 32 {
                    self.balloon(
                        "ext4-winfsp",
                        &format!("cannot open {letter}: in Explorer"),
                        NIIF_ERROR,
                    );
                }
            }
            MenuAction::UnmountPid(pid) => self.unmount_pid(pid),
            MenuAction::MountProfile(key) => self.mount_profile_now(&key),
            MenuAction::ToggleProfileAutostart(key) => {
                let mut now_on = false;
                if let Some(p) = self.profiles.iter_mut().find(|p| p.key() == key) {
                    p.autostart = !p.autostart;
                    now_on = p.autostart;
                }
                if let Err(e) = config::save(&self.profiles, &self.settings()) {
                    config::log_line(&format!("cannot save mounts.ini: {e}"));
                }
                if now_on {
                    self.autostart_suppressed.remove(&key);
                    self.start_scan();
                }
            }
            MenuAction::ForgetProfile(key) => {
                self.autostart_suppressed.remove(&key);
                self.profiles.retain(|p| p.key() != key);
                if let Err(e) = config::save(&self.profiles, &self.settings()) {
                    config::log_line(&format!("cannot save mounts.ini: {e}"));
                }
                self.refresh_tray();
            }
            MenuAction::ToggleTrayAutostart => {
                let on = !tray_autostart_enabled();
                match set_tray_autostart(on) {
                    Ok(()) => self.balloon(
                        "ext4-winfsp",
                        if on {
                            "The tray will start at logon and restore remembered mounts."
                        } else {
                            "The tray will no longer start at logon."
                        },
                        NIIF_INFO,
                    ),
                    Err(e) => self.balloon("ext4-winfsp", &e, NIIF_ERROR),
                }
            }
            MenuAction::ToggleHideDotfiles => {
                self.hide_dotfiles = !self.hide_dotfiles;
                if let Err(e) = config::save(&self.profiles, &self.settings()) {
                    config::log_line(&format!("cannot save mounts.ini: {e}"));
                }
                self.balloon(
                    "ext4-winfsp",
                    if self.hide_dotfiles {
                        "Dotfiles will be marked HIDDEN on mounts started from now on (remount to change running ones)."
                    } else {
                        "Dotfiles will be shown normally on mounts started from now on (remount to change running ones)."
                    },
                    NIIF_INFO,
                );
            }
            MenuAction::Refresh => self.start_scan(),
            MenuAction::About => {
                let text = wide(&format!(
                    "ext4-winfsp tray {}\n\n\
                     Click the icon to mount or unmount ext4 volumes.\n\
                     Volumes mounted from here are remembered (by UUID) and \
                     brought back when the tray starts at logon.\n\n\
                     Mount logs: {}\n\
                     Remembered mounts: {}",
                    env!("CARGO_PKG_VERSION"),
                    config::log_path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "?".into()),
                    config::config_path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "?".into()),
                ));
                let title = wide("About ext4-winfsp tray");
                // SAFETY: valid strings and window.
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
                        self.hwnd,
                        text.as_ptr(),
                        title.as_ptr(),
                        0x0000_0040, // MB_ICONINFORMATION
                    )
                };
            }
            MenuAction::Exit => {
                // SAFETY: valid window.
                unsafe { PostMessageW(self.hwnd, WM_CLOSE, 0, 0) };
            }
        }
    }

    fn mount_profile_now(&mut self, key: &str) {
        let Some(profile) = self.profiles.iter().find(|p| p.key() == key).cloned() else {
            return;
        };
        match &profile.source {
            Source::Disk { .. } => {
                let volume = self.detected.as_ref().and_then(|d| {
                    d.iter()
                        .find(|v| v.uuid.eq_ignore_ascii_case(&profile.uuid))
                        .cloned()
                });
                let Some(volume) = volume else {
                    self.balloon(
                        "ext4-winfsp",
                        &format!(
                            "{} is not present right now (waiting for its disk)",
                            profile.display_name()
                        ),
                        NIIF_WARNING,
                    );
                    return;
                };
                let Some(letter) = self.choose_letter(profile.letter) else {
                    self.balloon("ext4-winfsp", "no free drive letter", NIIF_WARNING);
                    return;
                };
                self.mount_detected(volume, letter, profile.read_only);
            }
            Source::Image { path } => {
                if !path.exists() {
                    self.balloon(
                        "ext4-winfsp",
                        &format!("{} does not exist", path.display()),
                        NIIF_WARNING,
                    );
                    return;
                }
                let Some(letter) = self.choose_letter(profile.letter) else {
                    self.balloon("ext4-winfsp", "no free drive letter", NIIF_WARNING);
                    return;
                };
                let _ = self.spawn_child(SpawnRequest {
                    spec: SpawnSpec::Image { path: path.clone() },
                    letter,
                    effective_read_only: profile.read_only,
                    desired_read_only: profile.read_only,
                    trust_notice: None,
                    remember: true,
                    from_autostart: false,
                });
            }
        }
    }

    /// Pick an image, then a letter — as a menu cascade rather than a
    /// dialog window, so everything the user sees is drawn by the OS.
    /// Toggling "Remember" reshows the menu with the tick updated; the
    /// loop ends on a letter, Cancel, or dismissal.
    fn mount_image_flow(&mut self) {
        let Some(path) = pick_image_file(self.hwnd) else {
            return;
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let mut remember = true;
        loop {
            let free = self.free_letters_now();
            if free.is_empty() {
                self.balloon("ext4-winfsp", "no free drive letter", NIIF_WARNING);
                return;
            }
            self.actions.clear();
            // SAFETY: plain menu creation.
            let menu = unsafe { CreatePopupMenu() };
            if menu.is_null() {
                return;
            }
            self.add_disabled(menu, &format!("Mount {name} on:"));
            self.add_separator(menu);
            for letter in &free {
                self.add_action(
                    menu,
                    &format!("{letter}:  read/write"),
                    MenuAction::MountImageLetter {
                        path: path.clone(),
                        letter: *letter,
                        read_only: false,
                        remember,
                    },
                    false,
                );
            }
            self.add_separator(menu);
            // SAFETY: plain menu creation.
            let ro_sub = unsafe { CreatePopupMenu() };
            for letter in &free {
                self.add_action(
                    ro_sub,
                    &format!("{letter}:  read-only"),
                    MenuAction::MountImageLetter {
                        path: path.clone(),
                        letter: *letter,
                        read_only: true,
                        remember,
                    },
                    false,
                );
            }
            self.add_submenu(menu, "Mount read-only", ro_sub);
            self.add_separator(menu);
            self.add_action(
                menu,
                "Remember, mount at logon",
                MenuAction::ToggleImageRemember,
                remember,
            );
            self.add_action(menu, "Cancel", MenuAction::Cancel, false);
            match self.popup(menu) {
                Some(MenuAction::ToggleImageRemember) => remember = !remember,
                Some(action @ MenuAction::MountImageLetter { .. }) => {
                    self.dispatch(action);
                    return;
                }
                _ => return,
            }
        }
    }

    fn cleanup(&mut self) {
        let data = self.tray_data("", None);
        // SAFETY: the icon was added with this window/id.
        unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
        if self.notify_handle != 0 {
            // SAFETY: ours from RegisterDeviceNotificationW.
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::UnregisterDeviceNotification(
                    self.notify_handle as _,
                )
            };
            self.notify_handle = 0;
        }
        for child in &self.children {
            mounts::close_handle(child.process);
        }
    }
}

fn register_taskbar_created() -> u32 {
    // SAFETY: a plain name.
    unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) }
}

fn app_of(hwnd: HWND) -> Option<&'static mut App> {
    // SAFETY: the pointer was stored by WM_CREATE and lives until WM_DESTROY.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if ptr == 0 {
        None
    } else {
        Some(unsafe { &mut *(ptr as *mut App) })
    }
}

// ---- HKCU Run entry (the tray's own logon autostart) ----------------------------

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "ext4-winfsp-tray";

pub fn tray_autostart_enabled() -> bool {
    autostart_value().is_some_and(|v| {
        let exe = mounts::current_exe_path();
        let current = exe.to_string_lossy();
        let v = v.trim().trim_matches('"');
        v.eq_ignore_ascii_case(&current)
    })
}

pub fn set_tray_autostart(on: bool) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
    };

    let key_wide = wide(RUN_KEY);
    let value_wide = wide(RUN_VALUE);
    let mut hkey: HKEY = std::ptr::null_mut();
    let flags = if on {
        KEY_SET_VALUE
    } else {
        KEY_QUERY_VALUE | KEY_SET_VALUE
    };
    // SAFETY: valid key name and out pointer.
    let rc = unsafe {
        if on {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                key_wide.as_ptr(),
                0,
                std::ptr::null(),
                0,
                flags,
                std::ptr::null(),
                &mut hkey,
                std::ptr::null_mut(),
            )
        } else {
            RegOpenKeyExW(HKEY_CURRENT_USER, key_wide.as_ptr(), 0, flags, &mut hkey)
        }
    };
    if rc != 0 {
        return Err(format!("cannot open HKCU\\{RUN_KEY} (error {rc})"));
    }
    let result = if on {
        let exe = mounts::current_exe_path();
        let text = wide(&format!("\"{}\"", exe.display()));
        // SAFETY: valid handle, names and data.
        let rc = unsafe {
            RegSetValueExW(
                hkey,
                value_wide.as_ptr(),
                0,
                REG_SZ,
                text.as_ptr().cast(),
                (text.len() * 2) as u32,
            )
        };
        (rc == 0)
            .then_some(())
            .ok_or_else(|| format!("cannot set the autostart entry (error {rc})"))
    } else {
        // SAFETY: valid handle and name.  A missing value is success here.
        let rc = unsafe { RegDeleteValueW(hkey, value_wide.as_ptr()) };
        if rc == 0 || rc == 234 {
            Ok(())
        } else {
            Err(format!("cannot remove the autostart entry (error {rc})"))
        }
    };
    // SAFETY: ours.
    unsafe { RegCloseKey(hkey) };
    result
}

fn autostart_value() -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY_CURRENT_USER, KEY_QUERY_VALUE,
    };

    let mut hkey: windows_sys::Win32::System::Registry::HKEY = std::ptr::null_mut();
    let key_wide = wide(RUN_KEY);
    // SAFETY: valid key name and out pointer.
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            key_wide.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    };
    if rc != 0 {
        return None;
    }
    let name = wide(RUN_VALUE);
    let mut size = 0u32;
    // SAFETY: size query with a null buffer.
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            name.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if rc != 0 || size == 0 {
        // SAFETY: ours.
        unsafe { RegCloseKey(hkey) };
        return None;
    }
    let mut buf = vec![0u16; (size as usize) / 2 + 1];
    let mut written = (buf.len() * 2) as u32;
    // SAFETY: buffer sized by the query.
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            name.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut written,
        )
    };
    // SAFETY: ours.
    unsafe { RegCloseKey(hkey) };
    if rc != 0 {
        return None;
    }
    Some(
        String::from_utf16_lossy(&buf)
            .trim_end_matches('\0')
            .to_string(),
    )
}

// ---- icons ------------------------------------------------------------------------

fn load_icon(ico: &[u8]) -> usize {
    // ICONDIR: reserved, type, count; then 16-byte entries.
    if ico.len() < 6 {
        return fallback_icon();
    }
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let mut best: Option<(u32, usize, usize)> = None; // (width, offset, size)
    for i in 0..count {
        let at = 6 + i * 16;
        if at + 16 > ico.len() {
            break;
        }
        let width = if ico[at] == 0 { 256 } else { ico[at] as u32 };
        let size = u32::from_le_bytes(ico[at + 8..at + 12].try_into().unwrap()) as usize;
        let offset = u32::from_le_bytes(ico[at + 12..at + 16].try_into().unwrap()) as usize;
        if offset + size > ico.len() {
            continue;
        }
        let better = match best {
            None => true,
            Some((w, _, _)) => width <= 48 && (w > 48 || width > w),
        };
        if better {
            best = Some((width, offset, size));
        }
    }
    let Some((width, offset, size)) = best else {
        return fallback_icon();
    };
    let image = &ico[offset..offset + size];
    // SAFETY: the slice is one ICO image (a DIB), as CreateIconFromResourceEx
    // expects.
    let icon = unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::CreateIconFromResourceEx(
            image.as_ptr(),
            image.len() as u32,
            1,
            0x0003_0000,
            width as i32,
            width as i32,
            0,
        )
    };
    if icon.is_null() {
        fallback_icon()
    } else {
        icon as usize
    }
}

fn fallback_icon() -> usize {
    // SAFETY: IDI_APPLICATION is a stock icon name.
    let icon = unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) };
    icon as usize
}

// ---- file picker and letter dialog ------------------------------------------------

fn pick_image_file(hwnd: HWND) -> Option<PathBuf> {
    let mut buf = vec![0u16; 4096];
    let filter: Vec<u16> = "Image files (*.img;*.ext4;*.ext2;*.ext3)\0*.img;*.ext4;*.ext2;*.ext3\0All files (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = hwnd;
    ofn.lpstrFile = buf.as_mut_ptr();
    ofn.nMaxFile = buf.len() as u32;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    // SAFETY: fully initialised struct.
    if unsafe { GetOpenFileNameW(&mut ofn) } == 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..end])))
}

// ---- main window ---------------------------------------------------------------------

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    use windows_sys::Win32::System::Ioctl::GUID_DEVINTERFACE_VOLUME;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        RegisterDeviceNotificationW, DBT_DEVICEARRIVAL, DBT_DEVICEREMOVECOMPLETE,
        DEVICE_NOTIFY_WINDOW_HANDLE, DEV_BROADCAST_DEVICEINTERFACE_W,
    };

    if msg == WM_CREATE {
        let app = Box::leak(Box::new(App::new(hwnd)));
        // SAFETY: our app pointer.
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                app as *mut App as isize,
            )
        };
        app.add_tray_icon();
        if !config::config_path().is_some_and(|p| p.exists()) {
            app.balloon(
                "ext4-winfsp tray",
                "Click the ext4-winfsp icon here to mount an ext4 disk partition or \
                 image. Mounts made from the tray are remembered and restored \
                 at logon when \"Start tray at logon\" below is ticked.",
                NIIF_INFO,
            );
            // Create the (empty) config now so the tip shows once, not at
            // every start until the first mount is remembered.
            let empty: Vec<Profile> = Vec::new();
            if let Err(e) = config::save(&empty, &app.settings()) {
                config::log_line(&format!("cannot create mounts.ini: {e}"));
            }
        }
        // Volume arrivals/leaves drive rescans (event-driven autostart).
        let mut filter: DEV_BROADCAST_DEVICEINTERFACE_W = unsafe { std::mem::zeroed() };
        filter.dbcc_size = std::mem::size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32;
        filter.dbcc_devicetype = 5; // DBT_DEVTYP_DEVICEINTERFACE
        filter.dbcc_classguid = GUID_DEVINTERFACE_VOLUME;
        // SAFETY: valid window and filter.
        let notify = unsafe {
            RegisterDeviceNotificationW(
                hwnd as HANDLE,
                &filter as *const _ as *const std::ffi::c_void,
                DEVICE_NOTIFY_WINDOW_HANDLE,
            )
        };
        app.notify_handle = notify as usize;
        app.start_scan();
        return 0;
    }

    let Some(app) = app_of(hwnd) else {
        // SAFETY: default handler.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };

    match msg {
        x if x == app.taskbar_created => {
            // Explorer restarted: our icon is gone; put it back.
            app.add_tray_icon();
            0
        }
        windows_sys::Win32::UI::WindowsAndMessaging::WM_DEVICECHANGE => {
            if wparam == DBT_DEVICEARRIVAL as usize || wparam == DBT_DEVICEREMOVECOMPLETE as usize {
                app.start_scan();
            }
            1
        }
        x if x == WM_TRAYICON => {
            let mouse = lparam as u32;
            if mouse == WM_LBUTTONUP || mouse == WM_RBUTTONUP || mouse == WM_CONTEXTMENU {
                app.show_menu();
            } else if mouse == WM_LBUTTONDBLCLK {
                if let Some(child) = app.children.iter().find(|c| c.state == ChildState::Mounted) {
                    let letter = child.letter;
                    app.dispatch(MenuAction::OpenLetter(letter));
                } else {
                    app.show_menu();
                }
            }
            0
        }
        x if x == WM_SHOW_MENU => {
            app.show_menu();
            0
        }
        x if x == WM_TRUST_DONE => {
            // wparam carries the elevated broker-trust process's exit code.
            app.on_trust_done(wparam as u32);
            0
        }
        x if x == WM_SCAN_DONE => {
            // SAFETY: posted by the scan thread with a boxed (seq, result).
            let (seq, result) = *unsafe {
                Box::from_raw(lparam as *mut (u64, Result<Vec<DetectedVolume>, String>))
            };
            app.on_scan_done(seq, result);
            0
        }
        x if x == WM_CHILD_LINE => {
            // SAFETY: posted by the pipe reader with a boxed String.
            let line = unsafe { Box::from_raw(lparam as *mut String) };
            app.on_child_line(wparam as u32, *line);
            0
        }
        x if x == WM_CHILD_EXIT => {
            app.on_child_exit(wparam as u32);
            0
        }
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as u32;
            if (FIRST_MENU_ID..FIRST_MENU_ID + app.actions.len() as u32).contains(&id) {
                let action = app.actions[(id - FIRST_MENU_ID) as usize].clone();
                app.dispatch(action);
            }
            0
        }
        WM_CLOSE => {
            // SAFETY: valid window.
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            app.cleanup();
            let ptr = app as *mut App;
            // SAFETY: stored at WM_CREATE, never used after this.
            let boxed: Box<App> = unsafe { Box::from_raw(ptr) };
            drop(boxed);
            // SAFETY: standard.
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub fn run() -> i32 {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Threading::CreateMutexW;

    // One tray per session: a second launch asks the first to show its menu.
    let mutex_name = wide("Local\\ext4-winfsp-tray");
    // SAFETY: plain mutex creation.  The handle is intentionally leaked for
    // the life of the process (releasing it would free the name).
    let mutex = unsafe { CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr()) };
    if unsafe { GetLastError() } == 183 {
        // ERROR_ALREADY_EXISTS
        let class_w = wide(CLASS_NAME);
        let title_w = wide(TITLE);
        // SAFETY: plain window lookup.
        let existing = unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW(
                class_w.as_ptr(),
                title_w.as_ptr(),
            )
        };
        if !existing.is_null() {
            // SAFETY: our own class's window.
            unsafe { PostMessageW(existing, WM_SHOW_MENU, 0, 0) };
        }
        return 0;
    }

    let instance = std::ptr::null_mut();
    let mut wc: WNDCLASSW = unsafe { std::mem::zeroed() };
    wc.lpfnWndProc = Some(wnd_proc);
    wc.hInstance = instance;
    wc.hCursor = unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) };
    let class_leaked: &'static [u16] = Box::leak(wide(CLASS_NAME).into_boxed_slice());
    wc.lpszClassName = class_leaked.as_ptr();
    // SAFETY: plain registration.
    if unsafe { RegisterClassW(&wc) } == 0 {
        config::log_line("cannot register the tray window class");
        return 1;
    }
    let title_w = wide(TITLE);
    // SAFETY: plain creation.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_leaked.as_ptr(),
            title_w.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        config::log_line(&format!(
            "cannot create tray window: {}",
            std::io::Error::last_os_error()
        ));
        return 1;
    }
    // A hidden top-level window: never shown.
    // SAFETY: valid window.
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(hwnd, SW_HIDE) };
    let _ = mutex;
    let mut msg: windows_sys::Win32::UI::WindowsAndMessaging::MSG = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: standard message loop.
        let got = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if got <= 0 {
            break;
        }
        // SAFETY: standard.
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    0
}

// ---- self-test (CLI, used by the installer test) -------------------------------------

pub fn selftest() -> i32 {
    use crate::broker::parse_list_reply;
    use crate::mounts::{classify_failure, free_letters, quote_arg, Failure};

    let mut lines: Vec<String> = Vec::new();
    let mut ok = true;
    let check = |name: &str, pass: bool, lines: &mut Vec<String>, ok: &mut bool| {
        lines.push(format!("{} {name}", if pass { "ok" } else { "FAIL" }));
        *ok = *ok && pass;
    };

    let sample = vec![Profile {
        uuid: "01234567-89ab-cdef-0123-456789abcdef".into(),
        label: "data".into(),
        letter: 'G',
        read_only: false,
        autostart: true,
        source: Source::Disk {
            disk: 3,
            partition: 1,
        },
    }];
    check(
        "config round-trip",
        config::parse(&config::serialize(&sample, &config::Settings::default())) == sample,
        &mut lines,
        &mut ok,
    );
    check(
        "broker LIST reply parsing",
        parse_list_reply("OK\nVOL 3 1 1048576 01234567-89ab-cdef-0123-456789abcdef 64617461 1\n")
            .is_ok_and(|v| v.len() == 1 && v[0].label == "data" && v[0].trusted),
        &mut lines,
        &mut ok,
    );
    check(
        "trust-denied classification",
        classify_failure(
            "broker refused: read/write is not enabled for volume \
             01234567-89ab-cdef-0123-456789abcdef; run as administrator",
        ) == Failure::TrustDenied {
            uuid: Some("01234567-89ab-cdef-0123-456789abcdef".into()),
        },
        &mut lines,
        &mut ok,
    );
    check(
        "free letters",
        free_letters(0b101) == ('D'..='Z').collect::<Vec<_>>(),
        &mut lines,
        &mut ok,
    );
    check(
        "argument quoting",
        quote_arg(r"C:\my images\a.img") == "\"C:\\my images\\a.img\"",
        &mut lines,
        &mut ok,
    );
    check(
        "icon parses",
        load_icon(include_bytes!("../ext4-winfsp.ico")) != 0,
        &mut lines,
        &mut ok,
    );

    lines.push(if ok { "OK" } else { "FAIL" }.to_string());
    if let Some(path) = config::data_dir().map(|d| d.join("tray-selftest.txt")) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&path, lines.join("\n"));
    }
    if ok {
        0
    } else {
        1
    }
}

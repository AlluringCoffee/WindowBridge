//! Small platform helpers: machine name, console attach, open a folder, list windows.

use std::path::Path;

/// Same rules as the engine's `device_name()`: the name the other computer sees in `Hello`.
pub fn device_name() -> String {
    if let Ok(n) = std::env::var("WB_DEVICE_NAME")
        && !n.trim().is_empty()
    {
        return n.trim().to_string();
    }
    #[cfg(windows)]
    if let Some(n) = windows_dns_name() {
        return n;
    }
    #[cfg(target_os = "linux")]
    if let Ok(n) = std::fs::read_to_string("/proc/sys/kernel/hostname")
        && !n.trim().is_empty()
    {
        return n.trim().to_string();
    }
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "unknown".into())
}

#[cfg(windows)]
fn windows_dns_name() -> Option<String> {
    use windows::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
    use windows::core::PWSTR;
    let mut len = 0u32;
    // SAFETY: the first call only queries the required length; the second fills our buffer.
    unsafe {
        let _ = GetComputerNameExW(ComputerNameDnsHostname, None, &mut len);
        if len == 0 {
            return None;
        }
        let mut buf = vec![0u16; len as usize];
        GetComputerNameExW(
            ComputerNameDnsHostname,
            Some(PWSTR(buf.as_mut_ptr())),
            &mut len,
        )
        .ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// A windows-subsystem exe has no console: attach to the parent's so `--do`/`--screenshot`
/// output is visible when run from a terminal.
pub fn attach_parent_console() {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::GENERIC_WRITE;
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_WRITE, OPEN_EXISTING,
        };
        use windows::Win32::System::Console::{
            ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE,
            STD_OUTPUT_HANDLE, SetStdHandle,
        };
        use windows::core::w;
        // SAFETY: plain Win32 calls; failure (no parent console) just leaves output unattached.
        unsafe {
            if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
                return;
            }
            for std in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                let cur = GetStdHandle(std).unwrap_or_default();
                if (cur.is_invalid() || cur.0.is_null())
                    && let Ok(h) = CreateFileW(
                        w!("CONOUT$"),
                        GENERIC_WRITE.0,
                        FILE_SHARE_WRITE,
                        None,
                        OPEN_EXISTING,
                        FILE_ATTRIBUTE_NORMAL,
                        None,
                    )
                {
                    let _ = SetStdHandle(std, h);
                }
            }
        }
    }
}

/// Windows: stop this process's own std handles from being inherited by children.
///
/// Rust's `Command` always creates children with `bInheritHandles = TRUE`, so a child inherits
/// every inheritable handle of ours even when its own stdio is redirected elsewhere. When this
/// process was started with stdout/stderr on a pipe (`windowbridge-ui --do start-engine | cat`),
/// the long-lived engine would keep the pipe's write end open and the reader would never see EOF.
/// This UI never hands its own std handles to a child on purpose, so clear the flag for good.
pub fn make_std_handles_uninheritable() {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation};
        use windows::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        // SAFETY: plain Win32 calls on handles the process already owns; failures are ignored.
        unsafe {
            for std in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                if let Ok(h) = GetStdHandle(std)
                    && !h.is_invalid()
                    && !h.0.is_null()
                {
                    let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
                }
            }
        }
    }
}

/// Open a folder in the file manager (best effort).
pub fn open_folder(path: &Path) -> Result<(), String> {
    let _ = std::fs::create_dir_all(path);
    #[cfg(windows)]
    let r = std::process::Command::new("explorer.exe").arg(path).spawn();
    #[cfg(not(windows))]
    let r = std::process::Command::new("xdg-open").arg(path).spawn();
    r.map(|_| ()).map_err(|e| e.to_string())
}

/// Windows: is the installer's inbound firewall rule there? Read-only (`netsh ... show rule`
/// needs no elevation): exit code 0 = present, 1 = "No rules match". `None` = could not ask.
pub fn windows_firewall_rule() -> Option<bool> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:/Windows".into());
        let netsh = std::path::PathBuf::from(root)
            .join("System32")
            .join("netsh.exe");
        let out = std::process::Command::new(netsh)
            .args([
                "advfirewall",
                "firewall",
                "show",
                "rule",
                "name=WindowBridge",
            ])
            .creation_flags(0x0800_0000)
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        match out.status.code() {
            Some(0) => Some(true),
            Some(1) => Some(false),
            _ => None,
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Linux: an active `firewalld` or `ufw` (read-only `systemctl is-active`, no sudo).
pub fn linux_firewall() -> Option<crate::checker::LinuxFw> {
    use crate::checker::LinuxFw;
    #[cfg(not(windows))]
    {
        let active = |unit: &str| {
            std::process::Command::new("systemctl")
                .args(["is-active", unit])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
                .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "active")
        };
        if active("firewalld") {
            return Some(LinuxFw::Firewalld);
        }
        if active("ufw") {
            return Some(LinuxFw::Ufw);
        }
    }
    #[cfg(windows)]
    let _ = LinuxFw::Ufw;
    None
}

/// Windows: run `netsh.exe <params>` elevated (the UAC prompt) and wait. The same call the
/// installer makes. `Err` carries a plain sentence.
pub fn run_netsh_elevated(params: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError};
        use windows::Win32::System::Threading::{
            GetExitCodeProcess, INFINITE, WaitForSingleObject,
        };
        use windows::Win32::UI::Shell::{
            SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
        };
        use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
        use windows::core::{HSTRING, PCWSTR};
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:/Windows".into());
        let netsh = std::path::PathBuf::from(root)
            .join("System32")
            .join("netsh.exe");
        let verb = HSTRING::from("runas");
        let file = HSTRING::from(netsh.as_os_str());
        let params = HSTRING::from(params);
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        // SAFETY: `info` is fully initialised and the string buffers outlive the call.
        unsafe {
            if let Err(e) = ShellExecuteExW(&mut info) {
                return Err(if GetLastError() == ERROR_CANCELLED {
                    "Windows did not get your permission, so nothing was changed.".to_string()
                } else {
                    format!("Windows could not start the permission step: {e}")
                });
            }
            if info.hProcess.is_invalid() {
                return Err("Windows did not report whether it worked.".into());
            }
            let _ = WaitForSingleObject(info.hProcess, 60_000.min(INFINITE - 1));
            let mut code = 0u32;
            let ok = GetExitCodeProcess(info.hProcess, &mut code).is_ok();
            let _ = CloseHandle(info.hProcess);
            if !ok || code == 259 {
                return Err("The permission step did not finish.".into());
            }
            if code != 0 {
                return Err(format!("Windows reported error {code}."));
            }
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = params;
        Err("Only available on Windows.".into())
    }
}

pub fn os_description() -> String {
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

/// A top-level window that can be sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WinEntry {
    pub pid: u32,
    pub title: String,
    pub exe: String,
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn list_windows() -> Vec<WinEntry> {
    Vec::new()
}

#[cfg(target_os = "linux")]
pub fn list_windows() -> Vec<WinEntry> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, MapState};

    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        return Vec::new();
    };
    let root = conn.setup().roots[screen_num].root;
    let atom = |name: &[u8]| -> Option<u32> {
        conn.intern_atom(false, name)
            .ok()?
            .reply()
            .ok()
            .map(|r| r.atom)
    };
    let Some(net_client_list) = atom(b"_NET_CLIENT_LIST") else {
        return Vec::new();
    };
    let net_wm_name = atom(b"_NET_WM_NAME");
    let utf8_string = atom(b"UTF8_STRING");
    let net_wm_pid = atom(b"_NET_WM_PID");
    let net_wm_state = atom(b"_NET_WM_STATE");
    let skip_taskbar = atom(b"_NET_WM_STATE_SKIP_TASKBAR");
    let net_wm_wtype = atom(b"_NET_WM_WINDOW_TYPE");
    let wtype_dock = atom(b"_NET_WM_WINDOW_TYPE_DOCK");
    let wtype_desktop = atom(b"_NET_WM_WINDOW_TYPE_DESKTOP");

    let Ok(list_cookie) =
        conn.get_property(false, root, net_client_list, AtomEnum::WINDOW, 0, 1024)
    else {
        return Vec::new();
    };
    let Ok(list_rep) = list_cookie.reply() else {
        return Vec::new();
    };
    let Some(wins) = list_rep.value32() else {
        return Vec::new();
    };
    let my_pid = std::process::id();
    let mut out = Vec::new();

    for xid in wins {
        let Ok(attr_c) = conn.get_window_attributes(xid) else {
            continue;
        };
        let Ok(attr) = attr_c.reply() else {
            continue;
        };
        if attr.map_state != MapState::VIEWABLE {
            continue;
        }
        if let (Some(st_atom), Some(skip)) = (net_wm_state, skip_taskbar)
            && let Ok(c) = conn.get_property(false, xid, st_atom, AtomEnum::ATOM, 0, 32)
            && let Ok(r) = c.reply()
            && r.value32().is_some_and(|mut it| it.any(|a| a == skip))
        {
            continue;
        }
        if let Some(wt_atom) = net_wm_wtype
            && let Ok(c) = conn.get_property(false, xid, wt_atom, AtomEnum::ATOM, 0, 16)
            && let Ok(r) = c.reply()
            && r.value32()
                .is_some_and(|mut it| it.any(|a| Some(a) == wtype_dock || Some(a) == wtype_desktop))
        {
            continue;
        }
        // Skip our own PiP windows (`io.windowbridge.pip`).
        if let Ok(c) = conn.get_property(false, xid, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
            && let Ok(r) = c.reply()
        {
            let cls = String::from_utf8_lossy(&r.value).to_ascii_lowercase();
            if cls.contains("io.windowbridge.pip") || cls.contains("windowbridge-ui") {
                continue;
            }
        }
        let pid = net_wm_pid
            .and_then(|pa| {
                conn.get_property(false, xid, pa, AtomEnum::CARDINAL, 0, 1)
                    .ok()
            })
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()))
            .unwrap_or(0);
        if pid == 0 || pid == my_pid || out.iter().any(|w: &WinEntry| w.pid == pid) {
            continue;
        }
        let mut title = String::new();
        if let (Some(na), Some(u8a)) = (net_wm_name, utf8_string)
            && let Ok(c) = conn.get_property(false, xid, na, u8a, 0, 512)
            && let Ok(r) = c.reply()
            && !r.value.is_empty()
        {
            title = String::from_utf8_lossy(&r.value).trim().to_owned();
        }
        if title.is_empty()
            && let Ok(c) =
                conn.get_property(false, xid, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 512)
            && let Ok(r) = c.reply()
            && !r.value.is_empty()
        {
            title = String::from_utf8_lossy(&r.value).trim().to_owned();
        }
        if title.is_empty() {
            continue;
        }
        let exe = std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        out.push(WinEntry { pid, title, exe });
    }
    out
}

#[cfg(windows)]
pub fn list_windows() -> Vec<WinEntry> {
    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM};
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetWindow, GetWindowLongW,
        GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
        WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
    };
    use windows::core::{BOOL, PWSTR};

    unsafe extern "system" fn each(hwnd: HWND, lp: LPARAM) -> BOOL {
        // SAFETY: `lp` is the address of the Vec passed to EnumWindows below.
        let out = unsafe { &mut *(lp.0 as *mut Vec<WinEntry>) };
        // SAFETY: plain Win32 queries on a window handle just handed out by EnumWindows.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() {
                return BOOL(1);
            }
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            let app = ex & WS_EX_APPWINDOW.0 != 0;
            if ex & WS_EX_TOOLWINDOW.0 != 0 && !app {
                return BOOL(1);
            }
            if GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.is_invalid()) && !app {
                return BOOL(1);
            }
            let mut cloaked = 0u32;
            if DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                &mut cloaked as *mut u32 as *mut _,
                std::mem::size_of::<u32>() as u32,
            )
            .is_ok()
                && cloaked != 0
            {
                return BOOL(1);
            }
            let n = GetWindowTextLengthW(hwnd);
            if n <= 0 {
                return BOOL(1);
            }
            let mut buf = vec![0u16; n as usize + 1];
            let got = GetWindowTextW(hwnd, &mut buf);
            if got <= 0 {
                return BOOL(1);
            }
            let title = String::from_utf16_lossy(&buf[..got as usize]);
            let mut cls = [0u16; 64];
            let cn = GetClassNameW(hwnd, &mut cls).max(0) as usize;
            let class = String::from_utf16_lossy(&cls[..cn]);
            if matches!(
                class.as_str(),
                "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
            ) {
                return BOOL(1);
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == std::process::id() {
                return BOOL(1);
            }
            if out.iter().any(|w| w.pid == pid) {
                // The engine addresses "the first visible window of this process": one row each.
                return BOOL(1);
            }
            let mut exe = String::new();
            if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                let mut p = vec![0u16; 520];
                let mut len = p.len() as u32;
                if QueryFullProcessImageNameW(
                    h,
                    PROCESS_NAME_WIN32,
                    PWSTR(p.as_mut_ptr()),
                    &mut len,
                )
                .is_ok()
                {
                    let full = String::from_utf16_lossy(&p[..len as usize]);
                    exe = full
                        .rsplit(['\\', '/'])
                        .next()
                        .unwrap_or_default()
                        .to_string();
                }
                let _ = CloseHandle(h);
            }
            out.push(WinEntry { pid, title, exe });
        }
        BOOL(1)
    }

    let mut out: Vec<WinEntry> = Vec::new();
    // SAFETY: the callback only runs during this call and `out` outlives it.
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut out as *mut Vec<WinEntry> as isize));
    }
    out
}

//! Window discovery and geometry.

use std::ffi::c_void;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClientRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    IsWindow, IsWindowVisible,
};
use windows::core::{BOOL, PWSTR};

/// Static facts about a window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub hwnd: u64,
    pub title: String,
    /// File name of the owning executable (e.g. `notepad.exe`); empty if it could not be queried.
    pub exe_name: String,
    pub pid: u32,
    /// Client-area origin inside the capture image: `ClientToScreen(0,0)` minus the origin of
    /// `DWMWA_EXTENDED_FRAME_BOUNDS` (ADR 0004: `(1, 31)` for the GDI fixture).
    pub client_offset: (i32, i32),
    /// Size of the capture image (= extended frame bounds).
    pub frame_size: (u32, u32),
    pub client_size: (u32, u32),
}

pub(crate) fn to_hwnd(h: u64) -> HWND {
    HWND(h as usize as *mut c_void)
}

fn from_hwnd(h: HWND) -> u64 {
    h.0 as usize as u64
}

/// Makes this process per-monitor-v2 DPI aware so geometry is in physical pixels. Idempotent;
/// failure (already set) is ignored.
pub fn set_dpi_aware() {
    // SAFETY: plain process-wide setting call, no pointers.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub(crate) fn title_of(h: HWND) -> String {
    // SAFETY: buffer is sized from GetWindowTextLengthW (+1 for the NUL).
    unsafe {
        let n = GetWindowTextLengthW(h);
        if n <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; n as usize + 1];
        let got = GetWindowTextW(h, &mut buf);
        String::from_utf16_lossy(&buf[..got.max(0) as usize])
    }
}

pub(crate) fn pid_of(h: HWND) -> u32 {
    let mut pid = 0u32;
    // SAFETY: out pointer is a valid local.
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

fn exe_name_of(pid: u32) -> String {
    // SAFETY: the handle is closed on every path; the buffer length is passed in/out.
    unsafe {
        let Ok(ph) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok =
            QueryFullProcessImageNameW(ph, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
                .is_ok();
        let _ = CloseHandle(ph);
        if !ok {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        full.rsplit(['\\', '/']).next().unwrap_or("").to_string()
    }
}

pub(crate) fn frame_bounds(h: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    // SAFETY: attribute size matches `RECT`.
    unsafe {
        DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            std::ptr::from_mut(&mut r).cast::<c_void>(),
            std::mem::size_of::<RECT>() as u32,
        )
        .ok()?;
    }
    Some(r)
}

/// Title, exe, pid and client offset of `hwnd`; `None` if the window no longer exists or has no
/// DWM frame bounds.
pub fn window_info(hwnd: u64) -> Option<WindowInfo> {
    let h = to_hwnd(hwnd);
    // SAFETY: IsWindow accepts any handle value.
    if !unsafe { IsWindow(Some(h)) }.as_bool() {
        return None;
    }
    let fb = frame_bounds(h)?;
    let mut origin = POINT { x: 0, y: 0 };
    let mut client = RECT::default();
    // SAFETY: out pointers are valid locals.
    unsafe {
        let _ = GetClientRect(h, &mut client);
        let _ = ClientToScreen(h, &mut origin);
    }
    let pid = pid_of(h);
    Some(WindowInfo {
        hwnd,
        title: title_of(h),
        exe_name: exe_name_of(pid),
        pid,
        client_offset: (origin.x - fb.left, origin.y - fb.top),
        frame_size: (
            (fb.right - fb.left).max(0) as u32,
            (fb.bottom - fb.top).max(0) as u32,
        ),
        client_size: (client.right.max(0) as u32, client.bottom.max(0) as u32),
    })
}

struct Search {
    pid: Option<u32>,
    needle: Option<String>,
    found: Option<u64>,
}

unsafe extern "system" fn enum_cb(h: HWND, lp: LPARAM) -> BOOL {
    // SAFETY: lp is the `&mut Search` passed by `find_window`, alive for the whole EnumWindows call.
    let s = unsafe { &mut *(lp.0 as *mut Search) };
    // SAFETY: plain query.
    if !unsafe { IsWindowVisible(h) }.as_bool() {
        return true.into();
    }
    if let Some(pid) = s.pid
        && pid_of(h) != pid
    {
        return true.into();
    }
    if let Some(n) = &s.needle
        && !title_of(h).to_lowercase().contains(n)
    {
        return true.into();
    }
    // Skip zero-size windows (hidden helper windows).
    match frame_bounds(h) {
        Some(r) if r.right > r.left && r.bottom > r.top => {}
        _ => return true.into(),
    }
    s.found = Some(from_hwnd(h));
    false.into()
}

/// First visible top-level window matching `pid` and/or `title_substr` (case-insensitive).
/// At least one filter is required (both `None` -> `None`).
pub fn find_window(pid: Option<u32>, title_substr: Option<&str>) -> Option<u64> {
    if pid.is_none() && title_substr.is_none() {
        return None;
    }
    let mut s = Search {
        pid,
        needle: title_substr.map(str::to_lowercase),
        found: None,
    };
    // SAFETY: the callback only dereferences `lp` while EnumWindows runs; `s` outlives it.
    // EnumWindows returns an error when the callback stops enumeration early; that is expected.
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(std::ptr::from_mut(&mut s) as isize));
    }
    s.found
}

/// This machine's DNS host name (case kept), or `None` on failure.
pub fn computer_dns_name() -> Option<String> {
    let mut len = 0u32;
    // SAFETY: first call queries the required length (expected to fail with ERROR_MORE_DATA).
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

//! Parking and restoring windows (`01 §4`, `03 §2-§3`, ADR 0001).
//!
//! The caller writes the journal entry (built from [`snapshot`]) **before** calling [`park`] and
//! deletes it only after [`restore`] returned `Ok`. Nothing here panics on OS failures.
//!
//! Coordinates are physical pixels only if the process is per-monitor DPI aware
//! ([`crate::set_dpi_aware`]).
//!
//! Known limit: a window whose owner thread is hung can block `SetWindowPos` (it sends
//! `WM_WINDOWPOSCHANGING` synchronously); restore does not use `SWP_ASYNCWINDOWPOS` because it
//! must verify the result.

use crate::geom;
use crate::window::{frame_bounds, pid_of, title_of, to_hwnd};
use std::fmt;
use std::time::{Duration, Instant};
use wb_core::journal::{self, Layered, Placement, ScreenRect};
use windows::Win32::Foundation::{
    COLORREF, CloseHandle, FILETIME, HWND, LPARAM, POINT, RECT, SetLastError, WIN32_ERROR,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::{ITaskbarList, TaskbarList};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, FLASHW_CAPTION, FLASHW_TRAY, FLASHWINFO, FlashWindowEx, GW_OWNER,
    GWL_EXSTYLE, GetClassNameW, GetClientRect, GetLayeredWindowAttributes, GetSystemMetrics,
    GetWindow, GetWindowLongPtrW, GetWindowPlacement, GetWindowRect, HWND_BOTTOM, HWND_NOTOPMOST,
    HWND_TOP, HWND_TOPMOST, IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
    LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, LWA_COLORKEY, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOWMAXIMIZED, SW_SHOWMINIMIZED,
    SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SW_SHOWNORMAL, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetForegroundWindow,
    SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPlacement, SetWindowPos, ShowWindow,
    WINDOWPLACEMENT, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT,
};
use windows::core::BOOL;

pub use wb_core::journal::{ParkStrategy, WinEntry};
pub use wb_proto::Edge;

// ---------------------------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------------------------

/// A failed OS call (never a panic).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParkError {
    /// The handle is not (or no longer) a window.
    NotAWindow,
    /// An OS call failed: operation name and `HRESULT`/Win32 code.
    Os { op: &'static str, code: u32 },
    /// The window cannot be parked with this strategy without losing state we could not restore
    /// (nothing was changed).
    Unsupported(&'static str),
}

impl fmt::Display for ParkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParkError::NotAWindow => write!(f, "not a window"),
            ParkError::Os { op, code } => write!(f, "{op} failed: {code:#010x}"),
            ParkError::Unsupported(why) => write!(f, "unsupported: {why}"),
        }
    }
}
impl std::error::Error for ParkError {}

fn os(op: &'static str, e: &windows::core::Error) -> ParkError {
    ParkError::Os {
        op,
        code: e.code().0 as u32,
    }
}

/// Result of [`park`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParkOutcome {
    /// `ITaskbarList::DeleteTab` succeeded.
    pub taskbar_tab_deleted: bool,
}

/// Why an entry no longer designates the window it was written for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoneReason {
    /// `IsWindow` is false.
    NoSuchWindow,
    /// The HWND value now belongs to another process.
    PidMismatch { found: u32 },
    /// Same pid, different process instance (pid reuse).
    StartTimeMismatch { found: u64 },
    /// The owning process could not be opened/queried (exited, or not ours to touch).
    ProcessUnavailable,
    /// Same process, different window class (HWND reuse inside a process).
    ClassMismatch { found: String },
}

impl fmt::Display for GoneReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GoneReason::NoSuchWindow => write!(f, "window no longer exists"),
            GoneReason::PidMismatch { found } => write!(f, "hwnd now belongs to pid {found}"),
            GoneReason::StartTimeMismatch { found } => write!(f, "pid reused (start time {found})"),
            GoneReason::ProcessUnavailable => write!(f, "owning process unavailable"),
            GoneReason::ClassMismatch { found } => write!(f, "hwnd now has class {found:?}"),
        }
    }
}

/// Outcome of [`check_identity`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Identity {
    Match,
    /// The original window is gone: delete the entry, log it, **never touch the window now behind
    /// the HWND**.
    Gone(GoneReason),
}

/// Where [`restore`] puts the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreMode {
    /// User return: original placement (incl. maximised/minimised) if its normal rect overlaps
    /// the monitors' work areas by >= 50 %, else centre.
    Original,
    /// Failure: centre of the primary monitor's work area (un-maximised, shrunk to 90 % if larger).
    Centre,
}

/// What [`restore`] did and measured.
#[derive(Debug, Clone, PartialEq)]
pub struct RestoreReport {
    /// The placement actually used (`Original` degrades to `Centre`).
    pub mode_used: RestoreMode,
    /// Requested rect for a normal-state window (equals `final_rect` when verified).
    pub target: ScreenRect,
    pub final_rect: ScreenRect,
    pub visible: bool,
    /// Rect within +-2 px of `target` (or centre within +-2 px), or still maximised/minimised
    /// when the journal says so.
    pub rect_ok: bool,
    pub ex_style_ok: bool,
    pub layered_ok: bool,
    pub taskbar_tab_added: bool,
    /// `SetForegroundWindow` succeeded (only attempted when `activate`).
    pub activated: bool,
    /// The taskbar button was flashed instead of activating.
    pub flashed: bool,
    pub elapsed: Duration,
    /// Non-fatal OS failures met on the way.
    pub warnings: Vec<String>,
}

/// Failure of [`restore`].
#[derive(Debug, Clone, PartialEq)]
pub enum RestoreError {
    /// Identity check failed; nothing was touched.
    Gone(GoneReason),
    /// Restore ran but verification failed: keep the journal entry.
    Unverified(RestoreReport),
    Os(ParkError),
}

impl fmt::Display for RestoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RestoreError::Gone(r) => write!(f, "gone: {r}"),
            RestoreError::Unverified(r) => write!(f, "restore not verified: {r:?}"),
            RestoreError::Os(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for RestoreError {}

// ---------------------------------------------------------------------------------------------
// Low-level readers
// ---------------------------------------------------------------------------------------------

fn ex_style(h: HWND) -> u32 {
    // SAFETY: plain query on a handle value.
    unsafe { GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 }
}

fn is_window(h: HWND) -> bool {
    // SAFETY: IsWindow accepts any handle value.
    unsafe { IsWindow(Some(h)) }.as_bool()
}

fn layered_of(h: HWND) -> Option<Layered> {
    let mut key = COLORREF(0);
    let mut alpha = 0u8;
    let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
    // SAFETY: out pointers are valid locals.
    unsafe { GetLayeredWindowAttributes(h, Some(&mut key), Some(&mut alpha), Some(&mut flags)) }
        .ok()?;
    Some(Layered {
        alpha,
        color_key: (flags.0 & LWA_COLORKEY.0 != 0).then_some(key.0),
        flags: flags.0,
    })
}

fn win_rect(h: HWND) -> Option<ScreenRect> {
    let mut r = RECT::default();
    // SAFETY: out pointer is a valid local.
    unsafe { GetWindowRect(h, &mut r) }.ok()?;
    Some(ScreenRect::from_ltrb([r.left, r.top, r.right, r.bottom]))
}

/// `(client origin offset inside the window rect, client size)`.
fn client_geometry(h: HWND, rect: ScreenRect) -> ((i32, i32), (i32, i32)) {
    let mut origin = POINT { x: 0, y: 0 };
    let mut client = RECT::default();
    // SAFETY: out pointers are valid locals.
    unsafe {
        let _ = GetClientRect(h, &mut client);
        let _ = ClientToScreen(h, &mut origin);
    }
    (
        (origin.x - rect.x, origin.y - rect.y),
        (client.right, client.bottom),
    )
}

fn class_of(h: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: buffer slice is valid for the call.
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// `(start FILETIME, full image path)` of a process, `None` if it cannot be queried.
fn process_info(pid: u32) -> Option<(u64, String)> {
    // SAFETY: the handle is closed on every path; buffers outlive the calls.
    unsafe {
        let ph = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut c, mut e, mut k, mut u) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let times = GetProcessTimes(ph, &mut c, &mut e, &mut k, &mut u);
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let name = QueryFullProcessImageNameW(
            ph,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(ph);
        times.ok()?;
        let start = (u64::from(c.dwHighDateTime) << 32) | u64::from(c.dwLowDateTime);
        let exe = if name.is_ok() {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        };
        Some((start, exe))
    }
}

fn had_taskbar_button(h: HWND) -> bool {
    let ex = ex_style(h);
    // SAFETY: plain queries.
    unsafe {
        let owner = GetWindow(h, GW_OWNER).unwrap_or_default();
        IsWindowVisible(h).as_bool()
            && ex & WS_EX_TOOLWINDOW.0 == 0
            && (owner.0.is_null() || ex & WS_EX_APPWINDOW.0 != 0)
    }
}

// ---------------------------------------------------------------------------------------------
// COM / taskbar
// ---------------------------------------------------------------------------------------------

struct ComGuard(bool);
impl ComGuard {
    fn init() -> Self {
        // SAFETY: balanced by `CoUninitialize` in Drop when this thread's init succeeded
        // (S_OK or S_FALSE); a failed init (e.g. RPC_E_CHANGED_MODE) needs no balance and COM
        // is still usable on the thread in its existing mode.
        ComGuard(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok())
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: matches the successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
}
thread_local! { static COM: ComGuard = ComGuard::init(); }

fn taskbar(add: bool, h: HWND) -> Result<(), ParkError> {
    COM.with(|_| ()); // initialise COM on the calling thread (once per thread)
    // SAFETY: COM initialised above; interface calls on a fresh local object.
    unsafe {
        let tl: ITaskbarList = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| os("CoCreateInstance(TaskbarList)", &e))?;
        tl.HrInit().map_err(|e| os("ITaskbarList::HrInit", &e))?;
        if add {
            tl.AddTab(h).map_err(|e| os("ITaskbarList::AddTab", &e))
        } else {
            tl.DeleteTab(h)
                .map_err(|e| os("ITaskbarList::DeleteTab", &e))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Monitors
// ---------------------------------------------------------------------------------------------

fn rect_of(r: RECT) -> ScreenRect {
    ScreenRect::from_ltrb([r.left, r.top, r.right, r.bottom])
}

/// Work area (`rcWork`) of the primary monitor.
pub fn primary_work_area() -> Result<ScreenRect, ParkError> {
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `mi.cbSize` is set; out pointer is a valid local.
    unsafe {
        let m = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        if !GetMonitorInfoW(m, &mut mi).as_bool() {
            return Err(ParkError::Os {
                op: "GetMonitorInfoW",
                code: 0,
            });
        }
    }
    Ok(rect_of(mi.rcWork))
}

/// One Win32 display monitor's full geometry, taskbar-excluded work area, and effective DPI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorInfo {
    pub geometry: ScreenRect,
    pub work_area: ScreenRect,
    pub dpi: u32,
}

unsafe extern "system" fn monitor_info_cb(m: HMONITOR, _: HDC, _: *mut RECT, lp: LPARAM) -> BOOL {
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    // SAFETY: `lp` is `&mut Vec<MonitorInfo>` passed by `monitors`, alive during the call.
    let v = unsafe { &mut *(lp.0 as *mut Vec<MonitorInfo>) };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `cbSize` set, valid out pointer.
    if unsafe { GetMonitorInfoW(m, &mut mi) }.as_bool() {
        let (mut dx, mut dy) = (96u32, 96u32);
        // SAFETY: valid monitor handle and local out pointers.
        let _ = unsafe { GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) };
        v.push(MonitorInfo {
            geometry: rect_of(mi.rcMonitor),
            work_area: rect_of(mi.rcWork),
            dpi: dx.max(48),
        });
    }
    true.into()
}

/// Geometry, work area and effective DPI of every active display monitor.
pub fn monitors() -> Vec<MonitorInfo> {
    let mut v: Vec<MonitorInfo> = Vec::new();
    // SAFETY: callback only uses `lp` during this synchronous call while `v` is alive.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(monitor_info_cb),
            LPARAM(std::ptr::from_mut(&mut v) as isize),
        );
    }
    v
}

/// Outer window rectangle of `hwnd` in physical screen coordinates (`None` if invalid).
pub fn window_rect(hwnd: u64) -> Option<ScreenRect> {
    let h = to_hwnd(hwnd);
    if !is_window(h) {
        return None;
    }
    win_rect(h)
}

/// Whether `hwnd` currently refers to a live window.
pub fn is_valid_window(hwnd: u64) -> bool {
    is_window(to_hwnd(hwnd))
}

/// Place `hwnd` at `(x, y, w, h)` in physical pixels and pin it `HWND_TOPMOST` without activating
/// it (`SWP_NOACTIVATE | SWP_NOOWNERZORDER`). Used by the Phase 4 Windows PiP host.
pub fn place_topmost_noactivate(hwnd: u64, x: i32, y: i32, w: i32, h: i32) -> bool {
    let h_wnd = to_hwnd(hwnd);
    if !is_window(h_wnd) {
        return false;
    }
    // SAFETY: valid window handle checked above; flags do not steal focus.
    unsafe {
        SetWindowPos(
            h_wnd,
            Some(HWND_TOPMOST),
            x,
            y,
            w.max(1),
            h.max(1),
            SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
        )
        .is_ok()
    }
}

/// Hand foreground focus back to `hwnd` if it is still a live window.
pub fn activate_window(hwnd: u64) -> bool {
    let h = to_hwnd(hwnd);
    if !is_window(h) {
        return false;
    }
    // SAFETY: plain Win32 call on a validated handle.
    unsafe { SetForegroundWindow(h).as_bool() }
}

unsafe extern "system" fn monitor_cb(m: HMONITOR, _: HDC, _: *mut RECT, lp: LPARAM) -> BOOL {
    // SAFETY: lp is the `&mut Vec<ScreenRect>` passed by `work_areas`, alive during the call.
    let v = unsafe { &mut *(lp.0 as *mut Vec<ScreenRect>) };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: cbSize set, valid out pointer.
    if unsafe { GetMonitorInfoW(m, &mut mi) }.as_bool() {
        v.push(rect_of(mi.rcWork));
    }
    true.into()
}

/// Work areas of all monitors.
pub fn work_areas() -> Vec<ScreenRect> {
    let mut v: Vec<ScreenRect> = Vec::new();
    // SAFETY: the callback only uses `lp` during this call, while `v` is alive.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(monitor_cb),
            LPARAM(std::ptr::from_mut(&mut v) as isize),
        );
    }
    v
}

/// Bounding rectangle of all monitors (virtual screen).
pub fn virtual_screen() -> ScreenRect {
    // SAFETY: plain metrics queries.
    unsafe {
        ScreenRect::new(
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

// ---------------------------------------------------------------------------------------------
// snapshot / identity
// ---------------------------------------------------------------------------------------------

/// Everything the journal needs about `hwnd` (pre-park values). `taskbar_tab_deleted` is set to
/// "the window currently has a taskbar button" (heuristic), i.e. what [`park`] will remove and
/// [`restore`] will put back.
pub fn snapshot(hwnd: u64) -> Result<WinEntry, ParkError> {
    let h = to_hwnd(hwnd);
    if !is_window(h) {
        return Err(ParkError::NotAWindow);
    }
    let pid = pid_of(h);
    let (start, exe) = process_info(pid).ok_or(ParkError::Os {
        op: "process_info",
        code: 0,
    })?;
    let rect = win_rect(h).ok_or(ParkError::Os {
        op: "GetWindowRect",
        code: 0,
    })?;
    let mut wp = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: length set, valid out pointer.
    unsafe { GetWindowPlacement(h, &mut wp) }.map_err(|e| os("GetWindowPlacement", &e))?;
    let n = wp.rcNormalPosition;
    Ok(WinEntry {
        hwnd,
        pid,
        process_start_filetime: start,
        exe,
        class: class_of(h),
        title_at_park: title_of(h),
        placement: Placement {
            show_cmd: wp.showCmd,
            normal_rect: [n.left, n.top, n.right, n.bottom],
        },
        rect: [rect.x, rect.y, rect.w, rect.h],
        ex_style: ex_style(h),
        layered: layered_of(h),
        taskbar_tab_deleted: had_taskbar_button(h),
    })
}

/// `03 §2` identity check: `IsWindow` and owning pid and process start time and class.
pub fn check_identity(e: &WinEntry) -> Identity {
    let h = to_hwnd(e.hwnd);
    if !is_window(h) {
        return Identity::Gone(GoneReason::NoSuchWindow);
    }
    let pid = pid_of(h);
    if pid != e.pid {
        return Identity::Gone(GoneReason::PidMismatch { found: pid });
    }
    let Some((start, _)) = process_info(pid) else {
        return Identity::Gone(GoneReason::ProcessUnavailable);
    };
    if start != e.process_start_filetime {
        return Identity::Gone(GoneReason::StartTimeMismatch { found: start });
    }
    let class = class_of(h);
    if class != e.class {
        return Identity::Gone(GoneReason::ClassMismatch { found: class });
    }
    Identity::Match
}

// ---------------------------------------------------------------------------------------------
// park / verify
// ---------------------------------------------------------------------------------------------

fn set_ex_style(h: HWND, v: u32) -> Result<(), ParkError> {
    // SAFETY: plain call; SetWindowLongPtr returns 0 both for failure and for a previous value
    // of 0, hence the SetLastError(0) / GetLastError dance.
    unsafe {
        SetLastError(WIN32_ERROR(0));
        let prev = SetWindowLongPtrW(h, GWL_EXSTYLE, v as isize);
        let err = windows::Win32::Foundation::GetLastError().0;
        if prev == 0 && err != 0 {
            return Err(ParkError::Os {
                op: "SetWindowLongPtrW(GWL_EXSTYLE)",
                code: err,
            });
        }
    }
    Ok(())
}

fn move_to(
    h: HWND,
    after: Option<HWND>,
    x: i32,
    y: i32,
    extra: windows::Win32::UI::WindowsAndMessaging::SET_WINDOW_POS_FLAGS,
) -> Result<(), ParkError> {
    // SAFETY: plain call.
    unsafe { SetWindowPos(h, after, x, y, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE | extra) }
        .map_err(|e| os("SetWindowPos", &e))
}

/// Hides `hwnd` per `strategy`. The journal entry must already be durable.
///
/// * `AlphaGhost`: `WS_EX_LAYERED | WS_EX_TRANSPARENT`, alpha 1 (refuses, changing nothing, if the
///   window is layered via `UpdateLayeredWindow` since that state cannot be read back/restored).
/// * `EdgeSliver`: one client column at the screen edge opposite `kvm_edge`, `HWND_BOTTOM`.
/// * `Offscreen`: fully outside the virtual screen.
///
/// All strategies then `DeleteTab`. On a failure after a mutation the caller restores from the
/// journal as for any other failure.
pub fn park(hwnd: u64, strategy: ParkStrategy, kvm_edge: Edge) -> Result<ParkOutcome, ParkError> {
    let h = to_hwnd(hwnd);
    if !is_window(h) {
        return Err(ParkError::NotAWindow);
    }
    let rect = win_rect(h).ok_or(ParkError::Os {
        op: "GetWindowRect",
        code: 0,
    })?;
    match strategy {
        ParkStrategy::AlphaGhost => {
            let ex0 = ex_style(h);
            if ex0 & WS_EX_LAYERED.0 != 0 && layered_of(h).is_none() {
                return Err(ParkError::Unsupported(
                    "window uses UpdateLayeredWindow; layered state not restorable",
                ));
            }
            set_ex_style(h, ex0 | WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0)?;
            // SAFETY: plain call.
            if let Err(e) = unsafe { SetLayeredWindowAttributes(h, COLORREF(0), 1, LWA_ALPHA) } {
                let _ = set_ex_style(h, ex0); // best-effort undo of the style change
                return Err(os("SetLayeredWindowAttributes", &e));
            }
            // Bottom of the z-order: when the user closes/minimises the window above it, the OS
            // hands focus to the next window in z-order, which must not be the invisible ghost
            // (M4: the foreground hook would then end the teleport as a "user return").
            move_to(h, Some(HWND_BOTTOM), 0, 0, SWP_NOMOVE)?;
        }
        ParkStrategy::EdgeSliver => {
            let (off, size) = client_geometry(h, rect);
            let (x, y) = geom::sliver_pos(virtual_screen(), rect, off, size, kvm_edge);
            move_to(
                h,
                Some(HWND_BOTTOM),
                x,
                y,
                windows::Win32::UI::WindowsAndMessaging::SET_WINDOW_POS_FLAGS(0),
            )?;
        }
        ParkStrategy::Offscreen => {
            let (x, y) = geom::offscreen_pos(virtual_screen(), rect, kvm_edge);
            move_to(h, None, x, y, SWP_NOZORDER)?;
        }
    }
    let taskbar_tab_deleted = taskbar(false, h).is_ok();
    Ok(ParkOutcome {
        taskbar_tab_deleted,
    })
}

/// AlphaGhost windows currently in a wheel hit-test burst (`ghost_hit_test_begin`).
fn bursts() -> std::sync::MutexGuard<'static, std::collections::HashSet<u64>> {
    static B: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u64>>> =
        std::sync::OnceLock::new();
    B.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Is `(x, y)` (screen px) inside the virtual screen?
pub fn point_on_virtual_screen(x: i32, y: i32) -> bool {
    let v = virtual_screen();
    x >= v.x && y >= v.y && x < v.right() && y < v.bottom()
}

/// Is `hwnd` in a hit-test burst right now?
pub fn ghost_hit_test_active(hwnd: u64) -> bool {
    bursts().contains(&hwnd)
}

/// Makes an AlphaGhost-parked window hit-testable for a wheel burst: clears `WS_EX_TRANSPARENT`
/// (keeps `WS_EX_LAYERED`, alpha 1) and raises it above every window without activating it, so
/// `WindowFromPoint` at a point over it returns it. Chromium/Electron drop a wheel whose point does
/// not resolve to their own window. Must be undone with [`ghost_hit_test_end`]; the Z-order change
/// is in effect when this returns. Refuses (changing nothing) for a hung target thread: the style
/// change would block the caller. Idempotent.
pub fn ghost_hit_test_begin(hwnd: u64) -> Result<(), ParkError> {
    let h = to_hwnd(hwnd);
    if !is_window(h) {
        return Err(ParkError::NotAWindow);
    }
    if bursts().contains(&hwnd) {
        return Ok(());
    }
    // SAFETY: plain query.
    if unsafe { IsHungAppWindow(h) }.as_bool() {
        return Err(ParkError::Unsupported("target thread is hung"));
    }
    let ex = ex_style(h);
    set_ex_style(h, ex & !WS_EX_TRANSPARENT.0)?;
    if let Err(e) = move_to(h, Some(HWND_TOPMOST), 0, 0, SWP_NOMOVE | SWP_NOOWNERZORDER) {
        let _ = set_ex_style(h, ex);
        return Err(e);
    }
    // Chromium hides its renderer (and its `Chrome_RenderWidgetHostHWND`) while its native
    // window-occlusion tracker finds the window covered, and re-evaluates only on events a plain
    // Z-order change does not produce: a covered ghost stays "occluded" and drops the wheel
    // (measured 0/10 and 0/20; show/hide and a 1 px nudge did not help either). A minimise/restore
    // without activation does (10/10). Only when the render child is hidden, never for a
    // maximised window (restoring would not return to the maximised state reliably).
    // SAFETY: plain queries/calls.
    unsafe {
        if render_child_hidden(h) && !IsZoomed(h).as_bool() && !IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_SHOWMINNOACTIVE);
            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
            let _ = move_to(h, Some(HWND_TOPMOST), 0, 0, SWP_NOMOVE | SWP_NOOWNERZORDER);
            let _ = taskbar(false, h); // the shell re-adds the button on restore
        }
    }
    bursts().insert(hwnd);
    Ok(())
}

/// Is the window a Chromium one whose render child exists but is not visible (occluded)?
fn render_child_hidden(h: HWND) -> bool {
    struct St {
        any: bool,
        visible: bool,
    }
    unsafe extern "system" fn cb(c: HWND, lp: LPARAM) -> BOOL {
        // SAFETY: lp is the &mut St passed below.
        let st = unsafe { &mut *(lp.0 as *mut St) };
        if class_of(c) == "Chrome_RenderWidgetHostHWND" {
            st.any = true;
            // SAFETY: plain query.
            st.visible |= unsafe { IsWindowVisible(c) }.as_bool();
        }
        BOOL(1)
    }
    let mut st = St {
        any: false,
        visible: false,
    };
    // SAFETY: the callback only runs during the call and st outlives it.
    unsafe {
        let _ = EnumChildWindows(
            Some(h),
            Some(cb),
            LPARAM(std::ptr::from_mut(&mut st) as isize),
        );
    }
    st.any && !st.visible
}

/// Ends a hit-test burst: `WS_EX_TRANSPARENT` back, not topmost, back at the bottom of the
/// Z-order. No-op when no burst is active for `hwnd`.
pub fn ghost_hit_test_end(hwnd: u64) -> Result<(), ParkError> {
    if !bursts().remove(&hwnd) {
        return Ok(());
    }
    let h = to_hwnd(hwnd);
    if !is_window(h) {
        return Ok(());
    }
    let ex = ex_style(h);
    let r1 = set_ex_style(h, ex | WS_EX_TRANSPARENT.0);
    let r2 = move_to(
        h,
        Some(HWND_NOTOPMOST),
        0,
        0,
        SWP_NOMOVE | SWP_NOOWNERZORDER,
    );
    let r3 = move_to(h, Some(HWND_BOTTOM), 0, 0, SWP_NOMOVE | SWP_NOOWNERZORDER);
    r1.and(r2).and(r3)
}

/// Is the window really parked? `AlphaGhost`: layered + transparent bits set and read-back alpha 1.
/// `EdgeSliver`: a client column is on screen but the window is not fully on screen.
/// `Offscreen`: no overlap with the virtual screen.
pub fn verify_parked(hwnd: u64, strategy: ParkStrategy) -> bool {
    let h = to_hwnd(hwnd);
    if !is_window(h) {
        return false;
    }
    let Some(rect) = win_rect(h) else {
        return false;
    };
    let virt = virtual_screen();
    match strategy {
        ParkStrategy::AlphaGhost => {
            let ex = ex_style(h);
            // A wheel hit-test burst deliberately clears WS_EX_TRANSPARENT for ~150 ms.
            ex & WS_EX_LAYERED.0 != 0
                && (ex & WS_EX_TRANSPARENT.0 != 0 || bursts().contains(&hwnd))
                && layered_of(h).is_some_and(|l| l.alpha == 1 && l.flags & LWA_ALPHA.0 != 0)
        }
        ParkStrategy::EdgeSliver => {
            let (off, size) = client_geometry(h, rect);
            geom::sliver_visible(virt, rect, off, size) && rect.overlap_area(&virt) < rect.area()
        }
        ParkStrategy::Offscreen => rect.overlap_area(&virt) == 0,
    }
}

/// After `WM_DISPLAYCHANGE` / `WM_DPICHANGED`: does this parked window need [`park`] called again
/// (or, if that fails, a recover)? Always `false` for `AlphaGhost`.
pub fn needs_repark(hwnd: u64, strategy: ParkStrategy, kvm_edge: Edge) -> bool {
    let h = to_hwnd(hwnd);
    let Some(rect) = win_rect(h) else {
        return false;
    };
    let (off, size) = client_geometry(h, rect);
    geom::needs_reposition(strategy, virtual_screen(), rect, off, size, kvm_edge)
}

// ---------------------------------------------------------------------------------------------
// restore
// ---------------------------------------------------------------------------------------------

const TOL: i32 = 2;

fn near(a: ScreenRect, b: ScreenRect) -> bool {
    (a.x - b.x).abs() <= TOL
        && (a.y - b.y).abs() <= TOL
        && (a.right() - b.right()).abs() <= TOL
        && (a.bottom() - b.bottom()).abs() <= TOL
}

fn centres_near(a: ScreenRect, b: ScreenRect) -> bool {
    ((a.x * 2 + a.w) - (b.x * 2 + b.w)).abs() <= 2 * TOL
        && ((a.y * 2 + a.h) - (b.y * 2 + b.h)).abs() <= 2 * TOL
}

fn place(h: HWND, show_cmd: u32, normal: ScreenRect) -> Result<(), ParkError> {
    let wp = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        flags: Default::default(),
        showCmd: show_cmd,
        ptMinPosition: POINT { x: -1, y: -1 },
        ptMaxPosition: POINT { x: -1, y: -1 },
        rcNormalPosition: RECT {
            left: normal.x,
            top: normal.y,
            right: normal.right(),
            bottom: normal.bottom(),
        },
    };
    // SAFETY: length set, pointer to a local.
    unsafe { SetWindowPlacement(h, &wp) }.map_err(|e| os("SetWindowPlacement", &e))
}

fn set_rect(h: HWND, r: ScreenRect, activate: bool) -> Result<(), ParkError> {
    let mut flags = SWP_SHOWWINDOW | SWP_FRAMECHANGED;
    if !activate {
        flags |= SWP_NOACTIVATE;
    }
    // SAFETY: plain call.
    unsafe { SetWindowPos(h, Some(HWND_TOP), r.x, r.y, r.w, r.h, flags) }
        .map_err(|e| os("SetWindowPos", &e))
}

/// Restores a window from its journal entry (exact sequence of `03 §3`):
///
/// 1. identity check (`Err(Gone)` and **nothing touched** on mismatch);
/// 2. `ex_style` and layered attributes exactly as journaled;
/// 3. `AddTab` if the entry says the tab was deleted;
/// 4. geometry per `mode` (see [`RestoreMode`]); `Centre` of a maximised/minimised window
///    un-maximises it to its normal size (resolution of a spec gap);
/// 5. verify rect (+-2 px, polled up to 500 ms for apps that lay out asynchronously) and
///    `IsWindowVisible`;
/// 6. `activate`: `SetForegroundWindow`, flashing the taskbar button if the system refuses;
///    `!activate`: flash only. Nothing steals focus when `activate == false`.
///
/// Idempotent. `Ok` means verified: the caller may now delete the journal entry. `Err(Unverified)`
/// means keep it. A restore of an already-restored window just re-applies the same state.
pub fn restore(
    entry: &WinEntry,
    mode: RestoreMode,
    activate: bool,
) -> Result<RestoreReport, RestoreError> {
    let t0 = Instant::now();
    if let Identity::Gone(r) = check_identity(entry) {
        return Err(RestoreError::Gone(r));
    }
    let h = to_hwnd(entry.hwnd);
    let mut warnings: Vec<String> = Vec::new();
    let mut note = |what: &str, r: Result<(), ParkError>| {
        if let Err(e) = r {
            warnings.push(format!("{what}: {e}"));
        }
    };

    // 2. ex style + layered attributes
    if ex_style(h) != entry.ex_style {
        note("restore ex_style", set_ex_style(h, entry.ex_style));
    }
    // A crash in the middle of a wheel hit-test burst leaves the ghost topmost.
    if entry.ex_style & WS_EX_TOPMOST.0 == 0 && ex_style(h) & WS_EX_TOPMOST.0 != 0 {
        note(
            "restore not-topmost",
            move_to(h, Some(HWND_NOTOPMOST), 0, 0, SWP_NOMOVE),
        );
    }
    if let Some(l) = &entry.layered
        && layered_of(h).as_ref() != Some(l)
    {
        // SAFETY: plain call.
        let r = unsafe {
            SetLayeredWindowAttributes(
                h,
                COLORREF(l.color_key.unwrap_or(0)),
                l.alpha,
                LAYERED_WINDOW_ATTRIBUTES_FLAGS(l.flags),
            )
        };
        note(
            "restore layered attributes",
            r.map_err(|e| os("SetLayeredWindowAttributes", &e)),
        );
    }

    // 3. taskbar button
    let mut taskbar_tab_added = false;
    if entry.taskbar_tab_deleted {
        let r = taskbar(true, h);
        taskbar_tab_added = r.is_ok();
        note("AddTab", r);
    }

    // 4. geometry
    let normal = ScreenRect::from_ltrb(entry.placement.normal_rect);
    let show_cmd = entry.placement.show_cmd;
    let is_normal = show_cmd == SW_SHOWNORMAL.0 as u32;
    let mut mode_used = mode;
    if mode == RestoreMode::Original && journal::overlap_fraction_multi(normal, &work_areas()) < 0.5
    {
        mode_used = RestoreMode::Centre;
    }
    // SAFETY: plain queries.
    let (zoomed, iconic) = unsafe { (IsZoomed(h).as_bool(), IsIconic(h).as_bool()) };
    let quiet_show = if activate {
        SW_SHOWNORMAL.0 as u32
    } else {
        SW_SHOWNOACTIVATE.0 as u32
    };
    let target;
    match mode_used {
        RestoreMode::Original => {
            target = normal;
            if is_normal && !zoomed && !iconic {
                note("SetWindowPos", set_rect(h, normal, activate));
            } else {
                // Maximised / minimised journal, or the window changed state meanwhile.
                let cmd = if is_normal { quiet_show } else { show_cmd };
                if zoomed && show_cmd == SW_SHOWMAXIMIZED.0 as u32 {
                    // Already maximised but possibly moved while parked (EdgeSliver/Offscreen
                    // keep WS_MAXIMIZE): un-maximise first so the re-maximise lands on the
                    // monitor of the journaled normal rect.
                    note(
                        "SetWindowPlacement (unmaximise)",
                        place(h, quiet_show, normal),
                    );
                }
                note("SetWindowPlacement", place(h, cmd, normal));
                // SetWindowPlacement keeps the z-order: lift an AlphaGhost (parked at HWND_BOTTOM)
                // back to the top, as `set_rect` does on the other paths.
                // A crash mid wheel-burst leaves the ghost topmost: clear that first.
                note(
                    "SetWindowPos (HWND_NOTOPMOST)",
                    move_to(h, Some(HWND_NOTOPMOST), 0, 0, SWP_NOMOVE),
                );
                note(
                    "SetWindowPos (HWND_TOP)",
                    move_to(h, Some(HWND_TOP), 0, 0, SWP_NOMOVE),
                );
            }
        }
        RestoreMode::Centre => {
            let (w, hh) = if is_normal {
                (entry.rect[2], entry.rect[3])
            } else {
                (normal.w, normal.h)
            };
            match primary_work_area() {
                Ok(wa) => {
                    target = journal::centre_rect(wa, w, hh);
                    if !is_normal || zoomed || iconic {
                        note("SetWindowPlacement", place(h, quiet_show, target));
                    }
                    note("SetWindowPos", set_rect(h, target, activate));
                    // A window with a larger minimum size ignores the shrink: re-centre on what
                    // it actually is.
                    if let Some(now) = win_rect(h)
                        && (now.w != target.w || now.h != target.h)
                    {
                        let c = journal::centre_rect(wa, now.w, now.h);
                        note(
                            "SetWindowPos (recentre)",
                            move_to(h, None, c.x, c.y, SWP_NOZORDER),
                        );
                    }
                }
                Err(e) => {
                    target = normal;
                    note("primary_work_area", Err(e));
                }
            }
        }
    }

    // 5. verify (poll: some apps re-lay-out asynchronously after SetWindowPos)
    let want_state = |z: bool, i: bool| match (mode_used, show_cmd) {
        (RestoreMode::Original, c) if c == SW_SHOWMAXIMIZED.0 as u32 => z,
        (RestoreMode::Original, c) if c == SW_SHOWMINIMIZED.0 as u32 => i,
        _ => true,
    };
    let check = |h: HWND| -> (bool, ScreenRect) {
        // SAFETY: plain queries.
        let (z, i) = unsafe { (IsZoomed(h).as_bool(), IsIconic(h).as_bool()) };
        let r = win_rect(h).unwrap_or_default();
        let positional = mode_used == RestoreMode::Original && !is_normal;
        let ok = if positional {
            want_state(z, i)
        } else {
            want_state(z, i)
                && !z
                && !i
                && (near(r, target) || centres_near(r, target) && mode_used == RestoreMode::Centre)
        };
        (ok, r)
    };
    let (mut rect_ok, mut final_rect) = check(h);
    let deadline = Instant::now() + Duration::from_millis(500);
    while !rect_ok && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
        (rect_ok, final_rect) = check(h);
    }
    // SAFETY: plain query.
    let visible = unsafe { IsWindowVisible(h) }.as_bool();
    let ex_style_ok = ex_style(h) == entry.ex_style;
    let layered_ok = entry.layered.as_ref().is_none_or(|l| {
        layered_of(h)
            .is_some_and(|c| c.alpha == l.alpha && c.flags == l.flags && c.color_key == l.color_key)
    });

    // 6. activation
    let mut activated = false;
    let mut flashed = false;
    if activate {
        // SAFETY: plain call.
        activated = unsafe { SetForegroundWindow(h) }.as_bool();
    }
    if !activated {
        let fi = FLASHWINFO {
            cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
            hwnd: h,
            dwFlags: FLASHW_TRAY | FLASHW_CAPTION,
            uCount: 3,
            dwTimeout: 0,
        };
        // SAFETY: cbSize set, pointer to a local.
        let _ = unsafe { FlashWindowEx(&fi) };
        flashed = true;
    }

    let report = RestoreReport {
        mode_used,
        target,
        final_rect,
        visible,
        rect_ok,
        ex_style_ok,
        layered_ok,
        taskbar_tab_added,
        activated,
        flashed,
        elapsed: t0.elapsed(),
        warnings,
    };
    if report.rect_ok && report.visible && report.ex_style_ok && report.layered_ok {
        Ok(report)
    } else {
        Err(RestoreError::Unverified(report))
    }
}

// ---------------------------------------------------------------------------------------------
// resize of a parked window (M5 Part D)
// ---------------------------------------------------------------------------------------------

/// Why [`resize_parked`] changed nothing (or could not finish).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResizeError {
    NotAWindow,
    /// The target does not pump messages (`IsHungAppWindow`): `SetWindowPos` would block.
    Hung,
    Minimised,
    /// This park strategy cannot take the resize (nothing changed), with the reason.
    Unsupported(&'static str),
    Os(ParkError),
}

impl fmt::Display for ResizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResizeError::NotAWindow => write!(f, "not a window"),
            ResizeError::Hung => write!(f, "target window is not responding"),
            ResizeError::Minimised => write!(f, "target window is minimised"),
            ResizeError::Unsupported(w) => write!(f, "{w}"),
            ResizeError::Os(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for ResizeError {}

/// Result of a successful [`resize_parked`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResizeOutcome {
    /// Capture (DWM extended frame bounds) size before / after.
    pub old: (u32, u32),
    pub new: (u32, u32),
    /// The size after clamping to `160x120 ..= work area` (what was asked of the window; `new`
    /// differs only if the app enforces its own min/max size).
    pub target: (u32, u32),
    /// The window was maximised and has been un-maximised (to its normal placement) first.
    pub unmaximised: bool,
    pub elapsed: Duration,
}

/// Work area of the monitor `h` is (mostly) on.
fn work_area_of(h: HWND) -> Option<ScreenRect> {
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: cbSize set, valid out pointer.
    unsafe {
        let m = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(m, &mut mi)
            .as_bool()
            .then(|| rect_of(mi.rcWork))
    }
}

fn frame_size(h: HWND) -> Option<(i32, i32)> {
    let f = frame_bounds(h)?;
    Some((f.right - f.left, f.bottom - f.top))
}

/// Resizes the parked window so its capture (the DWM visible bounds WGC captures) becomes
/// `cap_w x cap_h` px, clamped to `160x120 ..= work area of its monitor`. The window stays parked
/// and is never activated or moved on purpose.
///
/// * Refuses (nothing changed): gone, hung (`IsHungAppWindow`), minimised.
/// * `AlphaGhost` (default): a maximised window is un-maximised first via `SetWindowPlacement`
///   with `SW_SHOWNOACTIVATE` to its normal rect (position is irrelevant for a ghost; WS_EX bits,
///   alpha and z-order are untouched, so `verify_parked` stays true; the journal's original
///   placement is not involved, restore re-maximises from it), then
///   `SetWindowPos(NOMOVE|NOZORDER|NOACTIVATE|NOOWNERZORDER)`.
/// * `EdgeSliver` / `Offscreen`: refused when maximised (un-maximising would land the window
///   on screen). Otherwise the same `SetWindowPos`, then the window is moved back to the
///   strategy's parking position (a resize can move the sliver column / the offscreen gap).
///
/// `SetWindowPos` is synchronous (the result is read back); call it from a worker thread, never
/// from a network task.
pub fn resize_parked(
    hwnd: u64,
    strategy: ParkStrategy,
    kvm_edge: Edge,
    cap_w: u32,
    cap_h: u32,
) -> Result<ResizeOutcome, ResizeError> {
    let t0 = Instant::now();
    let h = to_hwnd(hwnd);
    if !is_window(h) {
        return Err(ResizeError::NotAWindow);
    }
    // SAFETY: plain queries.
    let (hung, iconic, zoomed) = unsafe {
        (
            IsHungAppWindow(h).as_bool(),
            IsIconic(h).as_bool(),
            IsZoomed(h).as_bool(),
        )
    };
    if hung {
        return Err(ResizeError::Hung);
    }
    if iconic {
        return Err(ResizeError::Minimised);
    }
    if zoomed && strategy != ParkStrategy::AlphaGhost {
        return Err(ResizeError::Unsupported(
            "maximised window cannot be resized under this park strategy",
        ));
    }
    let old = frame_size(h).ok_or(ResizeError::Os(ParkError::Os {
        op: "DwmGetWindowAttribute",
        code: 0,
    }))?;
    let mut unmaximised = false;
    if zoomed {
        let mut wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: length set, valid out pointer.
        unsafe { GetWindowPlacement(h, &mut wp) }
            .map_err(|e| ResizeError::Os(os("GetWindowPlacement", &e)))?;
        let n = wp.rcNormalPosition;
        place(
            h,
            SW_SHOWNOACTIVATE.0 as u32,
            ScreenRect::from_ltrb([n.left, n.top, n.right, n.bottom]),
        )
        .map_err(ResizeError::Os)?;
        unmaximised = true;
    }
    let win = win_rect(h).ok_or(ResizeError::Os(ParkError::Os {
        op: "GetWindowRect",
        code: 0,
    }))?;
    let frame = frame_size(h).unwrap_or((win.w, win.h));
    let max = work_area_of(h)
        .map(|w| (w.w.max(0) as u32, w.h.max(0) as u32))
        .unwrap_or((u32::MAX, u32::MAX));
    let target = wb_core::resize::clamp_capture((cap_w, cap_h), max);
    let (ww, wh) = wb_core::resize::window_size_for_capture(target, (win.w, win.h), frame);
    // SAFETY: plain call.
    unsafe {
        SetWindowPos(
            h,
            None,
            0,
            0,
            ww,
            wh,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        )
    }
    .map_err(|e| ResizeError::Os(os("SetWindowPos", &e)))?;
    if strategy != ParkStrategy::AlphaGhost
        && let Some(rect) = win_rect(h)
    {
        let (off, size) = client_geometry(h, rect);
        let virt = virtual_screen();
        if geom::needs_reposition(strategy, virt, rect, off, size, kvm_edge) {
            let (x, y) = match strategy {
                ParkStrategy::EdgeSliver => geom::sliver_pos(virt, rect, off, size, kvm_edge),
                _ => geom::offscreen_pos(virt, rect, kvm_edge),
            };
            move_to(h, None, x, y, SWP_NOZORDER | SWP_NOOWNERZORDER).map_err(ResizeError::Os)?;
        }
    }
    let new = frame_size(h).unwrap_or(old);
    Ok(ResizeOutcome {
        old: (old.0.max(0) as u32, old.1.max(0) as u32),
        new: (new.0.max(0) as u32, new.1.max(0) as u32),
        target,
        unmaximised,
        elapsed: t0.elapsed(),
    })
}

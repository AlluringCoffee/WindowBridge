//! Foreground tracking, the global hotkey and the window queries the agent needs for them
//! (`03 §4` "parked window activated", `01 §8` rule 3).
//!
//! Everything here is passive: it observes the foreground window and registers one hotkey pair;
//! it never activates, moves or messages a window by itself. [`activate_next_window`] is the one
//! deliberate exception and is only for the agent's hotkey path.

use crate::window::{pid_of, title_of, to_hwnd};
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey, VK_LEFT, VK_RIGHT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZESTART, GA_ROOT,
    GW_HWNDNEXT, GWL_EXSTYLE, GetAncestor, GetClassNameW, GetCursorPos, GetForegroundWindow,
    GetShellWindow, GetSystemMetrics, GetTopWindow, GetWindow, GetWindowLongPtrW, GetWindowRect,
    IsIconic, IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow, SetWindowPos,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WINEVENT_SKIPOWNTHREAD, WS_EX_APPWINDOW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};

fn from_hwnd(h: HWND) -> u64 {
    h.0 as usize as u64
}

/// Milliseconds on the same clock as the `time` argument of [`ForegroundFn`] (`GetTickCount`).
pub fn tick_ms() -> u32 {
    // SAFETY: trivial query.
    unsafe { windows::Win32::System::SystemInformation::GetTickCount() }
}

/// The current foreground window (any process's; read-only query).
pub fn foreground_window() -> Option<u64> {
    // SAFETY: plain query.
    let h = unsafe { GetForegroundWindow() };
    (!h.0.is_null()).then(|| from_hwnd(h))
}

/// Give the foreground back to `hwnd` (a window that was in front before something else took it).
/// Refuses (returns `false`, changing nothing) when it is gone, hidden, minimised or does not
/// take activation; the foreground lock may also refuse.
pub fn set_foreground(hwnd: u64) -> bool {
    let h = HWND(hwnd as usize as *mut core::ffi::c_void);
    // SAFETY: plain queries and a plain call; invalid handles make them fail.
    unsafe {
        IsWindowVisible(h).as_bool()
            && !IsIconic(h).as_bool()
            && GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE.0 == 0
            && SetForegroundWindow(h).as_bool()
    }
}

/// Top-level (root) window of `hwnd` (the window itself when it is already top-level).
pub fn root_window(hwnd: u64) -> u64 {
    // SAFETY: GetAncestor accepts any handle value and returns null for invalid ones.
    let r = unsafe { GetAncestor(to_hwnd(hwnd), GA_ROOT) };
    if r.0.is_null() { hwnd } else { from_hwnd(r) }
}

/// Window class name (empty if the window is gone).
pub fn class_name(hwnd: u64) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: the buffer is a valid local slice.
    let n = unsafe { GetClassNameW(to_hwnd(hwnd), &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// Desktop, taskbar and other shell windows that must never be teleported or yielded to.
pub fn is_shell_or_desktop(hwnd: u64) -> bool {
    matches!(
        class_name(hwnd).as_str(),
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Shell_InputSwitchTopLevelWindow"
            | "XamlExplorerHostIslandWindow"
            | "Windows.UI.Core.CoreWindow"
            | "ForegroundStaging"
            | "MultitaskingViewFrame"
            | "TaskSwitcherWnd"
    )
}

fn cloaked(h: HWND) -> bool {
    let mut v = 0u32;
    // SAFETY: the attribute is a DWORD; out pointer and size match.
    unsafe {
        DwmGetWindowAttribute(
            h,
            DWMWA_CLOAKED,
            std::ptr::from_mut(&mut v).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && v != 0
    }
}

/// Vertical centre of the window as a fraction of its monitor's height (`01 §8`: `y_ratio`),
/// clamped to `[0, 1]`; `None` if the window or monitor cannot be queried.
pub fn y_ratio_of(hwnd: u64) -> Option<f32> {
    let h = to_hwnd(hwnd);
    let mut r = RECT::default();
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: valid out pointers; cbSize set.
    unsafe {
        GetWindowRect(h, &mut r).ok()?;
        let m = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
        if !GetMonitorInfoW(m, &mut mi).as_bool() {
            return None;
        }
    }
    let mh = (mi.rcMonitor.bottom - mi.rcMonitor.top).max(1) as f32;
    let cy = (r.top + r.bottom) as f32 / 2.0;
    Some(((cy - mi.rcMonitor.top as f32) / mh).clamp(0.0, 1.0))
}

/// Pure candidate test for [`activate_next_window`] (visibility and style facts).
fn activatable(visible: bool, iconic: bool, cloaked: bool, ex_style: u32, has_title: bool) -> bool {
    visible
        && !iconic
        && !cloaked
        && has_title
        && ex_style & WS_EX_NOACTIVATE.0 == 0
        && (ex_style & WS_EX_TOOLWINDOW.0 == 0 || ex_style & WS_EX_APPWINDOW.0 != 0)
}

/// Hand keyboard focus to the topmost normal window after a hotkey teleport parked the
/// foreground window (AlphaGhost parks at `HWND_BOTTOM`, so there is nothing below it to walk
/// to). Walks the Z-order from the top (`GetTopWindow(None)`, `GW_HWNDNEXT`), skipping `skip`
/// (all parked lease windows), our own process, shell windows, tool windows, cloaked and
/// minimised ones. If no candidate exists or activation fails, the desktop (shell window) gets
/// the foreground instead so the invisible window does not keep the keyboard, and `None` is
/// returned. Returns the window activated, if any. **Activates a user window**: only call it
/// from a user gesture (the hotkey), never from automated paths.
pub fn activate_next_window(skip: &[u64]) -> Option<u64> {
    let me = std::process::id();
    // SAFETY: plain Z-order walk; invalid handles end the walk with an error/null.
    let mut cur = unsafe { GetTopWindow(None) }.ok();
    for _ in 0..1024 {
        let Some(h) = cur else { break };
        if h.0.is_null() {
            break;
        }
        let id = from_hwnd(h);
        if !(skip.contains(&id) || pid_of(h) == me || is_shell_or_desktop(id)) {
            // SAFETY: plain queries.
            let (visible, iconic, ex) = unsafe {
                (
                    IsWindowVisible(h).as_bool(),
                    IsIconic(h).as_bool(),
                    GetWindowLongPtrW(h, GWL_EXSTYLE) as u32,
                )
            };
            if activatable(visible, iconic, cloaked(h), ex, !title_of(h).is_empty()) {
                // SAFETY: plain call; the foreground lock may refuse (returns FALSE).
                if unsafe { SetForegroundWindow(h) }.as_bool() {
                    return Some(id);
                }
                break;
            }
        }
        // SAFETY: as above.
        cur = unsafe { GetWindow(h, GW_HWNDNEXT) }.ok();
    }
    // SAFETY: plain call; the desktop is a fine focus sink.
    unsafe {
        let _ = SetForegroundWindow(GetShellWindow());
    }
    None
}

// ---------------------------------------------------------------------------------------------
// EVENT_SYSTEM_FOREGROUND
// ---------------------------------------------------------------------------------------------

/// Callback type: `(hwnd, event_time_ms)`; `event_time_ms` is `dwmsEventTime` (a `GetTickCount`
/// style millisecond counter that wraps every ~49.7 days).
pub type ForegroundFn = fn(u64, u32);

static FOREGROUND_CB: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn foreground_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    time: u32,
) {
    // OBJID_WINDOW = 0, CHILDID_SELF = 0.
    if event != EVENT_SYSTEM_FOREGROUND || hwnd.0.is_null() || id_object != 0 || id_child != 0 {
        return;
    }
    let f = FOREGROUND_CB.load(Ordering::SeqCst);
    if f != 0 {
        // SAFETY: only `install` stores here, and it stores a valid `ForegroundFn`.
        let f: ForegroundFn = unsafe { std::mem::transmute::<usize, ForegroundFn>(f) };
        f(from_hwnd(hwnd), time);
    }
}

/// An installed out-of-context `EVENT_SYSTEM_FOREGROUND` hook. The callback runs on the thread
/// that called [`ForegroundHook::install`], from its message loop: **that thread must pump
/// messages**. Unhooks on drop. Only one hook per process.
pub struct ForegroundHook(HWINEVENTHOOK);

impl ForegroundHook {
    pub fn install(cb: ForegroundFn) -> Result<ForegroundHook, String> {
        FOREGROUND_CB.store(cb as usize, Ordering::SeqCst);
        // SAFETY: valid callback; out-of-context hooks need no module handle.
        let h = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(foreground_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if h.0.is_null() {
            FOREGROUND_CB.store(0, Ordering::SeqCst);
            return Err("SetWinEventHook(EVENT_SYSTEM_FOREGROUND) failed".into());
        }
        Ok(ForegroundHook(h))
    }
}

impl Drop for ForegroundHook {
    fn drop(&mut self) {
        // SAFETY: the handle came from SetWinEventHook.
        unsafe {
            let _ = UnhookWinEvent(self.0);
        }
        FOREGROUND_CB.store(0, Ordering::SeqCst);
    }
}

pub type MoveSizeFn = fn(u64, bool);

static MOVESIZE_CB: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn movesize_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if (event != EVENT_SYSTEM_MOVESIZESTART && event != EVENT_SYSTEM_MOVESIZEEND)
        || hwnd.0.is_null()
        || id_object != 0
        || id_child != 0
    {
        return;
    }
    let f = MOVESIZE_CB.load(Ordering::SeqCst);
    if f != 0 {
        // SAFETY: only `MoveSizeHook::install` stores here.
        let f: MoveSizeFn = unsafe { std::mem::transmute::<usize, MoveSizeFn>(f) };
        f(from_hwnd(hwnd), event == EVENT_SYSTEM_MOVESIZEEND);
    }
}

/// WinEvent flags for [`MoveSizeHook`]: skip only the hook thread's own hidden window while
/// still delivering move/size events from our embedded `"wb-win-viewer"` PiP thread so dragging
/// a Windows PiP back across its home edge can be detected.
fn move_size_hook_flags() -> u32 {
    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNTHREAD
}

/// Out-of-context `EVENT_SYSTEM_MOVESIZESTART` / `EVENT_SYSTEM_MOVESIZEEND` hook (0 idle wakeups).
pub struct MoveSizeHook(HWINEVENTHOOK);

impl MoveSizeHook {
    pub fn install(cb: MoveSizeFn) -> Result<MoveSizeHook, String> {
        MOVESIZE_CB.store(cb as usize, Ordering::SeqCst);
        // SAFETY: valid callback; out-of-context hook.
        let h = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_MOVESIZESTART,
                EVENT_SYSTEM_MOVESIZEEND,
                None,
                Some(movesize_proc),
                0,
                0,
                move_size_hook_flags(),
            )
        };
        if h.0.is_null() {
            MOVESIZE_CB.store(0, Ordering::SeqCst);
            return Err("SetWinEventHook(EVENT_SYSTEM_MOVESIZE) failed".into());
        }
        Ok(MoveSizeHook(h))
    }
}

impl Drop for MoveSizeHook {
    fn drop(&mut self) {
        // SAFETY: handle from SetWinEventHook.
        unsafe {
            let _ = UnhookWinEvent(self.0);
        }
        MOVESIZE_CB.store(0, Ordering::SeqCst);
    }
}

pub fn window_frame_rect(hwnd: u64) -> Option<[i32; 4]> {
    let mut r = RECT::default();
    // SAFETY: plain query.
    unsafe { GetWindowRect(to_hwnd(hwnd), &mut r).ok()? };
    Some([r.left, r.top, r.right - r.left, r.bottom - r.top])
}

pub fn cursor_pos() -> Option<(i32, i32)> {
    let mut p = POINT::default();
    // SAFETY: plain query.
    unsafe { GetCursorPos(&mut p).ok()? };
    Some((p.x, p.y))
}

pub fn virtual_desktop_rect() -> [i32; 4] {
    // SAFETY: plain GetSystemMetrics queries.
    unsafe {
        [
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        ]
    }
}

pub fn move_window_xy(hwnd: u64, x: i32, y: i32) {
    // SAFETY: plain SetWindowPos with SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE.
    unsafe {
        let _ = SetWindowPos(
            to_hwnd(hwnd),
            None,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// Restore a dragged window to its pre-drag `[x, y, w, h]`, undoing any half-screen Aero Snap
/// size change if current dimensions differ from `rect[2..4]` by more than 8 px.
pub fn restore_window_rect(hwnd: u64, rect: [i32; 4]) {
    let cur = window_frame_rect(hwnd);
    let size_changed =
        cur.is_some_and(|c| (c[2] - rect[2]).abs() > 8 || (c[3] - rect[3]).abs() > 8);
    let flags = if size_changed && rect[2] > 0 && rect[3] > 0 {
        SWP_NOZORDER | SWP_NOACTIVATE
    } else {
        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE
    };
    // SAFETY: plain SetWindowPos without activation or Z-order change.
    unsafe {
        let _ = SetWindowPos(
            to_hwnd(hwnd),
            None,
            rect[0],
            rect[1],
            rect[2].max(0),
            rect[3].max(0),
            flags,
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Hotkey
// ---------------------------------------------------------------------------------------------

/// Which side's peer a hotkey targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

/// `RegisterHotKey` ids used on the agent's hidden window.
pub const HOTKEY_ID_LEFT: i32 = 0x5742;
pub const HOTKEY_ID_RIGHT: i32 = 0x5743;

/// `WM_HOTKEY` wparam -> side.
pub fn side_of_hotkey_id(id: usize) -> Option<Side> {
    match i32::try_from(id).ok()? {
        HOTKEY_ID_LEFT => Some(Side::Left),
        HOTKEY_ID_RIGHT => Some(Side::Right),
        _ => None,
    }
}

/// Modifier combination of the teleport hotkeys (the arrow keys are fixed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HotkeyMods(u32);

/// Default of `--hotkey`: `Win+Shift+Alt` (`01 section 8`). NOTE: on the PC-Tim testbed
/// `Win+Alt+<arrow>` is already registered by Windows itself (ERROR_HOTKEY_ALREADY_REGISTERED),
/// and on KDE `Meta+Alt+<arrow>` is KWin's "switch to window left/right"; `win+shift+alt`,
/// `ctrl+alt` and `win+ctrl+alt` were free. Both machines register the same combination.
pub const DEFAULT_HOTKEY_MODS: &str = "win+shift+alt";

impl HotkeyMods {
    /// `"win+alt"`, `"ctrl+alt"`, ... (tokens `win`, `ctrl`, `alt`, `shift`; any order, any case).
    pub fn parse(s: &str) -> Result<HotkeyMods, String> {
        let mut m = 0u32;
        for tok in s.split('+').map(|t| t.trim().to_ascii_lowercase()) {
            m |= match tok.as_str() {
                "win" | "super" | "meta" => MOD_WIN.0,
                "ctrl" | "control" => MOD_CONTROL.0,
                "alt" => MOD_ALT.0,
                "shift" => MOD_SHIFT.0,
                other => {
                    return Err(format!(
                        "unknown modifier {other:?} (win, ctrl, alt, shift)"
                    ));
                }
            };
        }
        if m == 0 {
            return Err("at least one modifier is required".into());
        }
        Ok(HotkeyMods(m))
    }

    /// The same modifiers as protocol [`wb_proto::Mods`] (`Win` = `META`), e.g. for the software
    /// KVM's release hotkey `<mods>+End`.
    pub fn to_mods(self) -> wb_proto::Mods {
        let mut m = wb_proto::Mods::empty();
        for (bit, flag) in [
            (MOD_WIN.0, wb_proto::Mods::META),
            (MOD_CONTROL.0, wb_proto::Mods::CTRL),
            (MOD_ALT.0, wb_proto::Mods::ALT),
            (MOD_SHIFT.0, wb_proto::Mods::SHIFT),
        ] {
            if self.0 & bit != 0 {
                m |= flag;
            }
        }
        m
    }

    /// `Win+Alt`, `Ctrl+Alt`, ... (canonical order).
    pub fn label(self) -> String {
        let mut v = Vec::new();
        for (bit, name) in [
            (MOD_WIN.0, "Win"),
            (MOD_CONTROL.0, "Ctrl"),
            (MOD_ALT.0, "Alt"),
            (MOD_SHIFT.0, "Shift"),
        ] {
            if self.0 & bit != 0 {
                v.push(name);
            }
        }
        v.join("+")
    }
}

/// Register `<mods>+Left` / `<mods>+Right` (`MOD_NOREPEAT`) for `hwnd` (must be a window of the
/// calling thread). Per-key result: an `Err` (combination taken by another app) is not fatal.
pub fn register_teleport_hotkeys(hwnd: u64, mods: HotkeyMods) -> [(Side, Result<(), String>); 2] {
    let mods: HOT_KEY_MODIFIERS = HOT_KEY_MODIFIERS(mods.0) | MOD_NOREPEAT;
    let reg = |id: i32, vk: u32| {
        // SAFETY: plain call on the caller's own window.
        unsafe { RegisterHotKey(Some(to_hwnd(hwnd)), id, mods, vk) }.map_err(|e| e.to_string())
    };
    [
        (Side::Left, reg(HOTKEY_ID_LEFT, u32::from(VK_LEFT.0))),
        (Side::Right, reg(HOTKEY_ID_RIGHT, u32::from(VK_RIGHT.0))),
    ]
}

/// Unregister both hotkeys (errors ignored: the window may already be gone).
pub fn unregister_teleport_hotkeys(hwnd: u64) {
    // SAFETY: plain calls.
    unsafe {
        let _ = UnregisterHotKey(Some(to_hwnd(hwnd)), HOTKEY_ID_LEFT);
        let _ = UnregisterHotKey(Some(to_hwnd(hwnd)), HOTKEY_ID_RIGHT);
    }
    unregister_hotkey_table(hwnd);
}

/// Base ID for Phase 3 table hotkeys (`0x5800..0x587F`).
pub const HOTKEY_TABLE_BASE: i32 = 0x5800;

static TABLE_ACTIONS: std::sync::Mutex<Vec<(i32, wb_core::hotkeys::HotkeyAction)>> =
    std::sync::Mutex::new(Vec::new());

fn mods_to_win32(m: wb_proto::Mods) -> HOT_KEY_MODIFIERS {
    let mut out = MOD_NOREPEAT;
    if m.contains(wb_proto::Mods::META) {
        out |= MOD_WIN;
    }
    if m.contains(wb_proto::Mods::CTRL) {
        out |= MOD_CONTROL;
    }
    if m.contains(wb_proto::Mods::ALT) {
        out |= MOD_ALT;
    }
    if m.contains(wb_proto::Mods::SHIFT) {
        out |= MOD_SHIFT;
    }
    out
}

/// Register a full [`wb_core::hotkeys::HotkeyBinding`] table on `hwnd` (caller's thread),
/// replacing any previously registered table entries.
pub fn register_hotkey_table(
    hwnd: u64,
    bindings: &[wb_core::hotkeys::HotkeyBinding],
) -> Vec<(String, Result<(), String>)> {
    unregister_hotkey_table(hwnd);
    let mut guard = TABLE_ACTIONS.lock().unwrap_or_else(|e| e.into_inner());
    let mut results = Vec::new();
    for (idx, b) in bindings.iter().enumerate() {
        if !b.enabled {
            continue;
        }
        let label = b.chord.format(false);
        let Some(k) = wb_core::input_router::hid_key(b.chord.hid) else {
            results.push((label, Err("unsupported key".into())));
            continue;
        };
        let id = HOTKEY_TABLE_BASE + idx as i32;
        let mods = mods_to_win32(b.chord.mods);
        // SAFETY: plain RegisterHotKey on caller's window.
        let r = unsafe { RegisterHotKey(Some(to_hwnd(hwnd)), id, mods, u32::from(k.vk)) }
            .map_err(|e| e.to_string());
        if r.is_ok() {
            guard.push((id, b.action.clone()));
        }
        results.push((label, r));
    }
    results
}

pub fn unregister_hotkey_table(hwnd: u64) {
    let prev = std::mem::take(&mut *TABLE_ACTIONS.lock().unwrap_or_else(|e| e.into_inner()));
    for (id, _) in prev {
        // SAFETY: plain call.
        unsafe {
            let _ = UnregisterHotKey(Some(to_hwnd(hwnd)), id);
        }
    }
}

pub fn action_of_hotkey_id(id: usize) -> Option<wb_core::hotkeys::HotkeyAction> {
    let want = i32::try_from(id).ok()?;
    TABLE_ACTIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(i, _)| *i == want)
        .map(|(_, a)| a.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activatable_rules() {
        let none = 0u32;
        assert!(activatable(true, false, false, none, true));
        assert!(!activatable(false, false, false, none, true));
        assert!(!activatable(true, true, false, none, true));
        assert!(!activatable(true, false, true, none, true));
        assert!(!activatable(true, false, false, none, false));
        assert!(!activatable(true, false, false, WS_EX_NOACTIVATE.0, true));
        assert!(!activatable(true, false, false, WS_EX_TOOLWINDOW.0, true));
        assert!(activatable(
            true,
            false,
            false,
            WS_EX_TOOLWINDOW.0 | WS_EX_APPWINDOW.0,
            true
        ));
    }

    #[test]
    fn hotkey_mods_parse() {
        assert_eq!(HotkeyMods::parse("win+alt").unwrap().label(), "Win+Alt");
        assert_eq!(HotkeyMods::parse("ALT + ctrl").unwrap().label(), "Ctrl+Alt");
        assert_eq!(
            HotkeyMods::parse("shift+alt+super").unwrap().label(),
            "Win+Alt+Shift"
        );
        assert!(HotkeyMods::parse("").is_err());
        assert!(HotkeyMods::parse("win+").is_err());
        assert!(HotkeyMods::parse("hyper").is_err());
        assert_eq!(
            HotkeyMods::parse(DEFAULT_HOTKEY_MODS),
            HotkeyMods::parse("Win+Alt+Shift")
        );
    }

    #[test]
    fn hotkey_mods_convert_to_protocol_mods() {
        use wb_proto::Mods;
        assert_eq!(
            HotkeyMods::parse("win+shift+alt").unwrap().to_mods(),
            Mods::META | Mods::SHIFT | Mods::ALT
        );
        assert_eq!(HotkeyMods::parse("ctrl").unwrap().to_mods(), Mods::CTRL);
    }

    #[test]
    fn hotkey_ids_map_to_sides() {
        assert_eq!(side_of_hotkey_id(HOTKEY_ID_LEFT as usize), Some(Side::Left));
        assert_eq!(
            side_of_hotkey_id(HOTKEY_ID_RIGHT as usize),
            Some(Side::Right)
        );
        assert_eq!(side_of_hotkey_id(1), None);
    }

    #[test]
    fn move_size_hook_receives_in_process_pip_thread_events() {
        let flags = move_size_hook_flags();
        assert_ne!(flags & WINEVENT_SKIPOWNTHREAD, 0);
        assert_eq!(
            flags & WINEVENT_SKIPOWNPROCESS,
            0,
            "WINEVENT_SKIPOWNPROCESS would drop move/size events from our own PiP viewer thread"
        );
    }

    #[test]
    fn foreground_queries_do_not_panic() {
        // Read-only queries on whatever is foreground (may be None in a service session).
        if let Some(h) = foreground_window() {
            let _ = root_window(h);
            let _ = class_name(h);
            let _ = y_ratio_of(h);
        }
    }
}

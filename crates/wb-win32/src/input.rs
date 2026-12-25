//! Windows origin input injection (M5, `02 §2-§5`).
//!
//! Message-based only: `PostMessageW` to the target (or its leaf / render child / InputSite
//! child). **Never** `SetForegroundWindow`, `SendInput`, `SetCursorPos`, `keybd_event` or
//! `mouse_event`: the user's cursor, focus and keyboard state stay untouched. The only global
//! side effect is the modifier trick (`AttachThreadInput` + `SetKeyboardState` on a sacrificial
//! worker, `02 §2`), which is skipped when the target thread owns the foreground window.
//!
//! The policy (which route for which kind, escalation, caches, math) lives in
//! `wb_core::input_router`; this module collects facts ([`classify`]) and posts messages
//! ([`Injector`]). Ported from the measured S2 probe (`spikes/input-probe`): `classify`,
//! `resolve`, `key_target`, `key_lparam`, `attach_begin`, `find_class_vis`, `map_to`.
//!
//! Logging policy: counts and event types only, never key values or text.

use crate::window::{pid_of, to_hwnd};
use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use wb_core::input_router::{
    self as router, ClickTracker, Facts, InputProfile, Kind, ModifierMode, PointerState, Route,
    WheelAccum,
};
use wb_proto::{Button, InjectOutcome, InputEvent, Mods, Profile, ViewOnlyReason, Why};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, MONITOR_DEFAULTTONEAREST, MapWindowPoints, MonitorFromWindow,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{
    GetAwarenessFromDpiAwarenessContext, GetDpiForMonitor, GetDpiForSystem,
    GetWindowDpiAwarenessContext, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetDoubleClickTime, GetKeyboardState, MAPVK_VK_TO_VSC, MapVirtualKeyW, SetKeyboardState,
    VkKeyScanW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GCL_STYLE, GUITHREADINFO, GW_CHILD, GW_HWNDNEXT,
    GetClassLongPtrW, GetClassNameW, GetClientRect, GetForegroundWindow, GetGUIThreadInfo,
    GetSystemMetrics, GetWindow, GetWindowDisplayAffinity, GetWindowThreadProcessId, IsWindow,
    IsWindowVisible, PostMessageW, RealChildWindowFromPoint, SM_CXDOUBLECLK, SM_CYDOUBLECLK,
    WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDBLCLK,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDBLCLK,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDBLCLK, WM_XBUTTONDOWN,
    WM_XBUTTONUP,
};
use windows::core::{BOOL, PWSTR};

/// `WM_MOUSELEAVE` (not exported by the `windows` crate's WindowsAndMessaging module).
const WM_MOUSELEAVE: u32 = 0x02A3;
/// `WM_CHAR`.
const WM_CHAR: u32 = 0x0102;
/// `CS_DBLCLKS`.
const CS_DBLCLKS: usize = 0x0008;
/// Attach worker: how long the caller waits for "state set" before giving up (`02 §2`).
const ATTACH_READY_TIMEOUT: Duration = Duration::from_millis(50);
/// Modifier state is kept at least this long after the key messages are posted.
const ATTACH_HOLD: Duration = Duration::from_millis(40);
/// After this many consecutive attach timeouts the lease stops trying (a hung target thread).
const ATTACH_GIVE_UP: u32 = 3;
/// Longest `Text` accepted in one event (UTF-16 units).
pub const MAX_TEXT_UNITS: usize = 4096;
/// Pointer movement (px) after a deferred Chromium press that turns it into a drag.
const DRAG_THRESHOLD: i32 = 3;
/// Minimum press length before a deferred click is released.
const MIN_PRESS: Duration = Duration::from_millis(10);

fn class_of(h: HWND) -> String {
    let mut b = [0u16; 256];
    // SAFETY: buffer is valid for the call.
    let n = unsafe { GetClassNameW(h, &mut b) };
    String::from_utf16_lossy(&b[..n.max(0) as usize])
}

fn thread_of(h: HWND) -> u32 {
    // SAFETY: plain query.
    unsafe { GetWindowThreadProcessId(h, None) }
}

fn is_window(h: HWND) -> bool {
    // SAFETY: IsWindow accepts any handle value.
    unsafe { IsWindow(Some(h)) }.as_bool()
}

// ---------------------------------------------------------------------------------------------
// Classification
// ---------------------------------------------------------------------------------------------

/// Everything the agent needs to know about a window before it is teleported (`02 §3`).
#[derive(Clone, Debug)]
pub struct Classification {
    pub profile: Profile,
    pub input: InputProfile,
    pub view_only: Option<ViewOnlyReason>,
    /// Top-level window class.
    pub class: String,
    /// Full executable path (empty if it could not be queried).
    pub exe_path: String,
    pub exe_name: String,
    pub pid: u32,
    /// `DPI_AWARENESS`: 0 unaware, 1 system, 2 per-monitor.
    pub dpi_awareness: u32,
    /// The rule that decided (diagnostics).
    pub why: &'static str,
    pub classify_us: u64,
}

struct ChildScan {
    visible: Vec<String>,
    has_input_site: bool,
}

unsafe extern "system" fn child_cb(h: HWND, lp: LPARAM) -> BOOL {
    // SAFETY: lp is the `&mut ChildScan` passed by `classify_with`, alive for the whole call.
    let s = unsafe { &mut *(lp.0 as *mut ChildScan) };
    let c = class_of(h);
    if c.contains("InputSite") || c.contains("DesktopWindowXamlSource") {
        s.has_input_site = true;
    }
    // SAFETY: plain query.
    if unsafe { IsWindowVisible(h) }.as_bool() && s.visible.len() < 400 {
        s.visible.push(c);
    }
    true.into()
}

/// Full path of the process image and whether its token is elevated. An unreadable token
/// (access denied) counts as elevated (`02 §3`).
fn exe_and_elevation(pid: u32) -> (String, bool) {
    // SAFETY: handles are closed on every path; buffers are sized for the calls.
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return (String::new(), true);
        };
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let path =
            if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n)
                .is_ok()
            {
                String::from_utf16_lossy(&buf[..n as usize])
            } else {
                String::new()
            };
        let mut tok = HANDLE::default();
        let elevated = if OpenProcessToken(h, TOKEN_QUERY, &mut tok).is_ok() {
            let mut te = TOKEN_ELEVATION::default();
            let mut ret = 0u32;
            let r = GetTokenInformation(
                tok,
                TokenElevation,
                Some(std::ptr::from_mut(&mut te).cast::<c_void>()),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret,
            );
            let _ = CloseHandle(tok);
            r.map_or(true, |()| te.TokenIsElevated != 0)
        } else {
            true
        };
        let _ = CloseHandle(h);
        (path, elevated)
    }
}

fn dpi_awareness_of(h: HWND) -> u32 {
    // SAFETY: plain queries.
    unsafe {
        let ctx = GetWindowDpiAwarenessContext(h);
        GetAwarenessFromDpiAwarenessContext(ctx).0.max(0) as u32
    }
}

/// Classify `hwnd` (< 1 ms): class column first, then the `XamlHosted` signature, then child
/// counts; elevation via the token (access denied => elevated), display affinity => protected.
pub fn classify(hwnd: u64) -> Classification {
    classify_with(hwnd, &[])
}

/// [`classify`] with a user blocklist of executable file names.
pub fn classify_with(hwnd: u64, user_blocklist: &[String]) -> Classification {
    let t0 = Instant::now();
    let h = to_hwnd(hwnd);
    let class = class_of(h);
    let pid = pid_of(h);
    let (exe_path, elevated) = exe_and_elevation(pid);
    let exe_name = exe_path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .to_string();
    // SAFETY: plain query with a valid out pointer.
    let ex = unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
            h,
            windows::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE,
        )
    } as u32;
    let mut aff = 0u32;
    // SAFETY: valid out pointer.
    let _ = unsafe { GetWindowDisplayAffinity(h, &mut aff) };
    let mut scan = ChildScan {
        visible: Vec::new(),
        has_input_site: false,
    };
    // SAFETY: the callback only dereferences `lp` during the call; `scan` outlives it.
    let _ = unsafe {
        EnumChildWindows(
            Some(h),
            Some(child_cb),
            LPARAM(std::ptr::from_mut(&mut scan) as isize),
        )
    };
    let facts = Facts {
        class: class.clone(),
        exe_name: exe_name.clone(),
        no_redirection_bitmap: ex
            & windows::Win32::UI::WindowsAndMessaging::WS_EX_NOREDIRECTIONBITMAP.0
            != 0,
        visible_child_classes: scan.visible,
        has_input_site: scan.has_input_site,
        elevated,
        protected: aff != 0,
    };
    let d = router::decide(&facts, user_blocklist);
    Classification {
        profile: d.profile,
        input: d.input,
        view_only: d.view_only,
        class,
        exe_path,
        exe_name,
        pid,
        dpi_awareness: dpi_awareness_of(h),
        why: d.why,
        classify_us: t0.elapsed().as_micros() as u64,
    }
}

// ---------------------------------------------------------------------------------------------
// Geometry
// ---------------------------------------------------------------------------------------------

/// Where the client area sits (`02 §4`): the capture covers `DWMWA_EXTENDED_FRAME_BOUNDS`;
/// the client origin inside it is `ClientToScreen(0,0) - extended frame origin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    /// Client origin inside the capture image (source px).
    pub client_origin: (i32, i32),
    pub client_size: (u32, u32),
    /// `ClientToScreen(0, 0)`.
    pub client_screen: (i32, i32),
    /// Size of the capture image (extended frame bounds).
    pub frame_size: (u32, u32),
}

/// Current geometry of `hwnd`, or `None` if it vanished. Cheap, never touches the window's
/// message queue (unlike `GetWindowText`).
pub fn geometry(hwnd: u64) -> Option<Geometry> {
    geometry_of(to_hwnd(hwnd))
}

fn geometry_of(h: HWND) -> Option<Geometry> {
    let mut fb = RECT::default();
    // SAFETY: attribute size matches `RECT`.
    unsafe {
        DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            std::ptr::from_mut(&mut fb).cast::<c_void>(),
            std::mem::size_of::<RECT>() as u32,
        )
        .ok()?;
    }
    let mut o = POINT { x: 0, y: 0 };
    let mut c = RECT::default();
    // SAFETY: out pointers are valid locals.
    unsafe {
        GetClientRect(h, &mut c).ok()?;
        if !ClientToScreen(h, &mut o).as_bool() {
            return None;
        }
    }
    Some(Geometry {
        client_origin: (o.x - fb.left, o.y - fb.top),
        client_size: (c.right.max(0) as u32, c.bottom.max(0) as u32),
        client_screen: (o.x, o.y),
        frame_size: (
            (fb.right - fb.left).max(0) as u32,
            (fb.bottom - fb.top).max(0) as u32,
        ),
    })
}

/// Is `hwnd` maximised?
pub fn is_zoomed(hwnd: u64) -> bool {
    // SAFETY: plain query on a handle value.
    unsafe { windows::Win32::UI::WindowsAndMessaging::IsZoomed(to_hwnd(hwnd)) }.as_bool()
}

/// Does the window class of `hwnd` have `CS_DBLCLKS` (`GetClassLongPtr` works across processes)?
pub fn class_has_dblclks(hwnd: u64) -> bool {
    Injector::leaf_dblclks(to_hwnd(hwnd))
}

// ---------------------------------------------------------------------------------------------
// Window search helpers (ported from the S2 probe)
// ---------------------------------------------------------------------------------------------

/// First descendant whose class contains `needle` (lower case), visible ones first.
fn find_class(root: HWND, needle: &str) -> Option<HWND> {
    find_class_vis(root, needle, true).or_else(|| find_class_vis(root, needle, false))
}

fn find_class_vis(root: HWND, needle: &str, vis_only: bool) -> Option<HWND> {
    fn rec(h: HWND, needle: &str, vis_only: bool, budget: &mut u32) -> Option<HWND> {
        // SAFETY: plain queries on window handles; failures end the walk.
        let mut c = unsafe { GetWindow(h, GW_CHILD) }.ok()?;
        while !c.0.is_null() && *budget > 0 {
            *budget -= 1;
            if class_of(c).to_lowercase().contains(needle)
                && (!vis_only || unsafe { IsWindowVisible(c) }.as_bool())
            {
                return Some(c);
            }
            if let Some(f) = rec(c, needle, vis_only, budget) {
                return Some(f);
            }
            c = unsafe { GetWindow(c, GW_HWNDNEXT) }.ok()?;
        }
        None
    }
    let mut budget = 2000;
    rec(root, needle, vis_only, &mut budget)
}

fn map_to(from: HWND, to: HWND, x: i32, y: i32) -> (i32, i32) {
    let mut p = [POINT { x, y }];
    // SAFETY: slice of one valid POINT.
    unsafe {
        MapWindowPoints(Some(from), Some(to), &mut p);
    }
    (p[0].x, p[0].y)
}

/// `RealChildWindowFromPoint` descent to the leaf (never `CWP_SKIPTRANSPARENT`: a parked
/// AlphaGhost window is `WS_EX_TRANSPARENT` and that flag makes the descent return the parent,
/// S2). Returns the leaf and the point in its client coordinates.
fn descend(root: HWND, cx: i32, cy: i32) -> (HWND, i32, i32) {
    let mut cur = root;
    let mut pt = POINT { x: cx, y: cy };
    for _ in 0..10 {
        // SAFETY: plain query.
        let child = unsafe { RealChildWindowFromPoint(cur, pt) };
        if child.0.is_null() || child == cur {
            break;
        }
        let (x, y) = map_to(cur, child, pt.x, pt.y);
        pt = POINT { x, y };
        cur = child;
    }
    (cur, pt.x, pt.y)
}

fn focus_of(root: HWND) -> Option<HWND> {
    let mut gi = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: valid struct with cbSize set.
    let ok = unsafe { GetGUIThreadInfo(thread_of(root), &mut gi) }.is_ok();
    (ok && !gi.hwndFocus.0.is_null()).then_some(gi.hwndFocus)
}

// ---------------------------------------------------------------------------------------------
// AttachThreadInput worker (`02 §2`)
// ---------------------------------------------------------------------------------------------

/// Why the modifier attach did not happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachFail {
    /// The target thread owns the foreground window (shared input queue).
    ForegroundThread,
    /// `AttachThreadInput` failed.
    Attach,
    /// `GetKeyboardState`/`SetKeyboardState` failed.
    State,
    /// The worker was not ready within 50 ms.
    Timeout,
    /// Given up after repeated timeouts.
    Disabled,
}

struct Attached {
    done_tx: mpsc::Sender<()>,
    fin_rx: mpsc::Receiver<bool>,
}

/// Sacrificial worker: attach to the target thread, set the modifier bits in its keyboard
/// state, signal ready; on `done` restore the saved state and detach. Ported from
/// `attach_begin` (S2: ~0.4 ms attach, ~60 ms total, no `GetAsyncKeyState` change).
fn attach_begin(target_tid: u32, mods: Vec<usize>) -> Result<Attached, AttachFail> {
    let (rdy_tx, rdy_rx) = mpsc::channel::<Result<(), AttachFail>>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let (fin_tx, fin_rx) = mpsc::channel::<bool>();
    let spawned = std::thread::Builder::new()
        .name("wb-attach".into())
        .spawn(move || {
            // SAFETY: plain Win32 calls with valid buffers; the attach is always undone below.
            unsafe {
                let wtid = GetCurrentThreadId();
                if !AttachThreadInput(wtid, target_tid, true).as_bool() {
                    let _ = rdy_tx.send(Err(AttachFail::Attach));
                    return;
                }
                let mut saved = [0u8; 256];
                let g = GetKeyboardState(&mut saved);
                let mut st = saved;
                for v in &mods {
                    st[*v & 0xFF] |= 0x80;
                }
                let s = SetKeyboardState(&st);
                let _ = rdy_tx.send(if g.is_ok() && s.is_ok() {
                    Ok(())
                } else {
                    Err(AttachFail::State)
                });
                // Wait for the caller (a bit more than the hold), then always restore.
                let _ = done_rx.recv_timeout(Duration::from_millis(400));
                let restored = SetKeyboardState(&saved).is_ok();
                let detached = AttachThreadInput(wtid, target_tid, false).as_bool();
                let _ = fin_tx.send(restored && detached);
            }
        });
    if spawned.is_err() {
        return Err(AttachFail::Attach);
    }
    match rdy_rx.recv_timeout(ATTACH_READY_TIMEOUT) {
        Ok(Ok(())) => Ok(Attached { done_tx, fin_rx }),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(AttachFail::Timeout),
    }
}

// ---------------------------------------------------------------------------------------------
// Effect detection hooks (closed loop, `02 §5`)
// ---------------------------------------------------------------------------------------------

/// What the target looked like before a click, for [`Injector::effect_since`].
#[derive(Clone, Debug, Default)]
pub struct EffectSnapshot {
    focus: isize,
    caret: [i32; 4],
    popups: Vec<isize>,
}

struct PopupScan {
    pid: u32,
    skip: HWND,
    found: Vec<isize>,
}

unsafe extern "system" fn popup_cb(h: HWND, lp: LPARAM) -> BOOL {
    // SAFETY: lp is the `&mut PopupScan` passed by `popups_of`, alive for the whole call.
    let s = unsafe { &mut *(lp.0 as *mut PopupScan) };
    if h != s.skip && pid_of(h) == s.pid && unsafe { IsWindowVisible(h) }.as_bool() {
        s.found.push(h.0 as isize);
    }
    true.into()
}

fn popups_of(pid: u32, skip: HWND) -> Vec<isize> {
    let mut s = PopupScan {
        pid,
        skip,
        found: Vec::new(),
    };
    // SAFETY: the callback only dereferences `lp` during the call; `s` outlives it.
    let _ = unsafe { EnumWindows(Some(popup_cb), LPARAM(std::ptr::from_mut(&mut s) as isize)) };
    s.found
}

// ---------------------------------------------------------------------------------------------
// Injector
// ---------------------------------------------------------------------------------------------

/// Counters of one injector (types and counts only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InjectStats {
    pub posted: u64,
    pub post_failed: u64,
    pub attach_ok: u64,
    pub attach_skipped_foreground: u64,
    pub attach_failed: u64,
    pub attach_disabled: bool,
}

struct Press {
    button: Button,
    leaf: HWND,
}

/// A press held back until it is known whether it is a click or a drag (Chromium).
struct Deferred {
    button: Button,
    x: i32,
    y: i32,
    at: Instant,
    mk: usize,
}

/// One lease's injector. Not `Sync`: the agent drives it from one worker thread.
pub struct Injector {
    hwnd: HWND,
    pid: u32,
    top_class: String,
    profile: InputProfile,
    ptr: PointerState,
    clicks: ClickTracker,
    wheel_v: WheelAccum,
    wheel_h: WheelAccum,
    start: Instant,
    held_keys: HashSet<u8>,
    last_leaf: Option<HWND>,
    last_move: Option<(HWND, i32, i32)>,
    press: Option<Press>,
    deferred: Option<Deferred>,
    render_cache: Option<(HWND, Instant)>,
    attach_timeouts: u32,
    stats: InjectStats,
    leaf_class: String,
}

impl Injector {
    pub fn new(hwnd: u64, profile: InputProfile) -> Injector {
        let h = to_hwnd(hwnd);
        Injector {
            hwnd: h,
            pid: pid_of(h),
            top_class: class_of(h),
            profile,
            ptr: PointerState::default(),
            clicks: ClickTracker::default(),
            wheel_v: WheelAccum::default(),
            wheel_h: WheelAccum::default(),
            start: Instant::now(),
            held_keys: HashSet::new(),
            last_leaf: None,
            last_move: None,
            press: None,
            deferred: None,
            render_cache: None,
            attach_timeouts: 0,
            stats: InjectStats::default(),
            leaf_class: String::new(),
        }
    }

    pub fn profile(&self) -> InputProfile {
        self.profile
    }

    /// Replace the routes (after an escalation).
    pub fn set_profile(&mut self, p: InputProfile) {
        self.profile = p;
    }

    pub fn stats(&self) -> InjectStats {
        self.stats
    }

    /// Screen point a wheel at source pixel `(x, y)` would be posted with (`None` if the window
    /// vanished or the point is outside the client area).
    pub fn wheel_screen_point(&self, x: u32, y: u32) -> Option<(i32, i32)> {
        let g = geometry_of(self.hwnd)?;
        let (cx, cy) = router::source_to_client(x, y, g.client_origin);
        router::in_client(cx, cy, g.client_size.0, g.client_size.1)
            .then_some((g.client_screen.0 + cx, g.client_screen.1 + cy))
    }

    /// Class of the leaf the last pointer button press was posted to (empty before the first).
    pub fn leaf_class(&self) -> &str {
        &self.leaf_class
    }

    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn post(&mut self, h: HWND, m: u32, wp: usize, lp: isize) -> bool {
        // SAFETY: PostMessageW never blocks; a dead window just makes it fail.
        let ok = unsafe { PostMessageW(Some(h), m, WPARAM(wp), LPARAM(lp)) }.is_ok();
        if ok {
            self.stats.posted += 1;
        } else {
            self.stats.post_failed += 1;
        }
        ok
    }

    // -- target resolution --------------------------------------------------------------

    fn render_child(&mut self) -> Option<HWND> {
        if let Some((h, t)) = self.render_cache
            && t.elapsed() < Duration::from_millis(500)
            && is_window(h)
        {
            return Some(h);
        }
        // Visible `Chrome_RenderWidgetHostHWND` first (the first match can be a hidden 1x1
        // child, S2), then other render hosts.
        let h = find_class_vis(self.hwnd, "chrome_renderwidgethosthwnd", true)
            .or_else(|| find_class_vis(self.hwnd, "intermediate d3d window", true))?;
        self.render_cache = Some((h, Instant::now()));
        Some(h)
    }

    /// Target window and its client coordinates for a pointer event at top-level client
    /// `(cx, cy)`. `None` = route is `ViewOnly`/`MicroWarp`.
    fn resolve_pointer(&mut self, route: Route, cx: i32, cy: i32) -> Option<(HWND, i32, i32)> {
        let root = self.hwnd;
        Some(match route {
            Route::TopLevel | Route::Focus => (root, cx, cy),
            Route::Descent => descend(root, cx, cy),
            Route::RenderChild => match self.render_child() {
                Some(t) => {
                    let (x, y) = map_to(root, t, cx, cy);
                    (t, x, y)
                }
                None => (root, cx, cy),
            },
            Route::InputSite => match find_class(root, "inputsite") {
                Some(t) => {
                    let (x, y) = map_to(root, t, cx, cy);
                    (t, x, y)
                }
                None => (root, cx, cy),
            },
            Route::MicroWarp | Route::ViewOnly => return None,
        })
    }

    fn key_target(&mut self, route: Route) -> Option<HWND> {
        Some(match route {
            Route::Focus | Route::Descent => focus_of(self.hwnd).unwrap_or(self.hwnd),
            Route::TopLevel => self.hwnd,
            Route::RenderChild => self.render_child().unwrap_or(self.hwnd),
            Route::InputSite => find_class(self.hwnd, "inputsite").unwrap_or(self.hwnd),
            Route::MicroWarp | Route::ViewOnly => return None,
        })
    }

    /// DPI virtualisation for a target that is not per-monitor aware (`02 §4`).
    fn dpi(&self) -> (u32, u32) {
        let aw = dpi_awareness_of(self.hwnd);
        if aw >= 2 {
            return (1, 1);
        }
        // SAFETY: plain queries.
        let mon = unsafe {
            let m = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
            let (mut x, mut y) = (96u32, 96u32);
            if GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut x, &mut y).is_err() {
                x = 96;
            }
            x
        };
        // SAFETY: plain query.
        router::dpi_scale(aw, unsafe { GetDpiForSystem() }, mon)
    }

    fn is_chromium_top(&self) -> bool {
        self.profile.mouse == Route::TopLevel && self.top_class == "Chrome_WidgetWin_1"
    }

    /// Does the leaf's class style have `CS_DBLCLKS` (`GetClassLongPtr` works across processes)?
    fn leaf_dblclks(h: HWND) -> bool {
        // SAFETY: plain query.
        unsafe { GetClassLongPtrW(h, GCL_STYLE) as usize & CS_DBLCLKS != 0 }
    }

    // -- the entry point ----------------------------------------------------------------

    /// Injects one event. `Delivered` = posted; `Rejected(..)` = nothing was posted. (The
    /// closed-loop verdicts `NoEffect`/`Escalated` are decided by the caller.)
    pub fn inject(&mut self, ev: &InputEvent) -> InjectOutcome {
        if !is_window(self.hwnd) {
            return InjectOutcome::Rejected(Why::Blocked);
        }
        if let InputEvent::PointerMove { .. }
        | InputEvent::PointerRelative { .. }
        | InputEvent::PointerButton { .. }
        | InputEvent::Wheel { .. }
        | InputEvent::PointerLeave = ev
            && self.profile.route(Kind::of(ev)) == Route::ViewOnly
        {
            return InjectOutcome::Rejected(Why::ViewOnly);
        }
        match ev {
            InputEvent::PointerMove { x, y, buttons } => {
                self.ptr.set_buttons_mask(*buttons);
                self.pointer_move(*x, *y)
            }
            InputEvent::PointerRelative { dx, dy, buttons } => {
                self.ptr.set_buttons_mask(*buttons);
                self.pointer_relative(*dx, *dy)
            }
            InputEvent::PointerButton {
                x,
                y,
                button,
                pressed,
                ..
            } => self.pointer_button(*x, *y, *button, *pressed),
            InputEvent::Wheel {
                x,
                y,
                dx_v120,
                dy_v120,
            } => self.wheel(*x, *y, *dx_v120, *dy_v120),
            InputEvent::PointerLeave => self.pointer_leave(),
            InputEvent::Key {
                hid_usage,
                pressed,
                mods,
                repeat,
            } => self.key(*hid_usage, *pressed, *mods, *repeat),
            InputEvent::Text { utf8 } => self.text(utf8),
        }
    }

    /// Source px -> top-level client px. Outside the client area: rejected, except while a
    /// button is held (a captured drag leaving the window clamps to the edge).
    fn client_point(&mut self, x: u32, y: u32) -> Result<(i32, i32), Why> {
        let g = geometry_of(self.hwnd).ok_or(Why::Blocked)?;
        let (cx, cy) = router::source_to_client(x, y, g.client_origin);
        let (w, h) = g.client_size;
        if router::in_client(cx, cy, w, h) {
            Ok((cx, cy))
        } else if self.ptr.any_button() {
            Ok(router::clamp_client(cx, cy, w, h))
        } else {
            Err(Why::OutOfBounds)
        }
    }

    fn pointer_move(&mut self, x: u32, y: u32) -> InjectOutcome {
        let (cx, cy) = match self.client_point(x, y) {
            Ok(p) => p,
            Err(w) => return InjectOutcome::Rejected(w),
        };
        let route = self.profile.mouse;
        let mk = self.ptr.mk();
        let dpi = self.dpi();
        // A deferred Chromium press becomes a drag once the pointer moves away.
        if let Some(d) = self.deferred.take() {
            if (cx - d.x).abs().max((cy - d.y).abs()) >= DRAG_THRESHOLD {
                self.flush_deferred_as_drag(d, dpi);
            } else {
                self.deferred = Some(d);
                return InjectOutcome::Delivered;
            }
        }
        // While a button is held the pressed window captures the pointer.
        let (leaf, lx, ly) = match &self.press {
            Some(p) => {
                let (lx, ly) = map_to(self.hwnd, p.leaf, cx, cy);
                (p.leaf, lx, ly)
            }
            None => match self.resolve_pointer(route, cx, cy) {
                Some(t) => t,
                None => return InjectOutcome::Rejected(Why::ViewOnly),
            },
        };
        let (lx, ly) = (router::scale_px(lx, dpi), router::scale_px(ly, dpi));
        if self.last_move == Some((leaf, lx, ly)) {
            return InjectOutcome::Delivered;
        }
        self.last_move = Some((leaf, lx, ly));
        self.last_leaf = Some(leaf);
        if self.post(leaf, WM_MOUSEMOVE, mk, router::lparam_xy(lx, ly)) {
            InjectOutcome::Delivered
        } else {
            InjectOutcome::Rejected(Why::Blocked)
        }
    }

    fn pointer_relative(&mut self, dx: i32, dy: i32) -> InjectOutcome {
        let Some(g) = geometry_of(self.hwnd) else {
            return InjectOutcome::Rejected(Why::Blocked);
        };
        let (w, h) = (g.client_size.0.max(1) as i32, g.client_size.1.max(1) as i32);
        let dpi = self.dpi();
        let mk = self.ptr.mk();
        let (leaf, base_x, base_y) = match self.last_move {
            Some((l, lx, ly)) if is_window(l) => (l, lx, ly),
            _ => {
                let (cx, cy) = (w / 2, h / 2);
                match self.resolve_pointer(self.profile.mouse, cx, cy) {
                    Some((l, lx, ly)) => (l, router::scale_px(lx, dpi), router::scale_px(ly, dpi)),
                    None => return InjectOutcome::Rejected(Why::ViewOnly),
                }
            }
        };
        let sw = router::scale_px(w, dpi).max(1);
        let sh = router::scale_px(h, dpi).max(1);
        let nx = (base_x.saturating_add(dx)).rem_euclid(sw);
        let ny = (base_y.saturating_add(dy)).rem_euclid(sh);
        self.last_move = Some((leaf, nx, ny));
        self.last_leaf = Some(leaf);
        if self.post(leaf, WM_MOUSEMOVE, mk, router::lparam_xy(nx, ny)) {
            InjectOutcome::Delivered
        } else {
            InjectOutcome::Rejected(Why::Blocked)
        }
    }

    fn button_msgs(b: Button) -> (u32, u32, u32) {
        match b {
            Button::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK),
            Button::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, WM_RBUTTONDBLCLK),
            Button::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MBUTTONDBLCLK),
            Button::X1 | Button::X2 => (WM_XBUTTONDOWN, WM_XBUTTONUP, WM_XBUTTONDBLCLK),
        }
    }

    /// wParam for a button message: MK flags + (X buttons) which one in the high word.
    fn button_wparam(b: Button, mk: usize) -> usize {
        match b {
            Button::X1 => mk | (1 << 16),
            Button::X2 => mk | (2 << 16),
            _ => mk,
        }
    }

    fn pointer_button(&mut self, x: u32, y: u32, b: Button, pressed: bool) -> InjectOutcome {
        let (cx, cy) = match self.client_point(x, y) {
            Ok(p) => p,
            Err(w) => return InjectOutcome::Rejected(w),
        };
        let dpi = self.dpi();
        let (m_dn, m_up, m_dbl) = Self::button_msgs(b);
        if pressed {
            self.ptr.set_button(b, true);
            let mk = self.ptr.mk();
            if self.is_chromium_top() && self.deferred.is_none() && self.press.is_none() {
                // Click or drag? Decided by the first move or the release.
                self.deferred = Some(Deferred {
                    button: b,
                    x: cx,
                    y: cy,
                    at: Instant::now(),
                    mk,
                });
                return InjectOutcome::Delivered;
            }
            let route = self.profile.mouse;
            let Some((leaf, lx, ly)) = self.resolve_pointer(route, cx, cy) else {
                self.ptr.set_button(b, false);
                return InjectOutcome::Rejected(Why::ViewOnly);
            };
            let ok = self.post_down(leaf, lx, ly, b, mk, (m_dn, m_dbl), dpi);
            self.press = Some(Press { button: b, leaf });
            self.leaf_class = class_of(leaf);
            self.last_leaf = Some(leaf);
            return if ok {
                InjectOutcome::Delivered
            } else {
                InjectOutcome::Rejected(Why::Blocked)
            };
        }
        // Release.
        if let Some(d) = self.deferred.take() {
            // A plain click on the top-level: down (with the hold the viewer actually made, at
            // least 10 ms) then up.
            let route = self.profile.mouse;
            let Some((leaf, lx, ly)) = self.resolve_pointer(route, d.x, d.y) else {
                self.ptr.set_button(b, false);
                return InjectOutcome::Rejected(Why::ViewOnly);
            };
            self.leaf_class = class_of(leaf);
            let ok = self.post_down(leaf, lx, ly, d.button, d.mk, (m_dn, m_dbl), dpi);
            if let Some(rest) = MIN_PRESS.checked_sub(d.at.elapsed()) {
                std::thread::sleep(rest);
            }
            self.ptr.set_button(b, false);
            let mk = self.ptr.mk();
            let (ux, uy) = (router::scale_px(lx, dpi), router::scale_px(ly, dpi));
            let ok2 = self.post(
                leaf,
                m_up,
                Self::button_wparam(b, mk),
                router::lparam_xy(ux, uy),
            );
            self.last_leaf = Some(leaf);
            return if ok && ok2 {
                InjectOutcome::Delivered
            } else {
                InjectOutcome::Rejected(Why::Blocked)
            };
        }
        self.ptr.set_button(b, false);
        let mk = self.ptr.mk();
        let leaf = match self.press.take() {
            Some(p) if p.button == b => p.leaf,
            other => {
                // A release without a press we know of (e.g. after a recovered stream): post to
                // the window under the pointer.
                let held = other;
                if held.is_some() {
                    self.press = held;
                }
                let route = self.profile.mouse;
                match self.resolve_pointer(route, cx, cy) {
                    Some((l, _, _)) => l,
                    None => return InjectOutcome::Rejected(Why::ViewOnly),
                }
            }
        };
        let (lx, ly) = map_to(self.hwnd, leaf, cx, cy);
        let (lx, ly) = (router::scale_px(lx, dpi), router::scale_px(ly, dpi));
        // Another button still held keeps the capture.
        if self.ptr.any_button() && self.press.is_none() {
            self.press = Some(Press { button: b, leaf });
        }
        if self.post(
            leaf,
            m_up,
            Self::button_wparam(b, mk),
            router::lparam_xy(lx, ly),
        ) {
            InjectOutcome::Delivered
        } else {
            InjectOutcome::Rejected(Why::Blocked)
        }
    }

    /// Posts a hover move (if the pointer was elsewhere) and the button-down message; a second
    /// down in the double-click time and rectangle on a `CS_DBLCLKS` leaf becomes
    /// `WM_xBUTTONDBLCLK`. `lx, ly` are leaf coordinates before DPI scaling.
    #[allow(clippy::too_many_arguments)]
    fn post_down(
        &mut self,
        leaf: HWND,
        lx: i32,
        ly: i32,
        b: Button,
        mk: usize,
        (m_dn, m_dbl): (u32, u32),
        dpi: (u32, u32),
    ) -> bool {
        let (sx, sy) = (router::scale_px(lx, dpi), router::scale_px(ly, dpi));
        let lp = router::lparam_xy(sx, sy);
        if self.last_move != Some((leaf, sx, sy)) {
            self.last_move = Some((leaf, sx, sy));
            self.post(leaf, WM_MOUSEMOVE, mk & !router::mk_of_button(b), lp);
        }
        // SAFETY: plain queries.
        let (dbl_time, rect) = unsafe {
            (
                u64::from(GetDoubleClickTime()),
                (
                    GetSystemMetrics(SM_CXDOUBLECLK),
                    GetSystemMetrics(SM_CYDOUBLECLK),
                ),
            )
        };
        let is_dbl = self.clicks.on_down(
            (b, self.now_ms()),
            (sx, sy),
            (dbl_time, rect),
            Self::leaf_dblclks(leaf),
        );
        self.post(
            leaf,
            if is_dbl { m_dbl } else { m_dn },
            Self::button_wparam(b, mk),
            lp,
        )
    }

    /// The pointer moved away from a Chromium press: the drag goes to the visible render child
    /// (S2): its press at the original point, then the moves.
    fn flush_deferred_as_drag(&mut self, d: Deferred, dpi: (u32, u32)) {
        let leaf = self.render_child().unwrap_or(self.hwnd);
        let (lx, ly) = map_to(self.hwnd, leaf, d.x, d.y);
        let (m_dn, _, m_dbl) = Self::button_msgs(d.button);
        self.leaf_class = class_of(leaf);
        self.post_down(leaf, lx, ly, d.button, d.mk, (m_dn, m_dbl), dpi);
        self.press = Some(Press {
            button: d.button,
            leaf,
        });
        self.last_leaf = Some(leaf);
    }

    fn wheel(&mut self, x: u32, y: u32, dx: i32, dy: i32) -> InjectOutcome {
        let Some(g) = geometry_of(self.hwnd) else {
            return InjectOutcome::Rejected(Why::Blocked);
        };
        let (cx, cy) = router::source_to_client(x, y, g.client_origin);
        if !router::in_client(cx, cy, g.client_size.0, g.client_size.1) {
            return InjectOutcome::Rejected(Why::OutOfBounds);
        }
        let route = self.profile.wheel;
        let Some((leaf, _, _)) = self.resolve_pointer(route, cx, cy) else {
            return InjectOutcome::Rejected(Why::ViewOnly);
        };
        // lParam = screen coordinates from the window's CURRENT position (`02 §4`).
        let dpi = self.dpi();
        let sx = router::scale_px(g.client_screen.0 + cx, dpi);
        let sy = router::scale_px(g.client_screen.1 + cy, dpi);
        let lp = router::lparam_xy(sx, sy);
        let mk = self.ptr.mk();
        let now = self.now_ms();
        let mut ok = true;
        for d in self.wheel_v.push(dy, now) {
            ok &= self.post(leaf, WM_MOUSEWHEEL, ((d as u16 as usize) << 16) | mk, lp);
        }
        for d in self.wheel_h.push(dx, now) {
            ok &= self.post(leaf, WM_MOUSEHWHEEL, ((d as u16 as usize) << 16) | mk, lp);
        }
        if ok {
            InjectOutcome::Delivered
        } else {
            InjectOutcome::Rejected(Why::Blocked)
        }
    }

    fn pointer_leave(&mut self) -> InjectOutcome {
        self.deferred = None;
        self.last_move = None;
        match self.last_leaf.take() {
            Some(leaf) if is_window(leaf) => {
                if self.post(leaf, WM_MOUSELEAVE, 0, 0) {
                    InjectOutcome::Delivered
                } else {
                    InjectOutcome::Rejected(Why::Blocked)
                }
            }
            _ => InjectOutcome::Delivered,
        }
    }

    fn key(&mut self, hid: u16, pressed: bool, mods: Mods, repeat: bool) -> InjectOutcome {
        let Some(info) = router::hid_key(hid) else {
            return InjectOutcome::Rejected(Why::Blocked);
        };
        // The Windows key is never forwarded (it would be a shell shortcut, not app input).
        if matches!(info.vk, router::VK_LWIN | router::VK_RWIN) {
            return InjectOutcome::Rejected(Why::Blocked);
        }
        self.ptr.set_mods(mods);
        let Some(target) = self.key_target(self.profile.key) else {
            return InjectOutcome::Rejected(Why::ViewOnly);
        };
        let vk = info.vk;
        let repeat = repeat || (pressed && self.held_keys.contains(&vk));
        if pressed {
            self.held_keys.insert(vk);
        } else {
            self.held_keys.remove(&vk);
        }
        // The message wParam carries the generic modifier VK; the L/R distinction is the scan
        // code + extended bit.
        // SAFETY: plain query.
        let scan = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) } & 0xFF;
        let wvk = match vk {
            router::VK_LSHIFT | router::VK_RSHIFT => router::VK_SHIFT,
            router::VK_LCONTROL | router::VK_RCONTROL => router::VK_CONTROL,
            router::VK_LMENU | router::VK_RMENU => router::VK_MENU,
            v => v,
        };
        let is_alt = wvk == router::VK_MENU;
        let alt_held = mods.contains(Mods::ALT) || (is_alt && pressed);
        let sys = router::is_sys_key(wvk, mods.contains(Mods::ALT));
        let alt_context = if is_alt { pressed } else { alt_held };
        let lp = router::key_lparam(scan, info.extended, pressed, repeat, alt_context);
        let msg = match (sys, pressed) {
            (true, true) => WM_SYSKEYDOWN,
            (true, false) => WM_SYSKEYUP,
            (false, true) => WM_KEYDOWN,
            (false, false) => WM_KEYUP,
        };
        let want_mods = !router::is_modifier_vk(vk)
            && !mods.difference(Mods::META).is_empty()
            && self.profile.modifier == ModifierMode::Attach;
        let attached = if want_mods {
            self.attach(target, router::mod_vks(mods))
        } else {
            None
        };
        let ok = self.post(target, msg, usize::from(wvk), lp);
        if let Some(a) = attached {
            // Keep the borrowed state until the target thread has dequeued the message.
            std::thread::sleep(ATTACH_HOLD);
            let _ = a.done_tx.send(());
            let _ = a.fin_rx.recv_timeout(Duration::from_millis(500));
        }
        if ok {
            InjectOutcome::Delivered
        } else {
            InjectOutcome::Rejected(Why::Blocked)
        }
    }

    fn attach(&mut self, target: HWND, vks: Vec<usize>) -> Option<Attached> {
        if self.attach_timeouts >= ATTACH_GIVE_UP {
            self.stats.attach_disabled = true;
            return None;
        }
        let tid = thread_of(target);
        // SAFETY: plain queries.
        let fg_tid = unsafe { thread_of(GetForegroundWindow()) };
        if tid == fg_tid || tid == unsafe { GetCurrentThreadId() } {
            // Shared input queue: it would change the user's real key state.
            self.stats.attach_skipped_foreground += 1;
            return None;
        }
        match attach_begin(tid, vks) {
            Ok(a) => {
                self.attach_timeouts = 0;
                self.stats.attach_ok += 1;
                Some(a)
            }
            Err(e) => {
                self.stats.attach_failed += 1;
                if e == AttachFail::Timeout {
                    self.attach_timeouts += 1;
                }
                None
            }
        }
    }

    fn text(&mut self, utf8: &str) -> InjectOutcome {
        let units = router::text_units(utf8);
        if units.len() > MAX_TEXT_UNITS {
            return InjectOutcome::Rejected(Why::RateLimited);
        }
        let Some(target) = self.key_target(self.profile.text) else {
            return InjectOutcome::Rejected(Why::ViewOnly);
        };
        let mut all = true;
        for u in &units {
            // Scan code for plain ASCII like the S2 probe; 0 otherwise. Never VK_PACKET, never
            // the printable key's WM_KEYDOWN (the target's TranslateMessage would double it).
            let mut sc = 0u32;
            if *u < 128 {
                // SAFETY: plain layout queries.
                unsafe {
                    let vks = VkKeyScanW(*u);
                    if vks != -1 {
                        sc = MapVirtualKeyW((vks & 0xFF) as u32, MAPVK_VK_TO_VSC) & 0xFF;
                    }
                }
            }
            all &= self.post(
                target,
                WM_CHAR,
                usize::from(*u),
                (1 | (sc << 16)) as i32 as isize,
            );
        }
        if all {
            InjectOutcome::Delivered
        } else {
            InjectOutcome::Rejected(Why::Blocked)
        }
    }

    // -- closed loop --------------------------------------------------------------------

    /// State to compare against after a click: focus, caret rectangle, the target process's
    /// visible top-level windows.
    pub fn snapshot(&self) -> EffectSnapshot {
        let mut gi = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: valid struct with cbSize set.
        let ok = unsafe { GetGUIThreadInfo(thread_of(self.hwnd), &mut gi) }.is_ok();
        EffectSnapshot {
            focus: if ok { gi.hwndFocus.0 as isize } else { 0 },
            caret: if ok {
                [
                    gi.rcCaret.left,
                    gi.rcCaret.top,
                    gi.rcCaret.right,
                    gi.rcCaret.bottom,
                ]
            } else {
                [0; 4]
            },
            popups: popups_of(self.pid, self.hwnd),
        }
    }

    /// Did focus, the caret rectangle change, or a new visible top-level window of the target
    /// process appear since `before`? (The dirty-tile signal is the agent's.)
    pub fn effect_since(&self, before: &EffectSnapshot) -> bool {
        let now = self.snapshot();
        now.focus != before.focus
            || now.caret != before.caret
            || now.popups.iter().any(|p| !before.popups.contains(p))
    }
}

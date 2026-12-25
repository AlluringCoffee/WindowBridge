//! Windows side of the software KVM: the mouse and keyboard hooks.
//!
//! One dedicated thread (per-monitor-DPI-aware, with a message loop) installs `WH_MOUSE_LL` and
//! `WH_KEYBOARD_LL`, runs the pure state machine [`wb_core::kvm::Kvm`] inline in the hook
//! callbacks and hands the resulting [`KvmEvent`]s to a sink (the caller pushes them into a
//! channel). The callbacks never block, never allocate on the hot path beyond the state machine's
//! tiny vectors and never log: Windows silently removes a low-level hook that is too slow
//! (`LowLevelHooksTimeout`).
//!
//! **Nothing in this module installs a hook except [`KvmCapture::start`]**, which the agent calls
//! only with `--kvm`. The translation helpers are pure and unit-tested without a desktop.
//!
//! Events flagged as injected (`LLMHF_INJECTED`, `LLKHF_INJECTED`, also the lower-integrity
//! variants) are passed to the state machine as such and are never handled: WindowBridge injects
//! input on this machine itself (PiP interaction) and handling those would form a loop.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wb_core::input_router::{hid_from_key, hid_key};
use wb_core::kvm::{
    Action, KeyIn, Kvm, KvmConfig, KvmTuning, MeshHop, MeshPeer, MouseIn, MouseKind, PauseReason,
    Probe, Rect, Verdict,
};
use wb_proto::{Button, Edge, KvmEvent, Mods};
use windows::Win32::Foundation::{CloseHandle, HINSTANCE, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput,
    VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, CallNextHookEx, DispatchMessageW, GetClipCursor, GetCursorInfo,
    GetCursorPos, GetMessageW, GetSystemMetrics, HHOOK, KBDLLHOOKSTRUCT, KillTimer, MSG,
    MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SetCursorPos, SetTimer,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP,
    WM_QUIT, WM_TIMER,
};

/// Receives the events to send to the peer (`(target_peer_id, event)`). Called on the hook thread: must not block.
pub type KvmSink = Arc<dyn Fn(KvmEvent) + Send + Sync>;
pub type TargetedKvmSink = Arc<dyn Fn(Option<u64>, KvmEvent) + Send + Sync>;

/// Commands from the agent to the hook thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KvmCmd {
    /// The peer on `edge` of this desktop can take input (`width == 0`: withdrawn).
    PeerReady {
        edge: Edge,
        width: u32,
        height: u32,
        absolute: bool,
    },
    /// Multi-peer 2D mesh update.
    SetMesh {
        peers: Vec<MeshPeer>,
        hops: Vec<MeshHop>,
    },
    /// Edge-crossing tuning (dead corners, crossing delay).
    SetTuning(KvmTuning),
    /// Jump virtual cursor directly to `peer_id`.
    JumpToPeer { peer_id: u64 },
    /// Jump virtual cursor back to local screen centre.
    JumpHome,
    /// Emergency panic: release everything and return local.
    Panic,
    /// The control connection to the peer is gone.
    LinkDown,
    /// Add (`on`) or remove a pause reason.
    Pause { reason: PauseReason, on: bool },
}

struct Shared {
    queue: Mutex<Vec<KvmCmd>>,
    remote: AtomicBool,
    active_peer: AtomicU64,
    last_local_ms: AtomicU64,
    capture_refusals: AtomicU64,
    stale_keys_dropped: AtomicU64,
    mods_resynced: AtomicU64,
    thread_id: AtomicU32,
}

// ---------------------------------------------------------------------------------------------
// Pure translation (unit-tested)
// ---------------------------------------------------------------------------------------------

const WM_KEYDOWN: u32 = 0x0100;
const WM_KEYUP: u32 = 0x0101;
const WM_SYSKEYDOWN: u32 = 0x0104;
const WM_SYSKEYUP: u32 = 0x0105;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_RBUTTONDOWN: u32 = 0x0204;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_MBUTTONDOWN: u32 = 0x0207;
const WM_MBUTTONUP: u32 = 0x0208;
const WM_MOUSEWHEEL: u32 = 0x020A;
const WM_XBUTTONDOWN: u32 = 0x020B;
const WM_XBUTTONUP: u32 = 0x020C;
const WM_MOUSEHWHEEL: u32 = 0x020E;

/// `LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED`.
const LLMHF_ANY_INJECTED: u32 = 0x01 | 0x02;
const LLKHF_EXTENDED: u32 = 0x01;
/// `LLKHF_LOWER_IL_INJECTED | LLKHF_INJECTED`.
const LLKHF_ANY_INJECTED: u32 = 0x02 | 0x10;

/// A `WH_MOUSE_LL` message as a state machine input; `None` for messages we do not model
/// (non-client moves etc.: they pass untouched).
fn translate_mouse(msg: u32, x: i32, y: i32, mouse_data: u32, flags: u32) -> Option<MouseIn> {
    let hi = (mouse_data >> 16) as u16;
    let button = |b, pressed| MouseKind::Button { button: b, pressed };
    let kind = match msg {
        WM_MOUSEMOVE => MouseKind::Move,
        WM_LBUTTONDOWN => button(Button::Left, true),
        WM_LBUTTONUP => button(Button::Left, false),
        WM_RBUTTONDOWN => button(Button::Right, true),
        WM_RBUTTONUP => button(Button::Right, false),
        WM_MBUTTONDOWN => button(Button::Middle, true),
        WM_MBUTTONUP => button(Button::Middle, false),
        WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let b = match hi {
                1 => Button::X1,
                2 => Button::X2,
                _ => return None,
            };
            button(b, msg == WM_XBUTTONDOWN)
        }
        WM_MOUSEWHEEL => MouseKind::Wheel {
            dx_v120: 0,
            dy_v120: i32::from(hi as i16),
        },
        WM_MOUSEHWHEEL => MouseKind::Wheel {
            dx_v120: i32::from(hi as i16),
            dy_v120: 0,
        },
        _ => return None,
    };
    Some(MouseIn {
        x,
        y,
        injected: flags & LLMHF_ANY_INJECTED != 0,
        kind,
    })
}

/// A `WH_KEYBOARD_LL` message as a state machine input (`hid == 0` for keys without a usage).
fn translate_key(msg: u32, vk: u32, scan: u32, flags: u32) -> Option<KeyIn> {
    let pressed = match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return None,
    };
    let hid = u8::try_from(vk)
        .ok()
        .and_then(|vk| hid_from_key(vk, scan as u8, flags & LLKHF_EXTENDED != 0))
        .unwrap_or(0);
    Some(KeyIn {
        hid,
        pressed,
        injected: flags & LLKHF_ANY_INJECTED != 0,
    })
}

/// Has another program captured the mouse? `clip`: the rectangle `GetClipCursor` reports;
/// `hidden`: the cursor is not showing. Either means a game or app owns the mouse.
fn captured_from(clip: Rect, desktop: Rect, hidden: bool) -> bool {
    hidden
        || clip.left > desktop.left
        || clip.top > desktop.top
        || clip.right < desktop.right
        || clip.bottom < desktop.bottom
}

/// Two cheap queries; called only when a crossing would happen.
fn cursor_captured() -> bool {
    let mut r = RECT::default();
    let mut ci = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: valid out pointers; `cbSize` set.
    let (clip_ok, info_ok) = unsafe {
        (
            GetClipCursor(&mut r).is_ok(),
            GetCursorInfo(&mut ci).is_ok(),
        )
    };
    let hidden = info_ok && (ci.flags.0 & CURSOR_SHOWING.0) == 0;
    let clip = if clip_ok {
        Rect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    } else {
        virtual_desktop()
    };
    captured_from(clip, virtual_desktop(), hidden)
}

/// Physical key state for the crossing logic: `GetAsyncKeyState` on the VK of a HID usage.
struct WinProbe;

impl Probe for WinProbe {
    fn captured(&mut self) -> bool {
        cursor_captured()
    }
    fn key_down(&mut self, hid: u16) -> Option<bool> {
        let vk = hid_key(hid)?.vk;
        // SAFETY: plain query.
        let st = unsafe { GetAsyncKeyState(i32::from(vk)) };
        Some(st as u16 & 0x8000 != 0)
    }
}

/// Make Windows see a key event (a modifier that was held on the peer's side). Injected events
/// are ignored by our own hook (`LLKHF_INJECTED`).
fn inject_key(hid: u16, pressed: bool) {
    let Some(k) = hid_key(hid) else { return };
    let vk = u32::from(k.vk);
    // SAFETY: plain query.
    let scan = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC) } as u16;
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if k.extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !pressed {
        flags |= KEYEVENTF_KEYUP;
    }
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(k.vk.into()),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    // SAFETY: one valid INPUT; the size is that of the struct.
    unsafe {
        SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

/// File names of all running processes (a toolhelp snapshot; no process handle is opened).
pub fn process_names() -> Vec<String> {
    let mut out = Vec::new();
    // SAFETY: snapshot handle is closed below; the entry struct has `dwSize` set.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let n = e
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(e.szExeFile.len());
            out.push(String::from_utf16_lossy(&e.szExeFile[..n]));
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// Zero-allocation process scan for other KVM clients/servers (for background maintenance).
pub fn scan_kvm_peers() -> (Option<String>, Option<&'static str>) {
    let mut client: Option<String> = None;
    let mut server: Option<&'static str> = None;
    // SAFETY: snapshot handle is closed below; the entry struct has `dwSize` set.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return (client, server);
        };
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        let mut buf = [0u8; 64];
        while ok {
            let n = e
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(e.szExeFile.len());
            if n > 0 && n <= buf.len() && e.szExeFile[..n].iter().all(|&c| c < 0x80) {
                for (i, &c) in e.szExeFile[..n].iter().enumerate() {
                    buf[i] = c as u8;
                }
                if let Ok(name) = std::str::from_utf8(&buf[..n]) {
                    if client.is_none() && wb_core::kvm_peers::windows_client(name).is_some() {
                        client = Some(name.to_owned());
                    }
                    if server.is_none()
                        && let Some(s) = wb_core::kvm_peers::windows_server(name)
                    {
                        server = Some(s);
                    }
                    if client.is_some() && server.is_some() {
                        break;
                    }
                }
            }
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    (client, server)
}

// ---------------------------------------------------------------------------------------------
// Hook thread state
// ---------------------------------------------------------------------------------------------

struct Ctx {
    kvm: Kvm,
    start: Instant,
    desktop_checked_ms: u64,
    timer: usize,
}

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
    static OUT: RefCell<Option<(TargetedKvmSink, Arc<Shared>)>> = const { RefCell::new(None) };
}

const TIMER_MS: u32 = 10;

fn virtual_desktop() -> Rect {
    // SAFETY: plain metric queries.
    unsafe {
        let l = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let t = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        Rect {
            left: l,
            top: t,
            right: l + w,
            bottom: t + h,
        }
    }
}

/// Run `f` on the state machine (never re-entrantly: a failed borrow means "pass"), then carry out
/// its actions outside the borrow. Returns the verdict.
fn with_kvm(f: impl FnOnce(&mut Kvm, u64) -> Verdict) -> Verdict {
    let step = CTX.with(|c| {
        let mut g = c.try_borrow_mut().ok()?;
        let ctx = g.as_mut()?;
        let now = ctx.start.elapsed().as_millis() as u64;
        if now.saturating_sub(ctx.desktop_checked_ms) >= 1000 {
            ctx.desktop_checked_ms = now;
            ctx.kvm.set_desktop(virtual_desktop());
        }
        let v = f(&mut ctx.kvm, now);
        let acts = ctx.kvm.take_targeted_actions();
        let remote = ctx.kvm.is_remote();
        let active_peer = ctx.kvm.active_peer_id().unwrap_or(0);
        let park = ctx.kvm.park_point();
        let refusals = ctx.kvm.capture_refusals();
        let stale = ctx.kvm.stale_keys_dropped();
        let resynced = ctx.kvm.mods_resynced();
        // The tick timer only runs while Remote.
        if remote && ctx.timer == 0 {
            // SAFETY: thread timer (no window): WM_TIMER is posted to this thread's queue.
            ctx.timer = unsafe { SetTimer(None, 0, TIMER_MS, None) };
        } else if !remote && ctx.timer != 0 {
            // SAFETY: the id came from SetTimer above.
            unsafe {
                let _ = KillTimer(None, ctx.timer);
            }
            ctx.timer = 0;
        }
        Some((
            v,
            acts,
            remote,
            active_peer,
            now,
            park,
            refusals,
            stale,
            resynced,
        ))
    });
    let Some((v, acts, remote, active_peer, now, _park, refusals, stale, resynced)) = step else {
        return Verdict::Pass;
    };
    OUT.with(|o| {
        if let Some((sink, shared)) = o.borrow().as_ref() {
            shared.remote.store(remote, Ordering::Relaxed);
            shared.active_peer.store(active_peer, Ordering::Relaxed);
            if !remote {
                shared.last_local_ms.store(now, Ordering::Relaxed);
            }
            shared.capture_refusals.store(refusals, Ordering::Relaxed);
            shared.stale_keys_dropped.store(stale, Ordering::Relaxed);
            shared.mods_resynced.store(resynced, Ordering::Relaxed);
            let mut park_failed = false;
            for (target, a) in acts {
                match a {
                    Action::Send(ev) => sink(target, ev),
                    Action::InjectKey { hid, pressed } => inject_key(hid, pressed),
                    Action::Park { x, y } => {
                        // SAFETY: plain call.
                        if unsafe { SetCursorPos(x, y) }.is_err() {
                            park_failed = true;
                        }
                    }
                    Action::Restore { x, y } => {
                        // SAFETY: plain call.
                        unsafe {
                            let _ = SetCursorPos(x, y);
                        }
                    }
                }
            }
            if park_failed {
                CTX.with(|c| {
                    if let Ok(mut g) = c.try_borrow_mut()
                        && let Some(ctx) = g.as_mut()
                    {
                        ctx.kvm.panic_release();
                    }
                });
            }
        }
    });
    v
}

unsafe extern "system" fn mouse_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 && lp.0 != 0 {
        // SAFETY: for HC_ACTION `lParam` points at an MSLLHOOKSTRUCT valid for this call.
        let info = unsafe { &*(lp.0 as *const MSLLHOOKSTRUCT) };
        if let Some(ev) = translate_mouse(
            wp.0 as u32,
            info.pt.x,
            info.pt.y,
            info.mouseData,
            info.flags,
        ) && with_kvm(|k, now| k.mouse_probed(now, ev, &mut WinProbe)) == Verdict::Swallow
        {
            return LRESULT(1);
        }
    }
    // SAFETY: forwarding the hook call unchanged.
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

unsafe extern "system" fn keyboard_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 && lp.0 != 0 {
        // SAFETY: for HC_ACTION `lParam` points at a KBDLLHOOKSTRUCT valid for this call.
        let info = unsafe { &*(lp.0 as *const KBDLLHOOKSTRUCT) };
        if let Some(ev) = translate_key(wp.0 as u32, info.vkCode, info.scanCode, info.flags.0)
            && with_kvm(|k, now| k.key(now, ev)) == Verdict::Swallow
        {
            return LRESULT(1);
        }
    }
    // SAFETY: forwarding the hook call unchanged.
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

fn drain_commands() {
    let cmds = OUT.with(|o| {
        o.borrow()
            .as_ref()
            .map(|(_, s)| std::mem::take(&mut *s.queue.lock().unwrap_or_else(|e| e.into_inner())))
            .unwrap_or_default()
    });
    for c in cmds {
        with_kvm(|k, now| {
            match c {
                KvmCmd::PeerReady {
                    edge,
                    width,
                    height,
                    absolute,
                } => k.peer_ready(edge, width, height, absolute),
                KvmCmd::SetMesh { peers, hops } => k.set_mesh(peers, hops),
                KvmCmd::SetTuning(t) => k.set_tuning(t),
                KvmCmd::JumpToPeer { peer_id } => {
                    let _ = k.jump_to_peer(now, peer_id, &mut WinProbe);
                }
                KvmCmd::JumpHome => k.jump_home(),
                KvmCmd::Panic => k.panic_release(),
                KvmCmd::LinkDown => k.link_down(),
                KvmCmd::Pause { reason, on } => k.set_pause(reason, on),
            }
            Verdict::Pass
        });
    }
}

fn on_timer() {
    let park = CTX.with(|c| {
        let g = c.try_borrow().ok()?;
        let ctx = g.as_ref()?;
        ctx.kvm.is_remote().then(|| ctx.kvm.park_point())
    });
    with_kvm(|k, now| {
        k.tick(now);
        Verdict::Pass
    });
    // Keep the real cursor on the park point: whatever moved it must not shift the deltas.
    if let Some((px, py)) = park {
        let mut p = POINT::default();
        // SAFETY: plain calls with a valid out pointer.
        unsafe {
            if GetCursorPos(&mut p).is_ok() && (p.x != px || p.y != py) {
                let _ = SetCursorPos(px, py);
            }
        }
    }
}

fn hook_thread(
    mods: Mods,
    sink: TargetedKvmSink,
    shared: Arc<Shared>,
    ready: std::sync::mpsc::Sender<Result<(), String>>,
) {
    // SAFETY: thread-local setting; the process is already per-monitor aware.
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    // Make sure this thread has a message queue before anyone posts to it.
    let mut msg = MSG::default();
    // SAFETY: valid out pointer.
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
    let hinst: HINSTANCE = match unsafe { GetModuleHandleW(None) } {
        Ok(h) => h.into(),
        Err(e) => {
            let _ = ready.send(Err(format!("GetModuleHandleW: {e}")));
            return;
        }
    };
    CTX.with(|c| {
        *c.borrow_mut() = Some(Ctx {
            kvm: Kvm::new(KvmConfig { release_mods: mods }, virtual_desktop()),
            start: Instant::now(),
            desktop_checked_ms: 0,
            timer: 0,
        });
    });
    OUT.with(|o| *o.borrow_mut() = Some((sink, shared.clone())));
    // SAFETY: valid hook procedures with the right signature; module handle of this process.
    let mouse: HHOOK =
        match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(hinst), 0) } {
            Ok(h) => h,
            Err(e) => {
                let _ = ready.send(Err(format!("SetWindowsHookEx(WH_MOUSE_LL): {e}")));
                return;
            }
        };
    // SAFETY: as above.
    let keyboard: HHOOK =
        match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(hinst), 0) } {
            Ok(h) => h,
            Err(e) => {
                // SAFETY: the handle was just returned by SetWindowsHookExW.
                unsafe {
                    let _ = UnhookWindowsHookEx(mouse);
                }
                let _ = ready.send(Err(format!("SetWindowsHookEx(WH_KEYBOARD_LL): {e}")));
                return;
            }
        };
    // SAFETY: trivial query.
    shared
        .thread_id
        .store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
    let _ = ready.send(Ok(()));

    loop {
        // SAFETY: valid out pointer; this thread owns the queue.
        let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if r.0 <= 0 {
            break;
        }
        match msg.message {
            WM_APP => drain_commands(),
            WM_TIMER => on_timer(),
            _ => {
                // SAFETY: plain message dispatch.
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }

    // Shutdown: come back to Local (cursor restored to the centre), then unhook.
    with_kvm(|k, _| {
        k.link_down();
        Verdict::Pass
    });
    CTX.with(|c| {
        if let Some(ctx) = c.borrow_mut().take()
            && ctx.timer != 0
        {
            // SAFETY: the id came from SetTimer.
            unsafe {
                let _ = KillTimer(None, ctx.timer);
            }
        }
    });
    // SAFETY: handles from SetWindowsHookExW on this thread.
    unsafe {
        let _ = UnhookWindowsHookEx(keyboard);
        let _ = UnhookWindowsHookEx(mouse);
    }
    shared.remote.store(false, Ordering::Relaxed);
}

/// The running hooks. Dropping it unhooks (and returns the cursor to Local if it was Remote).
pub struct KvmCapture {
    shared: Arc<Shared>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl KvmCapture {
    /// Install the hooks. `release_mods` + `End` returns to Local; `sink` receives the events for
    /// the peer.
    pub fn start(release_mods: Mods, sink: KvmSink) -> Result<KvmCapture, String> {
        Self::start_targeted(release_mods, Arc::new(move |_peer, ev| sink(ev)))
    }

    /// Install the hooks with multi-peer targeting (`target_peer_id` is `Some(id)` in mesh mode).
    pub fn start_targeted(release_mods: Mods, sink: TargetedKvmSink) -> Result<KvmCapture, String> {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Vec::new()),
            remote: AtomicBool::new(false),
            active_peer: AtomicU64::new(0),
            last_local_ms: AtomicU64::new(0),
            capture_refusals: AtomicU64::new(0),
            stale_keys_dropped: AtomicU64::new(0),
            mods_resynced: AtomicU64::new(0),
            thread_id: AtomicU32::new(0),
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let sh = shared.clone();
        let join = std::thread::Builder::new()
            .name("wb-kvm-hooks".into())
            .spawn(move || hook_thread(release_mods, sink, sh, tx))
            .map_err(|e| format!("spawn hook thread: {e}"))?;
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(KvmCapture {
                shared,
                join: Some(join),
            }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => Err("the hook thread did not start within 5 s".into()),
        }
    }

    /// Hand a command to the hook thread.
    pub fn send(&self, cmd: KvmCmd) {
        self.shared
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(cmd);
        let tid = self.shared.thread_id.load(Ordering::SeqCst);
        if tid != 0 {
            // SAFETY: posts to a thread of this process; failure (thread gone) is harmless.
            unsafe {
                let _ = PostThreadMessageW(tid, WM_APP, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Crossings refused because another program had captured the mouse.
    pub fn capture_refusals(&self) -> u64 {
        self.shared.capture_refusals.load(Ordering::Relaxed)
    }

    /// Stale held-key entries healed at crossings.
    pub fn stale_keys_dropped(&self) -> u64 {
        self.shared.stale_keys_dropped.load(Ordering::Relaxed)
    }

    /// Modifier corrections sent to the peer so its view matched the physical state.
    pub fn mods_resynced(&self) -> u64 {
        self.shared.mods_resynced.load(Ordering::Relaxed)
    }

    /// Is the mouse and keyboard currently on the other computer?
    pub fn is_remote(&self) -> bool {
        self.shared.remote.load(Ordering::Relaxed)
    }

    /// Currently active mesh `peer_id` (`None` when Local).
    pub fn active_peer(&self) -> Option<u64> {
        let id = self.shared.active_peer.load(Ordering::Relaxed);
        (id != 0).then_some(id)
    }
}

impl Drop for KvmCapture {
    fn drop(&mut self) {
        let tid = self.shared.thread_id.load(Ordering::SeqCst);
        if tid != 0 {
            // SAFETY: posts WM_QUIT to the hook thread, which then unhooks and exits.
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_detection() {
        let d = Rect {
            left: -1920,
            top: 0,
            right: 2560,
            bottom: 1440,
        };
        assert!(!captured_from(d, d, false), "default clip = desktop");
        assert!(captured_from(d, d, true), "hidden cursor");
        let one = Rect {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1440,
        };
        assert!(captured_from(one, d, false), "clipped to one monitor");
        let bigger = Rect {
            left: -5000,
            top: -5,
            right: 9000,
            bottom: 9000,
        };
        assert!(!captured_from(bigger, d, false));
    }

    #[test]
    fn mouse_translation() {
        let m = translate_mouse(WM_MOUSEMOVE, 10, 20, 0, 0).unwrap();
        assert_eq!((m.x, m.y, m.injected), (10, 20, false));
        assert_eq!(m.kind, MouseKind::Move);
        let m = translate_mouse(WM_LBUTTONDOWN, 0, 0, 0, 0).unwrap();
        assert_eq!(
            m.kind,
            MouseKind::Button {
                button: Button::Left,
                pressed: true
            }
        );
        let m = translate_mouse(WM_RBUTTONUP, 0, 0, 0, 0).unwrap();
        assert_eq!(
            m.kind,
            MouseKind::Button {
                button: Button::Right,
                pressed: false
            }
        );
        let m = translate_mouse(WM_XBUTTONDOWN, 0, 0, 2 << 16, 0).unwrap();
        assert_eq!(
            m.kind,
            MouseKind::Button {
                button: Button::X2,
                pressed: true
            }
        );
        assert!(translate_mouse(WM_XBUTTONDOWN, 0, 0, 3 << 16, 0).is_none());
        assert!(translate_mouse(0x00A0, 0, 0, 0, 0).is_none()); // WM_NCMOUSEMOVE
    }

    #[test]
    fn wheel_translation_keeps_the_sign() {
        let up = translate_mouse(WM_MOUSEWHEEL, 0, 0, 120u32 << 16, 0).unwrap();
        assert_eq!(
            up.kind,
            MouseKind::Wheel {
                dx_v120: 0,
                dy_v120: 120
            }
        );
        let down =
            translate_mouse(WM_MOUSEWHEEL, 0, 0, ((-120i16) as u16 as u32) << 16, 0).unwrap();
        assert_eq!(
            down.kind,
            MouseKind::Wheel {
                dx_v120: 0,
                dy_v120: -120
            }
        );
        let right = translate_mouse(WM_MOUSEHWHEEL, 0, 0, 240u32 << 16, 0).unwrap();
        assert_eq!(
            right.kind,
            MouseKind::Wheel {
                dx_v120: 240,
                dy_v120: 0
            }
        );
    }

    #[test]
    fn injected_flags_are_carried() {
        assert!(
            translate_mouse(WM_MOUSEMOVE, 0, 0, 0, 0x01)
                .unwrap()
                .injected
        );
        assert!(
            translate_mouse(WM_MOUSEMOVE, 0, 0, 0, 0x02)
                .unwrap()
                .injected
        );
        assert!(
            !translate_mouse(WM_MOUSEMOVE, 0, 0, 0, 0x00)
                .unwrap()
                .injected
        );
        assert!(
            translate_key(WM_KEYDOWN, 0x41, 0x1E, 0x10)
                .unwrap()
                .injected
        );
        assert!(
            translate_key(WM_KEYDOWN, 0x41, 0x1E, 0x02)
                .unwrap()
                .injected
        );
        assert!(
            !translate_key(WM_KEYDOWN, 0x41, 0x1E, 0x00)
                .unwrap()
                .injected
        );
    }

    #[test]
    fn key_translation() {
        let k = translate_key(WM_KEYDOWN, 0x41, 0x1E, 0).unwrap(); // A
        assert_eq!((k.hid, k.pressed), (0x04, true));
        let k = translate_key(WM_SYSKEYUP, 0xA4, 0x38, 0).unwrap(); // Left Alt
        assert_eq!((k.hid, k.pressed), (0xE2, false));
        let k = translate_key(WM_KEYDOWN, 0xA5, 0x38, LLKHF_EXTENDED).unwrap(); // Right Alt
        assert_eq!(k.hid, 0xE6);
        let k = translate_key(WM_KEYDOWN, 0x23, 0x4F, LLKHF_EXTENDED).unwrap(); // End
        assert_eq!(k.hid, 0x4D);
        let k = translate_key(WM_KEYDOWN, 0x23, 0x4F, 0).unwrap(); // KP1 with NumLock off
        assert_eq!(k.hid, 0x59);
        let k = translate_key(WM_KEYDOWN, 0xE7, 0, 0).unwrap(); // VK_PACKET: no usage
        assert_eq!(k.hid, 0);
        let k = translate_key(WM_KEYDOWN, 0x1_00, 0, 0).unwrap(); // out of range vk
        assert_eq!(k.hid, 0);
        assert!(translate_key(0x0102, 0x41, 0x1E, 0).is_none()); // WM_CHAR
    }
}

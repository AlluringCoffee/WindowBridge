//! Raw Win32 + GDI backend. Back buffer is a 32-bpp top-down DIB section; `WM_PAINT` blits it.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use wb_testkit::fixture::{Fixture, Mode, Schedule};
use wb_testkit::inputlog::{InputLog, Mods, Record};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, EndPaint, HBRUSH, HDC, HGDIOBJ, InvalidateRect, PAINTSTRUCT, SRCCOPY,
    ScreenToClient, SelectObject, UpdateWindow,
};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    ICC_LISTVIEW_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, LVCF_TEXT, LVCF_WIDTH,
    LVCOLUMNW, LVIF_TEXT, LVITEMW, LVM_INSERTCOLUMNW, LVM_INSERTITEMW, LVS_REPORT,
};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    DPI_AWARENESS_CONTEXT_UNAWARE, GetDpiForSystem, SetProcessDpiAwarenessContext,
    SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VIRTUAL_KEY, VK_CONTROL, VK_MENU,
    VK_SHIFT,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    BS_PUSHBUTTON, CREATESTRUCTW, CS_DBLCLKS, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, ES_AUTOHSCROLL, GWLP_USERDATA, GetClassNameW,
    GetForegroundWindow, GetMessageW, GetWindowLongPtrW, HMENU, IDC_ARROW, LoadCursorW, MSG,
    PostMessageW, PostQuitMessage, RegisterClassExW, SBS_HORZ, SW_SHOW, SendMessageW,
    SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TranslateMessage, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_ACTIVATE, WM_APP, WM_CHAR, WM_COMMAND, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN,
    WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDBLCLK,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCREATE,
    WM_PAINT, WM_RBUTTONDBLCLK, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETFOCUS, WM_SYSCHAR,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDBLCLK, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW,
    WS_BORDER, WS_CHILD, WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW, WS_TABSTOP, WS_VISIBLE,
};
use windows::core::{PCWSTR, PWSTR, w};

use crate::{Config, RunStats};

/// `WM_MOUSELEAVE` (not exported by the `windows` crate's WindowsAndMessaging module).
const WM_MOUSELEAVE: u32 = 0x02A3;
/// `SBM_SETRANGE`.
const SBM_SETRANGE: u32 = 0x00E2;
const WM_APP_TICK: u32 = WM_APP + 1;
const WM_APP_CARET: u32 = WM_APP + 2;
const WM_APP_EXIT: u32 = WM_APP + 3;
const WM_APP_ACTIVATE: u32 = WM_APP + 4;
const WM_APP_HANG: u32 = WM_APP + 5;
const CLASS_NAME: PCWSTR = w!("WbTestPattern");

struct State {
    fixture: RefCell<Fixture>,
    log: RefCell<Option<InputLog>>,
    mem_dc: HDC,
    bits: *mut u32,
    paints: Cell<u64>,
    pending_high_surrogate: Cell<u16>,
}

impl State {
    /// Copy canvas rows `[y0, y1)` into the DIB.
    fn upload_rows(&self, y0: u32, y1: u32) {
        let fx = self.fixture.borrow();
        let w = fx.canvas.width as usize;
        let (a, b) = (y0 as usize * w, y1.min(fx.canvas.height) as usize * w);
        if a < b {
            // SAFETY: `bits` points to a DIB of exactly width*height u32 pixels that lives for
            // the whole run; `a..b` is within that range.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    fx.canvas.pixels[a..b].as_ptr(),
                    self.bits.add(a),
                    b - a,
                );
            }
        }
    }

    fn write_log(&self, rec: &Record) {
        if let Some(log) = self.log.borrow_mut().as_mut() {
            let _ = log.log(rec);
        }
    }
}

fn lo_i16(v: isize) -> i32 {
    i32::from(v as i16)
}

fn hi_i16(v: isize) -> i32 {
    i32::from((v >> 16) as i16)
}

fn key_down(vk: VIRTUAL_KEY) -> bool {
    // SAFETY: plain Win32 call.
    unsafe { GetKeyState(i32::from(vk.0)) < 0 }
}

fn class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    // SAFETY: buffer is valid for the call.
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn msg_name(msg: u32) -> Option<&'static str> {
    Some(match msg {
        WM_MOUSEMOVE => "WM_MOUSEMOVE",
        WM_LBUTTONDOWN => "WM_LBUTTONDOWN",
        WM_LBUTTONUP => "WM_LBUTTONUP",
        WM_LBUTTONDBLCLK => "WM_LBUTTONDBLCLK",
        WM_RBUTTONDOWN => "WM_RBUTTONDOWN",
        WM_RBUTTONUP => "WM_RBUTTONUP",
        WM_RBUTTONDBLCLK => "WM_RBUTTONDBLCLK",
        WM_MBUTTONDOWN => "WM_MBUTTONDOWN",
        WM_MBUTTONUP => "WM_MBUTTONUP",
        WM_MBUTTONDBLCLK => "WM_MBUTTONDBLCLK",
        WM_XBUTTONDOWN => "WM_XBUTTONDOWN",
        WM_XBUTTONUP => "WM_XBUTTONUP",
        WM_XBUTTONDBLCLK => "WM_XBUTTONDBLCLK",
        WM_MOUSEWHEEL => "WM_MOUSEWHEEL",
        WM_MOUSEHWHEEL => "WM_MOUSEHWHEEL",
        WM_MOUSELEAVE => "WM_MOUSELEAVE",
        WM_KEYDOWN => "WM_KEYDOWN",
        WM_KEYUP => "WM_KEYUP",
        WM_SYSKEYDOWN => "WM_SYSKEYDOWN",
        WM_SYSKEYUP => "WM_SYSKEYUP",
        WM_CHAR => "WM_CHAR",
        WM_SYSCHAR => "WM_SYSCHAR",
        WM_SETFOCUS => "WM_SETFOCUS",
        WM_KILLFOCUS => "WM_KILLFOCUS",
        WM_ACTIVATE => "WM_ACTIVATE",
        _ => return None,
    })
}

/// Build the log record for an input message, or `None` if it is not one we log.
fn record_for(st: &State, hwnd: HWND, msg: u32, wp: usize, lp: isize) -> Option<Record> {
    let name = msg_name(msg)?;
    let (x, y) = (lo_i16(lp), hi_i16(lp));
    let xbtn = if (wp >> 16) & 0xFFFF == 1 { "x1" } else { "x2" };
    let mut r = match msg {
        WM_MOUSEMOVE => {
            let mut r = Record::new("mouse_move");
            (r.x, r.y) = (Some(x), Some(y));
            r
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let mut r = Record::new("button");
            (r.x, r.y) = (Some(x), Some(y));
            let (b, p) = match msg {
                WM_LBUTTONDOWN => ("left", true),
                WM_LBUTTONUP => ("left", false),
                WM_RBUTTONDOWN => ("right", true),
                WM_RBUTTONUP => ("right", false),
                WM_MBUTTONDOWN => ("middle", true),
                WM_MBUTTONUP => ("middle", false),
                WM_XBUTTONDOWN => (xbtn, true),
                _ => (xbtn, false),
            };
            (r.button, r.pressed) = (Some(b.into()), Some(p));
            r
        }
        WM_LBUTTONDBLCLK | WM_RBUTTONDBLCLK | WM_MBUTTONDBLCLK | WM_XBUTTONDBLCLK => {
            let mut r = Record::new("dblclick");
            (r.x, r.y) = (Some(x), Some(y));
            let b = match msg {
                WM_LBUTTONDBLCLK => "left",
                WM_RBUTTONDBLCLK => "right",
                WM_MBUTTONDBLCLK => "middle",
                _ => xbtn,
            };
            r.button = Some(b.into());
            r
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let mut r = Record::new(if msg == WM_MOUSEWHEEL {
                "wheel"
            } else {
                "hwheel"
            });
            // lParam of wheel messages is in SCREEN coordinates.
            (r.screen_x, r.screen_y) = (Some(x), Some(y));
            let mut pt = POINT { x, y };
            // SAFETY: plain Win32 call on a live window handle.
            if unsafe { ScreenToClient(hwnd, &mut pt) }.as_bool() {
                (r.x, r.y) = (Some(pt.x), Some(pt.y));
            }
            r.delta = Some(i32::from((wp >> 16) as u16 as i16));
            r
        }
        WM_MOUSELEAVE => Record::new("mouse_leave"),
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            let mut r = Record::new("key");
            let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            r.pressed = Some(down);
            r.vk = Some(wp as u32);
            r.scan = Some(((lp >> 16) & 0xFF) as u32);
            r.extended = Some((lp >> 24) & 1 == 1);
            // Bit 30 = previous key state; for key-down it means auto-repeat.
            r.repeat = Some(down && (lp >> 30) & 1 == 1);
            r
        }
        WM_CHAR | WM_SYSCHAR => {
            let mut r = Record::new("char");
            let unit = wp as u16;
            let ch = if (0xD800..0xDC00).contains(&unit) {
                st.pending_high_surrogate.set(unit);
                None
            } else if (0xDC00..0xE000).contains(&unit) {
                let hi = st.pending_high_surrogate.replace(0);
                char::decode_utf16([hi, unit]).next().and_then(Result::ok)
            } else {
                char::from_u32(u32::from(unit))
            };
            r.ch = ch.map(String::from);
            r.vk = Some(wp as u32);
            r.scan = Some(((lp >> 16) & 0xFF) as u32);
            r.extended = Some((lp >> 24) & 1 == 1);
            r.repeat = Some((lp >> 30) & 1 == 1);
            r
        }
        WM_SETFOCUS | WM_KILLFOCUS => {
            let mut r = Record::new("focus");
            r.pressed = Some(msg == WM_SETFOCUS);
            r
        }
        WM_ACTIVATE => {
            let mut r = Record::new("activate");
            r.pressed = Some(wp & 0xFFFF != 0);
            r
        }
        _ => return None,
    };
    r.mods = Some(Mods {
        ctrl: key_down(VK_CONTROL),
        shift: key_down(VK_SHIFT),
        alt: key_down(VK_MENU),
    });
    r.msg = Some(name.into());
    r.wparam = Some(wp as u64);
    r.lparam = Some(lp as i64);
    r.target = Some(class_of(hwnd));
    r.hwnd = Some(hwnd.0 as usize as u64);
    Some(r)
}

fn log_input(st: &State, hwnd: HWND, msg: u32, wp: usize, lp: isize) {
    if st.log.borrow().is_none() {
        return;
    }
    if msg == WM_MOUSEMOVE {
        let mut tme = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            dwHoverTime: 0,
        };
        // SAFETY: valid struct and window handle.
        let _ = unsafe { TrackMouseEvent(&mut tme) };
    }
    if let Some(rec) = record_for(st, hwnd, msg, wp, lp) {
        st.write_log(&rec);
    }
}

fn state_of<'a>(hwnd: HWND) -> Option<&'a State> {
    // SAFETY: GWLP_USERDATA is set to a leaked `Box<State>` that outlives the message loop.
    let p = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const State;
    // SAFETY: pointer is either null or valid (see above); only shared access is made.
    unsafe { p.as_ref() }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        // SAFETY: for WM_NCCREATE, lParam points to a CREATESTRUCTW.
        let cs = unsafe { &*(lp.0 as *const CREATESTRUCTW) };
        // SAFETY: plain Win32 calls.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
    }
    let Some(st) = state_of(hwnd) else {
        // SAFETY: default handling.
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    };
    log_input(st, hwnd, msg, wp.0, lp.0);
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: standard BeginPaint/EndPaint pairing; mem_dc holds the DIB for the run.
            unsafe {
                let hdc = BeginPaint(hwnd, &mut ps);
                let r = ps.rcPaint;
                let _ = BitBlt(
                    hdc,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    Some(st.mem_dc),
                    r.left,
                    r.top,
                    SRCCOPY,
                );
                let _ = EndPaint(hwnd, &ps);
            }
            st.paints.set(st.paints.get() + 1);
            return LRESULT(0);
        }
        WM_APP_TICK => {
            let h = {
                let mut fx = st.fixture.borrow_mut();
                fx.render();
                fx.canvas.height
            };
            st.upload_rows(0, h);
            // SAFETY: plain Win32 call.
            let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
            return LRESULT(0);
        }
        WM_APP_CARET => {
            let r = st.fixture.borrow_mut().toggle_caret();
            st.upload_rows(r.y as u32, r.y as u32 + r.h);
            let rc = RECT {
                left: r.x,
                top: r.y,
                right: r.x + r.w as i32,
                bottom: r.y + r.h as i32,
            };
            // SAFETY: plain Win32 call with a valid rect.
            let _ = unsafe { InvalidateRect(Some(hwnd), Some(&rc), false) };
            return LRESULT(0);
        }
        WM_APP_EXIT => {
            // SAFETY: plain Win32 call on our own window.
            let _ = unsafe { DestroyWindow(hwnd) };
            return LRESULT(0);
        }
        WM_APP_HANG => {
            // Test hook: block the window thread (no message pumping) so the window turns "hung".
            std::thread::sleep(std::time::Duration::from_secs(25));
            return LRESULT(0);
        }
        WM_APP_ACTIVATE => {
            // SAFETY: plain Win32 calls on our own window; the foreground lock may refuse.
            let (ok, fg) = unsafe {
                let ok = SetForegroundWindow(hwnd).as_bool();
                (ok, GetForegroundWindow() == hwnd)
            };
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            let _ = writeln!(
                out,
                r#"{{"event":"activate","set_foreground_ok":{ok},"is_foreground":{fg}}}"#
            );
            let _ = out.flush();
            return LRESULT(0);
        }
        WM_COMMAND => {
            let notif = (wp.0 >> 16) & 0xFFFF;
            let child = HWND(lp.0 as *mut c_void);
            // BN_CLICKED == 0.
            if notif == 0 && lp.0 != 0 && class_of(child).eq_ignore_ascii_case("Button") {
                let mut r = Record::new("command");
                r.msg = Some("WM_COMMAND".into());
                r.wparam = Some(wp.0 as u64);
                r.lparam = Some(lp.0 as i64);
                r.target = Some(class_of(hwnd));
                r.button = Some("BN_CLICKED".into());
                st.write_log(&r);
            }
        }
        WM_DESTROY => {
            // SAFETY: plain Win32 call.
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: default handling.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

unsafe extern "system" fn child_subclass(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    refdata: usize,
) -> LRESULT {
    // SAFETY: `refdata` is the leaked `Box<State>` pointer passed to SetWindowSubclass.
    if let Some(st) = unsafe { (refdata as *const State).as_ref() } {
        log_input(st, hwnd, msg, wp.0, lp.0);
    }
    // SAFETY: standard subclass chaining.
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

fn create_children(parent: HWND, st: *const State) -> Result<(), String> {
    let child = WS_CHILD | WS_VISIBLE;
    let mk = |class: PCWSTR, text: PCWSTR, style: WINDOW_STYLE, y: i32, h: i32, id: isize| {
        // SAFETY: plain Win32 call; parent is a live window.
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                text,
                style,
                10,
                y,
                200,
                h,
                Some(parent),
                Some(HMENU(id as *mut c_void)),
                None,
                None,
            )
        }
        .map_err(|e| format!("create child {id}: {e}"))
    };
    let button = mk(
        w!("BUTTON"),
        w!("Click me"),
        child | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
        10,
        30,
        101,
    )?;
    let edit = mk(
        w!("EDIT"),
        w!(""),
        child | WS_TABSTOP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        50,
        24,
        102,
    )?;
    let list = mk(
        w!("SysListView32"),
        w!(""),
        child | WS_TABSTOP | WS_BORDER | WINDOW_STYLE(LVS_REPORT),
        84,
        300,
        103,
    )?;
    let scroll = mk(
        w!("SCROLLBAR"),
        w!(""),
        child | WINDOW_STYLE(SBS_HORZ as u32),
        394,
        20,
        104,
    )?;

    let mut title: Vec<u16> = "Item".encode_utf16().chain([0]).collect();
    let col = LVCOLUMNW {
        mask: LVCF_TEXT | LVCF_WIDTH,
        cx: 180,
        pszText: PWSTR(title.as_mut_ptr()),
        ..Default::default()
    };
    // SAFETY: LVM_INSERTCOLUMNW takes a pointer to an LVCOLUMNW valid for the call.
    unsafe {
        SendMessageW(
            list,
            LVM_INSERTCOLUMNW,
            Some(WPARAM(0)),
            Some(LPARAM(&col as *const _ as isize)),
        );
    }
    for i in 0..20 {
        let mut text: Vec<u16> = format!("Row {}", i + 1).encode_utf16().chain([0]).collect();
        let item = LVITEMW {
            mask: LVIF_TEXT,
            iItem: i,
            pszText: PWSTR(text.as_mut_ptr()),
            ..Default::default()
        };
        // SAFETY: LVM_INSERTITEMW takes a pointer to an LVITEMW valid for the call.
        unsafe {
            SendMessageW(
                list,
                LVM_INSERTITEMW,
                Some(WPARAM(0)),
                Some(LPARAM(&item as *const _ as isize)),
            );
        }
    }
    // SAFETY: plain Win32 call on our scrollbar control.
    unsafe {
        SendMessageW(scroll, SBM_SETRANGE, Some(WPARAM(0)), Some(LPARAM(100)));
    }
    for (i, h) in [button, edit, list, scroll].into_iter().enumerate() {
        // SAFETY: `st` is a leaked Box<State> that outlives all windows.
        let ok = unsafe { SetWindowSubclass(h, Some(child_subclass), i + 1, st as usize) };
        if !ok.as_bool() {
            return Err("SetWindowSubclass failed".into());
        }
    }
    Ok(())
}

fn spawn_ticker(hwnd: HWND, mut sched: Schedule, stop: Arc<AtomicBool>) {
    let raw = hwnd.0 as isize;
    std::thread::spawn(move || {
        let post = |m: u32| {
            // SAFETY: PostMessageW is thread-safe; a dead window just makes it fail.
            unsafe { PostMessageW(Some(HWND(raw as *mut c_void)), m, WPARAM(0), LPARAM(0)).is_ok() }
        };
        while !stop.load(Ordering::Relaxed) {
            let Some(deadline) = sched.next_deadline() else {
                return;
            };
            let now = Instant::now();
            if deadline > now {
                std::thread::sleep(deadline - now);
            }
            let due = sched.due(Instant::now());
            if due.frame && !post(WM_APP_TICK) {
                return;
            }
            if due.caret && !post(WM_APP_CARET) {
                return;
            }
            if due.exit {
                post(WM_APP_EXIT);
                return;
            }
        }
    });
}

pub fn run(cfg: &Config) -> Result<RunStats, String> {
    // SAFETY: process-wide settings; DPI context must be set first, failure is harmless.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if cfg.dpi_unaware {
            // The window is created on this thread, so it is a DPI-unaware window (the input
            // agent must convert coordinates for it, `02 section 4`).
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_UNAWARE);
        }
        timeBeginPeriod(1);
    }
    let result = run_inner(cfg);
    // SAFETY: balances timeBeginPeriod above.
    unsafe { timeEndPeriod(1) };
    result
}

fn run_inner(cfg: &Config) -> Result<RunStats, String> {
    let log = match &cfg.input_log {
        Some(p) => {
            Some(InputLog::create(p).map_err(|e| format!("input log {}: {e}", p.display()))?)
        }
        None => None,
    };
    let (w, h) = (cfg.width, cfg.height);
    let mut fixture = Fixture::new(w, h, cfg.mode, cfg.barcode);
    fixture.patches = cfg.patches;
    fixture.render();

    // SAFETY: GDI object creation; all handles stay valid until process exit.
    let (mem_dc, bits) = unsafe {
        let mem_dc = CreateCompatibleDC(None);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|e| format!("CreateDIBSection: {e}"))?;
        SelectObject(mem_dc, HGDIOBJ(bmp.0));
        (mem_dc, bits.cast::<u32>())
    };
    let state = Box::into_raw(Box::new(State {
        fixture: RefCell::new(fixture),
        log: RefCell::new(log),
        mem_dc,
        bits,
        paints: Cell::new(0),
        pending_high_surrogate: Cell::new(0),
    }));
    // SAFETY: just created and never freed; only shared access from here on.
    let st = unsafe { &*state };
    st.upload_rows(0, h);

    if cfg.nested {
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES,
        };
        // SAFETY: valid struct.
        if !unsafe { InitCommonControlsEx(&icc) }.as_bool() {
            return Err("InitCommonControlsEx failed".into());
        }
    }

    // SAFETY: standard window class registration and creation on this thread.
    let hwnd = unsafe {
        let hinst = GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW: {e}"))?;
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).map_err(|e| format!("LoadCursorW: {e}"))?,
            hbrBackground: HBRUSH::default(),
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 {
            return Err("RegisterClassExW failed".into());
        }
        let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: w as i32,
            bottom: h as i32,
        };
        AdjustWindowRectExForDpi(&mut rc, style, false, WINDOW_EX_STYLE(0), GetDpiForSystem())
            .map_err(|e| format!("AdjustWindowRectExForDpi: {e}"))?;
        let (x, y) = cfg.pos.unwrap_or((CW_USEDEFAULT, CW_USEDEFAULT));
        let title: Vec<u16> = cfg.title.encode_utf16().chain([0]).collect();
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS_NAME,
            PCWSTR(title.as_ptr()),
            style,
            x,
            y,
            rc.right - rc.left,
            rc.bottom - rc.top,
            None,
            None,
            Some(hinst.into()),
            Some(state as *const c_void),
        )
        .map_err(|e| format!("CreateWindowExW: {e}"))?
    };
    if cfg.nested {
        create_children(hwnd, state)?;
    }
    // SAFETY: plain Win32 calls on our window.
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);
    }
    cfg.emit_ready(Some(hwnd.0 as usize as u64));

    let stop = Arc::new(AtomicBool::new(false));
    let t_start = Instant::now();
    let sched = Schedule::new(
        t_start,
        cfg.mode.fps(),
        cfg.mode == Mode::Caret,
        cfg.exit_after,
    )
    .with_frame_limit(t_start, cfg.animate_for);
    spawn_ticker(hwnd, sched, Arc::clone(&stop));
    if let Some(d) = cfg.activate_after {
        let raw = hwnd.0 as isize;
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            std::thread::sleep(d);
            if !stop.load(Ordering::Relaxed) {
                // SAFETY: PostMessageW is thread-safe; a dead window just makes it fail.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(raw as *mut c_void)),
                        WM_APP_ACTIVATE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        });
    }

    if let Some(d) = cfg.hang_after {
        let raw = hwnd.0 as isize;
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            std::thread::sleep(d);
            if !stop.load(Ordering::Relaxed) {
                // SAFETY: PostMessageW is thread-safe; a dead window just makes it fail.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(raw as *mut c_void)),
                        WM_APP_HANG,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        });
    }

    let mut msg = MSG::default();
    // SAFETY: standard message loop on the thread that owns the window.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    stop.store(true, Ordering::Relaxed);
    Ok(RunStats {
        frames_rendered: st.fixture.borrow().frames_rendered,
        paints: st.paints.get(),
    })
}

//! Plain Win32 windows for the installer: a one-page installer window (licence, options,
//! progress, result), a small progress window, and message boxes. Windows only.

use crate::install::{self, FirewallOutcome, InstallError, InstallOptions, InstallReport};
use crate::payload::Entry;
use crate::plan::Plan;
use crate::system::System;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    COLOR_BTNFACE, CreateFontIndirectW, GetSysColorBrush, HBRUSH, HFONT, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    ICC_PROGRESS_CLASS, INITCOMMONCONTROLSEX, InitCommonControlsEx,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetDlgItem, GetMessageW,
    GetSystemMetrics, IDC_ARROW, IsDialogMessageW, KillTimer, LoadCursorW, MB_DEFBUTTON2,
    MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO, MESSAGEBOX_RESULT, MSG,
    MessageBoxW, PostQuitMessage, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOW,
    SWP_NOZORDER, SendMessageW, SetTimer, SetWindowPos, SetWindowTextW, ShowWindow,
    TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_DESTROY,
    WM_TIMER, WNDCLASSW, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_MINIMIZEBOX, WS_SYSMENU,
    WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows::core::{HSTRING, PCWSTR, w};

const IDOK: i32 = 1;
const IDCANCEL: i32 = 2;
const ID_EDIT: i32 = 107;
const ID_ACCEPT: i32 = 101;
const ID_AUTOSTART: i32 = 102;
const ID_FIREWALL: i32 = 103;
const ID_LAUNCH: i32 = 104;
const ID_STATUS: i32 = 105;
const ID_PROGRESS: i32 = 106;
const ID_HEADING: i32 = 108;
const ID_SUB: i32 = 109;
const TIMER: usize = 1;

// Raw style / message numbers (kept literal so they are independent of the crate's newtypes).
const BS_PUSHBUTTON: u32 = 0;
const BS_DEFPUSHBUTTON: u32 = 1;
const BS_AUTOCHECKBOX: u32 = 3;
const BS_MULTILINE: u32 = 0x2000;
const ES_MULTILINE: u32 = 4;
const ES_AUTOVSCROLL: u32 = 0x40;
const ES_READONLY: u32 = 0x800;
const WS_BORDER_RAW: u32 = 0x0080_0000;
const BM_GETCHECK: u32 = 0xF0;
const BM_SETCHECK: u32 = 0xF1;
const WM_SETFONT: u32 = 0x30;
const PBM_SETMARQUEE: u32 = 0x40A;
const PBS_MARQUEE: u32 = 8;

fn hs(s: &str) -> HSTRING {
    HSTRING::from(s)
}

// ------------------------------------------------------------------------------ message boxes

pub fn info(title: &str, text: &str) {
    // SAFETY: plain call with valid strings.
    unsafe {
        MessageBoxW(None, &hs(text), &hs(title), MB_OK | MB_ICONINFORMATION);
    }
}

pub fn error(title: &str, text: &str) {
    // SAFETY: plain call with valid strings.
    unsafe {
        MessageBoxW(None, &hs(text), &hs(title), MB_OK | MB_ICONERROR);
    }
}

/// Yes/No question; `default_no` makes "No" the default button.
pub fn ask(title: &str, text: &str, default_no: bool) -> bool {
    let style = MB_YESNO
        | MB_ICONQUESTION
        | if default_no {
            MB_DEFBUTTON2
        } else {
            Default::default()
        };
    // SAFETY: plain call with valid strings.
    let r: MESSAGEBOX_RESULT = unsafe { MessageBoxW(None, &hs(text), &hs(title), style) };
    r.0 == 6 // IDYES
}

// ----------------------------------------------------------------------------------- helpers

fn hinstance() -> HINSTANCE {
    // SAFETY: querying our own module handle.
    unsafe { GetModuleHandleW(None).map(|m| m.into()).unwrap_or_default() }
}

fn init_controls() {
    let icc = INITCOMMONCONTROLSEX {
        dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_PROGRESS_CLASS,
    };
    // SAFETY: valid struct.
    unsafe {
        let _ = InitCommonControlsEx(&icc);
    }
}

struct Fonts {
    normal: HFONT,
    heading: HFONT,
}

fn make_fonts(dpi: u32) -> Fonts {
    use windows::Win32::UI::HiDpi::SystemParametersInfoForDpi;
    use windows::Win32::UI::WindowsAndMessaging::{
        NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    };
    let mut ncm = NONCLIENTMETRICSW {
        cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    // SAFETY: `ncm` is a correctly sized, writable struct.
    let ok = unsafe {
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            ncm.cbSize,
            Some(&mut ncm as *mut _ as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0).0,
            dpi,
        )
    }
    .is_ok();
    if !ok {
        ncm.lfMessageFont.lfHeight = -((12 * dpi / 96) as i32);
        ncm.lfMessageFont.lfFaceName[..9]
            .copy_from_slice(&"Segoe UI\0".encode_utf16().collect::<Vec<_>>());
    }
    let mut h = ncm.lfMessageFont;
    h.lfHeight = h.lfHeight * 14 / 9;
    h.lfWeight = 600;
    // SAFETY: valid LOGFONTW values.
    unsafe {
        Fonts {
            normal: CreateFontIndirectW(&ncm.lfMessageFont),
            heading: CreateFontIndirectW(&h),
        }
    }
}

fn set_font(h: HWND, f: HFONT) {
    // SAFETY: valid window and font handles.
    unsafe {
        SendMessageW(h, WM_SETFONT, Some(WPARAM(f.0 as usize)), Some(LPARAM(1)));
    }
}

#[allow(clippy::too_many_arguments)]
fn child(
    parent: HWND,
    class: PCWSTR,
    text: &str,
    style: u32,
    rect: (i32, i32, i32, i32),
    id: i32,
    font: HFONT,
    dpi: u32,
) -> HWND {
    let sc = |v: i32| v * dpi as i32 / 96;
    // SAFETY: creating a child window with valid arguments; `id` is passed as the menu handle.
    let h = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            &hs(text),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | style),
            sc(rect.0),
            sc(rect.1),
            sc(rect.2),
            sc(rect.3),
            Some(parent),
            Some(windows::Win32::UI::WindowsAndMessaging::HMENU(
                id as isize as *mut c_void,
            )),
            Some(hinstance()),
            None,
        )
    }
    .unwrap_or_default();
    set_font(h, font);
    h
}

fn item(hwnd: HWND, id: i32) -> HWND {
    // SAFETY: plain lookup; a missing control gives a null handle (harmless to the calls below).
    unsafe { GetDlgItem(Some(hwnd), id).unwrap_or_default() }
}

fn is_checked(hwnd: HWND, id: i32) -> bool {
    // SAFETY: plain message.
    unsafe {
        SendMessageW(
            item(hwnd, id),
            BM_GETCHECK,
            Some(WPARAM(0)),
            Some(LPARAM(0)),
        )
        .0 == 1
    }
}

fn set_checked(hwnd: HWND, id: i32, on: bool) {
    // SAFETY: plain message.
    unsafe {
        SendMessageW(
            item(hwnd, id),
            BM_SETCHECK,
            Some(WPARAM(on as usize)),
            Some(LPARAM(0)),
        );
    }
}

fn set_text(hwnd: HWND, id: i32, text: &str) {
    // SAFETY: plain call.
    unsafe {
        let _ = SetWindowTextW(item(hwnd, id), &hs(text));
    }
}

fn show(hwnd: HWND, id: i32, on: bool) {
    // SAFETY: plain call.
    unsafe {
        let _ = ShowWindow(item(hwnd, id), if on { SW_SHOW } else { SW_HIDE });
    }
}

fn enable(hwnd: HWND, id: i32, on: bool) {
    // SAFETY: plain call.
    unsafe {
        let _ = EnableWindow(item(hwnd, id), on);
    }
}

fn start_marquee(hwnd: HWND, id: i32) {
    // SAFETY: plain message.
    unsafe {
        SendMessageW(
            item(hwnd, id),
            PBM_SETMARQUEE,
            Some(WPARAM(1)),
            Some(LPARAM(30)),
        );
    }
}

fn register_class(name: PCWSTR, proc_: windows::Win32::UI::WindowsAndMessaging::WNDPROC) {
    // SAFETY: valid class description.
    unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: proc_,
            hInstance: hinstance(),
            lpszClassName: name,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH(GetSysColorBrush(COLOR_BTNFACE).0),
            ..Default::default()
        };
        RegisterClassW(&wc);
    }
}

fn message_loop(hwnd: HWND) {
    let mut msg = MSG::default();
    // SAFETY: standard message pump for our window.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !IsDialogMessageW(hwnd, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

/// Size the window so its CLIENT area is `cw x ch` logical pixels and centre it.
fn size_and_center(hwnd: HWND, cw: i32, ch: i32, dpi: u32) {
    let mut r = RECT {
        left: 0,
        top: 0,
        right: cw * dpi as i32 / 96,
        bottom: ch * dpi as i32 / 96,
    };
    let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    // SAFETY: valid rect and style values.
    unsafe {
        let _ = AdjustWindowRectExForDpi(&mut r, style, false, WINDOW_EX_STYLE(0), dpi);
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let x = (GetSystemMetrics(SM_CXSCREEN) - w) / 2;
        let y = (GetSystemMetrics(SM_CYSCREEN) - h) / 2;
        let _ = SetWindowPos(hwnd, None, x.max(0), y.max(0), w, h, SWP_NOZORDER);
    }
}

// ------------------------------------------------------------------------- progress window

static PROG_STATUS: Mutex<String> = Mutex::new(String::new());
static PROG_DONE: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn prog_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            init_controls();
            // SAFETY: querying the window's DPI.
            let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
            let f = make_fonts(dpi);
            size_and_center(hwnd, 440, 110, dpi);
            child(
                hwnd,
                w!("STATIC"),
                "Working...",
                0,
                (16, 16, 408, 40),
                ID_STATUS,
                f.normal,
                dpi,
            );
            child(
                hwnd,
                w!("msctls_progress32"),
                "",
                PBS_MARQUEE,
                (16, 64, 408, 16),
                ID_PROGRESS,
                f.normal,
                dpi,
            );
            start_marquee(hwnd, ID_PROGRESS);
            // SAFETY: timer on our window.
            unsafe {
                SetTimer(Some(hwnd), TIMER, 150, None);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            let s = PROG_STATUS.lock().map(|g| g.clone()).unwrap_or_default();
            set_text(hwnd, ID_STATUS, &s);
            if PROG_DONE.load(Ordering::SeqCst) {
                // SAFETY: closing our own window.
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER);
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => LRESULT(0), // cannot be cancelled half way
        WM_DESTROY => {
            // SAFETY: ends the loop below.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: default handling.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// Run `work` on a thread while a small window shows its latest status line.
pub fn run_with_progress<R: Send + 'static>(
    title: &str,
    first_status: &str,
    work: impl FnOnce(&mut dyn FnMut(&str)) -> R + Send + 'static,
) -> R {
    PROG_DONE.store(false, Ordering::SeqCst);
    if let Ok(mut g) = PROG_STATUS.lock() {
        *g = first_status.to_string();
    }
    let slot: Arc<Mutex<Option<R>>> = Arc::new(Mutex::new(None));
    let slot2 = slot.clone();
    std::thread::spawn(move || {
        let r = work(&mut |m: &str| {
            if let Ok(mut g) = PROG_STATUS.lock() {
                *g = m.to_string();
            }
        });
        if let Ok(mut s) = slot2.lock() {
            *s = Some(r);
        }
        PROG_DONE.store(true, Ordering::SeqCst);
    });
    register_class(w!("WindowBridgeSetupProgress"), Some(prog_proc));
    // SAFETY: creating our top-level window.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("WindowBridgeSetupProgress"),
            &hs(title),
            WINDOW_STYLE(WS_CAPTION.0 | WS_SYSMENU.0 | WS_VISIBLE.0 | WS_CLIPCHILDREN.0),
            100,
            100,
            460,
            160,
            None,
            None,
            Some(hinstance()),
            None,
        )
    }
    .unwrap_or_default();
    message_loop(hwnd);
    // The worker always stores its result before setting PROG_DONE.
    let mut guard = slot.lock().expect("result slot");
    guard.take().expect("worker finished")
}

// ------------------------------------------------------------------------ installer window

pub struct InstallerCtx {
    pub entries: Vec<Entry>,
    pub version: String,
    pub license: String,
    pub plan: Plan,
    pub self_exe: std::path::PathBuf,
    pub existing_version: Option<String>,
    pub make_system: Box<dyn Fn() -> Box<dyn System + Send> + Send + Sync>,
}

static CTX: OnceLock<InstallerCtx> = OnceLock::new();
static STATUS: Mutex<String> = Mutex::new(String::new());
static RESULT: Mutex<Option<Result<InstallReport, InstallError>>> = Mutex::new(None);
const PH_OPTIONS: u8 = 0;
const PH_INSTALLING: u8 = 1;
const PH_DONE: u8 = 2;
static PHASE: AtomicU8 = AtomicU8::new(PH_OPTIONS);
static LAUNCH_ON_FINISH: AtomicBool = AtomicBool::new(false);
static EXIT_CODE: AtomicU8 = AtomicU8::new(1);

fn ctx() -> &'static InstallerCtx {
    CTX.get().expect("installer context")
}

fn crlf(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\n', "\r\n")
}

unsafe extern "system" fn inst_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            create_installer_controls(hwnd);
            LRESULT(0)
        }
        WM_COMMAND => {
            on_command(hwnd, (wp.0 & 0xffff) as i32);
            LRESULT(0)
        }
        WM_TIMER => {
            on_timer(hwnd);
            LRESULT(0)
        }
        WM_CLOSE => {
            if PHASE.load(Ordering::SeqCst) != PH_INSTALLING {
                // SAFETY: closing our own window.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: ends the loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: default handling.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn create_installer_controls(hwnd: HWND) {
    init_controls();
    let c = ctx();
    // SAFETY: querying the window's DPI.
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let f = make_fonts(dpi);
    size_and_center(hwnd, 580, 600, dpi);
    let heading = match &c.existing_version {
        Some(v) => format!("Update WindowBridge {v} to {}", c.version),
        None => format!("Install WindowBridge {}", c.version),
    };
    let h = child(
        hwnd,
        w!("STATIC"),
        &heading,
        0,
        (20, 14, 540, 28),
        ID_HEADING,
        f.heading,
        dpi,
    );
    set_font(h, f.heading);
    child(
        hwnd,
        w!("STATIC"),
        "WindowBridge is installed just for you. It does not need administrator rights. Please read the licence.",
        0,
        (20, 46, 540, 32),
        ID_SUB,
        f.normal,
        dpi,
    );
    child(
        hwnd,
        w!("EDIT"),
        &crlf(&c.license),
        WS_BORDER_RAW | WS_VSCROLL.0 | WS_TABSTOP.0 | ES_MULTILINE | ES_AUTOVSCROLL | ES_READONLY,
        (20, 84, 540, 230),
        ID_EDIT,
        f.normal,
        dpi,
    );
    let cb = BS_AUTOCHECKBOX | WS_TABSTOP.0;
    child(
        hwnd,
        w!("BUTTON"),
        "I accept the licence agreement",
        cb,
        (20, 324, 540, 22),
        ID_ACCEPT,
        f.normal,
        dpi,
    );
    child(
        hwnd,
        w!("BUTTON"),
        "Start WindowBridge when I sign in",
        cb,
        (20, 360, 540, 22),
        ID_AUTOSTART,
        f.normal,
        dpi,
    );
    child(
        hwnd,
        w!("BUTTON"),
        "Allow other computers on your network to connect to WindowBridge. Windows will ask for permission.",
        cb | BS_MULTILINE,
        (20, 388, 540, 40),
        ID_FIREWALL,
        f.normal,
        dpi,
    );
    child(
        hwnd,
        w!("BUTTON"),
        "Open WindowBridge when setup finishes",
        cb,
        (20, 434, 540, 22),
        ID_LAUNCH,
        f.normal,
        dpi,
    );
    set_checked(hwnd, ID_FIREWALL, true);
    set_checked(hwnd, ID_LAUNCH, true);
    child(
        hwnd,
        w!("STATIC"),
        "",
        0,
        (20, 464, 540, 72),
        ID_STATUS,
        f.normal,
        dpi,
    );
    child(
        hwnd,
        w!("msctls_progress32"),
        "",
        PBS_MARQUEE,
        (20, 542, 540, 8),
        ID_PROGRESS,
        f.normal,
        dpi,
    );
    show(hwnd, ID_STATUS, false);
    show(hwnd, ID_PROGRESS, false);
    child(
        hwnd,
        w!("BUTTON"),
        "Install",
        BS_DEFPUSHBUTTON | WS_TABSTOP.0,
        (362, 560, 96, 28),
        IDOK,
        f.normal,
        dpi,
    );
    child(
        hwnd,
        w!("BUTTON"),
        "Cancel",
        BS_PUSHBUTTON | WS_TABSTOP.0,
        (466, 560, 94, 28),
        IDCANCEL,
        f.normal,
        dpi,
    );
    enable(hwnd, IDOK, false);
}

fn on_command(hwnd: HWND, id: i32) {
    let phase = PHASE.load(Ordering::SeqCst);
    match id {
        ID_ACCEPT => enable(hwnd, IDOK, is_checked(hwnd, ID_ACCEPT)),
        IDCANCEL => {
            if phase != PH_INSTALLING {
                // SAFETY: closing our own window.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
        IDOK if phase == PH_OPTIONS => start_install(hwnd),
        IDOK if phase == PH_DONE => {
            if LAUNCH_ON_FINISH.load(Ordering::SeqCst) {
                let c = ctx();
                let _ = (c.make_system)().spawn(&c.plan.ui_exe, &[]);
            }
            // SAFETY: closing our own window.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
        _ => {}
    }
}

fn start_install(hwnd: HWND) {
    let c = ctx();
    let mut allow_downgrade = false;
    if let Some(prev) = &c.existing_version
        && crate::plan::compare_versions(prev, &c.version) == std::cmp::Ordering::Greater
    {
        let q = format!(
            "A newer version of WindowBridge ({prev}) is already installed. Replace it with the older version {}?",
            c.version
        );
        if !ask("WindowBridge Setup", &q, true) {
            return;
        }
        allow_downgrade = true;
    }
    let opts = InstallOptions {
        autostart: is_checked(hwnd, ID_AUTOSTART),
        firewall: is_checked(hwnd, ID_FIREWALL),
        allow_downgrade,
        ..Default::default()
    };
    LAUNCH_ON_FINISH.store(is_checked(hwnd, ID_LAUNCH), Ordering::SeqCst);
    PHASE.store(PH_INSTALLING, Ordering::SeqCst);
    for id in [
        ID_ACCEPT,
        ID_AUTOSTART,
        ID_FIREWALL,
        ID_LAUNCH,
        IDOK,
        IDCANCEL,
    ] {
        enable(hwnd, id, false);
    }
    show(hwnd, ID_STATUS, true);
    show(hwnd, ID_PROGRESS, true);
    start_marquee(hwnd, ID_PROGRESS);
    if let Ok(mut s) = STATUS.lock() {
        *s = "Starting...".into();
    }
    // SAFETY: timer on our window.
    unsafe {
        SetTimer(Some(hwnd), TIMER, 150, None);
    }
    std::thread::spawn(move || {
        let c = ctx();
        let mut sys = (c.make_system)();
        let r = install::install(
            &c.entries,
            &c.version,
            &c.self_exe,
            &c.plan,
            &opts,
            &mut *sys,
            &mut |m: &str| {
                if let Ok(mut s) = STATUS.lock() {
                    *s = m.to_string();
                }
            },
        );
        if let Ok(mut g) = RESULT.lock() {
            *g = Some(r);
        }
    });
}

fn describe(r: &InstallReport) -> String {
    let c = ctx();
    let mut t = format!("WindowBridge {} is installed.\r\n", c.version);
    t.push_str(&format!("Folder: {}\r\n", c.plan.install_dir.display()));
    if r.autostart {
        t.push_str("It will start when you sign in.\r\n");
    }
    match &r.firewall {
        FirewallOutcome::NotRequested => {}
        FirewallOutcome::Added => t.push_str("Other computers on your network can now connect.\r\n"),
        FirewallOutcome::AlreadyPresent => t.push_str("The network permission was already in place.\r\n"),
        FirewallOutcome::Declined | FirewallOutcome::Failed(_) => t.push_str(
            "The network permission was not added. You can add it later from the Help page in WindowBridge.\r\n",
        ),
        FirewallOutcome::Removed => {}
    }
    for w in &r.warnings {
        t.push_str(&format!("Note: {w}\r\n"));
    }
    t
}

fn on_timer(hwnd: HWND) {
    if PHASE.load(Ordering::SeqCst) != PH_INSTALLING {
        return;
    }
    let s = STATUS.lock().map(|g| g.clone()).unwrap_or_default();
    set_text(hwnd, ID_STATUS, &s);
    let done = RESULT.lock().ok().and_then(|mut g| g.take());
    let Some(result) = done else { return };
    // SAFETY: timer on our window.
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER);
    }
    show(hwnd, ID_PROGRESS, false);
    PHASE.store(PH_DONE, Ordering::SeqCst);
    enable(hwnd, IDOK, true);
    match result {
        Ok(r) => {
            EXIT_CODE.store(0, Ordering::SeqCst);
            set_text(hwnd, ID_STATUS, &describe(&r));
            set_text(hwnd, IDOK, "Finish");
        }
        Err(e) => {
            LAUNCH_ON_FINISH.store(false, Ordering::SeqCst);
            set_text(hwnd, ID_STATUS, &format!("Setup could not finish. {e}"));
            set_text(hwnd, IDOK, "Close");
        }
    }
}

/// Show the installer window and run until it is closed. Returns the process exit code.
pub fn run_installer(c: InstallerCtx) -> i32 {
    let title = format!("WindowBridge Setup {}", c.version);
    let _ = CTX.set(c);
    register_class(w!("WindowBridgeSetup"), Some(inst_proc));
    // SAFETY: creating our top-level window.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("WindowBridgeSetup"),
            &hs(&title),
            WINDOW_STYLE(
                WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0 | WS_VISIBLE.0 | WS_CLIPCHILDREN.0,
            ),
            100,
            100,
            600,
            640,
            None,
            None,
            Some(hinstance()),
            None,
        )
    }
    .unwrap_or_default();
    if hwnd.0.is_null() {
        error(
            "WindowBridge Setup",
            "The setup window could not be opened.",
        );
        return 1;
    }
    let _ = HGDIOBJ::default();
    message_loop(hwnd);
    EXIT_CODE.load(Ordering::SeqCst) as i32
}

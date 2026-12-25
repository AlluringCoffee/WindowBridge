//! Manual-gated integration tests for `wb_win32::park::resize_parked` (M5 Part D), using ONLY
//! `wb-testpattern` fixture windows that each test launches itself (without activation) and kills
//! at the end, even on failure.
//!
//! Run: `cargo test -p wb-win32 --test resize_fixture -- --ignored --nocapture --test-threads=1`
#![cfg(windows)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use wb_core::journal::{ParkStrategy, ScreenRect};
use wb_proto::Edge;
use wb_win32::park::{
    ResizeError, RestoreMode, park as do_park, primary_work_area, resize_parked, restore, snapshot,
    verify_parked,
};
use wb_win32::{Capture, find_window, set_dpi_aware, window_info};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, RECT};
use windows::Win32::System::Threading::{
    CreateProcessW, PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTUPINFOW, TerminateProcess,
    WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetForegroundWindow, GetLayeredWindowAttributes, GetWindowLongPtrW, GetWindowRect,
    IsZoomed, SW_SHOWMAXIMIZED, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SetWindowLongPtrW,
    ShowWindow,
};
use windows::core::{PCWSTR, PWSTR};

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|p| p.into_inner())
}

struct Fixture {
    process: HANDLE,
    hwnd: u64,
    pid: u32,
}

impl Fixture {
    fn h(&self) -> HWND {
        HWND(self.hwnd as usize as *mut _)
    }
    fn rect(&self) -> ScreenRect {
        rect_of(self.h())
    }
    fn ex_style(&self) -> u32 {
        // SAFETY: plain query on our own fixture window.
        unsafe { GetWindowLongPtrW(self.h(), GWL_EXSTYLE) as u32 }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: handle came from CreateProcessW and is closed exactly once.
        unsafe {
            let _ = TerminateProcess(self.process, 0);
            let _ = WaitForSingleObject(self.process, 2000);
            let _ = CloseHandle(self.process);
        }
    }
}

fn rect_of(h: HWND) -> ScreenRect {
    let mut r = RECT::default();
    // SAFETY: valid out pointer.
    unsafe { GetWindowRect(h, &mut r) }.expect("GetWindowRect");
    ScreenRect::from_ltrb([r.left, r.top, r.right, r.bottom])
}

fn target_dir() -> std::path::PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(Into::into)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"))
}

fn fixture_exe() -> std::path::PathBuf {
    static EXE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    EXE.get_or_init(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let st = std::process::Command::new(cargo)
            .args(["build", "-p", "wb-testkit", "--release"])
            .status()
            .expect("run cargo build");
        assert!(st.success(), "building wb-testkit failed");
        target_dir().join("release/wb-testpattern.exe")
    })
    .clone()
}

static SEQ: AtomicU64 = AtomicU64::new(0);

/// Launches `wb-testpattern` with `STARTF_USESHOWWINDOW` + `SW_SHOWNOACTIVATE`; `extra` is
/// appended to the command line.
fn launch(pos: (i32, i32), animate: bool, extra: &str) -> Fixture {
    let exe = fixture_exe();
    let title = format!(
        "wb-resize-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let mode = if animate {
        " --animate 60"
    } else {
        " --static"
    };
    let mut cmd = format!(
        "\"{}\" --backend gdi --size 1280x720 --pos {},{} --title {title} --exit-after 120{mode}{extra}",
        exe.display(),
        pos.0,
        pos.1,
    )
    .encode_utf16()
    .chain([0])
    .collect::<Vec<u16>>();
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: SW_SHOWNOACTIVATE.0 as u16,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: `cmd` is a mutable NUL-terminated buffer; structs are valid locals.
    unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            Default::default(),
            None,
            PCWSTR::null(),
            &si,
            &mut pi,
        )
        .expect("CreateProcessW");
        let _ = CloseHandle(pi.hThread);
    }
    let mut fx = Fixture {
        process: pi.hProcess,
        hwnd: 0,
        pid: pi.dwProcessId,
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(h) = find_window(Some(fx.pid), Some(&title)) {
            fx.hwnd = h;
            break;
        }
        assert!(Instant::now() < deadline, "fixture window never appeared");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(400)); // let the first paints settle
    fx
}

fn fg() -> u64 {
    // SAFETY: plain query.
    unsafe { GetForegroundWindow() }.0 as usize as u64
}

fn near(a: ScreenRect, b: ScreenRect) -> bool {
    (a.x - b.x).abs() <= 2
        && (a.y - b.y).abs() <= 2
        && (a.w - b.w).abs() <= 2
        && (a.h - b.h).abs() <= 2
}

const GHOST: ParkStrategy = ParkStrategy::AlphaGhost;

fn capture_size(fx: &Fixture) -> (u32, u32) {
    window_info(fx.hwnd).expect("window_info").frame_size
}

fn alpha_of(fx: &Fixture) -> u8 {
    let mut a = 0u8;
    // SAFETY: valid out pointer, our own fixture window.
    unsafe {
        GetLayeredWindowAttributes(fx.h(), None, Some(&mut a), None).expect("layered attrs");
    }
    a
}

fn assert_ghost_intact(fx: &Fixture, what: &str) {
    assert!(verify_parked(fx.hwnd, GHOST), "{what}: verify_parked false");
    assert_ne!(fx.ex_style() & 0x0008_0000, 0, "{what}: WS_EX_LAYERED lost");
    assert_ne!(fx.ex_style() & 0x20, 0, "{what}: WS_EX_TRANSPARENT lost");
    assert_eq!(alpha_of(fx), 1, "{what}: alpha changed");
}

fn within1(a: (u32, u32), b: (u32, u32)) -> bool {
    a.0.abs_diff(b.0) <= 1 && a.1.abs_diff(b.1) <= 1
}

fn maximise_quietly(fx: &Fixture) {
    let ex = fx.ex_style();
    // SAFETY: our own fixture window; WS_EX_NOACTIVATE only for the duration of the maximise.
    unsafe {
        SetWindowLongPtrW(fx.h(), GWL_EXSTYLE, (ex | 0x0800_0000) as isize);
        let _ = ShowWindow(fx.h(), SW_SHOWMAXIMIZED);
    }
    std::thread::sleep(Duration::from_millis(300));
    // SAFETY: as above.
    unsafe { SetWindowLongPtrW(fx.h(), GWL_EXSTYLE, ex as isize) };
    std::thread::sleep(Duration::from_millis(500));
    assert!(unsafe { IsZoomed(fx.h()) }.as_bool(), "did not maximise");
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn alpha_ghost_resize_exact_clamped_and_capture_follows() {
    let _g = serial();
    set_dpi_aware();
    let wa = primary_work_area().expect("work area");
    let fx = launch((300, 200), true, "");
    let snap = snapshot(fx.hwnd).unwrap();
    let orig_ex = fx.ex_style();
    do_park(fx.hwnd, GHOST, Edge::Left).expect("park");
    assert_ghost_intact(&fx, "after park");
    let fg_parked = fg();
    let before = capture_size(&fx);
    println!("capture before: {before:?}, work area {wa:?}");

    // Capture running during the resizes: it must report a resized frame with the new size.
    let seen: Arc<Mutex<Vec<(u32, u32, bool)>>> = Arc::default();
    let s2 = seen.clone();
    let cap = Capture::start(fx.hwnd, move |f| {
        let mut v = s2.lock().unwrap();
        if f.resized || v.last().is_none_or(|l| (l.0, l.1) != (f.width, f.height)) {
            v.push((f.width, f.height, f.resized));
        }
    })
    .expect("Capture::start");
    std::thread::sleep(Duration::from_millis(500));

    let t0 = Instant::now();
    let o = resize_parked(fx.hwnd, GHOST, Edge::Left, 900, 600).expect("resize 900x600");
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    let got = capture_size(&fx);
    println!("resize 900x600: {o:?} -> capture {got:?} in {ms:.1} ms");
    assert!(within1(got, (900, 600)), "capture size {got:?}");
    assert_eq!(o.old, before);
    assert!(!o.unmaximised);
    assert_ghost_intact(&fx, "after resize");
    assert_eq!(fg(), fg_parked, "resize changed the foreground window");
    assert_ne!(fg(), fx.hwnd);

    std::thread::sleep(Duration::from_millis(600));
    {
        let v = seen.lock().unwrap();
        println!(
            "capture frames with a size change: {:?}",
            &v[..v.len().min(6)]
        );
        assert!(
            v.iter().any(|&(w, h, r)| r && within1((w, h), (900, 600))),
            "no resized capture frame of 900x600: {v:?}"
        );
    }

    // Shrink, then min clamp (160x120), then max clamp (work area).
    let o = resize_parked(fx.hwnd, GHOST, Edge::Left, 640, 480).unwrap();
    assert!(within1(o.new, (640, 480)), "{o:?}");
    let o = resize_parked(fx.hwnd, GHOST, Edge::Left, 10, 10).unwrap();
    println!("min clamp: {o:?}");
    assert_eq!(o.target, (160, 120));
    assert!(within1(o.new, (160, 120)), "{o:?}");
    let o = resize_parked(fx.hwnd, GHOST, Edge::Left, 20000, 20000).unwrap();
    println!("max clamp: {o:?}");
    assert_eq!(o.target, (wa.w as u32, wa.h as u32));
    assert!(within1(o.new, o.target), "{o:?}");
    let o = resize_parked(fx.hwnd, GHOST, Edge::Left, 1000, 700).unwrap();
    assert!(within1(o.new, (1000, 700)), "{o:?}");
    assert_ghost_intact(&fx, "after clamps");
    assert_eq!(fg(), fg_parked);

    // 50 back-to-back resizes: no error, still parked.
    let t0 = Instant::now();
    for i in 0..50u32 {
        resize_parked(fx.hwnd, GHOST, Edge::Left, 600 + i * 6, 400 + i * 4).unwrap();
    }
    println!(
        "50 back-to-back resizes: {:.1} ms each",
        t0.elapsed().as_secs_f64() * 1000.0 / 50.0
    );
    assert_ghost_intact(&fx, "after burst");
    drop(cap);

    restore(&snap, RestoreMode::Original, false).expect("restore");
    assert_eq!(fx.ex_style(), orig_ex);
    assert_eq!(fg(), fg_parked);
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn maximised_ghost_is_unmaximised_stays_parked_and_restores_maximised() {
    let _g = serial();
    set_dpi_aware();
    let fx = launch((300, 200), true, "");
    let ex = fx.ex_style();
    maximise_quietly(&fx);
    let max_rect = fx.rect();
    let snap = snapshot(fx.hwnd).unwrap();
    assert_eq!(snap.placement.show_cmd, 3);

    do_park(fx.hwnd, GHOST, Edge::Left).expect("park");
    assert_ghost_intact(&fx, "parked maximised");
    let fg_parked = fg();
    assert_ne!(fg_parked, fx.hwnd);

    let o = resize_parked(fx.hwnd, GHOST, Edge::Left, 900, 600).expect("resize");
    println!("maximised resize: {o:?} window {:?}", fx.rect());
    assert!(o.unmaximised);
    assert!(!unsafe { IsZoomed(fx.h()) }.as_bool(), "still zoomed");
    assert!(
        within1(capture_size(&fx), (900, 600)),
        "{:?}",
        capture_size(&fx)
    );
    assert_ghost_intact(&fx, "after un-maximising resize");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(fg(), fg_parked, "un-maximise changed the foreground window");
    // a second resize on the now-normal window works
    let o = resize_parked(fx.hwnd, GHOST, Edge::Left, 700, 500).unwrap();
    assert!(!o.unmaximised && within1(o.new, (700, 500)), "{o:?}");

    // Return restores the ORIGINAL placement from the journal entry: maximised again.
    restore(&snap, RestoreMode::Original, false).expect("restore");
    assert!(
        unsafe { IsZoomed(fx.h()) }.as_bool(),
        "restore did not re-maximise"
    );
    assert!(near(fx.rect(), max_rect), "{:?} vs {max_rect:?}", fx.rect());
    assert_eq!(fx.ex_style(), ex);
    assert_eq!(fg(), fg_parked);
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn hung_and_minimised_targets_are_refused_unchanged() {
    let _g = serial();
    set_dpi_aware();
    // Hung: the fixture stops pumping messages 0.3 s after start, for 25 s.
    let hung = launch((300, 200), false, " --hang-after 0.3");
    std::thread::sleep(Duration::from_secs(6)); // IsHungAppWindow turns true after 5 s
    let t0 = Instant::now();
    let r = resize_parked(hung.hwnd, GHOST, Edge::Left, 900, 600);
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!("hung resize: {r:?} in {ms:.1} ms");
    assert_eq!(r.unwrap_err(), ResizeError::Hung);
    assert!(ms < 500.0, "refusal took {ms:.0} ms");
    drop(hung);

    // Minimised.
    let m = launch((300, 200), false, "");
    // SAFETY: our own fixture window.
    unsafe {
        let _ = ShowWindow(m.h(), SW_SHOWMINNOACTIVE);
    }
    std::thread::sleep(Duration::from_millis(400));
    let r = resize_parked(m.hwnd, GHOST, Edge::Left, 900, 600);
    println!("minimised resize: {r:?}");
    assert_eq!(r.unwrap_err(), ResizeError::Minimised);
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn sliver_and_offscreen_stay_parked_after_resize() {
    let _g = serial();
    set_dpi_aware();
    for (strategy, edge) in [
        (ParkStrategy::EdgeSliver, Edge::Left),
        (ParkStrategy::EdgeSliver, Edge::Right),
        (ParkStrategy::Offscreen, Edge::Left),
        (ParkStrategy::Offscreen, Edge::Right),
    ] {
        let fx = launch((300, 200), false, "");
        let snap = snapshot(fx.hwnd).unwrap();
        do_park(fx.hwnd, strategy, edge).expect("park");
        assert!(verify_parked(fx.hwnd, strategy), "{strategy:?}/{edge:?}");
        for (w, h) in [(900, 600), (500, 300), (1400, 800)] {
            let o = resize_parked(fx.hwnd, strategy, edge, w, h).expect("resize");
            println!(
                "{strategy:?}/{edge:?} {w}x{h}: {o:?} window {:?}",
                fx.rect()
            );
            assert!(within1(o.new, (w, h)), "{o:?}");
            assert!(
                verify_parked(fx.hwnd, strategy),
                "{strategy:?}/{edge:?}: not parked after {w}x{h}"
            );
        }
        restore(&snap, RestoreMode::Original, false).expect("restore");
    }
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn maximised_sliver_resize_is_refused() {
    let _g = serial();
    set_dpi_aware();
    let fx = launch((300, 200), false, "");
    maximise_quietly(&fx);
    let snap = snapshot(fx.hwnd).unwrap();
    do_park(fx.hwnd, ParkStrategy::EdgeSliver, Edge::Left).expect("park");
    let r = resize_parked(fx.hwnd, ParkStrategy::EdgeSliver, Edge::Left, 900, 600);
    println!("maximised sliver: {r:?}");
    assert!(matches!(r, Err(ResizeError::Unsupported(_))));
    assert!(verify_parked(fx.hwnd, ParkStrategy::EdgeSliver));
    restore(&snap, RestoreMode::Original, false).expect("restore");
    assert!(unsafe { IsZoomed(fx.h()) }.as_bool());
}

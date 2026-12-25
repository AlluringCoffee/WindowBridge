//! Manual-gated integration tests for `wb_win32::park`, using ONLY `wb-testpattern` fixture windows
//! that each test launches itself (without activation) and kills at the end, even on failure.
//!
//! Run: `cargo test -p wb-win32 --test park_fixture -- --ignored --nocapture --test-threads=1`
#![cfg(windows)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use wb_core::journal::{Journal, LeaseEntry, ParkStrategy, ScreenRect};
use wb_proto::Edge;
use wb_win32::park::{
    self, GoneReason, Identity, RestoreError, RestoreMode, WinEntry, check_identity,
    park as do_park, primary_work_area, restore, snapshot, verify_parked,
};
use wb_win32::{Capture, find_window, set_dpi_aware};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, RECT};
use windows::Win32::System::Threading::{
    CreateProcessW, PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTUPINFOW, TerminateProcess,
    WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GW_HWNDNEXT, GWL_EXSTYLE, GetClassNameW, GetForegroundWindow, GetWindow, GetWindowLongPtrW,
    GetWindowRect, IsWindowVisible, IsZoomed, SW_SHOWMAXIMIZED, SW_SHOWNOACTIVATE,
    SetWindowLongPtrW, ShowWindow,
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

/// Launches `wb-testpattern` with `STARTF_USESHOWWINDOW` + `SW_SHOWNOACTIVATE`.
fn launch(backend: &str, pos: (i32, i32), animate: bool) -> Fixture {
    let exe = fixture_exe();
    let title = format!(
        "wb-park-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let mut cmd = format!(
        "\"{}\" --backend {backend} --size 1280x720 --pos {},{} --title {title} --exit-after 120{}",
        exe.display(),
        pos.0,
        pos.1,
        if animate {
            " --animate 60"
        } else {
            " --static"
        }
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

/// Visible windows below `h` in the z-order (class names), excluding the shell's desktop windows.
fn visible_below(h: HWND) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = h;
    // SAFETY: plain queries on window handles.
    while let Ok(next) = unsafe { GetWindow(cur, GW_HWNDNEXT) } {
        if next.is_invalid() {
            break;
        }
        cur = next;
        let mut buf = [0u16; 128];
        let n = unsafe { GetClassNameW(cur, &mut buf) }.max(0) as usize;
        let class = String::from_utf16_lossy(&buf[..n]);
        if unsafe { IsWindowVisible(cur) }.as_bool() && class != "Progman" && class != "WorkerW" {
            out.push(class);
        }
    }
    out
}

fn assert_centred(r: ScreenRect, wa: ScreenRect, what: &str) -> (i32, i32) {
    // centre error in px (doubled coordinates to stay integral)
    let dx = ((r.x * 2 + r.w) - (wa.x * 2 + wa.w)) / 2;
    let dy = ((r.y * 2 + r.h) - (wa.y * 2 + wa.h)) / 2;
    assert!(
        dx.abs() <= 2 && dy.abs() <= 2,
        "{what}: not centred: rect {r:?} work area {wa:?} err ({dx},{dy})"
    );
    (dx, dy)
}

fn near(a: ScreenRect, b: ScreenRect) -> bool {
    (a.x - b.x).abs() <= 2
        && (a.y - b.y).abs() <= 2
        && (a.w - b.w).abs() <= 2
        && (a.h - b.h).abs() <= 2
}

const STRATEGIES: [(ParkStrategy, Edge); 4] = [
    (ParkStrategy::AlphaGhost, Edge::Left),
    (ParkStrategy::EdgeSliver, Edge::Left),
    (ParkStrategy::EdgeSliver, Edge::Right),
    (ParkStrategy::Offscreen, Edge::Left),
];

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn park_and_restore_per_strategy() {
    let _g = serial();
    set_dpi_aware();
    let wa = primary_work_area().expect("work area");
    let virt = park::virtual_screen();
    println!("work area {wa:?} virtual screen {virt:?}");
    let fx = launch("gdi", (300, 200), true);
    let orig_rect = fx.rect();
    let orig_ex = fx.ex_style();
    let tmp = tempfile::tempdir().unwrap();
    let journal = Journal::open(tmp.path().join("leases")).unwrap();
    let mut worst_ms = 0.0f64;

    for (strategy, edge) in STRATEGIES {
        for mode in [RestoreMode::Centre, RestoreMode::Original] {
            let snap = snapshot(fx.hwnd).expect("snapshot");
            assert_eq!(snap.pid, fx.pid);
            assert_eq!(snap.ex_style, orig_ex);
            assert_eq!(snap.layered, None);
            assert!(
                snap.taskbar_tab_deleted,
                "fixture should have a taskbar button"
            );
            assert_eq!(
                snap.rect,
                [orig_rect.x, orig_rect.y, orig_rect.w, orig_rect.h]
            );
            assert!(
                snap.exe.to_lowercase().ends_with("wb-testpattern.exe"),
                "{}",
                snap.exe
            );
            let entry = LeaseEntry::new_windows("dev", "test-peer", strategy, snap.clone());
            journal.write(&entry).unwrap(); // durable BEFORE the first mutation

            let out = do_park(fx.hwnd, strategy, edge).expect("park");
            assert!(out.taskbar_tab_deleted, "{strategy:?}: DeleteTab failed");
            assert!(
                verify_parked(fx.hwnd, strategy),
                "{strategy:?}/{edge:?}: verify_parked false"
            );
            let parked = fx.rect();
            match strategy {
                ParkStrategy::AlphaGhost => {
                    assert_eq!(parked, orig_rect);
                    assert_ne!(fx.ex_style(), orig_ex);
                    assert_ne!(fx.ex_style() & 0x0008_0000, 0, "WS_EX_LAYERED");
                    assert_ne!(fx.ex_style() & 0x20, 0, "WS_EX_TRANSPARENT");
                    // M4: parked at HWND_BOTTOM, so the OS never hands focus to the ghost.
                    let below = visible_below(fx.h());
                    assert!(
                        below.is_empty(),
                        "AlphaGhost must be at the bottom of the z-order; visible below: {below:?}"
                    );
                }
                ParkStrategy::EdgeSliver => {
                    assert_eq!(fx.ex_style(), orig_ex);
                    assert!(
                        parked.overlap_area(&virt) > 0
                            && parked.overlap_area(&virt) < parked.area()
                    );
                    println!("  sliver {edge:?}: rect {parked:?}");
                }
                ParkStrategy::Offscreen => {
                    assert_eq!(parked.overlap_area(&virt), 0);
                    println!("  offscreen: rect {parked:?}");
                }
            }

            // Crash-sweep shape: everything below comes from the journal file only.
            let t0 = Instant::now();
            let listing = journal.list().unwrap();
            assert!(listing.problems.is_empty());
            assert_eq!(listing.entries.len(), 1);
            let e = listing.entries[0].win().expect("windows entry").clone();
            let rep =
                restore(&e, mode, false).unwrap_or_else(|er| panic!("{strategy:?}/{mode:?}: {er}"));
            journal.remove(&listing.entries[0].lease_id).unwrap();
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            worst_ms = worst_ms.max(ms);
            assert!(journal.list().unwrap().entries.is_empty());

            assert!(rep.visible && unsafe { IsWindowVisible(fx.h()) }.as_bool());
            assert_eq!(
                fx.ex_style(),
                orig_ex,
                "{strategy:?}: ex_style not restored"
            );
            assert!(rep.taskbar_tab_added);
            assert!(!rep.activated);
            let after = fx.rect();
            match mode {
                RestoreMode::Centre => {
                    let (dx, dy) = assert_centred(after, wa, "centre");
                    println!(
                        "{strategy:?}/{edge:?} centre: err ({dx},{dy}) px, {ms:.1} ms (restore itself {:?})",
                        rep.elapsed
                    );
                }
                RestoreMode::Original => {
                    assert_eq!(rep.mode_used, RestoreMode::Original);
                    assert!(
                        near(after, orig_rect),
                        "original placement: {after:?} vs {orig_rect:?}"
                    );
                    println!("{strategy:?}/{edge:?} original: {after:?}, {ms:.1} ms");
                }
            }
            assert!(
                !verify_parked(fx.hwnd, strategy),
                "{strategy:?} still looks parked after restore"
            );
            // Restore lifts the window back to HWND_TOP (below it: at least the other app windows
            // the user has open; at minimum it is no longer the bottom-most one).
            if strategy == ParkStrategy::AlphaGhost {
                let below = visible_below(fx.h());
                println!("  restored {mode:?}: {} visible windows below", below.len());
                assert!(
                    !below.is_empty(),
                    "{mode:?}: restored AlphaGhost window is still at the bottom of the z-order"
                );
            }
            // idempotent: a second restore of the same entry succeeds and changes nothing material
            let again = restore(&e, mode, false).expect("second restore");
            assert!(again.rect_ok);
            assert_eq!(fx.ex_style(), orig_ex);
            // put it back where it was for the next round
            if mode == RestoreMode::Centre {
                let _ = restore(&e, RestoreMode::Original, false);
            }
        }
    }
    assert_ne!(fg(), fx.hwnd, "fixture became the foreground window");
    println!("worst restore (incl. journal list+remove): {worst_ms:.1} ms");
    assert!(worst_ms < 1000.0);
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn maximised_original_and_centre() {
    let _g = serial();
    set_dpi_aware();
    let wa = primary_work_area().expect("work area");
    for (strategy, edge) in STRATEGIES {
        let fx = launch("gdi", (300, 200), true);
        let normal_rect = fx.rect();
        // There is no "maximise without activating" show command (`SW_SHOWMAXNOACTIVE` does not
        // exist in winuser.h), so make our own fixture non-activatable for the duration of the
        // maximise, then put its ex-style back exactly.
        let ex = fx.ex_style();
        // SAFETY: our own fixture window.
        unsafe {
            SetWindowLongPtrW(fx.h(), GWL_EXSTYLE, (ex | 0x0800_0000) as isize); // WS_EX_NOACTIVATE
            let _ = ShowWindow(fx.h(), SW_SHOWMAXIMIZED);
        }
        std::thread::sleep(Duration::from_millis(300));
        unsafe { SetWindowLongPtrW(fx.h(), GWL_EXSTYLE, ex as isize) };
        assert_ne!(fg(), fx.hwnd, "maximising the fixture stole the foreground");
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            unsafe { IsZoomed(fx.h()) }.as_bool(),
            "fixture did not maximise"
        );
        let max_rect = fx.rect();
        let orig_ex = fx.ex_style();
        let snap = snapshot(fx.hwnd).unwrap();
        assert_eq!(snap.placement.show_cmd, 3, "SW_SHOWMAXIMIZED");

        for mode in [RestoreMode::Original, RestoreMode::Centre] {
            do_park(fx.hwnd, strategy, edge).expect("park");
            assert!(verify_parked(fx.hwnd, strategy), "{strategy:?}");
            let rep = restore(&snap, mode, false)
                .unwrap_or_else(|e| panic!("{strategy:?}/{mode:?}: {e}"));
            assert_eq!(fx.ex_style(), orig_ex);
            let zoomed = unsafe { IsZoomed(fx.h()) }.as_bool();
            match mode {
                RestoreMode::Original => {
                    assert!(zoomed, "{strategy:?}: lost maximised state");
                    assert!(near(fx.rect(), max_rect), "{:?} vs {max_rect:?}", fx.rect());
                    println!(
                        "max {strategy:?}/{edge:?} original ok: {:?} in {:?}",
                        fx.rect(),
                        rep.elapsed
                    );
                }
                RestoreMode::Centre => {
                    assert!(!zoomed);
                    let (dx, dy) = assert_centred(fx.rect(), wa, "max centre");
                    println!(
                        "max {strategy:?}/{edge:?} centre ok: err ({dx},{dy}) {:?} (was {normal_rect:?})",
                        rep.elapsed
                    );
                }
            }
            assert_ne!(
                fg(),
                fx.hwnd,
                "{strategy:?}/{mode:?}: restore activated the fixture"
            );
        }
    }
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn wgc_frames_keep_arriving_while_ghosted() {
    let _g = serial();
    set_dpi_aware();
    for backend in ["gdi", "gpu"] {
        let fx = launch(backend, (300, 200), true);
        let snap = snapshot(fx.hwnd).unwrap();
        let orig_ex = fx.ex_style();
        do_park(fx.hwnd, ParkStrategy::AlphaGhost, Edge::Left).expect("park");
        assert!(verify_parked(fx.hwnd, ParkStrategy::AlphaGhost));
        let frames = Arc::new(AtomicU64::new(0));
        let f = frames.clone();
        let cap = Capture::start(fx.hwnd, move |_| {
            f.fetch_add(1, Ordering::Relaxed);
        })
        .expect("Capture::start");
        std::thread::sleep(Duration::from_millis(500)); // warm-up
        let n0 = frames.load(Ordering::Relaxed);
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_secs(3));
        let n = frames.load(Ordering::Relaxed) - n0;
        let fps = n as f64 / t0.elapsed().as_secs_f64();
        println!("{backend}: ghosted capture {n} frames = {fps:.1} fps");
        drop(cap);
        restore(&snap, RestoreMode::Centre, false).expect("restore");
        assert_eq!(fx.ex_style(), orig_ex);
        assert!(fps >= 50.0, "{backend}: only {fps:.1} fps while ghosted");
    }
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn stale_entry_never_touches_the_other_window() {
    let _g = serial();
    set_dpi_aware();
    let a = launch("gdi", (200, 150), false);
    let b = launch("gdi", (700, 300), true);
    let snap_a = snapshot(a.hwnd).unwrap();
    let snap_b = snapshot(b.hwnd).unwrap();
    let (b_rect, b_ex, b_layered) = (b.rect(), b.ex_style(), snap_b.layered);

    // A's window died; its HWND value is now "B" (same value reused) with A's pid / a fake pid.
    let cases: Vec<(&str, WinEntry)> = vec![
        (
            "fake pid",
            WinEntry {
                hwnd: b.hwnd,
                pid: a.pid,
                ..snap_a.clone()
            },
        ),
        (
            "same pid, fake start time",
            WinEntry {
                hwnd: b.hwnd,
                pid: b.pid,
                process_start_filetime: snap_b.process_start_filetime + 1,
                ..snap_b.clone()
            },
        ),
        (
            "fake class",
            WinEntry {
                class: "NotTheClass".into(),
                ..snap_b.clone()
            },
        ),
        (
            "nonexistent hwnd",
            WinEntry {
                hwnd: 0x7fff_fff0,
                ..snap_a.clone()
            },
        ),
    ];
    for (name, entry) in cases {
        let id = check_identity(&entry);
        let Identity::Gone(reason) = id else {
            panic!("{name}: identity matched")
        };
        println!("{name}: Gone({reason})");
        for mode in [RestoreMode::Centre, RestoreMode::Original] {
            match restore(&entry, mode, false) {
                Err(RestoreError::Gone(r)) => assert_eq!(r, reason),
                other => panic!("{name}: expected Gone, got {other:?}"),
            }
        }
        assert_eq!(b.rect(), b_rect, "{name}: other window moved");
        assert_eq!(b.ex_style(), b_ex, "{name}: other window restyled");
        assert_eq!(snapshot(b.hwnd).unwrap().layered, b_layered);
        assert!(!unsafe { IsZoomed(b.h()) }.as_bool());
    }
    assert!(matches!(
        check_identity(&WinEntry {
            pid: b.pid,
            ..snap_b.clone()
        }),
        Identity::Match
    ));
    assert!(matches!(
        check_identity(&WinEntry {
            hwnd: b.hwnd,
            ..snap_a.clone()
        }),
        Identity::Gone(GoneReason::PidMismatch { .. })
    ));
    assert_ne!(fg(), b.hwnd);
    assert_ne!(fg(), a.hwnd);
    drop((a, b));
}

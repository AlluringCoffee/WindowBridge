//! Manual-gated integration tests for `wb_win32::input`: the injector is driven directly against
//! `wb-testpattern --input-log` fixtures (gdi, gdi `--nested`, gpu, `--dpi-unaware`), each parked
//! with AlphaGhost, and the received messages are asserted from the fixture's own log.
//!
//! ONLY fixture windows launched here are touched (launched without activation, parked at
//! `HWND_BOTTOM`, killed on Drop even on failure). No `SetForegroundWindow`, no `SendInput`, no
//! cursor APIs anywhere, including this file.
//!
//! Run: `cargo test -p wb-win32 --test input_fixture -- --ignored --nocapture --test-threads=1`
#![cfg(windows)]

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use wb_core::input_router::{
    Escalator, InputProfile, Kind, Route, RouterState, Verdict, is_interactive_class,
};
use wb_core::journal::ParkStrategy;
use wb_proto::{Button, Edge, InjectOutcome, InputEvent, Mods, Profile, Why};
use wb_win32::input::{Geometry, Injector, classify, geometry};
use wb_win32::park::{park, verify_parked};
use wb_win32::{find_window, set_dpi_aware};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{
    CreateProcessW, PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTUPINFOW, TerminateProcess,
    WaitForSingleObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_MENU, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE;
use windows::core::{PCWSTR, PWSTR};

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|p| p.into_inner())
}

struct Fixture {
    process: HANDLE,
    hwnd: u64,
    log: PathBuf,
    _dir: tempfile::TempDir,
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

fn target_dir() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(Into::into)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"))
}

fn fixture_exe() -> PathBuf {
    static EXE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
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

/// Launches `wb-testpattern --static --input-log` on screen (no activation) and parks it with
/// AlphaGhost.
fn launch(extra: &str, size: (u32, u32), pos: (i32, i32)) -> Fixture {
    set_dpi_aware();
    let exe = fixture_exe();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("input.jsonl");
    let title = format!(
        "wb-input-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let mut cmd = format!(
        "\"{}\" --static --size {}x{} --pos {},{} --title {title} --input-log \"{}\" --exit-after 180 {extra}",
        exe.display(),
        size.0,
        size.1,
        pos.0,
        pos.1,
        log.display()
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
        log,
        _dir: dir,
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(h) = find_window(Some(pi.dwProcessId), Some(&title)) {
            fx.hwnd = h;
            break;
        }
        assert!(Instant::now() < deadline, "fixture window never appeared");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(400));
    park(fx.hwnd, ParkStrategy::AlphaGhost, Edge::Left).expect("park");
    assert!(verify_parked(fx.hwnd, ParkStrategy::AlphaGhost));
    std::thread::sleep(Duration::from_millis(200));
    fx
}

impl Fixture {
    fn geom(&self) -> Geometry {
        geometry(self.hwnd).expect("geometry")
    }

    fn injector(&self) -> Injector {
        Injector::new(self.hwnd, classify(self.hwnd).input)
    }

    fn records(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// Waits until at least `n` records satisfy `pred`, returns the whole log.
    fn wait(&self, n: usize, what: &str, pred: impl Fn(&Value) -> bool) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let r = self.records();
            if r.iter().filter(|v| pred(v)).count() >= n {
                return r;
            }
            if Instant::now() > deadline {
                panic!(
                    "timed out waiting for {n} x {what}; log:\n{}",
                    r.iter()
                        .map(Value::to_string)
                        .collect::<Vec<_>>()
                        .join("\n")
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Source px of client `(cx, cy)`.
    fn src(&self, cx: i32, cy: i32) -> (u32, u32) {
        let g = self.geom();
        (
            (cx + g.client_origin.0) as u32,
            (cy + g.client_origin.1) as u32,
        )
    }
}

fn i(v: &Value, k: &str) -> i64 {
    v[k].as_i64().unwrap_or(i64::MIN)
}

fn is_kind(v: &Value, k: &str) -> bool {
    v["kind"] == k
}

fn click(inj: &mut Injector, fx: &Fixture, cx: i32, cy: i32) {
    let (x, y) = fx.src(cx, cy);
    assert_eq!(
        inj.inject(&InputEvent::PointerMove { x, y, buttons: 0 }),
        InjectOutcome::Delivered
    );
    for pressed in [true, false] {
        assert_eq!(
            inj.inject(&InputEvent::PointerButton {
                x,
                y,
                button: Button::Left,
                pressed,
                click_count: 1
            }),
            InjectOutcome::Delivered
        );
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn key(inj: &mut Injector, hid: u16, pressed: bool, mods: Mods) -> InjectOutcome {
    inj.inject(&InputEvent::Key {
        hid_usage: hid,
        pressed,
        mods,
        repeat: false,
    })
}

const MK_LBUTTON: i64 = 1;

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn classification_of_the_fixtures() {
    let _g = serial();
    let plain = launch("--backend gdi", (640, 400), (200, 150));
    let c = classify(plain.hwnd);
    println!(
        "gdi plain: {:?} via {} in {} us, class {}, exe {}",
        c.profile, c.why, c.classify_us, c.class, c.exe_name
    );
    assert_eq!(c.profile, Profile::SingleCanvas);
    assert!(c.view_only.is_none(), "own fixture must not be view-only");
    assert_eq!(c.class, "WbTestPattern");
    assert!(c.exe_name.eq_ignore_ascii_case("wb-testpattern.exe"));
    assert!(c.classify_us < 5_000, "classify took {} us", c.classify_us);
    drop(plain);
    let nested = launch("--backend gdi --nested", (900, 700), (200, 100));
    let c = classify(nested.hwnd);
    println!("gdi nested: {:?} via {}", c.profile, c.why);
    assert_eq!(c.profile, Profile::NestedWin32);
    assert_eq!(c.input.mouse, Route::Descent);
    assert!(c.classify_us < 5_000);
    drop(nested);
    let gpu = launch("--backend gpu", (640, 400), (200, 150));
    let c = classify(gpu.hwnd);
    println!("gpu: {:?} via {} (class {})", c.profile, c.why, c.class);
    assert_eq!(c.profile, Profile::SingleCanvas);
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn gdi_clicks_land_on_exact_client_pixels() {
    let _g = serial();
    let fx = launch("--backend gdi", (800, 500), (200, 150));
    let g = fx.geom();
    println!("geometry {g:?}");
    assert_eq!(g.client_size, (800, 500));
    let mut inj = fx.injector();
    let (w, h) = (g.client_size.0 as i32, g.client_size.1 as i32);
    let pts = [
        (0, 0),
        (w - 1, 0),
        (0, h - 1),
        (w - 1, h - 1),
        (1, 1),
        (w / 2, h / 2),
        (123, 77),
        (640, 321),
        (7, 480),
        (799, 250),
    ];
    for &(cx, cy) in &pts {
        click(&mut inj, &fx, cx, cy);
    }
    let recs = fx.wait(pts.len() * 2, "button records", |v| is_kind(v, "button"));
    let btn: Vec<&Value> = recs.iter().filter(|v| is_kind(v, "button")).collect();
    for (n, &(cx, cy)) in pts.iter().enumerate() {
        let (d, u) = (btn[n * 2], btn[n * 2 + 1]);
        assert_eq!(
            (d["pressed"].as_bool(), u["pressed"].as_bool()),
            (Some(true), Some(false))
        );
        assert_eq!(
            (i(d, "x"), i(d, "y")),
            (i64::from(cx), i64::from(cy)),
            "down #{n}"
        );
        assert_eq!(
            (i(u, "x"), i(u, "y")),
            (i64::from(cx), i64::from(cy)),
            "up #{n}"
        );
        assert_eq!(i(d, "wparam") & 0x7F, MK_LBUTTON, "MK on down #{n}");
        assert_eq!(i(u, "wparam") & 0x7F, 0, "MK on up #{n}");
        assert_eq!(d["target"], "WbTestPattern");
    }
    // Outside the client area (title bar / frame): rejected, nothing posted.
    let before = fx.records().len();
    assert_eq!(
        inj.inject(&InputEvent::PointerButton {
            x: 0,
            y: 0,
            button: Button::Left,
            pressed: true,
            click_count: 1
        }),
        InjectOutcome::Rejected(Why::OutOfBounds)
    );
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(fx.records().len(), before);
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn gdi_drag_keeps_mk_lbutton_and_dblclk_follows_cs_dblclks() {
    let _g = serial();
    let fx = launch("--backend gdi", (800, 500), (200, 150));
    let mut inj = fx.injector();
    let (x0, y0) = fx.src(100, 100);
    let down = |p: bool, x, y| InputEvent::PointerButton {
        x,
        y,
        button: Button::Left,
        pressed: p,
        click_count: 1,
    };
    inj.inject(&InputEvent::PointerMove {
        x: x0,
        y: y0,
        buttons: 0,
    });
    inj.inject(&down(true, x0, y0));
    std::thread::sleep(Duration::from_millis(20));
    for k in 1..=10u32 {
        let (x, y) = fx.src(100 + 20 * k as i32, 100 + 10 * k as i32);
        inj.inject(&InputEvent::PointerMove { x, y, buttons: 1 });
        std::thread::sleep(Duration::from_millis(8));
    }
    let (x1, y1) = fx.src(300, 200);
    inj.inject(&down(false, x1, y1));
    let recs = fx.wait(1, "up", |v| is_kind(v, "button") && v["pressed"] == false);
    let d = recs
        .iter()
        .position(|v| is_kind(v, "button") && v["pressed"] == true)
        .unwrap();
    let u = recs
        .iter()
        .position(|v| is_kind(v, "button") && v["pressed"] == false)
        .unwrap();
    let moves: Vec<&Value> = recs[d..u]
        .iter()
        .filter(|v| is_kind(v, "mouse_move"))
        .collect();
    assert_eq!(moves.len(), 10, "{moves:?}");
    assert!(
        moves.iter().all(|m| i(m, "wparam") & MK_LBUTTON != 0),
        "MK_LBUTTON on every drag move"
    );
    assert_eq!((i(moves[9], "x"), i(moves[9], "y")), (300, 200));
    assert_eq!(i(&recs[u], "wparam") & 0x7F, 0);
    assert_eq!((i(&recs[u], "x"), i(&recs[u], "y")), (300, 200));

    // Double click on a CS_DBLCLKS leaf (the fixture class has it): down, up, DBLCLK, up.
    assert!(wb_win32::input::class_has_dblclks(fx.hwnd));
    let n0 = fx.records().len();
    let (x, y) = fx.src(400, 300);
    inj.inject(&InputEvent::PointerMove { x, y, buttons: 0 });
    for _ in 0..2 {
        inj.inject(&down(true, x, y));
        std::thread::sleep(Duration::from_millis(20));
        inj.inject(&down(false, x, y));
        std::thread::sleep(Duration::from_millis(40));
    }
    let recs = fx.wait(1, "dblclick", |v| is_kind(v, "dblclick"));
    let seq: Vec<String> = recs[n0..]
        .iter()
        .filter(|v| is_kind(v, "button") || is_kind(v, "dblclick"))
        .map(|v| {
            if is_kind(v, "dblclick") {
                "dbl".to_string()
            } else if v["pressed"] == true {
                "down".into()
            } else {
                "up".into()
            }
        })
        .collect();
    assert_eq!(seq, ["down", "up", "dbl", "up"]);
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn gdi_wheel_is_120_with_screen_coordinate_lparam() {
    let _g = serial();
    let fx = launch("--backend gdi", (800, 500), (200, 150));
    let mut inj = fx.injector();
    let (x, y) = fx.src(250, 180);
    for (dx, dy) in [(0, 120), (0, -120), (120, 0), (-120, 0)] {
        assert_eq!(
            inj.inject(&InputEvent::Wheel {
                x,
                y,
                dx_v120: dx,
                dy_v120: dy
            }),
            InjectOutcome::Delivered
        );
        std::thread::sleep(Duration::from_millis(15));
    }
    let recs = fx.wait(4, "wheel", |v| is_kind(v, "wheel") || is_kind(v, "hwheel"));
    let w: Vec<&Value> = recs
        .iter()
        .filter(|v| is_kind(v, "wheel") || is_kind(v, "hwheel"))
        .collect();
    let g = fx.geom();
    for (n, (kind, delta)) in [
        ("wheel", 120),
        ("wheel", -120),
        ("hwheel", 120),
        ("hwheel", -120),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(w[n]["kind"], kind);
        assert_eq!(i(w[n], "delta"), delta);
        // lParam is in SCREEN coordinates computed from the window's current position.
        assert_eq!(
            (i(w[n], "screen_x"), i(w[n], "screen_y")),
            (
                i64::from(g.client_screen.0 + 250),
                i64::from(g.client_screen.1 + 180)
            )
        );
        assert_eq!((i(w[n], "x"), i(w[n], "y")), (250, 180));
    }
    // High-resolution deltas accumulate into whole notches: 3 x 40 -> one 120.
    let n0 = fx.records().len();
    for _ in 0..3 {
        inj.inject(&InputEvent::Wheel {
            x,
            y,
            dx_v120: 0,
            dy_v120: 40,
        });
    }
    let recs = fx.wait(1, "accumulated wheel", |v| is_kind(v, "wheel"));
    let acc: Vec<i64> = recs[n0..]
        .iter()
        .filter(|v| is_kind(v, "wheel"))
        .map(|v| i(v, "delta"))
        .collect();
    assert_eq!(acc, [120]);
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn gdi_text_arrives_exactly_as_wm_char_units() {
    let _g = serial();
    let fx = launch("--backend gdi", (800, 500), (200, 150));
    let mut inj = fx.injector();
    let text = "H\u{e9}llo \u{2713} \u{6f22}\u{5b57} \u{1f600}";
    assert_eq!(
        inj.inject(&InputEvent::Text { utf8: text.into() }),
        InjectOutcome::Delivered
    );
    let units: Vec<u16> = text.encode_utf16().collect();
    let recs = fx.wait(units.len(), "char", |v| is_kind(v, "char"));
    let chars: Vec<&Value> = recs.iter().filter(|v| is_kind(v, "char")).collect();
    // Exactly the UTF-16 units, in order (surrogate pair included); no key records at all (the
    // printable key's WM_KEYDOWN must never be posted).
    let got: Vec<u16> = chars
        .iter()
        .map(|v| v["wparam"].as_u64().unwrap() as u16)
        .collect();
    assert_eq!(got, units);
    assert_eq!(recs.iter().filter(|v| is_kind(v, "key")).count(), 0);
    let joined: String = chars.iter().filter_map(|v| v["ch"].as_str()).collect();
    assert_eq!(joined, text);
    // Control characters are dropped, not typed.
    let n = fx.records().len();
    inj.inject(&InputEvent::Text {
        utf8: "\r\n\t".into(),
    });
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(fx.records().len(), n);
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn gdi_keys_modifiers_and_alt() {
    let _g = serial();
    let fx = launch("--backend gdi", (800, 500), (200, 150));
    let mut inj = fx.injector();
    let none = Mods::empty();
    // Enter, Backspace, Left, Right.
    for hid in [0x28u16, 0x2A, 0x50, 0x4F] {
        assert_eq!(key(&mut inj, hid, true, none), InjectOutcome::Delivered);
        assert_eq!(key(&mut inj, hid, false, none), InjectOutcome::Delivered);
    }
    let recs = fx.wait(8, "key", |v| is_kind(v, "key"));
    let keys: Vec<&Value> = recs.iter().filter(|v| is_kind(v, "key")).collect();
    let expect = [(0x0D, false), (0x08, false), (0x25, true), (0x27, true)];
    for (n, (vk, ext)) in expect.into_iter().enumerate() {
        let (d, u) = (keys[n * 2], keys[n * 2 + 1]);
        assert_eq!(
            (i(d, "vk"), d["pressed"].as_bool(), d["extended"].as_bool()),
            (vk, Some(true), Some(ext))
        );
        assert_eq!((i(u, "vk"), u["pressed"].as_bool()), (vk, Some(false)));
        assert!(i(d, "scan") > 0, "scan code set");
        let (dl, ul) = (i(d, "lparam") as u32, i(u, "lparam") as u32);
        assert_eq!(
            dl >> 30,
            0b00,
            "key-down: previous state 0, transition 0: {dl:#x}"
        );
        assert_eq!(
            ul >> 30,
            0b11,
            "key-up: previous state 1, transition 1: {ul:#x}"
        );
        assert_eq!(dl & 0xFFFF, 1, "repeat count 1");
        assert_eq!(d["msg"], "WM_KEYDOWN");
        assert_eq!(u["msg"], "WM_KEYUP");
    }
    // Auto-repeat sets the previous-state bit.
    inj.inject(&InputEvent::Key {
        hid_usage: 0x51,
        pressed: true,
        mods: none,
        repeat: false,
    });
    inj.inject(&InputEvent::Key {
        hid_usage: 0x51,
        pressed: true,
        mods: none,
        repeat: true,
    });
    inj.inject(&InputEvent::Key {
        hid_usage: 0x51,
        pressed: false,
        mods: none,
        repeat: false,
    });
    let recs = fx.wait(3, "down arrow", |v| is_kind(v, "key") && i(v, "vk") == 0x28);
    let dn: Vec<&Value> = recs
        .iter()
        .filter(|v| is_kind(v, "key") && i(v, "vk") == 0x28)
        .collect();
    assert_eq!(dn[1]["repeat"], true);

    // Ctrl+A through the attach worker: the target sees Ctrl held (GetKeyState on its thread),
    // and our async key state is untouched.
    let async_down = |vk: u16| (unsafe { GetAsyncKeyState(i32::from(vk)) } as u16) & 0x8000 != 0;
    let before = [
        async_down(VK_CONTROL.0),
        async_down(VK_SHIFT.0),
        async_down(VK_MENU.0),
    ];
    assert_eq!(
        key(&mut inj, 0x04, true, Mods::CTRL),
        InjectOutcome::Delivered
    );
    assert_eq!(
        key(&mut inj, 0x04, false, Mods::CTRL),
        InjectOutcome::Delivered
    );
    let recs = fx.wait(2, "ctrl+a", |v| is_kind(v, "key") && i(v, "vk") == 0x41);
    let a: Vec<&Value> = recs
        .iter()
        .filter(|v| is_kind(v, "key") && i(v, "vk") == 0x41)
        .collect();
    assert_eq!(
        a[0]["mods"]["ctrl"], true,
        "target thread saw Ctrl held: {}",
        a[0]
    );
    assert_eq!(a[0]["mods"]["shift"], false);
    let after = [
        async_down(VK_CONTROL.0),
        async_down(VK_SHIFT.0),
        async_down(VK_MENU.0),
    ];
    assert_eq!(before, after, "GetAsyncKeyState of Ctrl/Shift/Alt changed");
    let st = inj.stats();
    assert!(st.attach_ok >= 2, "{st:?}");
    // And once more: the state the worker restored must read as released on the target thread.
    inj.inject(&InputEvent::Key {
        hid_usage: 0x05,
        pressed: true,
        mods: none,
        repeat: false,
    });
    let recs = fx.wait(1, "plain b", |v| is_kind(v, "key") && i(v, "vk") == 0x42);
    let b = recs
        .iter()
        .find(|v| is_kind(v, "key") && i(v, "vk") == 0x42)
        .unwrap();
    assert_eq!(b["mods"]["ctrl"], false);

    // Alt+F -> WM_SYSKEYDOWN with the context bit; Alt visible to the target.
    assert_eq!(
        key(&mut inj, 0x09, true, Mods::ALT),
        InjectOutcome::Delivered
    );
    assert_eq!(
        key(&mut inj, 0x09, false, Mods::ALT),
        InjectOutcome::Delivered
    );
    let recs = fx.wait(2, "alt+f", |v| is_kind(v, "key") && i(v, "vk") == 0x46);
    let f: Vec<&Value> = recs
        .iter()
        .filter(|v| is_kind(v, "key") && i(v, "vk") == 0x46)
        .collect();
    assert_eq!(f[0]["msg"], "WM_SYSKEYDOWN");
    assert_eq!(f[1]["msg"], "WM_SYSKEYUP");
    assert_ne!(
        (i(f[0], "lparam") as u32) & (1 << 29),
        0,
        "context code (Alt down)"
    );
    assert_eq!(f[0]["mods"]["alt"], true);
    assert_eq!(
        before,
        [
            async_down(VK_CONTROL.0),
            async_down(VK_SHIFT.0),
            async_down(VK_MENU.0)
        ]
    );
    // Windows key and unknown usages are refused, nothing posted.
    assert_eq!(
        key(&mut inj, 0xE3, true, none),
        InjectOutcome::Rejected(Why::Blocked)
    );
    assert_eq!(
        key(&mut inj, 0x1234, true, none),
        InjectOutcome::Rejected(Why::Blocked)
    );
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn nested_descends_to_the_leaf_and_maps_coordinates() {
    let _g = serial();
    let fx = launch("--backend gdi --nested", (900, 700), (150, 80));
    let mut inj = fx.injector();
    assert_eq!(inj.profile().mouse, Route::Descent);
    // Children (gdi.rs): Button (10,10) 200x30, Edit (10,50) 200x24, list (10,84), scrollbar.
    click(&mut inj, &fx, 50, 25);
    click(&mut inj, &fx, 700, 300);
    let recs = fx.wait(4, "button records", |v| is_kind(v, "button"));
    let b: Vec<&Value> = recs.iter().filter(|v| is_kind(v, "button")).collect();
    assert_eq!(
        b[0]["target"].as_str().map(str::to_lowercase),
        Some("button".into()),
        "{}",
        b[0]
    );
    assert_eq!(b[0]["wparam"], 1);
    assert_eq!(
        (i(b[0], "x"), i(b[0], "y")),
        (40, 15),
        "leaf-relative coordinates"
    );
    assert_ne!(
        b[0]["hwnd"], b[2]["hwnd"],
        "second click went to the canvas, not the Button"
    );
    assert_eq!(b[2]["target"], "WbTestPattern");
    assert_eq!((i(b[2], "x"), i(b[2], "y")), (700, 300));
    println!("leaf class of the last press: {}", inj.leaf_class());
    // Text still arrives (hwndFocus or the top-level).
    inj.inject(&InputEvent::Text { utf8: "ok".into() });
    fx.wait(2, "char", |v| is_kind(v, "char"));
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn blank_canvas_clicks_never_escalate() {
    let _g = serial();
    let fx = launch("--backend gdi", (800, 500), (200, 150));
    let mut inj = fx.injector();
    let before = inj.profile();
    let mut state = RouterState::new(before, false);
    let mut esc = Escalator::new(false);
    let t0 = Instant::now();
    for n in 0..20 {
        let (cx, cy) = (30 + n * 35, 40 + (n % 7) * 60);
        let snap = inj.snapshot();
        click(&mut inj, &fx, cx, cy);
        std::thread::sleep(Duration::from_millis(80));
        let effect = inj.effect_since(&snap);
        let v = esc.on_click(
            t0.elapsed().as_millis() as u64,
            cx,
            cy,
            is_interactive_class(inj.leaf_class()),
            false,
            effect,
        );
        assert_ne!(v, Verdict::Escalate, "false escalation at click {n}");
        if v == Verdict::Escalate {
            state.escalate(Kind::Mouse);
        }
    }
    assert_eq!(state.profile, before);
    assert_eq!(inj.profile(), before);
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn dpi_unaware_fixture_clicks_land_correctly() {
    let _g = serial();
    let fx = launch("--backend gdi --dpi-unaware", (800, 500), (200, 150));
    let c = classify(fx.hwnd);
    println!("dpi awareness of the fixture window: {}", c.dpi_awareness);
    assert_eq!(c.dpi_awareness, 0, "fixture must be DPI-unaware");
    let mut inj = fx.injector();
    let g = fx.geom();
    println!("geometry {g:?}");
    let pts = [(0, 0), (399, 249), (123, 77)];
    for &(cx, cy) in &pts {
        click(&mut inj, &fx, cx, cy);
    }
    let recs = fx.wait(pts.len() * 2, "button", |v| is_kind(v, "button"));
    let b: Vec<&Value> = recs.iter().filter(|v| is_kind(v, "button")).collect();
    // Coordinates the unaware window sees are in its virtualised space: physical * 96 / dpi.
    let scale = |v: i32| (f64::from(v) * 96.0 / f64::from(monitor_dpi())).round() as i64;
    for (n, &(cx, cy)) in pts.iter().enumerate() {
        assert_eq!(
            (i(b[n * 2], "x"), i(b[n * 2], "y")),
            (scale(cx), scale(cy)),
            "point {n} (monitor dpi {})",
            monitor_dpi()
        );
    }
    inj.inject(&InputEvent::Wheel {
        x: fx.src(100, 100).0,
        y: fx.src(100, 100).1,
        dx_v120: 0,
        dy_v120: 120,
    });
    fx.wait(1, "wheel", |v| is_kind(v, "wheel"));
}

fn monitor_dpi() -> u32 {
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromWindow};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow;
    // SAFETY: plain queries.
    unsafe {
        let m = MonitorFromWindow(GetDesktopWindow(), MONITOR_DEFAULTTOPRIMARY);
        let (mut x, mut y) = (96, 96);
        let _ = GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut x, &mut y);
        x
    }
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn gpu_clicks_wheel_and_keys() {
    let _g = serial();
    let fx = launch("--backend gpu", (800, 500), (200, 150));
    let mut inj = fx.injector();
    let g = fx.geom();
    println!("gpu geometry {g:?}");
    for &(cx, cy) in &[(0, 0), (799, 499), (321, 123)] {
        click(&mut inj, &fx, cx, cy);
    }
    let recs = fx.wait(6, "MouseInput", |v| is_kind(v, "button"));
    // winit may add synthetic records around a focus change, so look for the exact down and up
    // of every click by position instead of by index.
    for (n, &(cx, cy)) in [(0, 0), (799, 499), (321, 123)].iter().enumerate() {
        for pressed in [true, false] {
            assert!(
                recs.iter().any(|v| is_kind(v, "button")
                    && v["pressed"] == pressed
                    && (i(v, "x"), i(v, "y")) == (cx, cy)),
                "gpu click #{n} pressed={pressed} at ({cx},{cy}) missing"
            );
        }
    }
    let (x, y) = fx.src(200, 200);
    inj.inject(&InputEvent::Wheel {
        x,
        y,
        dx_v120: 0,
        dy_v120: 120,
    });
    inj.inject(&InputEvent::Wheel {
        x,
        y,
        dx_v120: 0,
        dy_v120: -120,
    });
    let recs = fx.wait(2, "wheel", |v| is_kind(v, "wheel"));
    let w: Vec<i64> = recs
        .iter()
        .filter(|v| is_kind(v, "wheel"))
        .map(|v| i(v, "delta"))
        .collect();
    // winit may report a wheel record twice around a focus change: order and values matter.
    let up = w.iter().position(|&d| d == 120).expect("+120 missing");
    assert!(w[up..].contains(&-120), "wheel deltas {w:?}");
    assert!(w.iter().all(|&d| d.abs() == 120), "wheel deltas {w:?}");
    key(&mut inj, 0x28, true, Mods::empty());
    key(&mut inj, 0x28, false, Mods::empty());
    let recs = fx.wait(2, "Enter", |v| is_kind(v, "key"));
    assert!(
        recs.iter()
            .any(|v| is_kind(v, "key") && v["code"] == "Enter" && v["pressed"] == true)
    );
    // winit ignores WM_CHAR without a key event (documented limitation): text is not asserted.
    // Double click: the winit class has no CS_DBLCLKS, so two plain down/up pairs arrive.
    let dbl = wb_win32::input::class_has_dblclks(fx.hwnd);
    println!("winit class has CS_DBLCLKS: {dbl}");
    let n0 = fx.records().len();
    let (x, y) = fx.src(400, 300);
    for _ in 0..2 {
        for pressed in [true, false] {
            inj.inject(&InputEvent::PointerButton {
                x,
                y,
                button: Button::Left,
                pressed,
                click_count: 1,
            });
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let recs = fx.wait(4, "second click", |v| is_kind(v, "button"));
    assert_eq!(
        recs[n0..].iter().filter(|v| is_kind(v, "button")).count(),
        4
    );
}

#[test]
#[ignore = "launches GUI fixture windows; run explicitly with --ignored"]
fn view_only_profile_posts_nothing() {
    let _g = serial();
    let fx = launch("--backend gdi", (640, 400), (200, 150));
    let mut inj = Injector::new(fx.hwnd, InputProfile::view_only());
    let (x, y) = fx.src(100, 100);
    assert_eq!(
        inj.inject(&InputEvent::PointerButton {
            x,
            y,
            button: Button::Left,
            pressed: true,
            click_count: 1
        }),
        InjectOutcome::Rejected(Why::ViewOnly)
    );
    assert_eq!(
        key(&mut inj, 0x28, true, Mods::empty()),
        InjectOutcome::Rejected(Why::ViewOnly)
    );
    assert_eq!(
        inj.inject(&InputEvent::Text { utf8: "x".into() }),
        InjectOutcome::Rejected(Why::ViewOnly)
    );
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        fx.records()
            .iter()
            .all(|v| !is_kind(v, "button") && !is_kind(v, "char"))
    );
}

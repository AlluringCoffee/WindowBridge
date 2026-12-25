//! Manual-gated integration test: captures the `wb-testpattern` GDI fixture (a window this test
//! launches itself). Run with `cargo test -p wb-win32 --test capture_fixture -- --ignored --nocapture`.
#![cfg(windows)]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wb_win32::{Capture, find_window, window_info};

struct Fixture {
    child: Child,
    hwnd: u64,
    pid: u32,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn workspace_target() -> std::path::PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(Into::into)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"))
}

fn build_fixture() -> std::path::PathBuf {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let st = Command::new(cargo)
        .args(["build", "-p", "wb-testkit", "--release"])
        .status()
        .expect("run cargo build");
    assert!(st.success(), "building wb-testkit failed");
    workspace_target().join("release/wb-testpattern.exe")
}

fn launch(exe: &std::path::Path, mode: &[&str], title: &str) -> Fixture {
    let mut child = Command::new(exe)
        .args(["--backend", "gdi"])
        .args(mode)
        .args(["--size", "1280x720", "--title", title, "--exit-after", "20"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn wb-testpattern");
    let mut lines = BufReader::new(child.stdout.take().expect("stdout"));
    let mut line = String::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    let (hwnd, pid) = loop {
        line.clear();
        if Instant::now() > deadline || lines.read_line(&mut line).unwrap_or(0) == 0 {
            let _ = child.kill();
            panic!("fixture never printed ready");
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim())
            && v["event"] == "ready"
        {
            break (
                v["hwnd"].as_u64().expect("hwnd in ready"),
                v["pid"].as_u64().expect("pid") as u32,
            );
        }
    };
    // Keep draining stdout so the fixture never blocks on a full pipe.
    std::thread::spawn(move || for _ in lines.lines() {});
    Fixture { child, hwnd, pid }
}

#[derive(Default)]
struct Probe {
    frames: AtomicU64,
    partial: AtomicU64,
    first: Mutex<Option<(u32, u32, bool)>>,
    bad_len: AtomicU64,
}

fn run_capture(hwnd: u64, secs: f64) -> (Arc<Probe>, f64) {
    let probe = Arc::new(Probe::default());
    let p = probe.clone();
    let cap = Capture::start(hwnd, move |f| {
        if f.data.len() != f.width as usize * f.height as usize * 4 {
            p.bad_len.fetch_add(1, Ordering::Relaxed);
        }
        if f.hint.is_some() {
            p.partial.fetch_add(1, Ordering::Relaxed);
        }
        p.first
            .lock()
            .unwrap()
            .get_or_insert((f.width, f.height, f.resized));
        p.frames.fetch_add(1, Ordering::Relaxed);
    })
    .expect("Capture::start");
    let t0 = Instant::now();
    std::thread::sleep(Duration::from_secs_f64(secs));
    let elapsed = t0.elapsed().as_secs_f64();
    drop(cap);
    let after = probe.frames.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        after,
        probe.frames.load(Ordering::Relaxed),
        "callback ran after drop"
    );
    (probe, elapsed)
}

#[test]
#[ignore = "launches a GUI fixture window; run explicitly with --ignored"]
fn capture_gdi_fixture() {
    wb_win32::set_dpi_aware();
    let exe = build_fixture();

    // Animated: >= 100 frames in 2 s at the source's 60 fps.
    let fx = launch(&exe, &["--animate", "60"], "wb-m2-cap");
    assert_eq!(find_window(Some(fx.pid), Some("wb-m2-cap")), Some(fx.hwnd));
    let info = window_info(fx.hwnd).expect("window_info");
    println!("window_info: {info:?}");
    assert_eq!(info.pid, fx.pid);
    assert_eq!(info.title, "wb-m2-cap");
    assert!(
        info.exe_name.eq_ignore_ascii_case("wb-testpattern.exe"),
        "{}",
        info.exe_name
    );
    std::thread::sleep(Duration::from_millis(500));
    let (probe, secs) = run_capture(fx.hwnd, 2.0);
    let n = probe.frames.load(Ordering::Relaxed);
    let first = probe.first.lock().unwrap().expect("a frame");
    println!(
        "animate-60: {n} frames in {secs:.2}s = {:.1} fps; partial-readback frames {}; first frame {}x{} resized={}",
        n as f64 / secs,
        probe.partial.load(Ordering::Relaxed),
        first.0,
        first.1,
        first.2
    );
    assert_eq!(probe.bad_len.load(Ordering::Relaxed), 0);
    assert!(n >= 100, "only {n} frames");
    assert!(first.2, "first frame must be flagged resized");
    assert_eq!(
        (first.0, first.1),
        info.frame_size,
        "capture size = extended frame bounds"
    );
    println!(
        "client {:?} offset {:?} frame {:?}",
        info.client_size, info.client_offset, info.frame_size
    );
    drop(fx);

    // Static: after the first frame, only a handful over 3 s.
    let fx = launch(&exe, &["--static"], "wb-m2-cap-static");
    std::thread::sleep(Duration::from_millis(800));
    let (probe, _) = run_capture(fx.hwnd, 3.0);
    let n = probe.frames.load(Ordering::Relaxed);
    println!("static: {n} frames in 3 s (including the first)");
    assert!(n >= 1, "no first frame");
    assert!(n <= 1 + 5, "static window produced {n} frames");
    drop(fx);

    // Caret: tiny repaints must take the partial-readback path and carry a hint.
    let fx = launch(&exe, &["--caret"], "wb-m2-cap-caret");
    std::thread::sleep(Duration::from_millis(800));
    let (probe, _) = run_capture(fx.hwnd, 3.0);
    let (n, partial) = (
        probe.frames.load(Ordering::Relaxed),
        probe.partial.load(Ordering::Relaxed),
    );
    println!("caret: {n} frames in 3 s, {partial} with a dirty hint (partial readback)");
    assert!(partial >= 1, "caret frames never used the partial path");
    drop(fx);
}

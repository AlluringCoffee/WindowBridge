//! Live KWin integration test. Run ON linux-ai (Plasma Wayland session):
//!   cargo build -p wb-testkit --bin wb-testpattern && cargo test -p wb-linux -- --ignored --nocapture
//! It launches its own `wb-testpattern` fixture and only ever touches that window.
#![cfg(target_os = "linux")]

use std::process::Command;
use std::time::{Duration, Instant};
use wb_linux::{KwinBridge, Rect, WindowSelector};

const TITLE: &str = "wb-m4a-fixture";
const UNIT: &str = "wb-m4a-fixture";

fn sh(cmd: &str, args: &[&str]) -> String {
    let o = Command::new(cmd).args(args).output().expect("spawn");
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

struct Fixture;
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = Command::new("systemctl")
            .args(["--user", "stop", &format!("{UNIT}.service")])
            .output();
    }
}

fn testpattern_bin() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("WB_TESTPATTERN") {
        return p.into();
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
    for profile in ["debug", "release"] {
        let p = root.join(profile).join("wb-testpattern");
        if p.exists() {
            return p;
        }
    }
    panic!("wb-testpattern not built (cargo build -p wb-testkit --bin wb-testpattern)");
}

fn pct(v: &[f64], p: f64) -> f64 {
    let i = ((v.len() as f64 - 1.0) * p).round() as usize;
    v[i]
}

#[tokio::test]
#[ignore = "needs a live KWin Wayland session; run on linux-ai"]
async fn place_roundtrip_on_fixture() {
    let bridge = KwinBridge::connect().await.expect("connect");

    // A second bridge in the same session must fail with a clear error.
    let dup = KwinBridge::connect()
        .await
        .err()
        .expect("name must be taken");
    assert!(dup.to_string().contains("already owned"), "{dup}");

    let outs = bridge.outputs().await.expect("outputs");
    println!("outputs: {outs:#?}");
    assert!(!outs.is_empty());
    assert!(outs[0].work_area.width > 0 && outs[0].geometry.width >= outs[0].work_area.width);

    let _ = Command::new("systemctl")
        .args(["--user", "stop", &format!("{UNIT}.service")])
        .output();
    let wayland = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-1".into());
    let xdg = std::env::var("XDG_RUNTIME_DIR").unwrap();
    let bin = testpattern_bin();
    let st = Command::new("systemd-run")
        .args(["--user", "--quiet", "--collect", &format!("--unit={UNIT}")])
        .args([
            "-E",
            &format!("WAYLAND_DISPLAY={wayland}"),
            "-E",
            &format!("XDG_RUNTIME_DIR={xdg}"),
        ])
        .arg("--")
        .arg(&bin)
        .args([
            "--backend",
            "gpu",
            "--static",
            "--title",
            TITLE,
            "--size",
            "640x360",
        ])
        .status()
        .expect("systemd-run");
    assert!(st.success());
    let _fixture = Fixture;

    let mut pid = 0u32;
    for _ in 0..50 {
        pid = sh(
            "systemctl",
            &[
                "--user",
                "show",
                "-p",
                "MainPID",
                "--value",
                &format!("{UNIT}.service"),
            ],
        )
        .parse()
        .unwrap_or(0);
        if pid != 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_ne!(pid, 0, "fixture did not start");

    // Learn the class/app_id the compositor reports for our own pid (read-only, pid-filtered).
    let t0 = Instant::now();
    let mut info = serde_json::Value::Null;
    while t0.elapsed() < Duration::from_secs(15) {
        info = bridge
            .run_script_with(
                "probe",
                r#"return workspace.windowList().filter(function (w) { return w.pid === P.pid; })
                     .map(function (w) { return { class: String(w.resourceClass), df: String(w.desktopFileName), caption: String(w.caption) }; });"#,
                &serde_json::json!({ "pid": pid }),
            )
            .await
            .unwrap();
        if info.as_array().is_some_and(|a| !a.is_empty()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!(
        "fixture pid {pid} windows: {info}  (appeared after {:?})",
        t0.elapsed()
    );
    let w = &info.as_array().expect("fixture window never appeared")[0];
    let class = w["class"].as_str().unwrap().to_string();
    assert!(w["caption"].as_str().unwrap().starts_with(TITLE));

    let sel = WindowSelector::new(pid, class.clone(), TITLE);
    let found = bridge.find(&sel).await.unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].pid, pid);

    // A selector with a wrong pid / class / caption must match nothing and refuse to act.
    for bad in [
        WindowSelector::new(pid + 1, class.clone(), TITLE),
        WindowSelector::new(pid, "definitely-not-a-class", TITLE),
        WindowSelector::new(pid, class.clone(), "nope-"),
    ] {
        assert!(bridge.find(&bad).await.unwrap().is_empty());
        let e = bridge
            .place(&bad, Rect::new(5, 5, 100, 100), true)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("no window matches"), "{e}");
    }

    let before = bridge.window_geometry(&sel).await.unwrap();
    println!("geometry before: {before:?}");

    // Place at (100,100) with keep_above; read back in the same script and independently.
    let want = Rect::new(100, 100, before.width, before.height);
    let placed = bridge.place(&sel, want, true).await.unwrap();
    println!("placed: {placed:?}");
    assert!(placed.keep_above);
    assert!(
        placed.geometry.approx_eq(&want, 2),
        "{placed:?} vs {want:?}"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    let back = bridge.window_geometry(&sel).await.unwrap();
    println!("read back: {back:?}");
    assert!(back.approx_eq(&want, 2), "{back:?} vs {want:?}");
    let err = (back.x - want.x).abs().max((back.y - want.y).abs());
    println!("placement error: {err} px");

    // active_window is sane (None is legal on an idle session).
    let active = bridge.active_window().await.unwrap();
    println!("active: {active:?}");
    if let Some(a) = &active {
        assert!(!a.uuid.is_empty() && a.pid > 0);
    }

    // Round trip latency over 50 calls (selector-based read: the real call shape).
    let mut ms = Vec::new();
    for _ in 0..50 {
        let t = Instant::now();
        bridge.window_geometry(&sel).await.unwrap();
        ms.push(t.elapsed().as_secs_f64() * 1e3);
    }
    ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!(
        "run_script round trip (50x window_geometry): p50 {:.2} ms  p95 {:.2} ms  max {:.2} ms",
        pct(&ms, 0.5),
        pct(&ms, 0.95),
        ms[ms.len() - 1]
    );

    // Unplace: keep_above off and restore the original geometry.
    let un = bridge.unplace(&sel, Some(before)).await.unwrap();
    assert!(!un.keep_above);
    assert!(un.geometry.approx_eq(&before, 2), "{un:?}");

    // Timeout path: a script that never reports must error and still be unloaded.
    // (Body that throws is reported as an error, not a timeout.)
    let e = bridge
        .run_script("boom", "throw new Error('x');")
        .await
        .unwrap_err();
    assert!(e.to_string().contains("x"), "{e}");

    // Hygiene: none of our plugins stay loaded.
    for n in 0..200u64 {
        for name in [
            "outputs", "find", "geometry", "place", "unplace", "active", "probe", "boom",
        ] {
            let p = format!("wb-{name}-{}-{n}", std::process::id());
            assert!(
                !bridge.is_script_loaded(&p).await.unwrap(),
                "{p} still loaded"
            );
        }
    }
}

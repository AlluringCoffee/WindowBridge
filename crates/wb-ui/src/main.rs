//! `windowbridge-ui`: the WindowBridge control panel (same window on Windows and Linux).
//! It drives the `windowbridge` engine executable that sits next to it; it opens no sockets.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod autostart;
mod checker;
mod config;
mod desk;
mod engine;
mod headless;
mod md;
mod status;
mod sys;
mod theme;
mod tray;
mod updater;
mod wizard;

use std::path::PathBuf;
use std::sync::Arc;

#[derive(Default, Debug, PartialEq, Eq)]
struct Args {
    config_dir: Option<PathBuf>,
    screenshot: Option<PathBuf>,
    do_action: Option<String>,
    opts: headless::DoOpts,
    out: Option<PathBuf>,
    verify_manifest: Option<(PathBuf, PathBuf)>,
    pubkey: Option<String>,
    keygen_ed25519: Option<PathBuf>,
    sign_manifest: Option<(PathBuf, PathBuf)>,
    autostart: bool,
    ui_window: bool,
    help: bool,
}

fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut a = Args::default();
    let mut it = args.iter();
    let val = |it: &mut std::slice::Iter<String>, flag: &str| {
        it.next()
            .cloned()
            .ok_or_else(|| format!("{flag} needs a value"))
    };
    while let Some(x) = it.next() {
        match x.as_str() {
            "--config-dir" => a.config_dir = Some(val(&mut it, x)?.into()),
            "--screenshot" => a.screenshot = Some(val(&mut it, x)?.into()),
            "--do" => a.do_action = Some(val(&mut it, x)?),
            "--out" => a.out = Some(val(&mut it, x)?.into()),
            "--verify-manifest" => {
                let m = val(&mut it, x)?.into();
                let f = val(&mut it, x)?.into();
                a.verify_manifest = Some((m, f));
            }
            "--pubkey" => a.pubkey = Some(val(&mut it, x)?),
            "--keygen-ed25519" => a.keygen_ed25519 = Some(val(&mut it, x)?.into()),
            "--sign-manifest" => {
                let s = val(&mut it, x)?.into();
                let m = val(&mut it, x)?.into();
                a.sign_manifest = Some((s, m));
            }
            "--device" => a.opts.device = Some(val(&mut it, x)?),
            "--addr" => a.opts.addr = Some(val(&mut it, x)?),
            "--pin" => a.opts.pin = Some(val(&mut it, x)?),
            "--side" => a.opts.side = Some(val(&mut it, x)?),
            "--autostart" => a.autostart = true,
            "--ui-window" => a.ui_window = true,
            "-h" | "--help" => a.help = true,
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok(a)
}

const USAGE: &str = "windowbridge-ui [--config-dir DIR] [--autostart]\n\
  --screenshot DIR   render every page to DIR/<page>.png and exit (no side effects)\n\
  --do ACTION        start-engine | stop-engine | run-engine | status | autostart-on |\n\
                     autostart-off | uninstall-cleanup (prints JSON; run-engine stays in front)\n\
  --out FILE         also write the JSON result to FILE\n\
  --verify-manifest MANIFEST FILE   verify installer size and SHA-256 offline\n";

fn say(text: &str, out: Option<&PathBuf>) {
    println!("{text}");
    if let Some(p) = out {
        let _ = std::fs::write(p, format!("{text}\n"));
    }
}

/// A windows-subsystem exe has nowhere to print a panic: append it to `logs/ui.log`.
fn install_panic_log(config_dir: &std::path::Path) {
    let dir = config::logs_dir(config_dir);
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write;
        let _ = std::fs::create_dir_all(&dir);
        let log_path = dir.join("ui.log");
        if std::fs::metadata(&log_path).is_ok_and(|m| m.len() > 2 * 1024 * 1024) {
            let _ = std::fs::rename(&log_path, dir.join("ui.log.1"));
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            let _ = writeln!(f, "panic: {info}");
        }
        eprintln!("panic: {info}");
    }));
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = match parse_args(&argv) {
        Ok(a) => a,
        Err(e) => {
            sys::attach_parent_console();
            eprintln!("{e}\n{USAGE}");
            std::process::exit(2);
        }
    };
    if args.help
        || args.do_action.is_some()
        || args.screenshot.is_some()
        || args.verify_manifest.is_some()
        || args.keygen_ed25519.is_some()
        || args.sign_manifest.is_some()
    {
        sys::attach_parent_console();
    }
    if args.help {
        print!("{USAGE}");
        return;
    }
    if let Some(seed_out) = &args.keygen_ed25519 {
        match updater::generate_ed25519_keypair_hex().and_then(|(seed, pubkey)| {
            std::fs::write(seed_out, format!("{seed}\n"))
                .map_err(|e| format!("write {}: {e}", seed_out.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(seed_out, std::fs::Permissions::from_mode(0o600));
            }
            Ok(pubkey)
        }) {
            Ok(pubkey) => {
                say(
                    &serde_json::json!({"ok": true, "seed_file": seed_out.display().to_string(), "public_key": pubkey}).to_string(),
                    args.out.as_ref(),
                );
                return;
            }
            Err(e) => {
                say(
                    &serde_json::json!({"ok": false, "error": e}).to_string(),
                    args.out.as_ref(),
                );
                std::process::exit(1);
            }
        }
    }
    if let Some((seed_path, manifest_path)) = &args.sign_manifest {
        let res = std::fs::read_to_string(seed_path)
            .map_err(|e| format!("read {}: {e}", seed_path.display()))
            .and_then(|seed| updater::sign_manifest_ed25519(&seed, manifest_path));
        match res {
            Ok((sig_path, pubkey)) => {
                say(
                    &serde_json::json!({"ok": true, "sig_file": sig_path.display().to_string(), "public_key": pubkey}).to_string(),
                    args.out.as_ref(),
                );
                return;
            }
            Err(e) => {
                say(
                    &serde_json::json!({"ok": false, "error": e}).to_string(),
                    args.out.as_ref(),
                );
                std::process::exit(1);
            }
        }
    }
    if let Some((manifest, file)) = &args.verify_manifest {
        let (v, ok) = updater::verify_cli(manifest, file, args.pubkey.as_deref(), app::VERSION);
        say(&v.to_string(), args.out.as_ref());
        std::process::exit(if ok { 0 } else { 1 });
    }
    let config_dir = args
        .config_dir
        .clone()
        .unwrap_or_else(config::default_config_dir);
    install_panic_log(&config_dir);
    let ctx = engine::Ctx::new(config_dir);

    if args.do_action.as_deref() == Some("run-engine") {
        // Foreground engine (the Linux systemd service): exit with the engine's own code.
        let (v, code) = headless::run_engine(&ctx);
        if let Some(v) = v {
            say(&v.to_string(), args.out.as_ref());
        }
        std::process::exit(code);
    }
    if let Some(action) = &args.do_action {
        let target = headless::default_autostart();
        let (v, ok) = headless::run(&ctx, action, target.as_ref(), &args.opts);
        say(&v.to_string(), args.out.as_ref());
        std::process::exit(if ok { 0 } else { 1 });
    }

    let shots = match &args.screenshot {
        Some(dir) => {
            if let Err(e) = std::fs::create_dir_all(dir) {
                eprintln!("cannot create {}: {e}", dir.display());
                std::process::exit(1);
            }
            Some(app::Shots::new(dir.clone()))
        }
        None => None,
    };

    #[cfg(windows)]
    if shots.is_none() && !args.ui_window {
        let code = tray::run_windows_tray_host(ctx, args.autostart, args.config_dir.clone());
        std::process::exit(code);
    }

    let (rgba, w, h) = theme::icon_rgba();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("WindowBridge")
        .with_app_id("windowbridge")
        .with_inner_size([900.0, 640.0])
        .with_min_inner_size([760.0, 520.0])
        .with_icon(Arc::new(egui::IconData {
            rgba,
            width: w,
            height: h,
        }));
    if args.screenshot.is_some() {
        viewport = viewport.with_resizable(false);
        // Tall previews of the scrolling pages: WB_UI_SHOT_SIZE=900x1400
        if let Some((w, h)) = std::env::var("WB_UI_SHOT_SIZE")
            .ok()
            .and_then(|s| {
                s.split_once('x')
                    .map(|(a, b)| (a.to_string(), b.to_string()))
            })
            .and_then(|(a, b)| Some((a.parse::<f32>().ok()?, b.parse::<f32>().ok()?)))
        {
            viewport = viewport.with_inner_size([w, h]);
        }
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    let autostart: Arc<dyn autostart::Autostart + Send + Sync> =
        Arc::from(autostart::default_target());
    let autostart_launch = args.autostart;
    let tray_hosted = args.ui_window;
    let result = eframe::run_native(
        "WindowBridge",
        options,
        Box::new(move |cc| {
            Ok(Box::new(app::App::new(
                cc,
                ctx,
                autostart,
                shots,
                autostart_launch,
                tray_hosted,
            )))
        }),
    );
    if let Err(e) = result {
        sys::attach_parent_console();
        eprintln!("WindowBridge could not open its window: {e}");
        std::process::exit(1);
    }
    if app::SHOT_FAILED.load(std::sync::atomic::Ordering::Relaxed) {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parses_flags() {
        let a = parse_args(&v(&[
            "--config-dir",
            "C:\\x",
            "--do",
            "status",
            "--out",
            "o.json",
            "--autostart",
            "--device",
            "8c41e07a9b2d3f10",
            "--pin",
            "123456",
            "--side",
            "left",
        ]))
        .unwrap();
        assert_eq!(a.opts.device.as_deref(), Some("8c41e07a9b2d3f10"));
        assert_eq!(a.opts.pin.as_deref(), Some("123456"));
        assert_eq!(a.opts.side.as_deref(), Some("left"));
        assert_eq!(a.config_dir, Some("C:\\x".into()));
        assert_eq!(a.do_action.as_deref(), Some("status"));
        assert!(a.autostart && a.out.is_some());
        assert!(parse_args(&v(&["--config-dir"])).is_err());
        assert!(parse_args(&v(&["--bogus"])).is_err());
    }
}

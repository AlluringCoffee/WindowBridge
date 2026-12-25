//! `--do <action>`: the same code paths as the buttons, no window; prints one JSON object.

use crate::autostart::{self, Autostart};
use crate::checker;
use crate::config::{self, Platform};
use crate::desk::{Fail, Placement};
use crate::engine::{self, Ctx, JoinTarget};
use serde_json::{Value, json};
use std::time::Duration;

pub const ACTIONS: [&str; 11] = [
    "start-engine",
    "stop-engine",
    "run-engine",
    "autostart-on",
    "autostart-off",
    "status",
    "uninstall-cleanup",
    "pair-show",
    "pair-join",
    "members",
    "check",
];

/// Extra arguments of `--do pair-join` (`--device`, `--addr`, `--pin`, `--side`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DoOpts {
    pub device: Option<String>,
    pub addr: Option<String>,
    pub pin: Option<String>,
    pub side: Option<String>,
}

fn passthrough(r: Result<Value, Fail>) -> (Value, bool) {
    match r {
        Ok(v) => (v, true),
        Err(f) => (
            json!({"ok": false, "code": f.code, "error": f.error}),
            false,
        ),
    }
}

fn join(ctx: &Ctx, o: &DoOpts) -> (Value, bool) {
    let target = match (&o.device, &o.addr) {
        (Some(d), None) => JoinTarget::Device(d.clone()),
        (None, Some(a)) => JoinTarget::Addr(a.clone()),
        _ => {
            return (
                json!({"ok": false, "code": "bad_request",
                       "error": "pair-join needs exactly one of --device ID or --addr HOST[:PORT]"}),
                false,
            );
        }
    };
    let Some(pin) = o.pin.as_deref() else {
        return (
            json!({"ok": false, "code": "bad_request", "error": "pair-join needs --pin"}),
            false,
        );
    };
    let side = o
        .side
        .as_deref()
        .map(Placement::parse)
        .unwrap_or(Placement::None);
    let args = engine::join_args(&target, pin, side);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    passthrough(engine::call(ctx, &refs, Duration::from_secs(35)))
}

/// The checker's findings as JSON (the same facts and logic as the "Check my setup" page).
fn check(ctx: &Ctx) -> (Value, bool) {
    let st = engine::poll_status_full(ctx);
    let me = crate::sys::device_name();
    let (share_input, share_clipboard, share_audio) = match config::load(&ctx.config_dir, &me) {
        Ok(Some(c)) => (c.ui.share_input, c.ui.share_clipboard, c.ui.share_audio),
        _ => (false, true, true),
    };
    let members = if st.running {
        st.members.clone()
    } else {
        crate::desk::read_offline(&ctx.config_dir)
            .map(|o| o.members)
            .unwrap_or_default()
    };
    let disc = if st.running {
        engine::discover(ctx).ok()
    } else {
        None
    };
    let facts = checker::gather(
        ctx,
        &st,
        &members,
        disc.as_ref(),
        share_input,
        share_clipboard,
        share_audio,
    );
    let findings = checker::evaluate(&facts);
    let v = checker::findings_json(&findings);
    let ok = checker::worst(&findings) != checker::Level::Bad;
    (v, ok)
}

/// Returns the JSON result and whether it counts as success (exit code 0).
pub fn run(ctx: &Ctx, action: &str, autostart: &dyn Autostart, opts: &DoOpts) -> (Value, bool) {
    match action {
        "pair-show" => passthrough(engine::call(ctx, &["pair-show"], Duration::from_secs(8))),
        "pair-join" => join(ctx, opts),
        "members" => passthrough(engine::call(ctx, &["members"], Duration::from_secs(8))),
        "check" => check(ctx),
        "start-engine" => {
            let v = engine::start_engine(ctx, Duration::from_secs(25));
            let ok = v["ok"] == true;
            (v, ok)
        }
        "stop-engine" => {
            let v = engine::stop_engine(ctx, Duration::from_secs(20));
            let ok = v["ok"] == true;
            (v, ok)
        }
        "run-engine" => {
            let (v, code) = run_engine(ctx);
            (v.unwrap_or_else(|| json!({"ok": code == 0})), code == 0)
        }
        "autostart-on" => set_autostart(ctx, autostart, true),
        "autostart-off" => set_autostart(ctx, autostart, false),
        "status" => (engine::status_json(ctx), true),
        "uninstall-cleanup" => uninstall_cleanup(ctx, autostart),
        other => (
            json!({"ok": false, "message": format!("unknown action {other:?}; use one of {}", ACTIONS.join(", "))}),
            false,
        ),
    }
}

/// `--do run-engine`: the engine in the foreground. Returns the JSON to print (None = print
/// nothing, the engine's own output is in its log) and the process exit code.
pub fn run_engine(ctx: &Ctx) -> (Option<Value>, i32) {
    match engine::run_engine(ctx) {
        engine::Foreground::AlreadyRunning => (
            Some(json!({"ok": true, "already_running": true,
                        "message": "The engine is already running; not starting a second one."})),
            0,
        ),
        engine::Foreground::Exited(code) => (None, code),
        engine::Foreground::Failed(e) => (Some(json!({"ok": false, "message": e})), 1),
    }
}

/// `--do autostart-on|off`: the checkbox's effect without the window (saved setting + entry).
fn set_autostart(ctx: &Ctx, autostart: &dyn Autostart, on: bool) -> (Value, bool) {
    let me = crate::sys::device_name();
    let mut cfg = match config::load(&ctx.config_dir, &me) {
        Ok(Some(c)) => c,
        Ok(None) => config::Config::blank(&me, ""),
        Err(e) => return (json!({"ok": false, "message": e}), false),
    };
    cfg.ui.autostart = on;
    if let Err(e) = config::save(&ctx.config_dir, &cfg) {
        return (
            json!({"ok": false, "message": format!("Could not save the settings: {e}")}),
            false,
        );
    }
    let exe = std::env::current_exe().unwrap_or_else(|_| "windowbridge-ui".into());
    let r = if on {
        autostart.enable(&exe)
    } else {
        autostart.disable()
    };
    match r {
        Ok(()) => (
            json!({"ok": true, "message": if on { "Start automatically is on." } else { "Start automatically is off." }}),
            true,
        ),
        Err(e) => (
            json!({"ok": false, "message": format!("The startup entry could not be changed: {e}")}),
            false,
        ),
    }
}

/// Shut the engine down if it runs, recover parked windows (Windows), remove the autostart entry.
fn uninstall_cleanup(ctx: &Ctx, autostart: &dyn Autostart) -> (Value, bool) {
    crate::tray::signal_quit_event();
    let mut ok = true;
    let mut steps = serde_json::Map::new();

    let stop = engine::stop_engine(ctx, Duration::from_secs(20));
    ok &= stop["ok"] == true;
    steps.insert("stop_engine".into(), stop);

    if ctx.platform == Platform::Windows {
        let r = engine::recover_all(ctx);
        // No engine/journal to recover is not a failure of the cleanup itself.
        let step_ok = r.ok() || r.spawn_error.is_some();
        ok &= step_ok;
        steps.insert(
            "recover".into(),
            json!({"ok": step_ok, "message": r.message("Recover")}),
        );
    }

    match autostart.disable() {
        Ok(()) => steps.insert(
            "autostart".into(),
            json!({"ok": true, "message": "Autostart entry removed."}),
        ),
        Err(e) => {
            ok = false;
            steps.insert("autostart".into(), json!({"ok": false, "message": e}))
        }
    };
    (json!({"ok": ok, "steps": steps}), ok)
}

pub fn default_autostart() -> Box<dyn Autostart + Send + Sync> {
    autostart::default_target()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autostart::FileAutostart;

    #[test]
    fn unknown_action_fails() {
        let ctx = Ctx {
            engine: "nope-not-here".into(),
            config_dir: ".".into(),
            platform: Platform::current(),
        };
        let t = tempfile::tempdir().unwrap();
        let (v, ok) = run(
            &ctx,
            "explode",
            &FileAutostart(t.path().join("a.desktop")),
            &DoOpts::default(),
        );
        assert!(!ok && v["ok"] == false);
    }

    #[test]
    fn autostart_switches_save_the_setting_and_toggle_the_entry() {
        let t = tempfile::tempdir().unwrap();
        let entry = FileAutostart(t.path().join("a").join("windowbridge.desktop"));
        let ctx = Ctx {
            engine: "nope-not-here".into(),
            config_dir: t.path().join("cfg"),
            platform: Platform::Linux,
        };
        let me = crate::sys::device_name();
        let (v, ok) = run(&ctx, "autostart-on", &entry, &DoOpts::default());
        assert!(ok && v["ok"] == true, "{v}");
        assert!(entry.is_enabled());
        assert!(
            config::load(&ctx.config_dir, &me)
                .unwrap()
                .unwrap()
                .ui
                .autostart
        );
        let (v, ok) = run(&ctx, "autostart-off", &entry, &DoOpts::default());
        assert!(ok && v["ok"] == true, "{v}");
        assert!(!entry.is_enabled());
        assert!(
            !config::load(&ctx.config_dir, &me)
                .unwrap()
                .unwrap()
                .ui
                .autostart
        );
    }

    #[test]
    fn cleanup_removes_autostart_and_tolerates_no_engine() {
        let t = tempfile::tempdir().unwrap();
        let entry = FileAutostart(t.path().join("windowbridge.desktop"));
        entry
            .enable(std::path::Path::new("/x/windowbridge-ui"))
            .unwrap();
        let ctx = Ctx {
            engine: "nope-not-here".into(),
            config_dir: t.path().into(),
            platform: Platform::Linux,
        };
        let (v, ok) = run(&ctx, "uninstall-cleanup", &entry, &DoOpts::default());
        assert!(ok, "{v}");
        assert!(!entry.is_enabled());
        assert!(v["steps"]["autostart"]["ok"] == true);
    }
}

//! Driving the `windowbridge` engine executable: locate it, build command lines, run short
//! commands (JSON out), and start the long-lived engine detached so it outlives the UI.

use crate::config::{self, Config, Platform};
use crate::desk::{self, Discovery, Fail, Member, PairStatus, PinShown, Placement};
use crate::status::{self, EngineStatus};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Everything the engine operations need; tests inject a fake engine and a temp dir.
#[derive(Clone, Debug)]
pub struct Ctx {
    pub engine: PathBuf,
    pub config_dir: PathBuf,
    pub platform: Platform,
}

impl Ctx {
    pub fn new(config_dir: PathBuf) -> Ctx {
        Ctx {
            engine: find_engine(),
            config_dir,
            platform: Platform::current(),
        }
    }
    pub fn logs_dir(&self) -> PathBuf {
        config::logs_dir(&self.config_dir)
    }
    pub fn engine_log(&self) -> PathBuf {
        self.logs_dir().join("engine.log")
    }
}

/// `WB_ENGINE_EXE` (tests), else `windowbridge[.exe]` next to this executable, else PATH.
pub fn find_engine() -> PathBuf {
    if let Some(p) = std::env::var_os("WB_ENGINE_EXE").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    let name = if cfg!(windows) {
        "windowbridge.exe"
    } else {
        "windowbridge"
    };
    if let Ok(me) = std::env::current_exe()
        && let Some(dir) = me.parent()
    {
        let cand = dir.join(name);
        if cand.is_file() {
            return cand;
        }
    }
    PathBuf::from(name)
}

// ---------------------------------------------------------------- command lines

/// Arguments of the long-lived engine process (`windowbridge <args>`), desk mode.
///
/// Windows: `guardian --agent-log LOG -- --config-dir DIR --raw-keys .. --hotkey MODS ...`
/// (everything after `--` goes straight to `agent`; the guardian supplies `agent --watchdog`).
/// Linux: `agent --config-dir DIR --hotkey MODS [--no-video] ...`.
/// Desk mode listens on `0.0.0.0:<quic_port of desk.toml>` by default on both systems and
/// Windows dials the paired Linux computers itself, so no `--listen` / `--connect` is passed.
pub fn start_args(
    platform: Platform,
    config_dir: &Path,
    c: &Config,
    agent_log: &Path,
) -> Vec<OsString> {
    fn o(s: &str) -> OsString {
        OsString::from(s)
    }
    let mut a: Vec<OsString> = Vec::new();
    match platform {
        Platform::Windows => {
            a.extend([o("guardian"), o("--agent-log")]);
            a.push(agent_log.into());
            a.extend([o("--"), o("--config-dir")]);
            a.push(config_dir.into());
            a.extend([
                o("--raw-keys"),
                o(c.ui.raw_keys.arg()),
                o("--hotkey"),
                o(&c.ui.hotkey.engine_string()),
            ]);
            if c.ui.video {
                a.extend([
                    o("--video-codec"),
                    o(c.ui.codec.arg()),
                    o("--video-max-mbps"),
                    o(&c.ui.max_mbps.to_string()),
                ]);
            } else {
                a.push(o("--no-video"));
            }
            if c.ui.share_input {
                if !c.ui.share_clipboard {
                    a.push(o("--no-clipboard"));
                }
                a.push(o("--kvm"));
            }
            if !c.ui.share_audio {
                a.push(o("--no-audio"));
            }
        }
        Platform::Linux => {
            a.push(o("agent"));
            a.push(o("--config-dir"));
            a.push(config_dir.into());
            a.extend([o("--hotkey"), o(&c.ui.hotkey.engine_string())]);
            if !c.ui.video {
                a.push(o("--no-video"));
            }
            if c.ui.share_input {
                if !c.ui.share_clipboard {
                    a.push(o("--no-clipboard"));
                }
                a.push(o("--kvm"));
            }
            if !c.ui.share_audio {
                a.push(o("--no-audio"));
            }
        }
    }
    a
}

fn lossy(args: &[OsString]) -> Vec<String> {
    args.iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

/// The exact command lines the UI would use (shown in diagnostics and by `--do`).
pub fn describe_start(ctx: &Ctx, c: &Config) -> Vec<String> {
    let mut v = vec![ctx.engine.to_string_lossy().into_owned()];
    v.extend(lossy(&start_args(
        ctx.platform,
        &ctx.config_dir,
        c,
        &ctx.engine_log(),
    )));
    v
}

// ---------------------------------------------------------------- running short commands

#[derive(Clone, Debug, Default)]
pub struct Reply {
    pub exit: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub json: Option<Value>,
    pub spawn_error: Option<String>,
}

impl Reply {
    pub fn ok(&self) -> bool {
        self.spawn_error.is_none()
            && self.exit == Some(0)
            && self
                .json
                .as_ref()
                .is_none_or(|j| j.get("ok").and_then(Value::as_bool) != Some(false))
    }

    /// One plain sentence for the status strip (never includes window titles).
    pub fn message(&self, what: &str) -> String {
        if let Some(e) = &self.spawn_error {
            return format!("Could not run the WindowBridge engine: {e}");
        }
        if self.ok() {
            return format!("{what}: done.");
        }
        let err = self
            .json
            .as_ref()
            .and_then(|j| j.get("error").and_then(Value::as_str).map(str::to_string))
            .or_else(|| {
                self.stderr
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "the engine reported a problem".into());
        format!("{what} failed: {err}")
    }
}

fn base_command(engine: &Path) -> Command {
    #[allow(unused_mut)] // only mutated on Windows (creation flags)
    let mut cmd = Command::new(engine);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// `Command::spawn`, retrying briefly on ETXTBSY (errno 26, Linux): executing a file right after
/// it was written can fail while another thread's fork still holds the write descriptor.
fn spawn_retry(cmd: &mut Command) -> std::io::Result<std::process::Child> {
    let mut tries = 0;
    loop {
        match cmd.spawn() {
            Err(e) if e.raw_os_error() == Some(26) && tries < 10 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            r => return r,
        }
    }
}

/// Run `windowbridge <args>` and wait (at most `timeout`; the child is killed after that).
pub fn run(engine: &Path, args: &[&str], timeout: Duration) -> Reply {
    let mut cmd = base_command(engine);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match spawn_retry(&mut cmd) {
        Ok(c) => c,
        Err(e) => {
            return Reply {
                spawn_error: Some(e.to_string()),
                ..Reply::default()
            };
        }
    };
    // Drain both pipes on threads so a chatty child cannot block on a full pipe.
    let drain = |r: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut s = String::new();
            if let Some(mut r) = r {
                let mut buf = Vec::new();
                let _ = r.read_to_end(&mut buf);
                s = String::from_utf8_lossy(&buf).into_owned();
            }
            s
        })
    };
    let out_t = drain(child.stdout.take().map(|s| Box::new(s) as _));
    let err_t = drain(child.stderr.take().map(|s| Box::new(s) as _));
    let t0 = Instant::now();
    let exit = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code(),
            Ok(None) if t0.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break None,
        }
    };
    let stdout = out_t.join().unwrap_or_default();
    let stderr = err_t.join().unwrap_or_default();
    let json = status::last_json(&stdout);
    Reply {
        exit,
        stdout,
        stderr,
        json,
        spawn_error: None,
    }
}

fn use_direct_ipc(ctx: &Ctx) -> bool {
    std::env::var_os("WB_ENGINE_EXE")
        .filter(|p| !p.is_empty())
        .is_none()
        && ctx.engine == find_engine()
}

fn cli_args_to_ipc(args: &[&str]) -> Option<Value> {
    match args {
        ["status"] => Some(json!({"cmd": "status"})),
        ["members"] => Some(json!({"cmd": "members"})),
        ["discover"] => Some(json!({"cmd": "discover"})),
        ["get-map"] => Some(json!({"cmd": "get_map"})),
        ["identify"] => Some(json!({"cmd": "identify"})),
        ["panic"] => Some(json!({"cmd": "panic"})),
        ["shutdown"] => Some(json!({"cmd": "shutdown"})),
        ["pair-show"] => Some(json!({"cmd": "pair_show"})),
        ["pair-status"] => Some(json!({"cmd": "pair_status"})),
        ["pair-cancel"] => Some(json!({"cmd": "pair_cancel"})),
        ["return", "--all"] => Some(json!({"cmd": "return", "lease": null, "all": true})),
        ["return", "--lease", id] => Some(json!({"cmd": "return", "lease": id, "all": false})),
        _ => None,
    }
}

fn ipc_request(req: &Value, timeout: Duration) -> Result<Value, String> {
    use std::io::{BufRead as _, Write as _};
    let line = format!("{req}\n");
    #[cfg(windows)]
    {
        let deadline = Instant::now() + timeout.min(Duration::from_millis(250));
        let mut f = loop {
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(r"\\.\pipe\windowbridge-control")
            {
                Ok(f) => break f,
                Err(e) if e.raw_os_error() == Some(231) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(format!("no agent running ({e})")),
            }
        };
        f.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        f.flush().map_err(|e| e.to_string())?;
        let mut reply = String::new();
        std::io::BufReader::new(f)
            .read_line(&mut reply)
            .map_err(|e| e.to_string())?;
        serde_json::from_str(reply.trim()).map_err(|e| e.to_string())
    }
    #[cfg(unix)]
    {
        let sock = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("windowbridge-control.sock");
        let mut s = std::os::unix::net::UnixStream::connect(&sock)
            .map_err(|e| format!("no agent running ({e})"))?;
        let _ = s.set_read_timeout(Some(timeout));
        let _ = s.set_write_timeout(Some(timeout));
        s.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        s.flush().map_err(|e| e.to_string())?;
        let mut reply = String::new();
        std::io::BufReader::new(s)
            .read_line(&mut reply)
            .map_err(|e| e.to_string())?;
        serde_json::from_str(reply.trim()).map_err(|e| e.to_string())
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (line, timeout);
        Err("unsupported".into())
    }
}

pub fn run_ctx(ctx: &Ctx, args: &[&str], timeout: Duration) -> Reply {
    if use_direct_ipc(ctx)
        && let Some(req) = cli_args_to_ipc(args)
    {
        match ipc_request(&req, timeout) {
            Ok(v) => {
                let ok = v.get("ok").and_then(Value::as_bool) != Some(false);
                return Reply {
                    exit: Some(if ok { 0 } else { 1 }),
                    stdout: v.to_string(),
                    stderr: String::new(),
                    json: Some(v),
                    spawn_error: None,
                };
            }
            Err(e) if args == ["status"] => {
                let v = json!({"ok": false, "error": e});
                return Reply {
                    exit: Some(1),
                    stdout: v.to_string(),
                    stderr: String::new(),
                    json: Some(v),
                    spawn_error: None,
                };
            }
            Err(_) => {}
        }
    }
    run(&ctx.engine, args, timeout)
}

pub fn poll_status(ctx: &Ctx) -> EngineStatus {
    let r = run_ctx(ctx, &["status"], Duration::from_secs(4));
    match &r.json {
        Some(j) => status::parse(j),
        None => EngineStatus::stopped(),
    }
}

/// `poll_status` plus the paired computers (one more short call, desk mode only).
pub fn poll_status_full(ctx: &Ctx) -> EngineStatus {
    let mut st = poll_status(ctx);
    if st.running
        && st.desk.as_ref().is_some_and(|d| d.desk_mode)
        && let Ok(m) = members(ctx)
    {
        st.members = m;
    }
    st
}

pub fn is_running(ctx: &Ctx) -> bool {
    poll_status(ctx).running
}

// ---------------------------------------------------------------- actions

fn result(ok: bool, message: impl Into<String>, extra: Value) -> Value {
    let mut v = json!({"ok": ok, "message": message.into()});
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        for (k, x) in e {
            o.insert(k.clone(), x.clone());
        }
    }
    v
}

/// Keep the log from growing without bound: 3-generation rolling rotation above 5 MB.
fn rotate_log(path: &Path) {
    if !std::fs::metadata(path).is_ok_and(|m| m.len() > 5 * 1024 * 1024) {
        return;
    }
    let gen_path = |n: u8| {
        let mut os = path.as_os_str().to_os_string();
        os.push(format!(".{n}"));
        PathBuf::from(os)
    };
    let _ = std::fs::remove_file(gen_path(3));
    let _ = std::fs::rename(gen_path(2), gen_path(3));
    let _ = std::fs::rename(gen_path(1), gen_path(2));
    let _ = std::fs::rename(path, gen_path(1));
}

fn open_log(path: &Path) -> std::io::Result<std::fs::File> {
    rotate_log(path);
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

/// Everything needed to launch the engine from the saved settings.
struct Launch {
    args: Vec<OsString>,
    env: Vec<(String, String)>,
    log: std::fs::File,
    log2: std::fs::File,
    cmdline: Vec<String>,
    migrated: bool,
}

/// Load the settings, carry the old setup over, open the engine log: the shared first half of
/// `start_engine` and `run_engine`. `Err` is the finished failure reply. The engine must not run.
fn prepare_launch(ctx: &Ctx) -> Result<Launch, Value> {
    let me = crate::sys::device_name();
    // First run: no settings file yet, the defaults apply (desk mode needs nothing else).
    let cfg = match config::load(&ctx.config_dir, &me) {
        Ok(Some(c)) => c,
        Ok(None) => Config::blank(&me, ""),
        Err(e) => return Err(result(false, e, json!({}))),
    };
    // The engine is not running (checked by the callers), so `desk.toml` is ours to touch:
    // bring the old hand-made setup along, once.
    let migrated = match desk::migrate_legacy(&ctx.config_dir, ctx.platform, &me, &cfg) {
        Ok(m) => m,
        Err(e) => {
            return Err(result(
                false,
                format!("Could not carry your earlier setup over: {e}"),
                json!({}),
            ));
        }
    };
    if let Err(e) = std::fs::create_dir_all(ctx.logs_dir()) {
        return Err(result(
            false,
            format!("Cannot create the log folder: {e}"),
            json!({}),
        ));
    }
    let log_name = if ctx.platform == Platform::Windows {
        "guardian.log"
    } else {
        "engine.log"
    };
    let log = open_log(&ctx.logs_dir().join(log_name))
        .map_err(|e| result(false, format!("Cannot open the log file: {e}"), json!({})))?;
    let log2 = log
        .try_clone()
        .map_err(|e| result(false, format!("Cannot open the log file: {e}"), json!({})))?;
    let mut env = Vec::new();
    if !cfg.ui.audio_out.trim().is_empty() {
        let key = if ctx.platform == Platform::Windows {
            "WB_AUDIO_OUT"
        } else {
            "WB_AUDIO_SINK"
        };
        env.push((key.into(), cfg.ui.audio_out.trim().to_string()));
    }
    if !cfg.ui.audio_in.trim().is_empty() {
        let key = if ctx.platform == Platform::Windows {
            "WB_AUDIO_IN"
        } else {
            "WB_AUDIO_MIC_SOURCE"
        };
        env.push((key.into(), cfg.ui.audio_in.trim().to_string()));
    }
    Ok(Launch {
        args: start_args(ctx.platform, &ctx.config_dir, &cfg, &ctx.engine_log()),
        env,
        log,
        log2,
        cmdline: describe_start(ctx, &cfg),
        migrated: matches!(migrated, desk::Migrated::Done { .. }),
    })
}

/// How `run_engine` ended (an unmanaged `exec` never returns on Unix).
pub enum Foreground {
    AlreadyRunning,
    #[cfg_attr(unix, allow(dead_code))]
    Exited(i32),
    Failed(String),
}

/// Run the engine in the FOREGROUND (the systemd service uses this): output goes to the engine
/// log, and this returns only when the engine has exited. On Unix the engine replaces this
/// process (`exec`), so systemd supervises the engine itself.
pub fn run_engine(ctx: &Ctx) -> Foreground {
    if is_running(ctx) {
        return Foreground::AlreadyRunning;
    }
    let l = match prepare_launch(ctx) {
        Ok(l) => l,
        Err(v) => {
            return Foreground::Failed(v["message"].as_str().unwrap_or("cannot start").into());
        }
    };
    let mut cmd = base_command(&ctx.engine);
    cmd.args(&l.args)
        .envs(l.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .stdout(l.log)
        .stderr(l.log2);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec(); // only returns on failure
        Foreground::Failed(format!("Could not start {}: {e}", ctx.engine.display()))
    }
    #[cfg(not(unix))]
    {
        match spawn_retry(&mut cmd).and_then(|mut c| c.wait()) {
            Ok(st) => Foreground::Exited(st.code().unwrap_or(1)),
            Err(e) => Foreground::Failed(format!("Could not start {}: {e}", ctx.engine.display())),
        }
    }
}

/// Start the engine detached. Returns once it answers `status` (or failed/timed out).
/// `migrated` in the reply is true when the earlier hand-made setup was carried over.
pub fn start_engine(ctx: &Ctx, wait: Duration) -> Value {
    if is_running(ctx) {
        return result(
            true,
            "The engine is already running.",
            json!({"already_running": true}),
        );
    }
    // Linux with the autostart service installed: let systemd start (and supervise) it.
    if ctx.platform == Platform::Linux
        && crate::autostart::service_installed()
        && crate::autostart::service_ctl("start")
    {
        let t0 = Instant::now();
        while t0.elapsed() < wait {
            if is_running(ctx) {
                return result(
                    true,
                    "The engine is running.",
                    json!({"started": true, "via_service": true}),
                );
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        return result(
            false,
            "The engine did not answer in time. It may still be starting; check the log if this persists.",
            json!({"log": ctx.logs_dir().to_string_lossy(), "via_service": true}),
        );
    }
    let Launch {
        args,
        env,
        log,
        log2,
        cmdline,
        migrated,
    } = match prepare_launch(ctx) {
        Ok(l) => l,
        Err(v) => return v,
    };
    let migrated_flag = migrated;
    let mut cmd = base_command(&ctx.engine);
    cmd.args(&args)
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(log2);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    // Windows: the engine must not inherit our own (possibly piped) stdout/stderr handles.
    crate::sys::make_std_handles_uninheritable();
    let mut child = match spawn_retry(&mut cmd) {
        Ok(c) => c,
        Err(e) => {
            return result(
                false,
                format!("Could not start {}: {e}", ctx.engine.display()),
                json!({}),
            );
        }
    };
    let t0 = Instant::now();
    let mut early_exit = None;
    while t0.elapsed() < wait {
        if let Ok(Some(st)) = child.try_wait() {
            // The launcher may exit by itself (a fast engine, a test double): the engine is
            // what counts, so look once more before calling it a failure.
            if is_running(ctx) {
                return result(
                    true,
                    "The engine is running.",
                    json!({"started": true, "command": cmdline, "migrated": migrated_flag}),
                );
            }
            early_exit = Some(st.code());
            break;
        }
        if is_running(ctx) {
            reap_later(child);
            return result(
                true,
                "The engine is running.",
                json!({"started": true, "command": cmdline, "migrated": migrated_flag}),
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    match early_exit {
        Some(code) => result(
            false,
            format!(
                "The engine stopped right after starting (exit code {}). See the log for details.",
                code.map(|c| c.to_string())
                    .unwrap_or_else(|| "unknown".into())
            ),
            json!({"log": ctx.logs_dir().to_string_lossy(), "command": cmdline}),
        ),
        None if is_running(ctx) => {
            reap_later(child);
            result(
                true,
                "The engine is running.",
                json!({"started": true, "command": cmdline, "migrated": migrated_flag}),
            )
        }
        None => {
            reap_later(child);
            result(
                false,
                "The engine did not answer in time. It may still be starting; check the log if this persists.",
                json!({"log": ctx.logs_dir().to_string_lossy(), "command": cmdline}),
            )
        }
    }
}

/// Let the child live on its own; wait on it from a thread so it never becomes a zombie.
fn reap_later(mut child: std::process::Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

/// Ask the engine to restore everything and exit, then wait for it to go away.
pub fn stop_engine(ctx: &Ctx, wait: Duration) -> Value {
    let was_running = is_running(ctx);
    // Linux with the autostart service: stop it through systemd (this also cancels a pending
    // automatic restart); an unmanaged engine is still shut down below.
    let via_service = ctx.platform == Platform::Linux && crate::autostart::service_installed();
    if via_service {
        let _ = crate::autostart::service_ctl("stop");
    }
    if !was_running {
        return result(
            true,
            "The engine was not running.",
            json!({"already_stopped": true}),
        );
    }
    if via_service && !is_running(ctx) {
        return result(
            true,
            "The engine stopped. All windows are back on this computer.",
            json!({"stopped": true, "via_service": true}),
        );
    }
    let r = run_ctx(ctx, &["shutdown"], Duration::from_secs(20));
    let t0 = Instant::now();
    while t0.elapsed() < wait {
        if !is_running(ctx) {
            return result(
                true,
                "The engine stopped. All windows are back on this computer.",
                json!({"stopped": true}),
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    result(false, r.message("Stop"), json!({}))
}

pub fn status_json(ctx: &Ctx) -> Value {
    let s = poll_status(ctx);
    let mut v = json!({"ok": true, "running": s.running, "connected": s.connected(),
        "peers": s.peers, "windows": s.windows.len()});
    if let Some(p) = s.pid {
        v["engine_pid"] = json!(p);
    }
    v
}

/// `return --all` or `return --lease ID`.
pub fn return_windows(ctx: &Ctx, lease: Option<&str>) -> Reply {
    match lease {
        Some(id) => run_ctx(ctx, &["return", "--lease", id], Duration::from_secs(30)),
        None => run_ctx(ctx, &["return", "--all"], Duration::from_secs(30)),
    }
}

pub fn teleport(ctx: &Ctx, pid: u32, peer: Option<&str>) -> Reply {
    let pid = pid.to_string();
    let mut a = vec!["teleport", "--pid", pid.as_str()];
    if let Some(p) = peer {
        a.push("--peer");
        a.push(p);
    }
    run(&ctx.engine, &a, Duration::from_secs(30))
}

pub fn recover_all(ctx: &Ctx) -> Reply {
    run(&ctx.engine, &["recover", "--all"], Duration::from_secs(90))
}

// ---------------------------------------------------------------- desk commands (P1.md section 6)

/// Run a desk command: `Ok(json)` when it says `"ok": true`, otherwise the engine's `code` (or a
/// control-panel code when the engine could not be reached at all).
pub fn call(ctx: &Ctx, args: &[&str], timeout: Duration) -> Result<Value, Fail> {
    let r = run_ctx(ctx, args, timeout);
    if r.spawn_error.is_some() {
        return Err(Fail::new(
            "no_engine_exe",
            "The WindowBridge engine program was not found.",
        ));
    }
    match r.json {
        Some(v) => desk::check_ok(&v).map(|_| v.clone()),
        None => Err(Fail::new("no_reply", "The engine did not answer.")),
    }
}

/// Make sure the engine runs (start it when it does not).
pub fn ensure_running(ctx: &Ctx) -> Result<(), Fail> {
    if is_running(ctx) {
        return Ok(());
    }
    let v = start_engine(ctx, Duration::from_secs(25));
    if v["ok"] == true {
        Ok(())
    } else {
        Err(Fail::new(
            "no_agent",
            v["message"].as_str().unwrap_or("The engine did not start."),
        ))
    }
}

pub fn discover(ctx: &Ctx) -> Result<Discovery, Fail> {
    desk::parse_discover(&call(ctx, &["discover"], Duration::from_secs(8))?)
}

pub fn members(ctx: &Ctx) -> Result<Vec<Member>, Fail> {
    desk::parse_members(&call(ctx, &["members"], Duration::from_secs(8))?)
}

pub fn pair_show(ctx: &Ctx) -> Result<PinShown, Fail> {
    desk::parse_pin_shown(&call(ctx, &["pair-show"], Duration::from_secs(8))?)
}

pub fn pair_status(ctx: &Ctx) -> Result<PairStatus, Fail> {
    desk::parse_pair_status(&call(ctx, &["pair-status"], Duration::from_secs(8))?)
}

pub fn pair_cancel(ctx: &Ctx) -> Result<(), Fail> {
    call(ctx, &["pair-cancel"], Duration::from_secs(8)).map(|_| ())
}

/// Who `pair-join` should talk to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JoinTarget {
    Device(String),
    Addr(String),
}

pub fn join_args(target: &JoinTarget, pin: &str, side: Placement) -> Vec<String> {
    let mut a = vec!["pair-join".to_string()];
    match target {
        JoinTarget::Device(id) => a.extend(["--device".into(), id.clone()]),
        JoinTarget::Addr(addr) => a.extend(["--addr".into(), addr.clone()]),
    }
    a.extend([
        "--pin".into(),
        pin.into(),
        "--side".into(),
        side.arg().into(),
    ]);
    a
}

pub fn pair_join(
    ctx: &Ctx,
    target: &JoinTarget,
    pin: &str,
    side: Placement,
) -> Result<Member, Fail> {
    let args = join_args(target, pin, side);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    desk::parse_member_reply(&call(ctx, &refs, Duration::from_secs(35))?)
}

pub fn forget(ctx: &Ctx, device: &str) -> Result<(), Fail> {
    call(
        ctx,
        &["forget", "--device", device],
        Duration::from_secs(15),
    )
    .map(|_| ())
}

pub fn set_side(ctx: &Ctx, device: &str, side: Placement) -> Result<Option<Member>, Fail> {
    let v = call(
        ctx,
        &["set-side", "--device", device, "--side", side.arg()],
        Duration::from_secs(15),
    )?;
    Ok(v.get("member").and_then(Member::from_json))
}

pub fn rename(ctx: &Ctx, name: &str) -> Result<desk::Me, Fail> {
    let v = call(ctx, &["rename", "--name", name], Duration::from_secs(10))?;
    v.get("me")
        .and_then(desk::Me::from_json)
        .ok_or_else(|| Fail::new("internal", "The engine did not confirm the new name."))
}

pub fn get_map(ctx: &Ctx) -> Result<Value, Fail> {
    call(ctx, &["get-map"], Duration::from_secs(8))
}

pub fn set_map(
    ctx: &Ctx,
    nodes: &[wb_proto::DeskNodeWire],
    dead_corners_px: u32,
    crossing_delay_ms: u32,
) -> Result<(), Fail> {
    let json = serde_json::to_string(nodes)
        .map_err(|e| Fail::new("bad_request", &format!("serialize map: {e}")))?;
    let dc = dead_corners_px.to_string();
    let cd = crossing_delay_ms.to_string();
    call(
        ctx,
        &[
            "set-map",
            "--json",
            &json,
            "--dead-corners-px",
            &dc,
            "--crossing-delay-ms",
            &cd,
        ],
        Duration::from_secs(12),
    )
    .map(|_| ())
}

pub fn set_hotkeys(ctx: &Ctx, bindings: &[wb_core::hotkeys::HotkeyBinding]) -> Result<(), Fail> {
    let json = serde_json::to_string(bindings)
        .map_err(|e| Fail::new("bad_request", &format!("serialize hotkeys: {e}")))?;
    call(
        ctx,
        &["set-hotkeys", "--json", &json],
        Duration::from_secs(10),
    )
    .map(|_| ())
}

pub fn identify(ctx: &Ctx) -> Result<(), Fail> {
    call(ctx, &["identify"], Duration::from_secs(8)).map(|_| ())
}

pub fn panic_all(ctx: &Ctx) -> Reply {
    run_ctx(ctx, &["panic"], Duration::from_secs(15))
}

/// This computer's fingerprint via `windowbridge identity` (creates the identity on first use).
pub fn identity(ctx: &Ctx) -> Result<String, String> {
    let r = run(&ctx.engine, &["identity"], Duration::from_secs(20));
    if let Some(e) = r.spawn_error {
        return Err(format!("Could not run the WindowBridge engine: {e}"));
    }
    let fp = r
        .stdout
        .lines()
        .map(str::trim)
        .find(|l| config::is_fingerprint(l));
    fp.map(|s| s.to_ascii_lowercase())
        .ok_or_else(|| "The engine did not return a fingerprint.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Codec, Mods, Side};

    const FP_A: &str = "8b57b09835e69178395c6156972e5b0118e91bd25f7c045b0ce5f9cb6c1e42c6";
    const FP_B: &str = "929980a51c0ea779218ce60205cf1e8affd5080e6c9044dc6fef3f3405d3ccc5";

    fn cfg() -> Config {
        let mut c = Config::blank("PC-Tim", FP_A);
        c.other_name = "linux-ai".into();
        c.other_ip = "192.168.50.45".into();
        c.other_fp = FP_B.into();
        c.other_side = Side::Left;
        c
    }

    #[test]
    fn windows_command_line() {
        let a = lossy(&start_args(
            Platform::Windows,
            Path::new("C:\\cfg"),
            &cfg(),
            Path::new("C:\\cfg\\logs\\engine.log"),
        ));
        assert_eq!(
            a,
            [
                "guardian",
                "--agent-log",
                "C:\\cfg\\logs\\engine.log",
                "--",
                "--config-dir",
                "C:\\cfg",
                "--raw-keys",
                "auto",
                "--hotkey",
                "win+shift+alt",
                "--video-codec",
                "hevc",
                "--video-max-mbps",
                "80"
            ]
        );
        let mut c = cfg();
        c.ui.video = false;
        c.ui.hotkey = Mods {
            win: false,
            ctrl: true,
            alt: true,
            shift: false,
        };
        c.ui.codec = Codec::H264;
        let a = lossy(&start_args(
            Platform::Windows,
            Path::new("c.toml"),
            &c,
            Path::new("l"),
        ));
        assert!(a.ends_with(&["--hotkey".into(), "ctrl+alt".into(), "--no-video".into()]));
        assert!(!a.contains(&"--video-codec".to_string()));
    }

    #[test]
    fn linux_command_line() {
        let mut c = cfg();
        c.port = 50001;
        let a = lossy(&start_args(
            Platform::Linux,
            Path::new("/h/.config/WindowBridge"),
            &c,
            Path::new("/x"),
        ));
        assert_eq!(
            a,
            [
                "agent",
                "--config-dir",
                "/h/.config/WindowBridge",
                "--hotkey",
                "win+shift+alt"
            ]
        );
        c.ui.video = false;
        let a = lossy(&start_args(
            Platform::Linux,
            Path::new("c"),
            &c,
            Path::new("l"),
        ));
        assert_eq!(a.last().unwrap(), "--no-video");
    }

    #[test]
    fn desk_mode_never_passes_testbed_listen_or_connect_flags() {
        for platform in [Platform::Windows, Platform::Linux] {
            let a = lossy(&start_args(
                platform,
                Path::new("d"),
                &cfg(),
                Path::new("l"),
            ));
            for old in ["--testbed", "--connect-testbed", "--listen", "--connect"] {
                assert!(!a.contains(&old.to_string()), "{platform:?}: {old}");
            }
            let at = a.iter().position(|x| x == "--config-dir").unwrap();
            assert_eq!(a[at + 1], "d");
            if platform == Platform::Windows {
                let dashes = a.iter().position(|x| x == "--").unwrap();
                assert!(at > dashes, "an agent argument, after the `--`");
            }
        }
    }

    #[test]
    fn join_arguments() {
        let a = join_args(
            &JoinTarget::Device("8c41e07a9b2d3f10".into()),
            "482913",
            Placement::Left,
        );
        assert_eq!(
            a,
            [
                "pair-join",
                "--device",
                "8c41e07a9b2d3f10",
                "--pin",
                "482913",
                "--side",
                "left"
            ]
        );
        let b = join_args(
            &JoinTarget::Addr("192.168.1.5:49200".into()),
            "000001",
            Placement::None,
        );
        assert_eq!(b[1..3], ["--addr", "192.168.1.5:49200"]);
        assert_eq!(b.last().unwrap(), "none");
    }

    #[test]
    fn share_input_adds_kvm_only_when_on() {
        for platform in [Platform::Windows, Platform::Linux] {
            let mut c = cfg();
            let off = lossy(&start_args(platform, Path::new("c"), &c, Path::new("l")));
            assert!(
                !off.contains(&"--kvm".to_string()),
                "{platform:?}: off by default"
            );
            c.ui.share_input = true;
            let on = lossy(&start_args(platform, Path::new("c"), &c, Path::new("l")));
            assert_eq!(on.last().unwrap(), "--kvm");
            assert_eq!(on.iter().filter(|x| *x == "--kvm").count(), 1);
            // On Windows it comes after the `--` (an agent argument, not a guardian one).
            if platform == Platform::Windows {
                let dashes = on.iter().position(|x| x == "--").unwrap();
                let kvm = on.iter().position(|x| x == "--kvm").unwrap();
                assert!(kvm > dashes);
            }
        }
    }

    #[test]
    fn raw_keys_is_a_windows_agent_argument_only() {
        use crate::config::RawKeys;
        for (mode, word) in [
            (RawKeys::Auto, "auto"),
            (RawKeys::On, "on"),
            (RawKeys::Off, "off"),
        ] {
            let mut c = cfg();
            c.ui.raw_keys = mode;
            let w = lossy(&start_args(
                Platform::Windows,
                Path::new("c"),
                &c,
                Path::new("l"),
            ));
            let dashes = w.iter().position(|x| x == "--").unwrap();
            let at = w.iter().position(|x| x == "--raw-keys").unwrap();
            assert!(at > dashes, "an agent argument, after the `--`");
            assert_eq!(w[at + 1], word);
            let l = lossy(&start_args(
                Platform::Linux,
                Path::new("c"),
                &c,
                Path::new("l"),
            ));
            assert!(!l.contains(&"--raw-keys".to_string()));
        }
    }

    #[test]
    fn clipboard_opt_out_only_matters_with_sharing_on() {
        for platform in [Platform::Windows, Platform::Linux] {
            let mut c = cfg();
            c.ui.share_input = true;
            let on = lossy(&start_args(platform, Path::new("c"), &c, Path::new("l")));
            assert!(
                !on.contains(&"--no-clipboard".to_string()),
                "default: shared"
            );
            c.ui.share_clipboard = false;
            let off = lossy(&start_args(platform, Path::new("c"), &c, Path::new("l")));
            assert!(off.contains(&"--no-clipboard".to_string()));
            assert_eq!(off.last().unwrap(), "--kvm");
            c.ui.share_input = false;
            let none = lossy(&start_args(platform, Path::new("c"), &c, Path::new("l")));
            assert!(!none.contains(&"--no-clipboard".to_string()));
        }
    }

    /// A fake engine: `status` answers while `running` exists, `guardian`/`agent` create it and
    /// record their arguments, `shutdown` removes it, anything else records and answers ok.
    fn fake_engine(dir: &Path) -> PathBuf {
        #[cfg(windows)]
        {
            let p = dir.join("fake.cmd");
            std::fs::write(
                &p,
                "@echo off\r\nset D=%~dp0\r\nif \"%1\"==\"status\" goto st\r\nif \"%1\"==\"shutdown\" goto sd\r\n\
                 if \"%1\"==\"guardian\" goto run\r\nif \"%1\"==\"agent\" goto run\r\n\
                 echo %* > \"%D%last.txt\"\r\necho {\"ok\":true}\r\nexit /b 0\r\n\
                 :run\r\necho %* > \"%D%args.txt\"\r\necho x > \"%D%running\"\r\nexit /b 0\r\n\
                 :sd\r\ndel \"%D%running\" >nul 2>&1\r\necho {\"ok\":true}\r\nexit /b 0\r\n\
                 :st\r\nif exist \"%D%running\" (echo {\"ok\":true,\"agent_pid\":1,\"peers\":[],\"leases\":[]}& exit /b 0)\r\n\
                 echo {\"ok\":false,\"error\":\"no engine\"}\r\nexit /b 1\r\n",
            )
            .unwrap();
            p
        }
        #[cfg(not(windows))]
        {
            use std::io::Write;
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("fake.sh");
            let tmp = dir.join("fake.sh.tmp");
            let mut f = std::fs::File::create(&tmp).unwrap();
            f.write_all(
                "#!/bin/sh\nD=$(dirname \"$0\")\ncase \"$1\" in\n\
                 status) if [ -f \"$D/running\" ]; then echo '{\"ok\":true,\"agent_pid\":1,\"peers\":[],\"leases\":[]}'; exit 0; fi; echo '{\"ok\":false,\"error\":\"no engine\"}'; exit 1;;\n\
                 shutdown) rm -f \"$D/running\"; echo '{\"ok\":true}';;\n\
                 guardian|agent) echo \"$@\" > \"$D/args.txt\"; touch \"$D/running\";;\n\
                 *) echo \"$@\" > \"$D/last.txt\"; echo '{\"ok\":true}';;\nesac\n"
                    .as_bytes(),
            )
            .unwrap();
            f.sync_all().unwrap();
            drop(f);
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::rename(&tmp, &p).unwrap();
            p
        }
    }

    fn ctx_in(dir: &Path) -> Ctx {
        Ctx {
            engine: fake_engine(dir),
            config_dir: dir.join("cfg"),
            platform: Platform::current(),
        }
    }

    #[test]
    fn start_status_stop_with_fake_engine() {
        let d = tempfile::tempdir().unwrap();
        let ctx = ctx_in(d.path());
        assert!(!poll_status(&ctx).running);
        // First run: no settings file at all, the engine still starts (desk mode).
        let v = start_engine(&ctx, Duration::from_secs(10));
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["migrated"], false);
        assert!(poll_status(&ctx).running);
        let args = std::fs::read_to_string(d.path().join("args.txt")).unwrap();
        assert!(
            args.contains("--config-dir")
                && !args.contains("--testbed")
                && args.contains("win+shift+alt"),
            "{args}"
        );
        assert!(
            !ctx.config_dir.join("desk.toml").exists(),
            "nothing to migrate"
        );
        stop_engine(&ctx, Duration::from_secs(10));
        // An old hand-made setup is carried over when the engine starts.
        let me = crate::sys::device_name();
        let legacy = format!(
            "quic_port = 49200
[machines.\"{me}\"]
os=\"windows\"
cert_fingerprint=\"{FP_A}\"
             [machines.\"{me}-peer\"]
os=\"linux\"
ip=\"192.168.50.45\"
cert_fingerprint=\"{FP_B}\"
"
        );
        std::fs::create_dir_all(&ctx.config_dir).unwrap();
        std::fs::write(config::config_path(&ctx.config_dir), legacy).unwrap();
        let v = start_engine(&ctx, Duration::from_secs(10));
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["migrated"], true);
        let o = desk::read_offline(&ctx.config_dir).unwrap();
        assert_eq!(o.members.len(), 1);
        // Already running is not an error and does not spawn again.
        assert_eq!(
            start_engine(&ctx, Duration::from_secs(5))["already_running"],
            true
        );
        let v = stop_engine(&ctx, Duration::from_secs(10));
        assert_eq!(v["ok"], true, "{v}");
        assert!(!poll_status(&ctx).running);
        assert_eq!(
            stop_engine(&ctx, Duration::from_secs(5))["already_stopped"],
            true
        );
    }

    #[test]
    fn return_and_teleport_arguments() {
        let d = tempfile::tempdir().unwrap();
        let ctx = ctx_in(d.path());
        let r = return_windows(&ctx, Some("abc123"));
        assert!(r.ok());
        let last = std::fs::read_to_string(d.path().join("last.txt")).unwrap();
        assert_eq!(
            last.split_whitespace().collect::<Vec<_>>(),
            ["return", "--lease", "abc123"]
        );
        return_windows(&ctx, None);
        let last = std::fs::read_to_string(d.path().join("last.txt")).unwrap();
        assert_eq!(
            last.split_whitespace().collect::<Vec<_>>(),
            ["return", "--all"]
        );
        teleport(&ctx, 42, Some("linux-ai"));
        let last = std::fs::read_to_string(d.path().join("last.txt")).unwrap();
        assert_eq!(
            last.split_whitespace().collect::<Vec<_>>(),
            ["teleport", "--pid", "42", "--peer", "linux-ai"]
        );
        recover_all(&ctx);
        let last = std::fs::read_to_string(d.path().join("last.txt")).unwrap();
        assert_eq!(
            last.split_whitespace().collect::<Vec<_>>(),
            ["recover", "--all"]
        );
    }

    #[test]
    fn missing_engine_is_reported() {
        let ctx = Ctx {
            engine: PathBuf::from("definitely-not-a-real-engine-binary"),
            config_dir: PathBuf::from("."),
            platform: Platform::current(),
        };
        let r = run(&ctx.engine, &["status"], Duration::from_secs(2));
        assert!(r.spawn_error.is_some());
        assert!(r.message("Status").contains("Could not run"));
        assert!(!poll_status(&ctx).running);
    }

    #[test]
    fn cli_args_translate_to_direct_ipc_requests() {
        assert_eq!(cli_args_to_ipc(&["status"]), Some(json!({"cmd": "status"})));
        assert_eq!(
            cli_args_to_ipc(&["return", "--all"]),
            Some(json!({"cmd": "return", "lease": null, "all": true}))
        );
        assert_eq!(
            cli_args_to_ipc(&["return", "--lease", "abc"]),
            Some(json!({"cmd": "return", "lease": "abc", "all": false}))
        );
        assert_eq!(cli_args_to_ipc(&["teleport", "--pid", "1"]), None);
    }
}

//! `windowbridge guardian`: tiny supervisor (`01 §2`, `03 §4`). No network, no capture, no GUI.
//!
//! sweep → launch `windowbridge agent --watchdog <shm>` → wait on the process handle and the
//! watchdog tick → abnormal exit (no clean-exit flag) or a tick stale for 3 s (kill first) →
//! recover every journal entry → restart with backoff 1 s, 5 s, 30 s; more than 3 restarts within
//! a minute → stay down (the windows are restored) and log. A clean agent exit ends the guardian.

use crate::control::{self, Request};
use crate::recovery;
use crate::watchdog::{self, Watchdog};
use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};
use wb_core::journal::Journal;
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::BOOL;

pub struct GuardianArgs {
    pub agent_log: Option<PathBuf>,
    pub agent_args: Vec<String>,
}

/// Watchdog tick older than this → the agent is hung (`03 §4`).
const STALE: Duration = Duration::from_secs(3);
/// The agent's first tick must arrive within this (sweep + startup).
const STARTUP_GRACE: Duration = Duration::from_secs(15);
const POLL_MS: u32 = 500;
const BACKOFF_S: [u64; 3] = [1, 5, 30];
const RESTART_WINDOW: Duration = Duration::from_secs(60);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

enum Ended {
    Exited(Option<i32>),
    Hung,
}

/// Keep the agent log from growing without bound: 3-generation rolling rotation above 5 MiB.
fn rotate_log_3(path: &std::path::Path) {
    const MAX_BYTES: u64 = 5 * 1024 * 1024;
    if !std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_BYTES) {
        return;
    }
    let ext_path = |n: u8| {
        let mut os = path.as_os_str().to_os_string();
        os.push(format!(".{n}"));
        PathBuf::from(os)
    };
    let _ = std::fs::remove_file(ext_path(3));
    let _ = std::fs::rename(ext_path(2), ext_path(3));
    let _ = std::fs::rename(ext_path(1), ext_path(2));
    let _ = std::fs::rename(path, ext_path(1));
}

fn spawn_agent(exe: &PathBuf, wd_name: &str, a: &GuardianArgs) -> Result<Child> {
    let mut cmd = Command::new(exe);
    cmd.arg("agent")
        .arg("--watchdog")
        .arg(wd_name)
        .args(&a.agent_args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null());
    match &a.agent_log {
        Some(p) => {
            rotate_log_3(p);
            let f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .with_context(|| format!("open agent log {}", p.display()))?;
            cmd.stdout(f.try_clone()?).stderr(f);
        }
        None => {
            cmd.stdout(Stdio::null()).stderr(Stdio::inherit());
        }
    }
    cmd.spawn().context("spawn agent")
}

fn supervise(child: &mut Child, wd: &Watchdog, launched: Instant) -> Ended {
    let h = HANDLE(child.as_raw_handle());
    let pid = child.id();
    let mut last = wd.tick_value();
    let mut last_change = Instant::now();
    let mut ticked = last != 0;
    loop {
        // SAFETY: waiting on our own child's process handle (valid while `child` lives).
        if unsafe { WaitForSingleObject(h, POLL_MS) } == WAIT_OBJECT_0 {
            let code = child.wait().ok().and_then(|s| s.code());
            return Ended::Exited(code);
        }
        let t = wd.tick_value();
        if t != last {
            last = t;
            last_change = Instant::now();
            ticked = true;
        }
        let hung = if ticked {
            last_change.elapsed() >= STALE
        } else {
            launched.elapsed() >= STARTUP_GRACE
        };
        if hung {
            warn!(
                pid,
                watchdog_pid = wd.agent_pid(),
                stale_ms = last_change.elapsed().as_millis() as u64,
                ticked,
                "agent hung: watchdog tick stale; killing it"
            );
            let _ = child.kill();
            let _ = child.wait();
            return Ended::Hung;
        }
    }
}

unsafe extern "system" fn console_handler(ctrl: u32) -> BOOL {
    info!(ctrl, "console control event: asking the agent to shut down");
    if let Err(e) = control::request(&Request::Shutdown) {
        warn!("agent shutdown request failed: {e:#}");
    }
    // The supervise loop sees the clean exit and returns; recover here too in case the agent
    // was not running (restart backoff).
    std::thread::sleep(Duration::from_millis(1500));
    if let Ok(j) = Journal::open_default() {
        recovery::recover_all(&j, "guardian console event", &mut || {});
    }
    std::process::exit(0)
}

pub fn run(a: GuardianArgs) -> Result<()> {
    wb_win32::set_dpi_aware();
    let _instance = watchdog::single_instance("guardian")?;
    let journal = Journal::open_default().context("open journal")?;
    let t = Instant::now();
    let s = recovery::recover_all(&journal, "guardian startup sweep", &mut || {});
    info!(
        restored = s.restored(),
        discarded = s.discarded(),
        failed = s.failed(),
        ms = t.elapsed().as_millis() as u64,
        dir = %journal.dir().display(),
        "guardian sweep done"
    );
    let wd_name = Watchdog::name_for(std::process::id());
    let wd = Watchdog::create(&wd_name)?;
    // SAFETY: registering a static handler function.
    if let Err(e) = unsafe {
        windows::Win32::System::Console::SetConsoleCtrlHandler(Some(console_handler), true)
    } {
        warn!("SetConsoleCtrlHandler: {e}");
    }
    let exe = std::env::current_exe().context("current exe")?;
    let mut restarts: VecDeque<Instant> = VecDeque::new();
    loop {
        wd.reset();
        let mut child = spawn_agent(&exe, &wd_name, &a)?;
        let pid = child.id();
        info!(pid, watchdog = %wd_name, args = ?a.agent_args, "agent started");
        let ended = supervise(&mut child, &wd, Instant::now());
        match ended {
            Ended::Exited(code) if wd.clean_exit() => {
                info!(pid, ?code, "agent exited cleanly; guardian exiting");
                // Belt and braces: nothing should be left, but a final sweep is cheap.
                recovery::recover_all(&journal, "guardian final check", &mut || {});
                return Ok(());
            }
            Ended::Exited(code) => {
                warn!(pid, ?code, "agent exited abnormally (no clean-exit flag)")
            }
            Ended::Hung => {}
        }
        let t = Instant::now();
        let s = recovery::recover_all(&journal, "agent crash/hang", &mut || {});
        info!(
            restored = s.restored(),
            discarded = s.discarded(),
            failed = s.failed(),
            ms = t.elapsed().as_millis() as u64,
            "guardian recovery done"
        );
        let now = Instant::now();
        while restarts
            .front()
            .is_some_and(|t| now.duration_since(*t) > RESTART_WINDOW)
        {
            restarts.pop_front();
        }
        if restarts.len() >= BACKOFF_S.len() {
            error!(
                "agent failed {} times within a minute; staying down (parked windows were restored)",
                restarts.len() + 1
            );
            bail!("agent keeps failing; guardian gave up");
        }
        let delay = BACKOFF_S[restarts.len()];
        info!(delay_s = delay, "restarting agent in {delay}s");
        std::thread::sleep(Duration::from_secs(delay));
        restarts.push_back(Instant::now());
    }
}

//! Software KVM, Linux agent side (`--kvm`): turn the Windows machine's `Control::Kvm` events into
//! input on this desktop.
//!
//! [`run`] opens the RemoteDesktop portal session + libei ([`wb_linux::eis`]), publishes what the
//! devices can do ([`KvmReadyState`], which every viewer session announces to its peer as
//! `Control::KvmReady`) and applies the events the sessions hand over ([`crate::kvm_link`]).
//! If the portal is refused or unavailable it logs one warning and stays silent: no `KvmReady`,
//! the agent is otherwise unaffected.
//!
//! [`Router`] is the pure part: which connection owns the pointer, and what to do on `Enter`,
//! `Leave` and a connection ending (release everything). Only the connection that sent `Enter`
//! may inject; a connection that ends while it owns the pointer releases it.

use crate::kvm_link::{ClipPayload, ClipStats, Inbound, KvmLink, KvmReadyState, KvmStatus};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tracing::{info, warn};
use wb_core::input_router::{button_to_evdev, hid_to_evdev};
use wb_linux::KwinBridge;
use wb_linux::eis::{self, EisCmd, EisState};
use wb_proto::KvmEvent;

/// One `Kvm` event as an input command. Wheel: the wire uses the Windows convention (positive =
/// up / right), libei scrolls positive = down. `None` for keys without an evdev code.
fn translate(ev: KvmEvent) -> Option<EisCmd> {
    Some(match ev {
        KvmEvent::Enter { x, y } => EisCmd::Enter { x, y },
        KvmEvent::Leave => EisCmd::Leave,
        KvmEvent::Motion { dx, dy, x, y } => EisCmd::Motion { dx, dy, x, y },
        KvmEvent::Button { button, pressed } => EisCmd::Button {
            code: u32::from(button_to_evdev(button)),
            pressed,
        },
        KvmEvent::Wheel { dx_v120, dy_v120 } => EisCmd::Scroll {
            dx_v120,
            dy_v120: dy_v120.saturating_neg(),
        },
        KvmEvent::Key { hid_usage, pressed } => EisCmd::Key {
            code: u32::from(hid_to_evdev(hid_usage)?),
            pressed,
        },
    })
}

/// Which connection controls the pointer.
#[derive(Debug, Default)]
pub struct Router {
    owner: Option<usize>,
}

impl Router {
    pub fn is_remote(&self) -> bool {
        self.owner.is_some()
    }

    /// Commands to apply for one inbound item.
    pub fn on_inbound(&mut self, item: Inbound) -> Vec<EisCmd> {
        let mut out = Vec::new();
        match item {
            Inbound::Event { conn, ev } => match ev {
                KvmEvent::Enter { .. } => {
                    if self.owner.is_some_and(|o| o != conn) {
                        // A new connection takes over: the old owner is stale.
                        out.push(EisCmd::Leave);
                    }
                    self.owner = Some(conn);
                    out.extend(translate(ev));
                }
                KvmEvent::Leave => {
                    if self.owner == Some(conn) {
                        self.owner = None;
                        out.push(EisCmd::Leave);
                    }
                }
                _ => {
                    if self.owner == Some(conn) {
                        out.extend(translate(ev));
                    }
                }
            },
            Inbound::ConnClosed { conn } => {
                if self.owner == Some(conn) {
                    self.owner = None;
                    out.push(EisCmd::Leave);
                }
            }
            Inbound::Panic => {
                if self.owner.take().is_some() {
                    out.push(EisCmd::Leave);
                }
            }
            Inbound::PeerReady { .. } => {}
        }
        out
    }

    /// The devices went away: forget the owner.
    pub fn devices_lost(&mut self) {
        self.owner = None;
    }
}

fn have_wl_clipboard() -> bool {
    let ok = |bin: &str| {
        std::process::Command::new(bin)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    ok("wl-paste") && ok("wl-copy")
}

async fn wl_clipboard_task(
    out: broadcast::Sender<ClipPayload>,
    mut peer_clip: mpsc::UnboundedReceiver<ClipPayload>,
    stats: Arc<ClipStats>,
) {
    use std::io::Write;
    use wb_core::clipboard::{ClipSync, Local, is_png};
    info!("shared clipboard: on (text + PNG, through wl-clipboard)");
    let mut sync = ClipSync::default();
    let t0 = std::time::Instant::now();
    let (watch_tx, mut watch_rx) = mpsc::unbounded_channel::<()>();
    std::thread::Builder::new()
        .name("wb-wl-watch".into())
        .spawn(move || {
            use std::io::BufRead;
            if let Ok(mut child) = std::process::Command::new("wl-paste")
                .args(["--watch", "echo", "c"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                && let Some(stdout) = child.stdout.take()
            {
                let mut r = std::io::BufReader::new(stdout);
                let mut line = String::new();
                while r.read_line(&mut line).is_ok_and(|n| n > 0) {
                    line.clear();
                    if watch_tx.send(()).is_err() {
                        break;
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
            }
        })
        .ok();
    let mut fallback_poll = tokio::time::interval(Duration::from_millis(2500));
    fallback_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut watch_alive = true;
    loop {
        tokio::select! {
            w = watch_rx.recv(), if watch_alive => {
                if w.is_none() {
                    watch_alive = false;
                    continue;
                }
                if !stats.active() {
                    continue;
                }
                let payload = tokio::task::spawn_blocking(|| {
                    let types = std::process::Command::new("wl-paste")
                        .arg("--list-types")
                        .stdin(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .output()
                        .ok()
                        .filter(|o| o.status.success())
                        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                        .unwrap_or_default();
                    let has_text = types.lines().any(|l| {
                        let t = l.trim();
                        t.starts_with("text/plain") || t == "UTF8_STRING"
                    });
                    if has_text {
                        return std::process::Command::new("wl-paste")
                            .args(["--no-newline", "--type", "text/plain"])
                            .stdin(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .output()
                            .ok()
                            .filter(|o| o.status.success())
                            .and_then(|o| String::from_utf8(o.stdout).ok())
                            .filter(|s| !s.is_empty())
                            .map(ClipPayload::Text);
                    }
                    if types.lines().any(|l| l.trim() == "image/png") {
                        return std::process::Command::new("wl-paste")
                            .args(["--type", "image/png"])
                            .stdin(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .output()
                            .ok()
                            .filter(|o| o.status.success() && is_png(&o.stdout))
                            .map(|o| ClipPayload::Image(bytes::Bytes::from(o.stdout)));
                    }
                    None
                }).await.ok().flatten();
                let Some(payload) = payload else {
                    continue;
                };
                let now_ms = t0.elapsed().as_millis() as u64;
                let dec = match &payload {
                    ClipPayload::Text(t) => sync.on_local(now_ms, t),
                    ClipPayload::Image(png) => sync.on_local_image(now_ms, png),
                };
                match dec {
                    Local::Send => {
                        let _ = out.send(payload);
                        ClipStats::bump(&stats.sent);
                    }
                    Local::TooBig => ClipStats::bump(&stats.skipped_too_big),
                    Local::Ignore => {}
                }
            }
            _ = fallback_poll.tick(), if !watch_alive => {
                if !stats.active() {
                    continue;
                }
            }
            p = peer_clip.recv() => {
                let Some(p) = p else { break };
                let now_ms = t0.elapsed().as_millis() as u64;
                let ok = match &p {
                    ClipPayload::Text(t) => sync.on_peer(now_ms, t),
                    ClipPayload::Image(png) => sync.on_peer_image(now_ms, png),
                };
                if stats.active() && ok {
                    let ok = tokio::task::spawn_blocking(move || {
                        let (mime, bytes): (&str, Vec<u8>) = match p {
                            ClipPayload::Text(t) => ("text/plain", t.into_bytes()),
                            ClipPayload::Image(png) => ("image/png", png.to_vec()),
                        };
                        let mut child = std::process::Command::new("wl-copy")
                            .args(["--type", mime])
                            .stdin(std::process::Stdio::piped())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .spawn()
                            .ok()?;
                        if let Some(mut stdin) = child.stdin.take() {
                            stdin.write_all(&bytes).ok()?;
                        }
                        child.wait().ok().filter(|s| s.success()).map(|_| ())
                    }).await.ok().flatten().is_some();
                    if ok {
                        ClipStats::bump(&stats.received);
                    } else {
                        ClipStats::bump(&stats.errors);
                    }
                }
            }
        }
    }
}

/// Shared clipboard (text + PNG): Klipper on KDE, else `wl-clipboard`, else Xwayland `CLIPBOARD`.
async fn clipboard_task(
    kwin: Arc<KwinBridge>,
    out: broadcast::Sender<ClipPayload>,
    mut peer_clip: mpsc::UnboundedReceiver<ClipPayload>,
    stats: Arc<ClipStats>,
) {
    use std::io::Write;
    use wb_core::clipboard::{ClipSync, Local};
    let klipper = match wb_linux::klipper::Klipper::connect(kwin.connection()).await {
        Ok(k) => k,
        Err(e) => {
            let have_wl = tokio::task::spawn_blocking(have_wl_clipboard)
                .await
                .unwrap_or(false);
            if have_wl {
                wl_clipboard_task(out, peer_clip, stats).await;
                return;
            }
            if std::env::var_os("DISPLAY").is_some() {
                crate::kvm_x11::clipboard_task(out, peer_clip, stats).await;
                return;
            }
            warn!("shared clipboard unavailable (no Klipper, wl-clipboard, or Xwayland): {e:#}");
            stats.enabled.store(false, Ordering::Relaxed);
            return;
        }
    };
    let mut changes = match klipper.changes().await {
        Ok(c) => c,
        Err(e) => {
            warn!("shared clipboard unavailable (Klipper signal): {e:#}");
            stats.enabled.store(false, Ordering::Relaxed);
            return;
        }
    };
    info!("shared clipboard: on (text + PNG, through Klipper)");
    let mut sync = ClipSync::default();
    let t0 = std::time::Instant::now();
    loop {
        tokio::select! {
            more = changes.next() => {
                if !more {
                    break;
                }
                if !stats.active() {
                    continue;
                }
                let text = match klipper.get().await {
                    Ok(t) => t,
                    Err(_) => {
                        ClipStats::bump(&stats.errors);
                        continue;
                    }
                };
                let now_ms = t0.elapsed().as_millis() as u64;
                if !text.is_empty() {
                    match sync.on_local(now_ms, &text) {
                        Local::Send => {
                            let _ = out.send(ClipPayload::Text(text));
                            ClipStats::bump(&stats.sent);
                        }
                        Local::TooBig => ClipStats::bump(&stats.skipped_too_big),
                        Local::Ignore => {}
                    }
                } else if have_wl_clipboard()
                    && let Some(png) = tokio::task::spawn_blocking(|| {
                        std::process::Command::new("wl-paste")
                            .args(["--type", "image/png"])
                            .stdin(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .output()
                            .ok()
                            .filter(|o| o.status.success() && wb_core::clipboard::is_png(&o.stdout))
                            .map(|o| o.stdout)
                    }).await.ok().flatten()
                {
                    match sync.on_local_image(now_ms, &png) {
                        Local::Send => {
                            let _ = out.send(ClipPayload::Image(bytes::Bytes::from(png)));
                            ClipStats::bump(&stats.sent);
                        }
                        Local::TooBig => ClipStats::bump(&stats.skipped_too_big),
                        Local::Ignore => {}
                    }
                }
            }
            p = peer_clip.recv() => {
                let Some(p) = p else { break };
                let now_ms = t0.elapsed().as_millis() as u64;
                match p {
                    ClipPayload::Text(t) => {
                        if stats.active() && sync.on_peer(now_ms, &t) {
                            if klipper.set(&t).await.is_ok() {
                                ClipStats::bump(&stats.received);
                            } else {
                                ClipStats::bump(&stats.errors);
                            }
                        }
                    }
                    ClipPayload::Image(png) => {
                        if stats.active() && sync.on_peer_image(now_ms, &png) && have_wl_clipboard() {
                            let ok = tokio::task::spawn_blocking(move || {
                                let mut child = std::process::Command::new("wl-copy")
                                    .args(["--type", "image/png"])
                                    .stdin(std::process::Stdio::piped())
                                    .stdout(std::process::Stdio::null())
                                    .stderr(std::process::Stdio::null())
                                    .spawn()
                                    .ok()?;
                                if let Some(mut stdin) = child.stdin.take() {
                                    stdin.write_all(&png).ok()?;
                                }
                                child.wait().ok().filter(|s| s.success()).map(|_| ())
                            }).await.ok().flatten().is_some();
                            if ok {
                                ClipStats::bump(&stats.received);
                            } else {
                                ClipStats::bump(&stats.errors);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// How often the process list is scanned for another KVM's client when idle.
pub(crate) const SCAN_EVERY: Duration = Duration::from_secs(10);

/// Result of scanning `/proc` for another mouse-sharing client on Linux.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LinuxKvmScan {
    /// Connected client actively sharing input (pauses WindowBridge KVM).
    pub active: Option<&'static str>,
    /// Client process present in `/proc` with no established remote TCP connection (informational
    /// warning only; does not block WindowBridge while its server is off or unreachable).
    pub idle: Option<&'static str>,
}

/// Does `pid` own any socket inode in `active_inodes`? Returns `true` on unreadable `/proc/PID/fd`
/// (fail-safe: another user's KVM client whose descriptors we cannot inspect still pauses us).
fn pid_has_established_socket(pid: &str, active_inodes: &std::collections::HashSet<u64>) -> bool {
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return true;
    };
    for fd in fds.flatten() {
        let Ok(target) = std::fs::read_link(fd.path()) else {
            continue;
        };
        let Some(s) = target.to_str() else { continue };
        if let Some(ino) = wb_core::kvm_peers::parse_socket_link(s)
            && active_inodes.contains(&ino)
        {
            return true;
        }
    }
    false
}

/// Scan `/proc` (names, dual-role argument lists, and `/proc/net/tcp{,6}` socket states; nothing
/// is opened for writing or signalled) for another KVM's client.
pub(crate) fn scan_other_kvm() -> LinuxKvmScan {
    let Some(rd) = std::fs::read_dir("/proc").ok() else {
        return LinuxKvmScan::default();
    };
    let mut tcp_inodes: Option<Option<std::collections::HashSet<u64>>> = None;
    let mut idle = None;
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(pid) = name
            .to_str()
            .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
        else {
            continue;
        };
        let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) else {
            continue;
        };
        let cmdline = if wb_core::kvm_peers::linux_needs_cmdline(&comm) {
            std::fs::read(format!("/proc/{pid}/cmdline"))
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let Some(n) = wb_core::kvm_peers::linux_client(&comm, &cmdline) else {
            continue;
        };
        if !wb_core::kvm_peers::linux_client_uses_tcp(n) {
            return LinuxKvmScan {
                active: Some(n),
                idle: None,
            };
        }
        let inodes = tcp_inodes.get_or_insert_with(|| {
            let v4 = std::fs::read_to_string("/proc/net/tcp");
            let v6 = std::fs::read_to_string("/proc/net/tcp6");
            match (v4, v6) {
                (Err(_), Err(_)) => None, // fail-safe: treat TCP table unavailability as active
                (a, b) => Some(wb_core::kvm_peers::established_remote_tcp_inodes(
                    &a.unwrap_or_default(),
                    &b.unwrap_or_default(),
                )),
            }
        });
        let connected = match inodes {
            Some(set) => !set.is_empty() && pid_has_established_socket(pid, set),
            None => true,
        };
        if connected {
            return LinuxKvmScan {
                active: Some(n),
                idle: None,
            };
        }
        if idle.is_none() {
            idle = Some(n);
        }
    }
    LinuxKvmScan { active: None, idle }
}

/// Install the link between the sessions and the controller and start the controller task.
/// Returns the handle to stop it (`stop` then await, with a timeout).
pub fn spawn(
    kwin: Arc<KwinBridge>,
    status: Arc<KvmStatus>,
    clipboard: bool,
) -> (tokio::task::JoinHandle<()>, oneshot::Sender<()>) {
    let (ready_tx, _ready_rx) = watch::channel(KvmReadyState::default());
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (clip_out, _clip_rx) = broadcast::channel(8);
    let (clip_in, clip_in_rx) = mpsc::unbounded_channel();
    let (kvm_out, _kvm_rx) = broadcast::channel(1024);
    crate::kvm_link::install(Arc::new(KvmLink {
        ready: ready_tx.clone(),
        inbound: in_tx,
        clip_out: clip_out.clone(),
        clip_in,
        kvm_out: kvm_out.clone(),
    }));
    let x11 = crate::kvm_x11::backend() == crate::kvm_x11::Backend::X11;
    status.set_backend(crate::kvm_x11::backend().name());
    if clipboard && x11 {
        status.clip().enabled.store(true, Ordering::Relaxed);
        tokio::spawn(crate::kvm_x11::clipboard_task(
            clip_out,
            clip_in_rx,
            status.clip().clone(),
        ));
    } else if clipboard {
        status.clip().enabled.store(true, Ordering::Relaxed);
        tokio::spawn(clipboard_task(
            kwin.clone(),
            clip_out,
            clip_in_rx,
            status.clip().clone(),
        ));
    }
    status.set_enabled(true);
    let (stop_tx, stop_rx) = oneshot::channel();
    let h = if x11 {
        tokio::spawn(crate::kvm_x11::run(
            ready_tx, in_rx, kvm_out, status, stop_rx,
        ))
    } else {
        tokio::spawn(run(kwin, ready_tx, in_rx, status, stop_rx))
    };
    (h, stop_tx)
}

async fn run(
    kwin: Arc<KwinBridge>,
    ready: watch::Sender<KvmReadyState>,
    mut inbound: mpsc::UnboundedReceiver<Inbound>,
    status: Arc<KvmStatus>,
    mut stop: oneshot::Receiver<()>,
) {
    let token = wb_core::journal::state_root().join("kvm-restore-token");
    info!("software KVM: opening the RemoteDesktop portal session (KDE asks for permission once)");
    'reconnect: loop {
        let session = tokio::select! {
            r = eis::start(kwin.connection(), token.clone()) => r,
            _ = &mut stop => return,
        };
        let session = match session {
            Ok(s) => s,
            Err(e) => {
                warn!("software KVM unavailable (no input will be accepted from the peer): {e:#}");
                status.set_error(Some(format!("{e:#}")));
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue 'reconnect,
                    _ = &mut stop => return,
                }
            }
        };
        let mut devices = session.state();
        let mut router = Router::default();
        let mut last = *devices.borrow_and_update();
        // Another KVM's client actively connected here: withdraw (`width 0`) until it disconnects.
        let mut other: Option<&'static str> = None;
        let mut last_idle: Option<&'static str> = None;
        let mut scan = tokio::time::interval(SCAN_EVERY);
        scan.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        publish(&kwin, &ready, &status, last).await;
        let mut should_reconnect = false;
        loop {
            tokio::select! {
                ch = devices.changed() => {
                    if ch.is_err() {
                        should_reconnect = true;
                        break;
                    }
                    let s = *devices.borrow_and_update();
                    last = s;
                    if !s.ready && router.is_remote() {
                        router.devices_lost();
                        status.set_remote(false);
                    }
                    if other.is_none() {
                        publish(&kwin, &ready, &status, s).await;
                    }
                }
                _ = scan.tick() => {
                    let sc = tokio::task::spawn_blocking(scan_other_kvm).await.unwrap_or_default();
                    if sc.idle != last_idle {
                        last_idle = sc.idle;
                        status.set_warning(sc.idle.map(|n| format!("{n} is running in the background (not connected)")));
                        if let Some(n) = sc.idle {
                            info!(program = n, "software KVM: another mouse-sharing client process is present but not connected; staying active");
                        }
                    }
                    if sc.active != other {
                        other = sc.active;
                        match sc.active {
                            Some(n) => {
                                info!(program = n, "software KVM: paused, another mouse-sharing program is connected");
                                // Release anything held, then withdraw.
                                if router.is_remote() {
                                    session.send(EisCmd::Leave);
                                    router.devices_lost();
                                    status.set_remote(false);
                                }
                                ready.send_replace(KvmReadyState::default());
                                status.set_ready(false);
                                status.set_paused(vec!["other_kvm".into()], Some(n.into()));
                                status.clip().paused.store(true, Ordering::Relaxed);
                            }
                            None => {
                                info!("software KVM: no other mouse-sharing program is connected; active again");
                                status.set_paused(Vec::new(), None);
                                status.clip().paused.store(false, Ordering::Relaxed);
                                publish(&kwin, &ready, &status, last).await;
                            }
                        }
                    }
                }
                m = inbound.recv() => {
                    let Some(m) = m else { break };
                    for c in router.on_inbound(m) {
                        session.send(c);
                    }
                    status.set_remote(router.is_remote());
                }
                _ = &mut stop => {
                    session.close().await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    break 'reconnect;
                }
            }
        }
        ready.send_replace(KvmReadyState::default());
        status.set_ready(false);
        status.set_remote(false);
        if !should_reconnect {
            break;
        }
        warn!("software KVM: portal/libei session closed, reconnecting in 2 s...");
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            _ = &mut stop => break,
        }
    }
    info!("software KVM: input session closed");
}

/// Announce the devices' state: desktop size comes from KWin when running, else `libei` regions,
/// else Xwayland RandR, else a safe 1920x1080 fallback for relative-only portals.
async fn publish(
    kwin: &KwinBridge,
    ready: &watch::Sender<KvmReadyState>,
    status: &KvmStatus,
    s: EisState,
) {
    let mut out = KvmReadyState::default();
    if s.ready {
        let mut dims = (0u32, 0u32);
        if kwin.has_kwin().await
            && let Ok(o) = kwin.outputs().await
        {
            dims = eis::desktop_size(&o);
        }
        if dims.0 == 0 || dims.1 == 0 {
            if s.width > 0 && s.height > 0 {
                dims = (s.width, s.height);
            } else if let Ok(xo) = tokio::task::spawn_blocking(crate::kvm_x11::outputs)
                .await
                .unwrap_or(Err(anyhow::anyhow!("join")))
            {
                dims = eis::desktop_size(&xo);
            }
        }
        if (dims.0 == 0 || dims.1 == 0) && !s.absolute {
            dims = (1920, 1080);
        }
        if dims.0 > 0 && dims.1 > 0 {
            out = KvmReadyState {
                width: dims.0,
                height: dims.1,
                absolute: s.absolute,
            };
        } else {
            warn!("software KVM: could not determine Wayland desktop size; not announcing");
        }
    }
    if out.width > 0 {
        info!(
            width = out.width,
            height = out.height,
            absolute = out.absolute,
            "software KVM: this desktop can take the peer's mouse and keyboard"
        );
    }
    status.set_ready(out.width > 0);
    ready.send_replace(out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use wb_proto::Button;

    fn ev(conn: usize, ev: KvmEvent) -> Inbound {
        Inbound::Event { conn, ev }
    }

    #[test]
    fn translation_of_every_event() {
        assert_eq!(
            translate(KvmEvent::Enter { x: 5, y: 6 }),
            Some(EisCmd::Enter { x: 5, y: 6 })
        );
        assert_eq!(translate(KvmEvent::Leave), Some(EisCmd::Leave));
        assert_eq!(
            translate(KvmEvent::Motion {
                dx: 1,
                dy: -2,
                x: 3,
                y: 4
            }),
            Some(EisCmd::Motion {
                dx: 1,
                dy: -2,
                x: 3,
                y: 4
            })
        );
        assert_eq!(
            translate(KvmEvent::Button {
                button: Button::Right,
                pressed: true
            }),
            Some(EisCmd::Button {
                code: 0x111,
                pressed: true
            })
        );
        // Windows wheel up (+120) is libei scroll up (negative y).
        assert_eq!(
            translate(KvmEvent::Wheel {
                dx_v120: 120,
                dy_v120: 120
            }),
            Some(EisCmd::Scroll {
                dx_v120: 120,
                dy_v120: -120
            })
        );
        assert_eq!(
            translate(KvmEvent::Key {
                hid_usage: 0x04,
                pressed: true
            }),
            Some(EisCmd::Key {
                code: 30,
                pressed: true
            })
        );
        assert_eq!(
            translate(KvmEvent::Key {
                hid_usage: 0x1234,
                pressed: true
            }),
            None
        );
    }

    #[test]
    fn only_the_entered_connection_injects() {
        let mut r = Router::default();
        let motion = KvmEvent::Motion {
            dx: 1,
            dy: 1,
            x: 1,
            y: 1,
        };
        assert!(r.on_inbound(ev(1, motion)).is_empty(), "not entered yet");
        assert_eq!(
            r.on_inbound(ev(1, KvmEvent::Enter { x: 10, y: 20 })),
            vec![EisCmd::Enter { x: 10, y: 20 }]
        );
        assert!(r.is_remote());
        assert_eq!(r.on_inbound(ev(1, motion)).len(), 1);
        assert!(r.on_inbound(ev(2, motion)).is_empty(), "another connection");
        assert!(r.on_inbound(ev(2, KvmEvent::Leave)).is_empty());
        assert!(r.is_remote(), "a stranger's Leave does not release");
        assert_eq!(r.on_inbound(ev(1, KvmEvent::Leave)), vec![EisCmd::Leave]);
        assert!(!r.is_remote());
        assert!(r.on_inbound(ev(1, motion)).is_empty());
    }

    #[test]
    fn a_closing_connection_releases_what_it_holds() {
        let mut r = Router::default();
        r.on_inbound(ev(1, KvmEvent::Enter { x: 0, y: 0 }));
        assert!(r.on_inbound(Inbound::ConnClosed { conn: 2 }).is_empty());
        assert!(r.is_remote());
        assert_eq!(
            r.on_inbound(Inbound::ConnClosed { conn: 1 }),
            vec![EisCmd::Leave]
        );
        assert!(!r.is_remote());
        // Closing again is harmless.
        assert!(r.on_inbound(Inbound::ConnClosed { conn: 1 }).is_empty());
    }

    #[test]
    fn a_new_enter_takes_over_after_releasing_the_old_owner() {
        let mut r = Router::default();
        r.on_inbound(ev(1, KvmEvent::Enter { x: 0, y: 0 }));
        assert_eq!(
            r.on_inbound(ev(2, KvmEvent::Enter { x: 7, y: 8 })),
            vec![EisCmd::Leave, EisCmd::Enter { x: 7, y: 8 }]
        );
        assert!(r.on_inbound(Inbound::ConnClosed { conn: 1 }).is_empty());
        assert!(r.is_remote());
    }

    #[test]
    fn losing_the_devices_forgets_the_owner() {
        let mut r = Router::default();
        r.on_inbound(ev(1, KvmEvent::Enter { x: 0, y: 0 }));
        r.devices_lost();
        assert!(!r.is_remote());
    }
}

//! `windowbridge agent` on Linux (M4 part C): the **viewer** role on KDE Plasma / KWin Wayland.
//!
//! * Single instance: owning the D-Bus name `io.windowbridge.Agent` (KWin bridge) is the lock;
//!   only then are the Unix control and stats sockets (re)bound.
//! * QUIC listener (`--listen`, e.g. `0.0.0.0:49200`): the Windows agent dials out to us (ufw on
//!   linux-ai allows UDP 49200 from PC-Tim only). Every accepted connection is one viewer session
//!   ([`viewer::run_session`]: Hello, `WindowSpawn`, frames, `FrameAck`, heartbeats, clock offset,
//!   1.5 s loss deadline) with its own PiP; the origin redials after a lease ended.
//! * PiP: winit/Wayland window with app id `io.windowbridge.pip.lease_<id>` (one per lease, M7:
//!   the KWin selector and the return shortcut identify a PiP by it, never by its title), title
//!   `<title> — from PC-Tim`,
//!   created with the GPU context pre-created at start. Wayland clients cannot position
//!   themselves, so before the window exists a deferred KWin script is started that places it
//!   (`01 §7`: fit in 40 % of the work-area height, aspect kept, never upscaled, against the edge
//!   facing the origin, at `y_ratio`, clamped to the work area), sets keepAbove and — if KWin made
//!   it active — hands focus back to the window that was active right before (recorded with
//!   `active_window()` before the PiP was created; nothing else is ever activated, and never a
//!   PiP that has closed in the meantime). M7: several PiPs at once (one session = one connection =
//!   one lease each); a new PiP that would overlap another cascades by one title-bar height.
//! * Control socket (`return [--all|--lease]` = the HUD Return button, `status`, `shutdown`) and
//!   the stats socket (`windowbridge stats --json --role viewer`: the newest lease's stats plus
//!   `lease_stats`, one entry per live lease).
//! * Hotkeys: a persistent KWin script (`windowbridge-shortcuts`, loaded at start, unloaded on
//!   clean exit) registers, per peer side of `[layout]`, the RETURN shortcut `<MODS>+<arrow toward
//!   the peer>` (default `Meta+Shift+Alt`; `WindowBridgeReturnRight`) and the PULL shortcut on the
//!   opposite arrow (`WindowBridgeTeleportLeft`), and reports presses to us over D-Bus
//!   (`Report("hotkey", ..)`). Barrier sends keys to whichever screen has the pointer, so the
//!   arrows must work on both machines: a return press returns the lease whose PiP is the active
//!   window, else the newest lease; a pull press sends `Control::TeleportRequest` to the origin
//!   peer on that side through its idle session (else its newest; the origin applies its
//!   `--max-leases` cap) and its Windows agent teleports its foreground window here.
//! * SIGTERM / SIGINT / SIGHUP: every lease ends with `LeaseEnd { ViewerClosed }` (the origin
//!   restores the window), then exit. SIGKILL needs nothing here: the origin's heartbeat
//!   deadline restores the window, and our PiP dies with the process.

use crate::common::{
    Layout, PeerSide, device_name, emit, find_testbed, load_identity, load_trust, now_us,
    parse_layout, read_testbed_table,
};
use crate::control::{self, Incoming, Request, ViewerRequest};
use crate::stats::{self, AppStats};
use crate::viewer::{
    self, App, Cmd, DebugCmd, PipHost, SessionEnd, SessionOptions, Shared, SpawnInfo, UserEvent,
};
use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use wb_linux::{KwinBridge, OutputInfo, Rect, Shortcut, WindowRef, WindowSelector, key_sequence};
use wb_proto::{Edge, EndReason};
use wb_render::{
    BAR_LOGICAL_PX, Gpu, MonitorRect, Pip, PipConfig, Placement, cascade, pip_app_id, pip_title,
    placement_in_work_area,
};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::WindowId;

pub struct LinuxAgentArgs {
    /// `None`: testbed mode `127.0.0.1:49200`, desk mode `0.0.0.0:<quic_port>`.
    pub listen: Option<SocketAddr>,
    pub testbed: Option<PathBuf>,
    /// Desk mode (`--config-dir`).
    pub config_dir: Option<PathBuf>,
    /// Debug/test: write one latency CSV per lease here (`latency-<lease>.csv`, same columns as
    /// `viewer --latency-log`).
    pub latency_dir: Option<PathBuf>,
    /// Do not register the return hotkey in KWin.
    pub no_hotkey: bool,
    /// Modifiers of the return hotkey `<MODS>+Left/Right` (`win`/`super`/`meta` = Meta).
    pub hotkey: String,
    /// M7: advertise no video decoder (`--no-video`): every lease stays on tiles.
    pub no_video: bool,
    /// Software KVM (`--kvm`): accept the Windows machine's mouse and keyboard through the
    /// RemoteDesktop portal + libei ([`crate::kvm_linux`]).
    pub kvm: bool,
    /// `--no-clipboard`: do not share the clipboard text (with `--kvm`).
    pub no_clipboard: bool,
    /// Phase 6: optional executable allow-list for outbound Linux teleports (`--teleport-allow`).
    pub teleport_allow: Vec<String>,
    /// Phase 6: send `VerifyHashes` after lossless batches on outbound Linux teleports (`--verify`).
    pub verify: bool,
    /// v1.5: encrypted bidirectional audio bridge over QUIC datagrams.
    pub audio: bool,
}

/// The KWin identity guard of one lease's PiP: our pid, the lease's own app id
/// ([`pip_app_id`] = [`wb_render::PIP_APP_ID`] + lease; unique, so two PiPs with the same caption never
/// collide) and its caption.
fn pip_selector(pid: u32, lease_id: u64, caption: String) -> WindowSelector {
    WindowSelector::new(pid, pip_app_id(lease_id), caption)
}

/// One lease's viewer-side counters (every session has its own `AppStats`), with the M7 video
/// counters (`decode_ms_*`, `video_frames_shown`, `keyframe_requests`, `decoder_backend`,
/// `showing`).
fn lease_summary(s: &AppStats) -> Value {
    let ld = |a: &AtomicU64| a.load(Relaxed);
    let (tx, rx) = lock(&s.conn).as_ref().map_or((0, 0), |c| {
        let st = c.stats();
        (st.udp_tx.bytes, st.udp_rx.bytes)
    });
    let m = s.m.snapshot();
    let mut v = json!({
        "lease_id": format!("{:016x}", ld(&s.lease_id)),
        "lease_active": s.lease_active.load(Relaxed),
        "batches_received": ld(&s.m.batches_received),
        "tiles_received": ld(&s.m.tiles_received),
        "frames_presented": ld(&s.m.frames_presented),
        "payload_bytes_rx": ld(&s.payload_bytes_rx),
        "fps": ld(&s.fps),
        "first_present_us": ld(&s.first_present_us),
        "acks_sent": ld(&s.acks_sent),
        "decode_errors": ld(&s.decode_errors),
        "verify_ok": ld(&s.m.verify_ok),
        "verify_mismatch": ld(&s.m.verify_mismatch),
        "socket_bytes_tx": tx,
        "socket_bytes_rx": rx,
        "latency_us_p50": m["latency_us_p50"].clone(),
        "latency_us_p95": m["latency_us_p95"].clone(),
        "latency_samples": ld(&s.latency_samples),
    });
    if let Some(o) = v.as_object_mut() {
        s.video_rx.put_json(o);
    }
    v
}

/// How long the deferred placement script waits for the PiP to appear in KWin.
const PLACE_TIMEOUT: Duration = Duration::from_secs(3);
/// KWin calls on the winit thread (before the PiP exists) give up after this long.
const KWIN_SYNC_TIMEOUT: Duration = Duration::from_millis(300);
/// After the placement, re-check focus at these delays (KWin may activate a new window after it
/// was added); hand focus back to the recorded window if the PiP holds it.
const FOCUS_RECHECK: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(250),
    Duration::from_millis(500),
];
/// Shutdown: wait this long for the `LeaseEnd`s to go out before exiting anyway.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(1500);
/// Ended sessions kept for `status`.
const HISTORY: usize = 16;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Events for the winit thread.
enum AgentEv {
    /// A session was accepted: create its (window-less) `App`.
    Open {
        slot: u64,
        sh: Arc<Shared>,
        cmd_tx: mpsc::UnboundedSender<Cmd>,
    },
    /// An event of one session's viewer core.
    Session { slot: u64, ev: UserEvent },
    /// End every lease (`LeaseEnd { ViewerClosed }`) and exit.
    Shutdown(String),
}

/// One session as seen by `status` and the control socket.
struct SessionRec {
    slot: u64,
    peer_addr: String,
    stats: Arc<AppStats>,
    cmd_tx: mpsc::UnboundedSender<Cmd>,
    accepted_us: u64,
    lease_id: Option<u64>,
    edge: Edge,
    title: Option<String>,
    origin: Option<String>,
    process: Option<String>,
    spawn_us: u64,
    state: &'static str,
    end_reason: Option<String>,
    ended_us: u64,
    hud: Option<tokio::task::AbortHandle>,
}

impl SessionRec {
    fn json(&self) -> Value {
        let s = &self.stats;
        json!({
            "slot": self.slot,
            "peer_addr": self.peer_addr,
            "state": self.state,
            "lease_id": self.lease_id.map(|l| format!("{l:016x}")),
            "title": self.title,
            "origin": self.origin,
            "process": self.process,
            "accepted_us": self.accepted_us,
            "spawn_us": self.spawn_us,
            "first_present_us": s.first_present_us.load(Relaxed),
            "disconnected_us": s.disconnected_us.load(Relaxed),
            "pip_closed_us": s.pip_closed_us.load(Relaxed),
            "ended_us": self.ended_us,
            "end_reason": self.end_reason,
            "badge": lock(&s.badge).clone(),
            "pip": lock(&s.extra).get("pip").cloned(),
            // Title bar / picture / Return button geometry in window px (`[x, y, w, h]`).
            "pip_chrome": lock(&s.extra).get("pip_chrome").cloned(),
            "app_id": self.lease_id.map(pip_app_id),
            "stats": lease_summary(s),
        })
    }
}

#[derive(Default)]
struct Registry {
    live: BTreeMap<u64, SessionRec>,
    history: VecDeque<Value>,
    /// The session whose stats `windowbridge stats --role viewer` serves (newest lease).
    current: Option<Arc<AppStats>>,
    next_slot: u64,
    /// The KWin shortcuts registered at start (for `status`).
    hotkeys: Value,
    /// The last hotkey press and what it did (same shape as the Windows agent's `last_hotkey`).
    last_hotkey: Option<Value>,
}

impl Registry {
    fn on_event(&mut self, slot: u64, ev: &UserEvent) {
        let Some(r) = self.live.get_mut(&slot) else {
            return;
        };
        match ev {
            UserEvent::Spawn(s) => {
                r.lease_id = Some(s.lease_id);
                r.edge = s.edge;
                r.title = Some(s.title.clone());
                r.origin = Some(s.origin_name.clone());
                r.process = Some(s.process_name.clone());
                r.spawn_us = now_us();
                r.state = "lease";
                self.current = Some(r.stats.clone());
            }
            UserEvent::Disconnected { reason } => {
                r.state = "disconnected";
                r.end_reason = Some(reason.clone());
            }
            UserEvent::End { reason, .. } => {
                if r.state != "disconnected" {
                    r.state = "ended";
                    r.end_reason = Some(reason.clone());
                }
            }
            UserEvent::Frame
            | UserEvent::Hud(_)
            | UserEvent::Geometry { .. }
            | UserEvent::ViewOnly(_)
            | UserEvent::Debug(_) => {}
        }
    }

    /// The App of `slot` is gone (PiP closed): move it to the history.
    fn finish(&mut self, slot: u64) {
        if let Some(mut r) = self.live.remove(&slot) {
            if let Some(h) = r.hud.take() {
                h.abort();
            }
            r.ended_us = now_us();
            if r.lease_id.is_some() {
                self.history.push_back(r.json());
                while self.history.len() > HISTORY {
                    self.history.pop_front();
                }
            }
        }
    }
}

/// What the PiP hooks need (shared by every session's [`LinuxHost`]).
struct HostCtx {
    latency_dir: Option<PathBuf>,
    kwin: Arc<KwinBridge>,
    has_kwin: bool,
    rt: tokio::runtime::Handle,
    gpu: Mutex<Option<Arc<Gpu>>>,
    pid: u32,
    outputs: Mutex<Vec<OutputInfo>>,
    /// Live PiP windows by lease (M7): cascade targets for a new PiP, and the windows focus may be
    /// handed back to.
    pips: Mutex<BTreeMap<u64, PipRec>>,
}

/// Fallback output probe for non-KDE Wayland compositors (`GNOME`, `Sway`, `Hyprland`, `COSMIC`,
/// `labwc`): tries Xwayland RandR first, then `/sys/class/drm/card*-*/modes`.
fn fallback_wayland_outputs() -> Vec<OutputInfo> {
    if let Ok(outs) = crate::kvm_x11::outputs()
        && !outs.is_empty()
    {
        return outs;
    }
    let mut outs = Vec::new();
    let Ok(rd) = std::fs::read_dir("/sys/class/drm") else {
        return outs;
    };
    let mut x_off = 0i32;
    for entry in rd.flatten() {
        let path = entry.path();
        let status = std::fs::read_to_string(path.join("status")).unwrap_or_default();
        if status.trim() != "connected" {
            continue;
        }
        let modes = std::fs::read_to_string(path.join("modes")).unwrap_or_default();
        let Some(first) = modes.lines().next() else {
            continue;
        };
        let Some((ws, hs)) = first.trim().split_once('x') else {
            continue;
        };
        let (Ok(w), Ok(h)) = (ws.parse::<i32>(), hs.parse::<i32>()) else {
            continue;
        };
        if w <= 0 || h <= 0 {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let g = Rect::new(x_off, 0, w, h);
        outs.push(OutputInfo {
            name,
            geometry: g,
            work_area: g,
            scale: 1.0,
        });
        x_off = x_off.saturating_add(w);
    }
    outs
}

/// A live PiP window.
struct PipRec {
    sel: WindowSelector,
    /// KWin `internalId` (Wayland) or `"0x<xid>"` (X11) once placed.
    uuid: Option<String>,
    /// X11 window ID when running on the X11 backend.
    xid: Option<u32>,
}

/// Deferred X11 placement facts gathered in `prepare` and applied in `created` once the XID exists.
struct PendingX11Place {
    rect: Rect,
    prev: Option<WindowRef>,
    prev_is_pip: bool,
}

/// Is `uuid` one of our PiPs that is still open?
fn pip_live(ctx: &HostCtx, uuid: &str) -> bool {
    lock(&ctx.pips)
        .values()
        .any(|r| r.uuid.as_deref() == Some(uuid))
}

fn mon(r: &Rect) -> MonitorRect {
    MonitorRect {
        x: r.x,
        y: r.y,
        w: r.width.max(1) as u32,
        h: r.height.max(1) as u32,
    }
}

/// The output whose edge faces the origin: rightmost for `Right` (PC-Tim is right of linux-ai),
/// leftmost for `Left`.
fn pick_output(outs: &[OutputInfo], edge: Edge) -> Option<&OutputInfo> {
    match edge {
        Edge::Left => outs.iter().min_by_key(|o| o.work_area.x),
        _ => outs
            .iter()
            .max_by_key(|o| o.work_area.x + o.work_area.width),
    }
}

/// PiP hooks of one session: KWin (Wayland) or EWMH/RandR (X11) placement + focus hand-back.
struct LinuxHost {
    ctx: Arc<HostCtx>,
    stats: Arc<AppStats>,
    /// Identity guard of this PiP's KWin window and the edge it docks to (for `pip-size`).
    placed: Option<(WindowSelector, Edge)>,
    /// X11 window ID and dock edge (for `pip-size` on X11).
    x11_placed: Option<(u32, Edge)>,
    pending_x11: Option<PendingX11Place>,
    /// The lease this host's PiP shows (registered in `ctx.pips` until the host is dropped).
    lease: Option<u64>,
}

impl Drop for LinuxHost {
    fn drop(&mut self) {
        if let Some(l) = self.lease {
            let mut pips = lock(&self.ctx.pips);
            pips.remove(&l);
            if pips.is_empty() && std::env::var_os("WB_GPU_WARMUP").is_none_or(|v| v != "1") {
                *lock(&self.ctx.gpu) = None;
            }
        }
    }
}

impl LinuxHost {
    fn kwin_sync<T>(
        &self,
        what: &str,
        f: impl std::future::Future<Output = Result<T>>,
    ) -> Option<T> {
        match self
            .ctx
            .rt
            .block_on(async { tokio::time::timeout(KWIN_SYNC_TIMEOUT, f).await })
        {
            Ok(Ok(v)) => Some(v),
            Ok(Err(e)) => {
                warn!("KWin {what}: {e:#}");
                None
            }
            Err(_) => {
                warn!("KWin {what}: no answer within {KWIN_SYNC_TIMEOUT:?}");
                None
            }
        }
    }
}

impl PipHost for LinuxHost {
    fn gpu(&self) -> Option<Arc<Gpu>> {
        let mut g = lock(&self.ctx.gpu);
        if g.is_none()
            && let Ok(new_g) = Gpu::new()
        {
            info!(adapter = %new_g.adapter_name(), "lazy GPU context ready");
            *g = Some(Arc::new(new_g));
        }
        g.clone()
    }

    fn prepare(&mut self, s: &SpawnInfo, cfg: &mut PipConfig) {
        let t0 = Instant::now();
        let is_x11 = crate::kvm_x11::backend() == crate::kvm_x11::Backend::X11;
        // M7: an app id of its own per lease, so the selector matches this PiP and no other.
        cfg.app_id = Some(pip_app_id(s.lease_id));
        let sel = pip_selector(
            self.ctx.pid,
            s.lease_id,
            pip_title(&s.title, &s.origin_name),
        );
        let (others, other_xids): (Vec<WindowSelector>, Vec<u32>) = {
            let mut pips = lock(&self.ctx.pips);
            let o = pips.values().map(|r| r.sel.clone()).collect();
            let ox = pips.values().filter_map(|r| r.xid).collect();
            pips.insert(
                s.lease_id,
                PipRec {
                    sel: sel.clone(),
                    uuid: None,
                    xid: None,
                },
            );
            (o, ox)
        };
        self.lease = Some(s.lease_id);
        // 1. The window that is active right now, BEFORE our PiP exists: the only window we
        //    may ever hand focus back to (if it is another PiP, only while that PiP is open).
        let kwin = self.ctx.kwin.clone();
        let has_kwin = self.ctx.has_kwin;
        let prev: Option<WindowRef> = if is_x11 {
            crate::kvm_x11::active_window().ok().flatten()
        } else if has_kwin {
            self.kwin_sync("active_window", kwin.active_window())
                .flatten()
        } else {
            None
        };
        let prev_is_pip = prev.as_ref().is_some_and(|w| w.pid == self.ctx.pid);
        // 2. Placement against the current work area (fallback: the last known outputs).
        let fresh_outs = if is_x11 {
            crate::kvm_x11::outputs().ok()
        } else if has_kwin {
            self.kwin_sync("outputs", kwin.outputs())
        } else {
            let fo = fallback_wayland_outputs();
            (!fo.is_empty()).then_some(fo)
        };
        let outs = match fresh_outs {
            Some(o) if !o.is_empty() => {
                *lock(&self.ctx.outputs) = o.clone();
                o
            }
            _ => lock(&self.ctx.outputs).clone(),
        };
        let Some(out) = pick_output(&outs, s.edge).cloned() else {
            warn!("no desktop output known: the PiP stays where the window manager puts it");
            return;
        };
        let p = placement_in_work_area(
            mon(&out.geometry),
            mon(&out.work_area),
            (s.width, s.height),
            s.y_ratio,
            s.edge,
            BAR_LOGICAL_PX as u32,
        );
        // 3. M7: a PiP that would overlap another one cascades by one title-bar height.
        let others_n = if is_x11 {
            other_xids.len()
        } else {
            others.len()
        };
        let target = p;
        let p = if others_n == 0 {
            p
        } else if is_x11 {
            let rects: Vec<Placement> = other_xids
                .iter()
                .filter_map(|&id| crate::kvm_x11::window_state(id).ok())
                .map(|w| Placement {
                    x: w.geometry.x,
                    y: w.geometry.y,
                    w: w.geometry.width.max(1) as u32,
                    h: w.geometry.height.max(1) as u32,
                })
                .collect();
            cascade(p, &rects, BAR_LOGICAL_PX as u32, mon(&out.work_area))
        } else if has_kwin {
            let rects: Vec<Placement> = self
                .kwin_sync("geometries", kwin.geometries(&others))
                .unwrap_or_default()
                .into_iter()
                .flatten()
                .map(|r| Placement {
                    x: r.x,
                    y: r.y,
                    w: r.width.max(1) as u32,
                    h: r.height.max(1) as u32,
                })
                .collect();
            cascade(p, &rects, BAR_LOGICAL_PX as u32, mon(&out.work_area))
        } else {
            p
        };
        let cascaded = p != target;
        let rect = Rect::new(p.x, p.y, p.w as i32, p.h as i32);
        let prep_ms = t0.elapsed().as_secs_f64() * 1e3;
        info!(
            ?rect,
            lease_id = format_args!("{:016x}", s.lease_id),
            cascaded,
            other_pips = others_n,
            output = %out.name,
            y_ratio = s.y_ratio,
            // App class only: the caption of an unrelated user window must not reach the journal.
            prev = ?prev.as_ref().map(|w| &w.resource_class),
            prep_ms = format_args!("{prep_ms:.1}"),
            "placing PiP"
        );
        self.stats.set_extra(
            "placement_target",
            json!({
                "rect": rect, "output": out.name, "output_geometry": out.geometry,
                "work_area": out.work_area, "scale": out.scale, "y_ratio": s.y_ratio,
                "edge": format!("{:?}", s.edge), "prev_active": prev, "prepare_ms": prep_ms,
                "src": [s.width, s.height], "cascaded": cascaded, "other_pips": others_n,
                "target": Rect::new(target.x, target.y, target.w as i32, target.h as i32),
            }),
        );
        if is_x11 {
            cfg.physical_rect = Some((p.x, p.y, p.w, p.h));
            self.pending_x11 = Some(PendingX11Place {
                rect,
                prev,
                prev_is_pip,
            });
            return;
        }
        cfg.size = Some((p.w, p.h));
        if !has_kwin {
            // Non-KDE Wayland (GNOME, Sway, Hyprland, COSMIC): Wayland clients cannot position
            // top-level windows directly without a compositor plugin; size is applied and the
            // picture works as an ordinary movable window.
            self.stats.set_extra(
                "pip",
                json!({
                    "mode": "ordinary_window",
                    "geometry": rect,
                    "placed_us": now_us(),
                }),
            );
            return;
        }
        self.placed = Some((sel.clone(), s.edge));
        // 4. Start the deferred placement now; it places the window when KWin adds it.
        let (stats, prev_uuid) = (self.stats.clone(), prev.map(|w| w.uuid));
        let (ctx, lease) = (self.ctx.clone(), s.lease_id);
        self.ctx.rt.spawn(async move {
            let t = Instant::now();
            let placed = kwin
                .place_when_mapped(&sel, rect, true, prev_uuid.as_deref(), PLACE_TIMEOUT)
                .await;
            let placed = match placed {
                Ok(p) => p,
                Err(e) => {
                    error!("PiP placement failed: {e:#}");
                    stats.set_extra("pip", json!({"error": format!("{e:#}")}));
                    return;
                }
            };
            if let Some(r) = lock(&ctx.pips).get_mut(&lease) {
                r.uuid = Some(placed.uuid.clone());
            }
            let at = now_us();
            info!(
                uuid = %placed.uuid,
                geometry = ?placed.geometry,
                keep_above = placed.keep_above,
                stole_focus = placed.stole_focus,
                handed_back = placed.handed_back,
                after_ms = format_args!("{:.1}", t.elapsed().as_secs_f64() * 1e3),
                "PiP placed"
            );
            emit(
                json!({"event": "pip_placed", "at_us": at, "geometry": placed.geometry,
                        "stole_focus": placed.stole_focus, "handed_back": placed.handed_back}),
            );
            let mut pip = json!({
                "uuid": placed.uuid, "geometry": placed.geometry, "keep_above": placed.keep_above,
                "stole_focus": placed.stole_focus, "handed_back": placed.handed_back,
                "active_after": placed.active_after, "placed_us": at,
                "place_ms": t.elapsed().as_secs_f64() * 1e3,
            });
            stats.set_extra("pip", pip.clone());
            // 5. KWin may activate the PiP after it was added: re-check a few times and hand
            //    focus back to the recorded window (and only that one; never a closed PiP).
            let mut late = Vec::new();
            let t_placed = Instant::now();
            for d in FOCUS_RECHECK {
                tokio::time::sleep_until((t_placed + d).into()).await;
                let active = match kwin.active_window().await {
                    Ok(a) => a,
                    Err(e) => {
                        warn!("focus re-check: {e:#}");
                        continue;
                    }
                };
                let ours = active.as_ref().is_some_and(|a| a.uuid == placed.uuid);
                let mut handed = false;
                if ours
                    && let Some(prev) = prev_uuid.as_deref()
                    && prev_is_pip
                    && !pip_live(&ctx, prev)
                {
                    info!("PiP took focus; the window active before was a PiP that has closed: not handed back");
                } else if ours && let Some(prev) = prev_uuid.as_deref() {
                    match kwin.activate(prev).await {
                        Ok(w) => {
                            handed = true;
                            info!(to = %w.resource_class, "PiP took focus: handed it back");
                        }
                        Err(e) => warn!("hand focus back: {e:#}"),
                    }
                }
                late.push(json!({"after_ms": d.as_millis() as u64, "pip_active": ours,
                                 "handed_back": handed}));
            }
            pip["focus_rechecks"] = Value::Array(late);
            stats.set_extra("pip", pip);
        });
    }

    /// Debug `pip-size` / `pip-resize`: resize the whole window through KWin or X11 EWMH, keeping
    /// the PiP's right edge (or left for an `Edge::Left` dock) and vertical centre, clamped into
    /// the work area.
    fn resize(&mut self, pip: &Pip, w: u32, h: u32) -> bool {
        if let Some((xid, edge)) = self.x11_placed {
            let (pw, ph) = (w.max(1) as i32, h.max(1) as i32);
            let work = pick_output(&lock(&self.ctx.outputs), edge).map(|o| o.work_area);
            self.ctx.rt.spawn(async move {
                let res = tokio::task::spawn_blocking(move || {
                    let cur = crate::kvm_x11::window_state(xid)?.geometry;
                    let mut x = match edge {
                        Edge::Left => cur.x,
                        _ => cur.x + cur.width - pw,
                    };
                    let mut y = cur.y + (cur.height - ph) / 2;
                    if let Some(wk) = work {
                        x = x.clamp(wk.x, (wk.x + wk.width - pw).max(wk.x));
                        y = y.clamp(wk.y, (wk.y + wk.height - ph).max(wk.y));
                    }
                    crate::kvm_x11::place(xid, Rect::new(x, y, pw, ph), true)
                })
                .await;
                if let Ok(Err(e)) = res {
                    warn!("pip-size: X11 place: {e:#}");
                }
            });
            return true;
        }
        let Some((sel, edge)) = self.placed.clone() else {
            return false;
        };
        let sf = pip.scale_factor().max(0.1);
        let (lw, lh) = (
            (f64::from(w) / sf).round() as i32,
            (f64::from(h) / sf).round() as i32,
        );
        let kwin = self.ctx.kwin.clone();
        let work = pick_output(&lock(&self.ctx.outputs), edge).map(|o| o.work_area);
        self.ctx.rt.spawn(async move {
            let cur = match kwin.window_state(&sel).await {
                Ok(c) => c.geometry,
                Err(e) => {
                    warn!("pip-size: KWin window_state: {e:#}");
                    return;
                }
            };
            let mut x = match edge {
                Edge::Left => cur.x,
                _ => cur.x + cur.width - lw,
            };
            let mut y = cur.y + (cur.height - lh) / 2;
            if let Some(wk) = work {
                x = x.clamp(wk.x, (wk.x + wk.width - lw).max(wk.x));
                y = y.clamp(wk.y, (wk.y + wk.height - lh).max(wk.y));
            }
            if let Err(e) = kwin.place(&sel, Rect::new(x, y, lw, lh), true).await {
                warn!("pip-size: KWin place: {e:#}");
            }
        });
        true
    }

    fn created(&mut self, s: &SpawnInfo, pip: &Pip) {
        self.stats.set_extra(
            "pip_created",
            json!({"at_us": now_us(), "title": pip.title()}),
        );
        if let Some(xid) = pip.x11_window() {
            let uuid = crate::kvm_x11::format_x11_uuid(xid);
            if let Some(r) = lock(&self.ctx.pips).get_mut(&s.lease_id) {
                r.xid = Some(xid);
                r.uuid = Some(uuid.clone());
            }
            self.x11_placed = Some((xid, s.edge));
            self.stats.set_extra("x11_xid", json!(xid));
            let Some(pend) = self.pending_x11.take() else {
                return;
            };
            let stats = self.stats.clone();
            let ctx = self.ctx.clone();
            self.ctx.rt.spawn(async move {
                let t = Instant::now();
                let prev_uuid = pend.prev.as_ref().map(|w| w.uuid.clone());
                let prev_is_pip = pend.prev_is_pip;
                let rect = pend.rect;
                let prev_for_place = pend.prev;
                let placed = tokio::task::spawn_blocking(move || {
                    crate::kvm_x11::place_when_mapped(
                        xid,
                        rect,
                        true,
                        prev_for_place,
                        PLACE_TIMEOUT,
                    )
                })
                .await;
                let placed = match placed {
                    Ok(Ok(p)) => p,
                    Ok(Err(e)) => {
                        error!("PiP placement failed (X11): {e:#}");
                        stats.set_extra("pip", json!({"error": format!("{e:#}")}));
                        return;
                    }
                    Err(e) => {
                        error!("PiP placement task panicked (X11): {e}");
                        return;
                    }
                };
                let at = now_us();
                info!(
                    uuid = %placed.uuid,
                    geometry = ?placed.geometry,
                    keep_above = placed.keep_above,
                    stole_focus = placed.stole_focus,
                    handed_back = placed.handed_back,
                    after_ms = format_args!("{:.1}", t.elapsed().as_secs_f64() * 1e3),
                    "PiP placed (X11)"
                );
                emit(
                    json!({"event": "pip_placed", "at_us": at, "geometry": placed.geometry,
                            "stole_focus": placed.stole_focus, "handed_back": placed.handed_back}),
                );
                let mut pip_json = json!({
                    "uuid": placed.uuid, "geometry": placed.geometry, "keep_above": placed.keep_above,
                    "stole_focus": placed.stole_focus, "handed_back": placed.handed_back,
                    "active_after": placed.active_after, "placed_us": at,
                    "place_ms": t.elapsed().as_secs_f64() * 1e3,
                });
                stats.set_extra("pip", pip_json.clone());
                let mut late = Vec::new();
                let t_placed = Instant::now();
                for d in FOCUS_RECHECK {
                    tokio::time::sleep_until((t_placed + d).into()).await;
                    let active =
                        match tokio::task::spawn_blocking(crate::kvm_x11::active_window).await {
                            Ok(Ok(a)) => a,
                            Ok(Err(e)) => {
                                warn!("focus re-check (X11): {e:#}");
                                continue;
                            }
                            Err(_) => continue,
                        };
                    let ours = active.as_ref().is_some_and(|a| a.uuid == uuid);
                    let mut handed = false;
                    if ours
                        && let Some(prev) = prev_uuid.as_deref()
                        && prev_is_pip
                        && !pip_live(&ctx, prev)
                    {
                        info!("PiP took focus; the window active before was a PiP that has closed: not handed back");
                    } else if ours
                        && let Some(prev) = prev_uuid.as_deref()
                        && let Some(pxid) = crate::kvm_x11::parse_x11_uuid(prev)
                    {
                        match tokio::task::spawn_blocking(move || {
                            crate::kvm_x11::activate_window(pxid)
                        })
                        .await
                        {
                            Ok(Ok(w)) => {
                                handed = true;
                                info!(to = %w.resource_class, "PiP took focus: handed it back (X11)");
                            }
                            Ok(Err(e)) => warn!("hand focus back (X11): {e:#}"),
                            Err(_) => {}
                        }
                    }
                    late.push(json!({"after_ms": d.as_millis() as u64, "pip_active": ours,
                                     "handed_back": handed}));
                }
                pip_json["focus_rechecks"] = Value::Array(late);
                stats.set_extra("pip", pip_json);
            });
        }
    }
}

/// The winit side: one viewer [`App`] per session.
struct Mux {
    apps: HashMap<u64, App>,
    reg: Arc<Mutex<Registry>>,
    ctx: Arc<HostCtx>,
    shutdown_at: Option<Instant>,
}

impl Mux {
    fn reap(&mut self) {
        let done: Vec<u64> = self
            .apps
            .iter()
            .filter(|(_, a)| a.is_done())
            .map(|(s, _)| *s)
            .collect();
        for slot in done {
            self.apps.remove(&slot);
            lock(&self.reg).finish(slot);
            info!(slot, "session finished");
        }
    }
}

impl ApplicationHandler<AgentEv> for Mux {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AgentEv) {
        match event {
            AgentEv::Open { slot, sh, cmd_tx } => {
                let host = LinuxHost {
                    ctx: self.ctx.clone(),
                    stats: sh.stats.clone(),
                    placed: None,
                    x11_placed: None,
                    pending_x11: None,
                    lease: None,
                };
                let log = self.ctx.latency_dir.as_ref().and_then(|d| {
                    let p = d.join(format!("latency-slot{slot}.csv"));
                    match crate::viewer::latency_writer(&p) {
                        Ok(w) => Some(w),
                        Err(e) => {
                            warn!("latency log {}: {e:#}", p.display());
                            None
                        }
                    }
                });
                let app = App::with_host(sh, cmd_tx, log, Box::new(host), false);
                self.apps.insert(slot, app);
            }
            AgentEv::Session { slot, ev } => {
                if let Some(app) = self.apps.get_mut(&slot) {
                    app.on_user_event(event_loop, ev);
                }
                self.reap();
            }
            AgentEv::Shutdown(why) => {
                info!(%why, sessions = self.apps.len(), "shutting down: ending every lease");
                for app in self.apps.values_mut() {
                    app.close(EndReason::ViewerClosed);
                }
                self.shutdown_at.get_or_insert_with(Instant::now);
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if let Some(app) = self.apps.values_mut().find(|a| a.owns(window_id)) {
            app.on_window_event(event_loop, window_id, event);
        }
        self.reap();
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let mut wake: Option<Instant> = None;
        for app in self.apps.values_mut() {
            if let Some(d) = app.poll(event_loop) {
                wake = Some(wake.map_or(d, |w| w.min(d)));
            }
        }
        self.reap();
        if let Some(t) = self.shutdown_at {
            let all_gone = self.apps.values().all(|a| a.pip_title().is_none());
            if all_gone || t.elapsed() >= SHUTDOWN_GRACE {
                event_loop.exit();
                return;
            }
            let d = t + SHUTDOWN_GRACE;
            wake = Some(wake.map_or(d, |w| w.min(d)));
        }
        event_loop.set_control_flow(match wake {
            Some(d) => ControlFlow::WaitUntil(d),
            None => ControlFlow::Wait,
        });
    }
}

/// Accept sessions forever; each runs [`viewer::run_session`] with its own `Shared`.
async fn accept_loop(
    listener: wb_net::Listener,
    id: Arc<wb_net::Identity>,
    reg: Arc<Mutex<Registry>>,
    proxy: Arc<Mutex<EventLoopProxy<AgentEv>>>,
    video: wb_proto::Capabilities,
    max_video: (u32, u32, u32),
) {
    let opts = SessionOptions {
        video,
        max_video,
        ..SessionOptions::default()
    };
    loop {
        let sess = match listener.accept_any().await {
            Ok(wb_net::Accepted::Session(s)) => s,
            Ok(wb_net::Accepted::Pair(pc)) => {
                match crate::desk::global() {
                    Some(d) => {
                        let d = d.clone();
                        tokio::spawn(async move { d.handle_pair_conn(pc).await });
                    }
                    None => pc.conn.close(wb_net::pair_close::NOT_ACCEPTING.into(), b""),
                }
                continue;
            }
            Err(wb_net::NetError::EndpointClosed) => {
                error!("listener closed");
                return;
            }
            Err(e) => {
                warn!("connection rejected: {e}");
                continue;
            }
        };
        let peer_addr = sess.conn.remote_address().to_string();
        let stats = Arc::new(AppStats::new("viewer"));
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let desk_tx = cmd_tx.clone();
        let slot = {
            let mut r = lock(&reg);
            r.next_slot += 1;
            r.next_slot
        };
        let sh = {
            let (reg, proxy) = (reg.clone(), proxy.clone());
            Shared::with_sink(stats.clone(), move |ev| {
                lock(&reg).on_event(slot, &ev);
                let _ = lock(&proxy).send_event(AgentEv::Session { slot, ev });
            })
        };
        let hud = tokio::spawn(viewer::hud_task(sh.clone())).abort_handle();
        lock(&reg).live.insert(
            slot,
            SessionRec {
                slot,
                peer_addr: peer_addr.clone(),
                stats,
                cmd_tx: cmd_tx.clone(),
                accepted_us: now_us(),
                lease_id: None,
                edge: Edge::Right,
                title: None,
                origin: None,
                process: None,
                spawn_us: 0,
                state: "connected",
                end_reason: None,
                ended_us: 0,
                hud: Some(hud),
            },
        );
        info!(slot, %peer_addr, "session accepted");
        emit(json!({"event": "session", "slot": slot, "peer": peer_addr}));
        let _ = lock(&proxy).send_event(AgentEv::Open {
            slot,
            sh: sh.clone(),
            cmd_tx,
        });
        let id = id.clone();
        // Desk mode: a forgotten computer is disconnected through this; side changes go out on it.
        let desk_link = {
            let send: crate::desk::Sender = Arc::new(move |c| desk_tx.send(Cmd::Send(c)).is_ok());
            crate::desk::track(&sess.conn, sess.peer_fingerprint(), None, Some(send))
        };
        let mux_datagrams: viewer::MuxDatagramMap =
            Arc::new(Mutex::new(std::collections::HashMap::new()));
        let mut sess_opts = opts.clone();
        sess_opts.mux_leases = true;
        sess_opts.mux_datagrams = Some(mux_datagrams.clone());

        let mux_conn = sess.conn.clone();
        let (mux_reg, mux_proxy, mux_opts) = (reg.clone(), proxy.clone(), opts.clone());
        let mux_task = tokio::spawn(async move {
            let mut acc = wb_net::MuxAcceptor::new(mux_conn.clone());
            while let Some(mux) = acc.accept().await {
                let lease_id = mux.lease_id;
                let peer_addr = mux_conn.remote_address().to_string();
                let stats = Arc::new(AppStats::new("viewer"));
                let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
                let (dgram_tx, dgram_rx) = mpsc::unbounded_channel();
                lock(&mux_datagrams).insert(lease_id, dgram_tx);
                let slot = {
                    let mut r = lock(&mux_reg);
                    r.next_slot += 1;
                    r.next_slot
                };
                let sh = {
                    let (reg, proxy) = (mux_reg.clone(), mux_proxy.clone());
                    Shared::with_sink(stats.clone(), move |ev| {
                        lock(&reg).on_event(slot, &ev);
                        let _ = lock(&proxy).send_event(AgentEv::Session { slot, ev });
                    })
                };
                let hud = tokio::spawn(viewer::hud_task(sh.clone())).abort_handle();
                lock(&mux_reg).live.insert(
                    slot,
                    SessionRec {
                        slot,
                        peer_addr: peer_addr.clone(),
                        stats,
                        cmd_tx: cmd_tx.clone(),
                        accepted_us: now_us(),
                        lease_id: Some(lease_id),
                        edge: Edge::Right,
                        title: None,
                        origin: None,
                        process: None,
                        spawn_us: 0,
                        state: "connected",
                        end_reason: None,
                        ended_us: 0,
                        hud: Some(hud),
                    },
                );
                let _ = lock(&mux_proxy).send_event(AgentEv::Open {
                    slot,
                    sh: sh.clone(),
                    cmd_tx,
                });
                let conn_c = mux_conn.clone();
                let dgrams_c = mux_datagrams.clone();
                let o_c = mux_opts.clone();
                tokio::spawn(async move {
                    let res =
                        viewer::run_mux_lease(sh.clone(), conn_c, mux, cmd_rx, dgram_rx, o_c).await;
                    lock(&dgrams_c).remove(&lease_id);
                    let ev = match res {
                        Ok(SessionEnd::Ended(reason)) => {
                            info!(slot, %reason, "mux lease ended");
                            UserEvent::End { reason, ok: true }
                        }
                        Ok(SessionEnd::Lost(reason)) => {
                            warn!(slot, %reason, "mux lease lost");
                            UserEvent::Disconnected { reason }
                        }
                        Err(e) => {
                            info!(slot, "mux lease closed before spawn: {e:#}");
                            UserEvent::End {
                                reason: format!("{e:#}"),
                                ok: true,
                            }
                        }
                    };
                    sh.send(ev);
                });
            }
        });

        tokio::spawn(async move {
            let _desk_link = desk_link;
            let res = viewer::run_session(sh.clone(), sess, &id, cmd_rx, sess_opts).await;
            mux_task.abort();
            let ev = match res {
                Ok(SessionEnd::Ended(reason)) => {
                    info!(slot, %reason, "session ended");
                    UserEvent::End { reason, ok: true }
                }
                Ok(SessionEnd::Lost(reason)) => {
                    warn!(slot, %reason, "connection lost: PiP DISCONNECTED");
                    UserEvent::Disconnected { reason }
                }
                Err(e) => {
                    // Before a lease (e.g. the origin restarted): nothing on screen.
                    info!(slot, "session closed before a lease: {e:#}");
                    UserEvent::End {
                        reason: format!("{e:#}"),
                        ok: true,
                    }
                }
            };
            sh.send(ev);
        });
    }
}

/// A lease candidate for the return hotkey: its PiP's app id and when it started.
struct HotCand {
    app_id: String,
    spawn_us: u64,
}

/// Which lease a hotkey press returns: the one whose PiP is the active window (our pid and the
/// lease's own app id as `resourceClass` or `desktopFileName`; never the caption), else the
/// newest. `None` without any lease. `active` = (pid, resourceClass, desktopFileName).
fn pick_hotkey_lease(
    active: Option<(u32, &str, &str)>,
    our_pid: u32,
    cands: &[HotCand],
) -> Option<usize> {
    if let Some((pid, class, desktop)) = active
        && pid == our_pid
        && let Some(i) = cands.iter().position(|c| {
            c.app_id.eq_ignore_ascii_case(class) || c.app_id.eq_ignore_ascii_case(desktop)
        })
    {
        return Some(i);
    }
    cands
        .iter()
        .enumerate()
        .max_by_key(|(_, c)| c.spawn_us)
        .map(|(i, _)| i)
}

/// Global handle to the live Linux viewer registry so the X11 drag watcher can recognise our own
/// PiP windows and return them when dragged back across the edge facing their home PC.
static LINUX_REG: OnceLock<Arc<Mutex<Registry>>> = OnceLock::new();

fn live_pip_xids_in(r: &Registry) -> Vec<u32> {
    r.live
        .values()
        .filter(|s| s.state == "lease")
        .filter_map(|s| {
            lock(&s.stats.extra)
                .get("x11_xid")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
        })
        .collect()
}

/// All live X11 PiP client window IDs owned by this agent (included alongside `_NET_CLIENT_LIST`
/// in the X11 drag watcher so our own PiPs remain resolvable even if a WM omits them from the
/// client list).
pub fn live_pip_xids() -> Vec<u32> {
    let Some(reg) = LINUX_REG.get() else {
        return Vec::new();
    };
    live_pip_xids_in(&lock(reg))
}

fn pip_return_info_in(r: &Registry, xid: u32) -> Option<(u64, Edge)> {
    for s in r.live.values() {
        if s.state != "lease" {
            continue;
        }
        let Some(lease_id) = s.lease_id else {
            continue;
        };
        let rec_xid = lock(&s.stats.extra)
            .get("x11_xid")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        if rec_xid == Some(xid) {
            return Some((lease_id, s.edge));
        }
    }
    None
}

/// If `xid` is one of our live X11 PiP windows, return its `(lease_id, home_edge)`.
pub fn pip_return_info(xid: u32) -> Option<(u64, Edge)> {
    let reg = LINUX_REG.get()?;
    pip_return_info_in(&lock(reg), xid)
}

/// Return a specific live inbound PiP lease on Linux (`Cmd::Close(EndReason::UserReturn)`).
pub fn return_lease_by_id(lease_id: u64) -> bool {
    let Some(reg) = LINUX_REG.get() else {
        return false;
    };
    let r = lock(reg);
    for s in r.live.values() {
        if s.state == "lease" && s.lease_id == Some(lease_id) {
            return s.cmd_tx.send(Cmd::Close(EndReason::UserReturn)).is_ok();
        }
    }
    false
}

/// Parse a 4-element integer array (`[x, y, w, h]`) from a KWin `pip_drag` JSON payload.
fn parse_rect4(v: Option<&Value>) -> Option<[i32; 4]> {
    let arr = v?.as_array()?;
    if arr.len() != 4 {
        return None;
    }
    Some([
        arr[0].as_i64()? as i32,
        arr[1].as_i64()? as i32,
        arr[2].as_i64()? as i32,
        arr[3].as_i64()? as i32,
    ])
}

/// Parse a lease id from a KWin `pip_drag` `appId` (`io.windowbridge.pip.lease_<16 hex>`,
/// case-insensitive, tolerating an optional `.desktop` suffix).
fn parse_pip_drag_lease_id(app_id: &str) -> Option<u64> {
    let lower = app_id.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("io.windowbridge.pip.lease_")?;
    let hex = rest.strip_suffix(".desktop").unwrap_or(rest);
    parse_lease(hex)
}

/// Handle a `pip_drag` report from the KWin script on KDE Wayland: if the dragged PiP crossed the
/// edge facing its home PC, end the lease with `EndReason::UserReturn`.
fn on_pip_drag(reg: &Mutex<Registry>, payload: &Value) {
    let Some(app_id) = payload.get("appId").and_then(Value::as_str) else {
        return;
    };
    let Some(lease_id) = parse_pip_drag_lease_id(app_id) else {
        return;
    };
    let Some(old_rect) = parse_rect4(payload.get("old")) else {
        return;
    };
    let Some(new_rect) = parse_rect4(payload.get("cur")) else {
        return;
    };
    let Some(desktop) = parse_rect4(payload.get("desktop")) else {
        return;
    };
    let cursor = payload
        .get("cursor")
        .and_then(Value::as_array)
        .filter(|a| a.len() == 2)
        .and_then(|a| Some((a[0].as_i64()? as i32, a[1].as_i64()? as i32)));
    let r = lock(reg);
    let Some(s) = r
        .live
        .values()
        .find(|s| s.state == "lease" && s.lease_id == Some(lease_id))
    else {
        return;
    };
    if wb_core::map::detect_pip_drag_return(desktop, old_rect, new_rect, cursor, s.edge, true) {
        info!(
            lease_id = format_args!("{lease_id:016x}"),
            edge = ?s.edge,
            "PiP dragged back across home edge (KWin): returning window"
        );
        let _ = s.cmd_tx.send(Cmd::Close(EndReason::UserReturn));
    }
}

/// A `hotkey` report from the KWin script: return a lease exactly like the control socket's
/// `return` (and the HUD button): `Cmd::Close(UserReturn)` on its session.
fn on_hotkey(reg: &Mutex<Registry>, layout: &Layout, payload: &Value) {
    let key = payload.get("key").and_then(Value::as_str).unwrap_or("?");
    let active = payload.get("active").filter(|v| !v.is_null());
    if payload.get("action").and_then(Value::as_str) == Some("teleport") {
        on_pull(reg, layout, key, active);
        return;
    }
    let act = active.map(|a| {
        (
            a.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32,
            a.get("resourceClass").and_then(Value::as_str).unwrap_or(""),
            a.get("desktopFileName")
                .and_then(Value::as_str)
                .unwrap_or(""),
        )
    });
    let mut r = lock(reg);
    let outcome = {
        let live: Vec<&SessionRec> = r
            .live
            .values()
            .filter(|s| s.state == "lease" && s.lease_id.is_some())
            .collect();
        let cands: Vec<HotCand> = live
            .iter()
            .map(|s| HotCand {
                app_id: pip_app_id(s.lease_id.unwrap_or(0)),
                spawn_us: s.spawn_us,
            })
            .collect();
        match pick_hotkey_lease(act, std::process::id(), &cands) {
            Some(i) => {
                let s = live[i];
                let id = format!("{:016x}", s.lease_id.unwrap_or(0));
                if s.cmd_tx.send(Cmd::Close(EndReason::UserReturn)).is_ok() {
                    info!(key, lease_id = %id, "hotkey: returning the picture-in-picture");
                    json!({"outcome": "returned", "lease_id": id})
                } else {
                    warn!(key, lease_id = %id, "hotkey: session is gone");
                    json!({"outcome": "refused", "reason": "session is gone"})
                }
            }
            None => {
                info!(key, "hotkey: nothing to return");
                json!({"outcome": "refused", "reason": "nothing to return"})
            }
        }
    };
    r.last_hotkey = Some(json!({
        "side": key, "foreground": active, "at_us": now_us(), "result": outcome,
    }));
}

/// The shortcuts to register: per side with a peer in `[layout]` the RETURN shortcut (arrow
/// toward the peer) and the PULL shortcut (the opposite arrow: from the peer toward us, "teleport
/// your foreground window here"). With no layout information, `Right` (PC-Tim is right of
/// linux-ai in the M4 testbed). With peers on both sides the arrows collide: returns win and no
/// pull shortcut is registered.
fn shortcut_plan(layout: &Layout, mods: &str) -> Result<Vec<Shortcut>> {
    let mut sides: Vec<(PeerSide, String)> = Vec::new();
    if let Some(p) = layout.peer_on(PeerSide::Left) {
        sides.push((PeerSide::Left, p.to_owned()));
    }
    if let Some(p) = layout.peer_on(PeerSide::Right) {
        sides.push((PeerSide::Right, p.to_owned()));
    }
    if sides.is_empty() {
        sides.push((PeerSide::Right, "win-desk".into()));
    }
    let arrow_of = |side: PeerSide| match side {
        PeerSide::Left => "Left",
        PeerSide::Right => "Right",
    };
    let mut plan = Vec::new();
    for (side, peer) in &sides {
        let arrow = arrow_of(*side);
        plan.push(Shortcut {
            name: format!("WindowBridgeReturn{arrow}"),
            text: format!("WindowBridge: return picture-in-picture to {peer}"),
            keys: key_sequence(mods, arrow).map_err(|e| anyhow!("--hotkey {mods:?}: {e}"))?,
            arrow: arrow.into(),
            action: "return".into(),
        });
    }
    for (side, peer) in &sides {
        let arrow = arrow_of(opposite(*side));
        if plan.iter().any(|s| s.arrow == arrow) {
            continue;
        }
        plan.push(Shortcut {
            name: format!("WindowBridgeTeleport{arrow}"),
            text: format!("WindowBridge: teleport the foreground window of {peer} here"),
            keys: key_sequence(mods, arrow).map_err(|e| anyhow!("--hotkey {mods:?}: {e}"))?,
            arrow: arrow.into(),
            action: "teleport".into(),
        });
    }
    Ok(plan)
}

/// Register (or replace) the KWin shortcuts for `layout`. A bad `--hotkey` is an error; a KWin
/// failure is recorded in `status.hotkeys`.
async fn install_hotkeys(
    kwin: &KwinBridge,
    reg: &Mutex<Registry>,
    layout: &Layout,
    mods: &str,
) -> Result<()> {
    let plan = shortcut_plan(layout, mods)?;
    let desc: Vec<Value> = plan
        .iter()
        .map(|s| json!({"name": s.name, "keys": s.keys, "action": s.action}))
        .collect();
    if crate::kvm_x11::backend() == crate::kvm_x11::Backend::X11 {
        let specs: Vec<crate::kvm_x11::HotkeySpec> = plan
            .iter()
            .map(|s| crate::kvm_x11::HotkeySpec {
                keys: s.keys.clone(),
                arrow: s.arrow.clone(),
                action: s.action.clone(),
            })
            .collect();
        match tokio::task::spawn_blocking(move || crate::kvm_x11::install_hotkeys(&specs)).await {
            Ok(Ok(())) => {
                info!(shortcuts = ?desc, "hotkeys grabbed on X11");
                lock(reg).hotkeys = json!(desc);
            }
            Ok(Err(e)) => {
                warn!("hotkeys could not be grabbed on X11: {e:#}");
                lock(reg).hotkeys = json!({"error": format!("X11: {e:#}")});
            }
            Err(e) => lock(reg).hotkeys = json!({"error": format!("X11: {e}")}),
        }
        return Ok(());
    }
    if !kwin.has_kwin().await {
        info!(shortcuts = ?desc, "non-KDE Wayland session: using PiP Return button / control panel (no KWin shortcuts)");
        lock(reg).hotkeys = json!({
            "mode": "wayland_fallback",
            "shortcuts": desc,
            "note": "Wayland compositor without KWin: use the Return button or WindowBridge panel"
        });
        return Ok(());
    }
    match kwin.install_shortcuts(&plan).await {
        Ok(()) => {
            info!(shortcuts = ?desc, "hotkeys registered in KWin");
            lock(reg).hotkeys = json!(desc);
        }
        Err(e) => {
            warn!("hotkeys could not be registered: {e:#}");
            lock(reg).hotkeys = json!({"error": format!("{e:#}")});
        }
    }
    Ok(())
}

fn opposite(side: PeerSide) -> PeerSide {
    match side {
        PeerSide::Left => PeerSide::Right,
        PeerSide::Right => PeerSide::Left,
    }
}

/// A connected session as seen by the pull shortcut: the origin's device name (from its Hello)
/// and whether it carries a lease.
struct PullCand {
    slot: u64,
    peer: Option<String>,
    has_lease: bool,
}

/// What the pull shortcut does.
#[derive(Debug, PartialEq, Eq)]
enum PullTarget {
    /// Send `TeleportRequest` through this session.
    Send(u64),
    /// No connected origin peer on that side.
    NoPeer,
}

/// The origin to ask: `want` is the layout's peer name on that side (`None` = unknown layout:
/// any connected peer). A session without a lease wins over one with a lease, the newest first.
/// M7: a peer that already shows PiPs here is asked too (through its newest session when it has
/// no idle one); the origin teleports another window or refuses at its `--max-leases` cap.
fn pull_target(cands: &[PullCand], want: Option<&str>) -> PullTarget {
    let m: Vec<&PullCand> = cands
        .iter()
        .filter(|c| match (want, c.peer.as_deref()) {
            (Some(w), Some(p)) => p.eq_ignore_ascii_case(w),
            (Some(_), None) => false,
            (None, _) => true,
        })
        .collect();
    // Newest first: after an origin restart the old session lingers until its liveness check fails.
    let idle = m.iter().filter(|c| !c.has_lease).max_by_key(|c| c.slot);
    match idle.or_else(|| m.iter().max_by_key(|c| c.slot)) {
        Some(c) => PullTarget::Send(c.slot),
        None => PullTarget::NoPeer,
    }
}

/// The pull shortcut fired (`key` = its arrow, the direction the window travels): ask the origin
/// peer on the opposite side to teleport its foreground window here.
fn on_pull(reg: &Mutex<Registry>, layout: &Layout, key: &str, active: Option<&Value>) {
    let side = if key == "Left" {
        PeerSide::Right
    } else {
        PeerSide::Left
    };
    let want = layout.peer_on(side).map(str::to_owned);
    let mut r = lock(reg);
    let cands: Vec<PullCand> = r
        .live
        .values()
        .filter(|s| s.state == "connected" || s.state == "lease")
        .map(|s| PullCand {
            slot: s.slot,
            peer: lock(&s.stats.extra)
                .get("peer_name")
                .and_then(Value::as_str)
                .map(str::to_owned),
            has_lease: s.state == "lease",
        })
        .collect();
    let outcome = match pull_target(&cands, want.as_deref()) {
        PullTarget::Send(slot) => {
            let sent = r
                .live
                .get(&slot)
                .is_some_and(|s| s.cmd_tx.send(Cmd::TeleportRequest).is_ok());
            if sent {
                info!(
                    key,
                    slot, "hotkey: asked the origin to teleport its foreground window here"
                );
                json!({"outcome": "requested", "slot": slot})
            } else {
                warn!(key, slot, "hotkey: session is gone");
                json!({"outcome": "refused", "reason": "session is gone"})
            }
        }
        PullTarget::NoPeer => {
            warn!(key, peer = ?want, "hotkey: no connected origin peer on that side");
            json!({"outcome": "no peer"})
        }
    };
    r.last_hotkey = Some(json!({
        "side": key, "action": "teleport", "foreground": active, "at_us": now_us(), "result": outcome,
    }));
}

fn parse_lease(s: &str) -> Option<u64> {
    u64::from_str_radix(s.trim(), 16).ok()
}

/// `status`: the registry plus live window-manager facts for every PiP (geometry and keepAbove
/// read back now, and which window is active).
async fn status(
    reg: &Mutex<Registry>,
    kwin: &KwinBridge,
    listen: SocketAddr,
    kvm: &crate::kvm_link::KvmStatus,
) -> Value {
    let pid = std::process::id();
    let is_x11 = crate::kvm_x11::backend() == crate::kvm_x11::Backend::X11;
    let (mut sessions, history, targets) = {
        let r = lock(reg);
        let targets: Vec<(Option<WindowSelector>, Option<u32>)> = r
            .live
            .values()
            .map(|s| {
                let xid = (s.state == "lease")
                    .then(|| {
                        lock(&s.stats.extra)
                            .get("x11_xid")
                            .and_then(Value::as_u64)
                            .and_then(|v| u32::try_from(v).ok())
                    })
                    .flatten();
                let sel = match (&s.title, &s.origin, s.lease_id) {
                    (Some(t), Some(o), Some(l)) if s.state == "lease" => {
                        Some(pip_selector(pid, l, pip_title(t, o)))
                    }
                    _ => None,
                };
                (sel, xid)
            })
            .collect();
        (
            r.live.values().map(SessionRec::json).collect::<Vec<_>>(),
            r.history.iter().cloned().collect::<Vec<_>>(),
            targets,
        )
    };
    let (hotkeys, last_hotkey) = {
        let r = lock(reg);
        (r.hotkeys.clone(), r.last_hotkey.clone())
    };
    let has_kwin = if is_x11 { false } else { kwin.has_kwin().await };
    for (s, (sel, xid)) in sessions.iter_mut().zip(targets) {
        if is_x11 {
            let Some(xid) = xid else { continue };
            s["kwin"] = match tokio::task::spawn_blocking(move || crate::kvm_x11::window_state(xid))
                .await
            {
                Ok(Ok(w)) => {
                    json!({"uuid": w.uuid, "geometry": w.geometry, "keep_above": w.keep_above})
                }
                Ok(Err(e)) => json!({"error": format!("{e:#}")}),
                Err(e) => json!({"error": format!("{e}")}),
            };
        } else if has_kwin {
            let Some(sel) = sel else { continue };
            s["kwin"] = match kwin.window_state(&sel).await {
                Ok(w) => {
                    json!({"uuid": w.uuid, "geometry": w.geometry, "keep_above": w.keep_above})
                }
                Err(e) => json!({"error": format!("{e:#}")}),
            };
        }
    }
    let active = if is_x11 {
        match tokio::task::spawn_blocking(crate::kvm_x11::active_window).await {
            Ok(Ok(Some(w))) => json!({"caption": w.caption, "pid": w.pid,
                                      "resource_class": w.resource_class, "is_pip": w.pid == pid}),
            Ok(Ok(None)) => Value::Null,
            Ok(Err(e)) => json!({"error": format!("{e:#}")}),
            Err(e) => json!({"error": format!("{e}")}),
        }
    } else if has_kwin {
        match kwin.active_window().await {
            Ok(Some(w)) => json!({"caption": w.caption, "pid": w.pid,
                                  "resource_class": w.resource_class, "is_pip": w.pid == pid}),
            Ok(None) => Value::Null,
            Err(e) => json!({"error": format!("{e:#}")}),
        }
    } else {
        Value::Null
    };
    let outputs = if is_x11 {
        tokio::task::spawn_blocking(crate::kvm_x11::outputs)
            .await
            .ok()
            .and_then(Result::ok)
    } else if has_kwin {
        kwin.outputs().await.ok()
    } else {
        tokio::task::spawn_blocking(fallback_wayland_outputs)
            .await
            .ok()
            .filter(|v| !v.is_empty())
    };
    json!({
        "ok": true,
        "role": "viewer",
        "agent_pid": pid,
        "listen": listen.to_string(),
        "leases_live": sessions.iter().filter(|s| s["state"] == "lease").count(),
        "sessions": sessions,
        "history": history,
        "active_window": active,
        "hotkeys": hotkeys,
        "kvm": kvm.json(),
        "audio": crate::audio_bridge::status_json(),
        "desk": crate::desk::status_json(),
        "last_hotkey": last_hotkey,
        "outputs": outputs,
        "outbound_leases": crate::linux_origin::outbound_status_json(),
    })
}

/// Control requests (tokio side; leases are closed through their session's command channel).
fn handle_request(
    req: Request,
    reg: &Mutex<Registry>,
    proxy: &Mutex<EventLoopProxy<AgentEv>>,
) -> Value {
    match req {
        Request::Status => json!({"ok": false, "error": "status is answered asynchronously"}),
        Request::Return { lease, all } => {
            let want = match (&lease, all) {
                (_, true) => None,
                (Some(l), false) => match parse_lease(l) {
                    Some(v) => Some(v),
                    None => return json!({"ok": false, "error": format!("bad lease id {l:?}")}),
                },
                (None, false) => return json!({"ok": false, "error": "--lease or --all"}),
            };
            let r = lock(reg);
            let mut returned = Vec::new();
            for s in r.live.values() {
                let Some(l) = s.lease_id else { continue };
                if s.state != "lease" || want.is_some_and(|w| w != l) {
                    continue;
                }
                // Exactly what the HUD's Return button does.
                if s.cmd_tx.send(Cmd::Close(EndReason::UserReturn)).is_ok() {
                    returned.push(format!("{l:016x}"));
                }
            }
            returned.extend(crate::linux_origin::return_outbound(
                lease.as_deref(),
                all,
                EndReason::UserReturn,
            ));
            if returned.is_empty() {
                json!({"ok": false, "error": "no matching active lease"})
            } else {
                info!(?returned, "return requested via the control socket");
                json!({"ok": true, "returned": returned, "at_us": now_us()})
            }
        }
        Request::Shutdown => {
            let _ = crate::linux_origin::return_outbound(None, true, EndReason::Shutdown);
            let _ = lock(proxy).send_event(AgentEv::Shutdown("control socket".into()));
            json!({"ok": true})
        }
        Request::Panic => {
            crate::kvm_link::panic_release();
            crate::desk::broadcast_panic();
            let r = lock(reg);
            let mut returned = Vec::new();
            for s in r.live.values() {
                if let Some(l) = s.lease_id
                    && s.state == "lease"
                    && s.cmd_tx.send(Cmd::Close(EndReason::UserReturn)).is_ok()
                {
                    returned.push(format!("{l:016x}"));
                }
            }
            returned.extend(crate::linux_origin::return_outbound(
                None,
                true,
                EndReason::UserReturn,
            ));
            json!({"ok": true, "returned": returned})
        }
        Request::Teleport { .. } => {
            json!({"ok": false, "error": "teleport from Linux is Direction B (M8)"})
        }
        // Desk commands are answered by `crate::desk::dispatch` before they get here.
        _ => crate::desk::err("bad_request", "not handled here"),
    }
}

/// Debug requests (`input`, `pip-size`): hand them to the winit thread of the lease's session.
fn handle_viewer_request(
    inc: Incoming<ViewerRequest>,
    reg: &Mutex<Registry>,
    proxy: &Mutex<EventLoopProxy<AgentEv>>,
) {
    let lease = match &inc.req {
        ViewerRequest::Input { lease, .. }
        | ViewerRequest::PipSize { lease, .. }
        | ViewerRequest::PipResize { lease, .. }
        | ViewerRequest::VideoPixels { lease, .. } => lease.clone(),
    };
    let want = match lease.as_deref().map(parse_lease) {
        Some(None) => {
            let _ = inc
                .reply
                .send(json!({"ok": false, "error": "bad lease id"}));
            return;
        }
        Some(Some(l)) => Some(l),
        None => None,
    };
    // The newest matching lease.
    let slot = lock(reg)
        .live
        .values()
        .filter(|s| s.state == "lease" && s.lease_id.is_some())
        .filter(|s| want.is_none_or(|w| s.lease_id == Some(w)))
        .max_by_key(|s| s.spawn_us)
        .map(|s| s.slot);
    match slot {
        Some(slot) => {
            let ev = UserEvent::Debug(DebugCmd {
                req: inc.req,
                reply: inc.reply,
            });
            let _ = lock(proxy).send_event(AgentEv::Session { slot, ev });
        }
        None => {
            let _ = inc
                .reply
                .send(json!({"ok": false, "error": "no matching active lease"}));
        }
    }
}

/// Parse a `systemctl --user show-environment` output block into `(key, value)` pairs for the
/// display/session variables the agent cares about.
fn parse_systemd_env(text: &str) -> Vec<(String, String)> {
    const KEYS: &[&str] = &[
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "XAUTHORITY",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
    ];
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        if !v.is_empty() && KEYS.contains(&k) {
            out.push((k.to_string(), v.to_string()));
        }
    }
    out
}

fn x11_socket_exists(display: &str) -> bool {
    let Some(rest) = display.trim().strip_prefix(':') else {
        // Remote TCP display (`host:0`): cannot check a local Unix socket.
        return !display.trim().is_empty();
    };
    let num: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    !num.is_empty() && std::path::Path::new(&format!("/tmp/.X11-unix/X{num}")).exists()
}

fn wayland_socket_exists(wl: &str) -> bool {
    let wl = wl.trim();
    if wl.is_empty() {
        return false;
    }
    let p = PathBuf::from(wl);
    if p.is_absolute() {
        return p.exists();
    }
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .is_some_and(|d| d.join(wl).exists())
}

fn has_live_display_env() -> bool {
    let wl_ok = std::env::var("WAYLAND_DISPLAY")
        .ok()
        .is_some_and(|w| wayland_socket_exists(&w));
    if wl_ok {
        return true;
    }
    std::env::var("DISPLAY")
        .ok()
        .is_some_and(|d| x11_socket_exists(&d) && x11rb::connect(None).is_ok())
}

/// Ensure `WAYLAND_DISPLAY` or `DISPLAY` (plus `XAUTHORITY` / `DBUS_SESSION_BUS_ADDRESS`) is
/// populated before starting D-Bus, Vulkan, NVDEC or winit.
///
/// Must run at the very start of [`run`], while the process is still single-threaded: desktop
/// managers started alongside `default.target` (for example LightDM + XFCE) often export
/// `DISPLAY=:0` into `systemd --user` a few seconds after user services launch.
fn ensure_graphical_env() -> Result<()> {
    // SAFETY helper: called only from `ensure_graphical_env` before any threads are spawned.
    let set_if_missing = |k: &str, v: &str| {
        if std::env::var_os(k).is_none_or(|cur| cur.is_empty()) {
            unsafe {
                std::env::set_var(k, v);
            }
        }
    };
    let fill_companions = || {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let xauth = home.join(".Xauthority");
            if xauth.is_file()
                && let Some(s) = xauth.to_str()
            {
                set_if_missing("XAUTHORITY", s);
            }
        }
        if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
            let bus = rt.join("bus");
            if bus.exists()
                && let Some(s) = bus.to_str()
            {
                set_if_missing("DBUS_SESSION_BUS_ADDRESS", &format!("unix:path={s}"));
            }
        }
    };
    fill_companions();
    if has_live_display_env() {
        return Ok(());
    }
    let wait = if std::env::var_os("WB_NO_DISPLAY_WAIT").is_some() {
        Duration::ZERO
    } else {
        Duration::from_secs(25)
    };
    let t0 = Instant::now();
    loop {
        if let Ok(out) = std::process::Command::new("systemctl")
            .args(["--user", "show-environment"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            && out.status.success()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            for (k, v) in parse_systemd_env(&txt) {
                set_if_missing(&k, &v);
            }
        }
        // Fallback after 2s for sessions that do not publish DISPLAY into systemd --user.
        if !has_live_display_env() && t0.elapsed() >= Duration::from_secs(2) {
            let sess_is_x11 = std::env::var("XDG_SESSION_TYPE")
                .ok()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("x11"));
            if !sess_is_x11 && let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
            {
                for n in 0..=9 {
                    let cand = format!("wayland-{n}");
                    if rt.join(&cand).exists() {
                        set_if_missing("WAYLAND_DISPLAY", &cand);
                        break;
                    }
                }
            }
            if !has_live_display_env() && x11_socket_exists(":0") {
                set_if_missing("DISPLAY", ":0");
            }
        }
        fill_companions();
        if has_live_display_env() {
            info!(
                waited_ms = t0.elapsed().as_millis() as u64,
                display = ?std::env::var("DISPLAY").ok(),
                wayland = ?std::env::var("WAYLAND_DISPLAY").ok(),
                "graphical display environment ready"
            );
            return Ok(());
        }
        if t0.elapsed() >= wait {
            anyhow::bail!(
                "no graphical display (WAYLAND_DISPLAY or DISPLAY) became ready within {}s",
                wait.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub fn run(a: LinuxAgentArgs) -> Result<()> {
    let t_start = Instant::now();
    ensure_graphical_env()?;
    crate::audio_bridge::init(a.audio);
    crate::linux_origin::startup_sweep();
    crate::linux_origin::configure(
        a.teleport_allow.clone(),
        a.verify,
        a.no_video,
        a.testbed.clone(),
    );
    // Desk mode: trust = the paired members of desk.toml; the layout follows it live.
    let (id, pins, desk) = match &a.config_dir {
        Some(dir) => {
            let id = Arc::new(load_identity(None)?);
            let d = crate::desk::Desk::open(dir, id.clone())?;
            crate::desk::install(d.clone());
            info!(dir = %dir.display(), members = d.members().len(), "desk mode");
            (id, d.pins(), Some(d))
        }
        None => {
            let (id, pins) = load_trust(a.testbed.as_deref())?;
            (Arc::new(id), pins, None)
        }
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .thread_name("wb-agent")
        .build()?;
    // Single instance: owning `io.windowbridge.Agent` on the session D-Bus is the lock.
    let kwin = Arc::new(
        rt.block_on(KwinBridge::connect())
            .context("session D-Bus lock (is another WindowBridge agent already running?)")?,
    );
    // Decide the desktop backend first (Plasma portal/KWin vs X11 EWMH/RandR/XTEST) so X11 never
    // calls KWin D-Bus methods unnecessarily.
    let is_x11 =
        rt.block_on(crate::kvm_x11::detect(kwin.connection())) == crate::kvm_x11::Backend::X11;
    let has_kwin = !is_x11 && rt.block_on(kwin.has_kwin());
    let outputs = if is_x11 {
        let outs = crate::kvm_x11::outputs().unwrap_or_else(|e| {
            warn!("X11 outputs: {e:#}");
            Vec::new()
        });
        info!(outputs = ?outs.iter().map(|o| (&o.name, o.geometry, o.work_area, o.scale)).collect::<Vec<_>>(), "X11 desktop bridge ready");
        outs
    } else if has_kwin {
        let outs = rt.block_on(kwin.outputs()).unwrap_or_else(|e| {
            warn!("KWin outputs: {e:#}");
            Vec::new()
        });
        info!(outputs = ?outs.iter().map(|o| (&o.name, o.geometry, o.work_area, o.scale)).collect::<Vec<_>>(), "KWin bridge ready");
        outs
    } else {
        let outs = fallback_wayland_outputs();
        info!(outputs = ?outs.iter().map(|o| (&o.name, o.geometry, o.work_area, o.scale)).collect::<Vec<_>>(), "Wayland fallback desktop mode ready (no KWin)");
        outs
    };
    if !outputs.is_empty() {
        let max_w = outputs
            .iter()
            .map(|o| o.geometry.x.saturating_add(o.geometry.width))
            .max()
            .unwrap_or(0)
            .saturating_sub(outputs.iter().map(|o| o.geometry.x).min().unwrap_or(0))
            .max(0) as u32;
        let max_h = outputs
            .iter()
            .map(|o| o.geometry.y.saturating_add(o.geometry.height))
            .max()
            .unwrap_or(0)
            .saturating_sub(outputs.iter().map(|o| o.geometry.y).min().unwrap_or(0))
            .max(0) as u32;
        crate::desk::set_local_display_size(max_w, max_h);
    }
    // Lazy GPU context by default (`WB_GPU_WARMUP=1` restores eager startup warmup).
    let gpu = if std::env::var_os("WB_GPU_WARMUP").is_some_and(|v| v == "1") {
        let t_gpu = Instant::now();
        match Gpu::new() {
            Ok(g) => {
                info!(adapter = %g.adapter_name(), ms = t_gpu.elapsed().as_millis() as u64, "GPU context ready");
                Some(Arc::new(g))
            }
            Err(e) => {
                warn!("GPU pre-creation failed (each PiP creates its own): {e}");
                None
            }
        }
    } else {
        None
    };
    // M7: advertise only the codecs whose decoder opens here (NVDEC or software).
    let (video_caps, max_video) = if a.no_video {
        info!("motion video disabled (--no-video): every lease stays on tiles");
        (wb_proto::Capabilities::empty(), (0, 0, 0))
    } else {
        let t = Instant::now();
        let (caps, notes) = viewer::probe_decoders();
        let cap = viewer::detect_video_cap(caps, &notes);
        info!(
            decoders = ?notes,
            max_video = ?cap,
            ms = t.elapsed().as_millis() as u64,
            "video decoder probe"
        );
        (caps, cap)
    };
    let event_loop = EventLoop::<AgentEv>::with_user_event()
        .build()
        .context("event loop (is WAYLAND_DISPLAY set?)")?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = Arc::new(Mutex::new(event_loop.create_proxy()));
    let reg = Arc::new(Mutex::new(Registry::default()));
    let _ = LINUX_REG.set(reg.clone());
    // Hotkeys: a persistent KWin script (a stale one of a crashed agent is replaced). The `hotkey`
    // reports are handled either way: `--no-hotkey` only skips registering the keys in KWin (the
    // harness drives the same `Report("hotkey", ..)` D-Bus call a KWin shortcut makes).
    let me = device_name();
    let layout = match &desk {
        Some(d) => d.layout(),
        None => find_testbed(a.testbed.as_deref())
            .and_then(|p| read_testbed_table(&p))
            .map(|t| parse_layout(&t, &me))
            .unwrap_or_default(),
    };
    if a.no_hotkey {
        lock(&reg).hotkeys = json!("disabled (--no-hotkey)");
    } else {
        rt.block_on(install_hotkeys(&kwin, &reg, &layout, &a.hotkey))?;
        crate::kvm_x11::start_drag_watcher(rt.handle().clone());
    }
    let layout = Arc::new(Mutex::new(layout));
    if let Some(d) = &desk {
        // Desk changes: new layout, and the KWin shortcuts follow it.
        let (mut rx, d) = (d.subscribe(), d.clone());
        let (layout, kwin, reg) = (layout.clone(), kwin.clone(), reg.clone());
        let (hotkey, no_hotkey) = (a.hotkey.clone(), a.no_hotkey);
        rt.spawn(async move {
            while rx.changed().await.is_ok() {
                let l = d.layout();
                if *lock(&layout) == l {
                    continue;
                }
                info!(?l, "desk: layout changed");
                *lock(&layout) = l.clone();
                if !no_hotkey && let Err(e) = install_hotkeys(&kwin, &reg, &l, &hotkey).await {
                    warn!("hotkeys: {e:#}");
                }
            }
        });
    }
    if crate::kvm_x11::backend() == crate::kvm_x11::Backend::X11
        && let Some(mut rx) = crate::kvm_x11::take_hotkey_events()
    {
        // XGrabKey presses: the same payload shape as the KWin script's `hotkey` report.
        let reg_h = reg.clone();
        let layout = layout.clone();
        rt.spawn(async move {
            while let Some(p) = rx.recv().await {
                let l = lock(&layout).clone();
                on_hotkey(&reg_h, &l, &p);
            }
        });
    }
    if let Some(mut rx) = kwin.take_events() {
        let reg_h = reg.clone();
        let layout = layout.clone();
        rt.spawn(async move {
            while let Some(ev) = rx.recv().await {
                if ev.kind == "hotkey" {
                    let l = lock(&layout).clone();
                    on_hotkey(&reg_h, &l, &ev.payload);
                } else if ev.kind == "pip_drag" {
                    on_pip_drag(&reg_h, &ev.payload);
                } else {
                    tracing::debug!(kind = %ev.kind, "unhandled KWin report");
                }
            }
        });
    }
    let ctx = Arc::new(HostCtx {
        kwin: kwin.clone(),
        has_kwin,
        rt: rt.handle().clone(),
        gpu: Mutex::new(gpu),
        pid: std::process::id(),
        outputs: Mutex::new(outputs),
        latency_dir: a.latency_dir.clone(),
        pips: Mutex::new(BTreeMap::new()),
    });

    let listen = match (a.listen, &desk) {
        (Some(l), _) => l,
        (None, Some(d)) => SocketAddr::from(([0, 0, 0, 0], d.quic_port())),
        (None, None) => SocketAddr::from(([127, 0, 0, 1], 49200)),
    };
    // Software KVM (`--kvm`): the controller task owns the portal session; sessions announce its
    // state and hand it the peer's events.
    let kvm_status = Arc::new(crate::kvm_link::KvmStatus::default());
    let mut kvm_task = None;
    if a.kvm {
        let _g = rt.enter();
        kvm_task = Some(crate::kvm_linux::spawn(
            kwin.clone(),
            kvm_status.clone(),
            !a.no_clipboard,
        ));
    }
    {
        let _g = rt.enter();
        // Control socket.
        let ctl = control::bind()?;
        let (reg1, proxy1, kwin1) = (reg.clone(), proxy.clone(), kwin.clone());
        let kvm1 = kvm_status.clone();
        let deliver = move |inc: Incoming| {
            if inc.req.is_desk() {
                crate::desk::dispatch(inc);
            } else if matches!(inc.req, Request::Status) {
                let (reg, kwin, kvm) = (reg1.clone(), kwin1.clone(), kvm1.clone());
                tokio::spawn(async move {
                    let v = status(&reg, &kwin, listen, &kvm).await;
                    let _ = inc.reply.send(v);
                });
            } else if let Request::Teleport {
                title,
                pid,
                park,
                peer,
            } = inc.req
            {
                tokio::spawn(async move {
                    let v = crate::linux_origin::start_teleport(title, pid, park, peer).await;
                    let _ = inc.reply.send(v);
                });
            } else {
                let v = handle_request(inc.req, &reg1, &proxy1);
                let _ = inc.reply.send(v);
            }
        };
        rt.spawn(control::serve(ctl, deliver, |_: &Request, _: &Value| {}));
        // Debug endpoint: `windowbridge input` / `pip-size`.
        let vctl = control::bind_viewer()?;
        let (reg_v, proxy_v) = (reg.clone(), proxy.clone());
        rt.spawn(control::serve_viewer(
            vctl,
            move |inc: Incoming<ViewerRequest>| handle_viewer_request(inc, &reg_v, &proxy_v),
        ));
        // Stats socket: the newest lease's stats (an empty snapshot before the first lease),
        // plus every live lease's own counters (`lease_stats`, M7).
        let reg2 = reg.clone();
        let idle = Arc::new(AppStats::new("viewer"));
        rt.spawn(async move {
            stats::serve_with("viewer", move || {
                let (cur, per_lease, sessions) = {
                    let r = lock(&reg2);
                    let per: Vec<Value> = r
                        .live
                        .values()
                        .filter(|s| s.state == "lease")
                        .map(|s| {
                            let mut v = lease_summary(&s.stats);
                            v["slot"] = s.slot.into();
                            v
                        })
                        .collect();
                    (r.current.clone(), per, r.live.len())
                };
                let mut v = cur.unwrap_or_else(|| idle.clone()).snapshot();
                if let Some(o) = v.as_object_mut() {
                    o.insert("agent_pid".into(), std::process::id().into());
                    o.insert("sessions".into(), sessions.into());
                    o.insert("leases_live".into(), per_lease.len().into());
                    o.insert("lease_stats".into(), per_lease.into());
                }
                v
            })
            .await
        });
        // Listener.
        let listener = match &desk {
            Some(d) => wb_net::listen_with_pairing(listen, &id, pins, d.gate()),
            None => wb_net::listen(listen, &id, pins),
        }
        .with_context(|| format!("QUIC listen on {listen}"))?;
        let bound = listener.local_addr()?;
        if let Some(d) = &desk {
            d.start_background(rt.handle());
        }
        rt.spawn(accept_loop(
            listener,
            id,
            reg.clone(),
            proxy.clone(),
            video_caps,
            max_video,
        ));
        // Signals: end every lease cleanly.
        let proxy3 = proxy.clone();
        rt.spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            let (Ok(mut term), Ok(mut int), Ok(mut hup)) = (
                signal(SignalKind::terminate()),
                signal(SignalKind::interrupt()),
                signal(SignalKind::hangup()),
            ) else {
                warn!("signal handlers unavailable");
                return;
            };
            let name = tokio::select! {
                _ = term.recv() => "SIGTERM",
                _ = int.recv() => "SIGINT",
                _ = hup.recv() => "SIGHUP",
            };
            let _ = crate::linux_origin::return_outbound(None, true, EndReason::Shutdown);
            let _ = lock(&proxy3).send_event(AgentEv::Shutdown(name.into()));
        });
        info!(%bound, startup_ms = t_start.elapsed().as_millis() as u64, "agent (viewer role) listening");
        emit(json!({"event": "listening", "addr": bound.to_string(), "pid": std::process::id()}));
    }

    let mut mux = Mux {
        apps: HashMap::new(),
        reg,
        ctx,
        shutdown_at: None,
    };
    let res = event_loop
        .run_app(&mut mux)
        .map_err(|e| anyhow!("event loop: {e}"));
    drop(mux);
    // Ensure every outbound Linux X11 lease is unparked cleanly before shutting down Tokio.
    let _ = crate::linux_origin::return_outbound(None, true, EndReason::Shutdown);
    let drain_deadline = Instant::now() + Duration::from_secs(2);
    while crate::linux_origin::has_active_outbound_leases() && Instant::now() < drain_deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    crate::linux_origin::startup_sweep();
    if let Some((handle, stop)) = kvm_task {
        // Release anything the peer still holds and close the portal session.
        let _ = stop.send(());
        let _ = rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), handle).await });
    }
    if !a.no_hotkey && crate::kvm_x11::backend() == crate::kvm_x11::Backend::X11 {
        crate::kvm_x11::remove_hotkeys();
    } else if !a.no_hotkey {
        match rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), kwin.remove_shortcuts()).await
        }) {
            Ok(Ok(())) => info!("shortcuts script unloaded"),
            Ok(Err(e)) => warn!("unloading the shortcuts script: {e:#}"),
            Err(_) => warn!("unloading the shortcuts script timed out"),
        }
    }
    let _ = std::fs::remove_file(control::socket_path());
    let _ = std::fs::remove_file(control::viewer_socket_path());
    let _ = std::fs::remove_file(stats::unix_path("viewer"));
    rt.shutdown_timeout(Duration::from_millis(300));
    info!("agent exited");
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(name: &str, x: i32, w: i32) -> OutputInfo {
        OutputInfo {
            name: name.into(),
            geometry: Rect::new(x, 0, w, 1440),
            work_area: Rect::new(x, 0, w, 1410),
            scale: 1.0,
        }
    }

    #[test]
    fn output_facing_the_origin() {
        let outs = [out("A", 0, 1920), out("B", 1920, 3440)];
        assert_eq!(pick_output(&outs, Edge::Right).unwrap().name, "B");
        assert_eq!(pick_output(&outs, Edge::Left).unwrap().name, "A");
        assert!(pick_output(&[], Edge::Right).is_none());
    }

    fn cand(lease: u64, t: u64) -> HotCand {
        HotCand {
            app_id: pip_app_id(lease),
            spawn_us: t,
        }
    }

    #[test]
    fn hotkey_picks_the_active_pip_else_newest() {
        let c = [cand(0xa, 10), cand(0xb, 20)];
        let a = pip_app_id(0xa);
        // The active window is the older PiP (matched by resourceClass or desktopFileName).
        assert_eq!(pick_hotkey_lease(Some((7, &a, "")), 7, &c), Some(0));
        assert_eq!(pick_hotkey_lease(Some((7, "", &a)), 7, &c), Some(0));
        // Other app / other pid / the bare prefix / no active window: the newest lease.
        assert_eq!(pick_hotkey_lease(Some((7, "firefox", "")), 7, &c), Some(1));
        assert_eq!(pick_hotkey_lease(Some((8, &a, &a)), 7, &c), Some(1));
        assert_eq!(
            pick_hotkey_lease(
                Some((7, wb_render::PIP_APP_ID, wb_render::PIP_APP_ID)),
                7,
                &c
            ),
            Some(1)
        );
        assert_eq!(pick_hotkey_lease(None, 7, &c), Some(1));
        assert_eq!(pick_hotkey_lease(None, 7, &[]), None);
    }

    #[test]
    fn selectors_are_unique_per_lease_even_with_equal_captions() {
        let a = pip_selector(42, 1, pip_title("New Tab", "win-desk"));
        let b = pip_selector(42, 2, pip_title("New Tab", "win-desk"));
        assert_eq!(a.caption_prefix, b.caption_prefix);
        assert_ne!(a, b);
        assert_ne!(a.resource_class_or_app_id, b.resource_class_or_app_id);
        assert!(a.validate().is_ok() && b.validate().is_ok());
        // An empty title still gives a non-empty caption guard.
        assert!(
            pip_selector(42, 3, pip_title("", "win-desk"))
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn shortcut_plan_follows_layout() {
        let lay = Layout {
            left: None,
            right: Some("win-desk".into()),
        };
        let p = shortcut_plan(&lay, "win+shift+alt").unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].name, "WindowBridgeReturnRight");
        assert_eq!(p[0].keys, "Meta+Alt+Shift+Right");
        assert_eq!(
            shortcut_plan(&Layout::default(), "ctrl+alt").unwrap()[0].arrow,
            "Right"
        );
        assert!(shortcut_plan(&lay, "bogus").is_err());
    }

    #[test]
    fn shortcut_plan_has_return_and_pull() {
        let right = Layout {
            left: None,
            right: Some("win-desk".into()),
        };
        let p = shortcut_plan(&right, "win+shift+alt").unwrap();
        let names: Vec<(&str, &str, &str)> = p
            .iter()
            .map(|s| (s.name.as_str(), s.keys.as_str(), s.action.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("WindowBridgeReturnRight", "Meta+Alt+Shift+Right", "return"),
                (
                    "WindowBridgeTeleportLeft",
                    "Meta+Alt+Shift+Left",
                    "teleport"
                ),
            ]
        );
        let left = Layout {
            left: Some("win-desk".into()),
            right: None,
        };
        let p = shortcut_plan(&left, "ctrl+alt").unwrap();
        assert_eq!(p[0].name, "WindowBridgeReturnLeft");
        assert_eq!(p[1].name, "WindowBridgeTeleportRight");
        assert_eq!(p[1].keys, "Ctrl+Alt+Right");
        // No layout: PC-Tim is assumed on the right.
        assert_eq!(
            shortcut_plan(&Layout::default(), "ctrl+alt").unwrap().len(),
            2
        );
        // Peers on both sides: the arrows collide, returns win.
        let both = Layout {
            left: Some("a".into()),
            right: Some("b".into()),
        };
        assert!(
            shortcut_plan(&both, "ctrl+alt")
                .unwrap()
                .iter()
                .all(|s| s.action == "return")
        );
    }

    #[test]
    fn pull_target_picks_the_idle_peer_on_that_side() {
        let c = |slot, peer: Option<&str>, has_lease| PullCand {
            slot,
            peer: peer.map(str::to_owned),
            has_lease,
        };
        let cands = [
            c(1, Some("win-desk"), true),
            c(2, Some("win-desk"), false),
            c(3, Some("other"), false),
        ];
        assert_eq!(pull_target(&cands, Some("WIN-DESK")), PullTarget::Send(2));
        // Two idle sessions (a stale one of a restarted origin): the newest wins.
        let two = [c(5, Some("win-desk"), false), c(6, Some("win-desk"), false)];
        assert_eq!(pull_target(&two, Some("win-desk")), PullTarget::Send(6));
        // M7: the peer already shows PiPs and has no idle session (at its cap, or the next
        // connection is still being dialled): ask through the newest one; the origin decides.
        assert_eq!(
            pull_target(
                &[c(1, Some("win-desk"), true), c(3, Some("win-desk"), true)],
                Some("win-desk")
            ),
            PullTarget::Send(3)
        );
        // An idle session wins even when it is older.
        assert_eq!(
            pull_target(
                &[c(1, Some("win-desk"), false), c(3, Some("win-desk"), true)],
                Some("win-desk")
            ),
            PullTarget::Send(1)
        );
        assert_eq!(
            pull_target(&cands[2..], Some("win-desk")),
            PullTarget::NoPeer
        );
        assert_eq!(pull_target(&[], Some("win-desk")), PullTarget::NoPeer);
        assert_eq!(pull_target(&[c(4, None, false)], None), PullTarget::Send(4));
        assert_eq!(
            pull_target(&[c(4, None, false)], Some("win-desk")),
            PullTarget::NoPeer
        );
    }

    #[test]
    fn lease_ids_are_hex() {
        assert_eq!(parse_lease("00000000000000ff"), Some(255));
        assert_eq!(parse_lease("xyz"), None);
    }

    #[test]
    fn parse_pip_drag_lease_id_accepts_case_and_desktop_suffix() {
        assert_eq!(
            parse_pip_drag_lease_id("io.windowbridge.pip.lease_00000000000000ab"),
            Some(0xab)
        );
        assert_eq!(
            parse_pip_drag_lease_id("IO.WindowBridge.PiP.Lease_00000000000000AB.desktop"),
            Some(0xab)
        );
        assert_eq!(parse_pip_drag_lease_id("org.kde.konsole"), None);
        assert_eq!(
            parse_pip_drag_lease_id("io.windowbridge.pip.lease_nothex"),
            None
        );
    }

    #[test]
    fn live_pip_xids_and_on_pip_drag_handle_active_leases_only() {
        let mut reg = Registry::default();
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let stats1 = Arc::new(AppStats::new("viewer"));
        stats1.set_extra("x11_xid", json!(0x4200u64));
        reg.live.insert(
            1,
            SessionRec {
                slot: 1,
                peer_addr: "192.0.2.10:49200".into(),
                stats: stats1,
                cmd_tx: tx1,
                accepted_us: 1,
                lease_id: Some(0xab),
                edge: Edge::Right,
                title: Some("Notepad".into()),
                origin: Some("win-desk".into()),
                process: Some("notepad.exe".into()),
                spawn_us: 2,
                state: "lease",
                end_reason: None,
                ended_us: 0,
                hud: None,
            },
        );
        let (tx2, _rx2) = mpsc::unbounded_channel();
        let stats2 = Arc::new(AppStats::new("viewer"));
        stats2.set_extra("x11_xid", json!(0x9999u64));
        reg.live.insert(
            2,
            SessionRec {
                slot: 2,
                peer_addr: "192.0.2.10:49201".into(),
                stats: stats2,
                cmd_tx: tx2,
                accepted_us: 1,
                lease_id: Some(0xcd),
                edge: Edge::Right,
                title: None,
                origin: None,
                process: None,
                spawn_us: 0,
                state: "connected",
                end_reason: None,
                ended_us: 0,
                hud: None,
            },
        );
        assert_eq!(live_pip_xids_in(&reg), vec![0x4200]);
        assert_eq!(pip_return_info_in(&reg, 0x4200), Some((0xab, Edge::Right)));
        assert_eq!(pip_return_info_in(&reg, 0x9999), None);

        let m = Mutex::new(reg);
        // Vertical slide along docked right edge must NOT return the lease.
        on_pip_drag(
            &m,
            &json!({
                "appId": "IO.WindowBridge.PiP.Lease_00000000000000AB.desktop",
                "old": [2480, 100, 960, 540],
                "cur": [2480, 300, 960, 540],
                "cursor": [3436, 320],
                "desktop": [0, 0, 3440, 1440],
            }),
        );
        assert!(rx1.try_recv().is_err());

        // Pushing flush against right edge with mixed-case .desktop appId MUST return the lease.
        on_pip_drag(
            &m,
            &json!({
                "appId": "IO.WindowBridge.PiP.Lease_00000000000000AB.desktop",
                "old": [2200, 200, 960, 540],
                "cur": [2480, 200, 960, 540],
                "cursor": [3438, 220],
                "desktop": [0, 0, 3440, 1440],
            }),
        );
        assert!(matches!(
            rx1.try_recv(),
            Ok(Cmd::Close(EndReason::UserReturn))
        ));
    }

    #[test]
    fn parses_systemd_display_environment() {
        let env = "\
PATH=/usr/local/bin:/usr/bin
DISPLAY=:0
XAUTHORITY=/home/user/.Xauthority
XDG_SESSION_TYPE=x11
UNRELATED=123
EMPTY=
";
        let got = parse_systemd_env(env);
        assert_eq!(
            got,
            vec![
                ("DISPLAY".into(), ":0".into()),
                ("XAUTHORITY".into(), "/home/user/.Xauthority".into()),
                ("XDG_SESSION_TYPE".into(), "x11".into()),
            ]
        );
    }
}

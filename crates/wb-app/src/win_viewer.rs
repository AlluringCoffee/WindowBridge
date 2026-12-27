//! Phase 4: Embedded Windows viewer (`WinHost` + `winit` off-main-thread multiplexer).
//!
//! When another Windows (or Linux) computer sends `Control::WindowSpawn` to this Windows agent,
//! this module hosts one or more DX12 + NV12 picture-in-picture windows on a dedicated
//! `"wb-win-viewer"` `winit` thread (`EventLoopBuilderExtWindows::with_any_thread(true)`), places
//! them against the monitor edge facing the origin inside `rcWork`, cascades multiple PiPs so
//! they never overlap, keeps them `HWND_TOPMOST` without stealing focus (`SWP_NOACTIVATE`), and
//! hands focus back to the pre-spawn foreground window if Windows activated the new PiP.

use crate::common::now_us;
use crate::control::{Incoming, ViewerRequest};
use crate::stats::AppStats;
use crate::viewer::{self, App, Cmd, DebugCmd, PipHost, SessionEnd, Shared, SpawnInfo, UserEvent};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tracing::{error, info, warn};
use wb_core::journal::ScreenRect;
use wb_proto::{Control, Edge, EndReason};
use wb_render::{
    BAR_LOGICAL_PX, Gpu, MonitorRect, Pip, PipConfig, Placement, cascade, pip_app_id,
    placement_in_work_area,
};
use wb_win32::park::MonitorInfo;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::platform::windows::EventLoopBuilderExtWindows;
use winit::window::WindowId;

const HISTORY: usize = 16;
const FOCUS_RECHECK: [Duration; 2] = [Duration::from_millis(100), Duration::from_millis(250)];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn mon_rect(r: ScreenRect) -> MonitorRect {
    MonitorRect {
        x: r.x,
        y: r.y,
        w: r.w.max(1) as u32,
        h: r.h.max(1) as u32,
    }
}

/// Select the monitor whose edge faces the origin (`Left`, `Right`, `Top`, `Bottom`).
fn pick_monitor(outs: &[MonitorInfo], edge: Edge) -> Option<MonitorInfo> {
    match edge {
        Edge::Left => outs.iter().min_by_key(|m| m.work_area.x).copied(),
        Edge::Right => outs
            .iter()
            .max_by_key(|m| m.work_area.x.saturating_add(m.work_area.w))
            .copied(),
        Edge::Top => outs.iter().min_by_key(|m| m.work_area.y).copied(),
        Edge::Bottom => outs
            .iter()
            .max_by_key(|m| m.work_area.y.saturating_add(m.work_area.h))
            .copied(),
    }
}

enum WinViewerEv {
    Open {
        slot: u64,
        sh: Arc<Shared>,
        cmd_tx: mpsc::UnboundedSender<Cmd>,
    },
    Session {
        slot: u64,
        ev: UserEvent,
    },
    CloseAll(EndReason),
}

struct PipRec {
    hwnd: Option<u64>,
    edge: Edge,
}

struct PendingPlace {
    placed: Placement,
    prev_fg: Option<u64>,
    prev_is_pip: bool,
}

struct HostCtx {
    gpu: Mutex<Option<Arc<Gpu>>>,
    rt: tokio::runtime::Handle,
    pips: Mutex<BTreeMap<u64, PipRec>>,
}

struct WinHost {
    ctx: Arc<HostCtx>,
    stats: Arc<AppStats>,
    lease: Option<u64>,
    hwnd: Option<u64>,
    edge: Edge,
    pending: Option<PendingPlace>,
}

impl Drop for WinHost {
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

impl PipHost for WinHost {
    fn gpu(&self) -> Option<Arc<Gpu>> {
        let mut g = lock(&self.ctx.gpu);
        if g.is_none()
            && let Ok(new_g) = Gpu::new()
        {
            info!(adapter = %new_g.adapter_name(), "Windows embedded viewer lazy GPU ready");
            *g = Some(Arc::new(new_g));
        }
        g.clone()
    }

    fn prepare(&mut self, s: &SpawnInfo, cfg: &mut PipConfig) {
        cfg.app_id = Some(pip_app_id(s.lease_id));
        self.edge = s.edge;
        let prev_fg = wb_win32::hooks::foreground_window();
        let (other_hwnds, prev_is_pip) = {
            let mut pips = lock(&self.ctx.pips);
            let hwnds: Vec<u64> = pips.values().filter_map(|r| r.hwnd).collect();
            let is_pip = prev_fg.is_some_and(|fg| hwnds.contains(&fg));
            pips.insert(
                s.lease_id,
                PipRec {
                    hwnd: None,
                    edge: s.edge,
                },
            );
            (hwnds, is_pip)
        };
        self.lease = Some(s.lease_id);

        let mons = wb_win32::park::monitors();
        if let Some(m) = pick_monitor(&mons, s.edge) {
            let scale = f64::from(m.dpi.max(48)) / 96.0;
            let bar_px = (BAR_LOGICAL_PX * scale).round().max(1.0) as u32;
            let work = mon_rect(m.work_area);
            let initial = placement_in_work_area(
                mon_rect(m.geometry),
                work,
                (s.width, s.height),
                s.y_ratio,
                s.edge,
                bar_px,
            );
            let occupied: Vec<Placement> = other_hwnds
                .iter()
                .filter_map(|&h| wb_win32::park::window_rect(h))
                .filter(|r| r.w > 0 && r.h > 0)
                .map(|r| Placement {
                    x: r.x,
                    y: r.y,
                    w: r.w as u32,
                    h: r.h as u32,
                })
                .collect();
            let placed = cascade(initial, &occupied, bar_px, work);
            cfg.physical_rect = Some((placed.x, placed.y, placed.w, placed.h));
            self.pending = Some(PendingPlace {
                placed,
                prev_fg,
                prev_is_pip,
            });
        }
    }

    fn created(&mut self, s: &SpawnInfo, pip: &Pip) {
        let Some(hwnd) = pip.win32_hwnd() else {
            warn!(
                lease_id = format_args!("{:016x}", s.lease_id),
                "created PiP has no Win32 HWND"
            );
            return;
        };
        self.hwnd = Some(hwnd);
        if let Some(rec) = lock(&self.ctx.pips).get_mut(&s.lease_id) {
            rec.hwnd = Some(hwnd);
        }
        let Some(pend) = self.pending.take() else {
            return;
        };
        let p = pend.placed;
        let ok = wb_win32::park::place_topmost_noactivate(hwnd, p.x, p.y, p.w as i32, p.h as i32);
        let mut handed_back = false;
        if wb_win32::hooks::foreground_window() == Some(hwnd)
            && let Some(prev) = pend.prev_fg
            && prev != hwnd
            && (!pend.prev_is_pip || is_pip_live(&self.ctx, prev))
        {
            handed_back = wb_win32::park::activate_window(prev);
        }
        let mut pip_json = json!({
            "placed": ok,
            "backend": "win32",
            "hwnd": hwnd,
            "rect": {"x": p.x, "y": p.y, "width": p.w, "height": p.h},
            "handed_focus_back": handed_back,
        });
        self.stats.set_extra("pip", pip_json.clone());

        let ctx = self.ctx.clone();
        let stats = self.stats.clone();
        let prev_fg = pend.prev_fg;
        let prev_is_pip = pend.prev_is_pip;
        self.ctx.rt.spawn(async move {
            let mut late = Vec::new();
            let mut prev_elapsed = Duration::ZERO;
            for d in FOCUS_RECHECK {
                tokio::time::sleep(d.saturating_sub(prev_elapsed)).await;
                prev_elapsed = d;
                if !wb_win32::park::is_valid_window(hwnd) {
                    return;
                }
                let ours = wb_win32::hooks::foreground_window() == Some(hwnd);
                let mut handed = false;
                if ours
                    && let Some(prev) = prev_fg
                    && prev != hwnd
                    && (!prev_is_pip || is_pip_live(&ctx, prev))
                {
                    handed = wb_win32::park::activate_window(prev);
                }
                late.push(json!({
                    "after_ms": d.as_millis() as u64,
                    "pip_active": ours,
                    "handed_back": handed,
                }));
            }
            pip_json["focus_rechecks"] = Value::Array(late);
            stats.set_extra("pip", pip_json);
        });
    }

    fn resize(&mut self, pip: &Pip, w: u32, h: u32) -> bool {
        let Some(hwnd) = self.hwnd else {
            return false;
        };
        let mons = wb_win32::park::monitors();
        let Some(m) = pick_monitor(&mons, self.edge) else {
            return false;
        };
        let wa = m.work_area;
        let w = (w as i32).clamp(1, wa.w.max(1));
        let h = (h as i32).clamp(1, wa.h.max(1));
        let cur = wb_win32::park::window_rect(hwnd).unwrap_or(wa);
        let x = match self.edge {
            Edge::Left => wa.x,
            Edge::Right => wa.x + wa.w - w,
            Edge::Top | Edge::Bottom => cur.x.clamp(wa.x, (wa.x + wa.w - w).max(wa.x)),
        };
        let y = match self.edge {
            Edge::Top => wa.y,
            Edge::Bottom => wa.y + wa.h - h,
            Edge::Left | Edge::Right => cur.y.clamp(wa.y, (wa.y + wa.h - h).max(wa.y)),
        };
        let ok = wb_win32::park::place_topmost_noactivate(hwnd, x, y, w, h);
        pip.request_size(w as u32, h as u32);
        ok
    }
}

fn is_pip_live(ctx: &HostCtx, hwnd: u64) -> bool {
    lock(&ctx.pips).values().any(|r| r.hwnd == Some(hwnd))
}

fn lease_summary(s: &AppStats) -> Value {
    let ld = |a: &AtomicU64| a.load(Relaxed);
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
        "latency_us_p50": m["latency_us_p50"].clone(),
        "latency_us_p95": m["latency_us_p95"].clone(),
        "latency_samples": ld(&s.latency_samples),
    });
    if let Some(o) = v.as_object_mut() {
        s.video_rx.put_json(o);
    }
    v
}

struct InboundRec {
    slot: u64,
    peer_addr: String,
    stats: Arc<AppStats>,
    cmd_tx: mpsc::UnboundedSender<Cmd>,
    lease_id: u64,
    title: String,
    origin: String,
    process: String,
    spawn_us: u64,
    state: &'static str,
    end_reason: Option<String>,
    ended_us: u64,
    hud: Option<tokio::task::AbortHandle>,
}

impl InboundRec {
    fn json(&self) -> Value {
        let s = &self.stats;
        json!({
            "slot": self.slot,
            "peer_addr": self.peer_addr,
            "state": self.state,
            "lease_id": format!("{:016x}", self.lease_id),
            "title": self.title,
            "origin": self.origin,
            "process": self.process,
            "spawn_us": self.spawn_us,
            "first_present_us": s.first_present_us.load(Relaxed),
            "disconnected_us": s.disconnected_us.load(Relaxed),
            "pip_closed_us": s.pip_closed_us.load(Relaxed),
            "ended_us": self.ended_us,
            "end_reason": self.end_reason,
            "badge": lock(&s.badge).clone(),
            "pip": lock(&s.extra).get("pip").cloned(),
            "pip_chrome": lock(&s.extra).get("pip_chrome").cloned(),
            "stats": lease_summary(s),
        })
    }
}

#[derive(Default)]
struct Registry {
    live: BTreeMap<u64, InboundRec>,
    history: VecDeque<Value>,
    next_slot: u64,
}

impl Registry {
    fn on_event(&mut self, slot: u64, ev: &UserEvent) {
        let Some(r) = self.live.get_mut(&slot) else {
            return;
        };
        match ev {
            UserEvent::Spawn(s) => {
                r.lease_id = s.lease_id;
                r.title = s.title.clone();
                r.origin = s.origin_name.clone();
                r.process = s.process_name.clone();
                r.spawn_us = now_us();
                r.state = "lease";
            }
            UserEvent::Disconnected { reason } => {
                r.state = "disconnected";
                r.end_reason = Some(reason.clone());
            }
            UserEvent::End { reason, .. } if r.state != "disconnected" => {
                r.state = "ended";
                r.end_reason = Some(reason.clone());
            }
            _ => {}
        }
    }

    fn close_lease_id(&self, lease_id: u64, reason: EndReason) -> bool {
        if let Some(rec) = self
            .live
            .values()
            .find(|s| s.lease_id == lease_id && s.state == "lease")
        {
            return rec.cmd_tx.send(Cmd::Close(reason)).is_ok();
        }
        false
    }

    fn finish(&mut self, slot: u64) {
        if let Some(mut r) = self.live.remove(&slot) {
            if let Some(h) = r.hud.take() {
                h.abort();
            }
            r.ended_us = now_us();
            self.history.push_back(r.json());
            while self.history.len() > HISTORY {
                self.history.pop_front();
            }
        }
    }
}

struct WinMux {
    apps: HashMap<u64, App>,
    reg: Arc<Mutex<Registry>>,
    ctx: Arc<HostCtx>,
}

impl WinMux {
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
        }
    }
}

impl ApplicationHandler<WinViewerEv> for WinMux {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: WinViewerEv) {
        match event {
            WinViewerEv::Open { slot, sh, cmd_tx } => {
                let host = WinHost {
                    ctx: self.ctx.clone(),
                    stats: sh.stats.clone(),
                    lease: None,
                    hwnd: None,
                    edge: Edge::Left,
                    pending: None,
                };
                let app = App::with_host(sh, cmd_tx, None, Box::new(host), false);
                self.apps.insert(slot, app);
            }
            WinViewerEv::Session { slot, ev } => {
                if let Some(app) = self.apps.get_mut(&slot) {
                    app.on_user_event(event_loop, ev);
                }
                self.reap();
            }
            WinViewerEv::CloseAll(reason) => {
                for app in self.apps.values_mut() {
                    app.close(reason);
                }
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
        event_loop.set_control_flow(match wake {
            Some(d) => ControlFlow::WaitUntil(d),
            None => ControlFlow::Wait,
        });
    }
}

struct WinViewerHandle {
    proxy: Mutex<EventLoopProxy<WinViewerEv>>,
    reg: Arc<Mutex<Registry>>,
    ctx: Arc<HostCtx>,
}

static VIEWER: OnceLock<Result<Arc<WinViewerHandle>, String>> = OnceLock::new();

fn ensure_started() -> Result<Arc<WinViewerHandle>> {
    let res = VIEWER.get_or_init(|| {
        let rt = tokio::runtime::Handle::try_current()
            .map_err(|e| format!("tokio runtime required: {e}"))?;
        let (init_tx, init_rx) = oneshot::channel();
        let reg = Arc::new(Mutex::new(Registry::default()));
        let reg_thread = reg.clone();
        let rt_thread = rt.clone();
        std::thread::Builder::new()
            .name("wb-win-viewer".into())
            .spawn(move || {
                wb_win32::set_dpi_aware();
                let mut builder = EventLoop::<WinViewerEv>::with_user_event();
                builder.with_any_thread(true);
                let event_loop = match builder.build() {
                    Ok(el) => el,
                    Err(e) => {
                        let _ = init_tx.send(Err(format!("build winit event loop: {e}")));
                        return;
                    }
                };
                event_loop.set_control_flow(ControlFlow::Wait);
                let gpu = if std::env::var_os("WB_GPU_WARMUP").is_some_and(|v| v == "1") {
                    match Gpu::new() {
                        Ok(g) => {
                            info!(
                                adapter = %g.adapter_name(),
                                "Windows embedded viewer GPU ready"
                            );
                            Some(Arc::new(g))
                        }
                        Err(e) => {
                            warn!("Windows viewer GPU warmup failed (will retry per window): {e}");
                            None
                        }
                    }
                } else {
                    None
                };
                let ctx = Arc::new(HostCtx {
                    gpu: Mutex::new(gpu),
                    rt: rt_thread,
                    pips: Mutex::new(BTreeMap::new()),
                });
                let handle = Arc::new(WinViewerHandle {
                    proxy: Mutex::new(event_loop.create_proxy()),
                    reg: reg_thread.clone(),
                    ctx: ctx.clone(),
                });
                let _ = init_tx.send(Ok(handle));
                let mut mux = WinMux {
                    apps: HashMap::new(),
                    reg: reg_thread,
                    ctx,
                };
                if let Err(e) = event_loop.run_app(&mut mux) {
                    error!("Windows embedded viewer loop exited: {e}");
                }
            })
            .map_err(|e| format!("spawn wb-win-viewer thread: {e}"))?;

        let handle = init_rx
            .blocking_recv()
            .map_err(|_| "wb-win-viewer thread exited before init".to_owned())??;

        // Also expose the viewer debug pipe (`windowbridge input` / `pip-size` / `video-pixels`)
        // when no standalone viewer already bound it.
        match crate::control::bind_viewer() {
            Ok(ctl) => {
                let h = handle.clone();
                rt.spawn(crate::control::serve_viewer(
                    ctl,
                    move |inc: Incoming<ViewerRequest>| {
                        dispatch_debug(&h, inc);
                    },
                ));
            }
            Err(e) => warn!("Windows embedded viewer debug pipe unavailable: {e:#}"),
        }

        Ok(handle)
    });

    match res {
        Ok(h) => Ok(h.clone()),
        Err(e) => anyhow::bail!("{e}"),
    }
}

fn dispatch_debug(h: &WinViewerHandle, inc: Incoming<ViewerRequest>) {
    let want_lease = match &inc.req {
        ViewerRequest::Input { lease, .. }
        | ViewerRequest::PipSize { lease, .. }
        | ViewerRequest::PipResize { lease, .. }
        | ViewerRequest::VideoPixels { lease, .. } => lease.clone(),
    };
    let slot = {
        let r = lock(&h.reg);
        match want_lease {
            Some(ref hex) => match u64::from_str_radix(hex.trim(), 16) {
                Ok(id) => r
                    .live
                    .values()
                    .find(|s| s.lease_id == id && s.state == "lease")
                    .map(|s| s.slot),
                Err(_) => None,
            },
            None => r
                .live
                .values()
                .filter(|s| s.state == "lease")
                .max_by_key(|s| s.spawn_us)
                .map(|s| s.slot),
        }
    };
    match slot {
        Some(slot) => {
            let _ = lock(&h.proxy).send_event(WinViewerEv::Session {
                slot,
                ev: UserEvent::Debug(DebugCmd {
                    req: inc.req,
                    reply: inc.reply,
                }),
            });
        }
        None => {
            let _ = inc
                .reply
                .send(json!({"ok": false, "error": "no matching live Windows PiP"}));
        }
    }
}

/// Host an inbound `WindowSpawn` lease on this Windows machine until either side ends it or the
/// connection drops.
pub async fn run_inbound_lease(
    spawn: SpawnInfo,
    peer_addr: String,
    conn: quinn::Connection,
    ctl_tx: mpsc::UnboundedSender<Control>,
    in_rx: &mut mpsc::UnboundedReceiver<Result<Control>>,
    video_enabled: bool,
    on_extra_ctl: impl FnMut(Control),
) -> Result<SessionEnd> {
    let h = tokio::task::spawn_blocking(ensure_started)
        .await
        .context("join viewer init")??;
    let stats = Arc::new(AppStats::new("viewer"));
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let slot = {
        let mut r = lock(&h.reg);
        r.next_slot += 1;
        r.next_slot
    };
    let sh = {
        let h_ev = h.clone();
        Shared::with_sink(stats.clone(), move |ev| {
            lock(&h_ev.reg).on_event(slot, &ev);
            let _ = lock(&h_ev.proxy).send_event(WinViewerEv::Session { slot, ev });
        })
    };
    let hud = tokio::spawn(viewer::hud_task(sh.clone())).abort_handle();
    lock(&h.reg).live.insert(
        slot,
        InboundRec {
            slot,
            peer_addr,
            stats,
            cmd_tx: cmd_tx.clone(),
            lease_id: spawn.lease_id,
            title: spawn.title.clone(),
            origin: spawn.origin_name.clone(),
            process: spawn.process_name.clone(),
            spawn_us: now_us(),
            state: "lease",
            end_reason: None,
            ended_us: 0,
            hud: Some(hud),
        },
    );
    let _ = lock(&h.proxy).send_event(WinViewerEv::Open {
        slot,
        sh: sh.clone(),
        cmd_tx,
    });
    let res = viewer::run_spawned_lease(
        sh.clone(),
        spawn,
        conn,
        ctl_tx,
        in_rx,
        cmd_rx,
        video_enabled,
        on_extra_ctl,
    )
    .await;
    let ev = match &res {
        SessionEnd::Ended(reason) => UserEvent::End {
            reason: reason.clone(),
            ok: true,
        },
        SessionEnd::Lost(reason) => UserEvent::Disconnected {
            reason: reason.clone(),
        },
    };
    sh.send(ev);
    Ok(res)
}

/// Run an inbound multiplexed viewer lease on Windows (`Capabilities::MUX_LEASES`).
pub async fn run_mux_inbound_lease(
    mux: wb_net::MuxLease,
    peer_addr: String,
    conn: quinn::Connection,
    dgram_rx: mpsc::UnboundedReceiver<Control>,
    video_caps: wb_proto::Capabilities,
) -> Result<SessionEnd> {
    let h = tokio::task::spawn_blocking(ensure_started)
        .await
        .context("join viewer init")??;
    let stats = Arc::new(AppStats::new("viewer"));
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let slot = {
        let mut r = lock(&h.reg);
        r.next_slot += 1;
        r.next_slot
    };
    let sh = {
        let h_ev = h.clone();
        Shared::with_sink(stats.clone(), move |ev| {
            lock(&h_ev.reg).on_event(slot, &ev);
            let _ = lock(&h_ev.proxy).send_event(WinViewerEv::Session { slot, ev });
        })
    };
    let hud = tokio::spawn(viewer::hud_task(sh.clone())).abort_handle();
    lock(&h.reg).live.insert(
        slot,
        InboundRec {
            slot,
            peer_addr,
            stats,
            cmd_tx: cmd_tx.clone(),
            lease_id: mux.lease_id,
            title: String::new(),
            origin: String::new(),
            process: String::new(),
            spawn_us: now_us(),
            state: "connected",
            end_reason: None,
            ended_us: 0,
            hud: Some(hud),
        },
    );
    let _ = lock(&h.proxy).send_event(WinViewerEv::Open {
        slot,
        sh: sh.clone(),
        cmd_tx,
    });
    let opts = viewer::SessionOptions {
        video: video_caps,
        ..viewer::SessionOptions::default()
    };
    let res = viewer::run_mux_lease(sh.clone(), conn, mux, cmd_rx, dgram_rx, opts).await;
    let ev = match &res {
        Ok(SessionEnd::Ended(reason)) => UserEvent::End {
            reason: reason.clone(),
            ok: true,
        },
        Ok(SessionEnd::Lost(reason)) => UserEvent::Disconnected {
            reason: reason.clone(),
        },
        Err(e) => UserEvent::End {
            reason: format!("{e:#}"),
            ok: true,
        },
    };
    sh.send(ev);
    res
}

/// Does `hwnd` belong to one of our own live PiP windows? Used so the origin never teleports a PiP
/// window back out into an infinite mirror loop.
pub fn is_our_pip(hwnd: u64) -> bool {
    let Some(Ok(h)) = VIEWER.get() else {
        return false;
    };
    is_pip_live(&h.ctx, hwnd)
}

/// If `hwnd` is one of our live PiP windows, return its `(lease_id, home_edge)` so dragging it
/// back across `home_edge` can return the window to its home PC.
pub fn pip_info_for_hwnd(hwnd: u64) -> Option<(u64, Edge)> {
    let Some(Ok(h)) = VIEWER.get() else {
        return None;
    };
    lock(&h.ctx.pips)
        .iter()
        .find(|(_, rec)| rec.hwnd == Some(hwnd))
        .map(|(&lease_id, rec)| (lease_id, rec.edge))
}

/// Return a specific inbound PiP lease by numeric id (`true` if found).
pub fn return_lease_id(lease_id: u64) -> bool {
    let Some(Ok(h)) = VIEWER.get() else {
        return false;
    };
    lock(&h.reg).close_lease_id(lease_id, EndReason::UserReturn)
}

/// Return a specific inbound PiP lease (`true` if found).
pub fn return_lease(lease_hex: &str) -> bool {
    let Ok(id) = u64::from_str_radix(lease_hex.trim(), 16) else {
        return false;
    };
    return_lease_id(id)
}

/// Return the focused Windows PiP if one has focus, otherwise the newest inbound PiP.
pub fn return_focused_or_newest() -> Option<String> {
    let Some(Ok(h)) = VIEWER.get() else {
        return None;
    };
    let fg = wb_win32::hooks::foreground_window();
    let fg_lease = fg.and_then(|w| {
        lock(&h.ctx.pips)
            .iter()
            .find(|(_, rec)| rec.hwnd == Some(w))
            .map(|(l, _)| *l)
    });
    let r = lock(&h.reg);
    let target = fg_lease
        .and_then(|lid| {
            r.live
                .values()
                .find(|s| s.lease_id == lid && s.state == "lease")
        })
        .or_else(|| {
            r.live
                .values()
                .filter(|s| s.state == "lease")
                .max_by_key(|s| s.spawn_us)
        })?;
    let hex = format!("{:016x}", target.lease_id);
    target
        .cmd_tx
        .send(Cmd::Close(EndReason::UserReturn))
        .ok()
        .map(|()| hex)
}

/// Close every live inbound PiP with `reason`, returning how many were signalled.
pub fn return_all(reason: EndReason) -> usize {
    let Some(Ok(h)) = VIEWER.get() else {
        return 0;
    };
    let count = {
        let r = lock(&h.reg);
        let mut n = 0usize;
        for s in r.live.values().filter(|s| s.state == "lease") {
            if s.cmd_tx.send(Cmd::Close(reason)).is_ok() {
                n += 1;
            }
        }
        n
    };
    let _ = lock(&h.proxy).send_event(WinViewerEv::CloseAll(reason));
    count
}

/// Live + historical inbound PiP sessions for `windowbridge status`.
pub fn sessions_json() -> Value {
    let Some(Ok(h)) = VIEWER.get() else {
        return json!({"live": [], "history": []});
    };
    let r = lock(&h.reg);
    let live: Vec<Value> = r.live.values().map(InboundRec::json).collect();
    let history: Vec<Value> = r.history.iter().cloned().collect();
    json!({"live": live, "history": history})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_mon(x: i32, y: i32, w: i32, h: i32) -> MonitorInfo {
        let r = ScreenRect::new(x, y, w, h);
        MonitorInfo {
            geometry: r,
            work_area: ScreenRect::new(x, y, w, h - 48),
            dpi: 96,
        }
    }

    #[test]
    fn pick_monitor_selects_edge_facing_origin() {
        let mons = vec![
            mk_mon(-1920, 0, 1920, 1080),
            mk_mon(0, 0, 3840, 2160),
            mk_mon(0, -1440, 2560, 1440),
        ];
        assert_eq!(pick_monitor(&mons, Edge::Left).unwrap().geometry.x, -1920);
        assert_eq!(pick_monitor(&mons, Edge::Right).unwrap().geometry.w, 3840);
        assert_eq!(pick_monitor(&mons, Edge::Top).unwrap().geometry.y, -1440);
        assert_eq!(pick_monitor(&mons, Edge::Bottom).unwrap().geometry.h, 2160);
    }

    #[test]
    fn cascade_avoids_overlapping_existing_windows_pips() {
        let m = mk_mon(0, 0, 3840, 2160);
        let work = mon_rect(m.work_area);
        let first = placement_in_work_area(
            mon_rect(m.geometry),
            work,
            (1920, 1080),
            0.5,
            Edge::Left,
            32,
        );
        let second = cascade(first, &[first], 32, work);
        assert_ne!((first.x, first.y), (second.x, second.y));
        assert!(second.y >= work.y);
        assert!(second.y + second.h as i32 <= work.y + work.h as i32);
    }

    #[test]
    fn mux_inbound_record_transitions_to_lease_on_spawn_and_returns_by_id() {
        let mut reg = Registry::default();
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        reg.live.insert(
            1,
            InboundRec {
                slot: 1,
                peer_addr: "192.0.2.20:49200".into(),
                stats: Arc::new(AppStats::new("viewer")),
                cmd_tx,
                lease_id: 0xfeed_beef,
                title: String::new(),
                origin: String::new(),
                process: String::new(),
                spawn_us: 0,
                state: "connected",
                end_reason: None,
                ended_us: 0,
                hud: None,
            },
        );
        assert!(
            !reg.close_lease_id(0xfeed_beef, EndReason::UserReturn),
            "pre-spawn connected slot must not be treated as an active lease"
        );
        reg.on_event(
            1,
            &UserEvent::Spawn(SpawnInfo {
                lease_id: 0xfeed_beef,
                origin_name: "linux-desk".into(),
                origin_os: wb_proto::Os::Linux,
                process_name: "mousepad".into(),
                title: "Notes".into(),
                width: 800,
                height: 600,
                y_ratio: 0.5,
                edge: Edge::Left,
                view_only: false,
                raw_keys: false,
            }),
        );
        let rec = reg.live.get(&1).unwrap();
        assert_eq!(rec.state, "lease");
        assert_eq!(rec.origin, "linux-desk");
        assert_eq!(rec.process, "mousepad");
        assert_eq!(rec.title, "Notes");
        assert!(rec.spawn_us > 0);
        assert!(reg.close_lease_id(0xfeed_beef, EndReason::UserReturn));
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(Cmd::Close(EndReason::UserReturn))
        ));
    }
}

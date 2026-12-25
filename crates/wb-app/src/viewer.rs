//! `windowbridge viewer`: connect to an origin and show the leased window as a PiP.
//! winit runs on the main thread; tokio (network, heartbeats, HUD rate, stats) on worker
//! threads and talks to winit through `EventLoopProxy` user events.

use crate::common::{
    MsgReader, RateLimit, check_hello, control_kind, emit, fmt_rate, hello, load_trust, now_us,
    write_msg,
};
use crate::control::{ViewerRequest, parse_synth};
use crate::probe::BarcodeProbe;
use crate::stats::{self, AppStats};
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use std::collections::{BTreeMap, VecDeque};
use std::io::{LineWriter, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::Ordering::{Relaxed, SeqCst};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info, warn};
use wb_codec::video::{Nv12Frame, VideoCodec, VideoDecoder, VideoError, is_keyframe};
use wb_core::{ClockOffset, DirtySet, tile_hash};
use wb_net::{Identity, PinSet, Session};
use wb_proto::msg::{InjectOutcome, InputEvent, SpawnFlags, ViewOnlyReason, Why};
use wb_proto::{
    BPP, Capabilities, Control, Edge, EndReason, Frame, FrameMut, FrameRef, Os, TILE, Tile,
    tile_grid,
};
use wb_render::{Gpu, HudState, Pip, PipConfig, PipResponse};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::WindowId;

pub struct ViewerArgs {
    pub connect: SocketAddr,
    /// Listen here instead of dialling `connect` (the agent-dials-out topology: a viewer that
    /// accepts one session and runs it through [`run_session`], as the Linux agent does).
    pub listen: Option<SocketAddr>,
    pub exit_after: Option<f64>,
    pub testbed: Option<PathBuf>,
    pub latency_log: Option<PathBuf>,
    /// `LeaseEnd` reason sent when `exit_after` fires (`UserReturn` exercises the origin's
    /// original-placement restore).
    pub end_reason: EndReason,
    /// Debug: sleep this many ms before applying each received batch (slow-viewer emulation for
    /// the `FrameAck` backpressure check).
    pub debug_apply_delay_ms: u64,
    /// Debug: never send `FrameAck` (A/B evidence for what backpressure prevents).
    pub debug_no_ack: bool,
    /// Disable hardware/software motion video decoding (`--no-video`).
    pub no_video: bool,
}

const HEARTBEAT: Duration = Duration::from_millis(500);
const HUD_TICK: Duration = Duration::from_millis(250);
/// 3 missed origin heartbeats (`03 §4`): counted against `Instant`, not timer ticks.
const PEER_SILENCE: Duration = Duration::from_millis(1500);
/// After the frame stream breaks, how long an in-flight `LeaseEnd` may still arrive.
const LEASE_END_GRACE: Duration = Duration::from_millis(200);
/// `03 §4` / M4: a PiP whose connection was lost closes this long after the loss was detected.
/// Detection is [`PEER_SILENCE`] after the **last packet**, which may arrive just before the origin
/// dies, so `1.5 s + 2.0 s` would land exactly on the 3.5 s bound plus timer jitter (M4 measured
/// 3485 ms). 1.9 s keeps "closed <= 3.5 s after the origin died" with 100 ms of headroom.
pub const DISCONNECT_CLOSE: Duration = Duration::from_millis(1900);
/// A split batch whose remaining parts never arrive is judged after this long.
const VERIFY_GRACE: Duration = Duration::from_secs(2);
/// M7: at most one `KeyframeRequest` per this interval.
const KEYFRAME_REQUEST_MIN: Duration = Duration::from_secs(1);

/// Open a video decoder for `codec` (Linux: FFmpeg NVDEC/VAAPI/DRM/V4L2/software; Windows: Media
/// Foundation H.264/HEVC MFT).
fn open_decoder(codec: VideoCodec) -> Result<Box<dyn VideoDecoder>, VideoError> {
    #[cfg(target_os = "linux")]
    {
        wb_codec::ffmpeg::FfmpegDecoder::new(codec).map(|d| Box::new(d) as Box<dyn VideoDecoder>)
    }
    #[cfg(windows)]
    {
        let pref = std::env::var("WB_VIDEO_DECODER").ok();
        let force_mf = pref
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("mf"));
        let force_nvdec = pref
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("nvdec"));
        if !force_mf {
            match wb_win32::nvdec::NvdecDecoder::new(codec) {
                Ok(d) => return Ok(Box::new(d) as Box<dyn VideoDecoder>),
                Err(e) if force_nvdec => return Err(e),
                Err(_) => {}
            }
        }
        wb_win32::mf::MfDecoder::new(codec).map(|d| Box::new(d) as Box<dyn VideoDecoder>)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Err(VideoError::Unavailable(format!(
            "no {codec:?} decoder on this platform"
        )))
    }
}

/// The `VIDEO_*` capabilities this viewer can advertise (decoder probe per codec), with the
/// backend each would use, for logs.
#[allow(dead_code)]
pub fn probe_decoders() -> (Capabilities, Vec<String>) {
    let mut caps = Capabilities::empty();
    let mut notes = Vec::new();
    for (codec, flag) in [
        (VideoCodec::Hevc, Capabilities::VIDEO_HEVC),
        (VideoCodec::H264, Capabilities::VIDEO_H264),
    ] {
        #[cfg(target_os = "linux")]
        let r = wb_codec::ffmpeg::FfmpegDecoder::probe(codec);
        #[cfg(windows)]
        let r = wb_win32::nvdec::NvdecDecoder::probe(codec)
            .or_else(|_| wb_win32::mf::MfDecoder::probe(codec));
        #[cfg(not(any(target_os = "linux", windows)))]
        let r: Result<&'static str, VideoError> = open_decoder(codec).map(|_| "none");
        match r {
            Ok(backend) => {
                caps |= flag;
                notes.push(format!("{codec:?}: {backend}"));
                if codec == VideoCodec::Hevc && crate::common::allow_chroma_444() {
                    #[cfg(target_os = "linux")]
                    let r444 = wb_codec::ffmpeg::FfmpegDecoder::probe_hevc_444();
                    #[cfg(windows)]
                    let r444 = wb_win32::nvdec::NvdecDecoder::probe_hevc_444();
                    #[cfg(not(any(target_os = "linux", windows)))]
                    let r444: Result<&'static str, VideoError> =
                        Err(VideoError::Unavailable("unsupported".into()));
                    if let Ok(n444) = r444 {
                        caps |= Capabilities::VIDEO_HEVC_444;
                        notes.push(format!("Hevc444: {n444}"));
                    }
                }
            }
            Err(e) => notes.push(format!("{codec:?}: unavailable ({e})")),
        }
    }
    (caps, notes)
}

/// Parse `WB_VIDEO_MAX_SIZE` (`"1920x1080"` or `"1920x1080@60"`).
pub fn parse_video_cap_override(s: &str) -> Option<(u32, u32, u32)> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (dims, fps) = match s.split_once('@') {
        Some((d, f)) => (d, f.trim().parse::<u32>().ok()?.clamp(1, 240)),
        None => (s, 60),
    };
    let (ws, hs) = dims.split_once(['x', 'X'])?;
    let w = ws.trim().parse::<u32>().ok()?;
    let h = hs.trim().parse::<u32>().ok()?;
    (w >= 160 && h >= 120).then_some((w, h, fps))
}

/// Choose the receiver's `Control::VideoCap` (`(max_width, max_height, max_fps)`) for an
/// architecture and `/proc/device-tree/model` string (Phase 5: Pi 4 caps at `1080p60`, Pi 5
/// hardware HEVC allows `4Kp60`, software-only ARM64 caps at `1080p60`).
pub fn video_cap_for_arch_and_model(
    arch: &str,
    dt_model: Option<&str>,
    has_hw_dec: bool,
) -> (u32, u32, u32) {
    let m = dt_model.unwrap_or("").to_ascii_lowercase();
    if m.contains("raspberry pi 4")
        || m.contains("compute module 4")
        || m.contains("pi 400")
        || m.contains("raspberry pi 3")
    {
        return (1920, 1080, 60);
    }
    if m.contains("raspberry pi 5") || m.contains("compute module 5") || m.contains("pi 500") {
        return if has_hw_dec {
            (3840, 2160, 60)
        } else {
            (1920, 1080, 60)
        };
    }
    if matches!(arch, "aarch64" | "arm") {
        return if has_hw_dec {
            (2560, 1440, 60)
        } else {
            (1920, 1080, 60)
        };
    }
    if has_hw_dec {
        (4096, 2304, 60)
    } else {
        (2560, 1440, 60)
    }
}

/// Determine the receiver's `Control::VideoCap` to advertise to origins (`WB_VIDEO_MAX_SIZE`
/// overrides auto-detection).
pub fn detect_video_cap(video_caps: Capabilities, notes: &[String]) -> (u32, u32, u32) {
    if let Ok(ov) = std::env::var("WB_VIDEO_MAX_SIZE")
        && let Some(cap) = parse_video_cap_override(&ov)
    {
        return cap;
    }
    if video_caps.is_empty() {
        return (0, 0, 0);
    }
    let has_hw_dec = notes
        .iter()
        .any(|n| !n.contains("unavailable") && !n.contains(": software") && !n.contains("-sw"));
    let dt_model = std::fs::read_to_string("/proc/device-tree/model")
        .ok()
        .map(|s| s.trim_end_matches('\0').trim().to_owned());
    video_cap_for_arch_and_model(std::env::consts::ARCH, dt_model.as_deref(), has_hw_dec)
}

/// M7: `ViewSize` debounce. The first size goes out at once; a change goes out once the picture
/// kept it for [`ViewSizeDebounce::DELAY`] (a user drag sends one size, not hundreds).
#[derive(Debug, Default)]
pub struct ViewSizeDebounce {
    sent: Option<(u32, u32)>,
    cand: Option<((u32, u32), Instant)>,
}

impl ViewSizeDebounce {
    pub const DELAY: Duration = Duration::from_millis(200);

    /// Feed the current picture size; returns the size to send now (then call
    /// [`mark_sent`](Self::mark_sent) once it went out).
    pub fn update(&mut self, now: Instant, size: (u32, u32)) -> Option<(u32, u32)> {
        if size.0 == 0 || size.1 == 0 {
            return None; // minimised: keep the last size
        }
        if self.sent == Some(size) {
            self.cand = None;
            return None;
        }
        if self.sent.is_none() {
            return Some(size);
        }
        match self.cand {
            Some((c, t)) if c == size => (now >= t + Self::DELAY).then_some(size),
            _ => {
                self.cand = Some((size, now));
                None
            }
        }
    }

    pub fn mark_sent(&mut self, size: (u32, u32)) {
        self.sent = Some(size);
        self.cand = None;
    }

    /// The last size that went out.
    pub fn sent(&self) -> Option<(u32, u32)> {
        self.sent
    }

    /// When [`update`](Self::update) should run again for a pending change.
    pub fn deadline(&self) -> Option<Instant> {
        self.cand.map(|(_, t)| t + Self::DELAY)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The content of a `WindowSpawn` (what a viewer needs to create its PiP).
#[derive(Debug, Clone)]
pub struct SpawnInfo {
    pub lease_id: u64,
    pub origin_name: String,
    pub origin_os: Os,
    pub process_name: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub y_ratio: f32,
    pub edge: Edge,
    /// `SpawnFlags::VIEW_ONLY`: the origin accepts no input for this lease.
    pub view_only: bool,
    /// `SpawnFlags::RAW_KEYS`: send real key down/up for keys with a HID usage.
    pub raw_keys: bool,
}

/// Events from the network side to the winit thread (via `EventLoopProxy`).
#[derive(Debug)]
pub enum UserEvent {
    /// `WindowSpawn` received: create the PiP.
    Spawn(SpawnInfo),
    /// New tiles are in the mirror (coalesced: at most one queued).
    Frame,
    Hud(HudState),
    /// The connection was lost after the lease started: grey out, `DISCONNECTED`, close after
    /// [`DISCONNECT_CLOSE`].
    Disconnected {
        reason: String,
    },
    /// Orderly end (or failure before a PiP existed): close now.
    End {
        reason: String,
        ok: bool,
    },
    /// `Control::WindowGeometry`: the client rect inside the capture (source pixels).
    Geometry {
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    },
    /// The lease is (now) view-only: stop forwarding, show `VIEW-ONLY (reason)`.
    ViewOnly(String),
    /// A debug/harness request (`windowbridge input` / `pip-size`) for the PiP.
    Debug(DebugCmd),
}

/// A [`ViewerRequest`] plus where its JSON answer goes. Handled on the winit thread because it
/// drives the PiP's own mapper and window.
#[derive(Debug)]
pub struct DebugCmd {
    pub req: ViewerRequest,
    pub reply: oneshot::Sender<serde_json::Value>,
}

/// Commands from the winit thread / harness to the session task.
pub enum Cmd {
    Close(EndReason),
    /// Send `Control::TeleportRequest` to the origin (the pull hotkey). M7: also during a lease
    /// (the origin teleports another window, up to its `--max-leases`).
    #[allow(dead_code)]
    TeleportRequest,
    /// Send this control message to the origin (desk mode: `DeskPlacement`).
    #[allow(dead_code)]
    Send(Control),
}

/// CPU mirror of the origin's window plus what changed since the last upload.
struct Mirror {
    w: u32,
    h: u32,
    data: Vec<u8>,
    dirty: DirtySet,
    full: bool,
    applied_seq: u64,
    /// Origin wall-clock µs of the capture that produced the newest applied batch.
    capture_us: u64,
    /// Wall-clock µs when the newest batch was applied here.
    applied_us: u64,
    /// M7: the newest decoded video picture not uploaded yet (latest wins).
    video: Option<Nv12Frame>,
    /// M7: the PiP shows video: from the first decoded picture until the settle batch (or a
    /// resize) is applied; the mirror keeps receiving tiles underneath.
    show_video: bool,
    /// Origin capture µs / local decode-done µs of `video`.
    video_capture_us: u64,
    video_applied_us: u64,
}

impl Mirror {
    fn new() -> Self {
        Mirror {
            w: 0,
            h: 0,
            data: Vec::new(),
            dirty: DirtySet::default(),
            full: true,
            applied_seq: 0,
            capture_us: 0,
            applied_us: 0,
            video: None,
            show_video: false,
            video_capture_us: 0,
            video_applied_us: 0,
        }
    }

    fn realloc(&mut self, w: u32, h: u32) {
        self.w = w;
        self.h = h;
        self.data = vec![0; w as usize * h as usize * BPP];
        self.dirty = DirtySet::for_size(w, h);
        self.full = true;
        // A new source size: the complete batch that follows is the picture.
        self.show_tiles();
    }

    /// A decoded video picture: show video from now on.
    fn put_video(&mut self, pic: Nv12Frame, capture_us: u64) {
        if let Some(old) = self.video.replace(pic) {
            wb_codec::video::recycle_nv12_planes(old.y, old.uv);
        }
        self.show_video = true;
        self.video_capture_us = capture_us;
        self.video_applied_us = now_us();
    }

    /// A `TileBatch` part was applied; the last part of a settle batch switches back to tiles.
    fn tiles_applied(&mut self, settle: bool) {
        if settle {
            self.show_tiles();
        }
    }

    fn show_tiles(&mut self) {
        self.show_video = false;
        if let Some(old) = self.video.take() {
            wb_codec::video::recycle_nv12_planes(old.y, old.uv);
        }
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        if let Some(old) = self.video.take() {
            wb_codec::video::recycle_nv12_planes(old.y, old.uv);
        }
    }
}

struct PendingVerify {
    frame_seq: u64,
    hashes: Vec<u64>,
    since: Instant,
}

/// State shared between the session task(s) and the winit thread for **one lease / one PiP**.
pub struct Shared {
    pub stats: Arc<AppStats>,
    mirror: Mutex<Mirror>,
    verify: Mutex<Option<PendingVerify>>,
    frame_event: AtomicBool,
    /// Where [`UserEvent`]s go (the viewer's winit loop, or the Linux agent's multiplexer).
    sink: Box<dyn Fn(UserEvent) + Send + Sync>,
    /// Heartbeat-derived clock estimator (`remote` = the origin); used for the barcode latency.
    clock: Mutex<ClockOffset>,
    /// Debug: suppress `FrameAck`.
    no_ack: AtomicBool,
    /// The session's control-stream writer (set while a lease runs): `Control::Input` goes here.
    ctl_tx: Mutex<Option<mpsc::UnboundedSender<Control>>>,
    /// Next `Control::Input.seq` (per lease; one `Shared` serves one lease).
    input_seq: AtomicU32,
    /// `Control::Input` sent, by [`INPUT_KINDS`].
    input_sent: [AtomicU64; INPUT_KINDS.len()],
    /// `InputFeedback` received, by outcome name.
    input_feedback: Mutex<BTreeMap<String, u64>>,
    /// An origin rejection (`ViewOnly`) was already turned into a `UserEvent::ViewOnly`.
    view_only_noted: AtomicBool,
    /// M7: this session advertised a video decoder (then the PiP reports `ViewSize`).
    video_enabled: AtomicBool,
    /// M7 debug: a pending `video-pixels` request, answered from the next decoded picture.
    pixel_probe: Mutex<Option<PixelProbe>>,
}

/// A pending `video-pixels` debug request (source pixels to sample).
struct PixelProbe {
    points: Vec<(u32, u32)>,
    reply: oneshot::Sender<serde_json::Value>,
}

impl Shared {
    /// Answer a pending `video-pixels` request from a decoded picture: RGB at each source point
    /// (mapped onto the picture by the capture size), BT.709 via `nv12_to_rgb`.
    fn answer_pixel_probe(&self, pic: &Nv12Frame) {
        let Some(p) = lock(&self.pixel_probe).take() else {
            return;
        };
        let (sw, sh) = {
            let m = lock(&self.mirror);
            (m.w.max(1), m.h.max(1))
        };
        let rgb: Vec<[u8; 3]> = p
            .points
            .iter()
            .map(|&(x, y)| {
                let vx = (u64::from(x.min(sw - 1)) * u64::from(pic.width) / u64::from(sw)) as usize;
                let vy =
                    (u64::from(y.min(sh - 1)) * u64::from(pic.height) / u64::from(sh)) as usize;
                let yy = pic.y[vy * pic.y_stride + vx];
                let ui = if pic.chroma_444 {
                    vy * pic.uv_stride + vx * 2
                } else {
                    (vy / 2) * pic.uv_stride + (vx / 2) * 2
                };
                wb_codec::video::nv12_to_rgb(yy, pic.uv[ui], pic.uv[ui + 1], pic.full_range)
            })
            .collect();
        let _ = p.reply.send(serde_json::json!({
            "ok": true, "video": [pic.width, pic.height], "src": [sw, sh],
            "full_range": pic.full_range, "rgb": rgb,
        }));
    }
}

/// Names of the [`InputEvent`] kinds in the `input_sent` stats.
const INPUT_KINDS: [&str; 6] = ["move", "button", "wheel", "leave", "key", "text"];

fn input_kind(ev: &InputEvent) -> usize {
    match ev {
        InputEvent::PointerMove { .. } | InputEvent::PointerRelative { .. } => 0,
        InputEvent::PointerButton { .. } => 1,
        InputEvent::Wheel { .. } => 2,
        InputEvent::PointerLeave => 3,
        InputEvent::Key { .. } => 4,
        InputEvent::Text { .. } => 5,
    }
}

fn outcome_name(o: &InjectOutcome) -> String {
    match o {
        InjectOutcome::Delivered => "delivered".into(),
        InjectOutcome::NoEffect => "no_effect".into(),
        InjectOutcome::Escalated(p) => format!("escalated:{p:?}"),
        InjectOutcome::Rejected(w) => format!("rejected:{w:?}"),
    }
}

fn reason_text(r: ViewOnlyReason) -> &'static str {
    match r {
        ViewOnlyReason::Elevated => "elevated",
        ViewOnlyReason::Protected => "protected",
        ViewOnlyReason::Blocklisted => "blocklisted",
        ViewOnlyReason::IgnoresInput => "ignores input",
    }
}

impl Shared {
    pub fn new(stats: Arc<AppStats>, proxy: EventLoopProxy<UserEvent>) -> Arc<Shared> {
        let proxy = Mutex::new(proxy);
        Self::with_sink(stats, move |ev| {
            let _ = lock(&proxy).send_event(ev);
        })
    }

    /// Like [`Shared::new`] with an arbitrary event sink (the Linux agent tags events with the
    /// session they belong to).
    pub fn with_sink(
        stats: Arc<AppStats>,
        sink: impl Fn(UserEvent) + Send + Sync + 'static,
    ) -> Arc<Shared> {
        Arc::new(Shared {
            stats,
            mirror: Mutex::new(Mirror::new()),
            verify: Mutex::new(None),
            frame_event: AtomicBool::new(false),
            sink: Box::new(sink),
            clock: Mutex::new(ClockOffset::new()),
            no_ack: AtomicBool::new(false),
            ctl_tx: Mutex::new(None),
            input_seq: AtomicU32::new(0),
            input_sent: Default::default(),
            input_feedback: Mutex::new(BTreeMap::new()),
            view_only_noted: AtomicBool::new(false),
            video_enabled: AtomicBool::new(false),
            pixel_probe: Mutex::new(None),
        })
    }

    /// M7: tell the origin the picture's physical size (`Control::ViewSize`). False when no
    /// lease runs yet (the caller retries).
    pub fn send_view_size(&self, width: u32, height: u32) -> bool {
        let lease_id = self.stats.lease_id.load(Relaxed);
        let sent = lock(&self.ctl_tx).as_ref().is_some_and(|tx| {
            tx.send(Control::ViewSize {
                lease_id,
                width,
                height,
            })
            .is_ok()
        });
        if sent {
            debug!(width, height, "ViewSize");
        }
        sent
    }

    /// Send one input event to the origin on the control stream (reliable, ordered). Counts it by
    /// kind; never logs its content.
    pub fn send_input(&self, ev: InputEvent) {
        let kind = input_kind(&ev);
        let lease_id = self.stats.lease_id.load(Relaxed);
        let seq = self.input_seq.fetch_add(1, Relaxed);
        let sent = lock(&self.ctl_tx)
            .as_ref()
            .is_some_and(|tx| tx.send(Control::Input { lease_id, seq, ev }).is_ok());
        if sent {
            self.input_sent[kind].fetch_add(1, Relaxed);
        }
    }

    /// Ask the origin for a new capture size (`Control::ResizeRequest`, latest wins there). Only
    /// sizes are logged.
    pub fn send_resize_request(&self, width: u32, height: u32) {
        let lease_id = self.stats.lease_id.load(Relaxed);
        let sent = lock(&self.ctl_tx).as_ref().is_some_and(|tx| {
            tx.send(Control::ResizeRequest {
                lease_id,
                width,
                height,
            })
            .is_ok()
        });
        info!(width, height, sent, "ResizeRequest");
    }

    /// An `InputFeedback` arrived: count it; an escalation is logged, a `ViewOnly` rejection turns
    /// the PiP view-only (once).
    fn on_feedback(&self, outcome: InjectOutcome) {
        *lock(&self.input_feedback)
            .entry(outcome_name(&outcome))
            .or_insert(0) += 1;
        match outcome {
            InjectOutcome::Escalated(profile) => info!(?profile, "input profile escalated"),
            InjectOutcome::Rejected(Why::ViewOnly) if !self.view_only_noted.swap(true, SeqCst) => {
                self.send(UserEvent::ViewOnly("rejected by the origin".into()));
            }
            _ => {}
        }
        self.publish_input_stats();
    }

    /// Publish `input_sent` (by kind) and `input_feedback` (by outcome) in the stats snapshot.
    fn publish_input_stats(&self) {
        let mut sent = serde_json::Map::new();
        let mut total = 0u64;
        for (name, c) in INPUT_KINDS.iter().zip(&self.input_sent) {
            let n = c.load(Relaxed);
            total += n;
            sent.insert((*name).into(), n.into());
        }
        sent.insert("total".into(), total.into());
        self.stats.set_extra("input_sent", sent.into());
        let fb = lock(&self.input_feedback).clone();
        self.stats
            .set_extra("input_feedback", serde_json::json!(fb));
    }

    pub fn send(&self, ev: UserEvent) {
        (self.sink)(ev);
    }

    /// Deferred VerifyHashes comparison: once batches up to `frame_seq` are applied, compare
    /// `tile_hash` per tile. A mismatch at exactly `frame_seq` may be a split batch still
    /// arriving, so it is only final after a newer batch or `VERIFY_GRACE`.
    fn check_verify(&self) {
        let mut pv = lock(&self.verify);
        let Some(v) = pv.as_ref() else { return };
        let m = lock(&self.mirror);
        if m.applied_seq < v.frame_seq {
            if v.since.elapsed() > VERIFY_GRACE * 3 {
                warn!(
                    frame_seq = v.frame_seq,
                    applied = m.applied_seq,
                    "verify: batch never arrived"
                );
                self.stats.m.verify_mismatch.fetch_add(1, Relaxed);
                *pv = None;
            }
            return;
        }
        let frame = FrameRef {
            width: m.w,
            height: m.h,
            data: &m.data,
        };
        let (cols, rows) = tile_grid(m.w, m.h);
        let mut bad = Vec::new();
        if v.hashes.len() != cols as usize * rows as usize {
            bad.push((u32::MAX, u32::MAX));
        } else {
            for ty in 0..rows {
                for tx in 0..cols {
                    if tile_hash(&frame, tx, ty) != v.hashes[(ty * cols + tx) as usize] {
                        bad.push((tx, ty));
                    }
                }
            }
        }
        if bad.is_empty() {
            self.stats.m.verify_ok.fetch_add(1, Relaxed);
            info!(
                frame_seq = v.frame_seq,
                tiles = v.hashes.len(),
                "verify OK: mirror bit-exact"
            );
            *pv = None;
        } else if m.applied_seq > v.frame_seq || v.since.elapsed() > VERIFY_GRACE {
            self.stats.m.verify_mismatch.fetch_add(1, Relaxed);
            warn!(frame_seq = v.frame_seq, mismatching = bad.len(), first = ?&bad[..bad.len().min(8)], "verify MISMATCH");
            *pv = None;
        }
    }
}

async fn control_writer(
    conn: Option<&quinn::Connection>,
    send: &mut quinn::SendStream,
    mut rx: mpsc::UnboundedReceiver<Control>,
) -> Result<()> {
    while let Some(m) = rx.recv().await {
        crate::common::write_control_or_datagram(conn, send, &m).await?;
    }
    Ok(())
}

/// Software KVM: announce the input devices' state (`Control::KvmReady`) to the origin whenever
/// it changes. Only ends when the control writer is gone; pends forever without `--kvm`.
async fn kvm_pump(
    w: &mut Option<crate::kvm_link::ReadyWatch>,
    tx: &mpsc::UnboundedSender<Control>,
) -> String {
    loop {
        let c = crate::kvm_link::ready_changed(w).await;
        if tx.send(c).is_err() {
            return "control writer gone".into();
        }
    }
}

/// Heartbeats every 500 ms; also re-checks a parked VerifyHashes.
async fn heartbeats(sh: &Shared, tx: &mpsc::UnboundedSender<Control>) -> Result<()> {
    let mut iv = tokio::time::interval(HEARTBEAT);
    iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut seq = 0u32;
    loop {
        iv.tick().await;
        seq = seq.wrapping_add(1);
        tx.send(Control::Heartbeat {
            seq,
            sent_us: now_us(),
        })
        .context("control writer gone")?;
        sh.check_verify();
        sh.publish_input_stats();
    }
}

/// Last time anything arrived from the origin (control or frame stream), as milliseconds since
/// `base`. Feeds [`silence_watchdog`].
struct Liveness {
    base: Instant,
    last_ms: AtomicU64,
}

impl Liveness {
    fn new() -> Self {
        Self {
            base: Instant::now(),
            last_ms: AtomicU64::new(0),
        }
    }

    fn touch(&self) {
        self.last_ms
            .store(self.base.elapsed().as_millis() as u64, Relaxed);
    }

    fn last(&self) -> Instant {
        self.base + Duration::from_millis(self.last_ms.load(Relaxed))
    }
}

/// Resolves when nothing arrived from the origin for [`PEER_SILENCE`] (3 missed heartbeats). A
/// deadline that is re-armed on activity, not a polling timer; independent of QUIC's idle timer,
/// which restarts on our own ack-eliciting sends and so fires later when no frames flow.
async fn silence_watchdog(live: &Liveness) -> String {
    loop {
        tokio::time::sleep_until((live.last() + PEER_SILENCE).into()).await;
        let quiet = live.last().elapsed();
        if quiet >= PEER_SILENCE {
            return format!("no data from the origin for {quiet:?} (3 missed heartbeats)");
        }
    }
}

async fn control_reader(
    sh: &Shared,
    conn: &quinn::Connection,
    r: &mut MsgReader<'_, Control>,
    tx: &mpsc::UnboundedSender<Control>,
    live: &Liveness,
    kvm: Option<&crate::kvm_link::KvmIn>,
    peer_dev_id: &str,
) -> Result<EndReason> {
    let mut dgrams_ok = true;
    loop {
        let m = tokio::select! {
            res = r.next() => res?,
            d = conn.read_datagram(), if dgrams_ok => match d {
                Ok(b) => {
                    if let Some(pkt) = wb_proto::audio::decode_datagram(&b) {
                        crate::audio_bridge::on_datagram(pkt);
                        continue;
                    }
                    match crate::common::decode_control_datagram(&b) {
                        Some(m) => Some(m),
                        None => continue,
                    }
                }
                Err(_) => {
                    dgrams_ok = false;
                    continue;
                }
            }
        };
        live.touch();
        match m {
            None => bail!("origin closed the control stream"),
            Some(Control::Heartbeat { seq, sent_us }) => {
                tx.send(Control::HeartbeatAck {
                    seq,
                    echo_sent_us: sent_us,
                    recv_us: now_us(),
                })
                .context("control writer gone")?;
            }
            Some(Control::HeartbeatAck {
                echo_sent_us,
                recv_us,
                ..
            }) => {
                let mut clock = lock(&sh.clock);
                sh.stats.on_heartbeat_ack(&mut clock, echo_sent_us, recv_us);
            }
            Some(Control::VerifyHashes {
                frame_seq,
                tile_hashes,
                ..
            }) => {
                debug!(
                    frame_seq,
                    tiles = tile_hashes.len(),
                    "VerifyHashes received"
                );
                let old = lock(&sh.verify).replace(PendingVerify {
                    frame_seq,
                    hashes: tile_hashes,
                    since: Instant::now(),
                });
                if let Some(o) = old {
                    warn!(
                        frame_seq = o.frame_seq,
                        "previous VerifyHashes superseded before it could be checked"
                    );
                }
                sh.check_verify();
            }
            Some(Control::LeaseEnd { reason, .. }) => return Ok(reason),
            Some(Control::WindowGeometry {
                client_x,
                client_y,
                client_w,
                client_h,
                ..
            }) => sh.send(UserEvent::Geometry {
                x: client_x,
                y: client_y,
                w: client_w,
                h: client_h,
            }),
            Some(Control::WindowMeta {
                view_only_reason: Some(r),
                ..
            }) => {
                if !sh.view_only_noted.swap(true, SeqCst) {
                    sh.send(UserEvent::ViewOnly(reason_text(r).into()));
                }
            }
            Some(Control::InputFeedback { outcome, .. }) => sh.on_feedback(outcome),
            Some(Control::Kvm(ev)) => {
                if let Some(k) = kvm {
                    k.event(ev);
                }
            }
            Some(Control::Clipboard { text, .. }) => {
                if let Some(k) = kvm {
                    k.clipboard(text);
                }
            }
            Some(Control::ClipboardImage { png, .. }) => {
                if let Some(k) = kvm {
                    k.clipboard_image(png);
                }
            }
            Some(Control::DeskPlacement { side }) => {
                let conn = lock(&sh.stats.conn).clone();
                if let Some(c) = conn {
                    crate::desk::on_placement(&c, side);
                }
            }
            Some(Control::DeskMap { rev, nodes }) => crate::desk::on_map(rev, &nodes),
            Some(Control::Identify { label }) => crate::desk::flash_identify_banner(&label),
            Some(Control::Panic) => {
                crate::kvm_link::panic_release();
                return Ok(EndReason::UserReturn);
            }
            Some(Control::KvmReady {
                width,
                height,
                absolute,
            }) => {
                if let Some(k) = kvm {
                    k.peer_ready(peer_dev_id.to_owned(), width, height, absolute);
                }
            }
            Some(other) => debug!(kind = control_kind(&other), "ignored control message"),
        }
    }
}

/// Decode `tiles` into the `w` x `h` mirror. Many tiles: in parallel over 64-row bands (each band
/// is a disjoint `FrameMut`, tiles keep their order within a band). Results are in `tiles` order.
fn decode_tiles(
    w: u32,
    h: u32,
    data: &mut [u8],
    tiles: &[Tile],
) -> Vec<Result<(), wb_codec::CodecError>> {
    let bad = || Err(wb_codec::CodecError::BadMirror);
    if tiles.len() <= wb_codec::PARALLEL_THRESHOLD {
        let Some(mut fm) = FrameMut::new(w, h, data) else {
            return tiles.iter().map(|_| bad()).collect();
        };
        return tiles
            .iter()
            .map(|t| wb_codec::decode_tile_into(&mut fm, t))
            .collect();
    }
    let band_bytes = w as usize * BPP * TILE as usize;
    let rows = tile_grid(w, h).1 as usize;
    let mut by_band: Vec<Vec<usize>> = vec![Vec::new(); rows];
    let mut out: Vec<Result<(), wb_codec::CodecError>> = Vec::with_capacity(tiles.len());
    for (i, t) in tiles.iter().enumerate() {
        match by_band.get_mut(usize::from(t.ty)) {
            Some(b) => {
                b.push(i);
                out.push(Ok(()));
            }
            // Out-of-range row: let the codec produce its error on the whole mirror view.
            None => out.push(Err(wb_codec::CodecError::OutOfRange {
                tx: t.tx,
                ty: t.ty,
                width: w,
                height: h,
            })),
        }
    }
    let band_results: Vec<Vec<(usize, Result<(), wb_codec::CodecError>)>> = data
        .par_chunks_mut(band_bytes.max(1))
        .zip(by_band.par_iter())
        .map(|(band, idx)| {
            let bh = (band.len() / (w as usize * BPP).max(1)) as u32;
            let Some(mut fm) = FrameMut::new(w, bh, band) else {
                return idx.iter().map(|&i| (i, bad())).collect();
            };
            idx.iter()
                .map(|&i| {
                    let t = &tiles[i];
                    (
                        i,
                        wb_codec::decode_tile_into(&mut fm, &Tile { ty: 0, ..t.clone() }),
                    )
                })
                .collect()
        })
        .collect();
    for (i, r) in band_results.into_iter().flatten() {
        out[i] = r;
    }
    out
}

fn send_ack(sh: &Shared, ctl: &mpsc::UnboundedSender<Control>, lease_id: u64, frame_seq: u64) {
    if sh.no_ack.load(Relaxed) {
        return;
    }
    if ctl
        .send(Control::FrameAck {
            lease_id,
            frame_seq,
        })
        .is_ok()
    {
        sh.stats.acks_sent.fetch_add(1, Relaxed);
    }
}

/// Apply tile batches into the CPU mirror, poke the winit thread and send a `FrameAck` for every
/// applied `TileBatch` part (`wb_core::ack`). `apply_delay` (debug) sleeps before applying each
/// part, emulating a slow viewer.
async fn frame_reader(
    sh: &Shared,
    recv: &mut quinn::RecvStream,
    ctl: &mpsc::UnboundedSender<Control>,
    lease_id: u64,
    live: &Liveness,
    apply_delay: Duration,
) -> Result<()> {
    let mut r = MsgReader::<Frame>::new(recv);
    let mut video = VideoRx::default();
    loop {
        let Some(msg) = r.next().await? else {
            return Ok(());
        };
        live.touch();
        sh.stats.payload_bytes_rx.store(r.bytes, Relaxed);
        match msg {
            Frame::Resize { width, height } => {
                info!(width, height, "source resized");
                lock(&sh.mirror).realloc(width, height);
            }
            Frame::Video {
                frame_seq,
                capture_us,
                codec,
                keyframe,
                data,
            } => {
                video.on_frame(sh, ctl, lease_id, codec, keyframe, &data, capture_us);
                // Acked like a one-part batch, decoded or not (the origin's window must move).
                send_ack(sh, ctl, lease_id, frame_seq);
            }
            Frame::TileBatch {
                frame_seq,
                capture_us,
                width,
                height,
                tiles,
                settle,
            } => {
                if !apply_delay.is_zero() {
                    tokio::time::sleep(apply_delay).await;
                }
                let n = tiles.len();
                let t_dec = Instant::now();
                {
                    let mut m = lock(&sh.mirror);
                    if (m.w, m.h) != (width, height) {
                        m.realloc(width, height);
                    }
                    m.capture_us = capture_us;
                    let Mirror {
                        w,
                        h,
                        data,
                        dirty,
                        applied_seq,
                        applied_us,
                        ..
                    } = &mut *m;
                    for (t, r) in tiles.iter().zip(decode_tiles(*w, *h, data, &tiles)) {
                        match r {
                            Ok(()) => dirty.insert(t.tx, t.ty),
                            Err(e) => {
                                sh.stats.decode_errors.fetch_add(1, Relaxed);
                                warn!(tx = t.tx, ty = t.ty, "tile decode failed: {e}");
                            }
                        }
                    }
                    *applied_seq = frame_seq;
                    *applied_us = now_us();
                    // Same lock as the uploads: the switch back to the mirror and the settle
                    // tiles reach the screen in the same present.
                    m.tiles_applied(settle);
                }
                debug!(
                    frame_seq,
                    tiles = n,
                    decode_us = t_dec.elapsed().as_micros() as u64,
                    "batch applied"
                );
                sh.stats.m.batches_received.fetch_add(1, Relaxed);
                sh.stats.m.tiles_received.fetch_add(n as u64, Relaxed);
                sh.check_verify();
                if !sh.frame_event.swap(true, SeqCst) {
                    sh.send(UserEvent::Frame);
                }
                // One ack per applied part (same frame_seq for every part of a split batch); the
                // origin counts the parts it wrote (`wb_core::AckWindow`).
                send_ack(sh, ctl, lease_id, frame_seq);
            }
        }
    }
}

/// The frame reader's video decoder (M7): opened on the first keyframe of the stream's codec,
/// one access unit in, its picture out; a failure asks the origin for a keyframe (<= 1/s) and
/// keeps the last picture on screen.
#[derive(Default)]
struct VideoRx {
    dec: Option<(VideoCodec, Box<dyn VideoDecoder>)>,
    keyframe_limit: Option<RateLimit>,
    open_failed: bool,
    error_logged: bool,
}

impl VideoRx {
    #[allow(clippy::too_many_arguments)]
    fn on_frame(
        &mut self,
        sh: &Shared,
        ctl: &mpsc::UnboundedSender<Control>,
        lease_id: u64,
        codec: VideoCodec,
        keyframe: bool,
        data: &[u8],
        capture_us: u64,
    ) {
        let vs = &sh.stats.video_rx;
        vs.frames_received.fetch_add(1, Relaxed);
        let key = keyframe || is_keyframe(codec, data);
        if self.dec.as_ref().is_some_and(|(c, _)| *c != codec) {
            self.dec = None;
        }
        if self.dec.is_none() && key && !self.open_failed {
            let t = Instant::now();
            match open_decoder(codec) {
                Ok(d) => {
                    info!(
                        ?codec,
                        backend = d.backend(),
                        ms = t.elapsed().as_millis() as u64,
                        "video decoder opened"
                    );
                    vs.set_backend(d.backend());
                    self.dec = Some((codec, d));
                }
                Err(e) => {
                    // Should not happen (the codec was advertised after a probe): tiles only.
                    warn!(?codec, "video decoder unavailable, showing tiles only: {e}");
                    self.open_failed = true;
                }
            }
        }
        let want_keyframe = match self.dec.as_mut() {
            // Joined mid-stream (or after a codec change): wait for an IDR.
            None => !key && !self.open_failed,
            Some((_, d)) => {
                let t = Instant::now();
                match d.decode(data) {
                    Ok(Some(pic)) => {
                        vs.on_decoded(t.elapsed().as_micros() as u64);
                        sh.answer_pixel_probe(&pic);
                        lock(&sh.mirror).put_video(pic, capture_us);
                        if !sh.frame_event.swap(true, SeqCst) {
                            sh.send(UserEvent::Frame);
                        }
                        false
                    }
                    Ok(None) => false,
                    Err(e) => {
                        vs.decode_errors.fetch_add(1, Relaxed);
                        if !self.error_logged {
                            self.error_logged = true;
                            warn!(?codec, "video decode failed (asking for a keyframe): {e}");
                        } else {
                            debug!("video decode failed: {e}");
                        }
                        true
                    }
                }
            }
        };
        if want_keyframe
            && self
                .keyframe_limit
                .get_or_insert(RateLimit::new(KEYFRAME_REQUEST_MIN))
                .allow(Instant::now())
            && ctl.send(Control::KeyframeRequest { lease_id }).is_ok()
        {
            vs.keyframe_requests.fetch_add(1, Relaxed);
            debug!("KeyframeRequest sent");
        }
    }
}

/// Debug/test knobs of a viewer session.
/// Per-lease datagram router for multiplexed connections (Stream 0 owns `conn.read_datagram()`).
pub type MuxDatagramMap =
    Arc<Mutex<std::collections::HashMap<u64, mpsc::UnboundedSender<Control>>>>;

#[derive(Clone, Default)]
pub struct SessionOptions {
    /// Sleep this long before applying each received batch part (slow-viewer emulation).
    pub apply_delay: Duration,
    /// Never send `FrameAck` (the origin then stalls after 2 batches; debug only).
    pub no_ack: bool,
    /// M7: `VIDEO_*` capabilities to advertise (only codecs whose decoder probe opened;
    /// empty = tiles only, e.g. the Windows viewer or `--no-video`).
    pub video: Capabilities,
    /// Phase 5: receiver maximum video `(width, height, fps)` advertised via `Control::VideoCap`
    /// (`(0, 0, 0)` = unset).
    pub max_video: (u32, u32, u32),
    /// v1.1: advertise `Capabilities::MUX_LEASES` and route datagrams to multiplexed leases.
    pub mux_leases: bool,
    pub mux_datagrams: Option<MuxDatagramMap>,
}

/// How a viewer session ended.
#[derive(Debug)]
pub enum SessionEnd {
    /// Orderly: the origin sent `LeaseEnd`, or this side closed the lease. The PiP closes at once.
    Ended(String),
    /// The connection was lost after the lease started (silence, QUIC error, stream break). The
    /// PiP greys out, shows `DISCONNECTED` and closes after [`DISCONNECT_CLOSE`].
    Lost(String),
}

/// Accept sessions on `addr` and run the first successfully handshaken one (the dialling side is
/// the origin). A failed handshake (unpinned peer, ...) just waits for the next connection.
async fn listen_main(
    sh: Arc<Shared>,
    addr: SocketAddr,
    id: Identity,
    pins: PinSet,
    cmd_rx: mpsc::UnboundedReceiver<Cmd>,
    opts: SessionOptions,
) -> Result<SessionEnd> {
    let listener = wb_net::listen(addr, &id, pins).context("listen")?;
    let bound = listener.local_addr()?;
    info!(%bound, "viewer listening (the origin dials)");
    emit(serde_json::json!({"event": "listening", "addr": bound.to_string()}));
    loop {
        match listener.accept().await {
            Ok(sess) => return run_session(sh, sess, &id, cmd_rx, opts).await,
            Err(wb_net::NetError::EndpointClosed) => bail!("listener closed"),
            Err(e) => warn!("connection rejected: {e}"),
        }
    }
}

/// Dial `addr` and run one viewer session (the M2/M3 harness topology: the origin listens).
async fn net_main(
    sh: Arc<Shared>,
    addr: SocketAddr,
    id: Identity,
    pins: PinSet,
    cmd_rx: mpsc::UnboundedReceiver<Cmd>,
    opts: SessionOptions,
) -> Result<SessionEnd> {
    let sess = wb_net::connect(addr, &id, pins)
        .await
        .with_context(|| format!("connect {addr}"))?;
    run_session(sh, sess, &id, cmd_rx, opts).await
}

/// The next `Close` command; a `TeleportRequest` during the lease goes to the origin on the
/// control stream `ctl` (M7: several windows per peer). The channel closing counts as the viewer
/// closing. Cancel-safe.
async fn next_close(
    cmd_rx: &mut mpsc::UnboundedReceiver<Cmd>,
    ctl: &mpsc::UnboundedSender<Control>,
) -> EndReason {
    loop {
        match cmd_rx.recv().await {
            Some(Cmd::Close(r)) => return r,
            Some(Cmd::TeleportRequest) => {
                let sent = ctl.send(Control::TeleportRequest).is_ok();
                info!(sent, "TeleportRequest sent to the origin (during a lease)");
            }
            Some(Cmd::Send(c)) => {
                let _ = ctl.send(c);
            }
            None => return EndReason::ViewerClosed,
        }
    }
}

/// Run one viewer session on an established (dialled **or accepted**) connection: Hello
/// exchange, `WindowSpawn` -> [`UserEvent::Spawn`], then control/heartbeat/frame tasks with
/// `FrameAck`s, clock-offset estimation and loss detection until the lease ends.
///
/// This is the platform-neutral viewer core: the Linux agent (M4 part C) accepts a connection
/// from the Windows agent and calls this with its own [`Shared`] (whose `proxy` feeds its winit
/// loop). One `Shared` serves one lease / one PiP.
///
/// `Err` only before the lease started (no PiP exists); afterwards the outcome is a
/// [`SessionEnd`].
pub async fn run_session(
    sh: Arc<Shared>,
    mut sess: Session,
    id: &Identity,
    mut cmd_rx: mpsc::UnboundedReceiver<Cmd>,
    opts: SessionOptions,
) -> Result<SessionEnd> {
    // The connecting side must write first (quinn announces a stream only once data is written);
    // the accepting side's early Hello is harmless. The session is symmetric after this.
    let video = opts.video
        & (Capabilities::VIDEO_HEVC | Capabilities::VIDEO_H264 | Capabilities::VIDEO_HEVC_444);
    let mut caps =
        Capabilities::VIEWER | Capabilities::CLIPBOARD_IMAGE | Capabilities::IDLE_CONSERVE | video;
    if opts.mux_leases {
        caps |= Capabilities::MUX_LEASES;
    }
    if crate::audio_bridge::is_enabled() {
        caps |= Capabilities::AUDIO_BRIDGE;
    }
    write_msg(&mut sess.control_send, &hello(id, caps)).await?;
    // Software KVM (Linux agent with `--kvm` only): announce the input devices, forward `Kvm`.
    let (kvm_in, _kvm_guard, mut kvm_ready) = match crate::kvm_link::open(sess.conn.stable_id()) {
        Some((i, g, r)) => (Some(i), Some(g), Some(r)),
        None => (None, None, None),
    };
    if let Some(c) = kvm_ready.as_mut().and_then(|r| r.current()) {
        write_msg(&mut sess.control_send, &c).await?;
    }
    sh.stats.set_conn(Some(sess.conn.clone()));
    sh.no_ack.store(opts.no_ack, Relaxed);
    sh.video_enabled.store(!video.is_empty(), Relaxed);
    let mut reader = MsgReader::<Control>::new(&mut sess.control_recv);
    // Heartbeats from the start (not only once a lease runs): the clock offset is then settled
    // before the first frame (latency probe, cross-machine timing), not based on one sample.
    let mut next_hb = tokio::time::Instant::now() + HEARTBEAT;
    let mut hb_seq = 0u32;
    let mut fast_hbs = 0u32;
    let mut peer_conserves = false;
    let mut last_rx = Instant::now();
    let mut peer_dev_id = String::new();
    let mut dgrams_ok = true;
    let mut _audio_guard: Option<crate::audio_bridge::AudioPeerGuard> = None;
    let (audio_ctl_tx, mut audio_ctl_rx) = mpsc::unbounded_channel::<Control>();
    let spawn = loop {
        let idle_conserve = peer_conserves && fast_hbs >= 8;
        let hb_wait = if idle_conserve {
            Duration::from_secs(5)
        } else {
            HEARTBEAT
        };
        if !idle_conserve {
            let cap = tokio::time::Instant::now() + HEARTBEAT;
            if next_hb > cap {
                next_hb = cap;
            }
        }
        let silence_limit = if idle_conserve {
            Duration::from_secs(15)
        } else {
            Duration::from_secs(5)
        };
        let msg = tokio::select! {
            r = reader.next() => r?,
            d = sess.conn.read_datagram(), if dgrams_ok => match d {
                Ok(b) => {
                    if let Some(pkt) = wb_proto::audio::decode_datagram(&b) {
                        last_rx = Instant::now();
                        crate::audio_bridge::on_datagram(pkt);
                        continue;
                    }
                    if let Some(m) = crate::common::decode_control_datagram(&b) {
                        last_rx = Instant::now();
                        match m {
                            Control::Kvm(ev) => {
                                if let Some(k) = &kvm_in {
                                    k.event(ev);
                                }
                            }
                            Control::Input { lease_id, .. } | Control::InputFeedback { lease_id, .. } => {
                                if let Some(map) = &opts.mux_datagrams
                                    && let Some(tx) = lock(map).get(&lease_id).cloned()
                                {
                                    let _ = tx.send(m);
                                } else {
                                    #[cfg(target_os = "linux")]
                                    crate::linux_origin::route_outbound_datagram(m);
                                }
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                Err(_) => {
                    dgrams_ok = false;
                    continue;
                }
            },
            _ = tokio::time::sleep_until((last_rx + silence_limit).into()) => {
                bail!("no WindowSpawn from origin (silent for {} s)", silence_limit.as_secs())
            }
            _ = tokio::time::sleep_until(next_hb) => {
                next_hb = tokio::time::Instant::now() + hb_wait;
                hb_seq = hb_seq.wrapping_add(1);
                fast_hbs = fast_hbs.saturating_add(1);
                let m = Control::Heartbeat { seq: hb_seq, sent_us: now_us() };
                write_msg(&mut sess.control_send, &m).await?;
                continue;
            }
            c = crate::kvm_link::ready_changed(&mut kvm_ready) => {
                write_msg(&mut sess.control_send, &c).await?;
                continue;
            }
            Some(c) = audio_ctl_rx.recv() => {
                write_msg(&mut sess.control_send, &c).await?;
                continue;
            }
            c = cmd_rx.recv() => match c {
                Some(Cmd::TeleportRequest) => {
                    write_msg(&mut sess.control_send, &Control::TeleportRequest).await?;
                    info!("TeleportRequest sent to the origin");
                    continue;
                }
                Some(Cmd::Send(c)) => {
                    write_msg(&mut sess.control_send, &c).await?;
                    continue;
                }
                _ => return Ok(SessionEnd::Ended("closed before the lease started".into())),
            },
        };
        last_rx = Instant::now();
        match msg {
            Some(Control::HeartbeatAck {
                echo_sent_us,
                recv_us,
                ..
            }) => {
                let mut clock = lock(&sh.clock);
                sh.stats.on_heartbeat_ack(&mut clock, echo_sent_us, recv_us);
            }
            None => bail!("origin closed the connection (pin rejected?)"),
            Some(Control::Hello(h)) => {
                check_hello(&h)?;
                peer_dev_id = h.device_id.clone();
                peer_conserves = h.capabilities.contains(Capabilities::IDLE_CONSERVE);
                if let Some(r) = kvm_ready.as_mut() {
                    r.set_peer_minor(h.proto_minor);
                    r.set_peer_caps(h.capabilities);
                }
                crate::desk::note_minor(&sess.conn, h.proto_minor);
                if h.capabilities.contains(Capabilities::AUDIO_BRIDGE) {
                    let tx = audio_ctl_tx.clone();
                    _audio_guard = crate::audio_bridge::attach_peer(
                        sess.conn.clone(),
                        Arc::new(move |c| tx.send(c).is_ok()),
                    );
                }
                #[cfg(target_os = "linux")]
                crate::linux_origin::register_mux_peer(
                    &h.device_id,
                    &h.device_name,
                    h.capabilities,
                    sess.conn.clone(),
                );
                sh.stats
                    .set_extra("peer_name", serde_json::json!(h.device_name));
                info!(origin = %h.device_name, version = %h.app_version, "origin hello");
                if h.proto_minor >= wb_proto::MAP_MINOR
                    && opts.max_video.0 > 0
                    && opts.max_video.1 > 0
                {
                    let (mw, mh, mfps) = opts.max_video;
                    write_msg(
                        &mut sess.control_send,
                        &Control::VideoCap {
                            max_width: mw,
                            max_height: mh,
                            max_fps: mfps.clamp(1, 240) as u16,
                        },
                    )
                    .await?;
                }
            }
            Some(Control::WindowSpawn {
                lease_id,
                origin_name,
                origin_os,
                process_name,
                title,
                width,
                height,
                y_ratio,
                edge,
                flags,
            }) => {
                break SpawnInfo {
                    lease_id,
                    origin_name,
                    origin_os,
                    process_name,
                    title,
                    width,
                    height,
                    y_ratio,
                    edge,
                    view_only: flags.contains(SpawnFlags::VIEW_ONLY),
                    raw_keys: flags.contains(SpawnFlags::RAW_KEYS),
                };
            }
            Some(Control::Heartbeat { seq, sent_us }) => {
                let ack = Control::HeartbeatAck {
                    seq,
                    echo_sent_us: sent_us,
                    recv_us: now_us(),
                };
                write_msg(&mut sess.control_send, &ack).await?;
            }
            Some(Control::Kvm(ev)) => {
                if let Some(k) = &kvm_in {
                    k.event(ev);
                }
            }
            Some(Control::Clipboard { text, .. }) => {
                if let Some(k) = &kvm_in {
                    k.clipboard(text);
                }
            }
            Some(Control::ClipboardImage { png, .. }) => {
                if let Some(k) = &kvm_in {
                    k.clipboard_image(png);
                }
            }
            Some(Control::DeskPlacement { side }) => crate::desk::on_placement(&sess.conn, side),
            Some(Control::DeskMap { rev, nodes }) => crate::desk::on_map(rev, &nodes),
            Some(Control::Identify { label }) => crate::desk::flash_identify_banner(&label),
            Some(Control::Panic) => crate::kvm_link::panic_release(),
            Some(Control::KvmReady {
                width,
                height,
                absolute,
            }) => {
                crate::desk::note_peer_display_size(&peer_dev_id, width, height);
                if let Some(k) = &kvm_in {
                    k.peer_ready(peer_dev_id.clone(), width, height, absolute);
                }
            }
            Some(other) => debug!(
                kind = control_kind(&other),
                "ignored control message before WindowSpawn"
            ),
        }
    };
    let lease_id = spawn.lease_id;
    // Never the title itself: it can be a user's document, tab or chat name.
    info!(
        lease_id = format_args!("{lease_id:016x}"),
        w = spawn.width,
        h = spawn.height,
        process = %spawn.process_name,
        "lease started"
    );
    sh.stats.lease_id.store(lease_id, Relaxed);
    sh.stats.lease_active.store(true, Relaxed);
    sh.stats.m.leases.store(1, Relaxed);
    lock(&sh.mirror).realloc(spawn.width, spawn.height);
    sh.send(UserEvent::Spawn(spawn));
    let mut frames = sess
        .conn
        .accept_uni()
        .await
        .context("accept frame stream")?;

    enum Outcome {
        Ended(String),
        Closed(EndReason),
        Lost(String),
    }
    let (tx, rx) = mpsc::unbounded_channel();
    *lock(&sh.ctl_tx) = Some(tx.clone());
    let live = Liveness::new();
    live.touch();
    let outcome = {
        let mut cw = std::pin::pin!(control_writer(Some(&sess.conn), &mut sess.control_send, rx));
        let mut cr = std::pin::pin!(control_reader(
            &sh,
            &sess.conn,
            &mut reader,
            &tx,
            &live,
            kvm_in.as_ref(),
            &peer_dev_id
        ));
        let mut kp = std::pin::pin!(kvm_pump(&mut kvm_ready, &tx));
        let mut hb = std::pin::pin!(heartbeats(&sh, &tx));
        let mut fr = std::pin::pin!(frame_reader(
            &sh,
            &mut frames,
            &tx,
            lease_id,
            &live,
            opts.apply_delay
        ));
        let mut wd = std::pin::pin!(silence_watchdog(&live));
        tokio::select! {
            r = &mut cw => Outcome::Lost(match r {
                Err(e) => format!("{e:#}"),
                Ok(()) => "control writer ended".into(),
            }),
            r = &mut cr => match r {
                Ok(reason) => Outcome::Ended(format!("origin ended the lease: {reason:?}")),
                Err(e) => Outcome::Lost(format!("{e:#}")),
            },
            r = &mut hb => Outcome::Lost(match r {
                Err(e) => format!("{e:#}"),
                Ok(()) => "heartbeats ended".into(),
            }),
            r = &mut fr => {
                let why = match r {
                    Ok(()) => "frame stream ended".to_string(),
                    Err(e) => format!("{e:#}"),
                };
                // An orderly LeaseEnd may still be in flight behind the broken stream.
                match tokio::time::timeout(LEASE_END_GRACE, &mut cr).await {
                    Ok(Ok(reason)) => Outcome::Ended(format!("origin ended the lease: {reason:?}")),
                    _ => Outcome::Lost(why),
                }
            },
            w = &mut wd => Outcome::Lost(w),
            w = &mut kp => Outcome::Lost(w),
            r = next_close(&mut cmd_rx, &tx) => Outcome::Closed(r),
        }
    };
    *lock(&sh.ctl_tx) = None;
    sh.stats.lease_active.store(false, Relaxed);
    sh.stats.m.leases.store(0, Relaxed);
    Ok(match outcome {
        Outcome::Closed(reason) => {
            let _ = write_msg(
                &mut sess.control_send,
                &Control::LeaseEnd { lease_id, reason },
            )
            .await;
            let _ = sess.control_send.finish();
            let _ = tokio::time::timeout(Duration::from_millis(300), sess.conn.closed()).await;
            sess.conn.close(0u32.into(), b"viewer closed");
            SessionEnd::Ended(format!("viewer closed ({reason:?})"))
        }
        Outcome::Ended(why) => {
            sess.conn.close(0u32.into(), b"lease ended");
            SessionEnd::Ended(why)
        }
        Outcome::Lost(why) => {
            sess.conn.close(0u32.into(), b"connection lost");
            SessionEnd::Lost(why)
        }
    })
}

/// Run one multiplexed viewer lease over an isolated `(control_bi, frames_uni)` stream pair on
/// an existing persistent QUIC connection (`Capabilities::MUX_LEASES`). Unlike [`run_session`],
/// ending or losing a single lease never closes `conn`.
#[allow(clippy::too_many_arguments)]
pub async fn run_mux_lease(
    sh: Arc<Shared>,
    conn: quinn::Connection,
    mut mux: wb_net::MuxLease,
    mut cmd_rx: mpsc::UnboundedReceiver<Cmd>,
    mut dgram_rx: mpsc::UnboundedReceiver<Control>,
    opts: SessionOptions,
) -> Result<SessionEnd> {
    let video = opts.video
        & (Capabilities::VIDEO_HEVC | Capabilities::VIDEO_H264 | Capabilities::VIDEO_HEVC_444);
    sh.stats.set_conn(Some(conn.clone()));
    sh.no_ack.store(opts.no_ack, Relaxed);
    sh.video_enabled.store(!video.is_empty(), Relaxed);

    let mut reader = MsgReader::<Control>::new(&mut mux.control_recv);
    let spawn = match tokio::time::timeout(Duration::from_secs(5), reader.next())
        .await
        .context("no WindowSpawn on mux lease stream within 5 s")??
    {
        Some(Control::WindowSpawn {
            lease_id,
            origin_name,
            origin_os,
            process_name,
            title,
            width,
            height,
            y_ratio,
            edge,
            flags,
        }) => SpawnInfo {
            lease_id,
            origin_name,
            origin_os,
            process_name,
            title,
            width,
            height,
            y_ratio,
            edge,
            view_only: flags.contains(SpawnFlags::VIEW_ONLY),
            raw_keys: flags.contains(SpawnFlags::RAW_KEYS),
        },
        Some(other) => bail!(
            "expected WindowSpawn on mux lease, got {}",
            control_kind(&other)
        ),
        None => bail!("origin closed mux lease stream before WindowSpawn"),
    };

    let lease_id = spawn.lease_id;
    info!(
        lease_id = format_args!("{lease_id:016x}"),
        w = spawn.width,
        h = spawn.height,
        process = %spawn.process_name,
        "mux lease started"
    );
    sh.stats.lease_id.store(lease_id, Relaxed);
    sh.stats.lease_active.store(true, Relaxed);
    sh.stats.m.leases.store(1, Relaxed);
    lock(&sh.mirror).realloc(spawn.width, spawn.height);
    sh.send(UserEvent::Spawn(spawn));

    enum Outcome {
        Ended(String),
        Closed(EndReason),
        Lost(String),
    }

    let (tx, rx) = mpsc::unbounded_channel();
    *lock(&sh.ctl_tx) = Some(tx.clone());
    let live = Liveness::new();
    live.touch();

    let mux_ctl_reader = async {
        loop {
            let m = tokio::select! {
                res = reader.next() => res?,
                d = dgram_rx.recv() => match d {
                    Some(m) => Some(m),
                    None => continue,
                }
            };
            live.touch();
            match m {
                None => bail!("origin closed the mux control stream"),
                Some(Control::Heartbeat { seq, sent_us }) => {
                    let _ = tx.send(Control::HeartbeatAck {
                        seq,
                        echo_sent_us: sent_us,
                        recv_us: now_us(),
                    });
                }
                Some(Control::HeartbeatAck { .. }) => {}
                Some(Control::LeaseEnd { reason, .. }) => return Ok(reason),
                Some(Control::WindowGeometry {
                    client_x,
                    client_y,
                    client_w,
                    client_h,
                    ..
                }) => sh.send(UserEvent::Geometry {
                    x: client_x,
                    y: client_y,
                    w: client_w,
                    h: client_h,
                }),
                Some(Control::WindowMeta {
                    view_only_reason: Some(r),
                    ..
                }) => {
                    if !sh.view_only_noted.swap(true, SeqCst) {
                        sh.send(UserEvent::ViewOnly(reason_text(r).into()));
                    }
                }
                Some(Control::InputFeedback { outcome, .. }) => sh.on_feedback(outcome),
                Some(Control::VerifyHashes {
                    frame_seq,
                    tile_hashes,
                    ..
                }) => {
                    let _ = lock(&sh.verify).replace(PendingVerify {
                        frame_seq,
                        hashes: tile_hashes,
                        since: Instant::now(),
                    });
                    sh.check_verify();
                }
                Some(other) => debug!(
                    kind = control_kind(&other),
                    "ignored control message on mux lease stream"
                ),
            }
        }
    };

    let outcome = {
        let mut cw = std::pin::pin!(control_writer(Some(&conn), &mut mux.control_send, rx));
        let mut cr = std::pin::pin!(mux_ctl_reader);
        let mut hb = std::pin::pin!(heartbeats(&sh, &tx));
        let mut fr = std::pin::pin!(frame_reader(
            &sh,
            &mut mux.frames_recv,
            &tx,
            lease_id,
            &live,
            opts.apply_delay
        ));
        let mut wd = std::pin::pin!(silence_watchdog(&live));
        tokio::select! {
            r = &mut cw => Outcome::Lost(match r {
                Err(e) => format!("{e:#}"),
                Ok(()) => "control writer ended".into(),
            }),
            r = &mut cr => match r {
                Ok(reason) => Outcome::Ended(format!("origin ended the lease: {reason:?}")),
                Err(e) => Outcome::Lost(format!("{e:#}")),
            },
            r = &mut hb => Outcome::Lost(match r {
                Err(e) => format!("{e:#}"),
                Ok(()) => "heartbeats ended".into(),
            }),
            r = &mut fr => {
                let why = match r {
                    Ok(()) => "frame stream ended".to_string(),
                    Err(e) => format!("{e:#}"),
                };
                match tokio::time::timeout(LEASE_END_GRACE, &mut cr).await {
                    Ok(Ok(reason)) => Outcome::Ended(format!("origin ended the lease: {reason:?}")),
                    _ => Outcome::Lost(why),
                }
            },
            w = &mut wd => Outcome::Lost(w),
            r = next_close(&mut cmd_rx, &tx) => Outcome::Closed(r),
        }
    };

    *lock(&sh.ctl_tx) = None;
    sh.stats.lease_active.store(false, Relaxed);
    sh.stats.m.leases.store(0, Relaxed);

    Ok(match outcome {
        Outcome::Closed(reason) => {
            let _ = write_msg(
                &mut mux.control_send,
                &Control::LeaseEnd { lease_id, reason },
            )
            .await;
            let _ = mux.control_send.finish();
            SessionEnd::Ended(format!("viewer closed ({reason:?})"))
        }
        Outcome::Ended(why) => {
            let _ = mux.control_send.finish();
            SessionEnd::Ended(why)
        }
        Outcome::Lost(why) => {
            let _ = mux.control_send.finish();
            SessionEnd::Lost(why)
        }
    })
}

/// Run an inbound viewer lease on a connection that already completed its `Hello` exchange and
/// received [`Control::WindowSpawn`] (Phase 4: Windows-to-Windows / Linux-to-Windows symmetric
/// session). `in_rx` and `ctl_tx` are owned by the caller's control reader/writer tasks; any
/// non-lease control message (`Kvm`, `Clipboard`, `DeskMap`, `Identify`, ...) is passed to
/// `on_extra_ctl` so KVM and desk replication keep running seamlessly during the lease.
#[allow(dead_code, clippy::too_many_arguments)]
pub async fn run_spawned_lease(
    sh: Arc<Shared>,
    spawn: SpawnInfo,
    conn: quinn::Connection,
    ctl_tx: mpsc::UnboundedSender<Control>,
    in_rx: &mut mpsc::UnboundedReceiver<Result<Control>>,
    mut cmd_rx: mpsc::UnboundedReceiver<Cmd>,
    video_enabled: bool,
    mut on_extra_ctl: impl FnMut(Control),
) -> SessionEnd {
    let lease_id = spawn.lease_id;
    info!(
        lease_id = format_args!("{lease_id:016x}"),
        w = spawn.width,
        h = spawn.height,
        process = %spawn.process_name,
        "inbound viewer lease started"
    );
    sh.stats.set_conn(Some(conn.clone()));
    sh.video_enabled.store(video_enabled, Relaxed);
    sh.stats.lease_id.store(lease_id, Relaxed);
    sh.stats.lease_active.store(true, Relaxed);
    sh.stats.m.leases.store(1, Relaxed);
    lock(&sh.mirror).realloc(spawn.width, spawn.height);
    *lock(&sh.ctl_tx) = Some(ctl_tx.clone());
    sh.send(UserEvent::Spawn(spawn));

    let mut frames = match tokio::time::timeout(Duration::from_secs(5), conn.accept_uni()).await {
        Ok(Ok(f)) => f,
        Ok(Err(e)) => {
            *lock(&sh.ctl_tx) = None;
            sh.stats.lease_active.store(false, Relaxed);
            sh.stats.m.leases.store(0, Relaxed);
            return SessionEnd::Lost(format!("accept frame stream: {e}"));
        }
        Err(_) => {
            *lock(&sh.ctl_tx) = None;
            sh.stats.lease_active.store(false, Relaxed);
            sh.stats.m.leases.store(0, Relaxed);
            return SessionEnd::Lost("timed out waiting for frame stream".into());
        }
    };

    enum Outcome {
        Ended(String),
        Closed(EndReason),
        Lost(String),
    }

    let live = Liveness::new();
    live.touch();
    let in_loop = async {
        loop {
            let m = match in_rx.recv().await {
                Some(Ok(m)) => m,
                Some(Err(e)) => return Err(e),
                None => bail!("origin closed the control stream"),
            };
            live.touch();
            match m {
                Control::Heartbeat { seq, sent_us } => {
                    let _ = ctl_tx.send(Control::HeartbeatAck {
                        seq,
                        echo_sent_us: sent_us,
                        recv_us: now_us(),
                    });
                }
                Control::HeartbeatAck {
                    echo_sent_us,
                    recv_us,
                    ..
                } => {
                    let mut clock = lock(&sh.clock);
                    sh.stats.on_heartbeat_ack(&mut clock, echo_sent_us, recv_us);
                }
                Control::VerifyHashes {
                    frame_seq,
                    tile_hashes,
                    ..
                } => {
                    let _ = lock(&sh.verify).replace(PendingVerify {
                        frame_seq,
                        hashes: tile_hashes,
                        since: Instant::now(),
                    });
                    sh.check_verify();
                }
                Control::LeaseEnd { reason, .. } => return Ok(reason),
                Control::WindowGeometry {
                    client_x,
                    client_y,
                    client_w,
                    client_h,
                    ..
                } => sh.send(UserEvent::Geometry {
                    x: client_x,
                    y: client_y,
                    w: client_w,
                    h: client_h,
                }),
                Control::WindowMeta {
                    view_only_reason: Some(r),
                    ..
                } => {
                    if !sh.view_only_noted.swap(true, SeqCst) {
                        sh.send(UserEvent::ViewOnly(reason_text(r).into()));
                    }
                }
                Control::InputFeedback { outcome, .. } => sh.on_feedback(outcome),
                Control::Panic => {
                    on_extra_ctl(Control::Panic);
                    return Ok(EndReason::UserReturn);
                }
                other => on_extra_ctl(other),
            }
        }
    };

    let outcome = {
        let mut cr = std::pin::pin!(in_loop);
        let mut hb = std::pin::pin!(heartbeats(&sh, &ctl_tx));
        let mut fr = std::pin::pin!(frame_reader(
            &sh,
            &mut frames,
            &ctl_tx,
            lease_id,
            &live,
            Duration::ZERO
        ));
        let mut wd = std::pin::pin!(silence_watchdog(&live));
        tokio::select! {
            r = &mut cr => match r {
                Ok(reason) => Outcome::Ended(format!("origin ended the lease: {reason:?}")),
                Err(e) => Outcome::Lost(format!("{e:#}")),
            },
            r = &mut hb => Outcome::Lost(match r {
                Err(e) => format!("{e:#}"),
                Ok(()) => "heartbeats ended".into(),
            }),
            r = &mut fr => {
                let why = match r {
                    Ok(()) => "frame stream ended".to_string(),
                    Err(e) => format!("{e:#}"),
                };
                match tokio::time::timeout(LEASE_END_GRACE, &mut cr).await {
                    Ok(Ok(reason)) => Outcome::Ended(format!("origin ended the lease: {reason:?}")),
                    _ => Outcome::Lost(why),
                }
            },
            w = &mut wd => Outcome::Lost(w),
            r = next_close(&mut cmd_rx, &ctl_tx) => Outcome::Closed(r),
        }
    };
    *lock(&sh.ctl_tx) = None;
    sh.stats.lease_active.store(false, Relaxed);
    sh.stats.m.leases.store(0, Relaxed);
    match outcome {
        Outcome::Closed(reason) => {
            let _ = ctl_tx.send(Control::LeaseEnd { lease_id, reason });
            let _ = tokio::time::timeout(Duration::from_millis(250), conn.closed()).await;
            SessionEnd::Ended(format!("viewer closed ({reason:?})"))
        }
        Outcome::Ended(why) => SessionEnd::Ended(why),
        Outcome::Lost(why) => SessionEnd::Lost(why),
    }
}

/// HUD text: FROZEN when no frame bytes arrived for 500 ms, else LIVE <fps> fps + rate. Sends an
/// event only when the text changes, so a frozen PiP never wakes the event loop.
pub async fn hud_task(sh: Arc<Shared>) {
    let mut iv = tokio::time::interval(HUD_TICK);
    iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut hist: VecDeque<(Instant, u64, u64, u64)> = VecDeque::new();
    let mut last: Option<HudState> = None;
    loop {
        if !sh.stats.lease_active.load(Relaxed) {
            hist.clear();
            last = None;
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }
        iv.tick().await;
        let s = &sh.stats;
        let now = Instant::now();
        let (rx, fr, bc) = (
            s.payload_bytes_rx.load(Relaxed),
            s.m.frames_presented.load(Relaxed),
            s.barcode_frames.load(Relaxed),
        );
        hist.push_back((now, rx, fr, bc));
        while hist.len() > 5 {
            hist.pop_front();
        }
        let &(t0, rx0, fr0, bc0) = hist.front().unwrap_or(&(now, rx, fr, bc));
        let dt = now
            .duration_since(t0)
            .as_secs_f64()
            .max(HUD_TICK.as_secs_f64());
        let recent_rx = hist.get(hist.len().saturating_sub(3)).map_or(rx, |e| e.1);
        let fps = if bc > 0 {
            (bc - bc0) as f64 / dt
        } else {
            (fr - fr0) as f64 / dt
        };
        s.fps.store(fps.round() as u64, Relaxed);
        let hud = if rx == recent_rx {
            HudState {
                state_label: "FROZEN".into(),
                rate_text: "0 KB/s".into(),
                view_only: None,
            }
        } else {
            HudState {
                state_label: format!("LIVE {} fps", fps.round() as u64),
                rate_text: fmt_rate(((rx - rx0) as f64 / dt) as u64),
                view_only: None,
            }
        };
        if last.as_ref() != Some(&hud) {
            last = Some(hud.clone());
            sh.send(UserEvent::Hud(hud));
        }
    }
}

/// Platform hooks around PiP creation (the Linux agent: KWin placement, focus hand-back,
/// pre-created GPU). The default does nothing (Windows viewer: the PiP places itself).
pub trait PipHost {
    /// Adjust the PiP config before the window exists (size, app id). Runs on the winit thread.
    fn prepare(&mut self, _spawn: &SpawnInfo, _cfg: &mut PipConfig) {}
    /// The PiP window was created.
    fn created(&mut self, _spawn: &SpawnInfo, _pip: &Pip) {}
    /// Shared GPU context (lazy/pooled), if the host provides one.
    fn gpu(&self) -> Option<Arc<Gpu>> {
        None
    }
    /// Debug `pip-size` / `pip-resize`: resize the PiP WINDOW (title bar included) to `w` x `h`
    /// physical pixels the platform's own way (Linux: through the KWin bridge). `false`: not
    /// handled, the PiP resizes itself.
    fn resize(&mut self, _pip: &Pip, _w: u32, _h: u32) -> bool {
        false
    }
}

/// No hooks.
pub struct NoHost;
impl PipHost for NoHost {}

/// The winit `ApplicationHandler` of a viewer process: PiP creation, uploads, latency probe,
/// DISCONNECTED handling. Windows/Linux neutral (the PiP itself is `wb-render`). The Linux agent
/// drives one `App` per session through [`App::on_user_event`] / [`App::on_window_event`] /
/// [`App::poll`] instead of `run_app`.
pub struct App {
    sh: Arc<Shared>,
    cmd_tx: mpsc::UnboundedSender<Cmd>,
    pip: Option<Pip>,
    hud: HudState,
    probe: BarcodeProbe,
    /// Barcode of the last uploaded frame, waiting for its present.
    upload_sample: Option<[u64; 2]>,
    /// (origin capture µs, applied µs, upload µs) of that frame, for the latency breakdown.
    upload_times: (u64, u64, u64),
    upload_pending: bool,
    /// The pending upload is a video picture (M7, `video_frames_shown`).
    upload_is_video: bool,
    /// M7: `ViewSize` reports of the picture size.
    view_size: ViewSizeDebounce,
    last_counter: Option<u64>,
    latency_log: Option<LineWriter<std::fs::File>>,
    closing: Option<Instant>,
    /// When the loss of the connection was detected (`UserEvent::Disconnected`).
    disconnected_at: Option<Instant>,
    failed: Option<String>,
    host: Box<dyn PipHost>,
    /// Exit the event loop when this PiP's lease is over (standalone viewer); otherwise only
    /// [`App::is_done`] turns true.
    exit_loop: bool,
    done: bool,
    /// `Some(reason)` once the lease is view-only (HUD `VIEW-ONLY (reason)`, no forwarding).
    view_only: Option<String>,
    /// Latest `WindowGeometry` (applied to a PiP created after it arrived).
    geometry: Option<(u32, u32, u32, u32)>,
    /// Debug `input` batches being replayed into the PiP's mapper.
    synth: Vec<SynthRun>,
    /// Debug `pip-size` / `pip-resize` waiting for the window to reach its target size.
    resize: Option<PendingResize>,
    /// `ResizeRequest`s sent for this PiP (debug replies).
    resize_requests: u32,
}

/// Bar / picture / button geometry (window px, `[x, y, w, h]`) and sizes of a PiP for replies and
/// status.
fn chrome_json(pip: &mut Pip) -> Option<serde_json::Map<String, serde_json::Value>> {
    let c = pip.chrome_info();
    let r = |(x, y, w, h): (u32, u32, u32, u32)| serde_json::json!([x, y, w, h]);
    let v = serde_json::json!({
        "pip": [c.window.0, c.window.1],
        "bar": r(c.bar),
        "picture": r(c.picture),
        "button": c.button.map(r),
        "scale_factor": pip.scale_factor(),
    });
    match v {
        serde_json::Value::Object(m) => Some(m),
        _ => None,
    }
}

/// One debug `input` request: steps still to apply, what the mapper produced so far.
struct SynthRun {
    items: VecDeque<(Instant, wb_render::RawInput)>,
    sent: Vec<InputEvent>,
    drag: bool,
    resize: Option<wb_render::ResizeZone>,
    return_click: bool,
    reply: Option<oneshot::Sender<serde_json::Value>>,
}

struct PendingResize {
    /// Target PICTURE size (physical px).
    target: (u32, u32),
    /// `pip-resize`: also wait until the final `ResizeRequest` went out.
    user: bool,
    deadline: Instant,
    reply: oneshot::Sender<serde_json::Value>,
}

/// Events echoed in a debug `input` reply (the rest is only counted).
const SYNTH_REPLY_MAX: usize = 500;

impl App {
    pub fn new(
        sh: Arc<Shared>,
        cmd_tx: mpsc::UnboundedSender<Cmd>,
        latency_log: Option<LineWriter<std::fs::File>>,
    ) -> App {
        Self::with_host(sh, cmd_tx, latency_log, Box::new(NoHost), true)
    }

    /// An `App` with platform hooks; `exit_loop = false` for hosts that multiplex several PiPs.
    pub fn with_host(
        sh: Arc<Shared>,
        cmd_tx: mpsc::UnboundedSender<Cmd>,
        latency_log: Option<LineWriter<std::fs::File>>,
        host: Box<dyn PipHost>,
        exit_loop: bool,
    ) -> App {
        App {
            sh,
            cmd_tx,
            pip: None,
            hud: HudState {
                state_label: "CONNECTING".into(),
                rate_text: "0 KB/s".into(),
                view_only: None,
            },
            probe: BarcodeProbe::default(),
            upload_sample: None,
            upload_times: (0, 0, 0),
            upload_pending: false,
            upload_is_video: false,
            view_size: ViewSizeDebounce::default(),
            last_counter: None,
            latency_log,
            closing: None,
            disconnected_at: None,
            failed: None,
            host,
            exit_loop,
            done: false,
            view_only: None,
            geometry: None,
            synth: Vec::new(),
            resize: None,
            resize_requests: 0,
        }
    }

    /// The lease is over and the PiP is gone (multiplexing hosts drop the `App`).
    #[allow(dead_code)]
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// The PiP exists and is not greyed out.
    #[allow(dead_code)]
    pub fn pip_title(&self) -> Option<String> {
        self.pip.as_ref().map(|p| p.title())
    }

    /// Close the lease from outside (control socket `return`, shutdown): `LeaseEnd { reason }`.
    pub fn close(&mut self, reason: EndReason) {
        if self.disconnected_at.is_some() || self.pip.is_none() {
            return;
        }
        if self.closing.is_none() {
            let _ = self.cmd_tx.send(Cmd::Close(reason));
            self.closing = Some(Instant::now());
        }
    }

    fn finish(&mut self, event_loop: &ActiveEventLoop) {
        self.pip = None;
        self.done = true;
        if self.exit_loop {
            event_loop.exit();
        }
    }

    /// The HUD content to show: the tracked state, plus the `VIEW-ONLY (reason)` badge for a
    /// view-only lease.
    fn shown_hud(&self) -> HudState {
        let mut h = self.hud.clone();
        h.view_only = self.view_only.clone();
        h
    }

    /// Send what the PiP's mapper produced to the origin, plus a due `ResizeRequest`.
    fn flush_input(&mut self) {
        let Some(pip) = self.pip.as_mut() else { return };
        let events = pip.take_input();
        let resize = pip.take_resize_request();
        if self.disconnected_at.is_some() || self.closing.is_some() {
            return;
        }
        for ev in events {
            self.sh.send_input(ev);
        }
        if let Some((w, h)) = resize {
            self.sh.send_resize_request(w, h);
            self.resize_requests += 1;
        }
    }

    /// The title bar's Return button was clicked (real or synthetic): end the lease.
    fn take_return_click(&mut self) -> bool {
        let clicked = self.pip.as_mut().is_some_and(Pip::take_return_click);
        if clicked {
            info!("title bar Return clicked: LeaseEnd UserReturn");
            self.close(EndReason::UserReturn);
        }
        clicked
    }

    fn lease_matches(&self, lease: &Option<String>) -> Result<(), String> {
        let Some(l) = lease else { return Ok(()) };
        let want = u64::from_str_radix(l.trim(), 16).map_err(|_| format!("bad lease id {l:?}"))?;
        let have = self.sh.stats.lease_id.load(Relaxed);
        if want == have {
            Ok(())
        } else {
            Err(format!("no such lease (this PiP: {have:016x})"))
        }
    }

    /// Apply the due steps of the debug `input` runs through the PiP's mapper (the same one real
    /// winit events use), send the result like real input, and answer finished runs.
    fn run_synth(&mut self, now: Instant) {
        if self.synth.is_empty() {
            return;
        }
        let Some(pip) = self.pip.as_mut() else {
            for run in self.synth.drain(..) {
                if let Some(r) = run.reply {
                    let _ = r.send(serde_json::json!({"ok": false, "error": "the PiP is gone"}));
                }
            }
            return;
        };
        for run in &mut self.synth {
            while run.items.front().is_some_and(|(due, _)| *due <= now) {
                if let Some((_, raw)) = run.items.pop_front() {
                    let fed = pip.inject(raw);
                    run.sent.extend(fed.events);
                    run.drag |= fed.drag;
                    run.resize = run.resize.or(fed.resize);
                    run.return_click |= fed.return_click;
                }
            }
        }
        let mut info = serde_json::json!({
            "src": [pip.source_size().0, pip.source_size().1],
            "client": pip.client_rect().map(|(x, y, w, h)| [x, y, w, h]),
            "view_only": pip.is_view_only(),
        });
        if let (Some(o), Some(c)) = (info.as_object_mut(), chrome_json(pip)) {
            o.extend(c);
        }
        let lease = format!("{:016x}", self.sh.stats.lease_id.load(Relaxed));
        self.flush_input();
        let returned = self.take_return_click();
        let mut i = 0;
        while i < self.synth.len() {
            if !self.synth[i].items.is_empty() {
                i += 1;
                continue;
            }
            let run = self.synth.remove(i);
            if let Some(reply) = run.reply {
                let events: Vec<serde_json::Value> = run
                    .sent
                    .iter()
                    .take(SYNTH_REPLY_MAX)
                    .filter_map(|e| serde_json::to_value(e).ok())
                    .collect();
                let mut v = info.clone();
                v["ok"] = true.into();
                v["lease"] = lease.clone().into();
                v["count"] = run.sent.len().into();
                v["events"] = events.into();
                v["drag"] = run.drag.into();
                v["resize"] = run.resize.map(|z| format!("{z:?}")).into();
                v["return_click"] = (run.return_click || returned).into();
                let _ = reply.send(v);
            }
        }
    }

    /// Answer a pending `pip-size` / `pip-resize` once the picture has the target size (and, for
    /// `pip-resize`, the final `ResizeRequest` went out), or on timeout.
    fn check_resize(&mut self, now: Instant) {
        let Some(r) = self.resize.as_ref() else {
            return;
        };
        let Some(pip) = self.pip.as_ref() else {
            if let Some(r) = self.resize.take() {
                let _ = r
                    .reply
                    .send(serde_json::json!({"ok": false, "error": "the PiP is gone"}));
            }
            return;
        };
        let cur = pip.picture_px();
        let matched = cur.0.abs_diff(r.target.0) <= 1 && cur.1.abs_diff(r.target.1) <= 1;
        let settled = !r.user || !pip.resize_in_progress();
        if !(matched && settled) && now < r.deadline {
            return;
        }
        let src = pip.source_size();
        let win = pip.pip_size();
        let bar = pip.bar_height();
        if let Some(r) = self.resize.take() {
            let mut v = serde_json::json!({
                "ok": matched,
                "pip": [win.0, win.1],
                "picture": [cur.0, cur.1],
                "bar_height": bar,
                "target": [r.target.0, r.target.1],
                "src": [src.0, src.1],
                "scale": f64::from(cur.0) / f64::from(src.0.max(1)),
                "resize_requests": self.resize_requests,
            });
            if !matched {
                v["error"] = "the PiP did not reach the requested size in time".into();
            }
            let _ = r.reply.send(v);
        }
    }

    fn on_debug(&mut self, cmd: DebugCmd) {
        let DebugCmd { req, reply } = cmd;
        let fail = |reply: oneshot::Sender<serde_json::Value>, e: String| {
            let _ = reply.send(serde_json::json!({"ok": false, "error": e}));
        };
        let (ViewerRequest::Input { lease, .. }
        | ViewerRequest::PipSize { lease, .. }
        | ViewerRequest::PipResize { lease, .. }
        | ViewerRequest::VideoPixels { lease, .. }) = &req;
        if let Err(e) = self.lease_matches(lease) {
            return fail(reply, e);
        }
        if self.pip.is_none() || self.disconnected_at.is_some() {
            return fail(reply, "no live PiP".into());
        }
        match req {
            ViewerRequest::Input { json, .. } => match parse_synth(&json) {
                Ok(steps) => {
                    let mut due = Instant::now();
                    let items = steps
                        .into_iter()
                        .map(|s| {
                            due += Duration::from_millis(s.delay_ms);
                            (due, s.raw)
                        })
                        .collect();
                    self.synth.push(SynthRun {
                        items,
                        sent: Vec::new(),
                        drag: false,
                        resize: None,
                        return_click: false,
                        reply: Some(reply),
                    });
                    self.run_synth(Instant::now());
                }
                Err(e) => fail(reply, format!("{e:#}")),
            },
            ViewerRequest::PipSize { scale, size, .. } => {
                let Some(pip) = self.pip.as_ref() else { return };
                let src = pip.source_size();
                let (w, h) = match (size, scale) {
                    (Some(s), _) => s,
                    (None, Some(sc)) if sc > 0.0 => (
                        (f64::from(src.0) * sc).round() as u32,
                        (f64::from(src.1) * sc).round() as u32,
                    ),
                    _ => return fail(reply, "pip-size needs --scale S or --size WxH".into()),
                };
                // Viewer-only zoom of the picture area: no ResizeRequest.
                self.start_resize(reply, w, h, false);
            }
            ViewerRequest::VideoPixels { points, .. } => {
                // Answered by the frame reader with the next decoded picture.
                if let Some(old) = lock(&self.sh.pixel_probe).replace(PixelProbe { points, reply })
                {
                    let _ = old.reply.send(serde_json::json!({
                        "ok": false, "error": "superseded by a newer video-pixels request"
                    }));
                }
            }
            ViewerRequest::PipResize { size, .. } => {
                // The interactive path: constant zoom, throttled ResizeRequests.
                self.start_resize(reply, size.0, size.1, true);
            }
        }
    }

    /// Resize the PiP so its PICTURE is `w` x `h` physical px (window = picture + title bar).
    /// `user`: take the interactive-resize path (sends `ResizeRequest`s); else a pure zoom.
    fn start_resize(
        &mut self,
        reply: oneshot::Sender<serde_json::Value>,
        w: u32,
        h: u32,
        user: bool,
    ) {
        let (w, h) = (w.clamp(16, 8192), h.clamp(16, 8192));
        if self.resize.is_some() {
            let _ = reply.send(serde_json::json!({
                "ok": false, "error": "another pip-size / pip-resize is still running"
            }));
            return;
        }
        let Some(pip) = self.pip.as_mut() else { return };
        let (ww, wh) = (w, h + pip.bar_height());
        if user {
            pip.begin_user_resize();
        } else {
            pip.expect_programmatic_resize();
        }
        let pip = self.pip.as_ref().expect("checked above");
        if !self.host.resize(pip, ww, wh) {
            pip.request_size(ww, wh);
        }
        self.resize = Some(PendingResize {
            target: (w, h),
            user,
            deadline: Instant::now() + Duration::from_secs(if user { 5 } else { 3 }),
            reply,
        });
        self.check_resize(Instant::now());
    }

    fn publish_badge(&mut self) {
        if let Some(p) = self.pip.as_mut() {
            *lock(&self.sh.stats.badge) = p.badge_text();
            if let Some(c) = chrome_json(p) {
                self.sh
                    .stats
                    .set_extra("pip_chrome", serde_json::Value::Object(c));
            }
        }
    }

    /// `Some(error)` if the viewer should exit non-zero (no lease / PiP failure).
    pub fn failure(&self) -> Option<&str> {
        self.failed.as_deref()
    }

    pub fn flush_latency_log(&mut self) {
        if let Some(w) = self.latency_log.as_mut() {
            let _ = w.flush();
        }
    }

    fn on_frame(&mut self) {
        self.sh.frame_event.store(false, SeqCst);
        if self.disconnected_at.is_some() {
            return; // frozen
        }
        let Some(pip) = self.pip.as_mut() else { return };
        let mut m = lock(&self.sh.mirror);
        let tiles_dirty = m.full || !m.dirty.is_empty();
        // M7: a new video picture, or the switch back to the mirror (settle applied).
        let pic = if m.show_video { m.video.take() } else { None };
        let to_mirror = !m.show_video && pip.showing_video();
        if !tiles_dirty && pic.is_none() && !to_mirror {
            return;
        }
        let offset = lock(&self.sh.clock).offset_us();
        if tiles_dirty {
            let Some(fr) = FrameRef::new(m.w, m.h, &m.data) else {
                return;
            };
            if m.full || m.dirty.len() * 3 > m.dirty.capacity() {
                pip.upload_all(&fr);
            } else {
                let tiles: Vec<(u16, u16)> = m.dirty.iter().collect();
                pip.upload_tiles(&fr, &tiles);
            }
            if !m.show_video {
                if to_mirror {
                    pip.show_mirror();
                }
                // Decode the barcode now: these are exactly the pixels the next present shows.
                self.upload_sample = self.probe.read(&fr, offset);
                self.upload_times = (m.capture_us, m.applied_us, now_us());
                self.upload_pending = true;
                self.upload_is_video = false;
            }
            m.full = false;
            m.dirty.clear();
        } else if to_mirror {
            pip.show_mirror();
            if let Some(fr) = FrameRef::new(m.w, m.h, &m.data) {
                self.upload_sample = self.probe.read(&fr, offset);
            }
            self.upload_times = (m.capture_us, m.applied_us, now_us());
            self.upload_pending = true;
            self.upload_is_video = false;
        }
        if let Some(p) = pic {
            pip.upload_video_with_chroma(
                p.width,
                p.height,
                &p.y,
                p.y_stride,
                &p.uv,
                p.uv_stride,
                p.full_range,
                p.chroma_444,
            );
            // The latency probe on the picture the next present shows (luma, thresholded).
            self.upload_sample = self.probe.read_luma(&p, (m.w, m.h), offset);
            self.upload_times = (m.video_capture_us, m.video_applied_us, now_us());
            self.upload_pending = true;
            self.upload_is_video = true;
            wb_codec::video::recycle_nv12_planes(p.y, p.uv);
        }
        self.sh
            .stats
            .video_rx
            .showing_video
            .store(pip.showing_video(), Relaxed);
    }

    fn on_presented(&mut self) {
        if !self.upload_pending {
            return; // HUD / hover / resize redraw: no new content
        }
        self.upload_pending = false;
        let present_us = now_us();
        let s = &self.sh.stats;
        s.m.frames_presented.fetch_add(1, Relaxed);
        if std::mem::take(&mut self.upload_is_video) {
            s.video_rx.frames_shown.fetch_add(1, Relaxed);
        }
        if s.first_present_us.load(Relaxed) == 0 {
            s.first_present_us.store(present_us, Relaxed);
            info!("first present");
            emit(serde_json::json!({"event": "first_present", "present_us": present_us}));
        }
        match self.upload_sample.take() {
            Some([counter, render_us]) => {
                if self.last_counter != Some(counter) {
                    self.last_counter = Some(counter);
                    s.barcode_frames.fetch_add(1, Relaxed);
                    // `render_us` is on the origin's clock; `offset` = origin - viewer (heartbeats).
                    let offset = lock(&self.sh.clock).offset_us();
                    let lat = (present_us as i64 - (render_us as i64 - offset)).max(0) as u64;
                    s.m.record_latency_us(lat);
                    s.latency_samples.fetch_add(1, Relaxed);
                    if let Some(w) = self.latency_log.as_mut() {
                        let (cap, app, up) = self.upload_times;
                        let _ = writeln!(
                            w,
                            "{counter},{render_us},{present_us},{lat},{cap},{app},{up},{offset}"
                        );
                    }
                }
            }
            None => {
                s.barcode_misses.fetch_add(1, Relaxed);
            }
        }
    }

    fn request_close(&mut self) {
        if self.closing.is_none() {
            let _ = self.cmd_tx.send(Cmd::Close(EndReason::ViewerClosed));
            self.closing = Some(Instant::now());
        }
    }

    /// [`ApplicationHandler::user_event`] for hosts that multiplex.
    pub fn on_user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Spawn(s) => {
                let mut cfg = PipConfig {
                    title: s.title.clone(),
                    src_w: s.width,
                    src_h: s.height,
                    origin_name: s.origin_name.clone(),
                    process_name: s.process_name.clone(),
                    origin_os: s.origin_os,
                    y_ratio: s.y_ratio,
                    edge: s.edge,
                    app_id: None,
                    size: None,
                    physical_rect: None,
                    view_only: s.view_only || self.view_only.is_some(),
                    raw_keys: s.raw_keys,
                };
                if s.view_only && self.view_only.is_none() {
                    self.view_only = Some("view-only lease".into());
                }
                self.host.prepare(&s, &mut cfg);
                let t0 = Instant::now();
                let host_gpu = self.host.gpu();
                let made = Pip::new_with(event_loop, cfg, host_gpu.as_ref());
                match made {
                    Ok(mut p) => {
                        info!(
                            create_ms = format_args!("{:.1}", t0.elapsed().as_secs_f64() * 1e3),
                            stages = ?p.creation_stages(),
                            "PiP window created"
                        );
                        self.host.created(&s, &p);
                        if let Some((x, y, w, h)) = self.geometry {
                            p.set_client_rect(x, y, w, h);
                        }
                        p.set_hud(self.shown_hud());
                        self.pip = Some(p);
                        self.publish_badge();
                        self.on_frame();
                    }
                    Err(e) => {
                        error!("PiP creation failed: {e}");
                        self.failed = Some(format!("PiP: {e}"));
                        self.request_close();
                    }
                }
            }
            UserEvent::Frame => self.on_frame(),
            UserEvent::Hud(h) => {
                if self.disconnected_at.is_some() {
                    return; // the DISCONNECTED badge stays
                }
                self.hud = h;
                let shown = self.shown_hud();
                if let Some(p) = self.pip.as_mut() {
                    p.set_hud(shown);
                }
                self.publish_badge();
            }
            UserEvent::Geometry { x, y, w, h } => {
                self.geometry = Some((x, y, w, h));
                if let Some(p) = self.pip.as_mut() {
                    p.set_client_rect(x, y, w, h);
                }
            }
            UserEvent::ViewOnly(reason) => {
                if self.view_only.is_some() || self.disconnected_at.is_some() {
                    return;
                }
                info!(%reason, "lease is view-only: input is no longer forwarded");
                self.view_only = Some(reason);
                let shown = self.shown_hud();
                if let Some(p) = self.pip.as_mut() {
                    p.set_view_only();
                    p.set_hud(shown);
                }
                self.publish_badge();
            }
            UserEvent::Debug(cmd) => self.on_debug(cmd),
            UserEvent::Disconnected { reason } => {
                if self.disconnected_at.is_some() {
                    return;
                }
                warn!(%reason, close_in = ?DISCONNECT_CLOSE, "connection to the origin lost: greying out the PiP");
                emit(serde_json::json!({
                    "event": "disconnected", "reason": reason, "at_us": now_us(),
                }));
                match self.pip.as_mut() {
                    Some(p) => {
                        p.set_disconnected();
                        self.disconnected_at = Some(Instant::now());
                        self.sh.stats.disconnected_us.store(now_us(), Relaxed);
                        self.publish_badge();
                    }
                    None => self.finish(event_loop),
                }
            }
            UserEvent::End { reason, ok } => {
                info!(%reason, "lease ended; closing the PiP");
                if !ok && self.failed.is_none() {
                    self.failed = Some(reason);
                }
                if self.pip.is_some() {
                    self.sh.stats.pip_closed_us.store(now_us(), Relaxed);
                }
                self.finish(event_loop);
            }
        }
    }

    /// Does this window event belong to this `App`'s PiP?
    #[allow(dead_code)]
    pub fn owns(&self, window_id: WindowId) -> bool {
        self.pip
            .as_ref()
            .is_some_and(|p| p.window_id() == window_id)
    }

    /// [`ApplicationHandler::window_event`] for hosts that multiplex.
    pub fn on_window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(pip) = self.pip.as_mut() else { return };
        if window_id != pip.window_id() {
            return;
        }
        let resp = pip.handle_window_event(&event);
        match resp {
            PipResponse::Close => {
                info!("PiP closed by the user");
                if self.disconnected_at.is_some() {
                    self.finish(event_loop);
                    return;
                } else {
                    self.request_close();
                }
            }
            PipResponse::Presented(_) => {
                self.on_presented();
                self.publish_badge();
            }
            PipResponse::None => {}
        }
        self.flush_input();
        self.check_resize(Instant::now());
        self.take_return_click();
    }

    /// Housekeeping after events: parked HUD changes, the DISCONNECTED close timer, the close
    /// fallback. Returns when this `App` wants to be woken next (`None`: only by events).
    pub fn poll(&mut self, event_loop: &ActiveEventLoop) -> Option<Instant> {
        let now = Instant::now();
        let mut wake = None;
        if let Some(pip) = self.pip.as_mut()
            && let Some(d) = pip.next_deadline()
        {
            if d <= now {
                pip.tick();
            }
            wake = pip.next_deadline();
        }
        if self.done {
            return None;
        }
        self.flush_input();
        self.run_synth(now);
        self.check_resize(now);
        // M7: report the picture size to the origin (it encodes video at most this big).
        if self.sh.video_enabled.load(Relaxed)
            && self.disconnected_at.is_none()
            && let Some(pip) = self.pip.as_ref()
            && let Some(s) = self.view_size.update(now, pip.picture_px())
            && self.sh.send_view_size(s.0, s.1)
        {
            self.view_size.mark_sent(s);
        }
        // Wake for a pending change, or retry the first report until the lease's control writer
        // exists (the PiP can appear a moment before it).
        let view_retry = if self.sh.video_enabled.load(Relaxed)
            && self.pip.is_some()
            && self.disconnected_at.is_none()
        {
            self.view_size.deadline().or_else(|| {
                self.view_size
                    .sent()
                    .is_none()
                    .then(|| now + Duration::from_millis(100))
            })
        } else {
            None
        };
        for d in self
            .synth
            .iter()
            .filter_map(|r| r.items.front().map(|(d, _)| *d))
            .chain(self.resize.as_ref().map(|r| r.deadline))
            .chain(view_retry)
        {
            wake = Some(wake.map_or(d, |w: Instant| w.min(d)));
        }
        if let Some(t) = self.disconnected_at {
            let d = t + DISCONNECT_CLOSE;
            if now >= d {
                info!(
                    "DISCONNECTED PiP closing ({:?} after detection)",
                    t.elapsed()
                );
                let at = now_us();
                emit(serde_json::json!({
                    "event": "pip_closed", "after_ms": t.elapsed().as_millis() as u64,
                    "at_us": at,
                }));
                self.sh.stats.pip_closed_us.store(at, Relaxed);
                self.finish(event_loop);
                return None;
            }
            wake = Some(wake.map_or(d, |w: Instant| w.min(d)));
        }
        if let Some(c) = self.closing {
            // The network task normally ends the lease; this is the fallback.
            let d = c + Duration::from_secs(1);
            if now >= d {
                self.finish(event_loop);
                return None;
            }
            wake = Some(wake.map_or(d, |w: Instant| w.min(d)));
        }
        wake
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        self.on_user_event(event_loop, event);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        self.on_window_event(event_loop, window_id, event);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let wake = self.poll(event_loop);
        if !self.done {
            event_loop.set_control_flow(match wake {
                Some(d) => ControlFlow::WaitUntil(d),
                None => ControlFlow::Wait,
            });
        }
    }
}

/// A latency CSV (one row per newly presented barcode frame) with its header written.
pub fn latency_writer(p: &std::path::Path) -> Result<LineWriter<std::fs::File>> {
    let mut w = LineWriter::new(
        std::fs::File::create(p).with_context(|| format!("create {}", p.display()))?,
    );
    writeln!(
        w,
        "counter,barcode_us,present_us,latency_us,capture_us,applied_us,upload_us,clock_offset_us"
    )?;
    Ok(w)
}

pub fn run(a: ViewerArgs) -> Result<()> {
    let (id, pins) = load_trust(a.testbed.as_deref())?;
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .context("event loop")?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let stats = Arc::new(AppStats::new("viewer"));
    let sh = Shared::new(stats.clone(), event_loop.create_proxy());
    let latency_log = match &a.latency_log {
        Some(p) => Some(latency_writer(p)?),
        None => None,
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .thread_name("wb-viewer")
        .build()?;
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    rt.spawn(stats::serve(stats.clone()));
    rt.spawn(hud_task(sh.clone()));
    // Debug endpoint for `windowbridge input` / `pip-size` (a second viewer on the machine just
    // goes without it).
    {
        let _g = rt.enter();
        match crate::control::bind_viewer() {
            Ok(ctl) => {
                let sh = sh.clone();
                rt.spawn(crate::control::serve_viewer(
                    ctl,
                    move |inc: crate::control::Incoming<ViewerRequest>| {
                        sh.send(UserEvent::Debug(DebugCmd {
                            req: inc.req,
                            reply: inc.reply,
                        }));
                    },
                ));
            }
            Err(e) => warn!("viewer debug endpoint unavailable: {e:#}"),
        }
    }
    {
        let sh = sh.clone();
        let addr = a.connect;
        let listen = a.listen;
        let (video, video_notes) = if a.no_video {
            (Capabilities::empty(), vec!["disabled (--no-video)".into()])
        } else {
            probe_decoders()
        };
        info!(
            hevc = video.contains(Capabilities::VIDEO_HEVC),
            h264 = video.contains(Capabilities::VIDEO_H264),
            decoders = ?video_notes,
            "viewer video decoder probe"
        );
        let max_video = detect_video_cap(video, &video_notes);
        let opts = SessionOptions {
            apply_delay: Duration::from_millis(a.debug_apply_delay_ms),
            no_ack: a.debug_no_ack,
            video,
            max_video,
            ..SessionOptions::default()
        };
        rt.spawn(async move {
            let res = match listen {
                None => net_main(sh.clone(), addr, id, pins, cmd_rx, opts).await,
                Some(l) => listen_main(sh.clone(), l, id, pins, cmd_rx, opts).await,
            };
            let ev = match res {
                Ok(SessionEnd::Ended(reason)) => UserEvent::End { reason, ok: true },
                Ok(SessionEnd::Lost(reason)) => UserEvent::Disconnected { reason },
                Err(e) => {
                    error!("{e:#}");
                    UserEvent::End {
                        reason: format!("{e:#}"),
                        ok: false,
                    }
                }
            };
            sh.send(ev);
        });
    }
    if let Some(s) = a.exit_after {
        let (tx, sh) = (cmd_tx.clone(), sh.clone());
        let end_reason = a.end_reason;
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64(s.max(0.0))).await;
            info!("--exit-after reached");
            let _ = tx.send(Cmd::Close(end_reason));
            tokio::time::sleep(Duration::from_secs(1)).await;
            sh.send(UserEvent::End {
                reason: "exit-after".into(),
                ok: true,
            });
        });
    }
    let mut app = App::new(sh, cmd_tx, latency_log);
    event_loop.run_app(&mut app).context("event loop")?;
    app.flush_latency_log();
    rt.shutdown_timeout(Duration::from_millis(300));
    match app.failure() {
        Some(e) => bail!("viewer failed: {e}"),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn view_size_first_report_is_immediate_then_debounced() {
        let t0 = Instant::now();
        let mut d = ViewSizeDebounce::default();
        assert_eq!(d.update(t0, (0, 0)), None, "minimised: nothing");
        assert_eq!(d.update(t0, (1920, 1080)), Some((1920, 1080)));
        // Not sent yet (no lease): asked again.
        assert_eq!(d.update(t0 + 10 * MS, (1920, 1080)), Some((1920, 1080)));
        d.mark_sent((1920, 1080));
        assert_eq!(d.update(t0 + 20 * MS, (1920, 1080)), None);
        assert_eq!(d.deadline(), None);
        // A drag: every new size restarts the 200 ms.
        assert_eq!(d.update(t0 + 100 * MS, (1600, 900)), None);
        assert_eq!(d.deadline(), Some(t0 + 300 * MS));
        assert_eq!(d.update(t0 + 250 * MS, (1500, 844)), None);
        assert_eq!(d.update(t0 + 449 * MS, (1500, 844)), None);
        assert_eq!(d.update(t0 + 450 * MS, (1500, 844)), Some((1500, 844)));
        d.mark_sent((1500, 844));
        assert_eq!(d.deadline(), None);
        // Back to the sent size before the delay: nothing to send.
        assert_eq!(d.update(t0 + 500 * MS, (1400, 788)), None);
        assert_eq!(d.update(t0 + 550 * MS, (1500, 844)), None);
        assert_eq!(d.deadline(), None);
    }

    fn pic() -> Nv12Frame {
        Nv12Frame {
            width: 4,
            height: 2,
            y: vec![16; 8],
            y_stride: 4,
            uv: vec![128; 4],
            uv_stride: 4,
            full_range: false,
            chroma_444: false,
        }
    }

    #[test]
    fn video_is_shown_until_the_settle_batch_is_applied() {
        let mut m = Mirror::new();
        m.realloc(64, 64);
        assert!(!m.show_video);
        m.put_video(pic(), 1);
        assert!(m.show_video && m.video.is_some());
        // Tiles during the motion (pending from DELTA, fallback) update the hidden mirror only.
        m.tiles_applied(false);
        assert!(m.show_video);
        m.video = None; // uploaded
        m.put_video(pic(), 2);
        // Only the settle batch's last part switches back, and drops a not-yet-shown picture.
        m.tiles_applied(true);
        assert!(!m.show_video && m.video.is_none());
        // The next episode shows video again; a resize goes back to tiles.
        m.put_video(pic(), 3);
        assert!(m.show_video);
        m.realloc(32, 32);
        assert!(!m.show_video && m.video.is_none());
    }

    #[test]
    fn video_cap_selection_for_pi4_pi5_and_desktop() {
        assert_eq!(
            video_cap_for_arch_and_model("aarch64", Some("Raspberry Pi 4 Model B Rev 1.5"), true),
            (1920, 1080, 60)
        );
        assert_eq!(
            video_cap_for_arch_and_model("aarch64", Some("Raspberry Pi 5 Model B Rev 1.0"), true),
            (3840, 2160, 60)
        );
        assert_eq!(
            video_cap_for_arch_and_model("aarch64", Some("Raspberry Pi 5 Model B Rev 1.0"), false),
            (1920, 1080, 60)
        );
        assert_eq!(
            video_cap_for_arch_and_model("aarch64", None, false),
            (1920, 1080, 60)
        );
        assert_eq!(
            video_cap_for_arch_and_model("x86_64", None, true),
            (4096, 2304, 60)
        );
        assert_eq!(
            parse_video_cap_override("1920x1080@30"),
            Some((1920, 1080, 30))
        );
        assert_eq!(parse_video_cap_override("1280x720"), Some((1280, 720, 60)));
        assert_eq!(parse_video_cap_override("bad"), None);
    }
}

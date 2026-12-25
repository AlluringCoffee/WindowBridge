//! The lease pipeline shared by `origin` (M2) and `agent` (M3): the WGC callback copies dirty
//! tiles, diffs, drives the codec machine and the pending set; tokio runs one sender per lease
//! (one batch in flight), the codec timer, the control writer and heartbeats.
//!
//! M7 motion mode (only when both sides negotiated a video codec, [`VideoCfg`]): while the codec
//! machine is in MOTION, the capture encodes every frame on the GPU before any CPU work
//! ([`VideoSink`] on [`Shared`]); the encoded access units queue here and the sender writes them
//! as `Frame::Video` ahead of tiles, under the same `FrameAck` window. The capture keeps reading
//! back at <= 15 Hz so the differ still sees when the motion stops; at SETTLE the timer first
//! flushes the newest unmapped copy ([`CaptureFlush::flush_then`]) and the settle batch resends,
//! losslessly and in one batch, every tile whose newest pixels differ from the viewer's mirror
//! (`SenderState::sent`), so `VerifyHashes` matches afterwards.

use crate::common::{RateLimit, now_us, write_msg};
use crate::stats::{AppStats, LeaseStats};
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::{Relaxed, SeqCst};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc, watch};
use tracing::{debug, info, warn};
use wb_codec::video::{
    DEFAULT_FPS, EncodedFrame, VideoCodec, VideoError, VideoParams, default_bitrate, fit_video_size,
};
use wb_core::ack::{MAX_PART_BYTES, MAX_UNACKED, TILE_OVERHEAD};
use wb_core::{
    AckWindow, Action, CodecMachine, CodecState, CodecTuning, PendingSet, TileGrid, tile_hash,
};
use wb_proto::{BPP, Control, Frame, FrameRef, TILE, Tile, tile_grid, tile_rect};
use wb_win32::{CaptureFlush, CapturedFrame, ENCODER_IDLE, VideoDecision, VideoSink};

pub const HEARTBEAT: Duration = Duration::from_millis(500);
/// Keep each TileBatch message <= 8 MiB (split with the same frame_seq); the viewer acks every
/// part and the origin's `AckWindow` counts them.
const MAX_PART: usize = MAX_PART_BYTES;
/// Motion mode: map the newest copy once no frame arrived for this long (the window may have
/// stopped changing; WGC then sends nothing more).
const QUIET_FLUSH: Duration = Duration::from_millis(50);
/// Origin-side limit on honoured `KeyframeRequest`s (the viewer sends at most 1/s).
const KEYFRAME_REQUEST_MIN: Duration = Duration::from_millis(250);
/// Consecutive encoder errors after which the episode falls back to tiles.
const MAX_ENCODE_ERRORS: u32 = 3;
/// `ViewSize` values are clamped to this (anything larger is nonsense or hostile).
const MAX_VIEW_DIM: u32 = 16_384;

/// Video settings of a lease: both sides advertised `codec` (M7 negotiation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoCfg {
    pub codec: VideoCodec,
    /// `"nvenc-hevc"`, `"nvenc-hevc-444"`, `"nvenc-h264"`, `"mf-hevc"`, `"mf-h264"`, ...
    pub backend_name: &'static str,
    /// `--video-max-mbps` in bit/s.
    pub max_bitrate_bps: u32,
    /// Encoder's encoded-size limits for `codec` (inclusive), intersected with receiver `VideoCap`.
    pub min: (u32, u32),
    pub max: (u32, u32),
    /// Receiver FPS cap (`DEFAULT_FPS` = 60 when uncapped).
    pub max_fps: u32,
    /// Negotiated YUV 4:4:4 HEVC mode.
    pub chroma_444: bool,
}

impl VideoCfg {
    pub fn backend(&self) -> &'static str {
        self.backend_name
    }
}

/// Encoded size for a `cap` capture shown in a `view` picture (`wb_codec::video::fit_video_size`),
/// clamped into NVENC's `[min, max]` keeping the aspect; `None` when it cannot be encoded (tiles).
pub fn video_size(
    cap: (u32, u32),
    view: (u32, u32),
    min: (u32, u32),
    max: (u32, u32),
) -> Option<(u32, u32)> {
    let mut s = fit_video_size(cap.0, cap.1, view.0, view.1);
    if s.0 > max.0 || s.1 > max.1 {
        let m = fit_video_size(cap.0, cap.1, max.0, max.1);
        if m.0 < s.0 {
            s = m;
        }
    }
    (s.0 >= min.0 && s.1 >= min.1 && s.0 <= max.0 && s.1 <= max.1).then_some(s)
}

/// The capture's per-frame decision while video is active (pure): encode unless `MAX_UNACKED`
/// video frames/batches are already in flight or queued â€” then skip the frame (never drop an
/// encoded one).
#[allow(clippy::too_many_arguments)]
pub fn video_decision(
    in_flight: u64,
    queued: usize,
    size: (u32, u32),
    codec: VideoCodec,
    max_bitrate_bps: u32,
    max_fps: u32,
    chroma_444: bool,
    force_idr: bool,
) -> VideoDecision {
    if in_flight + queued as u64 >= MAX_UNACKED {
        return VideoDecision::Skip;
    }
    let fps = if max_fps == 0 {
        DEFAULT_FPS
    } else {
        max_fps.clamp(1, DEFAULT_FPS)
    };
    VideoDecision::Encode {
        params: VideoParams {
            codec,
            width: size.0,
            height: size.1,
            fps,
            bitrate_bps: default_bitrate(size.0, size.1, fps, max_bitrate_bps),
            chroma_444,
        },
        force_idr,
    }
}

/// Every tile whose pixels differ between `a` and `b` (both tight `w` x `h` BGRA; different
/// lengths = every tile), row-major. The settle resend set: `a` = newest capture, `b` = the
/// viewer's mirror as sent.
pub fn differing_tiles(a: &[u8], b: &[u8], w: u32, h: u32) -> Vec<(u16, u16)> {
    let (cols, rows) = tile_grid(w, h);
    let all = (0..rows).flat_map(|ty| (0..cols).map(move |tx| (tx as u16, ty as u16)));
    if a.len() != b.len() || a.len() != w as usize * h as usize * BPP {
        return all.collect();
    }
    let stride = w as usize * BPP;
    all.filter(|&(tx, ty)| {
        let r = tile_rect(w, h, u32::from(tx), u32::from(ty));
        let n = r.w as usize * BPP;
        (r.y..r.y + r.h).any(|y| {
            let o = y as usize * stride + r.x as usize * BPP;
            a[o..o + n] != b[o..o + n]
        })
    })
    .collect()
}

/// One encoded access unit waiting for the sender.
struct QueuedAu {
    au: EncodedFrame,
    codec: VideoCodec,
    capture_us: u64,
}

/// Motion-video control of one lease, shared by the capture thread ([`VideoSink`]), the timer,
/// the sender and the control reader (`ViewSize`, `KeyframeRequest`).
struct VideoLink {
    cfg: Option<VideoCfg>,
    /// Producing video now (MOTION, and video usable in this episode). Read by the capture.
    active: AtomicBool,
    queue: Mutex<VecDeque<QueuedAu>>,
    ctl: Mutex<VideoCtl>,
}

#[derive(Default)]
struct VideoCtl {
    /// Latest `ViewSize` (0x0 = unknown: encode at the capture size).
    view: (u32, u32),
    /// Receiver `Control::VideoCap` override (`(0, 0)` = use `cfg.max`).
    peer_max: (u32, u32),
    /// Receiver FPS cap override (`0` = use `cfg.max_fps`).
    peer_fps: u32,
    force_idr: bool,
    /// Video failed in this episode: tiles until it ends (retried at the next one).
    failed: bool,
    consecutive_errors: u32,
    logged_error: bool,
    /// Arrival of the newest motion copy the capture has not mapped yet.
    unmapped: Option<Instant>,
    keyframe_limit: Option<RateLimit>,
    /// Settle bookkeeping: the last change of the episode and the settle batch's `frame_seq`.
    settle_from: Option<Instant>,
    settle_seq: Option<u64>,
    /// Release the idle encoder at this time (one-shot after an episode).
    release_at: Option<Instant>,
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Newest captured pixels (only dirty tiles are copied in), owned by the origin.
pub struct Latest {
    pub w: u32,
    pub h: u32,
    data: Vec<u8>,
    /// Bumped on every size change: the sender then sends a complete, non-delta batch.
    generation: u64,
    capture_us: u64,
}

/// Per-second capture timing summary (logged from the callback; no timer of its own).
#[derive(Default)]
struct FrameTiming {
    since: Option<Instant>,
    last_arrival: Option<Instant>,
    n: u32,
    readback_us: Vec<u64>,
    work_us: Vec<u64>,
    gap_us: Vec<u64>,
    /// DWM composition -> our handler (WGC delivery delay).
    age_us: Vec<i64>,
}

impl FrameTiming {
    fn add(&mut self, now: Instant, readback_us: u64, work_us: u64, age_us: i64) {
        self.age_us.push(age_us);
        let since = *self.since.get_or_insert(now);
        if let Some(l) = self.last_arrival {
            self.gap_us.push(now.duration_since(l).as_micros() as u64);
        }
        self.last_arrival = Some(now);
        self.n += 1;
        self.readback_us.push(readback_us);
        self.work_us.push(work_us);
        if now.duration_since(since) >= Duration::from_secs(1) {
            let p = |v: &mut Vec<u64>, q: usize| {
                v.sort_unstable();
                v.get((v.len() * q / 100).min(v.len().saturating_sub(1)))
                    .copied()
                    .unwrap_or(0)
            };
            info!(
                frames = self.n,
                readback_p50 = p(&mut self.readback_us, 50),
                readback_p95 = p(&mut self.readback_us, 95),
                work_p50 = p(&mut self.work_us, 50),
                work_p95 = p(&mut self.work_us, 95),
                gap_p50 = p(&mut self.gap_us, 50),
                gap_max = p(&mut self.gap_us, 100),
                frame_time_to_arrival_p50 = {
                    self.age_us.sort_unstable();
                    self.age_us.get(self.age_us.len() / 2).copied().unwrap_or(0)
                },
                "capture timing (us)"
            );
            *self = FrameTiming {
                last_arrival: self.last_arrival,
                ..Default::default()
            };
        }
    }
}

pub struct Shared {
    /// Process-wide counters (totals; the scalars mirror the newest lease).
    pub stats: Arc<AppStats>,
    /// This lease's own counters (M7: several leases share one `AppStats`).
    pub lease: Arc<LeaseStats>,
    timing: Mutex<FrameTiming>,
    pub latest: Mutex<Latest>,
    grid: Mutex<Option<TileGrid>>,
    machine: Mutex<CodecMachine>,
    pending: PendingSet,
    /// The pending set contains a settle resend.
    settle: AtomicBool,
    verify_req: AtomicBool,
    send_wake: Notify,
    timer_wake: Notify,
    /// Written-but-un-acked batches of this lease (`Control::FrameAck`, M4).
    acks: Mutex<AckWindow>,
    ack_wake: Notify,
    pub first_frame: Notify,
    pub have_frame: AtomicBool,
    pub closed: watch::Sender<bool>,
    /// M7 motion video of this lease.
    video: VideoLink,
    /// The capture's motion-mode flush handle (set once the capture runs).
    flusher: Mutex<Option<CaptureFlush>>,
}

impl Shared {
    pub fn new(stats: Arc<AppStats>) -> Arc<Shared> {
        Self::with_video(stats, None)
    }

    /// A lease whose MOTION goes as `video` (negotiated with the viewer); `None` = tiles only.
    pub fn with_video(stats: Arc<AppStats>, video: Option<VideoCfg>) -> Arc<Shared> {
        let (closed, _) = watch::channel(false);
        let lease = Arc::new(LeaseStats::default());
        if let Some(v) = &video {
            lease.video.set_backend(v.backend());
        }
        Arc::new(Shared {
            stats,
            lease,
            timing: Mutex::new(FrameTiming::default()),
            latest: Mutex::new(Latest {
                w: 0,
                h: 0,
                data: Vec::new(),
                generation: 0,
                capture_us: 0,
            }),
            grid: Mutex::new(None),
            machine: Mutex::new(CodecMachine::new(CodecTuning {
                motion_lossy: video.is_some(),
                ..CodecTuning::default()
            })),
            pending: PendingSet::new(),
            settle: AtomicBool::new(false),
            verify_req: AtomicBool::new(false),
            send_wake: Notify::new(),
            timer_wake: Notify::new(),
            acks: Mutex::new(AckWindow::default()),
            ack_wake: Notify::new(),
            first_frame: Notify::new(),
            have_frame: AtomicBool::new(false),
            closed,
            video: VideoLink {
                cfg: video,
                active: AtomicBool::new(false),
                queue: Mutex::new(VecDeque::new()),
                ctl: Mutex::new(VideoCtl::default()),
            },
            flusher: Mutex::new(None),
        })
    }

    /// The capture runs: its motion-mode flush handle.
    pub fn set_flusher(&self, f: CaptureFlush) {
        *lock(&self.flusher) = Some(f);
    }

    /// The viewer applied one part of batch `frame_seq` (`Control::FrameAck`, one per part).
    pub fn on_ack(&self, frame_seq: u64) {
        let settled = {
            let mut a = lock(&self.acks);
            a.on_ack(frame_seq);
            let mut c = lock(&self.video.ctl);
            match c.settle_seq {
                Some(s) if a.acked_through(s) => {
                    c.settle_seq = None;
                    c.settle_from.take()
                }
                _ => None,
            }
        };
        if let Some(t) = settled {
            let ms = t.elapsed().as_millis() as u64;
            self.lease.video.settle_ms_last.store(ms, Relaxed);
            debug!(settle_ms = ms, "settle batch applied by the viewer");
        }
        self.stats.acks_received.fetch_add(1, Relaxed);
        self.lease.acks_received.fetch_add(1, Relaxed);
        self.ack_wake.notify_one();
    }

    /// `Control::ViewSize` from the lease's owner: encode at most this big (latest wins).
    pub fn set_view_size(&self, width: u32, height: u32) {
        let v = (width.min(MAX_VIEW_DIM), height.min(MAX_VIEW_DIM));
        lock(&self.video.ctl).view = v;
        self.lease.video.view_width.store(u64::from(v.0), Relaxed);
        self.lease.video.view_height.store(u64::from(v.1), Relaxed);
        debug!(w = v.0, h = v.1, "ViewSize");
    }

    /// `Control::VideoCap` from the receiver (Phase 5, e.g. `1080p60` on Raspberry Pi 4): clamp
    /// encoded dimensions and frame rate.
    pub fn set_peer_video_cap(&self, max_w: u32, max_h: u32, max_fps: u32) {
        let mut c = lock(&self.video.ctl);
        if max_w > 0 && max_h > 0 {
            c.peer_max = (max_w.min(MAX_VIEW_DIM), max_h.min(MAX_VIEW_DIM));
        }
        if max_fps > 0 {
            c.peer_fps = max_fps.clamp(1, DEFAULT_FPS);
        }
    }

    /// `Control::KeyframeRequest` from the lease's owner: the next encoded frame is an IDR
    /// (rate-limited). Returns whether it was honoured.
    pub fn on_keyframe_request(&self) -> bool {
        self.lease.video.keyframe_requests.fetch_add(1, Relaxed);
        let mut c = lock(&self.video.ctl);
        let ok = c
            .keyframe_limit
            .get_or_insert(RateLimit::new(KEYFRAME_REQUEST_MIN))
            .allow(Instant::now());
        if ok {
            c.force_idr = true;
            self.lease.video.keyframes_forced.fetch_add(1, Relaxed);
        }
        ok
    }

    /// A MOTION episode starts (machine state just became MOTION): video from the next frame,
    /// starting with an IDR. Returns whether video carries this episode. Call with `latest`
    /// locked (the caller drops the pending tiles: the settle covers them).
    fn begin_episode(&self) -> bool {
        if self.video.cfg.is_none() {
            return false;
        }
        let mut c = lock(&self.video.ctl);
        if c.failed {
            return false;
        }
        c.force_idr = true;
        c.consecutive_errors = 0;
        c.release_at = None;
        c.unmapped = None;
        self.video.active.store(true, SeqCst);
        self.lease.video.motion_episodes.fetch_add(1, Relaxed);
        true
    }

    /// The episode settled: video off, retry it next episode, settle timing, idle release.
    /// Call with `latest` locked.
    fn end_episode(&self, last_change: Option<Instant>, now: Instant) {
        self.video.active.store(false, SeqCst);
        let mut c = lock(&self.video.ctl);
        c.failed = false;
        c.settle_from = last_change;
        c.release_at = Some(now + ENCODER_IDLE + Duration::from_secs(1));
        self.lease.video.settles.fetch_add(1, Relaxed);
        self.lease.video.end_window();
    }

    /// Video failed for this episode: tiles until it ends. A settle batch (exact, against the
    /// viewer's mirror) goes out at once so the viewer switches back to its mirror.
    fn video_fallback(&self, why: &str) {
        let lease = self.lease.lease_id.load(Relaxed);
        {
            let mut c = lock(&self.video.ctl);
            if c.failed {
                return;
            }
            c.failed = true;
            if !c.logged_error {
                c.logged_error = true;
                warn!(
                    lease = format_args!("{lease:016x}"),
                    "motion video unavailable, this episode falls back to tiles: {why}"
                );
            } else {
                debug!(
                    lease = format_args!("{lease:016x}"),
                    "video fallback: {why}"
                );
            }
        }
        self.video.active.store(false, SeqCst);
        self.lease.video.fallbacks.fetch_add(1, Relaxed);
        {
            let _l = lock(&self.latest);
            lock(&self.machine).set_motion_lossy(false);
            self.settle.store(true, SeqCst);
        }
        self.send_wake.notify_one();
    }

    /// When the timer must run next: the codec deadline, the quiet-flush of an unmapped motion
    /// copy, the idle-encoder release.
    fn timer_deadline(&self) -> Option<Instant> {
        let d = lock(&self.machine).next_deadline();
        let c = lock(&self.video.ctl);
        let q = if self.video.active.load(SeqCst) {
            c.unmapped.map(|t| t + QUIET_FLUSH)
        } else {
            None
        };
        [d, q, c.release_at].into_iter().flatten().min()
    }

    /// One codec-timer step (inside the capture's flush lock when video is configured).
    fn timer_step(&self, now: Instant) -> (Option<Action>, CodecState) {
        let (r, s, last_change, ended) = {
            let mut m = lock(&self.machine);
            let before = m.state();
            let last_change = m.next_deadline().map(|d| d - m.tuning().settle);
            let r = m.on_timer(now);
            let s = m.state();
            self.set_codec_state(s);
            let ended = before == CodecState::Motion && s != CodecState::Motion;
            if ended {
                m.set_motion_lossy(self.video.cfg.is_some());
            }
            (r, s, last_change, ended)
        };
        if let Some(Action::Settle { resend }) = &r {
            let _l = lock(&self.latest);
            self.pending.add(resend);
            self.settle.store(true, SeqCst);
            if ended && self.video.cfg.is_some() {
                self.end_episode(last_change, now);
            }
            debug!(tiles = resend.len(), "settle resend");
        }
        (r, s)
    }

    /// Codec state of this lease (and the process scalar, which `AppStats::snapshot` overrides
    /// with the newest lease's when several run).
    fn set_codec_state(&self, s: CodecState) {
        self.stats.m.set_codec_state(s);
        self.lease.set_codec_state(s);
    }

    /// Current capture size (0x0 before the first frame).
    pub fn size(&self) -> (u32, u32) {
        let l = lock(&self.latest);
        (l.w, l.h)
    }
}

/// Copy the given tiles' rows from `src` to `dst` (both tight `w` x `h` BGRA). When more than
/// half the grid is listed, one whole-buffer copy is cheaper than per-row copies.
fn copy_tiles(dst: &mut [u8], src: &[u8], w: u32, h: u32, tiles: &[(u16, u16)]) {
    let (cols, rows) = tile_grid(w, h);
    if tiles.len() * 2 > cols as usize * rows as usize && dst.len() == src.len() {
        dst.copy_from_slice(src);
        return;
    }
    let tiles = tiles.iter().copied();
    let stride = w as usize * BPP;
    for (tx, ty) in tiles {
        let r = tile_rect(w, h, u32::from(tx), u32::from(ty));
        let n = r.w as usize * BPP;
        for y in r.y..r.y + r.h {
            let o = y as usize * stride + r.x as usize * BPP;
            dst[o..o + n].copy_from_slice(&src[o..o + n]);
        }
    }
}

impl Shared {
    /// WGC callback: copy dirty tiles, diff, codec machine, pending set, wake the sender.
    pub fn on_frame(&self, f: CapturedFrame<'_>) {
        let now = Instant::now();
        // Motion-mode readbacks are delivered after the frame arrived (decimated / flushed): the
        // codec machine and the wall clock use the arrival.
        let wall =
            now_us().saturating_sub(now.saturating_duration_since(f.arrived).as_micros() as u64);
        self.stats.m.frames_arrived.fetch_add(1, Relaxed);
        self.lease.frames_arrived.fetch_add(1, Relaxed);
        let frame = f.frame();
        if f.data.len() != f.width as usize * f.height as usize * BPP {
            return;
        }
        let dirty = {
            let mut g = lock(&self.grid);
            let grid = g.get_or_insert_with(|| TileGrid::new(f.width, f.height));
            grid.diff(&frame, f.hint.as_deref())
        };
        if dirty.is_empty() {
            self.stats.m.frames_dropped_unchanged.fetch_add(1, Relaxed);
            self.lease.frames_dropped_unchanged.fetch_add(1, Relaxed);
            lock(&self.timing).add(
                now,
                f.capture_us,
                now.elapsed().as_micros() as u64,
                f.arrival_age_us,
            );
            return;
        }
        let was_frozen;
        {
            // The pending set is updated under the `latest` lock so the sender's take + copy is
            // consistent with the pixels.
            let mut l = lock(&self.latest);
            if l.w != f.width || l.h != f.height || l.data.len() != f.data.len() {
                l.w = f.width;
                l.h = f.height;
                l.data = f.data.to_vec();
                l.generation += 1;
                for (cw, ch) in [
                    (&self.stats.capture_width, &self.stats.capture_height),
                    (&self.lease.capture_width, &self.lease.capture_height),
                ] {
                    cw.store(u64::from(f.width), Relaxed);
                    ch.store(u64::from(f.height), Relaxed);
                }
                info!(w = f.width, h = f.height, "capture size");
            } else {
                let list: Vec<(u16, u16)> = dirty.iter().collect();
                copy_tiles(&mut l.data, f.data, f.width, f.height, &list);
            }
            l.capture_us = wall;
            let mut m = lock(&self.machine);
            let before = m.state();
            was_frozen = before == CodecState::Frozen;
            let action = m.on_frame(f.arrived, &dirty);
            let after = m.state();
            self.set_codec_state(after);
            drop(m);
            if before != CodecState::Motion && after == CodecState::Motion && self.begin_episode() {
                // Video carries the episode: tiles still pending from DELTA would only update the
                // hidden mirror; the exact settle batch covers them.
                let _ = self.pending.take();
            }
            match &action {
                Action::SendTiles { lossy: true, .. } if self.video.active.load(SeqCst) => {}
                Action::SendTiles { tiles, .. } => self.pending.add(tiles),
                _ => {}
            }
        }
        if !self.have_frame.swap(true, SeqCst) {
            self.stats.first_frame_us.store(wall, Relaxed);
            self.lease.first_frame_us.store(wall, Relaxed);
            self.first_frame.notify_one();
        }
        if was_frozen {
            self.timer_wake.notify_one();
        }
        self.send_wake.notify_one();
        lock(&self.timing).add(
            now,
            f.capture_us,
            now.elapsed().as_micros() as u64,
            f.arrival_age_us,
        );
    }
}

/// The capture's motion-mode hooks (capture thread, inside the capture's frame lock).
impl VideoSink for Shared {
    fn decide(&self, width: u32, height: u32) -> VideoDecision {
        let Some(cfg) = self.video.cfg else {
            return VideoDecision::Off;
        };
        if !self.video.active.load(SeqCst) {
            return VideoDecision::Off;
        }
        let in_flight = lock(&self.acks).in_flight();
        let queued = lock(&self.video.queue).len();
        let mut c = lock(&self.video.ctl);
        let eff_max = if c.peer_max.0 > 0 && c.peer_max.1 > 0 {
            (cfg.max.0.min(c.peer_max.0), cfg.max.1.min(c.peer_max.1))
        } else {
            cfg.max
        };
        let eff_fps = if c.peer_fps > 0 {
            cfg.max_fps.min(c.peer_fps)
        } else {
            cfg.max_fps
        };
        let Some(size) = video_size((width, height), c.view, cfg.min, eff_max) else {
            drop(c);
            self.video_fallback(&format!(
                "a {width}x{height} capture cannot be encoded within size limits ({:?}..={eff_max:?})",
                cfg.min
            ));
            return VideoDecision::Off;
        };
        let d = video_decision(
            in_flight,
            queued,
            size,
            cfg.codec,
            cfg.max_bitrate_bps,
            eff_fps,
            cfg.chroma_444,
            c.force_idr,
        );
        match d {
            VideoDecision::Encode { .. } => c.force_idr = false,
            VideoDecision::Skip => {
                self.lease.video.skipped_backpressure.fetch_add(1, Relaxed);
            }
            VideoDecision::Off => {}
        }
        d
    }

    fn on_encoded(&self, au: EncodedFrame, params: VideoParams, encode_us: u64, arrived: Instant) {
        let capture_us = now_us().saturating_sub(arrived.elapsed().as_micros() as u64);
        self.lease
            .video
            .on_encoded((params.width, params.height), encode_us);
        lock(&self.video.ctl).consecutive_errors = 0;
        lock(&self.video.queue).push_back(QueuedAu {
            au,
            codec: params.codec,
            capture_us,
        });
        self.send_wake.notify_one();
    }

    fn on_error(&self, err: &VideoError) {
        self.lease.video.errors.fetch_add(1, Relaxed);
        let fatal = {
            let mut c = lock(&self.video.ctl);
            c.consecutive_errors += 1;
            c.force_idr = true;
            matches!(err, VideoError::Unavailable(_)) || c.consecutive_errors >= MAX_ENCODE_ERRORS
        };
        if fatal {
            self.video_fallback(&err.to_string());
        } else {
            debug!("video encode failed (retrying with a new session): {err}");
        }
    }

    fn on_unmapped(&self, arrived: Instant) {
        if lock(&self.video.ctl).unmapped.replace(arrived).is_none() {
            self.timer_wake.notify_one();
        }
    }
}

pub async fn wait_first_frame(sh: &Shared, max: Duration) -> Result<()> {
    let deadline = tokio::time::Instant::now() + max;
    while !sh.have_frame.load(SeqCst) {
        if tokio::time::timeout_at(deadline, sh.first_frame.notified())
            .await
            .is_err()
        {
            bail!("no frame captured within {max:?}");
        }
    }
    Ok(())
}

/// Codec timer: sleeps until `next_deadline()` only while it is `Some` (no idle timers).
pub async fn timer_task(sh: Arc<Shared>, verify: bool) {
    loop {
        let deadline = sh.timer_deadline();
        match deadline {
            None => sh.timer_wake.notified().await,
            Some(d) => {
                tokio::select! {
                    _ = tokio::time::sleep_until(d.into()) => {}
                    _ = sh.timer_wake.notified() => {}
                }
            }
        }
        let now = Instant::now();
        let flusher = lock(&sh.flusher).clone();
        let (r, state) = match flusher {
            Some(fl) if sh.video.cfg.is_some() => {
                let (quiet_due, release_due) = {
                    let c = lock(&sh.video.ctl);
                    (
                        c.unmapped.is_some_and(|t| now >= t + QUIET_FLUSH),
                        c.release_at.is_some_and(|t| now >= t),
                    )
                };
                if release_due && !sh.video.active.load(SeqCst) {
                    lock(&sh.video.ctl).release_at = None;
                    fl.release_idle_encoder();
                }
                let codec_due = lock(&sh.machine).next_deadline().is_some_and(|d| now >= d);
                if quiet_due || (codec_due && sh.video.active.load(SeqCst)) {
                    // Map the newest copy first (its change may move the deadline), and settle
                    // inside the capture's frame lock: no frame can slip between the two.
                    fl.flush_then(|| {
                        lock(&sh.video.ctl).unmapped = None;
                        sh.timer_step(Instant::now())
                    })
                    .0
                } else {
                    sh.timer_step(now)
                }
            }
            _ => sh.timer_step(now),
        };
        let Some(_action) = r else { continue };
        debug!(state = state.as_str(), "codec timer");
        if verify && state == CodecState::Frozen {
            sh.verify_req.store(true, SeqCst);
        }
        sh.send_wake.notify_one();
    }
}

struct SenderState {
    /// The viewer's mirror: pixels as last sent (basis for Lz4Xor deltas).
    sent: Vec<u8>,
    w: u32,
    h: u32,
    generation: Option<u64>,
    seq: u64,
}

struct Batch {
    tiles: Vec<Tile>,
    full: bool,
    resized: bool,
    settle: bool,
    capture_us: u64,
}

/// Copy exactly the listed tiles' rows from `src` to `dst` (both tight `w` x `h` BGRA).
fn copy_tiles_exact(
    dst: &mut [u8],
    src: &[u8],
    w: u32,
    h: u32,
    tiles: impl Iterator<Item = (u16, u16)>,
) {
    let stride = w as usize * BPP;
    for (tx, ty) in tiles {
        let r = tile_rect(w, h, u32::from(tx), u32::from(ty));
        let n = r.w as usize * BPP;
        for y in r.y..r.y + r.h {
            let o = y as usize * stride + r.x as usize * BPP;
            dst[o..o + n].copy_from_slice(&src[o..o + n]);
        }
    }
}

/// Delta-encode `list` (row-major) against `sent` and update `sent` to the new pixels, in parallel
/// over 64-row bands (disjoint slices of both buffers). Output order = `list` order.
fn encode_delta_update(frame: &FrameRef, sent: &mut [u8], list: &[(u16, u16)]) -> Vec<Tile> {
    let (w, h) = (frame.width, frame.height);
    if list.len() <= wb_codec::PARALLEL_THRESHOLD {
        let tiles = {
            let prev = FrameRef {
                width: w,
                height: h,
                data: sent,
            };
            list.iter()
                .map(|&(tx, ty)| wb_codec::encode_tile_delta(frame, &prev, tx, ty))
                .collect()
        };
        copy_tiles_exact(sent, frame.data, w, h, list.iter().copied());
        return tiles;
    }
    let stride = w as usize * BPP;
    let band_bytes = (stride * TILE as usize).max(1);
    let mut by_band: Vec<Vec<u16>> = vec![Vec::new(); tile_grid(w, h).1 as usize];
    for &(tx, ty) in list {
        if let Some(b) = by_band.get_mut(usize::from(ty)) {
            b.push(tx);
        }
    }
    let per_band: Vec<Vec<Tile>> = sent
        .par_chunks_mut(band_bytes)
        .zip(frame.data.par_chunks(band_bytes))
        .zip(by_band.par_iter())
        .enumerate()
        .map(|(ty, ((sent_band, new_band), txs))| {
            if txs.is_empty() {
                return Vec::new();
            }
            let bh = (new_band.len() / stride) as u32;
            let cur = FrameRef {
                width: w,
                height: bh,
                data: new_band,
            };
            let tiles: Vec<Tile> = {
                let prev = FrameRef {
                    width: w,
                    height: bh,
                    data: sent_band,
                };
                txs.iter()
                    .map(|&tx| Tile {
                        ty: ty as u16,
                        ..wb_codec::encode_tile_delta(&cur, &prev, tx, 0)
                    })
                    .collect()
            };
            copy_tiles_exact(sent_band, new_band, w, bh, txs.iter().map(|&tx| (tx, 0)));
            tiles
        })
        .collect();
    per_band.into_iter().flatten().collect()
}

/// Debug knob for A/B measurements: `WB_NO_TILE_DELTA=1` sends plain Lz4/Raw tiles (no Lz4Xor).
fn no_delta() -> bool {
    static NO_DELTA: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *NO_DELTA.get_or_init(|| std::env::var_os("WB_NO_TILE_DELTA").is_some_and(|v| v == "1"))
}

/// Debug knob for A/B measurements: `WB_DEBUG_NO_ACK_GATE=1` ignores `FrameAck`s (no backpressure:
/// a slow viewer then accumulates stale frames in transport buffers).
fn ack_gate_disabled() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| std::env::var_os("WB_DEBUG_NO_ACK_GATE").is_some_and(|v| v == "1"))
}

/// Take the pending set and encode the newest pixels for it, under the `latest` lock (the
/// capture callback waits at most one encode, ~1 ms at 720p). `None` if nothing is pending.
fn take_batch(sh: &Shared, st: &mut SenderState) -> Option<Batch> {
    let l = lock(&sh.latest);
    // A settle must follow every access unit of its episode on the stream: while one is still
    // queued, the settle waits (the sender writes video first).
    let settle =
        sh.settle.load(SeqCst) && lock(&sh.video.queue).is_empty() && sh.settle.swap(false, SeqCst);
    let taken = sh.pending.take();
    let frame = FrameRef {
        width: l.w,
        height: l.h,
        data: &l.data,
    };
    let (cols, rows) = tile_grid(l.w, l.h);
    if st.generation != Some(l.generation) {
        // First batch of the lease or a new size: complete and non-delta.
        let resized = st.generation.is_some();
        st.generation = Some(l.generation);
        (st.w, st.h) = (l.w, l.h);
        let all = (0..rows).flat_map(|ty| (0..cols).map(move |tx| (tx as u16, ty as u16)));
        let tiles = wb_codec::encode_tiles(&frame, all);
        st.sent.clear();
        st.sent.extend_from_slice(&l.data);
        return Some(Batch {
            tiles,
            full: true,
            resized,
            settle,
            capture_us: l.capture_us,
        });
    }
    if settle && sh.video.cfg.is_some() {
        // M7 settle: exactly the tiles whose newest pixels differ from the viewer's mirror (the
        // video it showed never touched the mirror). Always sent, even empty: the settle batch
        // is what switches the viewer back to the mirror.
        let list = differing_tiles(&l.data, &st.sent, l.w, l.h);
        let tiles = if no_delta() {
            let t = wb_codec::encode_tiles(&frame, list.iter().copied());
            copy_tiles_exact(&mut st.sent, &l.data, l.w, l.h, list.iter().copied());
            t
        } else {
            encode_delta_update(&frame, &mut st.sent, &list)
        };
        return Some(Batch {
            tiles,
            full: false,
            resized: false,
            settle: true,
            capture_us: l.capture_us,
        });
    }
    let list: Vec<(u16, u16)> = taken?
        .iter()
        .filter(|&(x, y)| u32::from(x) < cols && u32::from(y) < rows)
        .collect();
    if list.is_empty() {
        return None;
    }
    let tiles = if no_delta() {
        let t = wb_codec::encode_tiles(&frame, list.iter().copied());
        copy_tiles_exact(&mut st.sent, &l.data, l.w, l.h, list.iter().copied());
        t
    } else {
        encode_delta_update(&frame, &mut st.sent, &list)
    };
    Some(Batch {
        tiles,
        full: false,
        resized: false,
        settle,
        capture_us: l.capture_us,
    })
}

/// Hash `latest` and send `VerifyHashes` for the last sent batch, if nothing is pending and the
/// codec is FROZEN (otherwise the next FROZEN transition asks again).
fn send_verify(sh: &Shared, ctl: &mpsc::UnboundedSender<Control>, lease_id: u64, seq: u64) {
    let l = lock(&sh.latest);
    if !sh.pending.is_empty() || sh.settle.load(SeqCst) || !lock(&sh.video.queue).is_empty() {
        sh.verify_req.store(true, SeqCst);
        return;
    }
    if lock(&sh.machine).state() != CodecState::Frozen {
        return;
    }
    let frame = FrameRef {
        width: l.w,
        height: l.h,
        data: &l.data,
    };
    let (cols, rows) = tile_grid(l.w, l.h);
    let tile_hashes: Vec<u64> = (0..rows)
        .flat_map(|ty| (0..cols).map(move |tx| (tx, ty)))
        .map(|(tx, ty)| tile_hash(&frame, tx, ty))
        .collect();
    drop(l);
    info!(
        frame_seq = seq,
        tiles = tile_hashes.len(),
        "sending VerifyHashes"
    );
    if ctl
        .send(Control::VerifyHashes {
            lease_id,
            frame_seq: seq,
            tile_hashes,
        })
        .is_ok()
    {
        sh.stats.verify_sent.fetch_add(1, Relaxed);
        sh.lease.verify_sent.fetch_add(1, Relaxed);
    }
}

/// One sender per lease: take the pending set, encode the newest pixels, write, await, loop.
pub async fn sender(
    sh: &Shared,
    frames: &mut quinn::SendStream,
    ctl: &mpsc::UnboundedSender<Control>,
    lease_id: u64,
    verify: bool,
) -> Result<()> {
    // Anything pending from before the lease is covered by the complete first batch.
    let mut st = SenderState {
        sent: Vec::new(),
        w: 0,
        h: 0,
        generation: None,
        seq: 0,
    };
    loop {
        // Backpressure: with `MAX_UNACKED` batches written but not acked, leave the pending set
        // alone. Dirty tiles keep OR-ing together and the next batch encodes the newest pixels
        // (frames are skipped, never queued).
        let mut waited = false;
        while !ack_gate_disabled() && !lock(&sh.acks).can_send() {
            if !waited {
                waited = true;
                sh.stats.ack_waits.fetch_add(1, Relaxed);
                sh.lease.ack_waits.fetch_add(1, Relaxed);
            }
            sh.ack_wake.notified().await;
        }
        // M7: encoded video first (newest content, latency-bound); one message per access unit,
        // acknowledged like a one-part batch.
        let au = lock(&sh.video.queue).pop_front();
        if let Some(q) = au {
            st.seq += 1;
            lock(&sh.acks).on_sent(st.seq, 1);
            let keyframe = q.au.keyframe;
            let msg = Frame::Video {
                frame_seq: st.seq,
                capture_us: q.capture_us,
                codec: q.codec,
                keyframe,
                data: q.au.data,
            };
            let bytes = write_msg(frames, &msg).await?;
            sh.lease
                .video
                .on_sent(Instant::now(), bytes as u64, keyframe);
            sh.stats.m.payload_bytes.fetch_add(bytes as u64, Relaxed);
            sh.lease.payload_bytes.fetch_add(bytes as u64, Relaxed);
            continue;
        }
        let t_enc = Instant::now();
        let Some(work) = take_batch(sh, &mut st) else {
            if !lock(&sh.video.queue).is_empty() {
                continue;
            }
            if verify && sh.verify_req.swap(false, SeqCst) {
                send_verify(sh, ctl, lease_id, st.seq);
                if sh.verify_req.load(SeqCst) {
                    continue;
                }
            }
            sh.send_wake.notified().await;
            continue;
        };
        let enc_us = t_enc.elapsed().as_micros();
        if work.resized {
            write_msg(
                frames,
                &Frame::Resize {
                    width: st.w,
                    height: st.h,
                },
            )
            .await?;
        }
        st.seq += 1;
        let n_tiles = work.tiles.len();
        let mut parts: Vec<Vec<Tile>> = Vec::new();
        let (mut part, mut part_bytes) = (Vec::new(), 0usize);
        for t in work.tiles {
            let sz = t.data.len() + TILE_OVERHEAD;
            if !part.is_empty() && part_bytes + sz > MAX_PART {
                parts.push(std::mem::take(&mut part));
                part_bytes = 0;
            }
            part_bytes += sz;
            part.push(t);
        }
        parts.push(part);
        // Register before the first write: the viewer may ack part 1 before part 2 is written.
        lock(&sh.acks).on_sent(st.seq, parts.len() as u32);
        if work.settle && sh.video.cfg.is_some() {
            lock(&sh.video.ctl).settle_seq = Some(st.seq);
        }
        let mut bytes = 0usize;
        let t_write = Instant::now();
        let n_parts = parts.len();
        for (i, p) in parts.into_iter().enumerate() {
            // `settle` marks the LAST part only: the viewer switches from video back to its
            // mirror once the whole settle batch is applied (`05 Â§3`).
            let msg = Frame::TileBatch {
                frame_seq: st.seq,
                capture_us: work.capture_us,
                width: st.w,
                height: st.h,
                tiles: p,
                settle: work.settle && i + 1 == n_parts,
            };
            bytes += write_msg(frames, &msg).await?;
        }
        let m = &sh.stats.m;
        m.batches_sent.fetch_add(1, Relaxed);
        m.tiles_sent.fetch_add(n_tiles as u64, Relaxed);
        m.payload_bytes.fetch_add(bytes as u64, Relaxed);
        let ls = &sh.lease;
        ls.batches_sent.fetch_add(1, Relaxed);
        ls.tiles_sent.fetch_add(n_tiles as u64, Relaxed);
        ls.payload_bytes.fetch_add(bytes as u64, Relaxed);
        let entered_motion = {
            let mut mc = lock(&sh.machine);
            let before = mc.state();
            mc.on_bytes_sent(Instant::now(), bytes as u64);
            let after = mc.state();
            sh.set_codec_state(after);
            before != CodecState::Motion && after == CodecState::Motion
        };
        if entered_motion {
            // The byte budget moved DELTA -> MOTION: same episode start as in `on_frame`.
            let _l = lock(&sh.latest);
            if sh.begin_episode() {
                let _ = sh.pending.take();
            }
        }
        let write_us = t_write.elapsed().as_micros();
        debug!(
            seq = st.seq,
            tiles = n_tiles,
            bytes,
            enc_us,
            write_us,
            full = work.full,
            settle = work.settle,
            "batch"
        );
    }
}

pub async fn control_writer(
    conn: Option<&quinn::Connection>,
    send: &mut quinn::SendStream,
    mut rx: mpsc::UnboundedReceiver<Control>,
) -> Result<()> {
    let mut pending: Option<Control> = None;
    loop {
        let m = match pending.take() {
            Some(m) => m,
            None => match rx.recv().await {
                Some(m) => m,
                None => break,
            },
        };
        if pending.is_none() {
            pending = rx.try_recv().ok();
        }
        let use_conn = if matches!(m, Control::Kvm(wb_proto::KvmEvent::Motion { .. }))
            && matches!(
                pending,
                Some(Control::Kvm(ref ev)) if !matches!(ev, wb_proto::KvmEvent::Motion { .. })
            ) {
            None
        } else {
            conn
        };
        crate::common::write_control_or_datagram(use_conn, send, &m).await?;
    }
    Ok(())
}

pub async fn heartbeats(tx: &mpsc::UnboundedSender<Control>) -> Result<()> {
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEVC_MIN: (u32, u32) = (129, 33);
    const HEVC_MAX: (u32, u32) = (8192, 8192);
    const H264_MAX: (u32, u32) = (4096, 4096);

    #[test]
    fn video_size_fits_the_view_and_the_encoder_limits() {
        // Unknown view: the capture size (even).
        assert_eq!(
            video_size((1920, 1080), (0, 0), HEVC_MIN, HEVC_MAX),
            Some((1920, 1080))
        );
        // Smaller PiP: scaled down, aspect kept, never upscaled.
        assert_eq!(
            video_size((3169, 2160), (1584, 1080), HEVC_MIN, HEVC_MAX),
            Some((1584, 1078))
        );
        assert_eq!(
            video_size((1280, 720), (3840, 2160), HEVC_MIN, HEVC_MAX),
            Some((1280, 720))
        );
        // Larger than H.264's limit: clamped into it keeping the aspect.
        let s = video_size((6000, 3000), (0, 0), (145, 49), H264_MAX).unwrap();
        assert!(s.0 <= 4096 && s.1 <= 4096 && s.0.is_multiple_of(2) && s.1.is_multiple_of(2));
        assert_eq!(s, (4096, 2048));
        // Below NVENC's minimum (tiny window, or a tiny view): no video, tiles.
        assert_eq!(video_size((100, 30), (0, 0), HEVC_MIN, HEVC_MAX), None);
        assert_eq!(
            video_size((1920, 1080), (100, 20), HEVC_MIN, HEVC_MAX),
            None
        );
    }

    #[test]
    fn video_backpressure_skips_instead_of_queueing() {
        let enc = |in_flight, queued, idr| {
            video_decision(
                in_flight,
                queued,
                (1920, 1080),
                VideoCodec::Hevc,
                80_000_000,
                60,
                false,
                idr,
            )
        };
        let VideoDecision::Encode { params, force_idr } = enc(0, 0, true) else {
            panic!("expected an encode");
        };
        assert!(force_idr);
        assert_eq!((params.width, params.height, params.fps), (1920, 1080, 60));
        assert_eq!(params.bitrate_bps, 37_324_800);
        assert!(matches!(enc(1, 0, false), VideoDecision::Encode { .. }));
        // MAX_UNACKED (2) frames written-and-unacked or encoded-and-queued: skip the frame.
        assert_eq!(enc(2, 0, false), VideoDecision::Skip);
        assert_eq!(enc(1, 1, false), VideoDecision::Skip);
        assert_eq!(enc(0, 2, true), VideoDecision::Skip);
    }

    #[test]
    fn settle_resend_set_is_exactly_the_tiles_that_differ_from_the_mirror() {
        let (w, h) = (200u32, 130u32); // 4 x 3 tiles, partial edges
        let mirror = vec![7u8; w as usize * h as usize * BPP];
        let mut cur = mirror.clone();
        assert!(differing_tiles(&cur, &mirror, w, h).is_empty());
        // One pixel in tile (3, 2) (the clipped corner) and one in tile (1, 0).
        let px = |x: usize, y: usize| (y * w as usize + x) * BPP;
        cur[px(199, 129)] = 8;
        cur[px(64, 0) + 2] = 9;
        assert_eq!(differing_tiles(&cur, &mirror, w, h), vec![(1, 0), (3, 2)]);
        // A mirror of another size (resize in flight): every tile.
        assert_eq!(differing_tiles(&cur, &mirror[..16], w, h).len(), 12);
    }

    #[test]
    fn settle_resend_makes_the_mirror_bit_exact() {
        // The sender's view of the mirror after a motion episode that sent no tiles: resending
        // the differing tiles (Lz4Xor against the mirror) leaves the mirror equal to the capture.
        let (w, h) = (300u32, 200u32);
        let n = w as usize * h as usize * BPP;
        let mut mirror: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
        let cur: Vec<u8> = (0..n)
            .map(|i| {
                if (i / 4) % 7 == 0 {
                    (i % 13) as u8
                } else {
                    (i % 251) as u8
                }
            })
            .collect();
        let list = differing_tiles(&cur, &mirror, w, h);
        let before = mirror.clone();
        let frame = FrameRef {
            width: w,
            height: h,
            data: &cur,
        };
        let tiles = encode_delta_update(&frame, &mut mirror, &list);
        assert_eq!(mirror, cur, "the sender's mirror copy is updated");
        // The viewer applies the same tiles to its own mirror.
        let mut viewer = before;
        let mut fm = wb_proto::FrameMut::new(w, h, &mut viewer).unwrap();
        for t in &tiles {
            wb_codec::decode_tile_into(&mut fm, t).unwrap();
        }
        assert_eq!(viewer, cur);
        let hashes = |d: &[u8]| {
            let f = FrameRef {
                width: w,
                height: h,
                data: d,
            };
            let (c, r) = tile_grid(w, h);
            (0..r)
                .flat_map(|ty| (0..c).map(move |tx| (tx, ty)))
                .map(|(tx, ty)| tile_hash(&f, tx, ty))
                .collect::<Vec<_>>()
        };
        assert_eq!(hashes(&viewer), hashes(&cur), "VerifyHashes matches");
    }

    #[test]
    fn pi4_video_cap_clamps_4k_window_to_1080p60_keeping_aspect() {
        let enc_min = (64, 64);
        let enc_max = (4096, 4096);
        let pi4_cap = (1920, 1080);
        let eff_max = (enc_max.0.min(pi4_cap.0), enc_max.1.min(pi4_cap.1));
        assert_eq!(
            video_size((3840, 2160), (0, 0), enc_min, eff_max),
            Some((1920, 1080))
        );
        // Ultrawide 3440x1440 clamped into 1920x1080 keeps 21:9 aspect (1920x804).
        let uw = video_size((3440, 1440), (0, 0), enc_min, eff_max).unwrap();
        assert!(uw.0 <= 1920 && uw.1 <= 1080 && uw.0.is_multiple_of(2) && uw.1.is_multiple_of(2));
        let VideoDecision::Encode { params, .. } = video_decision(
            0,
            0,
            (1920, 1080),
            VideoCodec::H264,
            80_000_000,
            30,
            false,
            false,
        ) else {
            panic!("expected Encode");
        };
        assert_eq!(params.fps, 30);
    }
}

//! Process metrics and the local stats endpoint (`windowbridge stats --json --role R`).
//!
//! Windows: named pipe `\\.\pipe\windowbridge-stats-<role>`; Unix: `$XDG_RUNTIME_DIR/windowbridge-stats-<role>.sock`.
//! The server writes one JSON line per connection, then closes.

use crate::common::now_us;
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use wb_core::{ClockOffset, CodecState, Metrics};

/// A ring of the last [`SAMPLES`] timings (µs) with percentiles.
const SAMPLES: usize = 512;

#[derive(Debug, Default)]
pub struct Samples {
    v: Vec<u32>,
    next: usize,
}

impl Samples {
    pub fn push(&mut self, us: u64) {
        let us = us.min(u64::from(u32::MAX)) as u32;
        if self.v.len() < SAMPLES {
            self.v.push(us);
        } else {
            self.v[self.next] = us;
        }
        self.next = (self.next + 1) % SAMPLES;
    }

    /// The `q`-th percentile in milliseconds (0 without samples).
    pub fn pct_ms(&self, q: usize) -> f64 {
        if self.v.is_empty() {
            return 0.0;
        }
        let mut s = self.v.clone();
        s.sort_unstable();
        let i = (s.len() * q / 100).min(s.len() - 1);
        f64::from(s[i]) / 1000.0
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Origin, one lease: motion-video counters (M7). No titles, no content.
#[derive(Default)]
pub struct VideoTxStats {
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
    pub keyframes: AtomicU64,
    /// Frames not encoded because `MAX_UNACKED` video frames were in flight or queued.
    pub skipped_backpressure: AtomicU64,
    pub motion_episodes: AtomicU64,
    pub settles: AtomicU64,
    /// Last change seen → settle batch acknowledged by the viewer, ms.
    pub settle_ms_last: AtomicU64,
    /// Episodes that fell back to tiles after an encoder failure.
    pub fallbacks: AtomicU64,
    pub errors: AtomicU64,
    /// `KeyframeRequest`s received / honoured.
    pub keyframe_requests: AtomicU64,
    pub keyframes_forced: AtomicU64,
    pub view_width: AtomicU64,
    pub view_height: AtomicU64,
    info: Mutex<VideoTxInfo>,
}

#[derive(Default)]
struct VideoTxInfo {
    /// "nvenc-hevc", "nvenc-h264"; empty = video not negotiated for this lease.
    backend: String,
    size: (u32, u32),
    encode: Samples,
    /// Rate over the last completed second of video (kept after the motion stops).
    kbps: u64,
    window: Option<(Instant, u64)>,
}

impl VideoTxStats {
    fn info(&self) -> std::sync::MutexGuard<'_, VideoTxInfo> {
        self.info.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_backend(&self, b: &str) {
        self.info().backend = b.to_string();
    }

    /// One encoded frame (on the capture thread).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn on_encoded(&self, size: (u32, u32), encode_us: u64) {
        let mut i = self.info();
        i.size = size;
        i.encode.push(encode_us);
    }

    /// One `Frame::Video` of `bytes` written (sender).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn on_sent(&self, now: Instant, bytes: u64, keyframe: bool) {
        self.frames.fetch_add(1, Relaxed);
        self.bytes.fetch_add(bytes, Relaxed);
        if keyframe {
            self.keyframes.fetch_add(1, Relaxed);
        }
        let mut i = self.info();
        let (t0, b) = i.window.get_or_insert((now, 0));
        *b += bytes;
        let el = now.saturating_duration_since(*t0);
        if el.as_millis() >= 1000 {
            let kbps = *b * 8 / el.as_millis() as u64;
            i.kbps = kbps;
            i.window = None;
        }
    }

    /// Motion stopped: the next video starts a new rate window.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn end_window(&self) {
        let mut i = self.info();
        if let Some((t0, b)) = i.window.take() {
            let ms = t0.elapsed().as_millis() as u64;
            if ms >= 250 {
                i.kbps = b * 8 / ms;
            }
        }
    }

    fn json(&self, o: &mut serde_json::Map<String, serde_json::Value>) {
        let ld = |a: &AtomicU64| a.load(Relaxed);
        let i = self.info();
        let mut put = |k: &str, v: serde_json::Value| {
            o.insert(k.to_string(), v);
        };
        put("video_backend", i.backend.clone().into());
        put("video_size", format!("{}x{}", i.size.0, i.size.1).into());
        put("video_frames", ld(&self.frames).into());
        put("video_bytes", ld(&self.bytes).into());
        put("video_kbps", i.kbps.into());
        put("video_keyframes", ld(&self.keyframes).into());
        put(
            "video_skipped_backpressure",
            ld(&self.skipped_backpressure).into(),
        );
        put("encode_ms_p50", round2(i.encode.pct_ms(50)).into());
        put("encode_ms_p95", round2(i.encode.pct_ms(95)).into());
        put("motion_episodes", ld(&self.motion_episodes).into());
        put("settles", ld(&self.settles).into());
        put("settle_ms_last", ld(&self.settle_ms_last).into());
        put("video_fallbacks", ld(&self.fallbacks).into());
        put("video_errors", ld(&self.errors).into());
        put("keyframe_requests", ld(&self.keyframe_requests).into());
        put("keyframes_forced", ld(&self.keyframes_forced).into());
        put(
            "view_size",
            format!("{}x{}", ld(&self.view_width), ld(&self.view_height)).into(),
        );
    }
}

/// Viewer, one session: motion-video counters (M7).
#[derive(Default)]
pub struct VideoRxStats {
    pub frames_received: AtomicU64,
    pub frames_decoded: AtomicU64,
    /// Video pictures that reached the screen (uploaded and presented).
    pub frames_shown: AtomicU64,
    pub decode_errors: AtomicU64,
    pub keyframe_requests: AtomicU64,
    /// The PiP shows the video picture (else the tile mirror).
    pub showing_video: AtomicBool,
    info: Mutex<VideoRxInfo>,
}

#[derive(Default)]
struct VideoRxInfo {
    backend: String,
    decode: Samples,
}

impl VideoRxStats {
    pub fn set_backend(&self, b: &str) {
        self.info.lock().unwrap_or_else(|e| e.into_inner()).backend = b.to_string();
    }

    pub fn on_decoded(&self, decode_us: u64) {
        self.frames_decoded.fetch_add(1, Relaxed);
        self.info
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .decode
            .push(decode_us);
    }

    /// The viewer-side video keys (also used by the Linux agent's per-lease summary).
    pub fn put_json(&self, o: &mut serde_json::Map<String, serde_json::Value>) {
        let ld = |a: &AtomicU64| a.load(Relaxed);
        let i = self.info.lock().unwrap_or_else(|e| e.into_inner());
        let mut put = |k: &str, v: serde_json::Value| {
            o.insert(k.to_string(), v);
        };
        put("decoder_backend", i.backend.clone().into());
        put("decode_ms_p50", round2(i.decode.pct_ms(50)).into());
        put("decode_ms_p95", round2(i.decode.pct_ms(95)).into());
        put("video_frames_received", ld(&self.frames_received).into());
        put("video_frames_decoded", ld(&self.frames_decoded).into());
        put("video_frames_shown", ld(&self.frames_shown).into());
        put("video_decode_errors", ld(&self.decode_errors).into());
        put("keyframe_requests", ld(&self.keyframe_requests).into());
        put(
            "showing",
            if self.showing_video.load(Relaxed) {
                "video"
            } else {
                "tiles"
            }
            .into(),
        );
    }
}

/// Counters of ONE lease on the origin (M7: several leases per peer, each with its own capture,
/// codec machine and QUIC connection). The process-wide [`AppStats`] keeps the totals; its scalar
/// `capture_width`/`capture_height`/`codec_state`/`first_frame_us` mirror the NEWEST live lease
/// (so single-lease tooling keeps working), and `lease_stats` lists every live lease.
///
/// Add further per-lease counters here (W3: `video_*`, `encode_ms_*`, `settles`, ...) and to
/// [`LeaseStats::json`]; `status` and the stats snapshot pick them up from there.
pub struct LeaseStats {
    pub lease_id: AtomicU64,
    pub capture_width: AtomicU64,
    pub capture_height: AtomicU64,
    codec_state: AtomicU8,
    pub first_frame_us: AtomicU64,
    pub frames_arrived: AtomicU64,
    pub frames_dropped_unchanged: AtomicU64,
    pub batches_sent: AtomicU64,
    pub tiles_sent: AtomicU64,
    pub payload_bytes: AtomicU64,
    pub acks_received: AtomicU64,
    pub ack_waits: AtomicU64,
    pub verify_sent: AtomicU64,
    /// M7 motion-video counters.
    pub video: VideoTxStats,
    /// The lease's own QUIC connection (one connection per lease), for its socket byte counters.
    conn: Mutex<Option<quinn::Connection>>,
}

impl Default for LeaseStats {
    fn default() -> Self {
        Self {
            lease_id: AtomicU64::new(0),
            capture_width: AtomicU64::new(0),
            capture_height: AtomicU64::new(0),
            codec_state: AtomicU8::new(CodecState::Frozen as u8),
            first_frame_us: AtomicU64::new(0),
            frames_arrived: AtomicU64::new(0),
            frames_dropped_unchanged: AtomicU64::new(0),
            batches_sent: AtomicU64::new(0),
            tiles_sent: AtomicU64::new(0),
            payload_bytes: AtomicU64::new(0),
            acks_received: AtomicU64::new(0),
            ack_waits: AtomicU64::new(0),
            verify_sent: AtomicU64::new(0),
            video: VideoTxStats::default(),
            conn: Mutex::new(None),
        }
    }
}

impl LeaseStats {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_codec_state(&self, s: CodecState) {
        self.codec_state.store(s as u8, Relaxed);
    }

    pub fn codec_state(&self) -> CodecState {
        CodecState::from_u8(self.codec_state.load(Relaxed))
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_conn(&self, c: quinn::Connection) {
        *self.conn.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
    }

    /// This lease's counters (no titles, no content).
    pub fn json(&self) -> serde_json::Value {
        let ld = |a: &AtomicU64| a.load(Relaxed);
        let (tx, rx) = self
            .conn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or((0, 0), |c| {
                let s = c.stats();
                (s.udp_tx.bytes, s.udp_rx.bytes)
            });
        let mut v = serde_json::json!({
            "lease_id": format!("{:016x}", ld(&self.lease_id)),
            "capture_width": ld(&self.capture_width),
            "capture_height": ld(&self.capture_height),
            "codec_state": self.codec_state().as_str(),
            "first_frame_us": ld(&self.first_frame_us),
            "frames_arrived": ld(&self.frames_arrived),
            "frames_dropped_unchanged": ld(&self.frames_dropped_unchanged),
            "batches_sent": ld(&self.batches_sent),
            "tiles_sent": ld(&self.tiles_sent),
            "payload_bytes": ld(&self.payload_bytes),
            "acks_received": ld(&self.acks_received),
            "ack_waits": ld(&self.ack_waits),
            "verify_sent": ld(&self.verify_sent),
            "socket_bytes_tx": tx,
            "socket_bytes_rx": rx,
        });
        if let Some(o) = v.as_object_mut() {
            self.video.json(o);
        }
        v
    }
}

/// `06 §4` metrics plus app-level extras.
pub struct AppStats {
    pub role: &'static str,
    pub m: Metrics,
    start: Instant,
    pub rtt_us: AtomicU64,
    pub heartbeats_acked: AtomicU64,
    /// Clock offset of the peer (`remote - local`, us; see `wb_core::clock`), median of the last
    /// 8 heartbeat round trips, and its sample count / median RTT.
    pub clock_offset_us: AtomicI64,
    pub clock_rtt_us: AtomicU64,
    pub clock_samples: AtomicU64,
    pub lease_id: AtomicU64,
    pub lease_active: AtomicBool,
    /// Current (or last) connection, for socket byte counters.
    pub conn: Mutex<Option<quinn::Connection>>,
    // origin
    pub capture_width: AtomicU64,
    pub capture_height: AtomicU64,
    pub first_frame_us: AtomicU64,
    pub verify_sent: AtomicU64,
    /// `FrameAck`s received, and how many times the sender had to wait with 2 batches un-acked.
    pub acks_received: AtomicU64,
    pub ack_waits: AtomicU64,
    // viewer
    pub acks_sent: AtomicU64,
    pub payload_bytes_rx: AtomicU64,
    pub first_present_us: AtomicU64,
    pub barcode_frames: AtomicU64,
    pub barcode_misses: AtomicU64,
    pub fps: AtomicU64,
    pub latency_samples: AtomicU64,
    pub decode_errors: AtomicU64,
    /// M7 motion video (viewer).
    pub video_rx: VideoRxStats,
    /// HUD badge text currently on screen (`⚡ PC-Tim • x.exe | FROZEN · 0 KB/s`).
    pub badge: Mutex<String>,
    /// Wall-clock µs when the PiP greyed out (DISCONNECTED) / closed; 0 = not yet.
    pub disconnected_us: AtomicU64,
    pub pip_closed_us: AtomicU64,
    /// Host-specific facts merged into the snapshot (Linux agent: KWin placement, focus).
    pub extra: Mutex<serde_json::Map<String, serde_json::Value>>,
    /// Origin agent: the live leases' own counters by creation order (newest last).
    leases: Mutex<BTreeMap<u64, Arc<LeaseStats>>>,
}

impl AppStats {
    pub fn new(role: &'static str) -> Self {
        Self {
            role,
            m: Metrics::new(),
            start: Instant::now(),
            rtt_us: AtomicU64::new(0),
            heartbeats_acked: AtomicU64::new(0),
            clock_offset_us: AtomicI64::new(0),
            clock_rtt_us: AtomicU64::new(0),
            clock_samples: AtomicU64::new(0),
            lease_id: AtomicU64::new(0),
            lease_active: AtomicBool::new(false),
            conn: Mutex::new(None),
            capture_width: AtomicU64::new(0),
            capture_height: AtomicU64::new(0),
            first_frame_us: AtomicU64::new(0),
            verify_sent: AtomicU64::new(0),
            acks_received: AtomicU64::new(0),
            ack_waits: AtomicU64::new(0),
            acks_sent: AtomicU64::new(0),
            payload_bytes_rx: AtomicU64::new(0),
            first_present_us: AtomicU64::new(0),
            barcode_frames: AtomicU64::new(0),
            barcode_misses: AtomicU64::new(0),
            fps: AtomicU64::new(0),
            latency_samples: AtomicU64::new(0),
            decode_errors: AtomicU64::new(0),
            video_rx: VideoRxStats::default(),
            badge: Mutex::new(String::new()),
            disconnected_us: AtomicU64::new(0),
            pip_closed_us: AtomicU64::new(0),
            extra: Mutex::new(serde_json::Map::new()),
            leases: Mutex::new(BTreeMap::new()),
        }
    }

    /// A lease started (`seq` = creation order): list its counters in the snapshot.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn add_lease(&self, seq: u64, ls: Arc<LeaseStats>) {
        self.leases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(seq, ls);
    }

    /// A lease ended.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn remove_lease(&self, lease_id: u64) {
        self.leases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, l| l.lease_id.load(Relaxed) != lease_id);
    }

    /// The newest live lease's counters, if any.
    fn newest_lease(&self) -> Option<Arc<LeaseStats>> {
        self.leases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .next_back()
            .cloned()
    }

    /// Merge one host-specific value into the snapshot.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn set_extra(&self, key: &str, v: serde_json::Value) {
        self.extra
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_string(), v);
    }

    /// A `HeartbeatAck` arrived: update RTT and the clock estimator `clock` (one per connection)
    /// and publish both. `echo_sent_us` is our `Heartbeat.sent_us`, `remote_recv_us` the ack's
    /// `recv_us` (peer clock).
    pub fn on_heartbeat_ack(
        &self,
        clock: &mut ClockOffset,
        echo_sent_us: u64,
        remote_recv_us: u64,
    ) {
        let t4 = now_us();
        self.rtt_us.store(t4.saturating_sub(echo_sent_us), Relaxed);
        self.heartbeats_acked.fetch_add(1, Relaxed);
        clock.on_ack(echo_sent_us, remote_recv_us, t4);
        self.clock_offset_us.store(clock.offset_us(), Relaxed);
        self.clock_rtt_us.store(clock.rtt_us(), Relaxed);
        self.clock_samples
            .store(clock.sample_count() as u64, Relaxed);
    }

    pub fn set_conn(&self, c: Option<quinn::Connection>) {
        *self.conn.lock().unwrap_or_else(|e| e.into_inner()) = c;
    }

    pub fn snapshot(&self) -> serde_json::Value {
        if let Some(c) = self.conn.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let s = c.stats();
            self.m.socket_bytes_tx.store(s.udp_tx.bytes, Relaxed);
            self.m.socket_bytes_rx.store(s.udp_rx.bytes, Relaxed);
        }
        let mut v = self.m.snapshot();
        let ld = |a: &AtomicU64| a.load(Relaxed);
        if let Some(o) = v.as_object_mut() {
            let mut put = |k: &str, val: serde_json::Value| {
                o.insert(k.to_string(), val);
            };
            put("role", self.role.into());
            put("pid", std::process::id().into());
            put("now_us", now_us().into());
            put(
                "uptime_ms",
                (self.start.elapsed().as_millis() as u64).into(),
            );
            put("rtt_us", ld(&self.rtt_us).into());
            put("heartbeats_acked", ld(&self.heartbeats_acked).into());
            put("clock_offset_us", self.clock_offset_us.load(Relaxed).into());
            put("clock_rtt_us", ld(&self.clock_rtt_us).into());
            put("clock_samples", ld(&self.clock_samples).into());
            put("lease_id", ld(&self.lease_id).into());
            put("lease_active", self.lease_active.load(Relaxed).into());
            if self.role != "viewer" {
                put("capture_width", ld(&self.capture_width).into());
                put("capture_height", ld(&self.capture_height).into());
                put("first_frame_us", ld(&self.first_frame_us).into());
                put("verify_sent", ld(&self.verify_sent).into());
                put("acks_received", ld(&self.acks_received).into());
                put("ack_waits", ld(&self.ack_waits).into());
                // M7: the scalars above describe the newest live lease; every lease is listed.
                if let Some(n) = self.newest_lease() {
                    put("capture_width", ld(&n.capture_width).into());
                    put("capture_height", ld(&n.capture_height).into());
                    put("first_frame_us", ld(&n.first_frame_us).into());
                    put("codec_state", n.codec_state().as_str().into());
                }
                let all: Vec<serde_json::Value> = self
                    .leases
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .values()
                    .map(|l| l.json())
                    .collect();
                put("lease_stats", all.into());
            } else {
                put("acks_sent", ld(&self.acks_sent).into());
                put("payload_bytes_rx", ld(&self.payload_bytes_rx).into());
                put("first_present_us", ld(&self.first_present_us).into());
                put("barcode_frames", ld(&self.barcode_frames).into());
                put("barcode_misses", ld(&self.barcode_misses).into());
                put("fps", ld(&self.fps).into());
                put("latency_samples", ld(&self.latency_samples).into());
                put("decode_errors", ld(&self.decode_errors).into());
                put(
                    "badge",
                    self.badge
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                        .into(),
                );
                put("disconnected_us", ld(&self.disconnected_us).into());
                put("pip_closed_us", ld(&self.pip_closed_us).into());
                let mut vm = serde_json::Map::new();
                self.video_rx.put_json(&mut vm);
                for (k, val) in vm {
                    put(&k, val);
                }
            }
            for (k, val) in self.extra.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                put(k, val.clone());
            }
        }
        v
    }
}

#[cfg(windows)]
fn pipe_name(role: &str) -> String {
    format!(
        r"\\.\pipe\windowbridge-stats-{role}{}",
        crate::control::instance_suffix()
    )
}

/// Serve snapshots until the runtime shuts down. Errors are logged, never fatal.
#[cfg(windows)]
pub async fn serve(stats: std::sync::Arc<AppStats>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ServerOptions;
    let name = pipe_name(stats.role);
    let mut server = match ServerOptions::new().first_pipe_instance(true).create(&name) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(%name, "stats pipe unavailable: {e}");
            return;
        }
    };
    loop {
        if server.connect().await.is_err() {
            continue;
        }
        let mut conn = server;
        server = match ServerOptions::new().create(&name) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("stats pipe: {e}");
                return;
            }
        };
        let body = format!("{}\n", stats.snapshot());
        tokio::spawn(async move {
            let _ = conn.write_all(body.as_bytes()).await;
            let _ = conn.flush().await;
            // Wait for the client to close (it reads one line), so the data is not discarded.
            let mut b = [0u8; 16];
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(2), conn.read(&mut b)).await;
        });
    }
}

/// Unix socket variant: `$XDG_RUNTIME_DIR/windowbridge-stats-<role>.sock` (the runtime dir is
/// private to the user).
#[cfg(unix)]
pub async fn serve(stats: std::sync::Arc<AppStats>) {
    let role = stats.role;
    serve_with(role, move || stats.snapshot()).await
}

/// Serve whatever `snapshot` returns (the Linux agent serves its current session's stats).
#[cfg(unix)]
pub async fn serve_with(role: &str, snapshot: impl Fn() -> serde_json::Value) {
    use tokio::io::AsyncWriteExt;
    let path = unix_path(role);
    let _ = std::fs::remove_file(&path);
    let listener = match tokio::net::UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!(path = %path.display(), "stats socket unavailable: {e}");
            return;
        }
    };
    while let Ok((mut s, _)) = listener.accept().await {
        let body = format!("{}\n", snapshot());
        let _ = s.write_all(body.as_bytes()).await;
    }
}

#[cfg(unix)]
pub fn unix_path(role: &str) -> std::path::PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    dir.join(format!(
        "windowbridge-stats-{role}{}.sock",
        crate::control::instance_suffix()
    ))
}

/// Client side: fetch one JSON snapshot from a running `role` process.
pub fn query(role: &str) -> Result<String> {
    use std::io::BufRead;
    #[cfg(windows)]
    let stream = {
        let name = pipe_name(role);
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        loop {
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&name)
            {
                Ok(f) => break f,
                // ERROR_PIPE_BUSY: another client is being served; retry briefly.
                Err(e) if e.raw_os_error() == Some(231) && Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) => return Err(e).with_context(|| format!("no {role} running ({name})")),
            }
        }
    };
    #[cfg(unix)]
    let stream = {
        let p = unix_path(role);
        std::os::unix::net::UnixStream::connect(&p)
            .with_context(|| format!("no {role} running ({})", p.display()))?
    };
    let mut line = String::new();
    std::io::BufReader::new(stream)
        .read_line(&mut line)
        .context("read stats")?;
    if line.trim().is_empty() {
        anyhow::bail!("empty stats reply");
    }
    Ok(line.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(id: u64, w: u64, s: CodecState) -> Arc<LeaseStats> {
        let l = Arc::new(LeaseStats::default());
        l.lease_id.store(id, Relaxed);
        l.capture_width.store(w, Relaxed);
        l.set_codec_state(s);
        l
    }

    #[test]
    fn scalars_follow_the_newest_live_lease_and_every_lease_is_listed() {
        let st = AppStats::new("agent");
        st.capture_width.store(111, Relaxed);
        assert_eq!(st.snapshot()["capture_width"], 111);
        assert_eq!(st.snapshot()["lease_stats"], serde_json::json!([]));
        st.add_lease(1, lease(0xa, 1280, CodecState::Frozen));
        st.add_lease(2, lease(0xb, 1920, CodecState::Motion));
        let v = st.snapshot();
        assert_eq!(v["capture_width"], 1920);
        assert_eq!(v["codec_state"], "MOTION");
        assert_eq!(v["lease_stats"].as_array().unwrap().len(), 2);
        assert_eq!(v["lease_stats"][0]["lease_id"], "000000000000000a");
        // The newest ends: the scalars show the next newest.
        st.remove_lease(0xb);
        let v = st.snapshot();
        assert_eq!(v["capture_width"], 1280);
        assert_eq!(v["codec_state"], "FROZEN");
        assert_eq!(v["lease_stats"].as_array().unwrap().len(), 1);
        // The viewer role has no per-lease list here (one AppStats per session there).
        assert!(
            AppStats::new("viewer")
                .snapshot()
                .get("lease_stats")
                .is_none()
        );
    }
}

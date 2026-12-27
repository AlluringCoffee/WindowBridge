//! `windowbridge agent`: the idle origin daemon (M3, `01 §2`, `03 §4`).
//!
//! Startup: single-instance lock → **startup sweep** (centre-restore every journal entry,
//! identity-checked) → watchdog → panic hook / console handler → hidden window → control pipe,
//! stats pipe, QUIC listener. The agent never teleports by itself, so a restart cannot re-park
//! anything.
//!
//! Threads:
//! * **main control loop** (this thread): owns the hidden top-level window
//!   (`WindowBridgeAgentHidden`: session end, suspend, display change), creates the WGC captures
//!   (their `Closed` event is delivered through this thread's message queue), runs
//!   teleport/park/restore and bumps the watchdog tick every 250 ms. A hung loop therefore stops
//!   the tick and the guardian kills and recovers.
//! * tokio: control pipe, stats pipe, listener, one task per viewer (control reader/writer,
//!   heartbeats, one frame sender + codec timer per lease).
//! * restore workers (`recovery`): one per entry, so a hung app never blocks the loop for more
//!   than the restore timeout.
//!
//! M4 additions: the agent **dials out** (`--connect`, `--connect-testbed`) with a 0.5 s -> 5 s
//! reconnect backoff in addition to listening (the session is symmetric after the handshake);
//! the hotkey `<MODS>+Left/Right` (`RegisterHotKey` on the hidden window; the arrow is the
//! direction the window travels: toward the peer on that side, or - when a lease is active on the
//! peer on the opposite side - a user return of that lease) and `--teleport-allow`;
//! the `EVENT_SYSTEM_FOREGROUND` hook on this thread (a parked window that becomes the foreground
//! window is a user return); `FrameAck` backpressure and heartbeat clock estimation per peer.
//!
//! M7 (several windows per peer): one QUIC connection still carries exactly one lease (the
//! viewer's one-lease-per-connection model, per-lease flow control and frame stream). Every dialled
//! peer address gets a **pool** ([`dial_pool`]): one idle (lease-free) connection is kept ready;
//! when a lease takes it, the next one is dialled at once, as long as that peer shows fewer than
//! `--max-leases` leases (default 4). The viewer closes a connection after its lease ended (it is
//! never reused); surplus idle connections are closed so at most one idle connection per peer
//! stays open.

use crate::common::{
    Layout, MsgReader, PeerSide, check_hello, control_kind, device_name, emit, find_testbed, hello,
    load_identity, load_trust, now_us, parse_layout, parse_testbed_peers, read_testbed_table,
};
use crate::control::{self, Incoming, Request};
use crate::pipeline::{self, HEARTBEAT, Shared, lock};
use crate::recovery::{self, RESTORE_TIMEOUT};
use crate::stats::{self, AppStats};
use crate::watchdog::{self, Watchdog};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::Ordering::{Relaxed, SeqCst};
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::task::AbortHandle;
use tracing::{debug, error, info, warn};
use wb_core::ClockOffset;
use wb_core::journal::{self, Journal, LeaseEntry, ParkStrategy};
use wb_net::{Identity, PinSet, Session};
use wb_proto::{Capabilities, Control, Edge, EndReason, Os, SpawnFlags, VideoCodec};
use wb_win32::Capture;
use wb_win32::hooks::{self, Side};
use wb_win32::park::{self, RestoreMode};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentThreadId, TerminateProcess};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetWindowDisplayAffinity, MSG,
    MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PBT_APMSUSPEND, PM_REMOVE, PeekMessageW,
    PostMessageW, QS_ALLINPUT, RegisterClassExW, TranslateMessage, WM_APP, WM_CLOSE,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ENDSESSION, WM_HOTKEY, WM_POWERBROADCAST,
    WM_QUERYENDSESSION, WM_QUIT, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{BOOL, w};

pub struct AgentArgs {
    /// `None`: testbed mode `127.0.0.1:49200`, desk mode `0.0.0.0:<quic_port>`.
    pub listen: Option<SocketAddr>,
    pub watchdog: Option<String>,
    pub testbed: Option<PathBuf>,
    /// Desk mode (`--config-dir`).
    pub config_dir: Option<PathBuf>,
    pub verify: bool,
    pub simulate_hang: bool,
    pub simulate_panic: bool,
    /// Peers to dial (`host:port`), each with its own reconnect loop.
    pub connect: Vec<String>,
    /// Also dial every other machine of `testbed.toml` that has an `ip`.
    pub connect_testbed: bool,
    /// Only windows of these executables (file names, case-insensitive) may be teleported.
    pub teleport_allow: Vec<String>,
    /// Do not register the teleport hotkeys.
    pub no_hotkey: bool,
    /// Modifiers of the hotkeys (`win+shift+alt`, `ctrl+alt`, ...).
    pub hotkey: String,
    /// Refuse every `Control::TeleportRequest` from a peer (`--no-peer-teleport`).
    pub no_peer_teleport: bool,
    /// At most this many leases (windows) shown by one peer at once (`--max-leases`, >= 1).
    pub max_leases: usize,
    /// M7: never advertise or use motion video (`--no-video`): every lease stays on tiles.
    pub no_video: bool,
    /// M7: preferred video codec when the viewer decodes both (`--video-codec`, default HEVC).
    pub video_codec: VideoCodec,
    /// M7: video bitrate cap in Mbit/s (`--video-max-mbps`, default 80).
    pub video_max_mbps: u32,
    /// Software KVM (`--kvm`): hook the mouse and keyboard and hand them to the peer on the
    /// screen edge `[layout]` names ([`crate::kvm_win`]).
    pub kvm: bool,
    /// `--raw-keys`: which leases get `SpawnFlags::RAW_KEYS`.
    pub raw_keys: crate::common::RawKeysMode,
    /// `--no-clipboard`: do not share clipboard text with the peer (with `--kvm`).
    pub no_clipboard: bool,
    /// v1.5: encrypted bidirectional audio bridge over QUIC datagrams.
    pub audio: bool,
}

/// What this node can encode (origin) and decode (Phase 4 embedded Windows viewer), set once by
/// the startup probe ([`probe_video`]).
struct VideoSupport {
    /// `VIDEO_HEVC` / `VIDEO_H264` this Windows PC can encode (`WinEncoder`).
    caps: Capabilities,
    /// `VIDEO_HEVC` / `VIDEO_H264` this Windows PC can decode (`MfDecoder`).
    decode_caps: Capabilities,
    prefer: VideoCodec,
    max_bitrate_bps: u32,
    /// Encoder size limits and backend label per codec (index: HEVC, H.264).
    limits: [Option<(wb_win32::nvenc::SizeLimits, &'static str)>; 2],
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct CachedLimits {
    min_w: u32,
    min_h: u32,
    max_w: u32,
    max_h: u32,
    backend: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct VideoProbeCache {
    app_version: String,
    adapter_key: String,
    allow_444: bool,
    encoder_env: String,
    caps_bits: u32,
    decode_caps_bits: u32,
    limits: [Option<CachedLimits>; 2],
}

fn static_backend_label(s: &str) -> &'static str {
    match s {
        "nvenc-hevc" => "nvenc-hevc",
        "nvenc-h264" => "nvenc-h264",
        "mf-hevc" => "mf-hevc",
        "mf-h264" => "mf-h264",
        "mf-sw-h264" => "mf-sw-h264",
        _ => "cached",
    }
}

type VideoLimits = [Option<(wb_win32::nvenc::SizeLimits, &'static str)>; 2];

fn load_video_cache(
    path: &std::path::Path,
    adapter_key: &str,
    allow_444: bool,
    encoder_env: &str,
) -> Option<(Capabilities, Capabilities, VideoLimits)> {
    let text = std::fs::read_to_string(path).ok()?;
    let c: VideoProbeCache = serde_json::from_str(&text).ok()?;
    if c.app_version != env!("CARGO_PKG_VERSION")
        || c.adapter_key != adapter_key
        || c.allow_444 != allow_444
        || c.encoder_env != encoder_env
    {
        return None;
    }
    let map_lim = |opt: Option<CachedLimits>| {
        opt.map(|l| {
            (
                wb_win32::nvenc::SizeLimits {
                    min: (l.min_w, l.min_h),
                    max: (l.max_w, l.max_h),
                },
                static_backend_label(&l.backend),
            )
        })
    };
    let [l0, l1] = c.limits;
    Some((
        Capabilities::from_bits_truncate(c.caps_bits),
        Capabilities::from_bits_truncate(c.decode_caps_bits),
        [map_lim(l0), map_lim(l1)],
    ))
}

fn save_video_cache(
    path: &std::path::Path,
    adapter_key: &str,
    allow_444: bool,
    encoder_env: &str,
    caps: Capabilities,
    decode_caps: Capabilities,
    limits: &[Option<(wb_win32::nvenc::SizeLimits, &'static str)>; 2],
) {
    let map_lim = |opt: Option<(wb_win32::nvenc::SizeLimits, &'static str)>| {
        opt.map(|(l, b)| CachedLimits {
            min_w: l.min.0,
            min_h: l.min.1,
            max_w: l.max.0,
            max_h: l.max.1,
            backend: b.to_string(),
        })
    };
    let cache = VideoProbeCache {
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        adapter_key: adapter_key.to_string(),
        allow_444,
        encoder_env: encoder_env.to_string(),
        caps_bits: caps.bits(),
        decode_caps_bits: decode_caps.bits(),
        limits: [map_lim(limits[0]), map_lim(limits[1])],
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(json) = serde_json::to_string_pretty(&cache) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

static VIDEO: OnceLock<VideoSupport> = OnceLock::new();
static VIDEO_NOTIFY: OnceLock<Arc<Notify>> = OnceLock::new();

fn video_notify() -> &'static Arc<Notify> {
    VIDEO_NOTIFY.get_or_init(|| Arc::new(Notify::new()))
}

/// `Hello` waits this long for the startup NVENC probe (cached `< 5 ms`; uncached ~2.5 s).
const VIDEO_PROBE_WAIT: Duration = Duration::from_secs(4);

/// Probe video encoders (NVENC first, Media Foundation fallback) and decoders (`MfDecoder`), unless
/// `--no-video`, and publish the result for `Hello` and per-lease negotiation.
fn probe_video(no_video: bool, prefer: VideoCodec, max_mbps: u32, config_dir: Option<PathBuf>) {
    use wb_win32::mf::WinEncoder;
    let t = Instant::now();
    let mut caps = Capabilities::empty();
    let mut decode_caps = Capabilities::empty();
    let mut limits = [None, None];
    if no_video {
        info!("motion video disabled (--no-video): every lease stays on tiles");
    } else {
        let allow_444 = crate::common::allow_chroma_444();
        let encoder_env = std::env::var("WB_VIDEO_ENCODER").unwrap_or_default();
        let adapter_key = wb_win32::mf::gpu_adapter_fingerprint();
        let cache_path = config_dir
            .as_ref()
            .map(|d| d.join("video_probe_cache.json"));

        if let (Some(path), Some(key)) = (cache_path.as_deref(), adapter_key.as_deref())
            && let Some((c, dc, lims)) = load_video_cache(path, key, allow_444, &encoder_env)
        {
            caps = c;
            decode_caps = dc;
            limits = lims;
            info!(
                adapter = %key,
                hevc_enc = caps.contains(Capabilities::VIDEO_HEVC),
                h264_enc = caps.contains(Capabilities::VIDEO_H264),
                hevc_dec = decode_caps.contains(Capabilities::VIDEO_HEVC),
                h264_dec = decode_caps.contains(Capabilities::VIDEO_H264),
                ms = t.elapsed().as_millis() as u64,
                "video probe loaded from cache"
            );
        } else {
            let ((enc_caps, enc_limits), (dec, dec_notes)) = std::thread::scope(|s| {
                let h_dec = s.spawn(crate::viewer::probe_decoders);
                let mut ec = Capabilities::empty();
                let mut el = [None, None];
                for (i, (codec, flag)) in [
                    (VideoCodec::Hevc, Capabilities::VIDEO_HEVC),
                    (VideoCodec::H264, Capabilities::VIDEO_H264),
                ]
                .into_iter()
                .enumerate()
                {
                    match WinEncoder::probe(codec) {
                        Ok((l, name)) => {
                            ec |= flag;
                            el[i] = Some((l, name));
                            info!(?codec, backend = name, "video encoder available");
                            if codec == VideoCodec::Hevc
                                && name == "nvenc-hevc"
                                && allow_444
                                && WinEncoder::probe_hevc_444()
                            {
                                ec |= Capabilities::VIDEO_HEVC_444;
                                info!("video encoder supports HEVC 4:4:4");
                            }
                        }
                        Err(e) => info!(?codec, "no video encoder for this codec here: {e}"),
                    }
                }
                let dec_res = h_dec
                    .join()
                    .unwrap_or_else(|_| (Capabilities::empty(), Vec::new()));
                ((ec, el), dec_res)
            });
            caps = enc_caps;
            limits = enc_limits;
            decode_caps = dec;
            if let (Some(path), Some(key)) = (cache_path.as_deref(), adapter_key.as_deref()) {
                save_video_cache(
                    path,
                    key,
                    allow_444,
                    &encoder_env,
                    caps,
                    decode_caps,
                    &limits,
                );
            }
            info!(
                hevc_enc = caps.contains(Capabilities::VIDEO_HEVC),
                h264_enc = caps.contains(Capabilities::VIDEO_H264),
                hevc_dec = decode_caps.contains(Capabilities::VIDEO_HEVC),
                h264_dec = decode_caps.contains(Capabilities::VIDEO_H264),
                decoders = ?dec_notes,
                ?prefer,
                max_mbps,
                ms = t.elapsed().as_millis() as u64,
                "video encoder/decoder probe"
            );
        }
    }
    let _ = VIDEO.set(VideoSupport {
        caps,
        decode_caps,
        prefer,
        max_bitrate_bps: max_mbps.saturating_mul(1_000_000),
        limits,
    });
    video_notify().notify_waiters();
}

/// Wait once (via `Notify`, zero polling) for the startup video probe.
async fn wait_video_support(timeout: Duration) -> Option<&'static VideoSupport> {
    if let Some(v) = VIDEO.get() {
        return Some(v);
    }
    let notified = video_notify().notified();
    if let Some(v) = VIDEO.get() {
        return Some(v);
    }
    let _ = tokio::time::timeout(timeout, notified).await;
    VIDEO.get()
}

/// The decoder video capabilities for `Hello` when advertising `Capabilities::VIEWER`.
async fn decode_video_caps() -> Capabilities {
    match wait_video_support(VIDEO_PROBE_WAIT).await {
        Some(v) => v.decode_caps,
        None => {
            warn!("video probe not finished: advertising no viewer video decoders");
            Capabilities::empty()
        }
    }
}

/// The video settings of a new lease to a peer that advertised `peer_caps` and optional
/// `peer_video_cap` (`Control::VideoCap`, Phase 5; `None` = tiles).
fn video_cfg_for(
    peer_caps: Capabilities,
    peer_video_cap: Option<(u32, u32, u32)>,
) -> Option<pipeline::VideoCfg> {
    let v = VIDEO.get()?;
    let codec = crate::common::negotiate_video(v.caps, peer_caps, v.prefer)?;
    let (l, backend_name) = v.limits[match codec {
        VideoCodec::Hevc => 0,
        VideoCodec::H264 => 1,
    }]?;
    let (max, max_fps) = match peer_video_cap {
        Some((mw, mh, mfps)) if mw > 0 && mh > 0 => (
            (l.max.0.min(mw), l.max.1.min(mh)),
            if mfps > 0 {
                mfps.clamp(1, wb_codec::video::DEFAULT_FPS)
            } else {
                wb_codec::video::DEFAULT_FPS
            },
        ),
        _ => (l.max, wb_codec::video::DEFAULT_FPS),
    };
    let chroma_444 = codec == VideoCodec::Hevc
        && v.caps.contains(Capabilities::VIDEO_HEVC_444)
        && peer_caps.contains(Capabilities::VIDEO_HEVC_444)
        && backend_name == "nvenc-hevc";
    Some(pipeline::VideoCfg {
        codec,
        backend_name: if chroma_444 {
            "nvenc-hevc-444"
        } else {
            backend_name
        },
        max_bitrate_bps: v.max_bitrate_bps,
        min: l.min,
        max,
        max_fps,
        chroma_444,
    })
}

/// PC-Tim: Barrier server, linux-ai is physically left → the KVM edge is left and `EdgeSliver`
/// parks at the right screen edge (`01 §4`). Becomes a setting with the edge↔peer mapping.
const KVM_EDGE: Edge = Edge::Left;
const TICK: Duration = Duration::from_millis(250);
const FIRST_FRAME_MAX: Duration = Duration::from_millis(500);
/// 3 missed heartbeats (`03 §4`); counted against `Instant`, not timer ticks.
const PEER_SILENCE: Duration = Duration::from_millis(1500);
const WM_APP_WAKE: u32 = WM_APP + 1;
/// Test hook: `wparam` = HWND. Runs the same handler as an `EVENT_SYSTEM_FOREGROUND` for that
/// window (without the "is it really foreground" re-check), so the user-return path can be tested
/// when the foreground lock refuses a real activation.
const WM_APP_FAKE_FOREGROUND: u32 = WM_APP + 3;
const WM_APP_FAKE_MOVESIZE: u32 = WM_APP + 4;
/// Reconnect backoff of the dial loops (`docs/plans/M4.md`).
const DIAL_BACKOFF_MIN: Duration = Duration::from_millis(500);
const DIAL_BACKOFF_MAX: Duration = Duration::from_secs(5);
/// One dial attempt gives up after this long (QUIC's own handshake timeout is ~3 s when the peer
/// is silent), so a peer that comes up is found within `DIAL_BACKOFF_MAX` + this.
const DIAL_ATTEMPT_MAX: Duration = Duration::from_secs(2);
/// `EndReason::Error` code: a display change stranded a parked window.
const ERR_DISPLAY_CHANGE: u16 = 2;
/// A teleport to a connected peer whose connections all carry leases waits this long for the dial
/// pool's next idle connection (normally ready within one handshake, a few ms on the LAN).
const IDLE_WAIT: Duration = Duration::from_millis(2500);
/// After a lease ended on a connection the viewer closes it; if it does not, we do after this.
const RETIRE_GRACE: Duration = Duration::from_secs(3);
/// A dial pool re-checks its connections at least this often (it is woken on every change).
const POOL_TICK: Duration = Duration::from_secs(1);

// ---------------------------------------------------------------------------------------------
// Process-wide state for the window procedure, the console handler and the panic hook (they
// only ever touch the journal and the watchdog, never the control loop's lease table).
// ---------------------------------------------------------------------------------------------

static JOURNAL: OnceLock<Journal> = OnceLock::new();
static WATCHDOG: OnceLock<Watchdog> = OnceLock::new();
static CMD_TX: OnceLock<mpsc::Sender<Cmd>> = OnceLock::new();
static HIDDEN: AtomicUsize = AtomicUsize::new(0);
/// Bumped by every synchronous recover-all; a teleport that sees it change while parking
/// re-journals and restores (the recover may have run re-entrantly in the middle of the park).
static RECOVER_GEN: AtomicU64 = AtomicU64::new(0);
/// Serialises "journal + park" against synchronous recovery from other threads; re-entrant on
/// the owning thread (a session-end message can arrive while `park` waits in `SetWindowPos`).
static MUTATE: Mutex<()> = Mutex::new(());
static MUTATE_OWNER: AtomicU32 = AtomicU32::new(0);

fn wd_tick() {
    if let Some(w) = WATCHDOG.get() {
        w.tick();
    }
}

fn set_clean_exit() {
    if let Some(w) = WATCHDOG.get() {
        w.set_clean_exit();
    }
}

fn thread_id() -> u32 {
    // SAFETY: trivial query.
    unsafe { GetCurrentThreadId() }
}

/// Runs `f` exclusive with other mutating sections (re-entrant on the owning thread). Waits at
/// most `max` for another thread; after that runs anyway (a hook must never deadlock).
fn exclusive<R>(max: Duration, f: impl FnOnce() -> R) -> R {
    let me = thread_id();
    if MUTATE_OWNER.load(SeqCst) == me {
        return f();
    }
    let deadline = Instant::now() + max;
    let guard = loop {
        match MUTATE.try_lock() {
            Ok(g) => break Some(g),
            Err(std::sync::TryLockError::Poisoned(p)) => break Some(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    warn!("mutation lock busy for {max:?}; recovering anyway");
                    break None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    };
    if guard.is_some() {
        MUTATE_OWNER.store(me, SeqCst);
    }
    let r = f();
    if guard.is_some() {
        MUTATE_OWNER.store(0, SeqCst);
    }
    drop(guard);
    r
}

/// Synchronous recover-all from the journal (session end, suspend, console event, panic).
fn sync_recover(why: &str) -> recovery::Summary {
    let Some(j) = JOURNAL.get() else {
        return recovery::Summary::default();
    };
    exclusive(Duration::from_secs(3), || {
        RECOVER_GEN.fetch_add(1, SeqCst);
        recovery::recover_all(j, why, &mut wd_tick)
    })
}

fn post(cmd: Cmd) {
    if let Some(tx) = CMD_TX.get() {
        let _ = tx.send(cmd);
    }
    let h = HIDDEN.load(SeqCst);
    if h != 0 {
        // SAFETY: posting to our own window; a failure (window gone at exit) is harmless.
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), WM_APP_WAKE, WPARAM(0), LPARAM(0));
        }
    }
}

/// Immediate process exit without unwinding, atexit handlers or a WER dialog.
fn terminate_self(code: u32) -> ! {
    // SAFETY: terminating our own process.
    unsafe {
        let _ = TerminateProcess(GetCurrentProcess(), code);
    }
    std::process::exit(code as i32)
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        error!("panic: {info}; recovering every parked window, then aborting");
        eprintln!("windowbridge agent panic: {info}");
        let s = sync_recover("agent panic");
        error!(
            restored = s.restored(),
            failed = s.failed(),
            "panic recovery done; aborting"
        );
        // Abnormal exit (no clean-exit flag): the guardian recovers again and restarts us.
        terminate_self(101);
    }));
}

unsafe extern "system" fn console_handler(ctrl: u32) -> BOOL {
    info!(ctrl, "console control event: recovering");
    let s = sync_recover("console control event");
    info!(
        restored = s.restored(),
        failed = s.failed(),
        "console control event: recovered; exiting"
    );
    set_clean_exit();
    terminate_self(0)
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_QUERYENDSESSION => {
            info!(
                lparam = lp.0,
                "WM_QUERYENDSESSION: recovering synchronously"
            );
            let s = sync_recover("session ending");
            info!(
                restored = s.restored(),
                failed = s.failed(),
                "session ending: recovered"
            );
            post(Cmd::EndAll {
                reason: EndReason::Shutdown,
                why: "session ending",
            });
            LRESULT(1)
        }
        WM_ENDSESSION => {
            if wp.0 != 0 {
                let s = sync_recover("session end");
                info!(
                    restored = s.restored(),
                    failed = s.failed(),
                    "WM_ENDSESSION: recovered; exiting cleanly"
                );
                set_clean_exit();
                terminate_self(0);
            }
            info!("WM_ENDSESSION(FALSE): session end cancelled");
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            if wp.0 as u32 == PBT_APMSUSPEND {
                info!("PBT_APMSUSPEND: recovering synchronously");
                let s = sync_recover("suspend");
                info!(
                    restored = s.restored(),
                    failed = s.failed(),
                    "suspend: recovered"
                );
                post(Cmd::EndAll {
                    reason: EndReason::Shutdown,
                    why: "suspend",
                });
            }
            LRESULT(1)
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            info!(msg, "display/DPI change");
            post(Cmd::DisplayChanged);
            LRESULT(0)
        }
        WM_HOTKEY => {
            // Take the foreground window now (same thread as the control loop, so it is the one
            // the user pressed the key over).
            let fg = hooks::foreground_window();
            if let Some(act) = hooks::action_of_hotkey_id(wp.0) {
                post(Cmd::TableHotkey {
                    action: act,
                    foreground: fg,
                });
            } else if let Some(side) = hooks::side_of_hotkey_id(wp.0) {
                post(Cmd::Hotkey {
                    side,
                    foreground: fg,
                });
            }
            LRESULT(0)
        }
        WM_APP_FAKE_FOREGROUND => {
            post(Cmd::Foreground {
                hwnd: wp.0 as u64,
                tick: hooks::tick_ms(),
                verify: false,
            });
            LRESULT(0)
        }
        WM_APP_FAKE_MOVESIZE => {
            post(Cmd::MoveSize {
                hwnd: wp.0 as u64,
                end: lp.0 != 0,
            });
            LRESULT(0)
        }
        WM_CLOSE => LRESULT(0),
        // SAFETY: default handling for our own window.
        _ => unsafe { DefWindowProcW(h, msg, wp, lp) },
    }
}

fn create_hidden_window() -> Result<HWND> {
    // SAFETY: class registration and window creation on this (the control loop's) thread; the
    // class name and title are static wide strings.
    unsafe {
        let hinst = GetModuleHandleW(None).context("GetModuleHandleW")?;
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: w!("WindowBridgeAgentHidden"),
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 {
            bail!("RegisterClassExW failed");
        }
        // Top-level (not HWND_MESSAGE) so it receives the session/power/display broadcasts;
        // never shown, never activatable.
        let h = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("WindowBridgeAgentHidden"),
            w!("WindowBridge agent"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .context("CreateWindowExW")?;
        Ok(h)
    }
}

fn display_affinity(hwnd: u64) -> u32 {
    let mut a = 0u32;
    // SAFETY: plain query with a valid out pointer.
    let _ = unsafe { GetWindowDisplayAffinity(HWND(hwnd as usize as *mut _), &mut a) };
    a
}

// ---------------------------------------------------------------------------------------------
// Control loop
// ---------------------------------------------------------------------------------------------

enum Cmd {
    Control(Incoming),
    /// A control reply was written to the pipe.
    ReplyFlushed {
        teleport_ok: bool,
        shutdown: bool,
    },
    PeerLost {
        peer_id: u64,
        why: String,
    },
    PeerLeaseEnd {
        peer_id: u64,
        lease: u64,
        reason: EndReason,
    },
    CaptureClosed {
        lease: u64,
    },
    /// After a synchronous recover (session end, suspend): end every lease.
    EndAll {
        reason: EndReason,
        why: &'static str,
    },
    DisplayChanged,
    MoveSize {
        hwnd: u64,
        end: bool,
    },
    /// Desk mode: the members' sides changed.
    Layout(Layout),
    /// `<MODS>+Left/Right`: teleport `foreground` (captured in the window procedure) toward the
    /// peer on `side`.
    Hotkey {
        side: Side,
        foreground: Option<u64>,
    },
    /// Phase 3 hotkey table action (`Win+Shift+Alt+Arrow/1..8/Backspace/...`, `Ctrl+Alt+1..8`).
    TableHotkey {
        action: wb_core::hotkeys::HotkeyAction,
        foreground: Option<u64>,
    },
    /// Emergency panic triggered by peer `Control::Panic`.
    PanicFromPeer,
    /// A viewer pressed its teleport hotkey (`Control::TeleportRequest`): teleport our foreground
    /// window to it, under the same rules as the local hotkey.
    PeerTeleportRequest {
        peer_id: u64,
    },
    /// `EVENT_SYSTEM_FOREGROUND`: `hwnd` became the foreground window at `tick` (ms).
    Foreground {
        hwnd: u64,
        tick: u32,
        verify: bool,
    },
}

/// The hook callback (runs on the control-loop thread from its message pump).
fn on_foreground_event(hwnd: u64, tick: u32) {
    post(Cmd::Foreground {
        hwnd,
        tick,
        verify: true,
    });
}

enum PeerCmd {
    Start {
        lease: u64,
        sh: Arc<Shared>,
        spawn: Control,
        input: lease_input::InputPlan,
    },
    End {
        lease: u64,
        reason: EndReason,
    },
}

/// One QUIC connection to a peer (several per peer since M7; each carries at most one lease).
struct PeerSlot {
    /// `Hello.device_name`.
    name: String,
    device_id: String,
    caps: Capabilities,
    video_cap: Option<(u32, u32, u32)>,
    /// Dial label (testbed machine name or the `--connect` text) when we dialled this peer.
    label: Option<String>,
    tx: tokio::sync::mpsc::UnboundedSender<PeerCmd>,
    /// The lease this connection carries (or is reserved for while the teleport runs). The viewer
    /// shows one lease per connection.
    lease: Option<u64>,
    /// Never give this connection a (new) lease: its lease ended (the viewer closes it) or the dial
    /// pool is closing it as a surplus idle connection.
    retired: bool,
    /// The dial pool this connection belongs to (woken whenever the connection takes or ends a
    /// lease); `None` for accepted connections.
    pool: Option<Arc<Notify>>,
}

impl PeerSlot {
    /// Free for a new lease.
    fn idle(&self) -> bool {
        (self.lease.is_none() || self.caps.contains(Capabilities::MUX_LEASES)) && !self.retired
    }

    fn wake_pool(&self) {
        if let Some(w) = &self.pool {
            w.notify_one();
        }
    }
}

impl PeerSlot {
    /// `--peer` / layout name match: the peer's own name or the label we dialled it by.
    fn matches(&self, want: &str) -> bool {
        self.name.eq_ignore_ascii_case(want)
            || self
                .label
                .as_deref()
                .is_some_and(|l| l.eq_ignore_ascii_case(want))
    }
}

/// Which peer a teleport should go to.
enum PeerSel {
    /// Any connected viewer with a free slot.
    Any,
    /// A peer by name (`teleport --peer`).
    Name(String),
    /// The peer on that side of this machine (hotkey; `[layout]` in `testbed.toml`).
    Side(Side),
}

/// What a hotkey press does (`03 section 3`: hotkey is a user-return trigger).
#[derive(Debug, PartialEq, Eq)]
enum HotkeyAction {
    /// End this lease (wire id) as a user return.
    Return(u64),
    /// Teleport the foreground window toward the peer on the pressed side.
    Teleport,
}

/// The arrow is the direction the window travels. If a lease is active on the peer configured on
/// the OPPOSITE side, the newest such lease returns (precedence over teleporting). `leases` are
/// `(wire id, peer name, creation seq)`.
fn hotkey_action(side: PeerSide, layout: &Layout, leases: &[(u64, &str, u64)]) -> HotkeyAction {
    let opposite = match side {
        PeerSide::Left => PeerSide::Right,
        PeerSide::Right => PeerSide::Left,
    };
    let Some(peer) = layout.peer_on(opposite) else {
        return HotkeyAction::Teleport;
    };
    leases
        .iter()
        .filter(|(_, name, _)| name.eq_ignore_ascii_case(peer))
        .max_by_key(|(_, _, seq)| *seq)
        .map_or(HotkeyAction::Teleport, |(wire, _, _)| {
            HotkeyAction::Return(*wire)
        })
}

/// Minimum spacing of `TeleportRequest`s from one peer.
const PEER_TELEPORT_MIN_GAP: Duration = Duration::from_secs(1);

/// More than one request per [`PEER_TELEPORT_MIN_GAP`] from one peer.
fn peer_rate_limited(last: Option<Instant>, now: Instant) -> bool {
    last.is_some_and(|l| now.saturating_duration_since(l) < PEER_TELEPORT_MIN_GAP)
}

/// Whether a `TeleportRequest` from a peer may proceed, and toward which side: the side of
/// `[layout]` the peer is on (the same side a local hotkey press with the arrow toward it names).
/// (M7: no "already shows a lease" refusal any more; `pick_peer` applies the `--max-leases` cap.)
fn peer_teleport_gate(
    disabled: bool,
    layout: &Layout,
    name: &str,
    label: Option<&str>,
    viewer: bool,
) -> Result<PeerSide, &'static str> {
    if disabled {
        return Err("peer teleport is disabled (--no-peer-teleport)");
    }
    if !viewer {
        return Err("peer is not a viewer");
    }
    let Some(side) = layout
        .side_of(name)
        .or_else(|| label.and_then(|l| layout.side_of(l)))
    else {
        return Err("peer is not in [layout]");
    };
    Ok(side)
}

/// The `--max-leases` refusal (`None` = below the cap).
fn cap_refusal(peer: &str, active: usize, max: usize) -> Option<String> {
    (active >= max.max(1)).then(|| {
        format!(
            "peer {peer:?} already shows {active} teleported window(s) (--max-leases {max}); return one first"
        )
    })
}

/// State of one pooled connection, as the dial pool sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnState {
    /// Dialled, Hello exchange not finished (not registered yet).
    Handshake,
    /// Registered, no lease: ready for the next teleport.
    Idle,
    /// Carries (or is reserved for) a lease.
    Leased,
    /// Its lease ended or it is being closed; never reused.
    Retired,
}

/// What a dial pool does next.
#[derive(Debug, PartialEq, Eq)]
enum PoolStep {
    /// Open one more connection.
    Dial,
    /// Close these idle connections (at most one idle connection per peer stays open).
    Close(Vec<u64>),
    Wait,
}

/// The pool decision for one peer address. `conns` are the pool's live connections
/// `(peer id, state)`; peer ids grow with time, so the highest is the newest.
/// * more than one idle connection: close all but the newest;
/// * no idle connection, none in the handshake and fewer than `max_leases` leases: dial;
/// * otherwise wait (a handshake is in flight, or the cap is reached).
fn pool_step(conns: &[(u64, ConnState)], max_leases: usize) -> PoolStep {
    let idle: Vec<u64> = conns
        .iter()
        .filter(|c| c.1 == ConnState::Idle)
        .map(|c| c.0)
        .collect();
    if let Some(&keep) = idle.iter().max()
        && idle.len() > 1
    {
        return PoolStep::Close(idle.into_iter().filter(|&i| i != keep).collect());
    }
    let handshaking = conns.iter().any(|c| c.1 == ConnState::Handshake);
    let leased = conns.iter().filter(|c| c.1 == ConnState::Leased).count();
    if idle.is_empty() && !handshaking && leased < max_leases.max(1) {
        PoolStep::Dial
    } else {
        PoolStep::Wait
    }
}

fn side_of_peer_side(s: PeerSide) -> Side {
    match s {
        PeerSide::Left => Side::Left,
        PeerSide::Right => Side::Right,
    }
}

fn peer_side(s: Side) -> PeerSide {
    match s {
        Side::Left => PeerSide::Left,
        Side::Right => PeerSide::Right,
    }
}

/// Dial-loop status for `status` (label -> state text).
type Dials = Arc<Mutex<BTreeMap<String, String>>>;

type Peers = Arc<Mutex<BTreeMap<u64, PeerSlot>>>;

struct Lease {
    id: String,
    hwnd: u64,
    pid: u32,
    park: ParkStrategy,
    peer_id: u64,
    peer_name: String,
    /// `Hello.device_id` of the peer: the `--max-leases` cap counts leases per device.
    peer_device: String,
    title: String,
    /// What started the lease (`control pipe`, `hotkey`, `peer-hotkey`).
    via: String,
    /// `GetTickCount` right after the park finished: foreground events at or before this are
    /// side effects of the park itself, not user activations.
    parked_tick: u32,
    /// Creation order (monotonic per agent run); the newest lease is the hotkey-return target.
    seq: u64,
    // Dropped last: stops the capture (no callback after drop returns).
    capture: Capture,
    sh: Arc<Shared>,
    input: Arc<lease_input::InputShared>,
    /// The lease's `WindowSpawn` carried `SpawnFlags::RAW_KEYS`.
    raw_keys: bool,
}

struct Agent {
    journal: Journal,
    peers: Peers,
    leases: BTreeMap<u64, Lease>,
    next_seq: u64,
    stats: Arc<AppStats>,
    listen: SocketAddr,
    simulate_hang: bool,
    simulate_panic: bool,
    sim_armed: bool,
    sim_due: Option<Instant>,
    exit_due: Option<Instant>,
    /// `--teleport-allow` (lowercase file names); empty = no restriction.
    allow: Vec<String>,
    layout: Layout,
    dials: Dials,
    hotkeys: Value,
    foreground_hook: bool,
    last_hotkey: Option<Value>,
    last_foreground: Option<Value>,
    /// `--no-peer-teleport`.
    no_peer_teleport: bool,
    /// `--raw-keys`.
    raw_keys: crate::common::RawKeysMode,
    /// Per peer device (`Hello.device_id`; a peer has several connections since M7): when its
    /// last (non rate-limited) `TeleportRequest` arrived.
    peer_tp_last: BTreeMap<String, Instant>,
    peer_tp_requests: u64,
    peer_tp_refused: u64,
    last_peer_teleport: Option<Value>,
    /// `--max-leases`: leases one peer may show at once.
    max_leases: usize,
    /// Teleports refused because the peer was at `--max-leases`.
    max_leases_refused: u64,
    /// Teleports (any trigger) of a window that is already teleported: nothing done.
    already_teleported: u64,
    drag_origin: Option<(u64, [i32; 4])>,
}

/// A connection reserved for a teleport in progress (`PeerSlot.lease = Some(wire)`), so neither
/// another teleport nor the dial pool's surplus close can take it. Dropped without
/// [`Reservation::keep`] (the teleport failed), the connection is idle again.
struct Reservation {
    peers: Peers,
    peer_id: u64,
    wire: u64,
    keep: bool,
}

impl Reservation {
    fn keep(mut self) {
        self.keep = true;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Some(s) = lock(&self.peers).get_mut(&self.peer_id)
            && s.lease == Some(self.wire)
        {
            s.lease = None;
            s.wake_pool();
        }
    }
}

fn skip_drag_teleport_for_own_window(is_pip: bool, window_pid: Option<u32>, own_pid: u32) -> bool {
    is_pip || window_pid == Some(own_pid)
}

impl Agent {
    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Control(Incoming { req, reply }) => {
                let v = match req {
                    Request::Teleport {
                        title,
                        pid,
                        park,
                        peer,
                    } => match self.teleport(title, pid, park, peer) {
                        Ok(v) => v,
                        Err(e) => {
                            warn!("teleport refused: {e:#}");
                            json!({"ok": false, "error": format!("{e:#}")})
                        }
                    },
                    Request::Return { lease, all } => self.user_return(lease, all),
                    Request::Panic => self.panic_all(true),
                    Request::Status => self.status(),
                    Request::Shutdown => self.shutdown(),
                    // Desk commands are answered by `crate::desk::dispatch` before they get here.
                    _ => crate::desk::err("bad_request", "not handled here"),
                };
                let _ = reply.send(v);
            }
            Cmd::ReplyFlushed {
                teleport_ok,
                shutdown,
            } => {
                if teleport_ok && self.sim_due.is_some() {
                    self.sim_due = Some(Instant::now());
                }
                if shutdown && self.exit_due.is_some() {
                    // A moment for the viewers' LeaseEnd(Shutdown) to leave the socket.
                    self.exit_due = Some(Instant::now() + Duration::from_millis(150));
                }
            }
            Cmd::PeerLost { peer_id, why } => {
                let ids: Vec<u64> = self
                    .leases
                    .iter()
                    .filter(|(_, l)| l.peer_id == peer_id)
                    .map(|(k, _)| *k)
                    .collect();
                if !ids.is_empty() {
                    warn!(peer_id, %why, leases = ids.len(), "connection to viewer lost: centre-restoring its leases");
                }
                for id in ids {
                    self.end_lease(id, RestoreMode::Centre, None, "connection lost");
                }
            }
            Cmd::PeerLeaseEnd {
                peer_id,
                lease,
                reason,
            } => {
                if self
                    .leases
                    .get(&lease)
                    .is_some_and(|l| l.peer_id == peer_id)
                {
                    let mode = if reason == EndReason::UserReturn {
                        RestoreMode::Original
                    } else {
                        RestoreMode::Centre
                    };
                    self.end_lease(lease, mode, None, &format!("viewer LeaseEnd {reason:?}"));
                } else {
                    debug!(peer_id, lease, "LeaseEnd for an unknown lease");
                }
            }
            Cmd::CaptureClosed { lease } => {
                if self.leases.contains_key(&lease) {
                    info!(
                        lease = format_args!("{lease:016x}"),
                        "captured window closed: LeaseEnd AppExited"
                    );
                    // The identity check finds the window gone: the entry is deleted, nothing is
                    // touched (a window that is somehow still there gets a centre restore).
                    self.end_lease(
                        lease,
                        RestoreMode::Centre,
                        Some(EndReason::AppExited),
                        "app exited",
                    );
                }
            }
            Cmd::EndAll { reason, why } => {
                let ids: Vec<u64> = self.leases.keys().copied().collect();
                for id in ids {
                    self.end_lease(id, RestoreMode::Centre, Some(reason), why);
                }
            }
            Cmd::DisplayChanged => self.revalidate(),
            Cmd::Layout(l) => {
                if l != self.layout {
                    info!(?l, "desk: layout changed");
                    self.layout = l;
                }
            }
            Cmd::Hotkey { side, foreground } => self.on_hotkey(side, foreground),
            Cmd::TableHotkey { action, foreground } => self.on_table_hotkey(action, foreground),
            Cmd::PanicFromPeer => {
                let _ = self.panic_all(false);
            }
            Cmd::PeerTeleportRequest { peer_id } => self.on_peer_teleport(peer_id),
            Cmd::Foreground { hwnd, tick, verify } => self.on_foreground(hwnd, tick, verify),
            Cmd::MoveSize { hwnd, end } => self.on_move_size(hwnd, end),
        }
    }

    fn on_move_size(&mut self, hwnd: u64, end: bool) {
        let root = hooks::root_window(hwnd);
        if hooks::is_shell_or_desktop(root) {
            return;
        }
        // Dragging a received PiP back across the edge facing its home PC returns the window.
        if let Some((lease_id, home_edge)) = crate::win_viewer::pip_info_for_hwnd(root) {
            if !end {
                self.drag_origin = hooks::window_frame_rect(root).map(|r| (root, r));
                return;
            }
            let Some((orig_hwnd, old_rect)) = self.drag_origin.take() else {
                return;
            };
            if orig_hwnd != root {
                return;
            }
            let Some(new_rect) = hooks::window_frame_rect(root) else {
                return;
            };
            let desktop = hooks::virtual_desktop_rect();
            let cursor = hooks::cursor_pos();
            if wb_core::map::detect_pip_drag_return(
                desktop, old_rect, new_rect, cursor, home_edge, false,
            ) {
                info!(
                    hwnd = root,
                    lease_id = format_args!("{lease_id:016x}"),
                    edge = ?home_edge,
                    "PiP dragged back across home edge: returning window"
                );
                crate::win_viewer::return_lease_id(lease_id);
            }
            return;
        }
        if skip_drag_teleport_for_own_window(
            crate::win_viewer::is_our_pip(root),
            wb_win32::window_info(root).map(|i| i.pid),
            std::process::id(),
        ) {
            return;
        }
        if !end {
            if self.leases.values().any(|l| l.hwnd == root) {
                return;
            }
            self.drag_origin = hooks::window_frame_rect(root).map(|r| (root, r));
            return;
        }
        let Some((orig_hwnd, old_rect)) = self.drag_origin.take() else {
            return;
        };
        if orig_hwnd != root || self.leases.values().any(|l| l.hwnd == root) {
            return;
        }
        let Some(new_rect) = hooks::window_frame_rect(root) else {
            return;
        };
        let zoomed = wb_win32::input::is_zoomed(root);
        let desktop = hooks::virtual_desktop_rect();
        let cursor = hooks::cursor_pos();
        let Some(cross) =
            wb_core::map::detect_window_drag_seam(desktop, old_rect, new_rect, cursor, zoomed)
        else {
            return;
        };
        let peer_name = if let Some(d) = crate::desk::global() {
            let df = d.desk_file();
            let nodes = df.map_nodes();
            let Some(me) = nodes.first() else {
                return;
            };
            let Some(target) = wb_core::map::window_peer_at_edge(
                me,
                &nodes[1..],
                wb_core::map::DEFAULT_GAP_TOL,
                cross.edge,
                cross.ortho_px,
            ) else {
                return;
            };
            let Some(m) = df.member(&target.device_id) else {
                return;
            };
            m.name.clone()
        } else {
            let side = match cross.edge {
                Edge::Left => PeerSide::Left,
                Edge::Right => PeerSide::Right,
                Edge::Top | Edge::Bottom => return,
            };
            let Some(p) = self.layout.peer_on(side) else {
                return;
            };
            p.to_owned()
        };
        // Restore clean pre-drag coordinates (and size if Windows Aero Snap resized it) before
        // park::snapshot so Return puts it back on-screen at its exact pre-drag geometry.
        hooks::restore_window_rect(root, old_rect);
        match self.hotkey_teleport_named(Instant::now(), &peer_name, Some(root), "drag-seam") {
            Ok(_) => {
                info!(hwnd = root, peer = %peer_name, edge = ?cross.edge, "drag-to-teleport succeeded")
            }
            Err(e) => warn!(hwnd = root, peer = %peer_name, "drag-to-teleport refused: {e:#}"),
        }
    }

    /// `EVENT_SYSTEM_FOREGROUND` for `hwnd`: if it is a parked lease, the user (Alt-Tab, Task
    /// View) or the OS activated it - an invisible window must never hold the keyboard - so
    /// treat it as a user return (original placement, `LeaseEnd UserReturn` to the peer).
    fn on_foreground(&mut self, hwnd: u64, tick: u32, verify: bool) {
        let Some((wire, id, parked_tick)) = self
            .leases
            .iter()
            .find(|(_, l)| l.hwnd == hwnd)
            .map(|(w, l)| (*w, l.id.clone(), l.parked_tick))
        else {
            return;
        };
        // Events generated while we parked the window are side effects, not user activations.
        if (tick.wrapping_sub(parked_tick) as i32) <= 0 {
            debug!(lease_id = %id, hwnd, "foreground event at/before the park finished: ignored");
            return;
        }
        // The event may be stale by the time it is handled (focus moved on again).
        if verify && hooks::foreground_window() != Some(hwnd) {
            debug!(lease_id = %id, hwnd, "parked window is no longer foreground: ignored");
            return;
        }
        // M5: a posted click makes focus-taking children (Button, Edit, ListView, Chromium's render
        // widget, ...) call SetFocus, which activates the parked window's top level and - when the
        // user has been idle on this PC for longer than the foreground lock timeout, i.e. exactly
        // when they work on the other machine - really takes the foreground. That is a side effect of
        // our own injected input, not a user return: keep the lease. The window keeps the foreground
        // while the remote user interacts (a deactivation would cancel an Edit's mouse capture and
        // drop its focus mid-drag); the input worker hands the foreground back to the window that
        // had it once the input pauses, because an invisible window must not hold this PC's keyboard.
        if let Some(l) = self.leases.get(&wire)
            && l.input.injected_within(Duration::from_millis(1500))
        {
            l.input.stolen.store(true, Relaxed);
            info!(lease_id = %id, hwnd, "parked window took the foreground because of injected input: lease kept, foreground returns when the input pauses");
            return;
        }
        info!(lease_id = %id, hwnd, "parked window was activated (Alt-Tab / OS): user return");
        self.last_foreground = Some(json!({
            "lease_id": id, "hwnd": hwnd, "at_us": now_us(), "outcome": "user return",
        }));
        self.end_lease(
            wire,
            RestoreMode::Original,
            Some(EndReason::UserReturn),
            "parked window activated",
        );
    }

    /// `<MODS>+Left/Right`: return the newest lease on the opposite side's peer, else teleport
    /// the foreground window toward the peer on that side.
    fn on_hotkey(&mut self, side: Side, foreground: Option<u64>) {
        let t0 = Instant::now();
        let view: Vec<(u64, &str, u64)> = self
            .leases
            .iter()
            .map(|(w, l)| (*w, l.peer_name.as_str(), l.seq))
            .collect();
        let action = hotkey_action(peer_side(side), &self.layout, &view);
        if let HotkeyAction::Return(wire) = action {
            let id = self.leases.get(&wire).map(|l| l.id.clone());
            info!(?side, lease_id = ?id, "hotkey: user return of the lease on the opposite side");
            // Same path and restore mode as a viewer `LeaseEnd { UserReturn }`
            // (`Cmd::PeerLeaseEnd`), plus the LeaseEnd to the viewer so its PiP closes.
            self.end_lease(
                wire,
                RestoreMode::Original,
                Some(EndReason::UserReturn),
                "hotkey return",
            );
            self.last_hotkey = Some(json!({
                "side": format!("{side:?}"), "foreground": foreground, "at_us": now_us(),
                "result": {"outcome": "returned", "lease_id": id},
            }));
            return;
        }
        let res = self.hotkey_teleport(t0, side, foreground, "hotkey");
        let outcome = match &res {
            Ok(v) if v.get("noop").is_some() => {
                json!({"outcome": "noop", "reason": v.get("reason"), "lease_id": v.get("lease_id")})
            }
            Ok(v) => {
                info!(?side, lease_id = ?v.get("lease_id"), "hotkey: teleported the foreground window");
                json!({"outcome": "teleported", "lease_id": v.get("lease_id")})
            }
            Err(e) => {
                warn!(?side, "hotkey refused: {e:#}");
                json!({"outcome": "refused", "reason": format!("{e:#}")})
            }
        };
        self.last_hotkey = Some(json!({
            "side": format!("{side:?}"), "foreground": foreground, "at_us": now_us(), "result": outcome,
        }));
    }

    fn panic_all(&mut self, broadcast: bool) -> Value {
        warn!("PANIC triggered: returning every window and releasing all input");
        crate::kvm_win::panic_release_all();
        if broadcast {
            crate::desk::broadcast_panic();
        }
        self.user_return(None, true)
    }

    fn on_table_hotkey(&mut self, action: wb_core::hotkeys::HotkeyAction, foreground: Option<u64>) {
        use wb_core::hotkeys::HotkeyAction as Ha;
        let t0 = Instant::now();
        match action {
            Ha::SendDirection { edge } => match edge {
                Edge::Left => self.on_hotkey(Side::Left, foreground),
                Edge::Right => self.on_hotkey(Side::Right, foreground),
                Edge::Top | Edge::Bottom => {
                    if let Some(d) = crate::desk::global() {
                        let nodes = d.desk_file().map_nodes();
                        if let Some(me) = nodes.first()
                            && let Some(target) =
                                wb_core::map::peer_in_direction(me, &nodes[1..], edge)
                            && let Some(m) = d.desk_file().member(&target.device_id)
                        {
                            let _ =
                                self.hotkey_teleport_named(t0, &m.name, foreground, "hotkey-dir");
                        }
                    }
                }
            },
            Ha::SendComputer { slot } => {
                if slot <= 1 {
                    let _ = self.user_return(None, true);
                } else if let Some(d) = crate::desk::global() {
                    let df = d.desk_file();
                    if let Some(node) = df.map_nodes().into_iter().find(|n| n.slot == slot)
                        && node.accept_windows
                        && let Some(m) = df.member(&node.device_id)
                    {
                        let _ = self.hotkey_teleport_named(t0, &m.name, foreground, "hotkey-slot");
                    }
                }
            }
            Ha::BringWindowBack => {
                if foreground.is_some_and(crate::win_viewer::is_our_pip) {
                    let _ = crate::win_viewer::return_focused_or_newest();
                } else if let Some((&wire, _)) = self.leases.iter().max_by_key(|(_, l)| l.seq) {
                    self.end_lease(
                        wire,
                        RestoreMode::Original,
                        Some(EndReason::UserReturn),
                        "hotkey bring back",
                    );
                } else {
                    let _ = crate::win_viewer::return_focused_or_newest();
                }
            }
            Ha::BringAllBack => {
                let _ = self.user_return(None, true);
            }
            Ha::JumpPointer { slot } => {
                crate::kvm_win::jump_to_slot(slot);
            }
            Ha::JumpPointerHome => {
                crate::kvm_win::jump_home();
            }
            Ha::LockCursorToggle => {
                crate::kvm_win::toggle_lock();
            }
            Ha::PauseSharingToggle => {
                crate::kvm_win::toggle_user_pause();
            }
            Ha::SendClipboardNow => {
                crate::kvm_win::send_clipboard_now();
            }
            Ha::NextComputer => {
                crate::kvm_win::jump_cycle(true);
            }
            Ha::PrevComputer => {
                crate::kvm_win::jump_cycle(false);
            }
            Ha::ShowMap => {
                if let Some(d) = crate::desk::global() {
                    let d = d.clone();
                    tokio::spawn(async move {
                        let _ = d.handle(Request::Identify).await;
                    });
                }
            }
            Ha::Panic => {
                let _ = self.panic_all(true);
            }
        }
    }

    fn hotkey_teleport_named(
        &mut self,
        t0: Instant,
        peer_name: &str,
        foreground: Option<u64>,
        via: &str,
    ) -> Result<Value> {
        let fg = foreground.context("no foreground window")?;
        let hwnd = hooks::root_window(fg);
        if hooks::is_shell_or_desktop(hwnd) {
            bail!("the foreground window is the shell/desktop");
        }
        if let Some(v) = self.already_leased(hwnd, via) {
            return Ok(v);
        }
        let v = self.teleport_hwnd(
            t0,
            hwnd,
            ParkStrategy::AlphaGhost,
            PeerSel::Name(peer_name.to_owned()),
            via,
        )?;
        if recovery::activate() && hooks::foreground_window() == Some(hwnd) {
            let skip: Vec<u64> = self.leases.values().map(|l| l.hwnd).collect();
            let _ = hooks::activate_next_window(&skip);
        }
        Ok(v)
    }

    /// `Control::TeleportRequest` from peer `peer_id`: as if the user pressed the teleport hotkey
    /// here with the arrow toward that peer (`via = "peer-hotkey"`), but never a return.
    /// Everything the local hotkey enforces still applies (allow-list, blocklist, protected and
    /// elevated windows, shell/desktop). Logs carry no window titles.
    fn on_peer_teleport(&mut self, peer_id: u64) {
        let t0 = Instant::now();
        self.peer_tp_requests += 1;
        let slot = lock(&self.peers)
            .get(&peer_id)
            .map(|s| (s.name.clone(), s.label.clone(), s.caps, s.device_id.clone()));
        let name = slot.as_ref().map(|s| s.0.clone()).unwrap_or_default();
        let mut hwnd = None;
        let result: Result<Value, String> = match slot {
            None => Err("unknown peer".into()),
            Some(_) if self.no_peer_teleport => {
                Err("peer teleport is disabled (--no-peer-teleport)".into())
            }
            Some((_, _, _, ref dev))
                if peer_rate_limited(self.peer_tp_last.get(dev).copied(), t0) =>
            {
                Err("rate limited (1 request per second per peer)".into())
            }
            Some((name, label, caps, dev)) => {
                self.peer_tp_last.insert(dev, t0);
                match peer_teleport_gate(
                    false,
                    &self.layout,
                    &name,
                    label.as_deref(),
                    caps.contains(Capabilities::VIEWER),
                ) {
                    Err(why) => Err(why.into()),
                    Ok(ps) => {
                        hwnd = hooks::foreground_window();
                        self.hotkey_teleport(t0, side_of_peer_side(ps), hwnd, "peer-hotkey")
                            .map_err(|e| format!("{e:#}"))
                    }
                }
            }
        };
        let outcome = match &result {
            Ok(v) if v.get("noop").is_some() => {
                info!(peer_id, peer = %name, hwnd, lease_id = ?v.get("lease_id"),
                      "peer teleport request: the foreground window is already teleported; nothing to do");
                json!({"outcome": "noop", "reason": v.get("reason"), "lease_id": v.get("lease_id")})
            }
            Ok(v) => {
                info!(peer_id, peer = %name, hwnd, lease_id = ?v.get("lease_id"), exe = ?v.get("exe"),
                      "peer teleport request: teleported the foreground window");
                json!({"outcome": "teleported", "lease_id": v.get("lease_id"),
                       "exe": v.get("exe"), "via": v.get("via")})
            }
            Err(why) => {
                self.peer_tp_refused += 1;
                warn!(peer_id, peer = %name, hwnd, "peer teleport request refused: {why}");
                json!({"outcome": "refused", "reason": why})
            }
        };
        self.last_peer_teleport = Some(json!({
            "peer": name, "hwnd": hwnd, "at_us": now_us(), "result": outcome,
        }));
    }

    fn hotkey_teleport(
        &mut self,
        t0: Instant,
        side: Side,
        foreground: Option<u64>,
        via: &str,
    ) -> Result<Value> {
        let fg = foreground.context("no foreground window")?;
        let hwnd = hooks::root_window(fg);
        if hooks::is_shell_or_desktop(hwnd) {
            bail!("the foreground window is the shell/desktop");
        }
        if let Some(v) = self.already_leased(hwnd, via) {
            return Ok(v);
        }
        let v = self.teleport_hwnd(t0, hwnd, ParkStrategy::AlphaGhost, PeerSel::Side(side), via)?;
        // The window we just parked is still the foreground window: an invisible window must not
        // keep the keyboard. Hand focus to the next normal window (user gesture only; never in
        // test runs, which set WB_NO_ACTIVATE=1).
        if recovery::activate() && hooks::foreground_window() == Some(hwnd) {
            let skip: Vec<u64> = self.leases.values().map(|l| l.hwnd).collect();
            let to = hooks::activate_next_window(&skip);
            info!(?to, "parked window held the foreground: yielded focus");
        }
        Ok(v)
    }

    fn check_allowed(&self, exe_name: &str) -> Result<()> {
        if self.allow.is_empty() || self.allow.iter().any(|a| a.eq_ignore_ascii_case(exe_name)) {
            return Ok(());
        }
        bail!(
            "{exe_name:?} is not in --teleport-allow ({}); window untouched",
            self.allow.join(", ")
        )
    }

    /// A teleport of a window that is already teleported does nothing (counted and logged; M7:
    /// the hotkey and the peer's pull shortcut are pressed repeatedly while windows are away).
    fn already_leased(&mut self, hwnd: u64, via: &str) -> Option<Value> {
        let id = self.leases.values().find(|l| l.hwnd == hwnd)?.id.clone();
        self.already_teleported += 1;
        info!(lease_id = %id, hwnd, via, "window is already teleported: nothing to do");
        Some(json!({"ok": true, "noop": true, "lease_id": id, "reason": "already teleported"}))
    }

    /// Choose and reserve the connection for a new lease (wire id `wire`): an idle connection of
    /// a matching viewer whose peer (device) shows fewer than `--max-leases` leases, the newest
    /// first. When the peer is connected but has no idle connection right now (its dial pool is
    /// opening the next one), waits up to [`IDLE_WAIT`]. Returns the reservation, the peer's name
    /// and device id, and the edge to dock the PiP at.
    fn pick_peer(
        &mut self,
        sel: &PeerSel,
        wire: u64,
    ) -> Result<(Reservation, String, String, Edge)> {
        enum Pick {
            Got(u64, String, String, Option<String>),
            Capped(String),
            NotConnected,
            Wait(String),
        }
        let want: Option<String> = match sel {
            PeerSel::Any => None,
            PeerSel::Name(n) => Some(n.clone()),
            PeerSel::Side(s) => Some(
                self.layout
                    .peer_on(peer_side(*s))
                    .with_context(|| {
                        format!(
                            "no peer is configured on the {s:?} side ([layout] in testbed.toml)"
                        )
                    })?
                    .to_owned(),
            ),
        };
        let t0 = Instant::now();
        let (peer_id, name, device_id, label) = loop {
            let pick = {
                let mut p = lock(&self.peers);
                let leases = &self.leases;
                let active = |dev: &str| leases.values().filter(|l| l.peer_device == dev).count();
                // Newest connection first (peer ids grow).
                let matching: Vec<u64> = p
                    .iter()
                    .rev()
                    .filter(|(_, s)| {
                        s.caps.contains(Capabilities::VIEWER)
                            && want.as_deref().is_none_or(|n| s.matches(n))
                    })
                    .map(|(id, _)| *id)
                    .collect();
                let free = matching.iter().copied().find(|id| {
                    let s = &p[id];
                    s.idle() && active(&s.device_id) < self.max_leases
                });
                if let Some(id) = free {
                    let s = p.get_mut(&id).expect("listed above");
                    if !s.caps.contains(Capabilities::MUX_LEASES) {
                        s.lease = Some(wire);
                        // The pool dials the next idle connection right away.
                        s.wake_pool();
                    }
                    Pick::Got(id, s.name.clone(), s.device_id.clone(), s.label.clone())
                } else if let Some(why) = matching.iter().find_map(|id| {
                    let s = &p[id];
                    cap_refusal(&s.name, active(&s.device_id), self.max_leases)
                }) {
                    Pick::Capped(why)
                } else if let Some(id) = matching.first() {
                    Pick::Wait(p[id].name.clone())
                } else {
                    Pick::NotConnected
                }
            };
            match pick {
                Pick::Got(id, n, d, l) => break (id, n, d, l),
                Pick::Capped(why) => {
                    self.max_leases_refused += 1;
                    bail!(why);
                }
                Pick::NotConnected => {
                    return Err(match want {
                        Some(n) => anyhow!("peer {n:?} is not connected"),
                        None => anyhow!("no viewer connected"),
                    });
                }
                Pick::Wait(n) => {
                    if t0.elapsed() >= IDLE_WAIT {
                        bail!(
                            "peer {n:?} has no free connection (each teleported window needs its own; the next one did not connect within {IDLE_WAIT:?})"
                        );
                    }
                    std::thread::sleep(Duration::from_millis(10));
                    wd_tick();
                }
            }
        };
        if t0.elapsed() > Duration::from_millis(50) {
            debug!(
                ms = t0.elapsed().as_millis() as u64,
                "waited for the next idle connection"
            );
        }
        // The PiP docks at the viewer's edge that faces us: prefer the 2D screen map (supports
        // Left/Right/Top/Bottom), falling back to legacy 1D `layout`.
        let edge = crate::desk::global()
            .and_then(|d| {
                let df = d.desk_file();
                let nodes = df.map_nodes();
                let me = nodes.first()?;
                let target = nodes[1..].iter().find(|n| {
                    n.device_id.eq_ignore_ascii_case(&device_id)
                        || df.member(&n.device_id).is_some_and(|m| {
                            m.name.eq_ignore_ascii_case(&name)
                                || label
                                    .as_deref()
                                    .is_some_and(|l| m.name.eq_ignore_ascii_case(l))
                        })
                })?;
                wb_core::map::viewer_home_edge(me, target, wb_core::map::DEFAULT_GAP_TOL)
            })
            .unwrap_or_else(|| {
                let side = self
                    .layout
                    .side_of(&name)
                    .or_else(|| label.as_deref().and_then(|l| self.layout.side_of(l)))
                    .or(match sel {
                        PeerSel::Side(x) => Some(peer_side(*x)),
                        _ => None,
                    });
                match side {
                    Some(PeerSide::Right) => Edge::Left,
                    _ => Edge::Right,
                }
            });
        let res = Reservation {
            peers: self.peers.clone(),
            peer_id,
            wire,
            keep: false,
        };
        Ok((res, name, device_id, edge))
    }

    /// `teleport`: capture → first frame ≤ 500 ms (else refuse, nothing touched) → snapshot →
    /// durable journal entry → park → verify (fallback / undo) → `WindowSpawn` to the viewer.
    fn teleport(
        &mut self,
        title: Option<String>,
        pid: Option<u32>,
        want: ParkStrategy,
        peer: Option<String>,
    ) -> Result<Value> {
        let t0 = Instant::now();
        if title.is_none() && pid.is_none() {
            bail!("--title or --pid is required");
        }
        let hwnd = wb_win32::find_window(pid, title.as_deref())
            .with_context(|| format!("no visible window matches pid={pid:?} title={title:?}"))?;
        let sel = peer.map_or(PeerSel::Any, PeerSel::Name);
        self.teleport_hwnd(t0, hwnd, want, sel, "control pipe")
    }

    /// The shared teleport path (control pipe and hotkey). `t0` starts the `capture_setup_ms`
    /// measurement.
    fn teleport_hwnd(
        &mut self,
        t0: Instant,
        hwnd: u64,
        want: ParkStrategy,
        sel: PeerSel,
        via: &str,
    ) -> Result<Value> {
        let info = wb_win32::window_info(hwnd).context("window vanished")?;
        if info.pid == std::process::id() || crate::win_viewer::is_our_pip(hwnd) {
            bail!("refusing to teleport the agent's own window");
        }
        self.check_allowed(&info.exe_name)?;
        if let Some(v) = self.already_leased(hwnd, via) {
            bail!(
                "window {hwnd} is already teleported (lease {}); nothing to do",
                v["lease_id"].as_str().unwrap_or("?")
            );
        }
        let lease_id = journal::new_lease_id();
        let wire = u64::from_str_radix(&lease_id, 16).context("lease id")?;
        // Reserves the connection until the lease is in place (released on any error below).
        let (reservation, peer_name, device_id, edge) = self.pick_peer(&sel, wire)?;
        let peer_id = reservation.peer_id;
        if display_affinity(hwnd) != 0 {
            bail!("window is capture-protected (display affinity); window untouched");
        }
        // Vertical centre as a fraction of its monitor (`01 §8`), measured before the park.
        let y_ratio = hooks::y_ratio_of(hwnd).unwrap_or(0.5);
        // M5: classify (`02 §3`) before the park changes anything about the window.
        let blocklist: Vec<String> = std::env::var("WB_BLOCKLIST")
            .map(|v| {
                v.split(',')
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let cls = wb_win32::input::classify_with(hwnd, &blocklist);
        let (profile, accepted_before) = if cls.view_only.is_some() {
            (cls.input, false)
        } else {
            lease_input::cached_profile(&cls.exe_path, &cls.class).unwrap_or((cls.input, false))
        };
        // M7 + Phase 5: motion video negotiated against viewer codecs and clamped to receiver VideoCap.
        let (peer_caps, peer_vcap) = lock(&self.peers)
            .get(&peer_id)
            .map(|s| (s.caps, s.video_cap))
            .unwrap_or_default();
        let video = video_cfg_for(peer_caps, peer_vcap);
        let sh = Shared::with_video(self.stats.clone(), video);
        sh.lease.lease_id.store(wire, Relaxed);
        let tap = Arc::new(lease_input::DirtyTap::default());
        let capture = {
            let s1 = sh.clone();
            let t1 = tap.clone();
            let sink: Option<Arc<dyn wb_win32::VideoSink>> = match video {
                Some(_) => Some(sh.clone()),
                None => None,
            };
            Capture::start_video(
                hwnd,
                move |f| {
                    t1.on_frame(&f);
                    s1.on_frame(f);
                },
                move || post(Cmd::CaptureClosed { lease: wire }),
                sink,
            )
            .context("start capture; window untouched")?
        };
        sh.set_flusher(capture.flusher());
        // `01 §4`: refuse when the capture yields no first frame within 500 ms (counted from the
        // started capture session; device/session setup is reported separately).
        let capture_setup_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let t_cap = Instant::now();
        while !sh.have_frame.load(SeqCst) {
            if t_cap.elapsed() > FIRST_FRAME_MAX {
                drop(capture);
                bail!("no frame captured within 500 ms; window untouched");
            }
            std::thread::sleep(Duration::from_millis(2));
            wd_tick();
        }
        let first_frame_ms = t_cap.elapsed().as_secs_f64() * 1000.0;

        let t_park = Instant::now();
        let used = exclusive(Duration::from_secs(5), || -> Result<ParkStrategy> {
            let gen0 = RECOVER_GEN.load(SeqCst);
            let win = park::snapshot(hwnd).map_err(|e| anyhow!("snapshot: {e}"))?;
            let mut entry = LeaseEntry::new_windows(&device_id, &peer_name, want, win);
            entry.lease_id = lease_id.clone();
            // Durable before the first mutation (`03 §1`).
            self.journal.write(&entry).context("journal write")?;
            let used = self.park_verified(&mut entry, want)?;
            if RECOVER_GEN.load(SeqCst) != gen0 {
                // A synchronous recover ran while we parked (session end / suspend): it may have
                // restored and dropped the entry before the park finished. Put it back and
                // restore again.
                warn!(lease_id = %entry.lease_id, "recovery ran during the park: undoing the teleport");
                self.journal.write(&entry).context("journal write")?;
                recovery::restore_entries(
                    &self.journal,
                    vec![(entry, RestoreMode::Centre)],
                    RESTORE_TIMEOUT,
                    &mut wd_tick,
                );
                bail!("session end / suspend during teleport; window restored");
            }
            Ok(used)
        });
        let used = match used {
            Ok(u) => u,
            Err(e) => {
                drop(capture);
                return Err(e);
            }
        };
        let park_ms = t_park.elapsed().as_secs_f64() * 1000.0;
        let parked_tick = hooks::tick_ms();

        let (w, h) = sh.size();
        let spawn_flags =
            crate::common::spawn_flags(self.raw_keys, cls.profile, cls.view_only.is_some());
        let spawn = Control::WindowSpawn {
            lease_id: wire,
            origin_name: device_name(),
            origin_os: Os::Windows,
            process_name: info.exe_name.clone(),
            title: info.title.clone(),
            width: w,
            height: h,
            y_ratio,
            edge,
            flags: spawn_flags,
        };
        let input_shared = lease_input::InputShared::new(profile, cls.view_only);
        let plan = lease_input::InputPlan {
            hwnd,
            profile,
            accepted_before,
            exe_path: cls.exe_path.clone(),
            class: cls.class.clone(),
            park: used,
            tap,
            shared: input_shared.clone(),
        };
        let sent = {
            let p = lock(&self.peers);
            match p.get(&peer_id) {
                Some(s)
                    if s.lease == Some(wire)
                        || (s.caps.contains(Capabilities::MUX_LEASES) && !s.retired) =>
                {
                    s.tx.send(PeerCmd::Start {
                        lease: wire,
                        sh: sh.clone(),
                        spawn,
                        input: plan,
                    })
                    .is_ok()
                }
                _ => false,
            }
        };
        // From here on `end_lease` owns the connection's lease slot.
        reservation.keep();
        self.next_seq += 1;
        let seq = self.next_seq;
        self.stats.add_lease(seq, sh.lease.clone());
        self.leases.insert(
            wire,
            Lease {
                id: lease_id.clone(),
                hwnd,
                pid: info.pid,
                park: used,
                peer_id,
                peer_name: peer_name.clone(),
                peer_device: device_id.clone(),
                title: info.title.clone(),
                via: via.to_owned(),
                parked_tick,
                seq,
                capture,
                sh,
                input: input_shared,
                raw_keys: spawn_flags.contains(SpawnFlags::RAW_KEYS),
            },
        );
        self.stats.m.leases.store(self.leases.len() as u64, Relaxed);
        if !sent {
            self.end_lease(
                wire,
                RestoreMode::Centre,
                None,
                "viewer left during teleport",
            );
            bail!("viewer disconnected during the teleport; window restored");
        }
        info!(
            lease_id = %lease_id,
            hwnd,
            pid = info.pid,
            park = ?used,
            capture_setup_ms = format_args!("{capture_setup_ms:.1}"),
            first_frame_ms = format_args!("{first_frame_ms:.1}"),
            park_ms = format_args!("{park_ms:.1}"),
            peer = %peer_name,
            via,
            profile = ?cls.profile,
            input_rule = cls.why,
            view_only = ?cls.view_only,
            classify_us = cls.classify_us,
            y_ratio = format_args!("{y_ratio:.3}"),
            video = video.map_or("off", |v| v.backend()),
            "lease started (window parked)"
        );
        if (self.simulate_hang || self.simulate_panic) && !self.sim_armed {
            self.sim_armed = true;
            // Fires right after the reply reached the client (or after 1 s at the latest).
            self.sim_due = Some(Instant::now() + Duration::from_secs(1));
        }
        Ok(json!({
            "ok": true,
            "lease_id": lease_id,
            "hwnd": hwnd,
            "pid": info.pid,
            "park": format!("{used:?}"),
            "requested_park": format!("{want:?}"),
            "capture_setup_ms": capture_setup_ms,
            "first_frame_ms": first_frame_ms,
            "park_ms": park_ms,
            "agent_pid": std::process::id(),
            "peer": peer_name,
            "y_ratio": y_ratio,
            "exe": info.exe_name,
            "via": via,
            "input_profile": format!("{:?}", cls.profile),
            "view_only": cls.view_only.map(|r| format!("{r:?}")),
            "video": video.map(|v| v.backend()),
        }))
    }

    /// Parks with `want`, verifies, and falls back (`AlphaGhost` → `EdgeSliver`). A failed
    /// attempt is undone with an original-placement restore (which also deletes the entry).
    fn park_verified(&self, entry: &mut LeaseEntry, want: ParkStrategy) -> Result<ParkStrategy> {
        let hwnd = entry.win().map(|w| w.hwnd).context("not a Windows entry")?;
        let chain: &[ParkStrategy] = match want {
            ParkStrategy::AlphaGhost => &[ParkStrategy::AlphaGhost, ParkStrategy::EdgeSliver],
            ParkStrategy::EdgeSliver => &[ParkStrategy::EdgeSliver],
            ParkStrategy::Offscreen => &[ParkStrategy::Offscreen],
        };
        let mut last = String::new();
        for (i, &s) in chain.iter().enumerate() {
            if i > 0 {
                entry.park = s;
                self.journal.write(entry).context("journal write")?;
            }
            let r = park::park(hwnd, s, KVM_EDGE);
            if r.is_ok() && park::verify_parked(hwnd, s) {
                if i > 0 {
                    warn!(wanted = ?want, used = ?s, "park strategy fell back");
                }
                return Ok(s);
            }
            last = match r {
                Err(e) => format!("park {s:?} failed: {e}"),
                Ok(_) => format!("park {s:?} did not verify"),
            };
            warn!(lease_id = %entry.lease_id, "{last}; undoing");
            let items = recovery::restore_entries(
                &self.journal,
                vec![(entry.clone(), RestoreMode::Original)],
                RESTORE_TIMEOUT,
                &mut wd_tick,
            );
            if !items.iter().all(recovery::Item::settled) {
                bail!("{last}; the undo did not verify (entry kept for the next sweep)");
            }
        }
        bail!("{last}; window restored")
    }

    /// Ends a lease: tells its connection (optionally with the reason) and retires it, restores
    /// the window if its journal entry still exists, stops the capture.
    fn end_lease(
        &mut self,
        wire: u64,
        mode: RestoreMode,
        notify: Option<EndReason>,
        why: &str,
    ) -> Option<recovery::Item> {
        let lease = self.leases.remove(&wire)?;
        {
            let mut p = lock(&self.peers);
            if let Some(s) = p.get_mut(&lease.peer_id) {
                // Always the lease's own connection (M5 only did when the slot still pointed at
                // this lease, which a reused slot would have skipped).
                if let Some(reason) = notify {
                    let _ = s.tx.send(PeerCmd::End {
                        lease: wire,
                        reason,
                    });
                }
                if s.lease == Some(wire) {
                    s.lease = None;
                }
                if !s.caps.contains(Capabilities::MUX_LEASES) {
                    // One lease per connection: the viewer closes it after the lease; never reused.
                    s.retired = true;
                    s.wake_pool();
                }
            }
        }
        self.stats.remove_lease(wire);
        // A wheel hit-test burst must be over before the restore looks at the window.
        lease.input.closing.store(true, SeqCst);
        let _ = park::ghost_hit_test_end(lease.hwnd);
        info!(lease_id = %lease.id, hwnd = lease.hwnd, %why, ?mode, "ending lease");
        let item = self.journal.read(&lease.id).and_then(|e| {
            recovery::restore_entries(
                &self.journal,
                vec![(e, mode)],
                RESTORE_TIMEOUT,
                &mut wd_tick,
            )
            .pop()
        });
        drop(lease.capture);
        self.stats.m.leases.store(self.leases.len() as u64, Relaxed);
        if self.leases.is_empty() && std::env::var_os("WB_GPU_WARMUP").is_none_or(|v| v != "1") {
            wb_win32::release_shared_gpu();
        }
        item
    }

    fn user_return(&mut self, lease: Option<String>, all: bool) -> Value {
        let want = lease.unwrap_or_default().to_ascii_lowercase();
        let targets: Vec<u64> = if all {
            self.leases.keys().copied().collect()
        } else {
            self.leases
                .iter()
                .filter(|(_, l)| l.id == want)
                .map(|(k, _)| *k)
                .collect()
        };
        if targets.is_empty() && !all {
            if crate::win_viewer::return_lease(&want) {
                return json!({"ok": true, "inbound_returned": 1, "lease_id": want});
            }
            return json!({"ok": false, "error": "no such lease"});
        }
        let mut results = Vec::new();
        let mut ok = true;
        for id in targets {
            if let Some(item) = self.end_lease(
                id,
                RestoreMode::Original,
                Some(EndReason::UserReturn),
                "user return",
            ) {
                ok &= item.settled();
                results.push(item.json());
            }
        }
        let inbound_returned = if all {
            crate::win_viewer::return_all(EndReason::UserReturn)
        } else {
            0
        };
        json!({"ok": ok, "results": results, "inbound_returned": inbound_returned})
    }

    fn status(&self) -> Value {
        // One entry per connection (M7: a peer has one per lease plus one idle).
        let peers: Vec<Value> = lock(&self.peers)
            .iter()
            .map(|(id, s)| {
                json!({"peer_id": id, "name": s.name, "label": s.label,
                                  "viewer": s.caps.contains(Capabilities::VIEWER),
                                  "lease": s.lease.map(|l| format!("{l:016x}")),
                                  "retired": s.retired, "pooled": s.pool.is_some()})
            })
            .collect();
        let mut by_peer: BTreeMap<String, u64> = BTreeMap::new();
        for l in self.leases.values() {
            *by_peer.entry(l.peer_name.clone()).or_default() += 1;
        }
        let mut sorted: Vec<&Lease> = self.leases.values().collect();
        sorted.sort_by_key(|l| l.seq);
        let leases: Vec<Value> = sorted
            .iter()
            .map(|l| {
                json!({"lease_id": l.id, "hwnd": l.hwnd, "pid": l.pid, "park": format!("{:?}", l.park),
                       "peer_id": l.peer_id, "peer": l.peer_name, "title": l.title, "via": l.via,
                       "seq": l.seq, "raw_keys": l.raw_keys, "input": l.input.json(), "stats": l.sh.lease.json()})
            })
            .collect();
        json!({
            "ok": true,
            "agent_pid": std::process::id(),
            "listen": self.listen.to_string(),
            "watchdog": WATCHDOG.get().map(|w| w.name().to_owned()),
            "peers": peers,
            "leases": leases,
            "dials": lock(&self.dials).clone(),
            "teleport_allow": self.allow,
            "layout": {"left": self.layout.left, "right": self.layout.right},
            "desk": crate::desk::status_json(),
            "hotkeys": self.hotkeys,
            "kvm": crate::kvm_win::status(),
            "audio": crate::audio_bridge::status_json(),
            "foreground_hook": self.foreground_hook,
            "last_hotkey": self.last_hotkey,
            "last_foreground": self.last_foreground,
            "peer_teleport_enabled": !self.no_peer_teleport,
            "peer_teleport_requests": self.peer_tp_requests,
            "peer_teleport_refused": self.peer_tp_refused,
            "last_peer_teleport": self.last_peer_teleport,
            "max_leases": self.max_leases,
            "max_leases_refused": self.max_leases_refused,
            "already_teleported": self.already_teleported,
            "leases_per_peer": by_peer,
            "inbound_sessions": crate::win_viewer::sessions_json(),
        })
    }

    /// Restores everything, sets the clean-exit flag and exits once the reply is out.
    fn shutdown(&mut self) -> Value {
        info!("shutdown requested");
        let _ = crate::win_viewer::return_all(EndReason::Shutdown);
        let ids: Vec<u64> = self.leases.keys().copied().collect();
        for id in ids {
            self.end_lease(
                id,
                RestoreMode::Centre,
                Some(EndReason::Shutdown),
                "agent shutdown",
            );
        }
        let s = sync_recover("agent shutdown");
        set_clean_exit();
        self.exit_due = Some(Instant::now() + Duration::from_secs(1));
        json!({"ok": s.failed() == 0, "recovered": s.json()})
    }

    /// After `WM_DISPLAYCHANGE`/`WM_DPICHANGED`: re-park windows the change moved, recover the
    /// ones that cannot be re-parked.
    fn revalidate(&mut self) {
        crate::kvm_win::on_display_change();
        let ids: Vec<u64> = self.leases.keys().copied().collect();
        for id in ids {
            let Some(l) = self.leases.get(&id) else {
                continue;
            };
            let (hwnd, s) = (l.hwnd, l.park);
            let ok = if park::needs_repark(hwnd, s, KVM_EDGE) {
                info!(lease_id = %l.id, park = ?s, "display change moved the parked window: re-parking");
                exclusive(Duration::from_secs(5), || {
                    park::park(hwnd, s, KVM_EDGE).is_ok() && park::verify_parked(hwnd, s)
                })
            } else {
                park::verify_parked(hwnd, s)
            };
            if !ok {
                warn!(lease_id = %l.id, "parked window stranded by the display change: recovering");
                self.end_lease(
                    id,
                    RestoreMode::Centre,
                    Some(EndReason::Error(ERR_DISPLAY_CHANGE)),
                    "display change",
                );
            }
        }
    }

    fn simulate(&mut self) {
        self.sim_due = None;
        if self.simulate_panic {
            error!("simulate-panic: panicking after the first lease was parked");
            panic!("simulate-panic: deliberate panic after the first lease was parked");
        }
        if self.simulate_hang {
            warn!(
                "simulate-hang: control loop blocked after the first lease was parked; watchdog ticks stop"
            );
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
    }

    fn run_loop(&mut self, rx: mpsc::Receiver<Cmd>) -> ! {
        let mut msg = MSG::default();
        loop {
            wd_tick();
            let wait_ms =
                if !self.leases.is_empty() || self.sim_due.is_some() || self.exit_due.is_some() {
                    TICK.as_millis() as u32
                } else {
                    1000
                };
            // SAFETY: plain wait on this thread's queue (no handles), at most one tick period.
            unsafe {
                let _ =
                    MsgWaitForMultipleObjectsEx(None, wait_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
            // SAFETY: standard message pump for this thread's windows (hidden window, WGC).
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        continue;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            while let Ok(cmd) = rx.try_recv() {
                self.handle(cmd);
                wd_tick();
            }
            let now = Instant::now();
            if self.sim_due.is_some_and(|d| now >= d) {
                self.simulate();
            }
            if self.exit_due.is_some_and(|d| now >= d) {
                info!("agent exiting cleanly");
                crate::kvm_win::shutdown();
                terminate_self(0);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// M5: per-lease input (classification result, injector worker, closed loop, geometry)
// ---------------------------------------------------------------------------------------------

/// Input handling of one lease. Everything that can block (the injector, a hung target) runs on
/// a worker thread per lease; the control loop and the peer task only enqueue.
mod lease_input {
    use crate::pipeline::{Shared, lock};
    use crate::stats::AppStats;
    use serde_json::{Value, json};
    use std::collections::VecDeque;
    use std::sync::atomic::Ordering::Relaxed;
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use tracing::{info, warn};
    use wb_core::input_router::{
        self as router, InputProfile, Kind, MAX_EVENTS_PER_SEC, ProfileCache, RateLimiter, Route,
        RouterState, Verdict,
    };
    use wb_core::journal::ParkStrategy;
    use wb_core::resize::ResizeSlot;
    use wb_proto::frame::Rect;
    use wb_proto::{Control, InjectOutcome, InputEvent, ViewOnlyReason, Why};
    use wb_win32::CapturedFrame;
    use wb_win32::hooks;
    use wb_win32::input::{self as win, EffectSnapshot, Injector};

    /// Closed-loop watch window after a click (`02 §5`).
    pub const WATCH: Duration = Duration::from_millis(80);
    /// Dirty tiles within this many px of the click count as an effect.
    pub const NEAR_PX: i64 = 48;
    const GEOM_POLL: Duration = Duration::from_millis(250);
    const QUEUE: usize = 256;

    // Process-wide totals (types and counts only, never contents).
    static EVENTS: AtomicU64 = AtomicU64::new(0);
    static REJECTED: AtomicU64 = AtomicU64::new(0);
    static ESCALATIONS: AtomicU64 = AtomicU64::new(0);
    static RESIZE_REQUESTS: AtomicU64 = AtomicU64::new(0);
    static RESIZE_APPLIED: AtomicU64 = AtomicU64::new(0);
    static RESIZE_REFUSED: AtomicU64 = AtomicU64::new(0);
    static LAST_RESIZE_REFUSAL: Mutex<String> = Mutex::new(String::new());

    /// Learned profiles, loaded once by `run`.
    pub static PROFILES: OnceLock<Mutex<ProfileCache>> = OnceLock::new();

    pub fn load_profiles() {
        let _ = PROFILES.set(Mutex::new(ProfileCache::load(router::default_cache_path())));
    }

    /// Cached profile for (exe path, class) and whether it has succeeded before.
    pub fn cached_profile(exe_path: &str, class: &str) -> Option<(InputProfile, bool)> {
        let c = lock(PROFILES.get()?);
        c.get(exe_path, class)
            .map(|e| (e.input_profile, e.successes > 0))
    }

    fn record_profile(exe: &str, class: &str, p: InputProfile, park: ParkStrategy, ok: bool) {
        if let Some(c) = PROFILES.get() {
            lock(c).record(exe, class, p, Some(park), ok);
        }
    }

    pub fn flush_profiles() {
        if let Some(c) = PROFILES.get()
            && let Err(e) = lock(c).save()
        {
            warn!("app_profiles.json not saved: {e}");
        }
    }

    /// Frame tap in the capture callback: frame times (animation detection) and, while armed,
    /// the WGC dirty hints (the dirty-tile signal near a click).
    #[derive(Default)]
    pub struct DirtyTap {
        armed: AtomicBool,
        inner: Mutex<TapInner>,
    }

    type HintLog = Vec<(Instant, Option<Vec<Rect>>)>;

    #[derive(Default)]
    struct TapInner {
        recent: VecDeque<Instant>,
        log: HintLog,
    }

    /// Is `(x, y)` within `r_px` of any rect? (`None` hint = whole frame read: counts.)
    pub fn near(hint: &Option<Vec<Rect>>, x: i64, y: i64, r_px: i64) -> bool {
        match hint {
            None => true,
            Some(rs) => rs.iter().any(|r| {
                x >= i64::from(r.x) - r_px
                    && x <= i64::from(r.x + r.w) + r_px
                    && y >= i64::from(r.y) - r_px
                    && y <= i64::from(r.y + r.h) + r_px
            }),
        }
    }

    impl DirtyTap {
        pub fn on_frame(&self, f: &CapturedFrame<'_>) {
            let now = Instant::now();
            let mut g = lock(&self.inner);
            g.recent.push_back(now);
            while g
                .recent
                .front()
                .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(1))
            {
                g.recent.pop_front();
            }
            if self.armed.load(Relaxed) {
                if g.log.len() >= 256 {
                    g.log.remove(0);
                }
                g.log.push((now, f.hint.clone()));
            }
        }

        /// Continuously animating: >= 10 frames in the last 500 ms (dirty tiles are no signal).
        pub fn animating(&self) -> bool {
            let now = Instant::now();
            lock(&self.inner)
                .recent
                .iter()
                .filter(|t| now.duration_since(**t) <= Duration::from_millis(500))
                .count()
                >= 10
        }

        pub fn arm(&self) {
            lock(&self.inner).log.clear();
            self.armed.store(true, Relaxed);
        }

        pub fn disarm(&self) {
            self.armed.store(false, Relaxed);
        }

        pub fn effect_near(&self, since: Instant, x: i64, y: i64) -> bool {
            lock(&self.inner)
                .log
                .iter()
                .any(|(t, h)| *t >= since && near(h, x, y, NEAR_PX))
        }
    }

    /// Counters and the profile in force, readable by `status`.
    pub struct InputShared {
        pub view_only: Option<ViewOnlyReason>,
        pub events: AtomicU64,
        pub rejected: AtomicU64,
        pub escalations: AtomicU64,
        pub profile: Mutex<InputProfile>,
        pub leaf: Mutex<String>,
        /// Milliseconds (since [`BASE`]) of the last injected non-move event, 0 = never. A focus
        /// change right after one is a side effect of our own input (`on_foreground`).
        pub last_inject_ms: AtomicU64,
        /// Foreground steals caused by injected input that were handed back (`on_foreground`).
        pub fg_returned: AtomicU64,
        /// The foreground window right before the last injected non-move event (not the parked
        /// window), 0 = none: where the foreground goes back to after an injection-caused steal.
        pub prev_fg: AtomicU64,
        /// The parked window took the foreground because of injected input; the worker hands it
        /// back once the input pauses (`Worker::return_foreground_if_idle`).
        pub stolen: AtomicBool,
        /// Wheel hit-test bursts started on this lease (AlphaGhost + Chromium family only).
        pub wheel_hit_test_bursts: AtomicU64,
        /// Set by `end_lease` before the restore: no new burst may start.
        pub closing: AtomicBool,
        /// `ResizeRequest`s received for this lease / applied / refused (a request superseded by a
        /// newer one before it was applied counts only as a request).
        pub resize_requests: AtomicU64,
        pub resize_applied: AtomicU64,
        pub resize_refused: AtomicU64,
        pub last_resize_refusal: Mutex<String>,
        /// Newest pending resize (latest wins, applied at most every 30 ms by the worker).
        resize_slot: Mutex<ResizeSlot>,
    }

    static BASE: OnceLock<Instant> = OnceLock::new();

    fn base_ms() -> u64 {
        // +1 so that "never" (0) is distinguishable.
        BASE.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
    }

    impl InputShared {
        pub fn new(profile: InputProfile, view_only: Option<ViewOnlyReason>) -> Arc<Self> {
            Arc::new(InputShared {
                view_only,
                events: AtomicU64::new(0),
                rejected: AtomicU64::new(0),
                escalations: AtomicU64::new(0),
                profile: Mutex::new(profile),
                leaf: Mutex::new(String::new()),
                last_inject_ms: AtomicU64::new(0),
                fg_returned: AtomicU64::new(0),
                prev_fg: AtomicU64::new(0),
                stolen: AtomicBool::new(false),
                wheel_hit_test_bursts: AtomicU64::new(0),
                closing: AtomicBool::new(false),
                resize_requests: AtomicU64::new(0),
                resize_applied: AtomicU64::new(0),
                resize_refused: AtomicU64::new(0),
                last_resize_refusal: Mutex::new(String::new()),
                resize_slot: Mutex::new(ResizeSlot::new()),
            })
        }

        /// A `ResizeRequest` from the owning peer: only records it (never blocks); the lease's
        /// worker applies the newest one.
        pub fn request_resize(&self, w: u32, h: u32) {
            self.resize_requests.fetch_add(1, Relaxed);
            RESIZE_REQUESTS.fetch_add(1, Relaxed);
            lock(&self.resize_slot).push(w, h);
        }

        fn resize_pending(&self) -> bool {
            lock(&self.resize_slot).has_pending()
        }

        fn refuse_resize(&self, why: &str) {
            self.resize_refused.fetch_add(1, Relaxed);
            RESIZE_REFUSED.fetch_add(1, Relaxed);
            *lock(&self.last_resize_refusal) = why.to_string();
            *lock(&LAST_RESIZE_REFUSAL) = why.to_string();
            info!(refused = why, "resize refused");
        }

        /// Applies the pending resize if one is due (`now_ms` any monotonic clock). Returns
        /// whether the window was resized. Counts and sizes only are logged, never titles.
        pub fn apply_pending_resize(&self, now_ms: u64, hwnd: u64, park: ParkStrategy) -> bool {
            let Some((w, h)) = lock(&self.resize_slot).take_due(now_ms) else {
                return false;
            };
            if let Some(r) = self.view_only {
                self.refuse_resize(&format!("view-only lease ({r:?})"));
                return false;
            }
            if self.closing.load(Relaxed) {
                self.refuse_resize("lease is ending");
                return false;
            }
            // A foreground event caused by un-maximising is a side effect, not a user return
            // (`Agent::on_foreground` keeps the lease for 1.5 s after an own injection).
            let was_zoomed = win::is_zoomed(hwnd);
            if was_zoomed {
                self.touch();
            }
            match wb_win32::park::resize_parked(hwnd, park, super::KVM_EDGE, w, h) {
                Ok(o) => {
                    if was_zoomed {
                        self.touch();
                    }
                    self.resize_applied.fetch_add(1, Relaxed);
                    RESIZE_APPLIED.fetch_add(1, Relaxed);
                    info!(
                        from = format_args!("{}x{}", o.old.0, o.old.1),
                        to = format_args!("{}x{}", o.new.0, o.new.1),
                        asked = format_args!("{w}x{h}"),
                        clamped = format_args!("{}x{}", o.target.0, o.target.1),
                        unmaximised = o.unmaximised,
                        ms = o.elapsed.as_millis() as u64,
                        "resize applied"
                    );
                    true
                }
                Err(e) => {
                    self.refuse_resize(&e.to_string());
                    false
                }
            }
        }

        /// Note that an input event is about to be injected.
        pub fn touch(&self) {
            self.last_inject_ms.store(base_ms(), Relaxed);
        }

        /// Was an event injected within `d`?
        pub fn injected_within(&self, d: Duration) -> bool {
            let t = self.last_inject_ms.load(Relaxed);
            t != 0 && base_ms().saturating_sub(t) <= d.as_millis() as u64
        }

        pub fn json(&self) -> Value {
            let p = *lock(&self.profile);
            json!({
                "input_events": self.events.load(Relaxed),
                "input_rejected": self.rejected.load(Relaxed),
                "escalations": self.escalations.load(Relaxed),
                "fg_returned": self.fg_returned.load(Relaxed),
                "wheel_hit_test_bursts": self.wheel_hit_test_bursts.load(Relaxed),
                "resize_requests": self.resize_requests.load(Relaxed),
                "resize_applied": self.resize_applied.load(Relaxed),
                "resize_refused": self.resize_refused.load(Relaxed),
                "last_resize_refusal": lock(&self.last_resize_refusal).clone(),
                "view_only": self.view_only.map(|r| format!("{r:?}")),
                "profile": {"mouse": format!("{:?}", p.mouse), "wheel": format!("{:?}", p.wheel),
                            "key": format!("{:?}", p.key), "text": format!("{:?}", p.text),
                            "modifier": format!("{:?}", p.modifier)},
                "leaf": lock(&self.leaf).clone(),
            })
        }
    }

    /// Everything the worker needs, prepared by the control loop at teleport.
    pub struct InputPlan {
        pub hwnd: u64,
        pub profile: InputProfile,
        pub accepted_before: bool,
        pub exe_path: String,
        pub class: String,
        pub park: ParkStrategy,
        pub tap: Arc<DirtyTap>,
        pub shared: Arc<InputShared>,
    }

    struct Job {
        seq: u32,
        ev: InputEvent,
    }

    type Ctl = tokio::sync::mpsc::UnboundedSender<Control>;

    /// Handle held by the peer task; dropping it ends the worker.
    pub struct LeaseInput {
        tx: SyncSender<Job>,
        lease: u64,
        ctl: Ctl,
        shared: Arc<InputShared>,
    }

    impl LeaseInput {
        pub fn submit(&self, seq: u32, ev: InputEvent) {
            match self.tx.try_send(Job { seq, ev }) {
                Ok(()) => {}
                Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                    // A hung target must not hang anything else: shed load.
                    self.shared.rejected.fetch_add(1, Relaxed);
                    REJECTED.fetch_add(1, Relaxed);
                    let _ = self.ctl.send(Control::InputFeedback {
                        lease_id: self.lease,
                        seq,
                        outcome: InjectOutcome::Rejected(Why::RateLimited),
                    });
                }
            }
        }
    }

    impl LeaseInput {
        /// `Control::ResizeRequest` from the lease's owner (latest wins).
        pub fn request_resize(&self, w: u32, h: u32) {
            self.shared.request_resize(w, h);
        }
    }

    /// `ResizeRequest` for a lease this peer does not own: ignored, counted as refused.
    pub fn reject_resize_no_lease(stats: &AppStats) {
        RESIZE_REQUESTS.fetch_add(1, Relaxed);
        RESIZE_REFUSED.fetch_add(1, Relaxed);
        *lock(&LAST_RESIZE_REFUSAL) = "no such lease for this peer".into();
        stats.set_extra("resize_requests", RESIZE_REQUESTS.load(Relaxed).into());
        stats.set_extra("resize_refused", RESIZE_REFUSED.load(Relaxed).into());
        tracing::debug!("ResizeRequest for a lease this peer does not own: ignored");
    }

    /// Input for a lease this peer does not own.
    pub fn reject_no_lease(ctl: &Ctl, lease_id: u64, seq: u32) {
        REJECTED.fetch_add(1, Relaxed);
        let _ = ctl.send(Control::InputFeedback {
            lease_id,
            seq,
            outcome: InjectOutcome::Rejected(Why::NoLease),
        });
    }

    pub fn spawn(plan: InputPlan, lease: u64, sh: Arc<Shared>, ctl: Ctl) -> LeaseInput {
        let (tx, rx) = mpsc::sync_channel::<Job>(QUEUE);
        let shared = plan.shared.clone();
        let ctl2 = ctl.clone();
        let spawned = std::thread::Builder::new()
            .name("wb-input".into())
            .spawn(move || Worker::new(plan, lease, sh, ctl2).run(&rx));
        if let Err(e) = spawned {
            warn!("input worker thread: {e}");
        }
        LeaseInput {
            tx,
            lease,
            ctl,
            shared,
        }
    }

    struct ClickStart {
        t: Instant,
        snap: EffectSnapshot,
        animating: bool,
    }

    struct Pending {
        seq: u32,
        click: ClickStart,
        x: u32,
        y: u32,
        deadline: Instant,
    }

    struct Worker {
        plan: InputPlan,
        lease: u64,
        sh: Arc<Shared>,
        ctl: Ctl,
        inj: Injector,
        state: RouterState,
        limiter: RateLimiter,
        t0: Instant,
        click: Option<ClickStart>,
        pending: Option<Pending>,
        sent_geom: Option<[u32; 6]>,
        last_geom: Option<Instant>,
        last_reject_fb: Option<Instant>,
        last_flush: Instant,
        last_publish: Instant,
        /// A wheel hit-test burst is active (`ghost_hit_test_begin` called, `_end` not yet).
        burst: Option<Burst>,
    }

    struct Burst {
        last_wheel: Instant,
        wheels: u32,
    }

    /// No wheel for this long ends a hit-test burst.
    const BURST_IDLE: Duration = Duration::from_millis(150);

    impl Worker {
        fn new(plan: InputPlan, lease: u64, sh: Arc<Shared>, ctl: Ctl) -> Worker {
            Worker {
                inj: Injector::new(plan.hwnd, plan.profile),
                state: RouterState::new(plan.profile, plan.accepted_before),
                limiter: RateLimiter::new(MAX_EVENTS_PER_SEC),
                t0: Instant::now(),
                click: None,
                pending: None,
                sent_geom: None,
                last_geom: None,
                last_reject_fb: None,
                last_flush: Instant::now(),
                last_publish: Instant::now(),
                burst: None,
                plan,
                lease,
                sh,
                ctl,
            }
        }

        fn ms(&self) -> u64 {
            self.t0.elapsed().as_millis() as u64
        }

        fn feedback(&self, seq: u32, outcome: InjectOutcome) {
            let _ = self.ctl.send(Control::InputFeedback {
                lease_id: self.lease,
                seq,
                outcome,
            });
        }

        fn run(mut self, rx: &mpsc::Receiver<Job>) {
            loop {
                let wait = if self.plan.shared.resize_pending() {
                    Duration::from_millis(5)
                } else if self.pending.is_some() || self.burst.is_some() {
                    Duration::from_millis(4)
                } else {
                    Duration::from_millis(50)
                };
                match rx.recv_timeout(wait) {
                    Ok(job) => self.handle(job),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                self.apply_resize();
                self.poll_pending();
                self.return_foreground_if_idle();
                self.end_burst_if_idle(false);
                if self.last_geom.is_none_or(|t| t.elapsed() >= GEOM_POLL) {
                    self.poll_geometry();
                }
                if self.last_flush.elapsed() >= Duration::from_secs(5) {
                    self.last_flush = Instant::now();
                    flush_profiles();
                }
                if self.last_publish.elapsed() >= Duration::from_millis(500) {
                    self.last_publish = Instant::now();
                    self.publish();
                }
            }
            self.end_burst_if_idle(true);
            self.plan.tap.disarm();
            flush_profiles();
            remove_lease_stats(&self.sh.stats, self.lease);
            info!(
                lease = format_args!("{:016x}", self.lease),
                events = self.plan.shared.events.load(Relaxed),
                rejected = self.plan.shared.rejected.load(Relaxed),
                escalations = self.plan.shared.escalations.load(Relaxed),
                "input worker ended"
            );
        }

        /// Chromium/Electron handle `WM_MOUSEWHEEL` only if `WindowFromPoint(lParam)` is their own
        /// window; an AlphaGhost is `WS_EX_TRANSPARENT` (skipped) and at the bottom (covered). So
        /// for AlphaGhost + `Chrome_WidgetWin_*` leases a wheel burst makes the ghost hit-testable
        /// and topmost (no activation) until 150 ms after the last wheel (`end_burst_if_idle`).
        fn wheel_burst(&mut self, x: u32, y: u32) {
            // `WB_TEST_WHEEL_BURST_ANY` (test hook): any class, so a testpattern fixture can exercise the
            // burst (crash-safety test).
            let any = std::env::var_os("WB_TEST_WHEEL_BURST_ANY").is_some();
            if self.plan.park != ParkStrategy::AlphaGhost
                || !(any || self.plan.class.starts_with("Chrome_WidgetWin_"))
                || self.plan.shared.closing.load(Relaxed)
            {
                return;
            }
            if let Some(b) = self.burst.as_mut() {
                b.last_wheel = Instant::now();
                b.wheels += 1;
                return;
            }
            // Off-screen wheel point (window partly off the virtual screen): nothing to hit-test.
            let Some((sx, sy)) = self.inj.wheel_screen_point(x, y) else {
                return;
            };
            if !wb_win32::park::point_on_virtual_screen(sx, sy) {
                return;
            }
            match wb_win32::park::ghost_hit_test_begin(self.plan.hwnd) {
                Ok(()) => {
                    self.plan.shared.wheel_hit_test_bursts.fetch_add(1, Relaxed);
                    info!(
                        lease = format_args!("{:016x}", self.lease),
                        bursts = self.plan.shared.wheel_hit_test_bursts.load(Relaxed),
                        "wheel hit-test burst started"
                    );
                    self.burst = Some(Burst {
                        last_wheel: Instant::now(),
                        wheels: 1,
                    });
                }
                Err(e) => warn!("wheel hit-test burst not started: {e}"),
            }
        }

        fn end_burst_if_idle(&mut self, force: bool) {
            let Some(b) = self.burst.as_ref() else { return };
            if !force && b.last_wheel.elapsed() < BURST_IDLE {
                return;
            }
            let wheels = b.wheels;
            self.burst = None;
            if let Err(e) = wb_win32::park::ghost_hit_test_end(self.plan.hwnd) {
                warn!("wheel hit-test burst end: {e}");
            }
            info!(
                lease = format_args!("{:016x}", self.lease),
                wheels, "wheel hit-test burst ended"
            );
        }

        /// After an injection-caused foreground steal (`Agent::on_foreground`): once the input has
        /// paused for 700 ms, give the foreground back to the window that had it (or, failing that,
        /// the topmost normal window) so the invisible window does not keep this PC's keyboard.
        fn return_foreground_if_idle(&self) {
            let sh = &self.plan.shared;
            if !sh.stolen.load(Relaxed) || sh.injected_within(Duration::from_millis(700)) {
                return;
            }
            sh.stolen.store(false, Relaxed);
            if hooks::foreground_window() != Some(self.plan.hwnd) {
                return;
            }
            let prev = sh.prev_fg.load(Relaxed);
            let restored = prev != 0 && hooks::set_foreground(prev);
            let next = if restored {
                Some(prev)
            } else {
                hooks::activate_next_window(&[self.plan.hwnd])
            };
            sh.fg_returned.fetch_add(1, Relaxed);
            info!(
                lease = format_args!("{:016x}", self.lease),
                restored,
                ?next,
                "foreground handed back after injected input"
            );
        }

        fn publish(&self) {
            *lock(&self.plan.shared.profile) = self.state.profile;
            *lock(&self.plan.shared.leaf) = self.inj.leaf_class().to_string();
            publish_lease_stats(&self.sh.stats, self.lease, self.plan.shared.json());
        }

        fn reject(&mut self, seq: u32, ev: &InputEvent, why: Why) {
            self.plan.shared.rejected.fetch_add(1, Relaxed);
            REJECTED.fetch_add(1, Relaxed);
            let due = self
                .last_reject_fb
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(100));
            if matches!(ev, InputEvent::PointerButton { .. }) || due {
                self.last_reject_fb = Some(Instant::now());
                self.feedback(seq, InjectOutcome::Rejected(why));
            }
        }

        fn handle(&mut self, job: Job) {
            let Job { seq, ev } = job;
            self.plan.shared.events.fetch_add(1, Relaxed);
            EVENTS.fetch_add(1, Relaxed);
            let (cw, ch) = self.sh.size();
            let xy = match &ev {
                InputEvent::PointerMove { x, y, .. }
                | InputEvent::PointerButton { x, y, .. }
                | InputEvent::Wheel { x, y, .. } => Some((*x, *y)),
                _ => None,
            };
            if xy.is_some_and(|(x, y)| !router::in_capture(x, y, cw, ch)) {
                return self.reject(seq, &ev, Why::OutOfBounds);
            }
            if !self.limiter.allow(self.ms(), 1) {
                return self.reject(seq, &ev, Why::RateLimited);
            }
            if self.plan.shared.view_only.is_some() {
                return self.reject(seq, &ev, Why::ViewOnly);
            }
            let is_down = matches!(ev, InputEvent::PointerButton { pressed: true, .. });
            if is_down {
                // Pending verdict of the previous click: close it with what is known so far.
                if let Some(p) = self.pending.take() {
                    self.conclude(p, false);
                }
                self.click = Some(ClickStart {
                    t: Instant::now(),
                    snap: self.inj.snapshot(),
                    animating: self.plan.tap.animating(),
                });
                self.plan.tap.arm();
            }
            if !matches!(
                ev,
                InputEvent::PointerMove { .. } | InputEvent::PointerLeave
            ) {
                if let Some(f) = hooks::foreground_window()
                    && f != self.plan.hwnd
                {
                    self.plan.shared.prev_fg.store(f, Relaxed);
                }
                self.plan.shared.touch();
            }
            if let InputEvent::Wheel { x, y, .. } = &ev {
                self.wheel_burst(*x, *y);
            }
            match self.inj.inject(&ev) {
                InjectOutcome::Rejected(w) => {
                    if is_down {
                        self.click = None;
                        self.plan.tap.disarm();
                    }
                    self.reject(seq, &ev, w);
                }
                _ => {
                    if let InputEvent::PointerButton {
                        x,
                        y,
                        pressed: false,
                        ..
                    } = ev
                        && let Some(c) = self.click.take()
                    {
                        self.pending = Some(Pending {
                            seq,
                            click: c,
                            x,
                            y,
                            deadline: Instant::now() + WATCH,
                        });
                    }
                }
            }
        }

        fn poll_pending(&mut self) {
            let Some(p) = &self.pending else { return };
            let effect = self
                .plan
                .tap
                .effect_near(p.click.t, i64::from(p.x), i64::from(p.y))
                || self.inj.effect_since(&p.click.snap);
            if (effect || Instant::now() >= p.deadline)
                && let Some(p) = self.pending.take()
            {
                self.conclude(p, effect);
            }
        }

        fn conclude(&mut self, p: Pending, effect: bool) {
            self.plan.tap.disarm();
            let interactive = router::is_interactive_class(self.inj.leaf_class());
            let v = self.state.mouse_loop.on_click(
                self.ms(),
                p.x as i32,
                p.y as i32,
                interactive,
                p.click.animating,
                effect,
            );
            let outcome = match v {
                Verdict::Delivered => {
                    if effect && !p.click.animating {
                        record_profile(
                            &self.plan.exe_path,
                            &self.plan.class,
                            self.state.profile,
                            self.plan.park,
                            true,
                        );
                    }
                    InjectOutcome::Delivered
                }
                Verdict::NoEffect => InjectOutcome::NoEffect,
                Verdict::Escalate => {
                    let route = self.state.escalate(Kind::Mouse);
                    self.inj.set_profile(self.state.profile);
                    self.plan.shared.escalations.fetch_add(1, Relaxed);
                    ESCALATIONS.fetch_add(1, Relaxed);
                    record_profile(
                        &self.plan.exe_path,
                        &self.plan.class,
                        self.state.profile,
                        self.plan.park,
                        false,
                    );
                    flush_profiles();
                    info!(
                        lease = format_args!("{:016x}", self.lease),
                        ?route,
                        "pointer input escalated"
                    );
                    if route == Route::ViewOnly {
                        let _ = self.ctl.send(Control::WindowMeta {
                            lease_id: self.lease,
                            title: None,
                            view_only_reason: Some(ViewOnlyReason::IgnoresInput),
                        });
                    }
                    InjectOutcome::Escalated(route.wire_profile())
                }
            };
            self.feedback(p.seq, outcome);
            self.publish();
        }

        /// Applies the newest pending `ResizeRequest` (paced to one per 30 ms); the capture path
        /// then emits `Frame::Resize` and the geometry poll the new client rect.
        fn apply_resize(&mut self) {
            if self
                .plan
                .shared
                .apply_pending_resize(self.ms(), self.plan.hwnd, self.plan.park)
            {
                self.last_geom = None;
                self.publish();
            }
        }

        /// `WindowGeometry` at lease start and whenever the capture size or the client rect moves.
        fn poll_geometry(&mut self) {
            self.last_geom = Some(Instant::now());
            let (cw, ch) = self.sh.size();
            let Some(g) = win::geometry(self.plan.hwnd) else {
                return;
            };
            if cw == 0 || ch == 0 {
                return;
            }
            let x = g.client_origin.0.max(0) as u32;
            let y = g.client_origin.1.max(0) as u32;
            let w = g.client_size.0.min(cw.saturating_sub(x));
            let h = g.client_size.1.min(ch.saturating_sub(y));
            let key = [x, y, w, h, cw, ch];
            if self.sent_geom != Some(key) {
                self.sent_geom = Some(key);
                let _ = self.ctl.send(Control::WindowGeometry {
                    lease_id: self.lease,
                    client_x: x,
                    client_y: y,
                    client_w: w,
                    client_h: h,
                });
            }
        }
    }

    /// Totals and this lease's entry into the stats snapshot (`input_events`, `input_rejected`,
    /// `escalations`, `input_leases`).
    fn publish_lease_stats(stats: &AppStats, lease: u64, v: Value) {
        stats.set_extra("input_events", EVENTS.load(Relaxed).into());
        stats.set_extra("input_rejected", REJECTED.load(Relaxed).into());
        stats.set_extra("escalations", ESCALATIONS.load(Relaxed).into());
        stats.set_extra("resize_requests", RESIZE_REQUESTS.load(Relaxed).into());
        stats.set_extra("resize_applied", RESIZE_APPLIED.load(Relaxed).into());
        stats.set_extra("resize_refused", RESIZE_REFUSED.load(Relaxed).into());
        stats.set_extra(
            "last_resize_refusal",
            lock(&LAST_RESIZE_REFUSAL).clone().into(),
        );
        let mut ex = stats.extra.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(m) = ex
            .entry("input_leases")
            .or_insert_with(|| json!({}))
            .as_object_mut()
        {
            m.insert(format!("{lease:016x}"), v);
        }
    }

    fn remove_lease_stats(stats: &AppStats, lease: u64) {
        let mut ex = stats.extra.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(m) = ex.get_mut("input_leases").and_then(Value::as_object_mut) {
            m.remove(&format!("{lease:016x}"));
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn shared(view_only: Option<ViewOnlyReason>) -> Arc<InputShared> {
            InputShared::new(InputProfile::single_canvas(), view_only)
        }

        #[test]
        fn resize_requests_are_latest_wins_and_counted() {
            let sh = shared(None);
            sh.request_resize(300, 200);
            sh.request_resize(400, 300);
            sh.request_resize(500, 400);
            assert_eq!(sh.resize_requests.load(Relaxed), 3);
            assert!(sh.resize_pending());
            // hwnd 0 is no window: the (single, newest) pending request is refused with a reason
            assert!(!sh.apply_pending_resize(1000, 0, ParkStrategy::AlphaGhost));
            assert_eq!(sh.resize_refused.load(Relaxed), 1);
            assert_eq!(sh.resize_applied.load(Relaxed), 0);
            assert!(!sh.resize_pending());
            assert_eq!(*lock(&sh.last_resize_refusal), "not a window");
            let j = sh.json();
            assert_eq!(j["resize_requests"], 3);
            assert_eq!(j["resize_refused"], 1);
            assert_eq!(j["last_resize_refusal"], "not a window");
        }

        #[test]
        fn view_only_lease_refuses_resize_without_touching_the_window() {
            let sh = shared(Some(ViewOnlyReason::Elevated));
            sh.request_resize(900, 600);
            assert!(!sh.apply_pending_resize(1000, 0, ParkStrategy::AlphaGhost));
            assert_eq!(sh.resize_refused.load(Relaxed), 1);
            assert!(lock(&sh.last_resize_refusal).starts_with("view-only lease"));
        }

        #[test]
        fn resize_is_paced_to_one_per_30_ms() {
            let sh = shared(None);
            sh.request_resize(300, 200);
            sh.apply_pending_resize(100, 0, ParkStrategy::AlphaGhost);
            sh.request_resize(400, 300);
            // too early: stays pending, nothing counted as refused yet
            assert!(!sh.apply_pending_resize(110, 0, ParkStrategy::AlphaGhost));
            assert!(sh.resize_pending());
            assert_eq!(sh.resize_refused.load(Relaxed), 1);
            sh.apply_pending_resize(130, 0, ParkStrategy::AlphaGhost);
            assert_eq!(sh.resize_refused.load(Relaxed), 2);
        }

        /// Feeds `ResizeRequest`s into the lease's handling (no viewer) against a parked
        /// `wb-testpattern` fixture: `cargo test -p wb-app resize_fixture -- --ignored`.
        #[test]
        #[ignore = "launches a GUI fixture window; run explicitly with --ignored"]
        fn resize_fixture_end_to_end_without_viewer() {
            use wb_win32::park::{self, RestoreMode};
            wb_win32::set_dpi_aware();
            let (vw, vh) = wb_win32::kvm_inject::virtual_desktop_size();
            crate::desk::set_local_display_size(vw, vh);
            let target = std::env::var_os("CARGO_TARGET_DIR")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| {
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target")
                });
            let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
            assert!(
                std::process::Command::new(cargo)
                    .args(["build", "-p", "wb-testkit", "--release"])
                    .status()
                    .unwrap()
                    .success()
            );
            let exe = target.join("release/wb-testpattern.exe");
            let title = format!("wb-agent-resize-{}", std::process::id());
            let child = fixture::launch(&exe, &title);
            let hwnd = child.hwnd;
            let snap = park::snapshot(hwnd).unwrap();
            park::park(hwnd, ParkStrategy::AlphaGhost, wb_proto::Edge::Left).unwrap();
            let sh = shared(None);
            // a drag: many requests, only the newest is applied
            for i in 0..20u32 {
                sh.request_resize(500 + i * 20, 400 + i * 10);
            }
            assert!(sh.apply_pending_resize(1000, hwnd, ParkStrategy::AlphaGhost));
            let want = (500 + 19 * 20, 400 + 19 * 10);
            let got = wb_win32::window_info(hwnd).unwrap().frame_size;
            assert!(
                got.0.abs_diff(want.0) <= 1 && got.1.abs_diff(want.1) <= 1,
                "{got:?} vs {want:?}"
            );
            assert_eq!(sh.resize_requests.load(Relaxed), 20);
            assert_eq!(sh.resize_applied.load(Relaxed), 1);
            assert_eq!(sh.resize_refused.load(Relaxed), 0);
            assert!(park::verify_parked(hwnd, ParkStrategy::AlphaGhost));
            // a view-only lease changes nothing
            let vo = shared(Some(ViewOnlyReason::Elevated));
            vo.request_resize(300, 300);
            assert!(!vo.apply_pending_resize(1000, hwnd, ParkStrategy::AlphaGhost));
            assert_eq!(wb_win32::window_info(hwnd).unwrap().frame_size, got);
            park::restore(&snap, RestoreMode::Original, false).unwrap();
            drop(child);
        }

        #[cfg(windows)]
        mod fixture {
            use std::time::{Duration, Instant};
            use windows::Win32::Foundation::{CloseHandle, HANDLE};
            use windows::Win32::System::Threading::{
                CreateProcessW, PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTUPINFOW,
                TerminateProcess,
            };
            use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE;
            use windows::core::{PCWSTR, PWSTR};

            pub struct Child {
                process: HANDLE,
                pub hwnd: u64,
            }
            impl Drop for Child {
                fn drop(&mut self) {
                    // SAFETY: handle from CreateProcessW, closed once.
                    unsafe {
                        let _ = TerminateProcess(self.process, 0);
                        let _ = CloseHandle(self.process);
                    }
                }
            }

            pub fn launch(exe: &std::path::Path, title: &str) -> Child {
                let mut cmd: Vec<u16> = format!(
                    "\"{}\" --backend gdi --size 1280x720 --pos 300,200 --title {title} --static --exit-after 60",
                    exe.display()
                )
                .encode_utf16()
                .chain([0])
                .collect();
                let si = STARTUPINFOW {
                    cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                    dwFlags: STARTF_USESHOWWINDOW,
                    wShowWindow: SW_SHOWNOACTIVATE.0 as u16,
                    ..Default::default()
                };
                let mut pi = PROCESS_INFORMATION::default();
                // SAFETY: `cmd` is a mutable NUL-terminated buffer; structs are valid locals.
                unsafe {
                    CreateProcessW(
                        PCWSTR::null(),
                        Some(PWSTR(cmd.as_mut_ptr())),
                        None,
                        None,
                        false,
                        Default::default(),
                        None,
                        PCWSTR::null(),
                        &si,
                        &mut pi,
                    )
                    .expect("CreateProcessW");
                    let _ = CloseHandle(pi.hThread);
                }
                let mut c = Child {
                    process: pi.hProcess,
                    hwnd: 0,
                };
                let t = Instant::now();
                while t.elapsed() < Duration::from_secs(20) {
                    if let Some(h) = wb_win32::find_window(Some(pi.dwProcessId), Some(title)) {
                        c.hwnd = h;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                assert_ne!(c.hwnd, 0, "fixture window never appeared");
                std::thread::sleep(Duration::from_millis(400));
                c
            }
        }

        #[test]
        fn near_rule() {
            let r = Some(vec![Rect::new(100, 100, 20, 20)]);
            assert!(near(&r, 110, 110, NEAR_PX));
            assert!(near(&r, 160, 110, NEAR_PX));
            assert!(!near(&r, 200, 110, NEAR_PX));
            assert!(!near(&Some(vec![]), 0, 0, NEAR_PX));
            assert!(near(&None, 5000, 5000, NEAR_PX));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Viewer connections
// ---------------------------------------------------------------------------------------------

static NEXT_PEER: AtomicU64 = AtomicU64::new(1);

async fn accept_loop(
    listener: wb_net::Listener,
    id: Arc<Identity>,
    peers: Peers,
    stats: Arc<AppStats>,
    verify: bool,
) {
    loop {
        match listener.accept_any().await {
            Ok(wb_net::Accepted::Pair(pc)) => match crate::desk::global() {
                Some(d) => {
                    let d = d.clone();
                    tokio::spawn(async move { d.handle_pair_conn(pc).await });
                }
                None => pc.conn.close(wb_net::pair_close::NOT_ACCEPTING.into(), b""),
            },
            Ok(wb_net::Accepted::Session(sess)) => {
                let peer_id = NEXT_PEER.fetch_add(1, Relaxed);
                tokio::spawn(peer_task(
                    sess,
                    id.clone(),
                    peers.clone(),
                    stats.clone(),
                    verify,
                    peer_id,
                    None,
                    None,
                ));
            }
            Err(wb_net::NetError::EndpointClosed) => return,
            Err(e) => warn!("connection rejected: {e}"),
        }
    }
}

fn set_dial(dials: &Dials, label: &str, state: String) {
    lock(dials).insert(label.to_owned(), state);
}

/// One connection of a dial pool.
struct PoolMember {
    peer_id: u64,
    conn: quinn::Connection,
    /// 0 = running, 1 = ended after its handshake, 2 = the handshake failed.
    done: Arc<AtomicU8>,
    /// Seen registered (handshake complete) at least once.
    registered: bool,
}

/// What a dial pool dials, changeable while it runs (desk mode: the address follows discovery;
/// a forgotten computer's pool is stopped).
struct PoolCtl {
    addr: Mutex<DialCandidates>,
    stop: std::sync::atomic::AtomicBool,
    wake: Arc<Notify>,
}

/// Most addresses remembered per pool (primary + fallbacks).
const MAX_DIAL_CANDIDATES: usize = 4;

/// The addresses a pool may dial: the primary (newest, from the desk) first, then previously used
/// ones as fallbacks. A failed dial rotates to the next candidate (wrapping), so a dead address
/// cannot block reconnecting; a success keeps using whichever candidate answered.
#[derive(Debug)]
struct DialCandidates {
    addrs: Vec<String>,
    cur: usize,
}

impl DialCandidates {
    fn new(addr: &str) -> DialCandidates {
        DialCandidates {
            addrs: vec![addr.to_owned()],
            cur: 0,
        }
    }

    fn current(&self) -> &str {
        &self.addrs[self.cur]
    }

    /// The desk's address: becomes primary and current; the old ones stay as fallbacks. Returns
    /// whether anything changed (an unchanged primary leaves a working fallback in use).
    fn set(&mut self, a: &str) -> bool {
        if self.addrs[0] == a {
            return false;
        }
        self.addrs.retain(|x| x != a);
        self.addrs.insert(0, a.to_owned());
        self.addrs.truncate(MAX_DIAL_CANDIDATES);
        self.cur = 0;
        true
    }

    /// After a failed dial: move on to the next candidate (wrapping).
    fn rotate(&mut self) {
        self.cur = (self.cur + 1) % self.addrs.len();
    }
}

impl PoolCtl {
    fn new(addr: &str) -> Arc<PoolCtl> {
        Arc::new(PoolCtl {
            addr: Mutex::new(DialCandidates::new(addr)),
            stop: std::sync::atomic::AtomicBool::new(false),
            wake: Arc::new(Notify::new()),
        })
    }

    fn addr(&self) -> String {
        lock(&self.addr).current().to_owned()
    }

    fn rotate_addr(&self) {
        lock(&self.addr).rotate();
    }

    fn set_addr(&self, a: &str) {
        let changed = lock(&self.addr).set(a);
        if changed {
            self.wake.notify_one();
        }
    }

    fn stop(&self) {
        self.stop.store(true, SeqCst);
        self.wake.notify_one();
    }
}

/// Desk mode: one dial pool per paired Linux or Windows computer with a known address, following
/// the desk live (pair, forget, address refresh). Between two Windows computers, the smaller
/// `device_id` dials immediately while the larger waits 1.2 s and stays quiescent whenever an
/// accepted idle connection from that peer is already open (avoiding duplicate opposing pools
/// while still penetrating asymmetric firewalls).
#[allow(clippy::too_many_arguments)]
async fn desk_dialer(
    desk: Arc<crate::desk::Desk>,
    id: Arc<Identity>,
    pins: PinSet,
    peers: Peers,
    stats: Arc<AppStats>,
    verify: bool,
    dials: Dials,
    max_leases: usize,
) {
    let my_dev_id = id.fingerprint();
    let mut rx = desk.subscribe();
    // device id -> (dial label = member name, control)
    let mut pools: HashMap<String, (String, Arc<PoolCtl>)> = HashMap::new();
    loop {
        let want: Vec<(String, String, String, bool)> = desk
            .members()
            .into_iter()
            .filter(|m| !m.last_addr.is_empty())
            .map(|m| {
                let tie_delay = m.os == "windows" && my_dev_id.as_str() > m.device_id.as_str();
                (m.device_id, m.name, m.last_addr, tie_delay)
            })
            .collect();
        pools.retain(|dev, (label, ctl)| {
            let keep = want.iter().any(|(d, n, _, _)| d == dev && n == label);
            if !keep {
                info!(%label, "desk: no longer dialling this computer");
                ctl.stop();
            }
            keep
        });
        for (dev, name, addr, tie_delay) in &want {
            match pools.get(dev) {
                Some((_, ctl)) => ctl.set_addr(addr),
                None => {
                    info!(label = %name, %addr, tie_delay, "desk: dialling a paired computer");
                    let ctl = PoolCtl::new(addr);
                    pools.insert(dev.clone(), (name.clone(), ctl.clone()));
                    tokio::spawn(dial_pool(
                        name.clone(),
                        ctl,
                        id.clone(),
                        pins.clone(),
                        peers.clone(),
                        stats.clone(),
                        verify,
                        dials.clone(),
                        max_leases,
                        Some((dev.clone(), *tie_delay)),
                    ));
                }
            }
        }
        let layout = desk.layout();
        crate::kvm_win::set_desk_map(desk.desk_file());
        post(Cmd::Layout(layout));
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Dial attempt with a bounded wait (QUIC's own handshake timeout is ~3 s when the peer is
/// silent).
async fn dial_once(addr_text: &str, id: &Identity, pins: &PinSet) -> Result<Session> {
    let addr = tokio::net::lookup_host(addr_text)
        .await
        .with_context(|| format!("resolve {addr_text}"))?
        .next()
        .with_context(|| format!("no address for {addr_text}"))?;
    tokio::time::timeout(DIAL_ATTEMPT_MAX, wb_net::connect(addr, id, pins.clone()))
        .await
        .with_context(|| format!("connect {addr}: no answer within {DIAL_ATTEMPT_MAX:?}"))?
        .with_context(|| format!("connect {addr}"))
}

/// The connection pool of one dialled peer address (M7, replaces the M4 single-connection dial
/// loop). Keeps one idle (lease-free) connection ready; when a teleport takes it, dials the next
/// one right away while the peer shows fewer than `max_leases` leases ([`pool_step`]); closes
/// surplus idle connections. Failed dials back off 0.5 s doubling to 5 s (reset by a completed
/// handshake or a lost connection). Outbound UDP only, so no Windows Firewall rule is needed.
/// Reconnecting never re-parks anything: a lost connection already recovered its window
/// (`PeerLost`).
#[allow(clippy::too_many_arguments)]
async fn dial_pool(
    label: String,
    ctl: Arc<PoolCtl>,
    id: Arc<Identity>,
    pins: PinSet,
    peers: Peers,
    stats: Arc<AppStats>,
    verify: bool,
    dials: Dials,
    max_leases: usize,
    mesh_peer: Option<(String, bool)>,
) {
    let wake = ctl.wake.clone();
    let mut members: Vec<PoolMember> = Vec::new();
    let mut backoff = DIAL_BACKOFF_MIN;
    let tie_loser = mesh_peer.as_ref().is_some_and(|(_, td)| *td);
    let mut not_before = if tie_loser {
        Instant::now() + Duration::from_millis(1200)
    } else {
        Instant::now()
    };
    let mut warned = false;
    let mut last_err: Option<String> = None;
    loop {
        // 0. Desk mode: the computer was forgotten (or renamed): close our connections and stop.
        if ctl.stop.load(SeqCst) {
            for m in &members {
                m.conn.close(0u32.into(), b"peer removed");
            }
            lock(&dials).remove(&label);
            return;
        }
        let addr_text = ctl.addr();
        // 1. Reap ended connections.
        let (mut lost, mut failed) = (false, false);
        members.retain(|m| match m.done.load(SeqCst) {
            0 => true,
            1 => {
                lost = true;
                false
            }
            _ => {
                failed = true;
                false
            }
        });
        if lost {
            // As the M4 loop: a lost (or retired) connection is redialled after 0.5 s.
            backoff = DIAL_BACKOFF_MIN;
            not_before = Instant::now()
                + if tie_loser {
                    Duration::from_millis(1200)
                } else {
                    DIAL_BACKOFF_MIN
                };
        }
        if failed {
            last_err = Some("handshake failed".into());
            not_before = Instant::now() + backoff;
            backoff = (backoff * 2).min(DIAL_BACKOFF_MAX);
        }
        // 2. Classify the live connections (plus any inbound accepted connections from the same
        //    mesh peer so Windows <-> Windows peers share one idle link cleanly).
        let (view, ext_idle, ext_leased) = {
            let p = lock(&peers);
            let v: Vec<(u64, ConnState)> = members
                .iter()
                .map(|m| {
                    let st = match p.get(&m.peer_id) {
                        None => ConnState::Handshake,
                        Some(s) if s.retired => ConnState::Retired,
                        Some(s) if s.lease.is_some() => ConnState::Leased,
                        Some(_) => ConnState::Idle,
                    };
                    (m.peer_id, st)
                })
                .collect();
            let (mut ei, mut el) = (0usize, 0usize);
            if let Some((ref dev_id, _)) = mesh_peer {
                for (pid, s) in p.iter() {
                    if s.device_id == *dev_id && !members.iter().any(|m| m.peer_id == *pid) {
                        if s.retired {
                            continue;
                        } else if s.lease.is_some() {
                            el += 1;
                        } else {
                            ei += 1;
                        }
                    }
                }
            }
            (v, ei, el)
        };
        for (m, (_, st)) in members.iter_mut().zip(&view) {
            if *st != ConnState::Handshake && !m.registered {
                m.registered = true;
                backoff = DIAL_BACKOFF_MIN;
                warned = false;
                last_err = None;
            }
        }
        // 3. Act.
        let mut step = pool_step(&view, max_leases.saturating_sub(ext_leased));
        if ext_idle > 0 {
            if matches!(step, PoolStep::Dial) {
                step = PoolStep::Wait;
            } else if tie_loser {
                let own_idle: Vec<u64> = view
                    .iter()
                    .filter(|(_, st)| *st == ConnState::Idle)
                    .map(|(pid, _)| *pid)
                    .collect();
                if !own_idle.is_empty() {
                    step = PoolStep::Close(own_idle);
                }
            }
        }
        match &step {
            PoolStep::Close(ids) => {
                for pid in ids {
                    // Retire under the lock only if still idle: a teleport may have just reserved it.
                    let retire = match lock(&peers).get_mut(pid) {
                        Some(s) if s.idle() => {
                            s.retired = true;
                            true
                        }
                        _ => false,
                    };
                    if retire && let Some(m) = members.iter().find(|m| m.peer_id == *pid) {
                        info!(%label, peer_id = pid, "closing a surplus idle connection");
                        m.conn.close(0u32.into(), b"surplus idle connection");
                    }
                }
                continue;
            }
            PoolStep::Dial if Instant::now() >= not_before => {
                // Wait for the startup video probe before opening QUIC so we never stall past the
                // peer's 5 s control-stream open timeout on cold boot.
                let _ = wait_video_support(Duration::from_secs(6)).await;
                set_dial(&dials, &label, "connecting".into());
                match dial_once(&addr_text, &id, &pins).await {
                    Ok(sess) => {
                        let peer_id = NEXT_PEER.fetch_add(1, Relaxed);
                        let done = Arc::new(AtomicU8::new(0));
                        members.push(PoolMember {
                            peer_id,
                            conn: sess.conn.clone(),
                            done: done.clone(),
                            registered: false,
                        });
                        let (id, peers, stats, label, w) = (
                            id.clone(),
                            peers.clone(),
                            stats.clone(),
                            label.clone(),
                            wake.clone(),
                        );
                        tokio::spawn(async move {
                            let registered = peer_task(
                                sess,
                                id,
                                peers,
                                stats,
                                verify,
                                peer_id,
                                Some(label),
                                Some(w.clone()),
                            )
                            .await;
                            done.store(if registered { 1 } else { 2 }, SeqCst);
                            w.notify_one();
                        });
                        continue;
                    }
                    Err(e) => {
                        if warned {
                            debug!(%label, "dial failed: {e:#}; retry in {backoff:?}");
                        } else {
                            warned = true;
                            warn!(%label, "dial failed: {e:#}; retrying with backoff ({DIAL_BACKOFF_MIN:?} to {DIAL_BACKOFF_MAX:?})");
                        }
                        last_err = Some(format!("{e:#}"));
                        not_before = Instant::now() + backoff;
                        backoff = (backoff * 2).min(DIAL_BACKOFF_MAX);
                        // Try the next remembered address on the following attempt.
                        ctl.rotate_addr();
                    }
                }
            }
            _ => {}
        }
        // 4. Status text (`status.dials`).
        let count = |c: ConnState| view.iter().filter(|v| v.1 == c).count();
        let (idle, leased) = (
            count(ConnState::Idle) + ext_idle,
            count(ConnState::Leased) + ext_leased,
        );
        let text = if idle + leased > 0 {
            format!("connected: {leased} leased, {idle} idle (max {max_leases} leases)")
        } else if count(ConnState::Handshake) > 0 {
            "connecting".to_owned()
        } else {
            let left = not_before.saturating_duration_since(Instant::now());
            match &last_err {
                Some(e) => format!("retry in {left:?}: {e}"),
                None => format!("retry in {left:?}"),
            }
        };
        set_dial(&dials, &label, text);
        // 5. Sleep until something changes (a lease taken or ended, a connection registered or
        //    ended) or the backoff runs out.
        let now = Instant::now();
        let until = if step == PoolStep::Dial && not_before > now {
            not_before.min(now + POOL_TICK)
        } else {
            now + POOL_TICK
        };
        tokio::select! {
            _ = wake.notified() => {}
            _ = tokio::time::sleep_until(until.into()) => {}
        }
    }
}

/// Run one peer connection (accepted, or dialled by `pool`); returns whether the handshake
/// completed.
#[allow(clippy::too_many_arguments)]
async fn peer_task(
    sess: Session,
    id: Arc<Identity>,
    peers: Peers,
    stats: Arc<AppStats>,
    verify: bool,
    peer_id: u64,
    label: Option<String>,
    pool: Option<Arc<Notify>>,
) -> bool {
    let conn = sess.conn.clone();
    let mut registered = false;
    let why = match peer_session(
        sess,
        &id,
        &peers,
        &stats,
        verify,
        peer_id,
        label,
        pool,
        &mut registered,
    )
    .await
    {
        Ok(w) => w,
        Err(e) => format!("{e:#}"),
    };
    lock(&peers).remove(&peer_id);
    crate::kvm_win::peer_gone(peer_id);
    conn.close(0u32.into(), b"bye");
    if registered {
        info!(peer_id, %why, "peer lost");
        post(Cmd::PeerLost { peer_id, why });
    } else {
        warn!(peer_id, "peer handshake failed: {why}");
    }
    registered
}

struct AbortAll(Vec<AbortHandle>);
impl Drop for AbortAll {
    fn drop(&mut self) {
        for h in &self.0 {
            h.abort();
        }
    }
}

/// The per-lease tasks of one peer connection and the lease's shared state (for `FrameAck`s).
struct LeaseTasks {
    _abort: AbortAll,
    sh: Arc<Shared>,
    input: lease_input::LeaseInput,
    ctl_tx: tokio::sync::mpsc::UnboundedSender<Control>,
}

#[allow(clippy::too_many_arguments)]
async fn peer_session(
    sess: Session,
    id: &Identity,
    peers: &Peers,
    stats: &AppStats,
    verify: bool,
    peer_id: u64,
    label: Option<String>,
    pool: Option<Arc<Notify>>,
    registered: &mut bool,
) -> Result<String> {
    let peer_fp = sess.peer_fingerprint();
    let Session {
        conn,
        control_send,
        control_recv,
        ..
    } = sess;
    // Control reader: one task owns the receive stream (cancel safety) and forwards messages.
    let (in_tx, mut in_rx) = tokio::sync::mpsc::unbounded_channel::<Result<Control>>();
    let conn_r = conn.clone();
    let in_tx0 = in_tx.clone();
    let reader = tokio::spawn(async move {
        let mut recv = control_recv;
        let mut r = MsgReader::<Control>::new(&mut recv);
        let mut dgrams_ok = true;
        loop {
            let m = tokio::select! {
                res = r.next() => match res {
                    Ok(Some(m)) => Ok(m),
                    Ok(None) => Err(anyhow!("peer closed the control stream")),
                    Err(e) => Err(e),
                },
                d = conn_r.read_datagram(), if dgrams_ok => match d {
                    Ok(b) => {
                        if let Some(pkt) = wb_proto::audio::decode_datagram(&b) {
                            crate::audio_bridge::on_datagram(pkt);
                            continue;
                        }
                        match crate::common::decode_control_datagram(&b) {
                            Some(m) => Ok(m),
                            None => continue,
                        }
                    }
                    Err(_) => {
                        dgrams_ok = false;
                        continue;
                    }
                }
            };
            let end = m.is_err();
            if in_tx0.send(m).is_err() || end {
                return;
            }
        }
    });
    let (ctl_tx, ctl_rx) = tokio::sync::mpsc::unbounded_channel::<Control>();
    let conn_w = conn.clone();
    let mut writer = tokio::spawn(async move {
        let mut send = control_send;
        let r = pipeline::control_writer(Some(&conn_w), &mut send, ctl_rx).await;
        let _ = send.finish();
        r
    });
    let _tasks = AbortAll(vec![reader.abort_handle(), writer.abort_handle()]);

    // Both directions: our Hello goes first (a connector must write before the acceptor even sees
    // the stream; an acceptor's early Hello is harmless), then the peer's is awaited.
    let accept_win = crate::desk::global().is_none_or(|d| d.desk_file().me.accept_windows);
    let (enc_caps, dec_caps) = match wait_video_support(VIDEO_PROBE_WAIT).await {
        Some(v) => (v.caps, v.decode_caps),
        None => {
            warn!("video probe not finished: this connection advertises no video");
            (Capabilities::empty(), Capabilities::empty())
        }
    };
    let audio_cap = if crate::audio_bridge::is_enabled() {
        Capabilities::AUDIO_BRIDGE
    } else {
        Capabilities::empty()
    };
    let hello_caps = if accept_win {
        Capabilities::ORIGIN
            | Capabilities::VIEWER
            | Capabilities::MUX_LEASES
            | Capabilities::CLIPBOARD_IMAGE
            | Capabilities::IDLE_CONSERVE
            | audio_cap
            | dec_caps
            | enc_caps
    } else {
        Capabilities::ORIGIN
            | Capabilities::MUX_LEASES
            | Capabilities::CLIPBOARD_IMAGE
            | Capabilities::IDLE_CONSERVE
            | audio_cap
            | enc_caps
    };
    ctl_tx
        .send(hello(id, hello_caps))
        .map_err(|_| anyhow!("control writer gone"))?;
    if let Some(ready_msg) = crate::kvm_win::current_ready_msg() {
        let _ = ctl_tx.send(ready_msg);
    }
    let h = match tokio::time::timeout(Duration::from_secs(5), in_rx.recv())
        .await
        .context("no Hello from the peer within 5 s")?
    {
        Some(Ok(Control::Hello(h))) => h,
        Some(Ok(other)) => bail!("expected Hello, got {}", control_kind(&other)),
        Some(Err(e)) => return Err(e),
        None => bail!("peer gone before Hello"),
    };
    check_hello(&h)?;
    // Desk mode: a forgotten computer is disconnected through this; side changes go out on it.
    let _desk_link = {
        let tx = ctl_tx.clone();
        let send: crate::desk::Sender = Arc::new(move |c| tx.send(c).is_ok());
        crate::desk::track(&conn, peer_fp, Some(h.proto_minor), Some(send))
    };
    let _audio_guard = if h.capabilities.contains(Capabilities::AUDIO_BRIDGE) {
        let tx = ctl_tx.clone();
        crate::audio_bridge::attach_peer(conn.clone(), Arc::new(move |c| tx.send(c).is_ok()))
    } else {
        None
    };
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    lock(peers).insert(
        peer_id,
        PeerSlot {
            name: h.device_name.clone(),
            device_id: h.device_id.clone(),
            caps: h.capabilities,
            video_cap: None,
            label: label.clone(),
            tx: cmd_tx,
            lease: None,
            retired: false,
            pool: pool.clone(),
        },
    );
    *registered = true;
    if let Some(w) = &pool {
        w.notify_one();
    }
    // The process-wide socket counters follow the newest lease's connection (`PeerCmd::Start`);
    // before any lease, the first connection.
    {
        let mut c = stats.conn.lock().unwrap_or_else(|e| e.into_inner());
        if c.is_none() {
            *c = Some(conn.clone());
        }
    }
    info!(peer_id, peer = %h.device_name, dialled = label.is_some(), version = %h.app_version, "peer connected");

    let is_mux = h.capabilities.contains(Capabilities::MUX_LEASES);
    let mux_datagrams: crate::viewer::MuxDatagramMap = Arc::new(Mutex::new(HashMap::new()));
    let _mux_acceptor = if is_mux {
        let mux_conn = conn.clone();
        let mux_dgrams = mux_datagrams.clone();
        let dec_caps = decode_video_caps().await;
        Some(
            tokio::spawn(async move {
                let mut acc = wb_net::MuxAcceptor::new(mux_conn.clone());
                while let Some(mux) = acc.accept().await {
                    let accept_win =
                        crate::desk::global().is_none_or(|d| d.desk_file().me.accept_windows);
                    if !accept_win {
                        let mut cs = mux.control_send;
                        let _ = crate::common::write_msg(
                            &mut cs,
                            &Control::LeaseEnd {
                                lease_id: mux.lease_id,
                                reason: EndReason::ViewerClosed,
                            },
                        )
                        .await;
                        let _ = cs.finish();
                        continue;
                    }
                    let (dgram_tx, dgram_rx) = tokio::sync::mpsc::unbounded_channel();
                    let lease_id = mux.lease_id;
                    lock(&mux_dgrams).insert(lease_id, dgram_tx);
                    let conn_c = mux_conn.clone();
                    let dgrams_c = mux_dgrams.clone();
                    let peer_addr = mux_conn.remote_address().to_string();
                    tokio::spawn(async move {
                        let _ = crate::win_viewer::run_mux_inbound_lease(
                            mux, peer_addr, conn_c, dgram_rx, dec_caps,
                        )
                        .await;
                        lock(&dgrams_c).remove(&lease_id);
                    });
                }
            })
            .abort_handle(),
        )
    } else {
        None
    };

    let peer_conserves = h.capabilities.contains(Capabilities::IDLE_CONSERVE);
    let mut leases: HashMap<u64, LeaseTasks> = HashMap::new();
    let mut clock = ClockOffset::new();
    let mut seq = 0u32;
    let mut fast_hbs = 0u32;
    let mut last_rx = Instant::now();
    // Set once the lease of this connection ended: the viewer closes the connection; if it does
    // not within `RETIRE_GRACE`, we do (a connection is never given a second lease).
    let mut retire_at: Option<tokio::time::Instant> = None;
    let mut next_hb = tokio::time::Instant::now() + HEARTBEAT;
    let result = loop {
        let idle_conserve = peer_conserves && fast_hbs >= 8 && leases.is_empty();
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
            PEER_SILENCE
        };
        tokio::select! {
            m = in_rx.recv() => {
                let m = match m {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => break Err(e),
                    None => break Err(anyhow!("control reader ended")),
                };
                last_rx = Instant::now();
                match m {
                    Control::Heartbeat { seq, sent_us } => {
                        let _ = ctl_tx.send(Control::HeartbeatAck { seq, echo_sent_us: sent_us, recv_us: now_us() });
                    }
                    Control::HeartbeatAck { echo_sent_us, recv_us, .. } => {
                        stats.on_heartbeat_ack(&mut clock, echo_sent_us, recv_us);
                    }
                    Control::FrameAck { lease_id, frame_seq } => {
                        if let Some(l) = leases.get(&lease_id) {
                            l.sh.on_ack(frame_seq);
                        } else {
                            debug!(peer_id, lease = format_args!("{lease_id:016x}"), "FrameAck for an unknown lease");
                        }
                    }
                    Control::Input { lease_id, seq, ev } => {
                        // Only the peer that owns the lease gets to inject (`05` threat model).
                        if let Some(l) = leases.get(&lease_id) {
                            l.input.submit(seq, ev);
                        } else if let Some(tx) = lock(&mux_datagrams).get(&lease_id).cloned() {
                            let _ = tx.send(Control::Input { lease_id, seq, ev });
                        } else {
                            lease_input::reject_no_lease(&ctl_tx, lease_id, seq);
                        }
                    }
                    Control::ResizeRequest { lease_id, width, height } => {
                        // Same ownership rule as `Input`; the worker applies it (never this task).
                        match leases.get(&lease_id) {
                            Some(l) => l.input.request_resize(width, height),
                            None => lease_input::reject_resize_no_lease(stats),
                        }
                    }
                    Control::ViewSize { lease_id, width, height } => {
                        // M7: only the owning peer sizes a lease's video (clamped there).
                        match leases.get(&lease_id) {
                            Some(l) => l.sh.set_view_size(width, height),
                            None => debug!(peer_id, "ViewSize for a lease this peer does not own: ignored"),
                        }
                    }
                    Control::KeyframeRequest { lease_id } => {
                        match leases.get(&lease_id) {
                            Some(l) => {
                                let ok = l.sh.on_keyframe_request();
                                debug!(lease = format_args!("{lease_id:016x}"), honoured = ok, "KeyframeRequest");
                            }
                            None => debug!(peer_id, "KeyframeRequest for a lease this peer does not own: ignored"),
                        }
                    }
                    Control::LeaseEnd { lease_id, reason } => {
                        leases.remove(&lease_id);
                        if !is_mux {
                            retire_at.get_or_insert_with(|| tokio::time::Instant::now() + RETIRE_GRACE);
                        }
                        info!(peer_id, lease = format_args!("{lease_id:016x}"), ?reason, "viewer ended the lease");
                        post(Cmd::PeerLeaseEnd { peer_id, lease: lease_id, reason });
                    }
                    Control::TeleportRequest => {
                        info!(peer_id, "TeleportRequest from the viewer");
                        post(Cmd::PeerTeleportRequest { peer_id });
                    }
                    Control::KvmReady { width, height, absolute } => {
                        crate::kvm_win::on_ready(peer_id, &h.device_id, &h.device_name, &ctl_tx, width, height, absolute, h.proto_minor, h.capabilities);
                    }
                    Control::Kvm(ev) => {
                        crate::kvm_win::on_inbound_kvm(peer_id, ev);
                    }
                    Control::Clipboard { text, .. } => {
                        crate::kvm_win::on_clipboard(peer_id, &text);
                    }
                    Control::ClipboardImage { png, .. } => {
                        crate::kvm_win::on_clipboard_image(peer_id, png);
                    }
                    Control::AudioDemand { mic_active } => {
                        crate::audio_bridge::set_mic_demand(mic_active);
                    }
                    Control::DeskPlacement { side } => crate::desk::on_placement(&conn, side),
                    Control::DeskMap { rev, nodes } => crate::desk::on_map(rev, &nodes),
                    Control::Identify { label } => crate::desk::flash_identify_banner(&label),
                    Control::Panic => post(Cmd::PanicFromPeer),
                    Control::VideoCap {
                        max_width,
                        max_height,
                        max_fps,
                    } => {
                        info!(
                            peer_id,
                            max_width,
                            max_height,
                            max_fps,
                            "receiver VideoCap advertised"
                        );
                        if let Some(s) = lock(peers).get_mut(&peer_id) {
                            s.video_cap = Some((max_width, max_height, u32::from(max_fps)));
                        }
                        for l in leases.values() {
                            l.sh.set_peer_video_cap(max_width, max_height, u32::from(max_fps));
                        }
                    }
                    Control::WindowSpawn {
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
                    } => {
                        let accept_win =
                            crate::desk::global().is_none_or(|d| d.desk_file().me.accept_windows);
                        let reserved = accept_win && leases.is_empty() && {
                            let mut p = lock(peers);
                            match p.get_mut(&peer_id) {
                                Some(s) if s.idle() => {
                                    s.lease = Some(lease_id);
                                    s.wake_pool();
                                    true
                                }
                                _ => false,
                            }
                        };
                        if !reserved {
                            info!(
                                peer_id,
                                lease = format_args!("{lease_id:016x}"),
                                accept_win,
                                "refusing inbound WindowSpawn (windows not accepted or slot busy)"
                            );
                            let _ = ctl_tx.send(Control::LeaseEnd {
                                lease_id,
                                reason: EndReason::ViewerClosed,
                            });
                            retire_at.get_or_insert_with(|| {
                                tokio::time::Instant::now() + RETIRE_GRACE
                            });
                            continue;
                        }
                        let spawn = crate::viewer::SpawnInfo {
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
                        let video_on = !decode_video_caps().await.is_empty();
                        let peer_addr = conn.remote_address().to_string();
                        let end = crate::win_viewer::run_inbound_lease(
                            spawn,
                            peer_addr,
                            conn.clone(),
                            ctl_tx.clone(),
                            &mut in_rx,
                            video_on,
                            |extra| match extra {
                                Control::KvmReady {
                                    width,
                                    height,
                                    absolute,
                                } => crate::kvm_win::on_ready(
                                    peer_id,
                                    &h.device_id,
                                    &h.device_name,
                                    &ctl_tx,
                                    width,
                                    height,
                                    absolute,
                                    h.proto_minor,
                                    h.capabilities,
                                ),
                                Control::Kvm(ev) => crate::kvm_win::on_inbound_kvm(peer_id, ev),
                                Control::Clipboard { text, .. } => {
                                    crate::kvm_win::on_clipboard(peer_id, &text)
                                }
                                Control::ClipboardImage { png, .. } => {
                                    crate::kvm_win::on_clipboard_image(peer_id, png)
                                }
                                Control::AudioDemand { mic_active } => {
                                    crate::audio_bridge::set_mic_demand(mic_active)
                                }
                                Control::DeskPlacement { side } => {
                                    crate::desk::on_placement(&conn, side)
                                }
                                Control::DeskMap { rev, nodes } => {
                                    crate::desk::on_map(rev, &nodes)
                                }
                                Control::Identify { label } => {
                                    crate::desk::flash_identify_banner(&label)
                                }
                                Control::Panic => post(Cmd::PanicFromPeer),
                                Control::TeleportRequest => {
                                    post(Cmd::PeerTeleportRequest { peer_id })
                                }
                                other => debug!(
                                    kind = control_kind(&other),
                                    "ignored control message during inbound lease"
                                ),
                            },
                        )
                        .await;
                        if let Some(s) = lock(peers).get_mut(&peer_id) {
                            s.lease = None;
                            s.retired = true;
                            s.wake_pool();
                        }
                        break match end {
                            Ok(crate::viewer::SessionEnd::Ended(w)) => Ok(w),
                            Ok(crate::viewer::SessionEnd::Lost(w)) => Err(anyhow!("{w}")),
                            Err(e) => Err(e),
                        };
                    }
                    other => debug!(kind = control_kind(&other), "ignored control message"),
                }
            }
            c = cmd_rx.recv() => match c {
                Some(PeerCmd::Start { lease, sh, spawn, input }) => {
                    stats.set_conn(Some(conn.clone()));
                    sh.lease.set_conn(conn.clone());
                    let view_only_reason = input.shared.view_only;
                    if is_mux {
                        let (mut mux_ctl_send, mut mux_ctl_recv, mut frames) =
                            match wb_net::open_mux_lease(&conn, lease).await {
                                Ok(v) => v,
                                Err(e) => break Err(anyhow!("open mux lease: {e}")),
                            };
                        let (m_ctl_tx, m_ctl_rx) =
                            tokio::sync::mpsc::unbounded_channel::<Control>();
                        let conn_w = conn.clone();
                        let _w_h = tokio::spawn(async move {
                            let r = pipeline::control_writer(Some(&conn_w), &mut mux_ctl_send, m_ctl_rx).await;
                            let _ = mux_ctl_send.finish();
                            r
                        });
                        let in_tx_c = in_tx.clone();
                        let m_ctl_ack = m_ctl_tx.clone();
                        let r_h = tokio::spawn(async move {
                            let mut mr = MsgReader::<Control>::new(&mut mux_ctl_recv);
                            while let Ok(Some(m)) = mr.next().await {
                                if let Control::Heartbeat { seq, sent_us } = m {
                                    let _ = m_ctl_ack.send(Control::HeartbeatAck {
                                        seq,
                                        echo_sent_us: sent_us,
                                        recv_us: now_us(),
                                    });
                                    continue;
                                }
                                if in_tx_c.send(Ok(m)).is_err() {
                                    break;
                                }
                            }
                        })
                        .abort_handle();
                        if m_ctl_tx.send(spawn).is_err() {
                            break Err(anyhow!("mux control writer gone"));
                        }
                        if let Some(reason) = view_only_reason {
                            let _ = m_ctl_tx.send(Control::WindowMeta {
                                lease_id: lease,
                                title: None,
                                view_only_reason: Some(reason),
                            });
                        }
                        let lease_in = lease_input::spawn(input, lease, sh.clone(), m_ctl_tx.clone());
                        let (sh1, ctl1) = (sh.clone(), m_ctl_tx.clone());
                        let s = tokio::spawn(async move {
                            if let Err(e) = pipeline::sender(&sh1, &mut frames, &ctl1, lease, verify).await {
                                debug!(lease = format_args!("{lease:016x}"), "mux frame sender ended: {e:#}");
                            }
                        });
                        let t = tokio::spawn(pipeline::timer_task(sh.clone(), verify));
                        leases.insert(lease, LeaseTasks {
                            _abort: AbortAll(vec![s.abort_handle(), t.abort_handle(), r_h]),
                            sh,
                            input: lease_in,
                            ctl_tx: m_ctl_tx,
                        });
                        info!(peer_id, lease = format_args!("{lease:016x}"), "WindowSpawn sent (mux)");
                    } else {
                        if ctl_tx.send(spawn).is_err() {
                            break Err(anyhow!("control writer gone"));
                        }
                        if let Some(reason) = view_only_reason {
                            let _ = ctl_tx.send(Control::WindowMeta {
                                lease_id: lease,
                                title: None,
                                view_only_reason: Some(reason),
                            });
                        }
                        // The worker sends `WindowGeometry` right away (after the spawn above).
                        let lease_in = lease_input::spawn(input, lease, sh.clone(), ctl_tx.clone());
                        let mut frames = match conn.open_uni().await {
                            Ok(f) => f,
                            Err(e) => break Err(anyhow!("open frame stream: {e}")),
                        };
                        let (sh1, ctl1) = (sh.clone(), ctl_tx.clone());
                        let s = tokio::spawn(async move {
                            if let Err(e) = pipeline::sender(&sh1, &mut frames, &ctl1, lease, verify).await {
                                debug!(lease = format_args!("{lease:016x}"), "frame sender ended: {e:#}");
                            }
                        });
                        let t = tokio::spawn(pipeline::timer_task(sh.clone(), verify));
                        leases.insert(lease, LeaseTasks {
                            _abort: AbortAll(vec![s.abort_handle(), t.abort_handle()]),
                            sh,
                            input: lease_in,
                            ctl_tx: ctl_tx.clone(),
                        });
                        info!(peer_id, lease = format_args!("{lease:016x}"), "WindowSpawn sent");
                    }
                }
                Some(PeerCmd::End { lease, reason }) => {
                    let lease_ctl = leases.remove(&lease).map(|l| l.ctl_tx);
                    if !is_mux {
                        retire_at.get_or_insert_with(|| tokio::time::Instant::now() + RETIRE_GRACE);
                    }
                    let tx = lease_ctl.as_ref().unwrap_or(&ctl_tx);
                    let _ = tx.send(Control::LeaseEnd { lease_id: lease, reason });
                    info!(peer_id, lease = format_args!("{lease:016x}"), ?reason, "LeaseEnd sent");
                }
                None => break Ok("peer slot dropped".into()),
            },
            // 3 missed heartbeats: a deadline (no polling timer), independent of QUIC's idle timer
            // (which restarts on our own ack-eliciting sends and so fires later when no frames flow).
            _ = tokio::time::sleep_until((last_rx + silence_limit).into()) => {
                break Err(anyhow!("no message from the peer for {:?} (missed heartbeats)", last_rx.elapsed()));
            }
            _ = tokio::time::sleep_until(next_hb) => {
                next_hb = tokio::time::Instant::now() + hb_wait;
                seq = seq.wrapping_add(1);
                fast_hbs = fast_hbs.saturating_add(1);
                if ctl_tx.send(Control::Heartbeat { seq, sent_us: now_us() }).is_err() {
                    break Err(anyhow!("control writer gone"));
                }
                if is_mux {
                    for l in leases.values() {
                        let _ = l.ctl_tx.send(Control::Heartbeat { seq, sent_us: now_us() });
                    }
                }
            }
            r = &mut writer => break Err(anyhow!("control writer ended: {r:?}")),
            e = conn.closed() => break Err(anyhow!("connection closed: {e}")),
            _ = async {
                match retire_at {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => std::future::pending().await,
                }
            } => break Ok("lease ended; the viewer did not close the connection".into()),
        }
    };
    drop(leases);
    result
}

// ---------------------------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------------------------

pub fn run(a: AgentArgs) -> Result<()> {
    wb_win32::set_dpi_aware();
    // Testbed mode listens on loopback only (M3); desk mode on the LAN (pairing, P1).
    if a.config_dir.is_none()
        && let Some(l) = a.listen
        && !l.ip().is_loopback()
    {
        bail!("testbed mode listens on loopback only (got {l}); use --config-dir for desk mode");
    }
    let _instance = watchdog::single_instance("agent")?;
    let journal = Journal::open_default().context("open journal")?;
    lease_input::load_profiles();
    let _ = JOURNAL.set(journal.clone());

    // 1. Startup sweep: the very first thing, before any socket or pipe exists.
    let t = Instant::now();
    let sweep = exclusive(Duration::from_secs(1), || {
        recovery::recover_all(&journal, "startup sweep", &mut || {})
    });
    info!(
        restored = sweep.restored(),
        discarded = sweep.discarded(),
        failed = sweep.failed(),
        ms = t.elapsed().as_millis() as u64,
        dir = %journal.dir().display(),
        "startup sweep done"
    );
    emit(json!({
        "event": "sweep", "restored": sweep.restored(), "discarded": sweep.discarded(),
        "failed": sweep.failed(), "ms": t.elapsed().as_secs_f64() * 1000.0, "pid": std::process::id(),
    }));

    // 2. Watchdog (from the guardian).
    if let Some(name) = &a.watchdog {
        let wd = Watchdog::open(name)?;
        wd.set_agent_pid(std::process::id());
        wd.tick();
        let _ = WATCHDOG.set(wd);
        info!(watchdog = %name, "watchdog attached");
    }

    // 3. Hooks: panic → recover → abort; console events → recover.
    install_panic_hook();
    // SAFETY: registering a static handler function.
    if let Err(e) = unsafe {
        windows::Win32::System::Console::SetConsoleCtrlHandler(Some(console_handler), true)
    } {
        warn!("SetConsoleCtrlHandler: {e}");
    }

    // 4. Control loop plumbing + hidden window (this thread).
    let (tx, rx) = mpsc::channel();
    let _ = CMD_TX.set(tx);
    let hidden = create_hidden_window()?;
    HIDDEN.store(hidden.0 as usize, SeqCst);

    // 4b. M7: NVENC probe off the control thread (cached <5ms on repeat launches); `Hello` waits via Notify.
    crate::audio_bridge::init(a.audio);
    {
        let (no_video, prefer, mbps, cfg_dir) = (
            a.no_video,
            a.video_codec,
            a.video_max_mbps,
            a.config_dir.clone(),
        );
        let spawned = std::thread::Builder::new()
            .name("wb-video-probe".into())
            .spawn(move || probe_video(no_video, prefer, mbps, cfg_dir));
        if let Err(e) = spawned {
            warn!("video probe thread: {e}");
            probe_video(true, prefer, mbps, None);
        }
    }

    // 5. Network and local endpoints. Desk mode: trust = the paired members of desk.toml.
    let (id, pins, desk) = match &a.config_dir {
        Some(dir) => {
            let id = Arc::new(load_identity(None)?);
            let d = crate::desk::Desk::open(dir, id.clone())?;
            crate::desk::install(d.clone());
            let (vw, vh) = wb_win32::kvm_inject::virtual_desktop_size();
            crate::desk::set_local_display_size(vw, vh);
            info!(dir = %dir.display(), members = d.members().len(), "desk mode");
            (id, d.pins(), Some(d))
        }
        None => {
            let (id, pins) = load_trust(a.testbed.as_deref())?;
            (Arc::new(id), pins, None)
        }
    };
    let listen = match (a.listen, &desk) {
        (Some(l), _) => l,
        (None, Some(d)) => SocketAddr::from(([0, 0, 0, 0], d.quic_port())),
        (None, None) => SocketAddr::from(([127, 0, 0, 1], 49200)),
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("wb-agent")
        .build()?;
    let _enter = rt.enter();
    let pipe = control::bind()?;
    rt.spawn(control::serve(
        pipe,
        |inc| {
            if inc.req.is_desk() {
                crate::desk::dispatch(inc)
            } else {
                post(Cmd::Control(inc))
            }
        },
        |req, v| {
            let ok = v.get("ok").and_then(Value::as_bool) == Some(true);
            post(Cmd::ReplyFlushed {
                teleport_ok: ok && matches!(req, Request::Teleport { .. }),
                shutdown: matches!(req, Request::Shutdown),
            });
        },
    ));
    let stats = Arc::new(AppStats::new("agent"));
    rt.spawn(stats::serve(stats.clone()));
    let listener = match &desk {
        Some(d) => wb_net::listen_with_pairing(listen, &id, pins.clone(), d.gate()),
        None => wb_net::listen(listen, &id, pins.clone()),
    }
    .with_context(|| format!("listen on {listen}"))?;
    let addr = listener.local_addr()?;
    info!(%addr, pid = std::process::id(), "listening");
    emit(json!({"event": "listening", "addr": addr.to_string(), "pid": std::process::id()}));
    if let Some(d) = &desk {
        d.start_background(rt.handle());
    }
    let peers: Peers = Arc::new(Mutex::new(BTreeMap::new()));
    rt.spawn(accept_loop(
        listener,
        id.clone(),
        peers.clone(),
        stats.clone(),
        a.verify,
    ));

    // 5b. Testbed facts: layout (which peer is on which side) and the peers to dial.
    //     Desk mode: the layout and the peers to dial come from desk.toml (and follow it live).
    let me = device_name();
    let testbed_table = match &desk {
        Some(_) => None,
        None => find_testbed(a.testbed.as_deref())
            .and_then(|p| read_testbed_table(&p))
            .map_err(|e| debug!("testbed not readable for layout/peers: {e:#}"))
            .ok(),
    };
    let layout = match &desk {
        Some(d) => d.layout(),
        None => testbed_table
            .as_ref()
            .map(|t| parse_layout(t, &me))
            .unwrap_or_default(),
    };
    let mut targets: Vec<(String, String)> =
        a.connect.iter().map(|c| (c.clone(), c.clone())).collect();
    if a.connect_testbed {
        match &testbed_table {
            Some(t) => targets.extend(parse_testbed_peers(t, &me)),
            None => bail!("--connect-testbed needs a readable testbed.toml (--testbed PATH)"),
        }
    }
    targets.dedup_by(|x, y| x.1 == y.1);
    let dials: Dials = Arc::new(Mutex::new(BTreeMap::new()));
    let max_leases = a.max_leases.max(1);
    for (label, addr_text) in &targets {
        info!(%label, addr = %addr_text, max_leases, "dialling peer (outbound only; one connection per lease plus one idle)");
        rt.spawn(dial_pool(
            label.clone(),
            PoolCtl::new(addr_text),
            id.clone(),
            pins.clone(),
            peers.clone(),
            stats.clone(),
            a.verify,
            dials.clone(),
            max_leases,
            None,
        ));
    }
    if let Some(d) = &desk {
        rt.spawn(desk_dialer(
            d.clone(),
            id.clone(),
            pins.clone(),
            peers.clone(),
            stats.clone(),
            a.verify,
            dials.clone(),
            max_leases,
        ));
    }
    if !targets.is_empty() {
        emit(
            json!({"event": "dialing", "targets": targets.iter().map(|t| &t.1).collect::<Vec<_>>()}),
        );
    }
    info!(?layout, allow = ?a.teleport_allow, "teleport layout and allow-list");

    // 5c. Shared capture device, created off the control thread so the first teleport does not
    // pay ~250 ms for it (`WB_NO_GPU_WARMUP=1` leaves it fully lazy, for before/after numbers).
    if std::env::var_os("WB_GPU_WARMUP").is_some_and(|v| v == "1") {
        let _ = std::thread::Builder::new()
            .name("wb-gpu-warmup".into())
            .spawn(|| match wb_win32::warm_up_gpu() {
                Ok(d) => info!(
                    ms = format_args!("{:.1}", d.as_secs_f64() * 1000.0),
                    "shared D3D11 capture device ready"
                ),
                Err(e) => warn!("shared D3D11 capture device warm-up failed: {e}"),
            });
    }

    // 5d. Hotkeys and the foreground hook (this thread pumps messages in `run_loop`).
    let hwnd_u64 = hidden.0 as usize as u64;
    let hotkeys = if a.no_hotkey {
        json!("disabled (--no-hotkey)")
    } else {
        let mut m = serde_json::Map::new();
        let mods = hooks::HotkeyMods::parse(&a.hotkey)
            .map_err(|e| anyhow!("--hotkey {:?}: {e}", a.hotkey))?;
        let table = match &desk {
            Some(d) if !d.desk_file().me.hotkeys.is_empty() => d.desk_file().me.hotkeys,
            _ => wb_core::hotkeys::default_bindings(mods.to_mods()),
        };
        for (key, r) in hooks::register_hotkey_table(hwnd_u64, &table) {
            match r {
                Ok(()) => {
                    info!("hotkey {key} registered");
                    m.insert(key, json!("registered"));
                }
                Err(e) => {
                    warn!("hotkey {key} could not be registered ({e})");
                    m.insert(key, json!(format!("failed: {e}")));
                }
            }
        }
        Value::Object(m)
    };
    // 5e. Software KVM (`--kvm`): low-level mouse/keyboard hooks on their own thread. The
    // release hotkey is the teleport modifiers + End.
    if a.kvm {
        let mods = hooks::HotkeyMods::parse(&a.hotkey)
            .map_err(|e| anyhow!("--hotkey {:?}: {e}", a.hotkey))?;
        if desk.is_none() && layout.left.is_none() && layout.right.is_none() {
            warn!(
                "--kvm: no [layout] neighbour for this machine in testbed.toml: the pointer cannot cross to a peer"
            );
        }
        crate::kvm_win::start(rt.handle(), layout.clone(), mods.to_mods(), !a.no_clipboard)?;
        if let Some(d) = &desk {
            crate::kvm_win::set_desk_map(d.desk_file());
        }
        info!(
            release = format_args!("{}+End", mods.label()),
            "software KVM enabled (mouse and keyboard hooks installed)"
        );
    }
    let _hook = match hooks::ForegroundHook::install(on_foreground_event) {
        Ok(h) => Some(h),
        Err(e) => {
            warn!("{e}: activating a parked window will not be detected");
            None
        }
    };
    let _drag_hook = if !a.no_hotkey && std::env::var_os("WB_NO_DRAG_TELEPORT").is_none() {
        match hooks::MoveSizeHook::install(|hwnd, end| {
            post(Cmd::MoveSize { hwnd, end });
        }) {
            Ok(h) => Some(h),
            Err(e) => {
                warn!("{e}: drag-to-teleport disabled");
                None
            }
        }
    } else {
        None
    };

    let mut agent = Agent {
        journal,
        peers,
        leases: BTreeMap::new(),
        next_seq: 0,
        stats,
        listen: addr,
        simulate_hang: a.simulate_hang,
        simulate_panic: a.simulate_panic,
        sim_armed: false,
        sim_due: None,
        exit_due: None,
        allow: a
            .teleport_allow
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect(),
        layout,
        dials,
        hotkeys,
        foreground_hook: _hook.is_some(),
        last_hotkey: None,
        last_foreground: None,
        no_peer_teleport: a.no_peer_teleport,
        raw_keys: a.raw_keys,
        peer_tp_last: BTreeMap::new(),
        peer_tp_requests: 0,
        peer_tp_refused: 0,
        last_peer_teleport: None,
        max_leases,
        max_leases_refused: 0,
        already_teleported: 0,
        drag_origin: None,
    };
    agent.run_loop(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dial_candidates_keep_fallbacks_and_rotate() {
        let mut c = DialCandidates::new("a:1");
        assert!(!c.set("a:1"));
        assert!(c.set("b:1"));
        assert_eq!(c.current(), "b:1");
        // Failed dials walk primary -> fallback -> wrap.
        c.rotate();
        assert_eq!(c.current(), "a:1");
        c.rotate();
        assert_eq!(c.current(), "b:1");
        // Success on a fallback sticks; the unchanged primary does not reset it.
        c.rotate();
        assert!(!c.set("b:1"));
        assert_eq!(c.current(), "a:1");
        // A re-announced old address moves to the front without duplicating; capped at 4.
        for x in ["c:1", "d:1", "e:1", "f:1"] {
            assert!(c.set(x));
        }
        assert_eq!(c.addrs, ["f:1", "e:1", "d:1", "c:1"]);
        assert!(c.set("d:1"));
        assert_eq!(c.addrs, ["d:1", "f:1", "e:1", "c:1"]);
    }

    fn layout() -> Layout {
        Layout {
            left: Some("linux-ai".into()),
            right: None,
        }
    }

    #[test]
    fn left_lease_right_key_returns() {
        let l = [(1, "linux-ai", 1)];
        assert_eq!(
            hotkey_action(PeerSide::Right, &layout(), &l),
            HotkeyAction::Return(1)
        );
    }

    #[test]
    fn newest_lease_returns_first() {
        let l = [(1, "linux-ai", 1), (2, "LINUX-AI", 5), (3, "other", 9)];
        assert_eq!(
            hotkey_action(PeerSide::Right, &layout(), &l),
            HotkeyAction::Return(2)
        );
    }

    #[test]
    fn left_lease_left_key_teleports_path() {
        // M7: the teleport path then teleports another window (up to --max-leases).
        let l = [(1, "linux-ai", 1)];
        assert_eq!(
            hotkey_action(PeerSide::Left, &layout(), &l),
            HotkeyAction::Teleport
        );
    }

    #[test]
    fn no_lease_right_key_teleport_path_refused_as_before() {
        assert_eq!(
            hotkey_action(PeerSide::Right, &layout(), &[]),
            HotkeyAction::Teleport
        );
    }

    #[test]
    fn peer_request_maps_to_the_left_arrow_teleport() {
        let side = peer_teleport_gate(false, &layout(), "LINUX-AI", None, true).unwrap();
        assert_eq!(side, PeerSide::Left);
        assert_eq!(side_of_peer_side(side), Side::Left);
        // The same action as the local Win+Shift+Alt+Left press: a teleport, never a return.
        assert_eq!(hotkey_action(side, &layout(), &[]), HotkeyAction::Teleport);
        // A dial label also identifies the peer.
        assert_eq!(
            peer_teleport_gate(false, &layout(), "x", Some("linux-ai"), true),
            Ok(PeerSide::Left)
        );
    }

    #[test]
    fn peer_request_refusals() {
        let l = layout();
        assert!(peer_teleport_gate(false, &l, "stranger", None, true).is_err());
        assert!(peer_teleport_gate(false, &l, "linux-ai", None, false).is_err());
        let off = peer_teleport_gate(true, &l, "linux-ai", None, true).unwrap_err();
        assert!(off.contains("--no-peer-teleport"));
        // M7: a peer that already shows leases may ask again (the cap is applied by pick_peer).
        assert_eq!(
            peer_teleport_gate(false, &l, "linux-ai", None, true),
            Ok(PeerSide::Left)
        );
    }

    use ConnState::{Handshake, Idle, Leased, Retired};

    #[test]
    fn pool_dials_when_no_idle_connection() {
        // Start: nothing yet -> dial.
        assert_eq!(pool_step(&[], 4), PoolStep::Dial);
        // A teleport took the only idle connection -> dial the next one.
        assert_eq!(pool_step(&[(1, Leased)], 4), PoolStep::Dial);
        assert_eq!(
            pool_step(&[(1, Leased), (2, Leased), (3, Retired)], 4),
            PoolStep::Dial
        );
        // One idle connection is enough.
        assert_eq!(pool_step(&[(1, Leased), (2, Idle)], 4), PoolStep::Wait);
        // One dial at a time.
        assert_eq!(pool_step(&[(1, Leased), (2, Handshake)], 4), PoolStep::Wait);
    }

    #[test]
    fn pool_stops_dialling_at_the_cap() {
        let three = [(1, Leased), (2, Leased), (3, Leased)];
        assert_eq!(pool_step(&three, 4), PoolStep::Dial);
        assert_eq!(pool_step(&three, 3), PoolStep::Wait);
        let four = [(1, Leased), (2, Leased), (3, Leased), (4, Leased)];
        assert_eq!(pool_step(&four, 4), PoolStep::Wait);
        // A lease ended (its connection is retired, the viewer closes it): below the cap again.
        let after = [(1, Leased), (2, Retired), (3, Leased), (4, Leased)];
        assert_eq!(pool_step(&after, 4), PoolStep::Dial);
        // --max-leases 1 is the M5 behaviour: one connection, redialled after its lease.
        assert_eq!(pool_step(&[(1, Leased)], 1), PoolStep::Wait);
        assert_eq!(pool_step(&[(1, Retired)], 1), PoolStep::Dial);
        // 0 is treated as 1.
        assert_eq!(pool_step(&[], 0), PoolStep::Dial);
        assert_eq!(pool_step(&[(1, Leased)], 0), PoolStep::Wait);
    }

    #[test]
    fn pool_closes_surplus_idle_connections_keeping_the_newest() {
        // A teleport that failed after its reservation released the connection while the next
        // one had already been dialled: two idle -> close the older.
        assert_eq!(
            pool_step(&[(1, Leased), (5, Idle), (7, Idle)], 4),
            PoolStep::Close(vec![5])
        );
        assert_eq!(
            pool_step(&[(9, Idle), (3, Idle), (4, Idle)], 4),
            PoolStep::Close(vec![3, 4])
        );
        // At the cap an existing idle connection is kept (harmless; it serves the next teleport
        // once a lease returned).
        assert_eq!(
            pool_step(&[(1, Leased), (2, Leased), (3, Idle)], 2),
            PoolStep::Wait
        );
    }

    #[test]
    fn cap_message_names_the_flag() {
        assert_eq!(cap_refusal("linux-ai", 3, 4), None);
        let m = cap_refusal("linux-ai", 4, 4).unwrap();
        assert!(m.contains("--max-leases 4") && m.contains("linux-ai") && m.contains("4"));
        assert!(cap_refusal("linux-ai", 1, 1).is_some());
        assert!(cap_refusal("linux-ai", 0, 0).is_none());
    }

    #[test]
    fn peer_request_rate_limit_is_one_per_second() {
        let t = Instant::now();
        assert!(!peer_rate_limited(None, t));
        assert!(peer_rate_limited(Some(t), t + Duration::from_millis(900)));
        assert!(!peer_rate_limited(Some(t), t + Duration::from_millis(1000)));
    }

    #[test]
    fn drag_teleport_ignores_own_process_and_pip_windows() {
        assert!(skip_drag_teleport_for_own_window(true, Some(9999), 1234));
        assert!(skip_drag_teleport_for_own_window(false, Some(1234), 1234));
        assert!(!skip_drag_teleport_for_own_window(false, Some(9999), 1234));
        assert!(!skip_drag_teleport_for_own_window(false, None, 1234));
    }
}

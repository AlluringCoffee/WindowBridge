//! Encrypted bidirectional audio bridge over WindowBridge mTLS 1.3 QUIC datagrams (v1.5.0).
//!
//! - **Windows**: receives `CH_DESKTOP` PCM datagrams -> native WASAPI Event-Driven render into
//!   GoXLR `System`; on `Control::AudioDemand { mic_active: true }` from Linux, opens GoXLR
//!   `Chat Mic` and transmits encrypted `CH_MIC` datagrams (0% idle CPU & 0 B/s when idle).
//! - **Linux**: dynamically loads `libpulse-simple.so.0` + `libpulse.so.0` via `dlopen` (zero
//!   compile-time linking), captures `Windows_GoXLR.monitor` with 2.0 s silence gating ->
//!   encrypted `CH_DESKTOP` QUIC datagrams, watches `Windows_GoXLR_Mic` demand event-driven ->
//!   sends `Control::AudioDemand`, and lazily plays `CH_MIC` into `Windows_GoXLR_Mic_Sink`.

use bytes::Bytes;
use serde_json::{Value, json};
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tracing::info;
use wb_proto::Control;
use wb_proto::audio::{
    AudioPacket, BYTES_PER_FRAME, CH_DESKTOP, CH_MIC, HEADER_LEN, encode_datagram_into,
};

type ControlSender = Arc<dyn Fn(Control) -> bool + Send + Sync + 'static>;

struct PeerLink {
    conn: quinn::Connection,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    send_ctl: ControlSender,
    conn_id: usize,
}

struct BridgeGlobal {
    enabled: AtomicBool,
    peer: Mutex<Option<PeerLink>>,
    tx_seq: AtomicU16,
    #[cfg(windows)]
    win: wb_win32::audio::WinAudioBridge,
    #[cfg(target_os = "linux")]
    linux: linux_imp::LinuxAudio,
}

static GLOBAL: OnceLock<Arc<BridgeGlobal>> = OnceLock::new();

pub struct AudioPeerGuard {
    conn_id: usize,
}

impl Drop for AudioPeerGuard {
    fn drop(&mut self) {
        let Some(g) = GLOBAL.get() else { return };
        let mut lk = g.peer.lock().unwrap_or_else(|e| e.into_inner());
        if lk.as_ref().is_some_and(|p| p.conn_id == self.conn_id) {
            *lk = None;
            drop(lk);
            #[cfg(windows)]
            g.win.set_mic_demand(false);
        }
    }
}

/// Initialize the audio bridge once at agent startup.
pub fn init(enabled: bool) {
    if !enabled {
        info!("encrypted audio bridge disabled");
        return;
    }
    let g = GLOBAL.get_or_init(|| {
        #[cfg(windows)]
        let win = wb_win32::audio::WinAudioBridge::start();
        #[cfg(target_os = "linux")]
        let linux = linux_imp::LinuxAudio::start();

        let arc = Arc::new(BridgeGlobal {
            enabled: AtomicBool::new(true),
            peer: Mutex::new(None),
            tx_seq: AtomicU16::new(0),
            #[cfg(windows)]
            win,
            #[cfg(target_os = "linux")]
            linux,
        });

        #[cfg(windows)]
        {
            let weak = Arc::downgrade(&arc);
            arc.win.set_mic_sender(Some(Arc::new(move |pcm: &[u8]| {
                if let Some(g) = weak.upgrade() {
                    send_audio_pcm(&g, CH_MIC, pcm);
                }
            })));
        }

        #[cfg(target_os = "linux")]
        {
            let weak = Arc::downgrade(&arc);
            arc.linux.set_callbacks(
                Arc::new(move |pcm: &[u8]| {
                    if let Some(g) = weak.upgrade() {
                        send_audio_pcm(&g, CH_DESKTOP, pcm);
                    }
                }),
                {
                    let weak2 = Arc::downgrade(&arc);
                    Arc::new(move |mic_active: bool| {
                        if let Some(g) = weak2.upgrade() {
                            let ctl = g
                                .peer
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .as_ref()
                                .map(|p| p.send_ctl.clone());
                            if let Some(f) = ctl {
                                let _ = f(Control::AudioDemand { mic_active });
                            }
                        }
                    })
                },
            );
        }

        info!("encrypted QUIC audio bridge initialized");
        arc
    });
    g.enabled.store(true, Ordering::Release);
}

pub fn is_enabled() -> bool {
    GLOBAL
        .get()
        .is_some_and(|g| g.enabled.load(Ordering::Acquire))
}

/// Attach an authenticated peer that advertised `Capabilities::AUDIO_BRIDGE`.
pub fn attach_peer(conn: quinn::Connection, send_ctl: ControlSender) -> Option<AudioPeerGuard> {
    let g = GLOBAL.get()?;
    if !g.enabled.load(Ordering::Acquire) {
        return None;
    }
    let conn_id = conn.stable_id();
    {
        let mut lk = g.peer.lock().unwrap_or_else(|e| e.into_inner());
        *lk = Some(PeerLink {
            conn,
            send_ctl: send_ctl.clone(),
            conn_id,
        });
    }
    #[cfg(target_os = "linux")]
    {
        let active = g.linux.mic_active();
        let _ = send_ctl(Control::AudioDemand { mic_active: active });
    }
    Some(AudioPeerGuard { conn_id })
}

/// Handle an incoming decoded audio datagram on either platform.
pub fn on_datagram(pkt: AudioPacket<'_>) {
    let Some(g) = GLOBAL.get() else { return };
    #[cfg(windows)]
    if pkt.channel == CH_DESKTOP {
        g.win.push_desktop_pcm(pkt.pcm);
    }
    #[cfg(target_os = "linux")]
    if pkt.channel == CH_MIC {
        g.linux.push_mic_pcm(pkt.pcm);
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    let _ = (g, pkt);
}

/// Windows: update on-demand microphone capture state requested by Linux.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn set_mic_demand(active: bool) {
    #[cfg(windows)]
    if let Some(g) = GLOBAL.get() {
        g.win.set_mic_demand(active);
    }
    #[cfg(not(windows))]
    let _ = active;
}

fn send_audio_pcm(g: &BridgeGlobal, channel: u8, pcm: &[u8]) {
    let conn = {
        let lk = g.peer.lock().unwrap_or_else(|e| e.into_inner());
        lk.as_ref().map(|p| p.conn.clone())
    };
    let Some(conn) = conn else { return };
    let max_dgram = conn.max_datagram_size().unwrap_or(1200);
    let max_pcm = max_dgram.saturating_sub(HEADER_LEN) & !(BYTES_PER_FRAME - 1);
    if max_pcm < BYTES_PER_FRAME {
        return;
    }
    let mut buf = Vec::with_capacity(HEADER_LEN + pcm.len().min(max_pcm));
    for chunk in pcm.chunks(max_pcm) {
        let seq = g.tx_seq.fetch_add(1, Ordering::Relaxed);
        if encode_datagram_into(&mut buf, channel, 0, seq, chunk) {
            let _ = conn.send_datagram(Bytes::copy_from_slice(&buf));
        }
    }
}

pub fn status_json() -> Value {
    let Some(g) = GLOBAL.get() else {
        return json!({ "enabled": false });
    };
    let peer_attached = g.peer.lock().unwrap_or_else(|e| e.into_inner()).is_some();
    #[cfg(windows)]
    {
        let st = g.win.stats();
        json!({
            "enabled": true,
            "encrypted": true,
            "peer_attached": peer_attached,
            "output_device": st.output_device,
            "output_rank": st.output_rank,
            "input_device": st.input_device,
            "input_rank": st.input_rank,
            "packets_rx": st.packets_rx,
            "packets_tx": st.packets_tx,
            "underruns": st.underruns,
            "hard_trims": st.hard_trims,
            "buffer_ms": st.buffer_ms,
            "primed": st.primed,
            "stream_live": st.stream_live,
            "mic_active": st.mic_active,
        })
    }
    #[cfg(target_os = "linux")]
    {
        g.linux.status_json(peer_attached)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        json!({ "enabled": false, "peer_attached": peer_attached })
    }
}

/// Resolved Linux PipeWire/PulseAudio device names for the encrypted audio bridge.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinuxAudioNames {
    pub sink_monitor: String,
    pub mic_sink: String,
    pub mic_source: String,
    pub auto_virtual: bool,
}

/// Pure device-name resolver for Linux audio (works out-of-the-box on any PipeWire/PulseAudio
/// desktop while preserving existing `Windows_GoXLR` setups and explicit `WB_AUDIO_*` overrides).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn resolve_linux_audio_names(
    env_sink: Option<&str>,
    env_mic_sink: Option<&str>,
    env_mic_src: Option<&str>,
    existing_sources: &[&str],
    default_sink: Option<&str>,
) -> LinuxAudioNames {
    fn clean(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|s| !s.is_empty())
    }
    if let Some(sink) = clean(env_sink) {
        return LinuxAudioNames {
            sink_monitor: sink.to_string(),
            mic_sink: clean(env_mic_sink)
                .unwrap_or("Windows_GoXLR_Mic_Sink")
                .to_string(),
            mic_source: clean(env_mic_src)
                .unwrap_or("Windows_GoXLR_Mic")
                .to_string(),
            auto_virtual: false,
        };
    }
    if existing_sources.contains(&"Windows_GoXLR.monitor") {
        return LinuxAudioNames {
            sink_monitor: "Windows_GoXLR.monitor".to_string(),
            mic_sink: clean(env_mic_sink)
                .unwrap_or("Windows_GoXLR_Mic_Sink")
                .to_string(),
            mic_source: clean(env_mic_src)
                .unwrap_or("Windows_GoXLR_Mic")
                .to_string(),
            auto_virtual: false,
        };
    }
    if existing_sources.contains(&"WindowBridge_Speaker.monitor") || default_sink.is_none() {
        return LinuxAudioNames {
            sink_monitor: "WindowBridge_Speaker.monitor".to_string(),
            mic_sink: clean(env_mic_sink)
                .unwrap_or("WindowBridge_Mic_Sink")
                .to_string(),
            mic_source: clean(env_mic_src).unwrap_or("WindowBridge_Mic").to_string(),
            auto_virtual: true,
        };
    }
    let fallback_monitor = format!("{}.monitor", default_sink.unwrap().trim());
    LinuxAudioNames {
        sink_monitor: fallback_monitor,
        mic_sink: clean(env_mic_sink)
            .unwrap_or("WindowBridge_Mic_Sink")
            .to_string(),
        mic_source: clean(env_mic_src).unwrap_or("WindowBridge_Mic").to_string(),
        auto_virtual: true,
    }
}

#[cfg(target_os = "linux")]
mod linux_imp {
    use super::*;
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::ptr;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use tracing::warn;
    use wb_proto::audio::{BYTES_PER_FRAME, CHANNELS, SAMPLE_RATE};

    const PA_STREAM_PLAYBACK: c_int = 1;
    const PA_STREAM_RECORD: c_int = 2;
    const PA_SAMPLE_S16LE: c_int = 3;
    const PA_CONTEXT_READY: c_int = 4;
    const PA_CONTEXT_FAILED: c_int = 5;
    const PA_CONTEXT_TERMINATED: c_int = 6;
    const PA_SUBSCRIPTION_MASK_SOURCE: u32 = 0x0002;
    const PA_SUBSCRIPTION_MASK_SOURCE_OUTPUT: u32 = 0x0008;

    const CHUNK_BYTES: usize = 240 * BYTES_PER_FRAME; // 5.0 ms = 960 bytes
    const SILENCE_LIMIT: usize = 400; // 2.0 s of pure zeros -> standby

    #[repr(C)]
    struct PaSampleSpec {
        format: c_int,
        rate: u32,
        channels: u8,
    }

    #[repr(C)]
    struct PaBufferAttr {
        maxlength: u32,
        tlength: u32,
        prebuf: u32,
        minreq: u32,
        fragsize: u32,
    }

    type PaSimpleNewFn = unsafe extern "C" fn(
        server: *const c_char,
        name: *const c_char,
        dir: c_int,
        dev: *const c_char,
        stream_name: *const c_char,
        ss: *const PaSampleSpec,
        map: *const c_void,
        attr: *const PaBufferAttr,
        error: *mut c_int,
    ) -> *mut c_void;
    type PaSimpleReadFn = unsafe extern "C" fn(
        s: *mut c_void,
        data: *mut c_void,
        bytes: usize,
        error: *mut c_int,
    ) -> c_int;
    type PaSimpleWriteFn = unsafe extern "C" fn(
        s: *mut c_void,
        data: *const c_void,
        bytes: usize,
        error: *mut c_int,
    ) -> c_int;
    type PaSimpleFreeFn = unsafe extern "C" fn(s: *mut c_void);

    struct PaSimpleApi {
        new: PaSimpleNewFn,
        read: PaSimpleReadFn,
        write: PaSimpleWriteFn,
        free: PaSimpleFreeFn,
    }

    impl PaSimpleApi {
        fn load() -> Option<Self> {
            unsafe {
                let lib = libc::dlopen(
                    c"libpulse-simple.so.0".as_ptr(),
                    libc::RTLD_LAZY | libc::RTLD_LOCAL,
                );
                if lib.is_null() {
                    return None;
                }
                let sym = |name: &CStr| -> Option<*mut c_void> {
                    let p = libc::dlsym(lib, name.as_ptr());
                    if p.is_null() { None } else { Some(p) }
                };
                Some(Self {
                    new: std::mem::transmute::<*mut c_void, PaSimpleNewFn>(sym(c"pa_simple_new")?),
                    read: std::mem::transmute::<*mut c_void, PaSimpleReadFn>(sym(
                        c"pa_simple_read",
                    )?),
                    write: std::mem::transmute::<*mut c_void, PaSimpleWriteFn>(sym(
                        c"pa_simple_write",
                    )?),
                    free: std::mem::transmute::<*mut c_void, PaSimpleFreeFn>(sym(
                        c"pa_simple_free",
                    )?),
                })
            }
        }
    }

    type PcmCb = Arc<dyn Fn(&[u8]) + Send + Sync + 'static>;
    type DemandCb = Arc<dyn Fn(bool) + Send + Sync + 'static>;

    struct Inner {
        running: AtomicBool,
        mic_active: AtomicBool,
        packets_tx: AtomicU64,
        packets_rx: AtomicU64,
        standby: AtomicBool,
        sink_monitor: String,
        mic_sink: String,
        mic_source: String,
        pcm_cb: Mutex<Option<PcmCb>>,
        demand_cb: Mutex<Option<DemandCb>>,
        mic_tx: mpsc::SyncSender<Vec<u8>>,
    }

    pub struct LinuxAudio {
        inner: Arc<Inner>,
    }

    impl LinuxAudio {
        pub fn start() -> Self {
            let env_sink = std::env::var("WB_AUDIO_SINK").ok();
            let env_mic_sink = std::env::var("WB_AUDIO_MIC_SINK").ok();
            let env_mic_src = std::env::var("WB_AUDIO_MIC_SOURCE").ok();
            let mut existing = list_pactl_names("sources");
            let mut names = {
                let refs: Vec<&str> = existing.iter().map(String::as_str).collect();
                resolve_linux_audio_names(
                    env_sink.as_deref(),
                    env_mic_sink.as_deref(),
                    env_mic_src.as_deref(),
                    &refs,
                    None,
                )
            };
            if names.auto_virtual {
                ensure_linux_virtual_audio();
                existing = list_pactl_names("sources");
                if !existing.iter().any(|s| s == &names.sink_monitor) {
                    let def_sink = default_pactl_sink();
                    let refs: Vec<&str> = existing.iter().map(String::as_str).collect();
                    names = resolve_linux_audio_names(
                        env_sink.as_deref(),
                        env_mic_sink.as_deref(),
                        env_mic_src.as_deref(),
                        &refs,
                        def_sink.as_deref(),
                    );
                }
            }
            let sink_monitor = names.sink_monitor;
            let mic_sink = names.mic_sink;
            let mic_source = names.mic_source;
            let (mic_tx, mic_rx) = mpsc::sync_channel::<Vec<u8>>(64);
            let inner = Arc::new(Inner {
                running: AtomicBool::new(true),
                mic_active: AtomicBool::new(false),
                packets_tx: AtomicU64::new(0),
                packets_rx: AtomicU64::new(0),
                standby: AtomicBool::new(true),
                sink_monitor,
                mic_sink,
                mic_source,
                pcm_cb: Mutex::new(None),
                demand_cb: Mutex::new(None),
                mic_tx,
            });

            let i1 = inner.clone();
            let _ = std::thread::Builder::new()
                .name("wb-audio-cap".into())
                .spawn(move || desktop_capture_loop(i1));

            let i2 = inner.clone();
            let _ = std::thread::Builder::new()
                .name("wb-audio-mic-play".into())
                .spawn(move || mic_playback_loop(i2, mic_rx));

            let i3 = inner.clone();
            let _ = std::thread::Builder::new()
                .name("wb-audio-demand".into())
                .spawn(move || mic_demand_loop(i3));

            Self { inner }
        }

        pub fn set_callbacks(&self, pcm_cb: PcmCb, demand_cb: DemandCb) {
            *self.inner.pcm_cb.lock().unwrap_or_else(|e| e.into_inner()) = Some(pcm_cb);
            *self
                .inner
                .demand_cb
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(demand_cb);
        }

        pub fn mic_active(&self) -> bool {
            self.inner.mic_active.load(Ordering::Acquire)
        }

        pub fn push_mic_pcm(&self, pcm: &[u8]) {
            self.inner.packets_rx.fetch_add(1, Ordering::Relaxed);
            let _ = self.inner.mic_tx.try_send(pcm.to_vec());
        }

        pub fn status_json(&self, peer_attached: bool) -> Value {
            json!({
                "enabled": true,
                "encrypted": true,
                "peer_attached": peer_attached,
                "capture_source": self.inner.sink_monitor,
                "mic_sink": self.inner.mic_sink,
                "mic_source": self.inner.mic_source,
                "packets_tx": self.inner.packets_tx.load(Ordering::Relaxed),
                "packets_rx": self.inner.packets_rx.load(Ordering::Relaxed),
                "standby": self.inner.standby.load(Ordering::Relaxed),
                "mic_active": self.inner.mic_active.load(Ordering::Acquire),
            })
        }
    }

    fn list_pactl_names(kind: &str) -> Vec<String> {
        let Ok(out) = std::process::Command::new("pactl")
            .args(["list", "short", kind])
            .output()
        else {
            return Vec::new();
        };
        if !out.status.success() {
            return Vec::new();
        }
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.split('\t').nth(1).map(str::to_string))
            .collect()
    }

    fn default_pactl_sink() -> Option<String> {
        let out = std::process::Command::new("pactl")
            .args(["get-default-sink"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    }

    /// Idempotently create PipeWire/PulseAudio virtual devices (`WindowBridge_Speaker` and
    /// `WindowBridge_Mic`) on any stock Linux desktop so zero manual configuration is needed.
    fn ensure_linux_virtual_audio() {
        let sinks = list_pactl_names("sinks");
        if !sinks.iter().any(|s| s == "WindowBridge_Speaker") {
            let _ = std::process::Command::new("pactl")
                .args([
                    "load-module",
                    "module-null-sink",
                    "sink_name=WindowBridge_Speaker",
                    "sink_properties=device.description=WindowBridge_Speaker",
                ])
                .output();
        }
        if !sinks.iter().any(|s| s == "WindowBridge_Mic_Sink") {
            let _ = std::process::Command::new("pactl")
                .args([
                    "load-module",
                    "module-null-sink",
                    "sink_name=WindowBridge_Mic_Sink",
                    "sink_properties=device.description=WindowBridge_Mic_Sink",
                ])
                .output();
        }
        let sources = list_pactl_names("sources");
        if !sources.iter().any(|s| s == "WindowBridge_Mic") {
            let _ = std::process::Command::new("pactl")
                .args([
                    "load-module",
                    "module-remap-source",
                    "master=WindowBridge_Mic_Sink.monitor",
                    "source_name=WindowBridge_Mic",
                    "source_properties=device.description=WindowBridge_Microphone",
                ])
                .output();
        }
    }

    fn source_exists(name: &str) -> bool {
        let Ok(out) = std::process::Command::new("pactl")
            .args(["list", "short", "sources"])
            .output()
        else {
            return false;
        };
        if !out.status.success() {
            return false;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .any(|l| l.split('\t').nth(1).is_some_and(|col| col == name))
    }

    fn is_source_running(name: &str) -> bool {
        let Ok(out) = std::process::Command::new("pactl")
            .args(["list", "short", "sources"])
            .output()
        else {
            return false;
        };
        if !out.status.success() {
            return false;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines().any(|l| {
            let mut parts = l.split('\t');
            let col_name = parts.nth(1);
            let last = l.split('\t').next_back();
            col_name == Some(name) && last == Some("RUNNING")
        })
    }

    fn desktop_capture_loop(inner: Arc<Inner>) {
        let Some(api) = PaSimpleApi::load() else {
            warn!("libpulse-simple.so.0 not available; Linux audio capture disabled");
            return;
        };
        let ss = PaSampleSpec {
            format: PA_SAMPLE_S16LE,
            rate: SAMPLE_RATE,
            channels: CHANNELS as u8,
        };
        let attr = PaBufferAttr {
            maxlength: u32::MAX,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: CHUNK_BYTES as u32,
        };
        let dev_c = CString::new(inner.sink_monitor.as_str()).unwrap_or_default();
        let mut buf = [0u8; CHUNK_BYTES];
        let zero = [0u8; CHUNK_BYTES];

        while inner.running.load(Ordering::Acquire) {
            if !source_exists(&inner.sink_monitor) {
                std::thread::sleep(Duration::from_secs(3));
                continue;
            }
            let mut err: c_int = 0;
            let handle = unsafe {
                (api.new)(
                    ptr::null(),
                    c"WindowBridge".as_ptr(),
                    PA_STREAM_RECORD,
                    dev_c.as_ptr(),
                    c"Desktop Audio".as_ptr(),
                    &ss,
                    ptr::null(),
                    &attr,
                    &mut err,
                )
            };
            if handle.is_null() {
                warn!(err, dev = %inner.sink_monitor, "pa_simple_new(record) failed");
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            info!(dev = %inner.sink_monitor, "Linux encrypted desktop audio capture started");
            let mut zero_chunks = 0usize;

            while inner.running.load(Ordering::Acquire) {
                let rc =
                    unsafe { (api.read)(handle, buf.as_mut_ptr().cast(), CHUNK_BYTES, &mut err) };
                if rc < 0 {
                    warn!(err, "pa_simple_read failed; reopening");
                    break;
                }
                if buf == zero {
                    zero_chunks = zero_chunks.saturating_add(1);
                    if zero_chunks > SILENCE_LIMIT {
                        inner.standby.store(true, Ordering::Relaxed);
                        continue;
                    }
                } else {
                    zero_chunks = 0;
                    inner.standby.store(false, Ordering::Relaxed);
                }
                let cb = inner
                    .pcm_cb
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(f) = cb {
                    f(&buf);
                    inner.packets_tx.fetch_add(1, Ordering::Relaxed);
                }
            }
            unsafe {
                (api.free)(handle);
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn mic_playback_loop(inner: Arc<Inner>, rx: mpsc::Receiver<Vec<u8>>) {
        let Some(api) = PaSimpleApi::load() else {
            return;
        };
        let ss = PaSampleSpec {
            format: PA_SAMPLE_S16LE,
            rate: SAMPLE_RATE,
            channels: CHANNELS as u8,
        };
        let attr = PaBufferAttr {
            maxlength: (SAMPLE_RATE as usize * BYTES_PER_FRAME / 10) as u32,
            tlength: (CHUNK_BYTES * 4) as u32,
            prebuf: u32::MAX,
            minreq: CHUNK_BYTES as u32,
            fragsize: u32::MAX,
        };
        let dev_c = CString::new(inner.mic_sink.as_str()).unwrap_or_default();
        let mut handle: *mut c_void = ptr::null_mut();
        let mut last_write = Instant::now();

        while inner.running.load(Ordering::Acquire) {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(pcm) => {
                    if !inner.mic_active.load(Ordering::Acquire) {
                        continue;
                    }
                    if handle.is_null() {
                        let mut err: c_int = 0;
                        handle = unsafe {
                            (api.new)(
                                ptr::null(),
                                c"WindowBridge".as_ptr(),
                                PA_STREAM_PLAYBACK,
                                dev_c.as_ptr(),
                                c"GoXLR Mic".as_ptr(),
                                &ss,
                                ptr::null(),
                                &attr,
                                &mut err,
                            )
                        };
                        if handle.is_null() {
                            warn!(err, dev = %inner.mic_sink, "pa_simple_new(playback) failed");
                            continue;
                        }
                    }
                    let mut err: c_int = 0;
                    let rc =
                        unsafe { (api.write)(handle, pcm.as_ptr().cast(), pcm.len(), &mut err) };
                    if rc < 0 {
                        unsafe {
                            (api.free)(handle);
                        }
                        handle = ptr::null_mut();
                    } else {
                        last_write = Instant::now();
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !handle.is_null()
                        && (!inner.mic_active.load(Ordering::Acquire)
                            || last_write.elapsed() >= Duration::from_millis(1500))
                    {
                        unsafe {
                            (api.free)(handle);
                        }
                        handle = ptr::null_mut();
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if !handle.is_null() {
            unsafe {
                (api.free)(handle);
            }
        }
    }

    fn mic_demand_loop(inner: Arc<Inner>) {
        // Event-driven PipeWire/Pulse subscription via libpulse.so.0 (0% idle CPU).
        struct CbState {
            dirty: AtomicBool,
            ready: AtomicBool,
            dead: AtomicBool,
        }
        unsafe extern "C" fn on_state(ctx: *mut c_void, userdata: *mut c_void) {
            type GetStateFn = unsafe extern "C" fn(*mut c_void) -> c_int;
            // SAFETY: userdata points to a pinned `(CbState, GetStateFn)` for the duration of the mainloop.
            unsafe {
                let pair = &*(userdata as *const (CbState, GetStateFn));
                let st = (pair.1)(ctx);
                if st == PA_CONTEXT_READY {
                    pair.0.ready.store(true, Ordering::Release);
                    pair.0.dirty.store(true, Ordering::Release);
                } else if st == PA_CONTEXT_FAILED || st == PA_CONTEXT_TERMINATED {
                    pair.0.dead.store(true, Ordering::Release);
                }
            }
        }
        unsafe extern "C" fn on_event(
            _ctx: *mut c_void,
            _t: u32,
            _idx: u32,
            userdata: *mut c_void,
        ) {
            unsafe {
                let pair =
                    &*(userdata as *const (CbState, unsafe extern "C" fn(*mut c_void) -> c_int));
                pair.0.dirty.store(true, Ordering::Release);
            }
        }

        let update_demand = |inner: &Inner| {
            let now_active = is_source_running(&inner.mic_source);
            let prev = inner.mic_active.swap(now_active, Ordering::AcqRel);
            if prev != now_active {
                info!(mic_active = now_active, source = %inner.mic_source, "virtual mic demand changed");
                let cb = inner
                    .demand_cb
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(f) = cb {
                    f(now_active);
                }
            }
        };

        let lib = unsafe {
            libc::dlopen(
                c"libpulse.so.0".as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_LOCAL,
            )
        };
        if lib.is_null() {
            // Fallback polling if libpulse.so.0 is missing
            while inner.running.load(Ordering::Acquire) {
                update_demand(&inner);
                std::thread::sleep(Duration::from_secs(1));
            }
            return;
        }

        type MlNew = unsafe extern "C" fn() -> *mut c_void;
        type MlGetApi = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
        type MlPrep = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
        type MlPoll = unsafe extern "C" fn(*mut c_void) -> c_int;
        type MlDisp = unsafe extern "C" fn(*mut c_void) -> c_int;
        type MlFree = unsafe extern "C" fn(*mut c_void);
        type CtxNew = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
        type CtxConn =
            unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *const c_void) -> c_int;
        type CtxGetState = unsafe extern "C" fn(*mut c_void) -> c_int;
        type CtxSetStateCb = unsafe extern "C" fn(
            *mut c_void,
            unsafe extern "C" fn(*mut c_void, *mut c_void),
            *mut c_void,
        );
        type CtxSetSubCb = unsafe extern "C" fn(
            *mut c_void,
            unsafe extern "C" fn(*mut c_void, u32, u32, *mut c_void),
            *mut c_void,
        );
        type CtxSub =
            unsafe extern "C" fn(*mut c_void, u32, *const c_void, *mut c_void) -> *mut c_void;
        type OpUnref = unsafe extern "C" fn(*mut c_void);
        type CtxDisc = unsafe extern "C" fn(*mut c_void);
        type CtxUnref = unsafe extern "C" fn(*mut c_void);

        let load_sym = |n: &CStr| unsafe { libc::dlsym(lib, n.as_ptr()) };
        let (
            ml_new,
            ml_api,
            ml_prep,
            ml_poll,
            ml_disp,
            ml_free,
            ctx_new,
            ctx_conn,
            ctx_state,
            ctx_set_state,
            ctx_set_sub,
            ctx_sub,
            op_unref,
            ctx_disc,
            ctx_unref,
        ) = unsafe {
            let p1 = load_sym(c"pa_mainloop_new");
            let p2 = load_sym(c"pa_mainloop_get_api");
            let p3 = load_sym(c"pa_mainloop_prepare");
            let p4 = load_sym(c"pa_mainloop_poll");
            let p5 = load_sym(c"pa_mainloop_dispatch");
            let p6 = load_sym(c"pa_mainloop_free");
            let p7 = load_sym(c"pa_context_new");
            let p8 = load_sym(c"pa_context_connect");
            let p9 = load_sym(c"pa_context_get_state");
            let p10 = load_sym(c"pa_context_set_state_callback");
            let p11 = load_sym(c"pa_context_set_subscribe_callback");
            let p12 = load_sym(c"pa_context_subscribe");
            let p13 = load_sym(c"pa_operation_unref");
            let p14 = load_sym(c"pa_context_disconnect");
            let p15 = load_sym(c"pa_context_unref");
            if [
                p1, p2, p3, p4, p5, p6, p7, p8, p9, p10, p11, p12, p13, p14, p15,
            ]
            .iter()
            .any(|p| p.is_null())
            {
                while inner.running.load(Ordering::Acquire) {
                    update_demand(&inner);
                    std::thread::sleep(Duration::from_secs(1));
                }
                return;
            }
            (
                std::mem::transmute::<*mut c_void, MlNew>(p1),
                std::mem::transmute::<*mut c_void, MlGetApi>(p2),
                std::mem::transmute::<*mut c_void, MlPrep>(p3),
                std::mem::transmute::<*mut c_void, MlPoll>(p4),
                std::mem::transmute::<*mut c_void, MlDisp>(p5),
                std::mem::transmute::<*mut c_void, MlFree>(p6),
                std::mem::transmute::<*mut c_void, CtxNew>(p7),
                std::mem::transmute::<*mut c_void, CtxConn>(p8),
                std::mem::transmute::<*mut c_void, CtxGetState>(p9),
                std::mem::transmute::<*mut c_void, CtxSetStateCb>(p10),
                std::mem::transmute::<*mut c_void, CtxSetSubCb>(p11),
                std::mem::transmute::<*mut c_void, CtxSub>(p12),
                std::mem::transmute::<*mut c_void, OpUnref>(p13),
                std::mem::transmute::<*mut c_void, CtxDisc>(p14),
                std::mem::transmute::<*mut c_void, CtxUnref>(p15),
            )
        };

        while inner.running.load(Ordering::Acquire) {
            let cb_state = Box::new((
                CbState {
                    dirty: AtomicBool::new(false),
                    ready: AtomicBool::new(false),
                    dead: AtomicBool::new(false),
                },
                ctx_state,
            ));
            let ud = (&*cb_state as *const (CbState, CtxGetState)) as *mut c_void;
            unsafe {
                let ml = ml_new();
                if ml.is_null() {
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }
                let api = ml_api(ml);
                let ctx = ctx_new(api, c"WindowBridge-Demand".as_ptr());
                if ctx.is_null() {
                    ml_free(ml);
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }
                ctx_set_state(ctx, on_state, ud);
                ctx_set_sub(ctx, on_event, ud);
                if ctx_conn(ctx, ptr::null(), 0, ptr::null()) < 0 {
                    ctx_unref(ctx);
                    ml_free(ml);
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }
                let mut subscribed = false;
                while inner.running.load(Ordering::Acquire)
                    && !cb_state.0.dead.load(Ordering::Acquire)
                {
                    if ml_prep(ml, 500_000) < 0 || ml_poll(ml) < 0 || ml_disp(ml) < 0 {
                        break;
                    }
                    if !subscribed && cb_state.0.ready.load(Ordering::Acquire) {
                        let op = ctx_sub(
                            ctx,
                            PA_SUBSCRIPTION_MASK_SOURCE | PA_SUBSCRIPTION_MASK_SOURCE_OUTPUT,
                            ptr::null(),
                            ptr::null_mut(),
                        );
                        if !op.is_null() {
                            op_unref(op);
                        }
                        subscribed = true;
                    }
                    if cb_state.0.dirty.swap(false, Ordering::AcqRel) {
                        update_demand(&inner);
                    }
                }
                ctx_disc(ctx);
                ctx_unref(ctx);
                ml_free(ml);
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_audio_names_respect_env_override() {
        let n = resolve_linux_audio_names(
            Some("MySink.monitor"),
            Some("MyMicSink"),
            Some("MyMic"),
            &["Windows_GoXLR.monitor"],
            Some("alsa_output.pci"),
        );
        assert_eq!(n.sink_monitor, "MySink.monitor");
        assert_eq!(n.mic_sink, "MyMicSink");
        assert_eq!(n.mic_source, "MyMic");
        assert!(!n.auto_virtual);
    }

    #[test]
    fn linux_audio_names_preserve_goxlr_when_present() {
        let n = resolve_linux_audio_names(None, None, None, &["Windows_GoXLR.monitor"], None);
        assert_eq!(n.sink_monitor, "Windows_GoXLR.monitor");
        assert_eq!(n.mic_sink, "Windows_GoXLR_Mic_Sink");
        assert_eq!(n.mic_source, "Windows_GoXLR_Mic");
        assert!(!n.auto_virtual);
    }

    #[test]
    fn linux_audio_names_auto_virtual_on_stock_linux() {
        let n = resolve_linux_audio_names(None, None, None, &["alsa_output.monitor"], None);
        assert_eq!(n.sink_monitor, "WindowBridge_Speaker.monitor");
        assert_eq!(n.mic_sink, "WindowBridge_Mic_Sink");
        assert_eq!(n.mic_source, "WindowBridge_Mic");
        assert!(n.auto_virtual);
    }

    #[test]
    fn linux_audio_names_fallback_to_default_sink_monitor() {
        let n = resolve_linux_audio_names(
            None,
            None,
            None,
            &["alsa_output.pci.monitor"],
            Some("alsa_output.pci"),
        );
        assert_eq!(n.sink_monitor, "alsa_output.pci.monitor");
        assert!(n.auto_virtual);
    }
}

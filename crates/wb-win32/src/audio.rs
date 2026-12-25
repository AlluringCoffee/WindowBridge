//! Native Windows CoreAudio WASAPI audio bridge (v1.5.0).
//!
//! - Render thread: receives 48 kHz 16-bit stereo PCM from Linux via a lock-free SPSC ring buffer,
//!   applies smooth fractional ASRC linear resampling (±400 ppm max) for zero-click clock-drift
//!   tracking, and renders into the preferred GoXLR endpoint (`System (TC-HELICON GoXLR)`, resilient
//!   to Windows USB `(2- ` / `(3- ` re-enumeration prefixes) in WASAPI Shared Event-Driven Auto-Convert
//!   mode with MMCSS `"Pro Audio"` real-time priority.
//! - Capture thread: sleeps at 0% CPU with closed `IAudioClient` until Linux signals active microphone
//!   demand (`set_mic_demand(true)`), then captures `Chat Mic (TC-HELICON GoXLR)` in 5.0 ms (240-frame)
//!   chunks and invokes the sender callback.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use wb_proto::audio::{BYTES_PER_FRAME, CHANNELS, SAMPLE_RATE};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, EDataFlow, IAudioCaptureClient,
    IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    WAVE_FORMAT_PCM, WAVEFORMATEX, eCapture, eCommunications, eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, STGM_READ,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
    WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::core::{PCWSTR, s, w};

const RING_CAP: usize = 16_384; // power of two (~341 ms @ 48 kHz)
const RING_MASK: usize = RING_CAP - 1;
const TARGET_FRAMES: f64 = 1440.0; // 30.0 ms
const PREBUFFER_FRAMES: usize = 1200; // 25.0 ms
const LOW_DEADBAND: f64 = 960.0; // 20.0 ms
const HIGH_DEADBAND: f64 = 2160.0; // 45.0 ms
const MAX_BUFFER_FRAMES: usize = 4320; // 90.0 ms hard ceiling
const MAX_ASRC_DELTA: f64 = 0.0004; // ±400 ppm max pitch shift (inaudible)
const MIC_CHUNK_FRAMES: usize = 240; // 5.0 ms = 960 bytes

const DEFAULT_OUT_PREF: &[&str] = &[
    "System (TC-HELICON GoXLR)",
    "Music (TC-HELICON GoXLR)",
    "Game (TC-HELICON GoXLR)",
];
const DEFAULT_IN_PREF: &[&str] = &[
    "Chat Mic (TC-HELICON GoXLR)",
    "Stream Mix 1 (TC-HELICON GoXLR)",
    "Broadcast Stream Mix (TC-HELICON GoXLR)",
];

/// Strip Windows USB re-enumeration numeric prefixes inside parentheses, e.g.
/// `"System (2- TC-HELICON GoXLR)"` -> `"system (tc-helicon goxlr)"`.
pub fn normalize_audio_name(name: &str) -> String {
    let lower = name.trim().to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = String::with_capacity(lower.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'(' {
            out.push('(');
            i += 1;
            let save = i;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let d0 = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i > d0 && i < bytes.len() && bytes[i] == b'-' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
            } else {
                i = save;
            }
        } else {
            // Safe UTF-8 char step
            let ch = lower[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Compute fractional ASRC step size given EMA buffer fill (pure, unit-tested).
pub fn asrc_step(avg_fill: f64) -> f64 {
    if avg_fill > HIGH_DEADBAND {
        let excess = (avg_fill - HIGH_DEADBAND) / (MAX_BUFFER_FRAMES as f64 - HIGH_DEADBAND);
        1.0 + (excess.clamp(0.0, 1.0) * MAX_ASRC_DELTA)
    } else if avg_fill < LOW_DEADBAND {
        let deficit = (LOW_DEADBAND - avg_fill) / LOW_DEADBAND;
        1.0 - (deficit.clamp(0.0, 1.0) * MAX_ASRC_DELTA)
    } else {
        1.0
    }
}

/// Lock-free single-producer / single-consumer stereo `i16` ring buffer.
pub struct SpscRing {
    buf: Box<[std::cell::UnsafeCell<[i16; 2]>]>,
    r_pos: AtomicUsize,
    w_pos: AtomicUsize,
    hard_trims: AtomicU64,
}

// SAFETY: only one producer calls `push_pcm` (network datagram reader) and only one consumer calls
// `pop_frame`/`peek_frame` (WASAPI render thread); indices are synchronized with Acquire/Release.
unsafe impl Sync for SpscRing {}
unsafe impl Send for SpscRing {}

impl SpscRing {
    pub fn new() -> Self {
        let mut v = Vec::with_capacity(RING_CAP);
        for _ in 0..RING_CAP {
            v.push(std::cell::UnsafeCell::new([0i16; 2]));
        }
        Self {
            buf: v.into_boxed_slice(),
            r_pos: AtomicUsize::new(0),
            w_pos: AtomicUsize::new(0),
            hard_trims: AtomicU64::new(0),
        }
    }

    pub fn len(&self) -> usize {
        let w = self.w_pos.load(Ordering::Acquire);
        let r = self.r_pos.load(Ordering::Acquire);
        w.wrapping_sub(r)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn hard_trims(&self) -> u64 {
        self.hard_trims.load(Ordering::Relaxed)
    }

    /// Push stereo `s16le` PCM bytes into the ring. If the ring exceeds `MAX_BUFFER_FRAMES`,
    /// skips oldest frames back to `TARGET_FRAMES` (counting a hard trim).
    pub fn push_pcm(&self, pcm: &[u8]) -> usize {
        let n_frames = pcm.len() / BYTES_PER_FRAME;
        if n_frames == 0 {
            return 0;
        }
        let mut w = self.w_pos.load(Ordering::Relaxed);
        let r = self.r_pos.load(Ordering::Acquire);
        let avail_space = RING_CAP.saturating_sub(w.wrapping_sub(r));
        let take = n_frames.min(avail_space);
        for i in 0..take {
            let off = i * 4;
            let l = i16::from_le_bytes([pcm[off], pcm[off + 1]]);
            let rr = i16::from_le_bytes([pcm[off + 2], pcm[off + 3]]);
            // SAFETY: single producer owns slots `[w .. w + take)`.
            unsafe {
                *self.buf[(w + i) & RING_MASK].get() = [l, rr];
            }
        }
        w = w.wrapping_add(take);
        self.w_pos.store(w, Ordering::Release);
        take
    }

    /// Consumer-side trim if buffer exceeds `MAX_BUFFER_FRAMES`.
    fn maybe_trim_consumer(&self) {
        let w = self.w_pos.load(Ordering::Acquire);
        let r = self.r_pos.load(Ordering::Relaxed);
        let avail = w.wrapping_sub(r);
        if avail > MAX_BUFFER_FRAMES {
            let new_r = w.wrapping_sub(TARGET_FRAMES as usize);
            self.r_pos.store(new_r, Ordering::Release);
            self.hard_trims.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    fn peek_at(&self, offset: usize) -> [i16; 2] {
        let r = self.r_pos.load(Ordering::Relaxed);
        // SAFETY: caller verified `offset < avail` after Acquire load of `w_pos`.
        unsafe { *self.buf[(r.wrapping_add(offset)) & RING_MASK].get() }
    }

    #[inline]
    fn advance(&self, n: usize) {
        let r = self.r_pos.load(Ordering::Relaxed);
        self.r_pos.store(r.wrapping_add(n), Ordering::Release);
    }
}

impl Default for SpscRing {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug)]
pub struct AudioStatsSnapshot {
    pub output_device: String,
    pub output_rank: usize,
    pub input_device: String,
    pub input_rank: usize,
    pub packets_rx: u64,
    pub packets_tx: u64,
    pub underruns: u64,
    pub hard_trims: u64,
    pub buffer_ms: f64,
    pub primed: bool,
    pub stream_live: bool,
    pub mic_active: bool,
}

type MicSenderFn = Arc<dyn Fn(&[u8]) + Send + Sync + 'static>;

struct SharedState {
    ring: SpscRing,
    running: AtomicBool,
    mic_demand: AtomicBool,
    mic_cv: (Mutex<bool>, Condvar),
    mic_sender: Mutex<Option<MicSenderFn>>,
    out_device: Mutex<(String, usize)>,
    in_device: Mutex<(String, usize)>,
    packets_rx: AtomicU64,
    packets_tx: AtomicU64,
    underruns: AtomicU64,
    primed: AtomicBool,
    last_rx_ms: AtomicU64,
    start_instant: Instant,
}

impl SharedState {
    fn now_ms(&self) -> u64 {
        self.start_instant.elapsed().as_millis() as u64
    }
}

pub struct WinAudioBridge {
    state: Arc<SharedState>,
}

impl WinAudioBridge {
    pub fn start() -> Self {
        let out_pref = env_pref("WB_AUDIO_OUT", DEFAULT_OUT_PREF);
        let in_pref = env_pref("WB_AUDIO_IN", DEFAULT_IN_PREF);
        let state = Arc::new(SharedState {
            ring: SpscRing::new(),
            running: AtomicBool::new(true),
            mic_demand: AtomicBool::new(false),
            mic_cv: (Mutex::new(false), Condvar::new()),
            mic_sender: Mutex::new(None),
            out_device: Mutex::new(("initializing".into(), out_pref.len())),
            in_device: Mutex::new(("standby".into(), in_pref.len())),
            packets_rx: AtomicU64::new(0),
            packets_tx: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            primed: AtomicBool::new(false),
            last_rx_ms: AtomicU64::new(0),
            start_instant: Instant::now(),
        });

        let st_r = state.clone();
        let _ = std::thread::Builder::new()
            .name("wb-audio-render".into())
            .spawn(move || render_loop(st_r, &out_pref));

        let st_c = state.clone();
        let _ = std::thread::Builder::new()
            .name("wb-audio-capture".into())
            .spawn(move || capture_loop(st_c, &in_pref));

        Self { state }
    }

    pub fn set_mic_sender(&self, sender: Option<MicSenderFn>) {
        *self
            .state
            .mic_sender
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = sender;
    }

    pub fn set_mic_demand(&self, active: bool) {
        self.state.mic_demand.store(active, Ordering::Release);
        let (lk, cv) = &self.state.mic_cv;
        let mut g = lk.lock().unwrap_or_else(|e| e.into_inner());
        *g = active;
        cv.notify_all();
    }

    pub fn push_desktop_pcm(&self, pcm: &[u8]) {
        self.state.packets_rx.fetch_add(1, Ordering::Relaxed);
        self.state
            .last_rx_ms
            .store(self.state.now_ms(), Ordering::Release);
        let _ = self.state.ring.push_pcm(pcm);
    }

    pub fn stats(&self) -> AudioStatsSnapshot {
        let (out_dev, out_rank) = self
            .state
            .out_device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (in_dev, in_rank) = self
            .state
            .in_device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let frames = self.state.ring.len();
        let last = self.state.last_rx_ms.load(Ordering::Acquire);
        let now = self.state.now_ms();
        let stream_live = last > 0 && now.saturating_sub(last) < 150;
        AudioStatsSnapshot {
            output_device: out_dev,
            output_rank: out_rank,
            input_device: in_dev,
            input_rank: in_rank,
            packets_rx: self.state.packets_rx.load(Ordering::Relaxed),
            packets_tx: self.state.packets_tx.load(Ordering::Relaxed),
            underruns: self.state.underruns.load(Ordering::Relaxed),
            hard_trims: self.state.ring.hard_trims(),
            buffer_ms: ((frames as f64) * 1000.0 / (SAMPLE_RATE as f64) * 100.0).round() / 100.0,
            primed: self.state.primed.load(Ordering::Relaxed),
            stream_live,
            mic_active: self.state.mic_demand.load(Ordering::Acquire),
        }
    }
}

impl Drop for WinAudioBridge {
    fn drop(&mut self) {
        self.state.running.store(false, Ordering::Release);
        let (lk, cv) = &self.state.mic_cv;
        let _g = lk.lock().unwrap_or_else(|e| e.into_inner());
        cv.notify_all();
    }
}

fn env_pref(var: &str, defaults: &[&str]) -> Vec<String> {
    if let Ok(v) = std::env::var(var) {
        let list: Vec<String> = v
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !list.is_empty() {
            return list;
        }
    }
    defaults.iter().map(|s| (*s).to_string()).collect()
}

fn pcm_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * (BYTES_PER_FRAME as u32),
        nBlockAlign: BYTES_PER_FRAME as u16,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

fn boost_audio_thread() {
    // SAFETY: boosts only the calling real-time audio thread; failure is non-fatal.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        if let Ok(avrt) = LoadLibraryW(w!("avrt.dll")) {
            type AvSetFn = unsafe extern "system" fn(PCWSTR, *mut u32) -> HANDLE;
            if let Some(p) = GetProcAddress(avrt, s!("AvSetMmThreadCharacteristicsW")) {
                let func: AvSetFn = std::mem::transmute(p);
                let mut idx: u32 = 0;
                let _ = func(w!("Pro Audio"), &mut idx);
            }
        }
    }
}

unsafe fn device_friendly_name(dev: &IMMDevice) -> String {
    // SAFETY: valid COM device pointer; PROPVARIANT is cleared before return.
    unsafe {
        let Ok(store) = dev.OpenPropertyStore(STGM_READ) else {
            return "Unknown".into();
        };
        let Ok(mut pv) = store.GetValue(&PKEY_Device_FriendlyName) else {
            return "Unknown".into();
        };
        let name = if pv.Anonymous.Anonymous.vt == VT_LPWSTR {
            pv.Anonymous
                .Anonymous
                .Anonymous
                .pwszVal
                .to_string()
                .unwrap_or_else(|_| "Unknown".into())
        } else {
            "Unknown".into()
        };
        let _ = PropVariantClear(&mut pv);
        name
    }
}

/// Enumerate active Windows WASAPI `(render_devices, capture_devices)` friendly names.
pub fn list_audio_devices() -> (Vec<String>, Vec<String>) {
    // SAFETY: COM is initialized for this call (RPC_E_CHANGED_MODE is harmless if already init'd).
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(en): Result<IMMDeviceEnumerator, _> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return (Vec::new(), Vec::new());
        };
        let collect = |flow: EDataFlow| -> Vec<String> {
            let Ok(coll) = en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else {
                return Vec::new();
            };
            let count = coll.GetCount().unwrap_or(0);
            let mut out = Vec::with_capacity(count as usize);
            for i in 0..count {
                if let Ok(dev) = coll.Item(i) {
                    out.push(device_friendly_name(&dev));
                }
            }
            out
        };
        (collect(eRender), collect(eCapture))
    }
}

unsafe fn select_device(
    en: &IMMDeviceEnumerator,
    flow: EDataFlow,
    prefs: &[String],
) -> Option<(IMMDevice, String, usize)> {
    // SAFETY: valid IMMDeviceEnumerator on COM-initialized thread.
    unsafe {
        if let Ok(coll) = en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)
            && let Ok(count) = coll.GetCount()
        {
            let mut endpoints = Vec::with_capacity(count as usize);
            for i in 0..count {
                if let Ok(dev) = coll.Item(i) {
                    let name = device_friendly_name(&dev);
                    let norm = normalize_audio_name(&name);
                    endpoints.push((dev, name, norm));
                }
            }
            for (rank, pref) in prefs.iter().enumerate() {
                let norm_pref = normalize_audio_name(pref);
                if let Some((dev, name, _)) =
                    endpoints.iter().find(|(_, _, n)| n.contains(&norm_pref))
                {
                    return Some((dev.clone(), name.clone(), rank));
                }
            }
        }
        let role = if flow == eCapture {
            eCommunications
        } else {
            eConsole
        };
        let dev = en.GetDefaultAudioEndpoint(flow, role).ok()?;
        let name = device_friendly_name(&dev);
        Some((dev, name, prefs.len()))
    }
}

fn render_loop(state: Arc<SharedState>, prefs: &[String]) {
    // SAFETY: COM initialization for this dedicated render thread.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    boost_audio_thread();

    let mut avg_fill = TARGET_FRAMES;
    let mut frac_phase: f64 = 0.0;
    let mut last_out = [0i16; 2];

    while state.running.load(Ordering::Acquire) {
        let res = run_render_session(&state, prefs, &mut avg_fill, &mut frac_phase, &mut last_out);
        if let Err(e) = res {
            warn!("audio render session ended: {e}");
        }
        if state.running.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

fn run_render_session(
    state: &SharedState,
    prefs: &[String],
    avg_fill: &mut f64,
    frac_phase: &mut f64,
    last_out: &mut [i16; 2],
) -> Result<(), String> {
    // SAFETY: all COM objects live strictly within this thread and are released on drop.
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("MMDeviceEnumerator: {e}"))?;
        let (dev, name, rank) = select_device(&en, eRender, prefs)
            .ok_or_else(|| "no active render device".to_string())?;
        let client: IAudioClient = dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate render {name}: {e}"))?;

        let wfx = pcm_format();
        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        // 20 ms buffer duration (100ns units)
        client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &wfx, None)
            .map_err(|e| format!("IAudioClient::Initialize({name}): {e}"))?;

        let ev =
            CreateEventW(None, false, false, None).map_err(|e| format!("CreateEventW: {e}"))?;
        struct EventGuard(HANDLE);
        impl Drop for EventGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
        let _ev_guard = EventGuard(ev);

        client
            .SetEventHandle(ev)
            .map_err(|e| format!("SetEventHandle: {e}"))?;
        let buf_frames = client
            .GetBufferSize()
            .map_err(|e| format!("GetBufferSize: {e}"))?;
        let render: IAudioRenderClient = client
            .GetService()
            .map_err(|e| format!("GetService(IAudioRenderClient): {e}"))?;

        client.Start().map_err(|e| format!("Start render: {e}"))?;
        *state.out_device.lock().unwrap_or_else(|e| e.into_inner()) = (name.clone(), rank);
        info!(device = %name, rank, buf_frames, "WASAPI audio render started");

        let mut last_reprobe = Instant::now();
        while state.running.load(Ordering::Acquire) {
            let w = WaitForSingleObject(ev, 100);
            if w != WAIT_OBJECT_0 {
                // Check fallback recovery every 5s when idle/fallback
                if rank > 0 && last_reprobe.elapsed() >= Duration::from_secs(5) {
                    last_reprobe = Instant::now();
                    if let Some((_, better_name, better_rank)) = select_device(&en, eRender, prefs)
                        && better_rank < rank
                    {
                        info!(from = %name, to = %better_name, "switching WASAPI render to preferred GoXLR");
                        let _ = client.Stop();
                        return Ok(());
                    }
                }
                continue;
            }

            if rank > 0 && last_reprobe.elapsed() >= Duration::from_secs(5) {
                last_reprobe = Instant::now();
                if let Some((_, better_name, better_rank)) = select_device(&en, eRender, prefs)
                    && better_rank < rank
                {
                    info!(from = %name, to = %better_name, "switching WASAPI render to preferred GoXLR");
                    let _ = client.Stop();
                    return Ok(());
                }
            }

            let padding = match client.GetCurrentPadding() {
                Ok(p) => p,
                Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                    let _ = client.Stop();
                    return Err("render device invalidated".into());
                }
                Err(e) => return Err(format!("GetCurrentPadding: {e}")),
            };
            let to_write = buf_frames.saturating_sub(padding) as usize;
            if to_write == 0 {
                continue;
            }
            let ptr = match render.GetBuffer(to_write as u32) {
                Ok(p) => p,
                Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                    let _ = client.Stop();
                    return Err("render device invalidated".into());
                }
                Err(e) => return Err(format!("GetBuffer: {e}")),
            };
            let out_slice = std::slice::from_raw_parts_mut(ptr.cast::<[i16; 2]>(), to_write);
            fill_render_frames(state, out_slice, avg_fill, frac_phase, last_out);
            if let Err(e) = render.ReleaseBuffer(to_write as u32, 0) {
                let _ = client.Stop();
                return Err(format!("ReleaseBuffer: {e}"));
            }
        }
        let _ = client.Stop();
        Ok(())
    }
}

fn fill_render_frames(
    state: &SharedState,
    out: &mut [[i16; 2]],
    avg_fill: &mut f64,
    frac_phase: &mut f64,
    last_out: &mut [i16; 2],
) {
    state.ring.maybe_trim_consumer();
    let avail = state.ring.len();
    let primed = state.primed.load(Ordering::Relaxed);
    let mut just_primed = false;

    if !primed {
        if avail >= PREBUFFER_FRAMES {
            just_primed = true;
            state.primed.store(true, Ordering::Relaxed);
            *avg_fill = avail as f64;
            *frac_phase = 0.0;
        } else {
            out.fill([0, 0]);
            *last_out = [0, 0];
            return;
        }
    }

    let now_ms = state.now_ms();
    let last_rx = state.last_rx_ms.load(Ordering::Acquire);
    let rx_gap_ms = now_ms.saturating_sub(last_rx);

    if avail < out.len() + 2 {
        // Drain whatever is left and ramp cleanly to zero (zero clicks).
        let take = avail.min(out.len());
        for (i, dst) in out.iter_mut().take(take).enumerate() {
            *dst = state.ring.peek_at(i);
        }
        if take > 0 {
            state.ring.advance(take);
            *last_out = out[take - 1];
        }
        let rem = out.len() - take;
        if rem > 0 {
            let ramp = rem.min(64);
            let s0 = *last_out;
            for i in 0..ramp {
                let w = (ramp - i) as i32;
                let d = ramp as i32;
                out[take + i] = [
                    ((s0[0] as i32 * w) / d) as i16,
                    ((s0[1] as i32 * w) / d) as i16,
                ];
            }
            for dst in &mut out[take + ramp..] {
                *dst = [0, 0];
            }
            *last_out = [0, 0];
        }
        if rx_gap_ms >= 80 {
            state.primed.store(false, Ordering::Relaxed);
        } else {
            state.underruns.fetch_add(1, Ordering::Relaxed);
        }
        return;
    }

    *avg_fill = 0.98 * (*avg_fill) + 0.02 * (avail as f64);
    let step = asrc_step(*avg_fill);
    let mut pos = *frac_phase;

    for dst in out.iter_mut() {
        let idx = pos as usize;
        let frac = pos - (idx as f64);
        let a = state.ring.peek_at(idx);
        let b = state.ring.peek_at(idx + 1);
        let l = (a[0] as f64) + ((b[0] as f64) - (a[0] as f64)) * frac;
        let r = (a[1] as f64) + ((b[1] as f64) - (a[1] as f64)) * frac;
        *dst = [
            l.round().clamp(-32768.0, 32767.0) as i16,
            r.round().clamp(-32768.0, 32767.0) as i16,
        ];
        pos += step;
    }

    let consumed = pos as usize;
    state.ring.advance(consumed);
    *frac_phase = pos - (consumed as f64);

    if just_primed && out.len() >= 64 {
        let prev = *last_out;
        for (i, dst) in out.iter_mut().take(64).enumerate() {
            let w = (i + 1) as i32;
            let inv = 64 - w;
            *dst = [
                ((prev[0] as i32 * inv + dst[0] as i32 * w) / 64) as i16,
                ((prev[1] as i32 * inv + dst[1] as i32 * w) / 64) as i16,
            ];
        }
    }
    if let Some(&last) = out.last() {
        *last_out = last;
    }
}

fn capture_loop(state: Arc<SharedState>, prefs: &[String]) {
    // SAFETY: COM initialization for this dedicated on-demand capture thread.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    boost_audio_thread();

    while state.running.load(Ordering::Acquire) {
        // Sleep at 0% CPU until Linux actually demands the mic!
        {
            let (lk, cv) = &state.mic_cv;
            let mut g = lk.lock().unwrap_or_else(|e| e.into_inner());
            while state.running.load(Ordering::Acquire) && !*g {
                g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
            }
        }
        if !state.running.load(Ordering::Acquire) {
            break;
        }
        if let Err(e) = run_capture_session(&state, prefs) {
            warn!("audio capture session ended: {e}");
            if state.running.load(Ordering::Acquire) && state.mic_demand.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1000));
            }
        }
    }
}

fn run_capture_session(state: &SharedState, prefs: &[String]) -> Result<(), String> {
    // SAFETY: all COM objects live strictly within this thread and are released on drop.
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("MMDeviceEnumerator: {e}"))?;
        let (dev, name, rank) = select_device(&en, eCapture, prefs)
            .ok_or_else(|| "no active capture device".to_string())?;
        let client: IAudioClient = dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate capture {name}: {e}"))?;

        let wfx = pcm_format();
        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &wfx, None)
            .map_err(|e| format!("IAudioClient::Initialize({name}): {e}"))?;

        let ev =
            CreateEventW(None, false, false, None).map_err(|e| format!("CreateEventW: {e}"))?;
        struct EventGuard(HANDLE);
        impl Drop for EventGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
        let _ev_guard = EventGuard(ev);

        client
            .SetEventHandle(ev)
            .map_err(|e| format!("SetEventHandle: {e}"))?;
        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| format!("GetService(IAudioCaptureClient): {e}"))?;

        client.Start().map_err(|e| format!("Start capture: {e}"))?;
        *state.in_device.lock().unwrap_or_else(|e| e.into_inner()) = (name.clone(), rank);
        info!(device = %name, rank, "WASAPI mic capture started (on-demand)");

        let mut acc: Vec<u8> = Vec::with_capacity(MIC_CHUNK_FRAMES * BYTES_PER_FRAME * 4);
        let chunk_bytes = MIC_CHUNK_FRAMES * BYTES_PER_FRAME;
        let mut last_reprobe = Instant::now();

        while state.running.load(Ordering::Acquire) && state.mic_demand.load(Ordering::Acquire) {
            let w = WaitForSingleObject(ev, 50);
            if w != WAIT_OBJECT_0 {
                continue;
            }
            if rank > 0 && last_reprobe.elapsed() >= Duration::from_secs(5) {
                last_reprobe = Instant::now();
                if let Some((_, better_name, better_rank)) = select_device(&en, eCapture, prefs)
                    && better_rank < rank
                {
                    info!(from = %name, to = %better_name, "switching WASAPI mic to preferred GoXLR");
                    let _ = client.Stop();
                    return Ok(());
                }
            }
            loop {
                let pkt_frames = match capture.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                        let _ = client.Stop();
                        return Err("capture device invalidated".into());
                    }
                    Err(e) => return Err(format!("GetNextPacketSize: {e}")),
                };
                if pkt_frames == 0 {
                    break;
                }
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut flags_out: u32 = 0;
                capture
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags_out, None, None)
                    .map_err(|e| format!("Capture::GetBuffer: {e}"))?;
                let byte_len = (num_frames as usize) * BYTES_PER_FRAME;
                if (flags_out & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                    acc.resize(acc.len() + byte_len, 0);
                } else {
                    let src = std::slice::from_raw_parts(data_ptr, byte_len);
                    acc.extend_from_slice(src);
                }
                let _ = capture.ReleaseBuffer(num_frames);

                let sender = state
                    .mic_sender
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                while acc.len() >= chunk_bytes {
                    if let Some(ref f) = sender {
                        f(&acc[..chunk_bytes]);
                        state.packets_tx.fetch_add(1, Ordering::Relaxed);
                    }
                    acc.drain(..chunk_bytes);
                }
            }
        }
        let _ = client.Stop();
        info!(device = %name, "WASAPI mic capture stopped (idle)");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_usb_reenumeration_prefixes() {
        assert_eq!(
            normalize_audio_name("System (2- TC-HELICON GoXLR)"),
            "system (tc-helicon goxlr)"
        );
        assert_eq!(
            normalize_audio_name("Chat Mic (12- TC-HELICON GoXLR)"),
            "chat mic (tc-helicon goxlr)"
        );
        assert_eq!(
            normalize_audio_name("System (TC-HELICON GoXLR)"),
            "system (tc-helicon goxlr)"
        );
        assert_eq!(
            normalize_audio_name("MSI G321CU (NVIDIA High Definition Audio)"),
            "msi g321cu (nvidia high definition audio)"
        );
    }

    #[test]
    fn spsc_ring_wraparound_integrity() {
        let ring = SpscRing::new();
        let mut pcm = Vec::with_capacity(240 * 4);
        for i in 0..240i16 {
            pcm.extend_from_slice(&i.to_le_bytes());
            pcm.extend_from_slice(&(-i).to_le_bytes());
        }
        // Push and pop across multiple wrap-arounds of RING_CAP (16384)
        for _ in 0..100 {
            assert_eq!(ring.push_pcm(&pcm), 240);
            assert_eq!(ring.len(), 240);
            for i in 0..240usize {
                assert_eq!(ring.peek_at(i), [i as i16, -(i as i16)]);
            }
            ring.advance(240);
            assert!(ring.is_empty());
        }
    }

    #[test]
    fn asrc_step_stays_within_bounds() {
        assert_eq!(asrc_step(TARGET_FRAMES), 1.0);
        assert!(asrc_step(MAX_BUFFER_FRAMES as f64) <= 1.0 + MAX_ASRC_DELTA + 1e-9);
        assert!(asrc_step(0.0) >= 1.0 - MAX_ASRC_DELTA - 1e-9);
        assert!(asrc_step(HIGH_DEADBAND + 500.0) > 1.0);
        assert!(asrc_step(LOW_DEADBAND - 500.0) < 1.0);
    }
}

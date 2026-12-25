//! Windows.Graphics.Capture of one window, event-driven (no polling), with dirty-region-narrowed
//! readback into a persistent tight BGRA buffer.
//!
//! M7 motion mode ([`VideoSink`]): while the sink says so, every frame is first encoded on the GPU
//! (NVENC, [`crate::nvenc`]) and handed to the sink, then copied into a 2-deep staging ring; only
//! every [`MOTION_READBACK_INTERVAL`] is a (previous, already finished) copy mapped and delivered
//! to the frame callback, so the CPU side still sees stillness. [`CaptureFlush`] maps the newest
//! copy on demand (WGC sends nothing once a window stops changing).

use crate::dirty::{self, Plan};
use crate::mf::WinEncoder;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, Weak};
use std::time::{Duration, Instant};
use wb_codec::video::{EncodedFrame, VideoError, VideoParams};
use wb_proto::frame::{BPP, FrameRef, Rect};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureAccess,
    GraphicsCaptureAccessKind, GraphicsCaptureDirtyRegionMode, GraphicsCaptureItem,
    GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::{IInspectable, Interface, Result, factory};

/// `MinUpdateInterval` in 100 ns ticks (4 ms). The default (16 ms) drops a 60 fps source to
/// ~48-56 fps (ADR 0004).
const MIN_UPDATE_INTERVAL_TICKS: i64 = 40_000;
const BUFFERS: i32 = 2;
/// After this many consecutive frames whose texture size differs from the pool size, recreate the
/// pool at `ContentSize` anyway (guards against a pool created at a stale initial size).
const MAX_STALE_FRAMES: u32 = 10;
/// Motion mode: CPU readback (map + hash) at most this often (<= 15 Hz), off the video path.
pub const MOTION_READBACK_INTERVAL: Duration = Duration::from_millis(66);
/// Motion mode: the encoder session is released after this long without an encode (NVENC
/// sessions are a machine-wide resource), and at the end of the capture.
pub const ENCODER_IDLE: Duration = Duration::from_secs(30);

/// What the capture does with a frame in M7 motion mode, see [`VideoSink::decide`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoDecision {
    /// Tile mode: the frame is read back (dirty-region narrowed) for the differ, as before M7.
    Off,
    /// Motion mode without an encode for this frame (backpressure): only the decimated readback.
    Skip,
    /// Motion mode: encode this frame with `params` first, then the decimated readback.
    Encode {
        params: VideoParams,
        force_idr: bool,
    },
}

/// Motion-mode video hooks of one capture (M7). Every method runs on the capture's frame thread
/// inside the capture's frame lock, one frame at a time, and must not call back into the
/// [`Capture`] or its [`CaptureFlush`].
pub trait VideoSink: Send + Sync {
    /// Called for every frame of `width` x `height` before any CPU work.
    fn decide(&self, width: u32, height: u32) -> VideoDecision;
    /// The access unit of the frame that arrived at `arrived`, encoded with `params` in
    /// `encode_us`. The capture never drops one.
    fn on_encoded(&self, au: EncodedFrame, params: VideoParams, encode_us: u64, arrived: Instant);
    /// Creating, reconfiguring or running the encoder failed; the encoder was dropped (the next
    /// `Encode` decision opens a new session).
    fn on_error(&self, err: &VideoError);
    /// The newest motion copy (arrived at `arrived`) is not mapped yet: once frames stop
    /// arriving, map it with [`CaptureFlush::flush_then`], or the CPU side never sees the end
    /// of the motion.
    fn on_unmapped(&self, arrived: Instant);
}

/// One captured frame, **borrowed for the duration of the callback**.
///
/// `data` is the capture's persistent tight BGRA buffer (`width * height * 4` bytes, stride
/// `width * 4`); it is overwritten by the next frame, so copy out whatever must outlive the
/// callback. No copy is made to hand it over. When `hint` is `Some`, only tiles intersecting it
/// were re-read from the GPU; everything else in `data` is the previous frame's content.
#[derive(Debug)]
pub struct CapturedFrame<'a> {
    pub width: u32,
    pub height: u32,
    pub data: &'a [u8],
    /// Dirty rectangles (clipped to the frame) when only part of the frame was read back; `None`
    /// means the whole frame was read (first frame, resize, no/large hint) and the differ must
    /// consider every tile.
    pub hint: Option<Vec<Rect>>,
    /// Microseconds from frame arrival to the end of the readback.
    pub capture_us: u64,
    /// QPC now (handler start) minus the frame's `SystemRelativeTime`, in microseconds (signed:
    /// negative if the timestamp is a future present time); 0 if unavailable.
    pub arrival_age_us: i64,
    /// The content size changed (or this is the first frame): the pool was recreated, the grid
    /// must be rebuilt and every tile is dirty.
    pub resized: bool,
    /// When the frame arrived (handler start). Motion-mode readbacks are delivered later than
    /// that (decimated / flushed): use this for "when did the content change".
    pub arrived: Instant,
}

/// QPC now minus the frame's `SystemRelativeTime` (both in the QPC time base), in µs.
fn frame_age_us(frame: &Direct3D11CaptureFrame) -> i64 {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let Ok(t) = frame.SystemRelativeTime() else {
        return 0;
    };
    let (mut now, mut freq) = (0i64, 0i64);
    // SAFETY: plain out-pointer calls.
    unsafe {
        if QueryPerformanceCounter(&mut now).is_err()
            || QueryPerformanceFrequency(&mut freq).is_err()
        {
            return 0;
        }
    }
    if freq <= 0 {
        return 0;
    }
    let now_100ns = (now as i128 * 10_000_000 / freq as i128) as i64;
    (now_100ns - t.Duration) / 10
}

impl<'a> CapturedFrame<'a> {
    /// The frame as a `wb-proto` view.
    pub fn frame(&self) -> FrameRef<'a> {
        FrameRef {
            width: self.width,
            height: self.height,
            data: self.data,
        }
    }
}

type FrameCb = dyn Fn(CapturedFrame<'_>) + Send + Sync;

/// The D3D11 device (plus its immediate context and the WinRT wrapper) shared by every capture
/// of the process, see [`shared_gpu`].
#[derive(Clone)]
pub(crate) struct Gpu {
    pub(crate) d3d: ID3D11Device,
    pub(crate) ctx: ID3D11DeviceContext,
    winrt: IDirect3DDevice,
}

// SAFETY: the device is created with `ID3D11Multithread::SetMultithreadProtected(true)`, which
// makes the immediate context safe to use from several threads (every use also happens inside a
// capture's own state mutex); the device itself is free-threaded.
unsafe impl Send for Gpu {}
// SAFETY: see above.
unsafe impl Sync for Gpu {}

struct State {
    gpu: Gpu,
    pool: Direct3D11CaptureFramePool,
    cb: Box<FrameCb>,
    /// Current pool/texture size.
    pool_size: (u32, u32),
    stale: u32,
    /// Next delivered frame is the first at a new size.
    resized: bool,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    buf: Vec<u8>,
    /// M7 motion mode (encoder + staging ring); `None` = tiles only.
    video: Option<VideoPath>,
}

/// One copy waiting in a ring slot.
#[derive(Clone, Copy, Debug)]
struct SlotFrame {
    seq: u64,
    arrived: Instant,
    arrival_age_us: i64,
}

struct RingSlot {
    tex: ID3D11Texture2D,
    size: (u32, u32),
    /// The copy this slot holds, until it is mapped or superseded.
    pending: Option<SlotFrame>,
}

/// Motion-mode state of a capture, see [`VideoSink`].
struct VideoPath {
    sink: Arc<dyn VideoSink>,
    enc: Option<WinEncoder>,
    /// Last successful encode (the session is released after [`ENCODER_IDLE`] without one).
    last_encode: Option<Instant>,
    /// The previous frame went the motion way: the next tile-mode readback must be complete
    /// (the dirty-narrowed staging texture missed every motion frame).
    in_motion: bool,
    ring: [Option<RingSlot>; 2],
    /// Slot the next copy goes to.
    next: usize,
    /// Copy counter (orders the slots); `mapped_seq` = newest copy delivered to the callback.
    seq: u64,
    mapped_seq: u64,
    last_map: Option<Instant>,
}

impl VideoPath {
    fn new(sink: Arc<dyn VideoSink>) -> Self {
        Self {
            sink,
            enc: None,
            last_encode: None,
            in_motion: false,
            ring: [None, None],
            next: 0,
            seq: 0,
            mapped_seq: 0,
            last_map: None,
        }
    }

    /// Forget unmapped copies (a complete readback supersedes them).
    fn drop_pending(&mut self) {
        for s in self.ring.iter_mut().flatten() {
            s.pending = None;
        }
    }

    fn release_if_idle(&mut self, now: Instant) {
        if self.enc.is_some()
            && self
                .last_encode
                .is_none_or(|t| now.saturating_duration_since(t) >= ENCODER_IDLE)
        {
            self.enc = None;
        }
    }

    /// The ring slot holding the newest copy that is newer than what was delivered, if any.
    fn newest_pending(&self) -> Option<usize> {
        (0..2)
            .filter_map(|i| {
                let f = self.ring[i].as_ref()?.pending?;
                (f.seq > self.mapped_seq).then_some((f.seq, i))
            })
            .max()
            .map(|(_, i)| i)
    }
}

// SAFETY: the D3D11 device/context are only touched while holding the `Mutex<Option<State>>`
// that owns this value (one thread at a time), and the device is not created single-threaded.
unsafe impl Send for State {}

struct Shared {
    /// `None` after stop: callbacks then do nothing.
    state: Mutex<Option<State>>,
}

/// A running capture of one window. Stops (no callback after `drop` returns) when dropped.
///
/// Do not drop it from inside the frame callback (that would deadlock on the internal lock).
pub struct Capture {
    shared: Arc<Shared>,
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    frame_token: i64,
    closed_token: i64,
    closed: Arc<AtomicBool>,
}

/// Creates a standalone multithread-protected D3D11 device without storing it in `SHARED_GPU`.
pub(crate) fn create_standalone_d3d_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut d = None;
    let mut c = None;
    // SAFETY: out pointers are valid locals; hardware driver, no software module.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut d),
            None,
            Some(&mut c),
        )?;
    }
    let d3d = d.ok_or_else(windows::core::Error::empty)?;
    let ctx = c.ok_or_else(windows::core::Error::empty)?;
    let mt: ID3D11Multithread = d3d.cast()?;
    // SAFETY: plain COM call; returns the previous setting.
    let _ = unsafe { mt.SetMultithreadProtected(true) };
    Ok((d3d, ctx))
}

fn create_gpu() -> Result<Gpu> {
    let (d3d, ctx) = create_standalone_d3d_device()?;
    let dxgi: IDXGIDevice = d3d.cast()?;
    // SAFETY: valid DXGI device.
    let winrt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
    Ok(Gpu { d3d, ctx, winrt })
}

static SHARED_GPU: Mutex<Option<Gpu>> = Mutex::new(None);

/// The process-wide device, created on first use (~200-300 ms on the testbed, M3) and then reused
/// by every capture. Recreated if the device was removed/reset (driver update, TDR).
pub(crate) fn shared_gpu() -> Result<Gpu> {
    let mut g = SHARED_GPU.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(gpu) = g.as_ref() {
        // SAFETY: plain query.
        if unsafe { gpu.d3d.GetDeviceRemovedReason() }.is_ok() {
            return Ok(gpu.clone());
        }
    }
    let gpu = create_gpu()?;
    *g = Some(gpu.clone());
    Ok(gpu)
}

/// Release the process-wide capture D3D11 device when no captures are active.
pub fn release_shared_gpu() {
    *SHARED_GPU.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Create the shared capture device (and do the other once-per-process capture setup) now: call
/// from a background thread at startup so the first capture does not pay for it. Returns the
/// time it took; idempotent and cheap once done.
pub fn warm_up_gpu() -> Result<std::time::Duration> {
    // SAFETY: plain COM init; S_FALSE / RPC_E_CHANGED_MODE just mean it is already initialised.
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
    let t = Instant::now();
    shared_gpu()?;
    // The other once-per-process first-capture costs: the borderless access request and the
    // capture-item factory activation.
    request_borderless_once();
    let _ = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>();
    Ok(t.elapsed())
}

/// `RequestAccessAsync(Borderless)` once per process; failure is non-fatal.
fn request_borderless_once() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if let Ok(op) =
            GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
        {
            let _ = op.join();
        }
    });
}

fn texture_of(frame: &Direct3D11CaptureFrame) -> Result<ID3D11Texture2D> {
    let surface = frame.Surface()?;
    let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
    // SAFETY: the surface is backed by an ID3D11Texture2D.
    unsafe { access.GetInterface::<ID3D11Texture2D>() }
}

fn dirty_rects(frame: &Direct3D11CaptureFrame, w: u32, h: u32) -> Option<Vec<Rect>> {
    let v = frame.DirtyRegions().ok()?;
    let n = v.Size().ok()?;
    let rects: Vec<Rect> = (0..n)
        .filter_map(|i| v.GetAt(i).ok())
        .filter_map(|r| dirty::clip_rect(w, h, r.X, r.Y, r.Width, r.Height))
        .collect();
    Some(rects)
}

/// A CPU-readable BGRA texture of `w` x `h` on the capture device.
fn create_staging(gpu: &Gpu, w: u32, h: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut t = None;
    // SAFETY: valid desc and out pointer.
    unsafe { gpu.d3d.CreateTexture2D(&desc, None, Some(&mut t))? };
    t.ok_or_else(windows::core::Error::empty)
}

impl State {
    fn staging_for(&mut self, w: u32, h: u32) -> Result<ID3D11Texture2D> {
        if let Some((t, sw, sh)) = &self.staging
            && (*sw, *sh) == (w, h)
        {
            return Ok(t.clone());
        }
        let t = create_staging(&self.gpu, w, h)?;
        self.staging = Some((t.clone(), w, h));
        Ok(t)
    }

    /// Encodes `tex` (the whole `w` x `h` content) for the sink. Failures go to the sink and drop
    /// the encoder (a device removal needs a new session anyway).
    fn encode(
        &mut self,
        tex: &ID3D11Texture2D,
        (w, h): (u32, u32),
        params: VideoParams,
        force_idr: bool,
        arrived: Instant,
    ) {
        let Some(v) = self.video.as_mut() else { return };
        if let Some(e) = v.enc.as_mut()
            && e.params() != params
            && let Err(err) = e.reconfigure(params)
        {
            v.enc = None;
            v.sink.on_error(&err);
            return;
        }
        if v.enc.is_none() {
            match WinEncoder::new(params) {
                Ok(e) => v.enc = Some(e),
                Err(err) => {
                    v.sink.on_error(&err);
                    return;
                }
            }
        }
        let Some(enc) = v.enc.as_mut() else { return };
        let t = Instant::now();
        match enc.encode(tex, Rect::new(0, 0, w, h), force_idr) {
            Ok(au) => {
                v.last_encode = Some(t);
                let us = t.elapsed().as_micros() as u64;
                v.sink.on_encoded(au, params, us, arrived);
            }
            Err(err) => {
                v.enc = None;
                v.sink.on_error(&err);
            }
        }
    }

    /// Motion mode: copy the frame into the ring (GPU only) and, at most every
    /// [`MOTION_READBACK_INTERVAL`], map the previous copy (finished long ago: no stall).
    fn motion_copy(
        &mut self,
        tex: &ID3D11Texture2D,
        (w, h): (u32, u32),
        arrived: Instant,
        arrival_age_us: i64,
    ) -> Result<()> {
        let gpu = self.gpu.clone();
        let Some(v) = self.video.as_mut() else {
            return Ok(());
        };
        let i = v.next;
        if v.ring[i].as_ref().is_none_or(|s| s.size != (w, h)) {
            v.ring[i] = Some(RingSlot {
                tex: create_staging(&gpu, w, h)?,
                size: (w, h),
                pending: None,
            });
        }
        v.seq += 1;
        let seq = v.seq;
        if let Some(s) = v.ring[i].as_mut() {
            // SAFETY: same size and format (pool texture == content size == slot size).
            unsafe { gpu.ctx.CopyResource(&s.tex, tex) };
            s.pending = Some(SlotFrame {
                seq,
                arrived,
                arrival_age_us,
            });
        }
        v.next = 1 - i;
        let prev = 1 - i;
        let due = v
            .last_map
            .is_none_or(|t| arrived.saturating_duration_since(t) >= MOTION_READBACK_INTERVAL);
        let prev_ready = v.ring[prev]
            .as_ref()
            .is_some_and(|s| s.size == (w, h) && s.pending.is_some_and(|f| f.seq > v.mapped_seq));
        let sink = v.sink.clone();
        if due && prev_ready {
            self.map_slot(prev)?;
        }
        // The copy just made is not mapped yet.
        sink.on_unmapped(arrived);
        Ok(())
    }

    /// Maps ring slot `i` into `self.buf` and delivers it (whole frame) to the callback.
    fn map_slot(&mut self, i: usize) -> Result<()> {
        let Some(v) = self.video.as_mut() else {
            return Ok(());
        };
        let Some((tex, (w, h), f)) = v.ring[i]
            .as_mut()
            .and_then(|s| Some((s.tex.clone(), s.size, s.pending.take()?)))
        else {
            return Ok(());
        };
        v.mapped_seq = f.seq;
        v.last_map = Some(Instant::now());
        // An older copy in the other slot must never be delivered after this one.
        if let Some(o) = v.ring[1 - i].as_mut()
            && o.pending.is_some_and(|p| p.seq < f.seq)
        {
            o.pending = None;
        }
        let len = w as usize * h as usize * BPP;
        if self.buf.len() != len {
            self.buf.clear();
            self.buf.resize(len, 0);
        }
        // SAFETY: the mapped pointer is read within `RowPitch * h` while mapped; every write stays
        // inside `self.buf` (`w * h * BPP` bytes, rows of `w * BPP`).
        unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.gpu.ctx.Map(&tex, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let src = m.pData as *const u8;
            let dst = self.buf.as_mut_ptr();
            let row = w as usize * BPP;
            for y in 0..h as usize {
                std::ptr::copy_nonoverlapping(
                    src.add(y * m.RowPitch as usize),
                    dst.add(y * row),
                    row,
                );
            }
            self.gpu.ctx.Unmap(&tex, 0);
        }
        (self.cb)(CapturedFrame {
            width: w,
            height: h,
            data: &self.buf,
            hint: None,
            capture_us: f.arrived.elapsed().as_micros() as u64,
            arrival_age_us: f.arrival_age_us,
            resized: false,
            arrived: f.arrived,
        });
        Ok(())
    }

    /// Maps and delivers the newest motion copy that has not been delivered yet, if any.
    fn flush_newest(&mut self) -> Result<bool> {
        let Some(i) = self.video.as_ref().and_then(VideoPath::newest_pending) else {
            return Ok(false);
        };
        self.map_slot(i)?;
        Ok(true)
    }

    /// Copies the planned region of `tex` into `self.buf` (tight BGRA).
    fn readback(&mut self, tex: &ID3D11Texture2D, w: u32, h: u32, plan: &Plan) -> Result<()> {
        let staging = self.staging_for(w, h)?;
        let len = w as usize * h as usize * BPP;
        if self.buf.len() != len {
            self.buf.clear();
            self.buf.resize(len, 0);
        }
        let full = [Rect::new(0, 0, w, h)];
        let runs: &[Rect] = match plan {
            Plan::Full => &full,
            Plan::Tiles { runs, .. } => runs,
        };
        // SAFETY: boxes lie within both textures (tile runs are clipped to the frame, texture ==
        // frame size); the mapped pointer is only read within `RowPitch * h` while mapped, and
        // every destination write stays inside `self.buf` (each run is inside the frame).
        unsafe {
            if matches!(plan, Plan::Full) {
                self.gpu.ctx.CopyResource(&staging, tex);
            } else {
                for r in runs {
                    let b = D3D11_BOX {
                        left: r.x,
                        top: r.y,
                        front: 0,
                        right: r.x + r.w,
                        bottom: r.y + r.h,
                        back: 1,
                    };
                    self.gpu
                        .ctx
                        .CopySubresourceRegion(&staging, 0, r.x, r.y, 0, tex, 0, Some(&b));
                }
            }
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.gpu
                .ctx
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let src = m.pData as *const u8;
            let dst = self.buf.as_mut_ptr();
            for r in runs {
                let row_bytes = r.w as usize * BPP;
                for y in r.y..r.y + r.h {
                    std::ptr::copy_nonoverlapping(
                        src.add(y as usize * m.RowPitch as usize + r.x as usize * BPP),
                        dst.add((y as usize * w as usize + r.x as usize) * BPP),
                        row_bytes,
                    );
                }
            }
            self.gpu.ctx.Unmap(&staging, 0);
        }
        Ok(())
    }

    fn recreate(&mut self, w: u32, h: u32) -> Result<()> {
        self.pool.Recreate(
            &self.gpu.winrt,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            BUFFERS,
            SizeInt32 {
                Width: w as i32,
                Height: h as i32,
            },
        )?;
        self.pool_size = (w, h);
        self.stale = 0;
        self.resized = true;
        Ok(())
    }

    fn on_frame(&mut self, frame: &Direct3D11CaptureFrame) -> Result<()> {
        let t0 = Instant::now();
        let arrival_age_us = frame_age_us(frame);
        let cs = frame.ContentSize()?;
        let content = (cs.Width.max(0) as u32, cs.Height.max(0) as u32);
        if content.0 == 0 || content.1 == 0 {
            return Ok(());
        }
        let tex = texture_of(frame)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid out pointer.
        unsafe { tex.GetDesc(&mut desc) };
        let tex_size = (desc.Width, desc.Height);

        if tex_size != self.pool_size {
            // First frame(s) after Recreate can still carry the old texture; skip them.
            self.stale += 1;
            if self.stale >= MAX_STALE_FRAMES && content != self.pool_size {
                self.recreate(content.0, content.1)?;
            }
            return Ok(());
        }
        self.stale = 0;
        if content != self.pool_size {
            // The window was resized: without Recreate WGC keeps delivering the old size cropped.
            self.recreate(content.0, content.1)?;
            return Ok(());
        }

        let (w, h) = self.pool_size;
        let resized = std::mem::take(&mut self.resized);
        // M7: in motion mode the frame is encoded before any CPU work and read back decimated.
        let decision = self
            .video
            .as_ref()
            .map_or(VideoDecision::Off, |v| v.sink.decide(w, h));
        let motion = decision != VideoDecision::Off;
        if let VideoDecision::Encode { params, force_idr } = decision {
            self.encode(&tex, (w, h), params, force_idr, t0);
        }
        if motion && !resized {
            if let Some(v) = self.video.as_mut() {
                v.in_motion = true;
            }
            return self.motion_copy(&tex, (w, h), t0, arrival_age_us);
        }
        // Tile mode (or the first frame at a new size in motion mode: read it completely now).
        let mut full = resized;
        if let Some(v) = self.video.as_mut() {
            full |= v.in_motion && !motion;
            v.in_motion = motion;
            v.drop_pending();
            if !motion {
                v.release_if_idle(t0);
            }
        }
        let plan = if full {
            Plan::Full
        } else {
            dirty::plan(w, h, dirty_rects(frame, w, h).as_deref())
        };
        self.readback(&tex, w, h, &plan)?;
        let hint = match plan {
            Plan::Full => None,
            Plan::Tiles { hint, .. } => Some(hint),
        };
        let capture_us = t0.elapsed().as_micros() as u64;
        (self.cb)(CapturedFrame {
            width: w,
            height: h,
            data: &self.buf,
            hint,
            capture_us,
            arrival_age_us,
            resized,
            arrived: t0,
        });
        Ok(())
    }
}

impl Capture {
    /// Starts capturing `hwnd`. `cb` runs on a WinRT thread-pool thread, one frame at a time, and
    /// only when a frame actually arrives (no polling).
    pub fn start(
        hwnd: u64,
        cb: impl Fn(CapturedFrame<'_>) + Send + Sync + 'static,
    ) -> Result<Capture> {
        Self::start_with(hwnd, cb, || {})
    }

    /// Like [`Capture::start`], plus `on_closed` which runs once when the window/item closes.
    ///
    /// `GraphicsCaptureItem.Closed` is delivered through the creating thread's message queue
    /// (measured in M2): call this on a thread that pumps Win32 messages, or `on_closed` never runs.
    pub fn start_with(
        hwnd: u64,
        cb: impl Fn(CapturedFrame<'_>) + Send + Sync + 'static,
        on_closed: impl Fn() + Send + Sync + 'static,
    ) -> Result<Capture> {
        Self::start_video(hwnd, cb, on_closed, None)
    }

    /// Like [`Capture::start_with`], plus M7 motion mode driven by `video` (see [`VideoSink`]);
    /// `None` = tiles only. The encoder session is opened lazily on the first `Encode` decision
    /// and released after [`ENCODER_IDLE`] or when the capture stops.
    pub fn start_video(
        hwnd: u64,
        cb: impl Fn(CapturedFrame<'_>) + Send + Sync + 'static,
        on_closed: impl Fn() + Send + Sync + 'static,
        video: Option<Arc<dyn VideoSink>>,
    ) -> Result<Capture> {
        // SAFETY: plain COM init; S_FALSE / RPC_E_CHANGED_MODE just mean it is already initialised.
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
        request_borderless_once();

        let gpu = shared_gpu()?;
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        // SAFETY: the HWND is only used for item creation; invalid handles return an error.
        let item: GraphicsCaptureItem =
            unsafe { interop.CreateForWindow(HWND(hwnd as usize as *mut c_void))? };
        let size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &gpu.winrt,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            BUFFERS,
            size,
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(false);
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetDirtyRegionMode(GraphicsCaptureDirtyRegionMode::ReportOnly);
        let _ = session.SetMinUpdateInterval(TimeSpan {
            Duration: MIN_UPDATE_INTERVAL_TICKS,
        });

        let shared = Arc::new(Shared {
            state: Mutex::new(Some(State {
                gpu,
                pool: pool.clone(),
                cb: Box::new(cb),
                pool_size: (size.Width.max(0) as u32, size.Height.max(0) as u32),
                stale: 0,
                resized: true,
                staging: None,
                buf: Vec::new(),
                video: video.map(VideoPath::new),
            })),
        });

        let closed = Arc::new(AtomicBool::new(false));
        let closed2 = closed.clone();
        let closed_token = item.Closed(
            &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                if !closed2.swap(true, Ordering::SeqCst) {
                    on_closed();
                }
                Ok(())
            }),
        )?;

        let sh = shared.clone();
        let frame_token = pool.FrameArrived(&TypedEventHandler::<
            Direct3D11CaptureFramePool,
            IInspectable,
        >::new(move |_, _| {
            let mut guard = sh.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(st) = guard.as_mut() else {
                return Ok(());
            };
            // Keep only the newest frame if several are queued (latest wins).
            let pool = st.pool.clone();
            let mut latest = None;
            while let Ok(f) = pool.TryGetNextFrame() {
                latest = Some(f);
            }
            if let Some(f) = latest {
                // A failed frame (device hiccup) is dropped; the next event retries.
                let _ = st.on_frame(&f);
            }
            Ok(())
        }))?;

        session.StartCapture()?;
        Ok(Capture {
            shared,
            item,
            pool,
            session,
            frame_token,
            closed_token,
            closed,
        })
    }

    /// True once the captured window has closed (`GraphicsCaptureItem.Closed`).
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// A handle for the motion-mode flush (see [`CaptureFlush`]); does not keep the capture alive.
    pub fn flusher(&self) -> CaptureFlush {
        CaptureFlush {
            shared: Arc::downgrade(&self.shared),
        }
    }
}

/// Motion-mode helper of a running [`Capture`] for the code that drives its [`VideoSink`]. Call
/// it from outside the frame callback and without holding any lock the callback or the sink take.
#[derive(Clone)]
pub struct CaptureFlush {
    shared: Weak<Shared>,
}

impl CaptureFlush {
    /// Under the capture's frame lock: map and deliver (through the frame callback) the newest
    /// motion copy that was not delivered yet, then run `f`. No frame is processed between the
    /// flush and the end of `f`, so a decision taken in `f` (settle: end the motion episode)
    /// cannot race a frame. Returns `f`'s result and whether a copy was delivered. After the
    /// capture stopped, just runs `f`.
    pub fn flush_then<R>(&self, f: impl FnOnce() -> R) -> (R, bool) {
        let Some(sh) = self.shared.upgrade() else {
            return (f(), false);
        };
        let mut g = sh.state.lock().unwrap_or_else(|e| e.into_inner());
        let flushed = match g.as_mut() {
            // A failed map (device hiccup) is like no copy: the next frame retries.
            Some(st) => st.flush_newest().unwrap_or(false),
            None => false,
        };
        (f(), flushed)
    }

    /// Release the encoder session if it has not encoded for [`ENCODER_IDLE`].
    pub fn release_idle_encoder(&self) {
        let Some(sh) = self.shared.upgrade() else {
            return;
        };
        let mut g = sh.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(v) = g.as_mut().and_then(|st| st.video.as_mut()) {
            v.release_if_idle(Instant::now());
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // Taking the state under the lock waits for an in-flight callback and makes every later
        // one a no-op, so no callback runs after this returns.
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let _ = self.pool.RemoveFrameArrived(self.frame_token);
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
        drop(state);
    }
}

//! Linux / ARM viewer-side video decoder (M7 + Phase 2): libavcodec via runtime `dlopen`
//! (`ffmpeg_ffi`) with hardware-first cascade (`nvdec` -> `vaapi` -> `drm` / `v4l2` ->
//! slice-threaded `software`).
//!
//! One access unit goes in, its picture comes out of the same [`VideoDecoder::decode`] call: the
//! encoder never uses B-frames, the context runs with `AV_CODEC_FLAG_LOW_DELAY`, software decoding
//! uses slice threading only (frame threading would add one frame of latency per thread).
//!
//! Pictures are returned as tightly packed NV12 (`y_stride == width`, `uv_stride == width` rounded
//! up to even), so callers can upload them without stride handling.

use std::ffi::{CString, c_int};
use std::ptr;

use crate::ffmpeg_ffi::{self as ff, Lib};
use crate::video::{
    EncodedFrame, Nv12Frame, VideoCodec, VideoDecoder, VideoError, VideoParams, bgra_to_nv12,
    bgra_to_yuv444_planar,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackendKind {
    Cuda,
    Vaapi,
    Drm,
    V4l2M2m,
    Software,
}

impl BackendKind {
    const fn name(self) -> &'static str {
        match self {
            Self::Cuda => "nvdec",
            Self::Vaapi => "vaapi",
            Self::Drm => "drm",
            Self::V4l2M2m => "v4l2",
            Self::Software => "software",
        }
    }
}

/// Ordered decoder candidates for the current architecture and optional `WB_VIDEO_DECODER` override.
fn candidate_order(pref: Option<&str>) -> Vec<BackendKind> {
    use BackendKind::*;
    match pref.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("software" | "sw") => return vec![Software],
        Some("nvdec" | "cuda") => return vec![Cuda, Software],
        Some("vaapi") => return vec![Vaapi, Software],
        Some("drm") => return vec![Drm, Software],
        Some("v4l2" | "v4l2m2m") => return vec![V4l2M2m, Software],
        _ => {}
    }
    if cfg!(any(target_arch = "aarch64", target_arch = "arm")) {
        vec![Drm, V4l2M2m, Vaapi, Software]
    } else {
        vec![Cuda, Vaapi, Drm, Software]
    }
}

fn codec_err(lib: &Lib, what: &str, code: c_int) -> VideoError {
    VideoError::Codec(ff::strerror(lib, what, code))
}

unsafe extern "C" fn pick_cuda(_ctx: *mut ff::AVCodecContext, fmts: *const c_int) -> c_int {
    let Ok(lib) = ff::lib() else {
        return ff::AV_PIX_FMT_NONE;
    };
    if lib.pix_cuda < 0 {
        return ff::AV_PIX_FMT_NONE;
    }
    // SAFETY: libavcodec passes a list terminated by AV_PIX_FMT_NONE (-1).
    unsafe { pick_hw_fmt(fmts, lib.pix_cuda) }
}

unsafe extern "C" fn pick_vaapi(_ctx: *mut ff::AVCodecContext, fmts: *const c_int) -> c_int {
    let Ok(lib) = ff::lib() else {
        return ff::AV_PIX_FMT_NONE;
    };
    if lib.pix_vaapi < 0 {
        return ff::AV_PIX_FMT_NONE;
    }
    // SAFETY: libavcodec passes a list terminated by AV_PIX_FMT_NONE (-1).
    unsafe { pick_hw_fmt(fmts, lib.pix_vaapi) }
}

unsafe extern "C" fn pick_drm(_ctx: *mut ff::AVCodecContext, fmts: *const c_int) -> c_int {
    let Ok(lib) = ff::lib() else {
        return ff::AV_PIX_FMT_NONE;
    };
    if lib.pix_drm_prime < 0 {
        return ff::AV_PIX_FMT_NONE;
    }
    // SAFETY: libavcodec passes a list terminated by AV_PIX_FMT_NONE (-1).
    unsafe { pick_hw_fmt(fmts, lib.pix_drm_prime) }
}

unsafe fn pick_hw_fmt(mut fmts: *const c_int, want: c_int) -> c_int {
    // SAFETY: caller upholds `AV_PIX_FMT_NONE` termination.
    unsafe {
        while *fmts != ff::AV_PIX_FMT_NONE {
            if *fmts == want {
                return want;
            }
            fmts = fmts.add(1);
        }
    }
    ff::AV_PIX_FMT_NONE
}

/// Try opening an `AVHWDeviceContext`, checking explicit `/dev/dri` device paths if default `NULL` fails.
unsafe fn create_hw_device(
    lib: &Lib,
    dev_type: c_int,
    label: &str,
    paths: &[&str],
) -> Result<*mut ff::AVBufferRef, VideoError> {
    if dev_type <= 0 {
        return Err(VideoError::Unavailable(format!(
            "FFmpeg build has no {label} hwdevice"
        )));
    }
    let mut hw_dev: *mut ff::AVBufferRef = ptr::null_mut();
    // SAFETY: valid out pointer; NULL device lets FFmpeg pick the default adapter.
    let r = unsafe {
        (lib.av_hwdevice_ctx_create)(&mut hw_dev, dev_type, ptr::null(), ptr::null_mut(), 0)
    };
    if r >= 0 && !hw_dev.is_null() {
        return Ok(hw_dev);
    }
    let mut last_err = r;
    for path in paths {
        if !std::path::Path::new(path).exists() {
            continue;
        }
        let Ok(cpath) = CString::new(*path) else {
            continue;
        };
        hw_dev = ptr::null_mut();
        // SAFETY: valid CString device path and out pointer.
        let r2 = unsafe {
            (lib.av_hwdevice_ctx_create)(&mut hw_dev, dev_type, cpath.as_ptr(), ptr::null_mut(), 0)
        };
        if r2 >= 0 && !hw_dev.is_null() {
            return Ok(hw_dev);
        }
        last_err = r2;
    }
    Err(VideoError::Unavailable(format!(
        "hwdevice {label}: {}",
        ff::strerror(lib, "av_hwdevice_ctx_create", last_err)
    )))
}

/// Raw libavcodec state of one decoder. Owns every pointer; freed in `Drop`.
struct Ctx {
    lib: &'static Lib,
    codec_ctx: *mut ff::AVCodecContext,
    pkt: *mut ff::AVPacket,
    frame: *mut ff::AVFrame,
    sw_frame: *mut ff::AVFrame,
    /// Our own reference to the hardware device (the codec context holds another one).
    hw_device: *mut ff::AVBufferRef,
}

impl Ctx {
    fn open(codec: VideoCodec, kind: BackendKind) -> Result<Self, VideoError> {
        let lib = ff::lib().map_err(VideoError::Unavailable)?;
        let mut this = Ctx {
            lib,
            codec_ctx: ptr::null_mut(),
            pkt: ptr::null_mut(),
            frame: ptr::null_mut(),
            sw_frame: ptr::null_mut(),
            hw_device: ptr::null_mut(),
        };
        // SAFETY: every pointer is checked before use; on any early return `this` is dropped
        // and frees what was allocated so far (all free functions accept NULL / null-ed refs).
        unsafe {
            let dec = if kind == BackendKind::V4l2M2m {
                match codec {
                    VideoCodec::Hevc => {
                        let d = (lib.avcodec_find_decoder_by_name)(c"hevc_v4l2m2m".as_ptr());
                        if d.is_null() {
                            // Raspberry Pi OS Bookworm (`rpt-ffmpeg`) names its Pi 4 / Pi 5
                            // stateless hardware HEVC decoder `hevc_rpi`.
                            (lib.avcodec_find_decoder_by_name)(c"hevc_rpi".as_ptr())
                        } else {
                            d
                        }
                    }
                    VideoCodec::H264 => {
                        (lib.avcodec_find_decoder_by_name)(c"h264_v4l2m2m".as_ptr())
                    }
                }
            } else {
                let name = match codec {
                    VideoCodec::Hevc => c"hevc",
                    VideoCodec::H264 => c"h264",
                };
                (lib.avcodec_find_decoder_by_name)(name.as_ptr())
            };
            if dec.is_null() {
                return Err(VideoError::Unavailable(format!(
                    "libavcodec has no {} decoder",
                    kind.name()
                )));
            }
            this.codec_ctx = (lib.avcodec_alloc_context3)(dec);
            this.pkt = (lib.av_packet_alloc)();
            this.frame = (lib.av_frame_alloc)();
            this.sw_frame = (lib.av_frame_alloc)();
            if this.codec_ctx.is_null()
                || this.pkt.is_null()
                || this.frame.is_null()
                || this.sw_frame.is_null()
            {
                return Err(VideoError::Unavailable("out of memory".into()));
            }
            let opt_obj = this.codec_ctx.cast();
            if (lib.av_opt_set)(opt_obj, c"flags".as_ptr(), c"+low_delay".as_ptr(), 0) < 0 {
                let _ = (lib.av_opt_set_int)(
                    opt_obj,
                    c"flags".as_ptr(),
                    ff::AV_CODEC_FLAG_LOW_DELAY,
                    0,
                );
            }
            if (lib.av_opt_set)(opt_obj, c"flags2".as_ptr(), c"+fast".as_ptr(), 0) < 0 {
                let _ =
                    (lib.av_opt_set_int)(opt_obj, c"flags2".as_ptr(), ff::AV_CODEC_FLAG2_FAST, 0);
            }
            match kind {
                BackendKind::Cuda | BackendKind::Vaapi | BackendKind::Drm => {
                    if !lib.is_v63() {
                        return Err(VideoError::Unavailable(format!(
                            "{} hwaccel requires FFmpeg 9 (v63) runtime (loaded v{})",
                            kind.name(),
                            lib.avcodec_major
                        )));
                    }
                    let (dev_type, pix_fmt, paths, pick): (c_int, c_int, &[&str], ff::GetFormatFn) =
                        match kind {
                            BackendKind::Cuda => (lib.hw_cuda, lib.pix_cuda, &[], pick_cuda),
                            BackendKind::Vaapi => (
                                lib.hw_vaapi,
                                lib.pix_vaapi,
                                &["/dev/dri/renderD128", "/dev/dri/renderD129"],
                                pick_vaapi,
                            ),
                            BackendKind::Drm => (
                                lib.hw_drm,
                                lib.pix_drm_prime,
                                &["/dev/dri/renderD128", "/dev/dri/card0", "/dev/dri/card1"],
                                pick_drm,
                            ),
                            _ => unreachable!(),
                        };
                    if pix_fmt < 0 {
                        return Err(VideoError::Unavailable(format!(
                            "FFmpeg build has no {} pixel format",
                            kind.name()
                        )));
                    }
                    this.hw_device = create_hw_device(lib, dev_type, kind.name(), paths)?;
                    let hw_ref = (lib.av_buffer_ref)(this.hw_device);
                    if hw_ref.is_null() {
                        return Err(VideoError::Unavailable("out of memory".into()));
                    }
                    ff::write_at::<*mut ff::AVBufferRef>(
                        this.codec_ctx,
                        ff::v63_offsets::CTX_HW_DEVICE_CTX,
                        hw_ref,
                    );
                    ff::write_at::<Option<ff::GetFormatFn>>(
                        this.codec_ctx,
                        ff::v63_offsets::CTX_GET_FORMAT,
                        Some(pick),
                    );
                    let _ = (lib.av_opt_set_int)(opt_obj, c"threads".as_ptr(), 1, 0);
                }
                BackendKind::V4l2M2m => {
                    let _ = (lib.av_opt_set_int)(opt_obj, c"threads".as_ptr(), 1, 0);
                }
                BackendKind::Software => {
                    // Slice threading only: frame threading delays output by one frame per thread.
                    let threads =
                        std::thread::available_parallelism().map_or(2, |n| n.get().min(8)) as i64;
                    let _ = (lib.av_opt_set_int)(
                        opt_obj,
                        c"thread_type".as_ptr(),
                        ff::FF_THREAD_SLICE,
                        0,
                    );
                    let _ = (lib.av_opt_set_int)(opt_obj, c"threads".as_ptr(), threads, 0);
                }
            }
            let r = (lib.avcodec_open2)(this.codec_ctx, dec, ptr::null_mut());
            if r < 0 {
                return Err(codec_err(lib, "avcodec_open2", r));
            }
        }
        Ok(this)
    }
}

impl Drop for Ctx {
    fn drop(&mut self) {
        let lib = self.lib;
        // SAFETY: each pointer is either null or owned by us; the free functions null them.
        unsafe {
            (lib.av_frame_free)(&mut self.frame);
            (lib.av_frame_free)(&mut self.sw_frame);
            (lib.av_packet_free)(&mut self.pkt);
            (lib.avcodec_free_context)(&mut self.codec_ctx);
            (lib.av_buffer_unref)(&mut self.hw_device);
        }
    }
}

/// FFmpeg-based [`VideoDecoder`] (HEVC or H.264, Annex-B access units).
pub struct FfmpegDecoder {
    ctx: Ctx,
    codec: VideoCodec,
    kind: BackendKind,
    remaining: Vec<BackendKind>,
    pts: i64,
    /// A picture was produced since the decoder was opened (hardware fallback is only allowed
    /// before that, i.e. when a hwaccel turns out not to support this profile/stream).
    produced: bool,
}

// SAFETY: the libavcodec context and frames are only touched through `&mut self`, so they are
// used by one thread at a time; libavcodec contexts have no thread affinity.
unsafe impl Send for FfmpegDecoder {}

impl FfmpegDecoder {
    /// Best available hardware decoder (`nvdec` -> `vaapi` -> `drm` / `v4l2`), else `software`.
    /// `WB_VIDEO_DECODER=nvdec|vaapi|drm|v4l2|software` selects a specific path.
    pub fn new(codec: VideoCodec) -> Result<Self, VideoError> {
        let env_pref = std::env::var("WB_VIDEO_DECODER").ok();
        let mut cands = candidate_order(env_pref.as_deref());
        let mut last_err = VideoError::Unavailable("no decoder candidates".into());
        while !cands.is_empty() {
            let kind = cands.remove(0);
            match Ctx::open(codec, kind) {
                Ok(ctx) => return Ok(Self::from_ctx(ctx, codec, kind, cands)),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    /// Software decoder (slice threading), regardless of hardware availability.
    pub fn new_software(codec: VideoCodec) -> Result<Self, VideoError> {
        Ctx::open(codec, BackendKind::Software)
            .map(|ctx| Self::from_ctx(ctx, codec, BackendKind::Software, Vec::new()))
    }

    /// Open and drop a decoder; returns the backend name it would use.
    pub fn probe(codec: VideoCodec) -> Result<&'static str, VideoError> {
        Self::new(codec).map(|d| d.kind.name())
    }

    pub fn probe_hevc_444() -> Result<&'static str, VideoError> {
        let lib = ff::lib().map_err(VideoError::Unavailable)?;
        if lib.pix_yuv444p < 0 {
            return Err(VideoError::Unavailable(
                "FFmpeg build has no yuv444p pixel format".into(),
            ));
        }
        Self::probe(VideoCodec::Hevc)
    }

    fn from_ctx(
        ctx: Ctx,
        codec: VideoCodec,
        kind: BackendKind,
        remaining: Vec<BackendKind>,
    ) -> Self {
        Self {
            ctx,
            codec,
            kind,
            remaining,
            pts: 0,
            produced: false,
        }
    }

    fn decode_once(&mut self, au: &[u8]) -> Result<Option<Nv12Frame>, VideoError> {
        let size = c_int::try_from(au.len())
            .map_err(|_| VideoError::Codec("access unit too large".into()))?;
        let c = &mut self.ctx;
        let lib = c.lib;
        // SAFETY: all pointers in `Ctx` are valid for the lifetime of `self`; the packet buffer
        // is allocated by av_new_packet with `size` bytes (+ padding), and we copy exactly `size`.
        unsafe {
            let r = (lib.av_new_packet)(c.pkt, size);
            if r < 0 {
                return Err(codec_err(lib, "av_new_packet", r));
            }
            ptr::copy_nonoverlapping(au.as_ptr(), (*c.pkt).data, au.len());
            (*c.pkt).pts = self.pts;
            (*c.pkt).dts = self.pts;
            self.pts += 1;
            let r = (lib.avcodec_send_packet)(c.codec_ctx, c.pkt);
            (lib.av_packet_unref)(c.pkt);
            if r < 0 {
                return Err(codec_err(lib, "avcodec_send_packet", r));
            }
            // Keep the newest picture (at most one is expected per access unit).
            let mut out: Option<Nv12Frame> = None;
            loop {
                (lib.av_frame_unref)(c.frame);
                let r = (lib.avcodec_receive_frame)(c.codec_ctx, c.frame);
                if r == -ff::EAGAIN || r == ff::AVERROR_EOF {
                    break;
                }
                if r < 0 {
                    return Err(codec_err(lib, "avcodec_receive_frame", r));
                }
                if let Some(prev) = out.replace(frame_to_nv12(lib, c.frame, c.sw_frame)?) {
                    crate::video::recycle_nv12_planes(prev.y, prev.uv);
                }
            }
            Ok(out)
        }
    }
}

impl VideoDecoder for FfmpegDecoder {
    fn decode(&mut self, au: &[u8]) -> Result<Option<Nv12Frame>, VideoError> {
        if au.is_empty() {
            return Err(VideoError::Codec("empty access unit".into()));
        }
        let mut res = self.decode_once(au);
        if res.is_err() {
            if self.kind != BackendKind::Software
                && !self.produced
                && crate::video::is_keyframe(self.codec, au)
            {
                // Hardware backend could not decode even the first keyframe (unsupported profile,
                // session limit, ...): step through remaining backends (ending at software).
                while !self.remaining.is_empty() {
                    let next_kind = self.remaining.remove(0);
                    if let Ok(ctx) = Ctx::open(self.codec, next_kind) {
                        self.ctx = ctx;
                        self.kind = next_kind;
                        self.pts = 0;
                        res = self.decode_once(au);
                        if res.is_ok() {
                            break;
                        }
                    }
                }
            } else {
                // SAFETY: valid context; drops references to the damaged stream state, the
                // caller asks for a keyframe next.
                unsafe { (self.ctx.lib.avcodec_flush_buffers)(self.ctx.codec_ctx) };
            }
        }
        if matches!(res, Ok(Some(_))) {
            self.produced = true;
        }
        res
    }

    fn backend(&self) -> &'static str {
        self.kind.name()
    }
}

fn is_hw_format(lib: &Lib, fmt: c_int) -> bool {
    fmt >= 0 && (fmt == lib.pix_cuda || fmt == lib.pix_vaapi || fmt == lib.pix_drm_prime)
}

/// Copy a decoded frame (hardware or software) into tight NV12.
///
/// # Safety
/// `frame` holds a frame just returned by `avcodec_receive_frame`; `sw` is an allocated frame.
unsafe fn frame_to_nv12(
    lib: &Lib,
    frame: *mut ff::AVFrame,
    sw: *mut ff::AVFrame,
) -> Result<Nv12Frame, VideoError> {
    // SAFETY: see the function contract; plane pointers are read only within the stride/height
    // bounds libavcodec guarantees for the frame's format and (cropped) dimensions.
    unsafe {
        let f = &*frame;
        let full_range = if lib.is_v63() {
            ff::read_at::<c_int>(frame.cast(), ff::v63_offsets::FRAME_COLOR_RANGE)
                == ff::AVCOL_RANGE_JPEG
        } else {
            false
        };
        let (width, height) = (f.width as usize, f.height as usize);
        if width == 0 || height == 0 {
            return Err(VideoError::Codec("empty picture".into()));
        }
        let has_hw_frames = if lib.is_v63() {
            !ff::read_at::<*mut ff::AVBufferRef>(frame.cast(), ff::v63_offsets::FRAME_HW_FRAMES_CTX)
                .is_null()
        } else {
            false
        };
        let mut src: &ff::AVFrame = f;
        if is_hw_format(lib, f.format) || has_hw_frames {
            (lib.av_frame_unref)(sw);
            if lib.pix_nv12 >= 0 {
                (*sw).format = lib.pix_nv12;
            }
            let mut r = (lib.av_hwframe_transfer_data)(sw, frame, 0);
            if r < 0 {
                // Let the hwframes backend pick its native software download format (e.g. YUV420P).
                (lib.av_frame_unref)(sw);
                r = (lib.av_hwframe_transfer_data)(sw, frame, 0);
            }
            if r < 0 {
                return Err(codec_err(lib, "av_hwframe_transfer_data", r));
            }
            src = &*sw;
        }
        let fmt = src.format;
        let cw = width.div_ceil(2);
        let ch = height.div_ceil(2);
        let copy_rows = |plane: usize, rows: usize, bytes: usize, dst: &mut [u8], dst_stride| {
            let (base, stride) = (src.data[plane], src.linesize[plane] as isize);
            for row in 0..rows {
                let line = std::slice::from_raw_parts(base.offset(row as isize * stride), bytes);
                dst[row * dst_stride..row * dst_stride + bytes].copy_from_slice(line);
            }
        };
        if fmt >= 0 && (fmt == lib.pix_yuv444p || fmt == lib.pix_yuvj444p) {
            let (mut y, mut uv) =
                crate::video::take_nv12_planes(width * height, width * 2 * height);
            copy_rows(0, height, width, &mut y, width);
            for row in 0..height {
                let u = std::slice::from_raw_parts(
                    src.data[1].offset(row as isize * src.linesize[1] as isize),
                    width,
                );
                let v = std::slice::from_raw_parts(
                    src.data[2].offset(row as isize * src.linesize[2] as isize),
                    width,
                );
                let out = &mut uv[row * width * 2..(row + 1) * width * 2];
                for (i, (&uu, &vv)) in u.iter().zip(v).enumerate() {
                    out[2 * i] = uu;
                    out[2 * i + 1] = vv;
                }
            }
            let full_range = full_range || fmt == lib.pix_yuvj444p;
            return Ok(Nv12Frame {
                width: width as u32,
                height: height as u32,
                y,
                y_stride: width,
                uv,
                uv_stride: width * 2,
                full_range,
                chroma_444: true,
            });
        }
        if fmt < 0
            || (fmt != lib.pix_nv12
                && fmt != lib.pix_yuv420p
                && fmt != lib.pix_yuvj420p
                && fmt != lib.pix_p010le)
        {
            return Err(VideoError::Codec(format!("unsupported pixel format {fmt}")));
        }
        let (mut y, mut uv) = crate::video::take_nv12_planes(width * height, cw * 2 * ch);
        if fmt == lib.pix_nv12 {
            copy_rows(0, height, width, &mut y, width);
            copy_rows(1, ch, cw * 2, &mut uv, cw * 2);
        } else if fmt >= 0 && (fmt == lib.pix_yuv420p || fmt == lib.pix_yuvj420p) {
            copy_rows(0, height, width, &mut y, width);
            for row in 0..ch {
                let u = std::slice::from_raw_parts(
                    src.data[1].offset(row as isize * src.linesize[1] as isize),
                    cw,
                );
                let v = std::slice::from_raw_parts(
                    src.data[2].offset(row as isize * src.linesize[2] as isize),
                    cw,
                );
                let out = &mut uv[row * cw * 2..(row + 1) * cw * 2];
                for (i, (&uu, &vv)) in u.iter().zip(v).enumerate() {
                    out[2 * i] = uu;
                    out[2 * i + 1] = vv;
                }
            }
        } else if fmt >= 0 && fmt == lib.pix_p010le {
            // 10-bit semi-planar MSBs in high byte of each u16 -> 8-bit NV12.
            for row in 0..height {
                let line = std::slice::from_raw_parts(
                    src.data[0].offset(row as isize * src.linesize[0] as isize),
                    width * 2,
                );
                for x in 0..width {
                    y[row * width + x] = line[2 * x + 1];
                }
            }
            for row in 0..ch {
                let line = std::slice::from_raw_parts(
                    src.data[1].offset(row as isize * src.linesize[1] as isize),
                    cw * 4,
                );
                for x in 0..cw * 2 {
                    uv[row * cw * 2 + x] = line[2 * x + 1];
                }
            }
        }
        let full_range = full_range || (fmt >= 0 && fmt == lib.pix_yuvj420p);
        Ok(Nv12Frame {
            width: width as u32,
            height: height as u32,
            y,
            y_stride: width,
            uv,
            uv_stride: cw * 2,
            full_range,
            chroma_444: false,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Phase 6: Linux origin hardware video encoder (`nvenc` / `vaapi` / `v4l2m2m` via libavcodec)
// ---------------------------------------------------------------------------------------------

/// Low-delay Annex-B video encoder for the Phase 6 Linux window sender. Probes hardware encoders
/// (`hevc_nvenc`/`h264_nvenc`, `h264_v4l2m2m`/`hevc_v4l2m2m`) in the loaded FFmpeg runtime (when
/// `is_v63()` holds); when only the decoder-only minimal bundle is present, [`FfmpegEncoder::probe`]
/// returns `Err(VideoError::Unavailable)` and the sender streams lossless LZ4 delta tiles.
pub struct FfmpegEncoder {
    lib: &'static Lib,
    codec_ctx: *mut ff::AVCodecContext,
    frame: *mut ff::AVFrame,
    hw_frame: *mut ff::AVFrame,
    pkt: *mut ff::AVPacket,
    hw_frames: *mut ff::AVBufferRef,
    hw_dev: *mut ff::AVBufferRef,
    params: VideoParams,
    backend_name: &'static str,
    pts: i64,
}

// SAFETY: owns its FFmpeg context/frame/packet exclusively (`!Sync`, `Send`).
unsafe impl Send for FfmpegEncoder {}

impl Drop for FfmpegEncoder {
    fn drop(&mut self) {
        // SAFETY: frees only pointers allocated by `FfmpegEncoder::open`.
        unsafe {
            (self.lib.av_packet_free)(&mut self.pkt);
            (self.lib.av_frame_free)(&mut self.hw_frame);
            (self.lib.av_frame_free)(&mut self.frame);
            (self.lib.avcodec_free_context)(&mut self.codec_ctx);
            (self.lib.av_buffer_unref)(&mut self.hw_frames);
            (self.lib.av_buffer_unref)(&mut self.hw_dev);
        }
    }
}

const HEVC_ENC_CANDS: &[(&std::ffi::CStr, &str)] = &[
    (c"hevc_nvenc", "nvenc-hevc"),
    (c"hevc_vaapi", "vaapi-hevc"),
    (c"hevc_v4l2m2m", "v4l2-hevc"),
];
const H264_ENC_CANDS: &[(&std::ffi::CStr, &str)] = &[
    (c"h264_nvenc", "nvenc-h264"),
    (c"h264_vaapi", "vaapi-h264"),
    (c"h264_v4l2m2m", "v4l2-h264"),
];

impl FfmpegEncoder {
    /// Probe whether a usable low-delay hardware encoder exists for `codec`.
    pub fn probe(codec: VideoCodec) -> Result<&'static str, VideoError> {
        let params = VideoParams {
            codec,
            width: 256,
            height: 256,
            fps: 60,
            bitrate_bps: 8_000_000,
            chroma_444: false,
        };
        let enc = Self::new(params)?;
        Ok(enc.backend_name)
    }

    /// Probe whether HEVC YUV 4:4:4 hardware encoding (`hevc_nvenc`) is available.
    pub fn probe_hevc_444() -> Result<&'static str, VideoError> {
        let params = VideoParams {
            codec: VideoCodec::Hevc,
            width: 256,
            height: 256,
            fps: 60,
            bitrate_bps: 8_000_000,
            chroma_444: true,
        };
        let enc = Self::new(params)?;
        Ok(enc.backend_name)
    }

    pub fn new(params: VideoParams) -> Result<Self, VideoError> {
        let lib = ff::lib().map_err(VideoError::Unavailable)?;
        if !lib.is_v63() || lib.pix_nv12 < 0 {
            return Err(VideoError::Unavailable(
                "FFmpeg v63 NV12 encoder runtime not loaded".into(),
            ));
        }
        if params.chroma_444 && (params.codec != VideoCodec::Hevc || lib.pix_yuv444p < 0) {
            return Err(VideoError::Unavailable(
                "YUV 4:4:4 encoding requires HEVC and yuv444p support".into(),
            ));
        }
        let pref = std::env::var("WB_VIDEO_ENCODER")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase());
        let cands = match params.codec {
            VideoCodec::Hevc => HEVC_ENC_CANDS,
            VideoCodec::H264 => H264_ENC_CANDS,
        };
        let mut last = VideoError::Unavailable("no hardware encoder in FFmpeg build".into());
        for &(cname, base_label) in cands {
            if let Some(p) = pref.as_deref()
                && !base_label.starts_with(p)
            {
                continue;
            }
            if params.chroma_444 && cname != c"hevc_nvenc" {
                continue;
            }
            let label = if params.chroma_444 {
                "nvenc-hevc-444"
            } else {
                base_label
            };
            match Self::open_named(lib, cname, label, params) {
                Ok(enc) => return Ok(enc),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn open_named(
        lib: &'static Lib,
        cname: &std::ffi::CStr,
        backend_name: &'static str,
        params: VideoParams,
    ) -> Result<Self, VideoError> {
        // SAFETY: checks every pointer; frees via `Drop` on any failure after `this` is built.
        unsafe {
            let enc = (lib.avcodec_find_encoder_by_name)(cname.as_ptr());
            if enc.is_null() {
                return Err(VideoError::Unavailable(format!(
                    "encoder {} not present in libavcodec",
                    cname.to_string_lossy()
                )));
            }
            let ctx = (lib.avcodec_alloc_context3)(enc);
            let frame = (lib.av_frame_alloc)();
            let pkt = (lib.av_packet_alloc)();
            let mut this = FfmpegEncoder {
                lib,
                codec_ctx: ctx,
                frame,
                hw_frame: ptr::null_mut(),
                pkt,
                hw_frames: ptr::null_mut(),
                hw_dev: ptr::null_mut(),
                params,
                backend_name,
                pts: 0,
            };
            if this.codec_ctx.is_null() || this.frame.is_null() || this.pkt.is_null() {
                return Err(VideoError::Unavailable("out of memory".into()));
            }
            let w = (params.width & !1).max(64) as c_int;
            let h = (params.height & !1).max(64) as c_int;
            let fps = params.fps.clamp(1, 240) as c_int;
            ff::write_at::<i64>(
                this.codec_ctx,
                ff::v63_offsets::CTX_BIT_RATE,
                i64::from(params.bitrate_bps),
            );
            ff::write_at::<[c_int; 2]>(this.codec_ctx, ff::v63_offsets::CTX_TIME_BASE, [1, fps]);
            ff::write_at::<[c_int; 2]>(this.codec_ctx, ff::v63_offsets::CTX_FRAMERATE, [fps, 1]);
            ff::write_at::<c_int>(this.codec_ctx, ff::v63_offsets::CTX_WIDTH, w);
            ff::write_at::<c_int>(this.codec_ctx, ff::v63_offsets::CTX_HEIGHT, h);
            ff::write_at::<c_int>(this.codec_ctx, ff::v63_offsets::CTX_MAX_B_FRAMES, 0);
            ff::write_at::<c_int>(this.codec_ctx, ff::v63_offsets::CTX_GOP_SIZE, fps * 2);

            let is_vaapi = cname == c"hevc_vaapi" || cname == c"h264_vaapi";
            let sw_fmt = if params.chroma_444 {
                lib.pix_yuv444p
            } else {
                lib.pix_nv12
            };
            if is_vaapi {
                this.hw_dev = create_hw_device(
                    lib,
                    lib.hw_vaapi,
                    "vaapi",
                    &["/dev/dri/renderD128", "/dev/dri/renderD129"],
                )?;
                this.hw_frames = (lib.av_hwframe_ctx_alloc)(this.hw_dev);
                if this.hw_frames.is_null() {
                    return Err(VideoError::Unavailable(
                        "av_hwframe_ctx_alloc failed".into(),
                    ));
                }
                let fctx =
                    ff::read_at::<*mut u8>(this.hw_frames.cast(), ff::v63_offsets::BUF_REF_DATA);
                ff::write_at::<c_int>(fctx, ff::v63_offsets::HW_FRAMES_FORMAT, lib.pix_vaapi);
                ff::write_at::<c_int>(fctx, ff::v63_offsets::HW_FRAMES_SW_FORMAT, lib.pix_nv12);
                ff::write_at::<c_int>(fctx, ff::v63_offsets::HW_FRAMES_WIDTH, w);
                ff::write_at::<c_int>(fctx, ff::v63_offsets::HW_FRAMES_HEIGHT, h);
                ff::write_at::<c_int>(fctx, ff::v63_offsets::HW_FRAMES_INITIAL_POOL_SIZE, 8);
                let ir = (lib.av_hwframe_ctx_init)(this.hw_frames);
                if ir < 0 {
                    return Err(codec_err(lib, "av_hwframe_ctx_init", ir));
                }
                ff::write_at::<c_int>(this.codec_ctx, ff::v63_offsets::CTX_PIX_FMT, lib.pix_vaapi);
                let href = (lib.av_buffer_ref)(this.hw_frames);
                ff::write_at::<*mut ff::AVBufferRef>(
                    this.codec_ctx,
                    ff::v63_offsets::CTX_HW_FRAMES_CTX,
                    href,
                );
                this.hw_frame = (lib.av_frame_alloc)();
                if this.hw_frame.is_null() {
                    return Err(VideoError::Unavailable("out of memory".into()));
                }
            } else {
                ff::write_at::<c_int>(this.codec_ctx, ff::v63_offsets::CTX_PIX_FMT, sw_fmt);
            }

            let opt_obj = this.codec_ctx.cast();
            if is_vaapi {
                let _ = (lib.av_opt_set_int)(opt_obj, c"async_depth".as_ptr(), 1, 0);
            } else {
                let _ = (lib.av_opt_set)(opt_obj, c"preset".as_ptr(), c"p1".as_ptr(), 0);
                let _ = (lib.av_opt_set)(opt_obj, c"tune".as_ptr(), c"ull".as_ptr(), 0);
                let _ = (lib.av_opt_set_int)(opt_obj, c"zerolatency".as_ptr(), 1, 0);
                if params.chroma_444 {
                    let _ = (lib.av_opt_set)(opt_obj, c"profile".as_ptr(), c"rext".as_ptr(), 0);
                }
            }
            let _ = (lib.av_opt_set_int)(opt_obj, c"colorspace".as_ptr(), 1, 0);
            let _ = (lib.av_opt_set_int)(opt_obj, c"color_primaries".as_ptr(), 1, 0);
            let _ = (lib.av_opt_set_int)(opt_obj, c"color_trc".as_ptr(), 1, 0);
            let _ = (lib.av_opt_set_int)(opt_obj, c"color_range".as_ptr(), 1, 0);

            let r = (lib.avcodec_open2)(this.codec_ctx, enc, ptr::null_mut());
            if r < 0 {
                return Err(codec_err(lib, "avcodec_open2(encoder)", r));
            }
            (*this.frame).format = sw_fmt;
            (*this.frame).width = w;
            (*this.frame).height = h;
            let br = (lib.av_frame_get_buffer)(this.frame, 32);
            if br < 0 {
                return Err(codec_err(lib, "av_frame_get_buffer", br));
            }
            Ok(this)
        }
    }

    pub fn backend(&self) -> &'static str {
        self.backend_name
    }

    pub fn params(&self) -> VideoParams {
        self.params
    }

    /// Encode one tightly-packed `w x h` BGRA frame (`w == params.width`, `h == params.height`).
    pub fn encode_bgra(
        &mut self,
        bgra: &[u8],
        force_idr: bool,
    ) -> Result<Option<EncodedFrame>, VideoError> {
        let lib = self.lib;
        // SAFETY: `self.frame`, `self.pkt`, and `self.codec_ctx` were opened and sized by `new`.
        unsafe {
            let wr = (lib.av_frame_make_writable)(self.frame);
            if wr < 0 {
                return Err(codec_err(lib, "av_frame_make_writable", wr));
            }
            let w = (*self.frame).width as u32;
            let h = (*self.frame).height as u32;
            if self.params.chroma_444 {
                let y_stride = (*self.frame).linesize[0] as usize;
                let u_stride = (*self.frame).linesize[1] as usize;
                let v_stride = (*self.frame).linesize[2] as usize;
                let y_slice =
                    std::slice::from_raw_parts_mut((*self.frame).data[0], y_stride * h as usize);
                let u_slice =
                    std::slice::from_raw_parts_mut((*self.frame).data[1], u_stride * h as usize);
                let v_slice =
                    std::slice::from_raw_parts_mut((*self.frame).data[2], v_stride * h as usize);
                bgra_to_yuv444_planar(
                    bgra, w, h, y_slice, y_stride, u_slice, u_stride, v_slice, v_stride,
                );
            } else {
                let y_stride = (*self.frame).linesize[0] as usize;
                let uv_stride = (*self.frame).linesize[1] as usize;
                let y_slice =
                    std::slice::from_raw_parts_mut((*self.frame).data[0], y_stride * h as usize);
                let uv_slice = std::slice::from_raw_parts_mut(
                    (*self.frame).data[1],
                    uv_stride * (h as usize).div_ceil(2),
                );
                bgra_to_nv12(bgra, w, h, y_slice, y_stride, uv_slice, uv_stride);
            }
            let send_frame = if !self.hw_frame.is_null() {
                (lib.av_frame_unref)(self.hw_frame);
                let gb = (lib.av_hwframe_get_buffer)(self.hw_frames, self.hw_frame, 0);
                if gb < 0 {
                    return Err(codec_err(lib, "av_hwframe_get_buffer", gb));
                }
                let tr = (lib.av_hwframe_transfer_data)(self.hw_frame, self.frame, 0);
                if tr < 0 {
                    return Err(codec_err(lib, "av_hwframe_transfer_data(enc)", tr));
                }
                (*self.hw_frame).pts = self.pts;
                (*self.hw_frame).pict_type = if force_idr { 1 } else { 0 };
                self.hw_frame
            } else {
                (*self.frame).pts = self.pts;
                // AV_PICTURE_TYPE_I = 1, AV_PICTURE_TYPE_NONE = 0
                (*self.frame).pict_type = if force_idr { 1 } else { 0 };
                self.frame
            };
            self.pts += 1;
            let sr = (lib.avcodec_send_frame)(self.codec_ctx, send_frame);
            if sr < 0 {
                return Err(codec_err(lib, "avcodec_send_frame", sr));
            }
            (lib.av_packet_unref)(self.pkt);
            let rr = (lib.avcodec_receive_packet)(self.codec_ctx, self.pkt);
            if rr == -ff::EAGAIN || rr == ff::AVERROR_EOF {
                return Ok(None);
            }
            if rr < 0 {
                return Err(codec_err(lib, "avcodec_receive_packet", rr));
            }
            let data = bytes::Bytes::copy_from_slice(std::slice::from_raw_parts(
                (*self.pkt).data,
                (*self.pkt).size as usize,
            ));
            let keyframe = ((*self.pkt).flags & ff::AV_PKT_FLAG_KEY) != 0
                || crate::video::is_keyframe(self.params.codec, &data);
            (lib.av_packet_unref)(self.pkt);
            Ok(Some(EncodedFrame { data, keyframe }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_candidate_order_respects_overrides() {
        assert_eq!(
            candidate_order(Some("software")),
            vec![BackendKind::Software]
        );
        assert_eq!(
            candidate_order(Some("vaapi")),
            vec![BackendKind::Vaapi, BackendKind::Software]
        );
        assert_eq!(
            candidate_order(Some("drm")),
            vec![BackendKind::Drm, BackendKind::Software]
        );
        assert_eq!(
            candidate_order(Some("v4l2")),
            vec![BackendKind::V4l2M2m, BackendKind::Software]
        );
        assert_eq!(
            candidate_order(Some("nvdec")),
            vec![BackendKind::Cuda, BackendKind::Software]
        );
        let def = candidate_order(None);
        assert_eq!(def.last(), Some(&BackendKind::Software));
        assert!(def.len() >= 3);
    }

    #[test]
    fn ffmpeg_encoder_decoder_round_trip_420_and_444() {
        for chroma_444 in [false, true] {
            let params = VideoParams {
                codec: VideoCodec::Hevc,
                width: 256,
                height: 256,
                fps: 60,
                bitrate_bps: 20_000_000,
                chroma_444,
            };
            let Ok(mut enc) = FfmpegEncoder::new(params) else {
                continue;
            };
            let Ok(mut dec) = FfmpegDecoder::new(VideoCodec::Hevc) else {
                continue;
            };
            let bgra = [0u8, 0, 255, 255].repeat(256 * 256);
            let mut au_opt = None;
            for i in 0..4 {
                if let Some(au) = enc.encode_bgra(&bgra, i == 0).expect("encode") {
                    au_opt = Some(au);
                    break;
                }
            }
            let au = au_opt.expect("access unit");
            let frame = dec.decode(&au.data).expect("decode").expect("frame");
            assert_eq!(frame.chroma_444, chroma_444);
            let rgb =
                crate::video::nv12_to_rgb(frame.y[0], frame.uv[0], frame.uv[1], frame.full_range);
            assert!(rgb[0] > 200 && rgb[1] < 40 && rgb[2] < 40, "got {rgb:?}");
        }
    }
}

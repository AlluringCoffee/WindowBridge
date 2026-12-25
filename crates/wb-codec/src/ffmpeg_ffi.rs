//! Runtime `dlopen` bindings to `libavutil` + `libavcodec` on Linux (`x86_64` and `aarch64`).
//!
//! Why `dlopen` instead of `ffmpeg-next` / `ffmpeg-sys-next`:
//! 1. Eliminates both `WTFPL`-licensed crates (`ffmpeg-next`, `ffmpeg-sys-next`) and `bindgen` from
//!    the build graph, keeping every Rust dependency within `deny.toml`'s permissive allow-list and
//!    allowing clean cross-compilation to `aarch64-unknown-linux-gnu` without C sysroot headers.
//! 2. Loads our bundled pure-LGPLv2.1 `$ORIGIN/lib/libavcodec.so.63` + `libavutil.so.61` first, and
//!    falls back cleanly to system FFmpeg 9/8/7/6/5 (`libavcodec.so.63..59`) when run outside a
//!    packaged directory; if no FFmpeg library is installed at all, `windowbridge` still starts and
//!    operates in lossless LZ4 tile mode instead of failing dynamic linking at launch.
//! 3. Uses `av_opt_set_int`, `av_get_pix_fmt`, and `av_hwdevice_find_type_by_name` so codec options,
//!    pixel-format IDs, and hwdevice IDs are resolved dynamically by name at runtime; direct struct
//!    writes beyond the frozen FFmpeg 3+ `AVFrame`/`AVPacket` headers are gated on `avcodec_major == 63`.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::path::PathBuf;
use std::ptr;
use std::sync::OnceLock;

pub type AVCodec = c_void;
pub type AVCodecContext = u8;
pub type AVBufferRef = c_void;
pub type AVDictionary = c_void;

pub const AV_LOG_ERROR: c_int = 16;
pub const AV_CODEC_ID_H264: c_int = 27;
pub const AV_CODEC_ID_HEVC: c_int = 172;
pub const AV_CODEC_FLAG_LOW_DELAY: i64 = 0x0008_0000;
pub const AV_CODEC_FLAG2_FAST: i64 = 0x0000_0001;
pub const FF_THREAD_SLICE: i64 = 2;
pub const AVCOL_RANGE_JPEG: c_int = 2;
pub const AV_PKT_FLAG_KEY: c_int = 0x0001;
pub const AVERROR_EOF: c_int = -541_478_725; // FFERRTAG('E','O','F',' ')
pub const EAGAIN: c_int = libc::EAGAIN;
pub const AV_PIX_FMT_NONE: c_int = -1;

/// Frozen prefix of `AVPacket` (identical across FFmpeg 5, 6, 7, 8, 9 on 64-bit LP64 Linux:
/// `buf=0, pts=8, dts=16, data=24, size=32, stream_index=36, flags=40`). Always allocated/freed by
/// `av_packet_alloc` / `av_packet_free`.
#[repr(C)]
pub struct AVPacket {
    pub buf: *mut AVBufferRef,
    pub pts: i64,
    pub dts: i64,
    pub data: *mut u8,
    pub size: c_int,
    pub stream_index: c_int,
    pub flags: c_int,
}

/// Frozen prefix of `AVFrame` (identical across FFmpeg 5, 6, 7, 8, 9 on 64-bit LP64 Linux:
/// `data=0, linesize=64, extended_data=96, width=104, height=108, nb_samples=112, format=116,
/// pict_type=120, sample_aspect_ratio=124, pts=136`). Always allocated/freed by `av_frame_alloc` /
/// `av_frame_free`.
#[repr(C)]
pub struct AVFrame {
    pub data: [*mut u8; 8],
    pub linesize: [c_int; 8],
    pub extended_data: *mut *mut u8,
    pub width: c_int,
    pub height: c_int,
    pub nb_samples: c_int,
    pub format: c_int,
    pub pict_type: c_int,
    pub sample_aspect_ratio_num: c_int,
    pub sample_aspect_ratio_den: c_int,
    pub pts: i64,
}

/// Verified FFmpeg 9.1 (`libavcodec 63` / `libavutil 61`) LP64 field offsets used only when
/// `Lib::is_v63()` holds.
pub mod v63_offsets {
    pub const FRAME_COLOR_RANGE: usize = 280;
    pub const FRAME_HW_FRAMES_CTX: usize = 328;
    pub const CTX_BIT_RATE: usize = 56;
    pub const CTX_FLAGS: usize = 64;
    pub const CTX_FLAGS2: usize = 68;
    pub const CTX_TIME_BASE: usize = 84;
    pub const CTX_FRAMERATE: usize = 100;
    pub const CTX_WIDTH: usize = 112;
    pub const CTX_HEIGHT: usize = 116;
    pub const CTX_PIX_FMT: usize = 136;
    pub const CTX_GET_FORMAT: usize = 192;
    pub const CTX_MAX_B_FRAMES: usize = 200;
    pub const CTX_GOP_SIZE: usize = 332;
    pub const CTX_HW_FRAMES_CTX: usize = 552;
    pub const CTX_HW_DEVICE_CTX: usize = 560;
    pub const CTX_THREAD_COUNT: usize = 656;
    pub const CTX_THREAD_TYPE: usize = 660;
    pub const BUF_REF_DATA: usize = 8;
    pub const HW_FRAMES_INITIAL_POOL_SIZE: usize = 56;
    pub const HW_FRAMES_FORMAT: usize = 60;
    pub const HW_FRAMES_SW_FORMAT: usize = 64;
    pub const HW_FRAMES_WIDTH: usize = 68;
    pub const HW_FRAMES_HEIGHT: usize = 72;
}

pub type GetFormatFn = unsafe extern "C" fn(*mut AVCodecContext, *const c_int) -> c_int;

pub struct Lib {
    pub avcodec_major: u32,
    pub avutil_major: u32,
    // Resolved pixel formats (`-1` if unknown in this build).
    pub pix_nv12: c_int,
    pub pix_yuv420p: c_int,
    pub pix_yuvj420p: c_int,
    pub pix_yuv444p: c_int,
    pub pix_yuvj444p: c_int,
    pub pix_p010le: c_int,
    pub pix_cuda: c_int,
    pub pix_vaapi: c_int,
    pub pix_drm_prime: c_int,
    // Resolved hwdevice types (`0` = AV_HWDEVICE_TYPE_NONE if unsupported).
    pub hw_cuda: c_int,
    pub hw_vaapi: c_int,
    pub hw_drm: c_int,

    // libavutil symbols
    pub av_log_set_level: unsafe extern "C" fn(c_int),
    pub av_strerror: unsafe extern "C" fn(c_int, *mut c_char, usize) -> c_int,
    pub av_frame_alloc: unsafe extern "C" fn() -> *mut AVFrame,
    pub av_frame_free: unsafe extern "C" fn(*mut *mut AVFrame),
    pub av_frame_unref: unsafe extern "C" fn(*mut AVFrame),
    pub av_frame_get_buffer: unsafe extern "C" fn(*mut AVFrame, c_int) -> c_int,
    pub av_frame_make_writable: unsafe extern "C" fn(*mut AVFrame) -> c_int,
    pub av_hwdevice_ctx_create: unsafe extern "C" fn(
        *mut *mut AVBufferRef,
        c_int,
        *const c_char,
        *mut AVDictionary,
        c_int,
    ) -> c_int,
    pub av_hwframe_ctx_alloc: unsafe extern "C" fn(*mut AVBufferRef) -> *mut AVBufferRef,
    pub av_hwframe_ctx_init: unsafe extern "C" fn(*mut AVBufferRef) -> c_int,
    pub av_hwframe_get_buffer: unsafe extern "C" fn(*mut AVBufferRef, *mut AVFrame, c_int) -> c_int,
    pub av_hwframe_transfer_data:
        unsafe extern "C" fn(*mut AVFrame, *const AVFrame, c_int) -> c_int,
    pub av_buffer_ref: unsafe extern "C" fn(*const AVBufferRef) -> *mut AVBufferRef,
    pub av_buffer_unref: unsafe extern "C" fn(*mut *mut AVBufferRef),
    pub av_opt_set_int: unsafe extern "C" fn(*mut c_void, *const c_char, i64, c_int) -> c_int,
    pub av_opt_set: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, c_int) -> c_int,

    // libavcodec symbols
    pub avcodec_find_decoder: unsafe extern "C" fn(c_int) -> *const AVCodec,
    pub avcodec_find_decoder_by_name: unsafe extern "C" fn(*const c_char) -> *const AVCodec,
    pub avcodec_find_encoder_by_name: unsafe extern "C" fn(*const c_char) -> *const AVCodec,
    pub avcodec_alloc_context3: unsafe extern "C" fn(*const AVCodec) -> *mut AVCodecContext,
    pub avcodec_free_context: unsafe extern "C" fn(*mut *mut AVCodecContext),
    pub avcodec_open2:
        unsafe extern "C" fn(*mut AVCodecContext, *const AVCodec, *mut *mut AVDictionary) -> c_int,
    pub av_packet_alloc: unsafe extern "C" fn() -> *mut AVPacket,
    pub av_packet_free: unsafe extern "C" fn(*mut *mut AVPacket),
    pub av_new_packet: unsafe extern "C" fn(*mut AVPacket, c_int) -> c_int,
    pub av_packet_unref: unsafe extern "C" fn(*mut AVPacket),
    pub avcodec_send_packet: unsafe extern "C" fn(*mut AVCodecContext, *const AVPacket) -> c_int,
    pub avcodec_receive_frame: unsafe extern "C" fn(*mut AVCodecContext, *mut AVFrame) -> c_int,
    pub avcodec_send_frame: unsafe extern "C" fn(*mut AVCodecContext, *const AVFrame) -> c_int,
    pub avcodec_receive_packet: unsafe extern "C" fn(*mut AVCodecContext, *mut AVPacket) -> c_int,
    pub avcodec_flush_buffers: unsafe extern "C" fn(*mut AVCodecContext),
}

impl Lib {
    /// True when loaded against FFmpeg 9 (`libavcodec 63`, `libavutil 61`) on 64-bit Linux.
    pub fn is_v63(&self) -> bool {
        cfg!(target_pointer_width = "64") && self.avcodec_major == 63 && self.avutil_major == 61
    }
}

fn exe_lib_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let real = std::fs::canonicalize(&exe).unwrap_or(exe);
    Some(real.parent()?.join("lib"))
}

unsafe fn dlopen_any(candidates: &[String], flags: c_int) -> Option<*mut c_void> {
    for c in candidates {
        let Ok(cs) = CString::new(c.as_str()) else {
            continue;
        };
        // SAFETY: valid NUL-terminated library name/path.
        let h = unsafe { libc::dlopen(cs.as_ptr(), flags) };
        if !h.is_null() {
            return Some(h);
        }
    }
    None
}

unsafe fn sym<T: Copy>(handle: *mut c_void, name: &CStr) -> Result<T, String> {
    // SAFETY: valid library handle and symbol name; caller ensures `T` is a fn pointer.
    let p = unsafe { libc::dlsym(handle, name.as_ptr()) };
    if p.is_null() {
        return Err(format!("missing FFmpeg symbol {}", name.to_string_lossy()));
    }
    debug_assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
    // SAFETY: `T` is a function pointer (verified size == `*mut c_void`) resolved from `dlsym`.
    Ok(unsafe { std::mem::transmute_copy(&p) })
}

fn load_lib() -> Result<Lib, String> {
    let mut util_cands = Vec::new();
    let mut codec_cands = Vec::new();
    let mut preferred_dirs = Vec::new();
    if let Ok(env_dir) = std::env::var("WB_FFMPEG_LIB_DIR") {
        let p = PathBuf::from(env_dir.trim());
        if !p.as_os_str().is_empty() {
            preferred_dirs.push(p);
        }
    }
    if let Some(dir) = exe_lib_dir() {
        preferred_dirs.push(dir);
    }
    for dir in preferred_dirs {
        for (u, c) in [(61, 63), (60, 62), (59, 61), (58, 60), (57, 59)] {
            let up = dir.join(format!("libavutil.so.{u}"));
            let cp = dir.join(format!("libavcodec.so.{c}"));
            if up.exists() && cp.exists() {
                util_cands.push(up.to_string_lossy().into_owned());
                codec_cands.push(cp.to_string_lossy().into_owned());
            }
        }
    }
    for u in [61, 60, 59, 58, 57] {
        util_cands.push(format!("libavutil.so.{u}"));
    }
    for c in [63, 62, 61, 60, 59] {
        codec_cands.push(format!("libavcodec.so.{c}"));
    }

    // SAFETY: loads libavutil with RTLD_GLOBAL first so libavcodec resolves its avutil symbols
    // against the exact paired library (including our bundled `$ORIGIN/lib` copy). Handles are
    // intentionally kept loaded for the lifetime of the process.
    unsafe {
        let h_util =
            dlopen_any(&util_cands, libc::RTLD_NOW | libc::RTLD_GLOBAL).ok_or_else(|| {
                "libavutil.so (FFmpeg) not found in bundle lib/ or system library path".to_string()
            })?;
        let h_codec =
            dlopen_any(&codec_cands, libc::RTLD_NOW | libc::RTLD_LOCAL).ok_or_else(|| {
                "libavcodec.so (FFmpeg) not found in bundle lib/ or system library path".to_string()
            })?;

        let avutil_version: unsafe extern "C" fn() -> c_uint = sym(h_util, c"avutil_version")?;
        let avcodec_version: unsafe extern "C" fn() -> c_uint = sym(h_codec, c"avcodec_version")?;
        let av_get_pix_fmt: unsafe extern "C" fn(*const c_char) -> c_int =
            sym(h_util, c"av_get_pix_fmt")?;
        let av_hwdevice_find_type_by_name: unsafe extern "C" fn(*const c_char) -> c_int =
            sym(h_util, c"av_hwdevice_find_type_by_name")?;

        let av_log_set_level: unsafe extern "C" fn(c_int) = sym(h_util, c"av_log_set_level")?;
        av_log_set_level(AV_LOG_ERROR);

        Ok(Lib {
            avutil_major: avutil_version() >> 16,
            avcodec_major: avcodec_version() >> 16,
            pix_nv12: av_get_pix_fmt(c"nv12".as_ptr()),
            pix_yuv420p: av_get_pix_fmt(c"yuv420p".as_ptr()),
            pix_yuvj420p: av_get_pix_fmt(c"yuvj420p".as_ptr()),
            pix_yuv444p: av_get_pix_fmt(c"yuv444p".as_ptr()),
            pix_yuvj444p: av_get_pix_fmt(c"yuvj444p".as_ptr()),
            pix_p010le: av_get_pix_fmt(c"p010le".as_ptr()),
            pix_cuda: av_get_pix_fmt(c"cuda".as_ptr()),
            pix_vaapi: av_get_pix_fmt(c"vaapi".as_ptr()),
            pix_drm_prime: av_get_pix_fmt(c"drm_prime".as_ptr()),
            hw_cuda: av_hwdevice_find_type_by_name(c"cuda".as_ptr()),
            hw_vaapi: av_hwdevice_find_type_by_name(c"vaapi".as_ptr()),
            hw_drm: av_hwdevice_find_type_by_name(c"drm".as_ptr()),

            av_log_set_level,
            av_strerror: sym(h_util, c"av_strerror")?,
            av_frame_alloc: sym(h_util, c"av_frame_alloc")?,
            av_frame_free: sym(h_util, c"av_frame_free")?,
            av_frame_unref: sym(h_util, c"av_frame_unref")?,
            av_frame_get_buffer: sym(h_util, c"av_frame_get_buffer")?,
            av_frame_make_writable: sym(h_util, c"av_frame_make_writable")?,
            av_hwdevice_ctx_create: sym(h_util, c"av_hwdevice_ctx_create")?,
            av_hwframe_ctx_alloc: sym(h_util, c"av_hwframe_ctx_alloc")?,
            av_hwframe_ctx_init: sym(h_util, c"av_hwframe_ctx_init")?,
            av_hwframe_get_buffer: sym(h_util, c"av_hwframe_get_buffer")?,
            av_hwframe_transfer_data: sym(h_util, c"av_hwframe_transfer_data")?,
            av_buffer_ref: sym(h_util, c"av_buffer_ref")?,
            av_buffer_unref: sym(h_util, c"av_buffer_unref")?,
            av_opt_set_int: sym(h_util, c"av_opt_set_int")?,
            av_opt_set: sym(h_util, c"av_opt_set")?,

            avcodec_find_decoder: sym(h_codec, c"avcodec_find_decoder")?,
            avcodec_find_decoder_by_name: sym(h_codec, c"avcodec_find_decoder_by_name")?,
            avcodec_find_encoder_by_name: sym(h_codec, c"avcodec_find_encoder_by_name")?,
            avcodec_alloc_context3: sym(h_codec, c"avcodec_alloc_context3")?,
            avcodec_free_context: sym(h_codec, c"avcodec_free_context")?,
            avcodec_open2: sym(h_codec, c"avcodec_open2")?,
            av_packet_alloc: sym(h_codec, c"av_packet_alloc")?,
            av_packet_free: sym(h_codec, c"av_packet_free")?,
            av_new_packet: sym(h_codec, c"av_new_packet")?,
            av_packet_unref: sym(h_codec, c"av_packet_unref")?,
            avcodec_send_packet: sym(h_codec, c"avcodec_send_packet")?,
            avcodec_receive_frame: sym(h_codec, c"avcodec_receive_frame")?,
            avcodec_send_frame: sym(h_codec, c"avcodec_send_frame")?,
            avcodec_receive_packet: sym(h_codec, c"avcodec_receive_packet")?,
            avcodec_flush_buffers: sym(h_codec, c"avcodec_flush_buffers")?,
        })
    }
}

pub fn lib() -> Result<&'static Lib, String> {
    static LIB: OnceLock<Result<Lib, String>> = OnceLock::new();
    LIB.get_or_init(load_lib).as_ref().map_err(Clone::clone)
}

pub fn strerror(lib: &Lib, what: &str, code: c_int) -> String {
    let mut buf = [0 as c_char; 128];
    // SAFETY: valid 128-byte buffer; av_strerror NUL-terminates within size.
    let msg = unsafe {
        if (lib.av_strerror)(code, buf.as_mut_ptr(), buf.len()) < 0 {
            format!("error {code}")
        } else {
            CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
        }
    };
    format!("{what}: {msg}")
}

/// Write a field at `byte_offset` on a v63 `AVCodecContext` or `AVFrame`.
///
/// # Safety
/// Caller must ensure `base` points to a valid v63 struct (`lib.is_v63()`) and `T` matches the C
/// field type at `byte_offset`.
pub unsafe fn write_at<T>(base: *mut u8, byte_offset: usize, val: T) {
    // SAFETY: upheld by caller (`v63_offsets` verified against FFmpeg 9.1 LP64).
    unsafe { ptr::write(base.add(byte_offset).cast::<T>(), val) };
}

/// Read a field at `byte_offset` on a v63 `AVCodecContext` or `AVFrame`.
///
/// # Safety
/// Caller must ensure `base` points to a valid v63 struct (`lib.is_v63()`) and `T` matches the C
/// field type at `byte_offset`.
pub unsafe fn read_at<T: Copy>(base: *const u8, byte_offset: usize) -> T {
    // SAFETY: upheld by caller (`v63_offsets` verified against FFmpeg 9.1 LP64).
    unsafe { ptr::read(base.add(byte_offset).cast::<T>()) }
}

//! Windows viewer-side hardware NVDEC decoder (`nvcuvid.dll` + `nvcuda.dll`, loaded dynamically).
//!
//! Zero bundled proprietary DLLs: loads the NVIDIA driver's `nvcuda.dll` and `nvcuvid.dll` from
//! `System32` at runtime (`LOAD_LIBRARY_SEARCH_SYSTEM32`), returning [`VideoError::Unavailable`]
//! on non-NVIDIA systems so [`crate::mf::MfDecoder`] takes over seamlessly.
//!
//! Low-latency configuration: `ulMaxDisplayDelay = 0`, `ulMaxNumDecodeSurfaces = 8`,
//! `CUVID_PKT_ENDOFPICTURE`, and pooled tight NV12 output planes.

use std::ffi::{c_int, c_ulong, c_void};
use std::ptr;
use std::sync::OnceLock;
use wb_codec::video::{Nv12Frame, VideoCodec, VideoDecoder, VideoError};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{s, w};

type CuResult = c_int;
type CuDevice = c_int;
type CuContext = *mut c_void;
type CuDevicePtr = u64;
type CuVideoDecoder = *mut c_void;
type CuVideoParser = *mut c_void;
type CuVideoCtxLock = *mut c_void;
/// Windows x64 LLP64 `unsigned long` (`tcu_ulong` in NVIDIA's `cuviddec.h` / `nvcuvid.h`).
type CuUlong = c_ulong;

const CUDA_SUCCESS: CuResult = 0;
const CUDA_VIDEO_CODEC_H264: c_int = 4;
const CUDA_VIDEO_CODEC_HEVC: c_int = 8;
const CUDA_VIDEO_CHROMA_420: c_int = 1;
const CUDA_VIDEO_CHROMA_444: c_int = 3;
const CUDA_VIDEO_SURFACE_NV12: c_int = 0;
const CUDA_VIDEO_SURFACE_YUV444: c_int = 2;
const CUDA_VIDEO_DEINTERLACE_WEAVE: c_int = 0;
const CUDA_VIDEO_CREATE_PREFER_CUVID: CuUlong = 4;
const CUVID_PKT_ENDOFPICTURE: CuUlong = 0x08;
const CU_MEMORYTYPE_HOST: c_int = 1;
const CU_MEMORYTYPE_DEVICE: c_int = 2;

#[repr(C)]
struct CudaMemcpy2D {
    src_x_in_bytes: usize,
    src_y: usize,
    src_memory_type: c_int,
    src_host: *const c_void,
    src_device: CuDevicePtr,
    src_array: *mut c_void,
    src_pitch: usize,
    dst_x_in_bytes: usize,
    dst_y: usize,
    dst_memory_type: c_int,
    dst_host: *mut c_void,
    dst_device: CuDevicePtr,
    dst_array: *mut c_void,
    dst_pitch: usize,
    width_in_bytes: usize,
    height: usize,
}

#[repr(C)]
struct CuvidDecodeCaps {
    codec_type: c_int,
    chroma_format: c_int,
    bit_depth_minus8: u32,
    reserved1: [u32; 3],
    is_supported: u8,
    num_nvdecs: u8,
    output_format_mask: u16,
    max_width: u32,
    max_height: u32,
    max_mb_count: u32,
    min_width: u16,
    min_height: u16,
    is_histogram_supported: u8,
    counter_bit_depth: u8,
    max_histogram_bins: u16,
    is_decode_stats_supported: u8,
    reserved4: [u8; 3],
    reserved3: [u32; 9],
}

#[repr(C)]
struct CuvidDecodeCreateInfo {
    ul_width: CuUlong,
    ul_height: CuUlong,
    ul_num_decode_surfaces: CuUlong,
    codec_type: c_int,
    chroma_format: c_int,
    ul_creation_flags: CuUlong,
    bit_depth_minus8: CuUlong,
    ul_intra_decode_only: CuUlong,
    ul_max_width: CuUlong,
    ul_max_height: CuUlong,
    reserved1: CuUlong,
    display_area_left: i16,
    display_area_top: i16,
    display_area_right: i16,
    display_area_bottom: i16,
    output_format: c_int,
    deinterlace_mode: c_int,
    ul_target_width: CuUlong,
    ul_target_height: CuUlong,
    ul_num_output_surfaces: CuUlong,
    vid_lock: CuVideoCtxLock,
    target_rect_left: i16,
    target_rect_top: i16,
    target_rect_right: i16,
    target_rect_bottom: i16,
    enable_histogram: CuUlong,
    enable_decode_features: CuUlong,
    reserved2: [CuUlong; 3],
}

#[repr(C)]
struct CuvidReconfigureDecoderInfo {
    ul_width: u32,
    ul_height: u32,
    ul_target_width: u32,
    ul_target_height: u32,
    ul_num_decode_surfaces: u32,
    reserved1: [u32; 12],
    display_area_left: i16,
    display_area_top: i16,
    display_area_right: i16,
    display_area_bottom: i16,
    target_rect_left: i16,
    target_rect_top: i16,
    target_rect_right: i16,
    target_rect_bottom: i16,
    reserved2: [u32; 11],
}

#[repr(C)]
struct CuvidProcParams {
    progressive_frame: c_int,
    second_field: c_int,
    top_field_first: c_int,
    unpaired_field: c_int,
    reserved_flags: u32,
    reserved_zero: u32,
    raw_input_dptr: u64,
    raw_input_pitch: u32,
    raw_input_format: u32,
    raw_output_dptr: u64,
    raw_output_pitch: u32,
    reserved1: u32,
    output_stream: *mut c_void,
    reserved: [u32; 46],
    histogram_dptr: *mut u64,
    proc_ext: *mut c_void,
}

#[repr(C)]
struct CuVideoFormat {
    codec: c_int,
    frame_rate_num: u32,
    frame_rate_den: u32,
    progressive_sequence: u8,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
    min_num_decode_surfaces: u8,
    coded_width: u32,
    coded_height: u32,
    display_area_left: c_int,
    display_area_top: c_int,
    display_area_right: c_int,
    display_area_bottom: c_int,
    chroma_format: c_int,
    bitrate: u32,
    display_aspect_ratio_x: c_int,
    display_aspect_ratio_y: c_int,
    video_signal_desc_byte0: u8,
    color_primaries: u8,
    transfer_characteristics: u8,
    matrix_coefficients: u8,
    seqhdr_data_length: u32,
}

#[repr(C)]
struct CuvidSourceDataPacket {
    flags: CuUlong,
    payload_size: CuUlong,
    payload: *const u8,
    timestamp: i64,
}

#[repr(C)]
struct CuvidParserDispInfo {
    picture_index: c_int,
    progressive_frame: c_int,
    top_field_first: c_int,
    repeat_first_field: c_int,
    timestamp: i64,
}

type PfnVidSequenceCallback =
    Option<unsafe extern "system" fn(*mut c_void, *mut CuVideoFormat) -> c_int>;
type PfnVidDecodeCallback = Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> c_int>;
type PfnVidDisplayCallback =
    Option<unsafe extern "system" fn(*mut c_void, *mut CuvidParserDispInfo) -> c_int>;

#[repr(C)]
struct CuvidParserParams {
    codec_type: c_int,
    ul_max_num_decode_surfaces: u32,
    ul_clock_rate: u32,
    ul_error_threshold: u32,
    ul_max_display_delay: u32,
    bitfield: u32,
    u_reserved1: [u32; 4],
    p_user_data: *mut c_void,
    pfn_sequence_callback: PfnVidSequenceCallback,
    pfn_decode_picture: PfnVidDecodeCallback,
    pfn_display_picture: PfnVidDisplayCallback,
    pfn_get_operating_point: *mut c_void,
    pfn_get_sei_msg: *mut c_void,
    pv_reserved2: [*mut c_void; 5],
    p_ext_video_info: *mut c_void,
}

type CuInitFn = unsafe extern "system" fn(u32) -> CuResult;
type CuDeviceGetFn = unsafe extern "system" fn(*mut CuDevice, c_int) -> CuResult;
type CuDevicePrimaryCtxRetainFn = unsafe extern "system" fn(*mut CuContext, CuDevice) -> CuResult;
type CuDevicePrimaryCtxReleaseFn = unsafe extern "system" fn(CuDevice) -> CuResult;
type CuCtxPushCurrentFn = unsafe extern "system" fn(CuContext) -> CuResult;
type CuCtxPopCurrentFn = unsafe extern "system" fn(*mut CuContext) -> CuResult;
type CuMemcpy2DFn = unsafe extern "system" fn(*const CudaMemcpy2D) -> CuResult;

type CuvidGetDecoderCapsFn = unsafe extern "system" fn(*mut CuvidDecodeCaps) -> CuResult;
type CuvidCreateDecoderFn =
    unsafe extern "system" fn(*mut CuVideoDecoder, *mut CuvidDecodeCreateInfo) -> CuResult;
type CuvidDestroyDecoderFn = unsafe extern "system" fn(CuVideoDecoder) -> CuResult;
type CuvidReconfigureDecoderFn =
    unsafe extern "system" fn(CuVideoDecoder, *mut CuvidReconfigureDecoderInfo) -> CuResult;
type CuvidDecodePictureFn = unsafe extern "system" fn(CuVideoDecoder, *mut c_void) -> CuResult;
type CuvidMapVideoFrame64Fn = unsafe extern "system" fn(
    CuVideoDecoder,
    c_int,
    *mut CuDevicePtr,
    *mut u32,
    *mut CuvidProcParams,
) -> CuResult;
type CuvidUnmapVideoFrame64Fn = unsafe extern "system" fn(CuVideoDecoder, CuDevicePtr) -> CuResult;
type CuvidCtxLockCreateFn = unsafe extern "system" fn(*mut CuVideoCtxLock, CuContext) -> CuResult;
type CuvidCtxLockDestroyFn = unsafe extern "system" fn(CuVideoCtxLock) -> CuResult;
type CuvidCreateVideoParserFn =
    unsafe extern "system" fn(*mut CuVideoParser, *mut CuvidParserParams) -> CuResult;
type CuvidParseVideoDataFn =
    unsafe extern "system" fn(CuVideoParser, *mut CuvidSourceDataPacket) -> CuResult;
type CuvidDestroyVideoParserFn = unsafe extern "system" fn(CuVideoParser) -> CuResult;

struct Fns {
    _cuda_lib: HMODULE,
    _cuvid_lib: HMODULE,
    dev: CuDevice,
    cu_primary_retain: CuDevicePrimaryCtxRetainFn,
    cu_primary_release: CuDevicePrimaryCtxReleaseFn,
    cu_ctx_push: CuCtxPushCurrentFn,
    cu_ctx_pop: CuCtxPopCurrentFn,
    cu_memcpy2d: CuMemcpy2DFn,
    cuvid_get_decoder_caps: CuvidGetDecoderCapsFn,
    cuvid_create_decoder: CuvidCreateDecoderFn,
    cuvid_destroy_decoder: CuvidDestroyDecoderFn,
    cuvid_reconfigure_decoder: CuvidReconfigureDecoderFn,
    cuvid_decode_picture: CuvidDecodePictureFn,
    cuvid_map_video_frame: CuvidMapVideoFrame64Fn,
    cuvid_unmap_video_frame: CuvidUnmapVideoFrame64Fn,
    cuvid_ctx_lock_create: CuvidCtxLockCreateFn,
    cuvid_ctx_lock_destroy: CuvidCtxLockDestroyFn,
    cuvid_create_video_parser: CuvidCreateVideoParserFn,
    cuvid_parse_video_data: CuvidParseVideoDataFn,
    cuvid_destroy_video_parser: CuvidDestroyVideoParserFn,
}

// SAFETY: loaded NVIDIA driver entry points; CUDA contexts are retained on demand per CudaSession.
unsafe impl Send for Fns {}
unsafe impl Sync for Fns {}

struct CudaSession {
    fns: &'static Fns,
    ctx: CuContext,
    lock: CuVideoCtxLock,
}

// SAFETY: CUDA primary context + CUvideoctxlock are thread-safe when pushed/popped around calls.
unsafe impl Send for CudaSession {}
unsafe impl Sync for CudaSession {}

impl Drop for CudaSession {
    fn drop(&mut self) {
        // SAFETY: destroy video lock before releasing the retained primary context.
        unsafe {
            if !self.lock.is_null() {
                let _ = (self.fns.cuvid_ctx_lock_destroy)(self.lock);
            }
            let _ = (self.fns.cu_primary_release)(self.fns.dev);
        }
    }
}

impl CudaSession {
    fn acquire() -> Result<std::sync::Arc<Self>, String> {
        use std::sync::{Arc, Mutex, Weak};
        static ACTIVE: Mutex<Weak<CudaSession>> = Mutex::new(Weak::new());
        let mut g = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = g.upgrade() {
            return Ok(existing);
        }
        let fns = shared_fns()?;
        // SAFETY: retain primary context on demand; released when last Arc<CudaSession> drops.
        unsafe {
            let mut ctx: CuContext = ptr::null_mut();
            let r = (fns.cu_primary_retain)(&mut ctx, fns.dev);
            if r != CUDA_SUCCESS || ctx.is_null() {
                return Err(format!("cuDevicePrimaryCtxRetain failed: {r}"));
            }
            let mut lock: CuVideoCtxLock = ptr::null_mut();
            let r = (fns.cuvid_ctx_lock_create)(&mut lock, ctx);
            if r != CUDA_SUCCESS || lock.is_null() {
                let _ = (fns.cu_primary_release)(fns.dev);
                return Err(format!("cuvidCtxLockCreate failed: {r}"));
            }
            let sess = Arc::new(Self { fns, ctx, lock });
            *g = Arc::downgrade(&sess);
            Ok(sess)
        }
    }
}

fn load_sym<T>(lib: HMODULE, name: windows::core::PCSTR, label: &str) -> Result<T, String> {
    // SAFETY: `lib` is a valid loaded DLL module and `name` is NUL-terminated.
    let p = unsafe { GetProcAddress(lib, name) }
        .ok_or_else(|| format!("missing NVIDIA symbol {label}"))?;
    // SAFETY: all loaded entry points use the standard Windows x64 ABI (`extern "system"`).
    Ok(unsafe { std::mem::transmute_copy(&p) })
}

fn shared_fns() -> Result<&'static Fns, String> {
    static FNS: OnceLock<Result<Fns, String>> = OnceLock::new();
    FNS.get_or_init(|| {
        // SAFETY: load NVIDIA CUDA and NVDEC driver DLLs strictly from System32.
        unsafe {
            let cuda_lib = LoadLibraryExW(w!("nvcuda.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
                .map_err(|e| format!("nvcuda.dll unavailable: {e}"))?;
            let cuvid_lib = LoadLibraryExW(w!("nvcuvid.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
                .map_err(|e| format!("nvcuvid.dll unavailable: {e}"))?;

            let cu_init: CuInitFn = load_sym(cuda_lib, s!("cuInit"), "cuInit")?;
            let cu_dev_get: CuDeviceGetFn = load_sym(cuda_lib, s!("cuDeviceGet"), "cuDeviceGet")?;
            let cu_primary_retain: CuDevicePrimaryCtxRetainFn = load_sym(
                cuda_lib,
                s!("cuDevicePrimaryCtxRetain"),
                "cuDevicePrimaryCtxRetain",
            )?;
            let cu_primary_release: CuDevicePrimaryCtxReleaseFn = load_sym(
                cuda_lib,
                s!("cuDevicePrimaryCtxRelease_v2"),
                "cuDevicePrimaryCtxRelease_v2",
            )?;
            let cu_ctx_push: CuCtxPushCurrentFn =
                load_sym(cuda_lib, s!("cuCtxPushCurrent_v2"), "cuCtxPushCurrent_v2")?;
            let cu_ctx_pop: CuCtxPopCurrentFn =
                load_sym(cuda_lib, s!("cuCtxPopCurrent_v2"), "cuCtxPopCurrent_v2")?;
            let cu_memcpy2d: CuMemcpy2DFn =
                load_sym(cuda_lib, s!("cuMemcpy2D_v2"), "cuMemcpy2D_v2")?;

            let cuvid_get_decoder_caps: CuvidGetDecoderCapsFn =
                load_sym(cuvid_lib, s!("cuvidGetDecoderCaps"), "cuvidGetDecoderCaps")?;
            let cuvid_create_decoder: CuvidCreateDecoderFn =
                load_sym(cuvid_lib, s!("cuvidCreateDecoder"), "cuvidCreateDecoder")?;
            let cuvid_destroy_decoder: CuvidDestroyDecoderFn =
                load_sym(cuvid_lib, s!("cuvidDestroyDecoder"), "cuvidDestroyDecoder")?;
            let cuvid_reconfigure_decoder: CuvidReconfigureDecoderFn = load_sym(
                cuvid_lib,
                s!("cuvidReconfigureDecoder"),
                "cuvidReconfigureDecoder",
            )?;
            let cuvid_decode_picture: CuvidDecodePictureFn =
                load_sym(cuvid_lib, s!("cuvidDecodePicture"), "cuvidDecodePicture")?;
            let cuvid_map_video_frame: CuvidMapVideoFrame64Fn = load_sym(
                cuvid_lib,
                s!("cuvidMapVideoFrame64"),
                "cuvidMapVideoFrame64",
            )?;
            let cuvid_unmap_video_frame: CuvidUnmapVideoFrame64Fn = load_sym(
                cuvid_lib,
                s!("cuvidUnmapVideoFrame64"),
                "cuvidUnmapVideoFrame64",
            )?;
            let cuvid_ctx_lock_create: CuvidCtxLockCreateFn =
                load_sym(cuvid_lib, s!("cuvidCtxLockCreate"), "cuvidCtxLockCreate")?;
            let cuvid_ctx_lock_destroy: CuvidCtxLockDestroyFn =
                load_sym(cuvid_lib, s!("cuvidCtxLockDestroy"), "cuvidCtxLockDestroy")?;
            let cuvid_create_video_parser: CuvidCreateVideoParserFn = load_sym(
                cuvid_lib,
                s!("cuvidCreateVideoParser"),
                "cuvidCreateVideoParser",
            )?;
            let cuvid_parse_video_data: CuvidParseVideoDataFn =
                load_sym(cuvid_lib, s!("cuvidParseVideoData"), "cuvidParseVideoData")?;
            let cuvid_destroy_video_parser: CuvidDestroyVideoParserFn = load_sym(
                cuvid_lib,
                s!("cuvidDestroyVideoParser"),
                "cuvidDestroyVideoParser",
            )?;

            let r = cu_init(0);
            if r != CUDA_SUCCESS {
                return Err(format!("cuInit failed: {r}"));
            }
            let mut dev: CuDevice = 0;
            let r = cu_dev_get(&mut dev, 0);
            if r != CUDA_SUCCESS {
                return Err(format!("cuDeviceGet(0) failed: {r}"));
            }
            Ok(Fns {
                _cuda_lib: cuda_lib,
                _cuvid_lib: cuvid_lib,
                dev,
                cu_primary_retain,
                cu_primary_release,
                cu_ctx_push,
                cu_ctx_pop,
                cu_memcpy2d,
                cuvid_get_decoder_caps,
                cuvid_create_decoder,
                cuvid_destroy_decoder,
                cuvid_reconfigure_decoder,
                cuvid_decode_picture,
                cuvid_map_video_frame,
                cuvid_unmap_video_frame,
                cuvid_ctx_lock_create,
                cuvid_ctx_lock_destroy,
                cuvid_create_video_parser,
                cuvid_parse_video_data,
                cuvid_destroy_video_parser,
            })
        }
    })
    .as_ref()
    .map_err(Clone::clone)
}

fn cuda_codec(codec: VideoCodec) -> c_int {
    match codec {
        VideoCodec::H264 => CUDA_VIDEO_CODEC_H264,
        VideoCodec::Hevc => CUDA_VIDEO_CODEC_HEVC,
    }
}

struct ParserState {
    api: std::sync::Arc<CudaSession>,
    codec: VideoCodec,
    decoder: CuVideoDecoder,
    max_w: u32,
    max_h: u32,
    disp_w: u32,
    disp_h: u32,
    target_w: u32,
    target_h: u32,
    full_range: bool,
    chroma_format: c_int,
    uv_planar: Vec<u8>,
    newest: Option<Nv12Frame>,
    last_err: Option<String>,
}

unsafe extern "system" fn on_sequence(user: *mut c_void, fmt: *mut CuVideoFormat) -> c_int {
    // SAFETY: `user` is a pinned `Box<ParserState>` and `fmt` is provided by `cuvidParseVideoData`.
    unsafe {
        let st = &mut *user.cast::<ParserState>();
        let f = &*fmt;
        let disp_w = (f.display_area_right - f.display_area_left).max(2) as u32;
        let disp_h = (f.display_area_bottom - f.display_area_top).max(2) as u32;
        let target_w = (disp_w + 1) & !1;
        let target_h = (disp_h + 1) & !1;
        let num_surfaces = u32::from(f.min_num_decode_surfaces.max(4)).max(8);
        st.disp_w = disp_w;
        st.disp_h = disp_h;
        st.target_w = target_w;
        st.target_h = target_h;
        st.full_range = (f.video_signal_desc_byte0 & 0x08) != 0;
        let chroma_fmt = if f.chroma_format == CUDA_VIDEO_CHROMA_444 {
            CUDA_VIDEO_CHROMA_444
        } else {
            CUDA_VIDEO_CHROMA_420
        };

        if !st.decoder.is_null()
            && st.chroma_format == chroma_fmt
            && f.coded_width <= st.max_w
            && f.coded_height <= st.max_h
        {
            let mut reconf = CuvidReconfigureDecoderInfo {
                ul_width: f.coded_width,
                ul_height: f.coded_height,
                ul_target_width: target_w,
                ul_target_height: target_h,
                ul_num_decode_surfaces: num_surfaces,
                reserved1: [0; 12],
                display_area_left: f.display_area_left as i16,
                display_area_top: f.display_area_top as i16,
                display_area_right: f.display_area_right as i16,
                display_area_bottom: f.display_area_bottom as i16,
                target_rect_left: 0,
                target_rect_top: 0,
                target_rect_right: target_w as i16,
                target_rect_bottom: target_h as i16,
                reserved2: [0; 11],
            };
            let r = (st.api.fns.cuvid_reconfigure_decoder)(st.decoder, &mut reconf);
            if r == CUDA_SUCCESS {
                return num_surfaces as c_int;
            }
        }

        if !st.decoder.is_null() {
            let _ = (st.api.fns.cuvid_destroy_decoder)(st.decoder);
            st.decoder = ptr::null_mut();
        }
        let max_w = f.coded_width.max(4096);
        let max_h = f.coded_height.max(4096);
        let mut info = CuvidDecodeCreateInfo {
            ul_width: f.coded_width as CuUlong,
            ul_height: f.coded_height as CuUlong,
            ul_num_decode_surfaces: num_surfaces as CuUlong,
            codec_type: cuda_codec(st.codec),
            chroma_format: chroma_fmt,
            ul_creation_flags: CUDA_VIDEO_CREATE_PREFER_CUVID,
            bit_depth_minus8: 0,
            ul_intra_decode_only: 0,
            ul_max_width: max_w as CuUlong,
            ul_max_height: max_h as CuUlong,
            reserved1: 0,
            display_area_left: f.display_area_left as i16,
            display_area_top: f.display_area_top as i16,
            display_area_right: f.display_area_right as i16,
            display_area_bottom: f.display_area_bottom as i16,
            output_format: if chroma_fmt == CUDA_VIDEO_CHROMA_444 {
                CUDA_VIDEO_SURFACE_YUV444
            } else {
                CUDA_VIDEO_SURFACE_NV12
            },
            deinterlace_mode: CUDA_VIDEO_DEINTERLACE_WEAVE,
            ul_target_width: target_w as CuUlong,
            ul_target_height: target_h as CuUlong,
            ul_num_output_surfaces: 2,
            vid_lock: st.api.lock,
            target_rect_left: 0,
            target_rect_top: 0,
            target_rect_right: target_w as i16,
            target_rect_bottom: target_h as i16,
            enable_histogram: 0,
            enable_decode_features: 0,
            reserved2: [0; 3],
        };
        let mut dec: CuVideoDecoder = ptr::null_mut();
        let r = (st.api.fns.cuvid_create_decoder)(&mut dec, &mut info);
        if r != CUDA_SUCCESS || dec.is_null() {
            st.last_err = Some(format!("cuvidCreateDecoder failed: {r}"));
            return 0;
        }
        st.decoder = dec;
        st.max_w = max_w;
        st.max_h = max_h;
        st.chroma_format = chroma_fmt;
        num_surfaces as c_int
    }
}

unsafe extern "system" fn on_decode(user: *mut c_void, pic: *mut c_void) -> c_int {
    // SAFETY: `user` is `Box<ParserState>` and `pic` is `CUVIDPICPARAMS*` from `cuvidParseVideoData`.
    unsafe {
        let st = &mut *user.cast::<ParserState>();
        if st.decoder.is_null() {
            return 0;
        }
        let r = (st.api.fns.cuvid_decode_picture)(st.decoder, pic);
        if r != CUDA_SUCCESS {
            st.last_err = Some(format!("cuvidDecodePicture failed: {r}"));
            return 0;
        }
        1
    }
}

unsafe extern "system" fn on_display(user: *mut c_void, disp: *mut CuvidParserDispInfo) -> c_int {
    // SAFETY: `user` is `Box<ParserState>` and `disp` is valid during callback.
    unsafe {
        let st = &mut *user.cast::<ParserState>();
        if st.decoder.is_null() || disp.is_null() {
            return 0;
        }
        let d = &*disp;
        let mut proc_params: CuvidProcParams = std::mem::zeroed();
        proc_params.progressive_frame = d.progressive_frame;
        proc_params.top_field_first = d.top_field_first;
        let mut dev_ptr: CuDevicePtr = 0;
        let mut pitch: u32 = 0;
        let r = (st.api.fns.cuvid_map_video_frame)(
            st.decoder,
            d.picture_index,
            &mut dev_ptr,
            &mut pitch,
            &mut proc_params,
        );
        if r != CUDA_SUCCESS {
            st.last_err = Some(format!("cuvidMapVideoFrame64 failed: {r}"));
            return 0;
        }

        let w = st.disp_w as usize;
        let h = st.disp_h as usize;
        if st.chroma_format == CUDA_VIDEO_CHROMA_444 {
            let (mut y, mut uv) = wb_codec::video::take_nv12_planes(w * h, w * 2 * h);
            st.uv_planar.resize(2 * w * h, 0);
            let cpy_y = CudaMemcpy2D {
                src_x_in_bytes: 0,
                src_y: 0,
                src_memory_type: CU_MEMORYTYPE_DEVICE,
                src_host: ptr::null(),
                src_device: dev_ptr,
                src_array: ptr::null_mut(),
                src_pitch: pitch as usize,
                dst_x_in_bytes: 0,
                dst_y: 0,
                dst_memory_type: CU_MEMORYTYPE_HOST,
                dst_host: y.as_mut_ptr().cast(),
                dst_device: 0,
                dst_array: ptr::null_mut(),
                dst_pitch: w,
                width_in_bytes: w,
                height: h,
            };
            let ry = (st.api.fns.cu_memcpy2d)(&cpy_y);
            let cpy_u = CudaMemcpy2D {
                src_x_in_bytes: 0,
                src_y: st.target_h as usize,
                src_memory_type: CU_MEMORYTYPE_DEVICE,
                src_host: ptr::null(),
                src_device: dev_ptr,
                src_array: ptr::null_mut(),
                src_pitch: pitch as usize,
                dst_x_in_bytes: 0,
                dst_y: 0,
                dst_memory_type: CU_MEMORYTYPE_HOST,
                dst_host: st.uv_planar.as_mut_ptr().cast(),
                dst_device: 0,
                dst_array: ptr::null_mut(),
                dst_pitch: w,
                width_in_bytes: w,
                height: h,
            };
            let ru = if ry == CUDA_SUCCESS {
                (st.api.fns.cu_memcpy2d)(&cpy_u)
            } else {
                ry
            };
            let cpy_v = CudaMemcpy2D {
                src_x_in_bytes: 0,
                src_y: 2 * st.target_h as usize,
                src_memory_type: CU_MEMORYTYPE_DEVICE,
                src_host: ptr::null(),
                src_device: dev_ptr,
                src_array: ptr::null_mut(),
                src_pitch: pitch as usize,
                dst_x_in_bytes: 0,
                dst_y: 0,
                dst_memory_type: CU_MEMORYTYPE_HOST,
                dst_host: st.uv_planar[w * h..].as_mut_ptr().cast(),
                dst_device: 0,
                dst_array: ptr::null_mut(),
                dst_pitch: w,
                width_in_bytes: w,
                height: h,
            };
            let rv = if ru == CUDA_SUCCESS {
                (st.api.fns.cu_memcpy2d)(&cpy_v)
            } else {
                ru
            };
            let _ = (st.api.fns.cuvid_unmap_video_frame)(st.decoder, dev_ptr);
            if ry != CUDA_SUCCESS || ru != CUDA_SUCCESS || rv != CUDA_SUCCESS {
                wb_codec::video::recycle_nv12_planes(y, uv);
                st.last_err = Some(format!(
                    "cuMemcpy2D_v2 4:4:4 failed: y={ry}, u={ru}, v={rv}"
                ));
                return 0;
            }
            let (u_plane, v_plane) = st.uv_planar.split_at(w * h);
            for (i, (&uu, &vv)) in u_plane.iter().zip(v_plane).enumerate() {
                uv[2 * i] = uu;
                uv[2 * i + 1] = vv;
            }
            let frame = Nv12Frame {
                width: st.disp_w,
                height: st.disp_h,
                y,
                y_stride: w,
                uv,
                uv_stride: w * 2,
                full_range: st.full_range,
                chroma_444: true,
            };
            if let Some(prev) = st.newest.replace(frame) {
                wb_codec::video::recycle_nv12_planes(prev.y, prev.uv);
            }
            return 1;
        }
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);
        let (mut y, mut uv) = wb_codec::video::take_nv12_planes(w * h, cw * 2 * ch);

        let cpy_y = CudaMemcpy2D {
            src_x_in_bytes: 0,
            src_y: 0,
            src_memory_type: CU_MEMORYTYPE_DEVICE,
            src_host: ptr::null(),
            src_device: dev_ptr,
            src_array: ptr::null_mut(),
            src_pitch: pitch as usize,
            dst_x_in_bytes: 0,
            dst_y: 0,
            dst_memory_type: CU_MEMORYTYPE_HOST,
            dst_host: y.as_mut_ptr().cast(),
            dst_device: 0,
            dst_array: ptr::null_mut(),
            dst_pitch: w,
            width_in_bytes: w,
            height: h,
        };
        let ry = (st.api.fns.cu_memcpy2d)(&cpy_y);
        let cpy_uv = CudaMemcpy2D {
            src_x_in_bytes: 0,
            src_y: st.target_h as usize,
            src_memory_type: CU_MEMORYTYPE_DEVICE,
            src_host: ptr::null(),
            src_device: dev_ptr,
            src_array: ptr::null_mut(),
            src_pitch: pitch as usize,
            dst_x_in_bytes: 0,
            dst_y: 0,
            dst_memory_type: CU_MEMORYTYPE_HOST,
            dst_host: uv.as_mut_ptr().cast(),
            dst_device: 0,
            dst_array: ptr::null_mut(),
            dst_pitch: cw * 2,
            width_in_bytes: cw * 2,
            height: ch,
        };
        let ruv = if ry == CUDA_SUCCESS {
            (st.api.fns.cu_memcpy2d)(&cpy_uv)
        } else {
            ry
        };
        let _ = (st.api.fns.cuvid_unmap_video_frame)(st.decoder, dev_ptr);

        if ry != CUDA_SUCCESS || ruv != CUDA_SUCCESS {
            wb_codec::video::recycle_nv12_planes(y, uv);
            st.last_err = Some(format!("cuMemcpy2D_v2 failed: y={ry}, uv={ruv}"));
            return 0;
        }
        let frame = Nv12Frame {
            width: st.disp_w,
            height: st.disp_h,
            y,
            y_stride: w,
            uv,
            uv_stride: cw * 2,
            full_range: st.full_range,
            chroma_444: false,
        };
        if let Some(prev) = st.newest.replace(frame) {
            wb_codec::video::recycle_nv12_planes(prev.y, prev.uv);
        }
        1
    }
}

/// Windows hardware NVDEC decoder implementing [`VideoDecoder`].
pub struct NvdecDecoder {
    codec: VideoCodec,
    parser: CuVideoParser,
    state: Box<ParserState>,
}

// SAFETY: accessed from one thread at a time via `&mut self`; CUDA context is pushed/popped per call.
unsafe impl Send for NvdecDecoder {}

impl Drop for NvdecDecoder {
    fn drop(&mut self) {
        // SAFETY: destroy parser before decoder, and both before `state` (`Arc<CudaSession>`) drops.
        unsafe {
            let mut old: CuContext = ptr::null_mut();
            let _ = (self.state.api.fns.cu_ctx_push)(self.state.api.ctx);
            if !self.parser.is_null() {
                let _ = (self.state.api.fns.cuvid_destroy_video_parser)(self.parser);
                self.parser = ptr::null_mut();
            }
            if !self.state.decoder.is_null() {
                let _ = (self.state.api.fns.cuvid_destroy_decoder)(self.state.decoder);
                self.state.decoder = ptr::null_mut();
            }
            let _ = (self.state.api.fns.cu_ctx_pop)(&mut old);
        }
    }
}

impl NvdecDecoder {
    pub fn probe(codec: VideoCodec) -> Result<&'static str, VideoError> {
        let api = CudaSession::acquire().map_err(VideoError::Unavailable)?;
        // SAFETY: zeroed `CUVIDDECODECAPS` queried with on-demand CUDA context, released on drop.
        unsafe {
            let mut old: CuContext = ptr::null_mut();
            let _ = (api.fns.cu_ctx_push)(api.ctx);
            let mut caps: CuvidDecodeCaps = std::mem::zeroed();
            caps.codec_type = cuda_codec(codec);
            caps.chroma_format = CUDA_VIDEO_CHROMA_420;
            caps.bit_depth_minus8 = 0;
            let r = (api.fns.cuvid_get_decoder_caps)(&mut caps);
            let _ = (api.fns.cu_ctx_pop)(&mut old);
            if r != CUDA_SUCCESS || caps.is_supported == 0 || (caps.output_format_mask & 1) == 0 {
                return Err(VideoError::Unavailable(format!(
                    "NVDEC {codec:?} unsupported (r={r}, sup={}, fmt={})",
                    caps.is_supported, caps.output_format_mask
                )));
            }
        }
        Ok(match codec {
            VideoCodec::Hevc => "nvdec-hevc",
            VideoCodec::H264 => "nvdec-h264",
        })
    }

    pub fn probe_hevc_444() -> Result<&'static str, VideoError> {
        let api = CudaSession::acquire().map_err(VideoError::Unavailable)?;
        // SAFETY: zeroed `CUVIDDECODECAPS` queried with on-demand CUDA context, released on drop.
        unsafe {
            let mut old: CuContext = ptr::null_mut();
            let _ = (api.fns.cu_ctx_push)(api.ctx);
            let mut caps: CuvidDecodeCaps = std::mem::zeroed();
            caps.codec_type = CUDA_VIDEO_CODEC_HEVC;
            caps.chroma_format = CUDA_VIDEO_CHROMA_444;
            caps.bit_depth_minus8 = 0;
            let r = (api.fns.cuvid_get_decoder_caps)(&mut caps);
            let _ = (api.fns.cu_ctx_pop)(&mut old);
            if r != CUDA_SUCCESS
                || caps.is_supported == 0
                || (caps.output_format_mask & (1 << CUDA_VIDEO_SURFACE_YUV444)) == 0
            {
                return Err(VideoError::Unavailable(format!(
                    "NVDEC HEVC 4:4:4 unsupported (r={r}, sup={}, fmt={})",
                    caps.is_supported, caps.output_format_mask
                )));
            }
        }
        Ok("nvdec-hevc-444")
    }

    pub fn new(codec: VideoCodec) -> Result<Self, VideoError> {
        Self::probe(codec)?;
        let api = CudaSession::acquire().map_err(VideoError::Unavailable)?;
        let mut state = Box::new(ParserState {
            api: api.clone(),
            codec,
            decoder: ptr::null_mut(),
            max_w: 0,
            max_h: 0,
            disp_w: 0,
            disp_h: 0,
            target_w: 0,
            target_h: 0,
            full_range: false,
            chroma_format: CUDA_VIDEO_CHROMA_420,
            uv_planar: Vec::new(),
            newest: None,
            last_err: None,
        });
        // SAFETY: `state` is heap-pinned in `Box` and `parser` is destroyed before `state` in `Drop`.
        unsafe {
            let mut old: CuContext = ptr::null_mut();
            let _ = (api.fns.cu_ctx_push)(api.ctx);
            let mut params: CuvidParserParams = std::mem::zeroed();
            params.codec_type = cuda_codec(codec);
            params.ul_max_num_decode_surfaces = 8;
            params.ul_clock_rate = 10_000_000;
            params.ul_error_threshold = 100;
            params.ul_max_display_delay = 0;
            params.p_user_data = (&mut *state as *mut ParserState).cast();
            params.pfn_sequence_callback = Some(on_sequence);
            params.pfn_decode_picture = Some(on_decode);
            params.pfn_display_picture = Some(on_display);
            let mut parser: CuVideoParser = ptr::null_mut();
            let r = (api.fns.cuvid_create_video_parser)(&mut parser, &mut params);
            let _ = (api.fns.cu_ctx_pop)(&mut old);
            if r != CUDA_SUCCESS || parser.is_null() {
                return Err(VideoError::Unavailable(format!(
                    "cuvidCreateVideoParser failed: {r}"
                )));
            }
            Ok(Self {
                codec,
                parser,
                state,
            })
        }
    }
}

impl VideoDecoder for NvdecDecoder {
    fn decode(&mut self, access_unit: &[u8]) -> Result<Option<Nv12Frame>, VideoError> {
        if access_unit.is_empty() {
            return Err(VideoError::Codec("empty access unit".into()));
        }
        self.state.last_err = None;
        // SAFETY: `self.parser` and `self.state` are valid; `pkt` points to `access_unit` for this call.
        unsafe {
            let mut old: CuContext = ptr::null_mut();
            let _ = (self.state.api.fns.cu_ctx_push)(self.state.api.ctx);
            let mut pkt = CuvidSourceDataPacket {
                flags: CUVID_PKT_ENDOFPICTURE,
                payload_size: access_unit.len() as CuUlong,
                payload: access_unit.as_ptr(),
                timestamp: 0,
            };
            let r = (self.state.api.fns.cuvid_parse_video_data)(self.parser, &mut pkt);
            let _ = (self.state.api.fns.cu_ctx_pop)(&mut old);
            if let Some(err) = self.state.last_err.take() {
                return Err(VideoError::Codec(err));
            }
            if r != CUDA_SUCCESS {
                return Err(VideoError::Codec(format!(
                    "cuvidParseVideoData failed: {r}"
                )));
            }
        }
        Ok(self.state.newest.take())
    }

    fn backend(&self) -> &'static str {
        match self.codec {
            VideoCodec::Hevc => "nvdec-hevc",
            VideoCodec::H264 => "nvdec-h264",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::shared_gpu;
    use crate::mf::MfEncoder;
    use crate::nvenc::NvencEncoder;
    use wb_codec::video::{VideoParams, nv12_to_rgb};
    use wb_proto::frame::Rect;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    fn make_solid_tex(w: u32, h: u32, bgra_px: [u8; 4]) -> ID3D11Texture2D {
        let gpu = shared_gpu().expect("shared_gpu");
        let data: Vec<u8> = bgra_px.repeat((w * h) as usize);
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
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: data.as_ptr().cast(),
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        // SAFETY: valid descriptor and initialized pixel buffer.
        unsafe {
            gpu.d3d
                .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
                .expect("CreateTexture2D");
        }
        tex.expect("texture")
    }

    #[test]
    fn nvdec_hevc_and_h264_decode_round_trip() {
        // 1. H.264 via MfEncoder -> NvdecDecoder
        if NvdecDecoder::probe(VideoCodec::H264).is_ok() {
            let mut enc = MfEncoder::new(VideoParams {
                codec: VideoCodec::H264,
                width: 320,
                height: 240,
                fps: 60,
                bitrate_bps: 8_000_000,
                chroma_444: false,
            })
            .expect("MfEncoder H264");
            let mut dec = NvdecDecoder::new(VideoCodec::H264).expect("NvdecDecoder H264");
            assert_eq!(dec.backend(), "nvdec-h264");
            let bgra = [20u8, 220, 30, 255].repeat(320 * 240);
            let mut out = None;
            for i in 0..6 {
                let au = enc.encode_bgra(&bgra, 320, 240, i == 0).unwrap();
                if let Some(f) = dec.decode(&au.data).unwrap() {
                    out = Some(f);
                }
            }
            let f = out.expect("NvdecDecoder H264 should decode within 6 AUs");
            assert_eq!((f.width, f.height), (320, 240));
            let rgb = nv12_to_rgb(
                f.y[120 * f.y_stride + 160],
                f.uv[60 * f.uv_stride + 160],
                f.uv[60 * f.uv_stride + 161],
                f.full_range,
            );
            assert!(
                rgb[1] > 180 && rgb[0] < 80 && rgb[2] < 80,
                "H264 got {rgb:?}"
            );
        }

        // 2. HEVC via NvencEncoder (320x240 green -> reconfigure 640x360 blue) -> NvdecDecoder
        if NvdecDecoder::probe(VideoCodec::Hevc).is_ok()
            && NvencEncoder::probe(VideoCodec::Hevc).is_ok()
        {
            let mut enc = NvencEncoder::new(VideoParams {
                codec: VideoCodec::Hevc,
                width: 320,
                height: 240,
                fps: 60,
                bitrate_bps: 8_000_000,
                chroma_444: false,
            })
            .expect("NvencEncoder HEVC");
            let mut dec = NvdecDecoder::new(VideoCodec::Hevc).expect("NvdecDecoder HEVC");
            assert_eq!(dec.backend(), "nvdec-hevc");

            let tex1 = make_solid_tex(320, 240, [20, 220, 30, 255]);
            let au1 = enc
                .encode(
                    &tex1,
                    Rect {
                        x: 0,
                        y: 0,
                        w: 320,
                        h: 240,
                    },
                    true,
                )
                .unwrap();
            let f1 = dec
                .decode(&au1.data)
                .unwrap()
                .expect("ulMaxDisplayDelay=0 decodes 1st AU immediately");
            assert_eq!((f1.width, f1.height), (320, 240));
            let rgb1 = nv12_to_rgb(
                f1.y[120 * f1.y_stride + 160],
                f1.uv[60 * f1.uv_stride + 160],
                f1.uv[60 * f1.uv_stride + 161],
                f1.full_range,
            );
            assert!(
                rgb1[1] > 180 && rgb1[0] < 80 && rgb1[2] < 80,
                "HEVC1 got {rgb1:?}"
            );

            enc.reconfigure(VideoParams {
                codec: VideoCodec::Hevc,
                width: 640,
                height: 360,
                fps: 60,
                bitrate_bps: 8_000_000,
                chroma_444: false,
            })
            .unwrap();
            let tex2 = make_solid_tex(640, 360, [230, 30, 20, 255]);
            let au2 = enc
                .encode(
                    &tex2,
                    Rect {
                        x: 0,
                        y: 0,
                        w: 640,
                        h: 360,
                    },
                    true,
                )
                .unwrap();
            let f2 = dec
                .decode(&au2.data)
                .unwrap()
                .expect("reconfigured HEVC AU decodes immediately");
            assert_eq!((f2.width, f2.height), (640, 360));
            let rgb2 = nv12_to_rgb(
                f2.y[180 * f2.y_stride + 320],
                f2.uv[90 * f2.uv_stride + 320],
                f2.uv[90 * f2.uv_stride + 321],
                f2.full_range,
            );
            assert!(
                rgb2[2] > 180 && rgb2[0] < 80 && rgb2[1] < 80,
                "HEVC2 got {rgb2:?}"
            );
        }
    }

    #[test]
    fn nvenc_nvdec_hevc_444_round_trip() {
        use crate::capture::shared_gpu;
        use crate::nvenc::NvencEncoder;
        use wb_codec::video::{VideoParams, nv12_to_rgb};
        use wb_proto::frame::Rect;
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
        };

        if !NvencEncoder::probe_hevc_444() || NvdecDecoder::probe_hevc_444().is_err() {
            return;
        }
        let gpu = shared_gpu().unwrap();
        let (w, h) = (256u32, 256u32);
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let px = if y < 128 && x < 128 {
                    [0, 0, 255, 255] // red
                } else if y < 128 {
                    [0, 255, 0, 255] // green
                } else if x < 128 {
                    [255, 0, 0, 255] // blue
                } else if x % 2 == 0 {
                    [0, 0, 255, 255] // 1px red stripe
                } else {
                    [255, 0, 0, 255] // 1px blue stripe
                };
                let o = ((y * w + x) * 4) as usize;
                bgra[o..o + 4].copy_from_slice(&px);
            }
        }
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
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: bgra.as_ptr().cast(),
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        unsafe { gpu.d3d.CreateTexture2D(&desc, Some(&init), Some(&mut tex)) }.unwrap();
        let tex = tex.unwrap();

        let mut enc = NvencEncoder::new(VideoParams {
            codec: VideoCodec::Hevc,
            width: w,
            height: h,
            fps: 60,
            bitrate_bps: 25_000_000,
            chroma_444: true,
        })
        .unwrap();
        let au = enc.encode(&tex, Rect { x: 0, y: 0, w, h }, true).unwrap();
        let mut dec = NvdecDecoder::new(VideoCodec::Hevc).unwrap();
        let f = dec
            .decode(&au.data)
            .unwrap()
            .expect("HEVC 4:4:4 AU decodes immediately");
        assert!(f.chroma_444, "expected chroma_444=true");
        let sample = |px: usize, py: usize| {
            nv12_to_rgb(
                f.y[py * f.y_stride + px],
                f.uv[py * f.uv_stride + 2 * px],
                f.uv[py * f.uv_stride + 2 * px + 1],
                f.full_range,
            )
        };
        let red = sample(64, 64);
        let green = sample(192, 64);
        let blue = sample(64, 192);
        assert!(red[0] > 200 && red[1] < 40 && red[2] < 40, "red={red:?}");
        assert!(
            green[1] > 200 && green[0] < 40 && green[2] < 40,
            "green={green:?}"
        );
        assert!(
            blue[2] > 200 && blue[0] < 40 && blue[1] < 40,
            "blue={blue:?}"
        );
        let stripe_even = sample(192, 192);
        let stripe_odd = sample(193, 192);
        assert!(stripe_even[0] > stripe_even[2] + 60, "even={stripe_even:?}");
        assert!(stripe_odd[2] > stripe_odd[0] + 60, "odd={stripe_odd:?}");
    }
}

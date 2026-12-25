//! NVENC hardware video encoder for motion mode (M7; types from [`wb_codec::video`]).
//!
//! # Pipeline (GPU only, no CPU readback)
//!
//! WGC frame texture (B8G8R8A8 on the shared capture device) → `CopySubresourceRegion` of the
//! content box into our own BGRA texture → D3D11 Video Processor (scale to the encoded size,
//! RGB full range → NV12 YCbCr BT.709 studio/limited range, auto-processing off) → one of two
//! NV12 textures registered with NVENC once → `nvEncEncodePicture` → blocking
//! `nvEncLockBitstream` → one Annex-B access unit ([`EncodedFrame`]).
//!
//! # API
//!
//! - [`NvencEncoder::probe`]`(codec)`: cached check that `nvEncodeAPI64.dll` loads, the driver's
//!   NVENC API version is at least the bindings' (12.1) and the GPU encodes `codec`; returns the
//!   encoded-size limits ([`SizeLimits`]).
//! - [`NvencEncoder::new`]`(params)`: a session on the shared capture device at
//!   `params.width x params.height` (even; see [`wb_codec::video::fit_video_size`]).
//! - [`NvencEncoder::encode`]`(src, src_box, force_idr)`: encode the `src_box` rectangle of `src`
//!   scaled to the encoded size; synchronous, returns the access unit.
//! - [`NvencEncoder::reconfigure`]`(params)`: new size/bitrate/codec; the next frame is an IDR.
//!
//! # Stream
//!
//! HEVC Main (default) or H.264 High, 8-bit 4:2:0; preset [`PRESET`] with tuning
//! `ULTRA_LOW_LATENCY`; no B-frames, infinite GOP; CBR at `bitrate_bps` with a one-frame VBV
//! (`bitrate / fps`); IDR with parameter sets (VPS/SPS/PPS, H.264: SPS/PPS) on the first frame
//! after `new`/`reconfigure` and whenever forced; VUI: BT.709 primaries/transfer/matrix,
//! limited range.
//!
//! # Errors
//!
//! No driver/DLL, an old driver, a GPU without the codec, an encoded size outside NVENC's limits,
//! or no free session (GeForce session limit) → [`VideoError::Unavailable`] (stay on tiles).
//! Failures on a frame (bad source texture, device removed, NVENC error) → [`VideoError::Codec`];
//! after a device removal (TDR, driver update) drop the encoder and create a new one (the shared
//! device is recreated by the capture layer). Nothing panics; `Drop` releases every NVENC object.
//!
//! # Threading
//!
//! [`NvencEncoder`] is `Send` (not `Sync`): create it anywhere, then call it from one thread at a
//! time — in M7 the WGC frame callback thread, before the CPU readback. D3D11 work is done on the
//! shared immediate context under `ID3D11Multithread::Enter` (the same lock the capture uses);
//! the blocking wait for the bitstream is done outside that lock.
//!
//! The NVENC API is loaded at runtime from the driver (`LoadLibraryExW` restricted to System32 +
//! `GetProcAddress` of `NvEncodeAPIGetMaxSupportedVersion` / `NvEncodeAPICreateInstance`);
//! nothing links an import library. The raw bindings in `sys` are vendored (MIT).

#[rustfmt::skip]
mod sys;

#[cfg(test)]
mod tests;

use crate::capture::shared_gpu;
use std::ffi::{CStr, c_void};
use std::mem::ManuallyDrop;
use std::ptr::null_mut;
use std::sync::{Mutex, OnceLock};
use wb_codec::video::{EncodedFrame, VideoCodec, VideoError, VideoParams};
use wb_proto::frame::Rect;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEX2D_VPIV,
    D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_TYPELESS, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{IUnknown, Interface, s, w};

/// NV12 input surfaces registered per session (used round-robin).
const SURFACES: usize = 2;
/// NVENC preset (1 = P1 fastest … 7 = P7 best quality), always with tuning ULTRA_LOW_LATENCY.
/// P1 by measurement (RTX 3090, `nvenc_preset_timing`): HEVC 1080p p50 2.0-2.5 ms vs 3.0-3.3 ms
/// for P2; 2160p p50 6.5-8.2 ms vs 10.5-11.5 ms for P2 (P2+ leaves too little of a 16.7 ms frame).
pub const PRESET: u8 = 1;

/// Calls an entry of the NVENC function table (presence checked in `load_api`). Use inside
/// `unsafe`.
macro_rules! nv {
    ($api:expr, $f:ident($($arg:expr),* $(,)?)) => {
        match $api.fns.$f {
            Some(f) => f($($arg),*),
            None => sys::NVENCSTATUS::NV_ENC_ERR_UNIMPLEMENTED,
        }
    };
}

const OK: sys::NVENCSTATUS = sys::NVENCSTATUS::NV_ENC_SUCCESS;

fn status_str(st: sys::NVENCSTATUS) -> String {
    const NAMES: [&str; 27] = [
        "SUCCESS",
        "NO_ENCODE_DEVICE",
        "UNSUPPORTED_DEVICE",
        "INVALID_ENCODERDEVICE",
        "INVALID_DEVICE",
        "DEVICE_NOT_EXIST",
        "INVALID_PTR",
        "INVALID_EVENT",
        "INVALID_PARAM",
        "INVALID_CALL",
        "OUT_OF_MEMORY",
        "ENCODER_NOT_INITIALIZED",
        "UNSUPPORTED_PARAM",
        "LOCK_BUSY",
        "NOT_ENOUGH_BUFFER",
        "INVALID_VERSION",
        "MAP_FAILED",
        "NEED_MORE_INPUT",
        "ENCODER_BUSY",
        "EVENT_NOT_REGISTERD",
        "GENERIC",
        "INCOMPATIBLE_CLIENT_KEY",
        "UNIMPLEMENTED",
        "RESOURCE_REGISTER_FAILED",
        "RESOURCE_NOT_REGISTERED",
        "RESOURCE_NOT_MAPPED",
        "NEED_MORE_OUTPUT",
    ];
    match usize::try_from(st.0).ok().and_then(|i| NAMES.get(i)) {
        Some(n) => format!("NV_ENC_{n}"),
        None => format!("NVENCSTATUS({})", st.0),
    }
}

// ---- runtime-loaded API ------------------------------------------------------------------------

type GetMaxVersionFn = unsafe extern "C" fn(*mut u32) -> sys::NVENCSTATUS;
type CreateInstanceFn =
    unsafe extern "C" fn(*mut sys::NV_ENCODE_API_FUNCTION_LIST) -> sys::NVENCSTATUS;
type RawProc = unsafe extern "system" fn() -> isize;

struct Api {
    fns: sys::NV_ENCODE_API_FUNCTION_LIST,
}

// SAFETY: `fns` is a table of plain function pointers into the driver DLL (never unloaded),
// written once by `NvEncodeAPICreateInstance` and only read afterwards; its `reserved` pointers
// are unused.
unsafe impl Send for Api {}
// SAFETY: see above (read-only after initialisation).
unsafe impl Sync for Api {}

/// The process-wide NVENC function table; a load failure is cached (it does not heal while the
/// process runs).
fn api() -> Result<&'static Api, VideoError> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(load_api)
        .as_ref()
        .map_err(|e| VideoError::Unavailable(e.clone()))
}

fn load_api() -> Result<Api, String> {
    // SAFETY: loads the NVIDIA driver's DLL from System32 only (no current-directory or PATH
    // search). It is never unloaded: the function table below points into it.
    let lib =
        unsafe { LoadLibraryExW(w!("nvEncodeAPI64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .map_err(|e| format!("nvEncodeAPI64.dll not loadable (no NVIDIA driver?): {e}"))?;
    // SAFETY: valid module handle, NUL-terminated names.
    let (get_max, create) = unsafe {
        (
            GetProcAddress(lib, s!("NvEncodeAPIGetMaxSupportedVersion")),
            GetProcAddress(lib, s!("NvEncodeAPICreateInstance")),
        )
    };
    let (Some(get_max), Some(create)) = (get_max, create) else {
        return Err("nvEncodeAPI64.dll lacks the NVENC entry points".into());
    };
    // SAFETY: the signatures are those of nvEncodeAPI.h (`NVENCAPI` = __stdcall, which on x64 is
    // the one C calling convention); fn pointers of both types have the same size.
    let (get_max, create) = unsafe {
        (
            std::mem::transmute::<RawProc, GetMaxVersionFn>(get_max),
            std::mem::transmute::<RawProc, CreateInstanceFn>(create),
        )
    };
    let mut v = 0u32;
    // SAFETY: valid out pointer.
    let st = unsafe { get_max(&mut v) };
    if st != OK {
        return Err(format!(
            "NvEncodeAPIGetMaxSupportedVersion: {}",
            status_str(st)
        ));
    }
    let have = (v >> 4, v & 0xF);
    let need = (sys::NVENCAPI_MAJOR_VERSION, sys::NVENCAPI_MINOR_VERSION);
    if have < need {
        return Err(format!(
            "the NVIDIA driver supports NVENC API {}.{}, need {}.{} (update the driver)",
            have.0, have.1, need.0, need.1
        ));
    }
    let mut fns = sys::NV_ENCODE_API_FUNCTION_LIST {
        version: sys::NV_ENCODE_API_FUNCTION_LIST_VER,
        ..Default::default()
    };
    // SAFETY: valid, versioned struct; the driver fills the table.
    let st = unsafe { create(&mut fns) };
    if st != OK {
        return Err(format!("NvEncodeAPICreateInstance: {}", status_str(st)));
    }
    let present = [
        fns.nvEncOpenEncodeSessionEx.is_some(),
        fns.nvEncGetEncodeGUIDCount.is_some(),
        fns.nvEncGetEncodeGUIDs.is_some(),
        fns.nvEncGetEncodeCaps.is_some(),
        fns.nvEncGetEncodePresetConfigEx.is_some(),
        fns.nvEncInitializeEncoder.is_some(),
        fns.nvEncReconfigureEncoder.is_some(),
        fns.nvEncCreateBitstreamBuffer.is_some(),
        fns.nvEncDestroyBitstreamBuffer.is_some(),
        fns.nvEncRegisterResource.is_some(),
        fns.nvEncUnregisterResource.is_some(),
        fns.nvEncMapInputResource.is_some(),
        fns.nvEncUnmapInputResource.is_some(),
        fns.nvEncEncodePicture.is_some(),
        fns.nvEncLockBitstream.is_some(),
        fns.nvEncUnlockBitstream.is_some(),
        fns.nvEncDestroyEncoder.is_some(),
    ];
    if present.contains(&false) {
        return Err("the NVENC function table is incomplete".into());
    }
    Ok(Api { fns })
}

fn codec_guid(codec: VideoCodec) -> sys::GUID {
    match codec {
        VideoCodec::Hevc => sys::NV_ENC_CODEC_HEVC_GUID,
        VideoCodec::H264 => sys::NV_ENC_CODEC_H264_GUID,
    }
}

fn preset_guid(preset: u8) -> sys::GUID {
    match preset {
        0 | 1 => sys::NV_ENC_PRESET_P1_GUID,
        2 => sys::NV_ENC_PRESET_P2_GUID,
        3 => sys::NV_ENC_PRESET_P3_GUID,
        4 => sys::NV_ENC_PRESET_P4_GUID,
        5 => sys::NV_ENC_PRESET_P5_GUID,
        6 => sys::NV_ENC_PRESET_P6_GUID,
        _ => sys::NV_ENC_PRESET_P7_GUID,
    }
}

// ---- D3D11 helpers -----------------------------------------------------------------------------

/// `ID3D11Multithread::Enter` … `Leave` (recursive, the lock the multithread-protected device
/// takes around every context call).
struct MtLock<'a>(&'a ID3D11Multithread);

impl<'a> MtLock<'a> {
    fn enter(mt: &'a ID3D11Multithread) -> Self {
        // SAFETY: plain COM call, paired with `Leave` in `drop`.
        unsafe { mt.Enter() };
        Self(mt)
    }
}

impl Drop for MtLock<'_> {
    fn drop(&mut self) {
        // SAFETY: paired with the `Enter` in `MtLock::enter` on this thread.
        unsafe { self.0.Leave() };
    }
}

/// The shared capture device and the interfaces derived from it.
struct Dev {
    d3d: ID3D11Device,
    /// The device's COM identity, to check that a source texture belongs to it.
    unk: IUnknown,
    ctx: ID3D11DeviceContext,
    mt: ID3D11Multithread,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    /// `None` on systems without the Windows 10 colour-space API (then the D3D11.0 fields).
    vctx1: Option<ID3D11VideoContext1>,
}

impl Dev {
    fn shared() -> Result<Dev, String> {
        let gpu = shared_gpu().map_err(|e| format!("D3D11 device: {e}"))?;
        let mt: ID3D11Multithread = gpu.d3d.cast().map_err(|e| format!("multithread: {e}"))?;
        let vdev: ID3D11VideoDevice = gpu
            .d3d
            .cast()
            .map_err(|e| format!("no D3D11 video device: {e}"))?;
        let vctx: ID3D11VideoContext = gpu
            .ctx
            .cast()
            .map_err(|e| format!("no D3D11 video context: {e}"))?;
        let vctx1 = vctx.cast::<ID3D11VideoContext1>().ok();
        let unk: IUnknown = gpu.d3d.cast().map_err(|e| format!("IUnknown: {e}"))?;
        Ok(Dev {
            unk,
            d3d: gpu.d3d,
            ctx: gpu.ctx,
            mt,
            vdev,
            vctx,
            vctx1,
        })
    }
}

fn create_texture(
    d3d: &ID3D11Device,
    w: u32,
    h: u32,
    format: DXGI_FORMAT,
    bind: u32,
) -> Result<ID3D11Texture2D, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut t = None;
    // SAFETY: valid desc and out pointer.
    unsafe { d3d.CreateTexture2D(&desc, None, Some(&mut t)) }
        .map_err(|e| format!("CreateTexture2D {w}x{h} {format:?}: {e}"))?;
    t.ok_or_else(|| "CreateTexture2D returned nothing".to_string())
}

fn full_rect(w: u32, h: u32) -> RECT {
    RECT {
        left: 0,
        top: 0,
        right: w as i32,
        bottom: h as i32,
    }
}

/// BGRA (content size) → NV12 (encoded size) on the D3D11 video processor.
struct Converter {
    in_size: (u32, u32),
    /// Our copy of the source's content box (WGC textures can be larger than the content and are
    /// not created with video-processor input in mind).
    bgra: ID3D11Texture2D,
    vp: ID3D11VideoProcessor,
    in_view: ID3D11VideoProcessorInputView,
    /// One per session surface, same order.
    out_views: Vec<ID3D11VideoProcessorOutputView>,
    _vp_enum: ID3D11VideoProcessorEnumerator,
}

impl Converter {
    fn new(
        dev: &Dev,
        in_size: (u32, u32),
        out_size: (u32, u32),
        fps: u32,
        out_format: DXGI_FORMAT,
        surfaces: &[Surface],
    ) -> Result<Converter, String> {
        let (iw, ih) = in_size;
        let (ow, oh) = out_size;
        let bgra = create_texture(
            &dev.d3d,
            iw,
            ih,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        )?;
        let rate = DXGI_RATIONAL {
            Numerator: fps.max(1),
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: iw,
            InputHeight: ih,
            OutputFrameRate: rate,
            OutputWidth: ow,
            OutputHeight: oh,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: valid desc.
        let vp_enum = unsafe { dev.vdev.CreateVideoProcessorEnumerator(&content) }
            .map_err(|e| format!("CreateVideoProcessorEnumerator: {e}"))?;
        // SAFETY: plain queries.
        let (fin, fout) = unsafe {
            (
                vp_enum.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM),
                vp_enum.CheckVideoProcessorFormat(out_format),
            )
        };
        let fin = fin.map_err(|e| format!("video processor BGRA input: {e}"))?;
        let fout = fout.map_err(|e| format!("video processor NV12 output: {e}"))?;
        if fin & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 == 0
            || fout & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0
        {
            return Err("the video processor cannot convert BGRA to NV12".into());
        }
        // SAFETY: valid enumerator.
        let vp = unsafe { dev.vdev.CreateVideoProcessor(&vp_enum, 0) }
            .map_err(|e| format!("CreateVideoProcessor: {e}"))?;

        let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut in_view = None;
        // SAFETY: valid resource, enumerator, desc and out pointer.
        unsafe {
            dev.vdev
                .CreateVideoProcessorInputView(&bgra, &vp_enum, &in_desc, Some(&mut in_view))
        }
        .map_err(|e| format!("CreateVideoProcessorInputView: {e}"))?;
        let in_view = in_view.ok_or("CreateVideoProcessorInputView returned nothing")?;

        let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut out_views = Vec::with_capacity(surfaces.len());
        for s in surfaces {
            let mut v = None;
            // SAFETY: valid resource, enumerator, desc and out pointer.
            unsafe {
                dev.vdev
                    .CreateVideoProcessorOutputView(&s.tex, &vp_enum, &out_desc, Some(&mut v))
            }
            .map_err(|e| format!("CreateVideoProcessorOutputView: {e}"))?;
            out_views.push(v.ok_or("CreateVideoProcessorOutputView returned nothing")?);
        }

        let src_rect = full_rect(iw, ih);
        let dst_rect = full_rect(ow, oh);
        let _g = MtLock::enter(&dev.mt);
        // SAFETY: plain state setters on our processor; the rects outlive the calls.
        unsafe {
            let v = &dev.vctx;
            match &dev.vctx1 {
                Some(v1) => {
                    v1.VideoProcessorSetStreamColorSpace1(
                        &vp,
                        0,
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                    );
                    let out_cs = if out_format == DXGI_FORMAT_B8G8R8A8_UNORM {
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
                    } else {
                        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
                    };
                    v1.VideoProcessorSetOutputColorSpace1(&vp, out_cs);
                }
                None => {
                    // Bits: Usage:1, RGB_Range:1 (0 = 0-255), YCbCr_Matrix:1 (1 = BT.709),
                    // YCbCr_xvYCC:1, Nominal_Range:2 (1 = 16-235).
                    let input = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
                    let output = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                        _bitfield: (1 << 2) | (1 << 4),
                    };
                    v.VideoProcessorSetStreamColorSpace(&vp, 0, &input);
                    v.VideoProcessorSetOutputColorSpace(&vp, &output);
                }
            }
            v.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            // No driver "enhancements" (denoise, edge enhancement, super resolution, ...).
            v.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            v.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src_rect));
            v.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst_rect));
            v.VideoProcessorSetOutputTargetRect(&vp, true, Some(&dst_rect));
        }
        Ok(Converter {
            in_size,
            bgra,
            vp,
            in_view,
            out_views,
            _vp_enum: vp_enum,
        })
    }

    /// Copies `src_box` of `src` and converts it into surface `slot`. Call under [`MtLock`].
    fn run(
        &self,
        dev: &Dev,
        src: &ID3D11Texture2D,
        src_box: &D3D11_BOX,
        slot: usize,
    ) -> Result<(), String> {
        let out = &self.out_views[slot];
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(self.in_view.clone())),
            ..Default::default()
        };
        // SAFETY: `src_box` lies inside `src` and has our texture's size (checked by the caller);
        // both textures are on `dev`; the stream struct outlives the Blt call and its input view
        // reference is released right after.
        let r = unsafe {
            dev.ctx
                .CopySubresourceRegion(&self.bgra, 0, 0, 0, 0, src, 0, Some(src_box));
            let r = dev
                .vctx
                .VideoProcessorBlt(&self.vp, out, 0, std::slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            r
        };
        r.map_err(|e| format!("VideoProcessorBlt: {e}"))?;
        // SAFETY: plain call; submits the copy + conversion before NVENC reads the surface.
        unsafe { dev.ctx.Flush() };
        Ok(())
    }
}

// ---- NVENC session -----------------------------------------------------------------------------

struct Surface {
    tex: ID3D11Texture2D,
    reg: sys::NV_ENC_REGISTERED_PTR,
}

struct Session {
    api: &'static Api,
    /// The session was opened on this device: keep it alive until the session is destroyed.
    _d3d: ID3D11Device,
    mt: ID3D11Multithread,
    enc: *mut c_void,
    bitstream: sys::NV_ENC_OUTPUT_PTR,
    surfaces: Vec<Surface>,
    codec_guid: sys::GUID,
    preset_guid: sys::GUID,
    width: u32,
    height: u32,
    fps: u32,
    chroma_444: bool,
    /// Boxed: `NV_ENC_INITIALIZE_PARAMS::encodeConfig` points at it (also for reconfigure).
    config: Box<sys::NV_ENC_CONFIG>,
}

/// A mapped input surface (`nvEncMapInputResource`), unmapped by [`Session::unmap`].
struct Mapped {
    ptr: sys::NV_ENC_INPUT_PTR,
    fmt: sys::NV_ENC_BUFFER_FORMAT,
}

impl Session {
    /// Opens a bare (uninitialised) session on `dev.d3d`.
    fn open_raw(api: &'static Api, d3d: &ID3D11Device) -> Result<Session, VideoError> {
        let mt: ID3D11Multithread = d3d
            .cast()
            .map_err(|e| VideoError::Unavailable(format!("multithread: {e}")))?;
        let mut p = sys::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
            version: sys::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
            deviceType: sys::NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_DIRECTX,
            device: d3d.as_raw(),
            apiVersion: sys::NVENCAPI_VERSION,
            ..Default::default()
        };
        let mut enc = null_mut();
        let st = {
            let _g = MtLock::enter(&mt);
            // SAFETY: valid params (the device outlives the session: `Dev` holds it) and out
            // pointer.
            unsafe { nv!(api, nvEncOpenEncodeSessionEx(&mut p, &mut enc)) }
        };
        if st != OK || enc.is_null() {
            // Like FFmpeg: a failed open leaves no session to destroy.
            return Err(VideoError::Unavailable(format!(
                "NVENC session: {} (no NVIDIA GPU on this device, or all encoder sessions in use)",
                status_str(st)
            )));
        }
        Ok(Session {
            api,
            _d3d: d3d.clone(),
            mt,
            enc,
            bitstream: null_mut(),
            surfaces: Vec::new(),
            codec_guid: sys::NV_ENC_CODEC_HEVC_GUID,
            preset_guid: sys::NV_ENC_PRESET_P1_GUID,
            width: 0,
            height: 0,
            fps: 0,
            chroma_444: false,
            config: Box::default(),
        })
    }

    fn last_error(&self) -> String {
        let Some(f) = self.api.fns.nvEncGetLastErrorString else {
            return String::new();
        };
        // SAFETY: valid session; the returned string (if any) is owned by the session and valid
        // until the next call on it.
        unsafe {
            let p = f(self.enc);
            if p.is_null() {
                String::new()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }

    fn fail(&self, what: &str, st: sys::NVENCSTATUS) -> String {
        let detail = self.last_error();
        if detail.is_empty() {
            format!("{what}: {}", status_str(st))
        } else {
            format!("{what}: {} ({detail})", status_str(st))
        }
    }

    fn supports(&self, guid: sys::GUID) -> Result<bool, String> {
        let mut n = 0u32;
        // SAFETY: valid session and out pointer.
        let st = unsafe { nv!(self.api, nvEncGetEncodeGUIDCount(self.enc, &mut n)) };
        if st != OK {
            return Err(self.fail("nvEncGetEncodeGUIDCount", st));
        }
        let mut guids = vec![sys::GUID::default(); n as usize];
        let mut got = 0u32;
        // SAFETY: the array has room for `n` GUIDs.
        let st = unsafe {
            nv!(
                self.api,
                nvEncGetEncodeGUIDs(self.enc, guids.as_mut_ptr(), n, &mut got)
            )
        };
        if st != OK {
            return Err(self.fail("nvEncGetEncodeGUIDs", st));
        }
        Ok(guids.iter().take(got as usize).any(|g| *g == guid))
    }

    fn cap(&self, guid: sys::GUID, cap: sys::NV_ENC_CAPS) -> Option<i32> {
        let mut p = sys::NV_ENC_CAPS_PARAM {
            version: sys::NV_ENC_CAPS_PARAM_VER,
            capsToQuery: cap,
            ..Default::default()
        };
        let mut v = 0;
        // SAFETY: valid session, params and out pointer.
        let st = unsafe { nv!(self.api, nvEncGetEncodeCaps(self.enc, guid, &mut p, &mut v)) };
        (st == OK).then_some(v)
    }

    /// NVENC's encoded-size limits for `guid` (a failed query does not restrict).
    fn size_limits(&self, guid: sys::GUID) -> SizeLimits {
        use sys::NV_ENC_CAPS as C;
        let lim = |c, default| self.cap(guid, c).map_or(default, |v| v.max(0) as u32);
        SizeLimits {
            min: (
                lim(C::NV_ENC_CAPS_WIDTH_MIN, 1),
                lim(C::NV_ENC_CAPS_HEIGHT_MIN, 1),
            ),
            max: (
                lim(C::NV_ENC_CAPS_WIDTH_MAX, u32::MAX),
                lim(C::NV_ENC_CAPS_HEIGHT_MAX, u32::MAX),
            ),
        }
    }

    /// Opens and fully initialises a session for `params` (size already validated as even).
    fn open(
        api: &'static Api,
        dev: &Dev,
        params: &VideoParams,
        preset: u8,
    ) -> Result<Session, VideoError> {
        if params.chroma_444 && params.codec != VideoCodec::Hevc {
            return Err(VideoError::Unavailable(
                "YUV 4:4:4 NVENC is only supported for HEVC".into(),
            ));
        }
        let mut s = Session::open_raw(api, &dev.d3d)?;
        let unavailable = VideoError::Unavailable;
        let guid = codec_guid(params.codec);
        if !s.supports(guid).map_err(unavailable)? {
            return Err(unavailable(format!(
                "this GPU's NVENC has no {:?} encoder",
                params.codec
            )));
        }
        let lim = s.size_limits(guid);
        if !lim.contains(params.width, params.height) {
            return Err(unavailable(format!(
                "{}x{} is outside NVENC's {:?} limits {lim:?}",
                params.width, params.height, params.codec
            )));
        }
        s.codec_guid = guid;
        s.preset_guid = preset_guid(preset);
        s.width = params.width;
        s.height = params.height;
        s.fps = params.fps;
        s.chroma_444 = params.chroma_444;
        s.config = s.preset_config(params).map_err(unavailable)?;
        let mut init = s.init_params();
        let st = {
            let _g = MtLock::enter(&s.mt);
            // SAFETY: valid session; `init` points at `s.config`, alive for the call.
            unsafe { nv!(api, nvEncInitializeEncoder(s.enc, &mut init)) }
        };
        if st != OK {
            return Err(unavailable(s.fail("nvEncInitializeEncoder", st)));
        }
        s.create_buffers(&dev.d3d).map_err(unavailable)?;
        Ok(s)
    }

    /// The preset's configuration (P`n` + ULTRA_LOW_LATENCY) with our stream settings applied.
    fn preset_config(&self, params: &VideoParams) -> Result<Box<sys::NV_ENC_CONFIG>, String> {
        let mut pc = Box::new(sys::NV_ENC_PRESET_CONFIG {
            version: sys::NV_ENC_PRESET_CONFIG_VER,
            presetCfg: sys::NV_ENC_CONFIG {
                version: sys::NV_ENC_CONFIG_VER,
                ..Default::default()
            },
            ..Default::default()
        });
        // SAFETY: valid session and versioned out struct.
        let st = unsafe {
            nv!(
                self.api,
                nvEncGetEncodePresetConfigEx(
                    self.enc,
                    self.codec_guid,
                    self.preset_guid,
                    sys::NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                    &mut *pc,
                )
            )
        };
        if st != OK {
            return Err(self.fail("nvEncGetEncodePresetConfigEx", st));
        }
        let mut cfg = Box::new(pc.presetCfg);
        cfg.version = sys::NV_ENC_CONFIG_VER;
        cfg.gopLength = sys::NVENC_INFINITE_GOPLENGTH;
        cfg.frameIntervalP = 1; // no B-frames
        set_rate(&mut cfg, params);
        match params.codec {
            VideoCodec::Hevc => {
                cfg.profileGUID = if params.chroma_444 {
                    sys::NV_ENC_HEVC_PROFILE_FREXT_GUID
                } else {
                    sys::NV_ENC_HEVC_PROFILE_MAIN_GUID
                };
                // SAFETY: the union holds the HEVC member for the HEVC codec GUID.
                let h = unsafe { &mut cfg.encodeCodecConfig.hevcConfig };
                h.idrPeriod = sys::NVENC_INFINITE_GOPLENGTH;
                h.set_repeatSPSPPS(1);
                h.set_chromaFormatIDC(if params.chroma_444 { 3 } else { 1 });
                h.set_pixelBitDepthMinus8(0);
                set_vui(&mut h.hevcVUIParameters);
            }
            VideoCodec::H264 => {
                cfg.profileGUID = sys::NV_ENC_H264_PROFILE_HIGH_GUID;
                // SAFETY: the union holds the H.264 member for the H.264 codec GUID.
                let h = unsafe { &mut cfg.encodeCodecConfig.h264Config };
                h.idrPeriod = sys::NVENC_INFINITE_GOPLENGTH;
                h.set_repeatSPSPPS(1);
                h.chromaFormatIDC = 1;
                set_vui(&mut h.h264VUIParameters);
            }
        }
        Ok(cfg)
    }

    fn init_params(&mut self) -> sys::NV_ENC_INITIALIZE_PARAMS {
        sys::NV_ENC_INITIALIZE_PARAMS {
            version: sys::NV_ENC_INITIALIZE_PARAMS_VER,
            encodeGUID: self.codec_guid,
            presetGUID: self.preset_guid,
            encodeWidth: self.width,
            encodeHeight: self.height,
            darWidth: self.width,
            darHeight: self.height,
            frameRateNum: self.fps.max(1),
            frameRateDen: 1,
            enableEncodeAsync: 0,
            enablePTD: 1,
            encodeConfig: &mut *self.config,
            maxEncodeWidth: self.width,
            maxEncodeHeight: self.height,
            tuningInfo: sys::NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
            ..Default::default()
        }
    }

    fn create_buffers(&mut self, d3d: &ID3D11Device) -> Result<(), String> {
        let mut bp = sys::NV_ENC_CREATE_BITSTREAM_BUFFER {
            version: sys::NV_ENC_CREATE_BITSTREAM_BUFFER_VER,
            ..Default::default()
        };
        // SAFETY: valid session and versioned struct.
        let st = unsafe { nv!(self.api, nvEncCreateBitstreamBuffer(self.enc, &mut bp)) };
        if st != OK {
            return Err(self.fail("nvEncCreateBitstreamBuffer", st));
        }
        self.bitstream = bp.bitstreamBuffer;
        let (dxgi_fmt, nv_fmt) = if self.chroma_444 {
            (
                DXGI_FORMAT_B8G8R8A8_UNORM,
                sys::NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ARGB,
            )
        } else {
            (
                DXGI_FORMAT_NV12,
                sys::NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_NV12,
            )
        };
        for _ in 0..SURFACES {
            let tex = create_texture(
                d3d,
                self.width,
                self.height,
                dxgi_fmt,
                D3D11_BIND_RENDER_TARGET.0 as u32,
            )?;
            let mut rr = sys::NV_ENC_REGISTER_RESOURCE {
                version: sys::NV_ENC_REGISTER_RESOURCE_VER,
                resourceType: sys::NV_ENC_INPUT_RESOURCE_TYPE::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX,
                width: self.width,
                height: self.height,
                pitch: 0,
                subResourceIndex: 0,
                resourceToRegister: tex.as_raw(),
                bufferFormat: nv_fmt,
                bufferUsage: sys::NV_ENC_BUFFER_USAGE::NV_ENC_INPUT_IMAGE,
                ..Default::default()
            };
            let st = {
                let _g = MtLock::enter(&self.mt);
                // SAFETY: valid session; the texture stays alive in `self.surfaces` until it is
                // unregistered in `drop`.
                unsafe { nv!(self.api, nvEncRegisterResource(self.enc, &mut rr)) }
            };
            if st != OK || rr.registeredResource.is_null() {
                return Err(self.fail("nvEncRegisterResource", st));
            }
            self.surfaces.push(Surface {
                tex,
                reg: rr.registeredResource,
            });
        }
        Ok(())
    }

    /// New bitrate/fps at the same size and codec, with an IDR next.
    fn reconfigure_rate(&mut self, params: &VideoParams) -> Result<(), String> {
        let saved = (*self.config, self.fps);
        set_rate(&mut self.config, params);
        self.fps = params.fps;
        let mut rp = sys::NV_ENC_RECONFIGURE_PARAMS {
            version: sys::NV_ENC_RECONFIGURE_PARAMS_VER,
            reInitEncodeParams: self.init_params(),
            ..Default::default()
        };
        rp.set_resetEncoder(1);
        rp.set_forceIDR(1);
        let st = {
            let _g = MtLock::enter(&self.mt);
            // SAFETY: valid session; the params point at `self.config`, alive for the call.
            unsafe { nv!(self.api, nvEncReconfigureEncoder(self.enc, &mut rp)) }
        };
        if st != OK {
            (*self.config, self.fps) = saved;
            return Err(self.fail("nvEncReconfigureEncoder", st));
        }
        Ok(())
    }

    /// Maps surface `slot` for encoding. Call under [`MtLock`].
    fn map(&self, slot: usize) -> Result<Mapped, String> {
        let mut m = sys::NV_ENC_MAP_INPUT_RESOURCE {
            version: sys::NV_ENC_MAP_INPUT_RESOURCE_VER,
            registeredResource: self.surfaces[slot].reg,
            ..Default::default()
        };
        // SAFETY: valid session and registered resource.
        let st = unsafe { nv!(self.api, nvEncMapInputResource(self.enc, &mut m)) };
        if st != OK || m.mappedResource.is_null() {
            return Err(self.fail("nvEncMapInputResource", st));
        }
        Ok(Mapped {
            ptr: m.mappedResource,
            fmt: m.mappedBufferFmt,
        })
    }

    fn unmap(&self, m: Mapped) -> Result<(), String> {
        let st = {
            let _g = MtLock::enter(&self.mt);
            // SAFETY: `m` was mapped on this session and is unmapped exactly once (moved in).
            unsafe { nv!(self.api, nvEncUnmapInputResource(self.enc, m.ptr)) }
        };
        if st != OK {
            return Err(self.fail("nvEncUnmapInputResource", st));
        }
        Ok(())
    }

    /// Submits a mapped surface. Call under [`MtLock`].
    fn submit(&self, m: &Mapped, idr: bool, frame_idx: u64) -> Result<(), String> {
        let flags = if idr {
            (sys::NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_FORCEIDR.0
                | sys::NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS.0) as u32
        } else {
            0
        };
        let mut pic = sys::NV_ENC_PIC_PARAMS {
            version: sys::NV_ENC_PIC_PARAMS_VER,
            inputWidth: self.width,
            inputHeight: self.height,
            inputPitch: self.width,
            encodePicFlags: flags,
            frameIdx: frame_idx as u32,
            inputTimeStamp: frame_idx,
            inputBuffer: m.ptr,
            outputBitstream: self.bitstream,
            bufferFmt: m.fmt,
            pictureStruct: sys::NV_ENC_PIC_STRUCT::NV_ENC_PIC_STRUCT_FRAME,
            ..Default::default()
        };
        // SAFETY: valid session, mapped input and bitstream buffer.
        let st = unsafe { nv!(self.api, nvEncEncodePicture(self.enc, &mut pic)) };
        if st != OK {
            return Err(self.fail("nvEncEncodePicture", st));
        }
        Ok(())
    }

    /// Waits for the submitted picture and copies its access unit out.
    fn collect(&self) -> Result<(Vec<u8>, bool), String> {
        let mut lock = sys::NV_ENC_LOCK_BITSTREAM {
            version: sys::NV_ENC_LOCK_BITSTREAM_VER,
            outputBitstream: self.bitstream,
            ..Default::default()
        };
        // SAFETY: valid session and bitstream buffer; blocking lock (doNotWait = 0).
        let st = unsafe { nv!(self.api, nvEncLockBitstream(self.enc, &mut lock)) };
        if st != OK {
            return Err(self.fail("nvEncLockBitstream", st));
        }
        let data = if lock.bitstreamBufferPtr.is_null() {
            Vec::new()
        } else {
            // SAFETY: while locked, the buffer holds `bitstreamSizeInBytes` valid bytes.
            unsafe {
                std::slice::from_raw_parts(
                    lock.bitstreamBufferPtr as *const u8,
                    lock.bitstreamSizeInBytes as usize,
                )
            }
            .to_vec()
        };
        let key = lock.pictureType == sys::NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_IDR;
        // SAFETY: locked above, unlocked exactly once.
        let st = unsafe { nv!(self.api, nvEncUnlockBitstream(self.enc, self.bitstream)) };
        if st != OK {
            return Err(self.fail("nvEncUnlockBitstream", st));
        }
        if data.is_empty() {
            return Err("NVENC returned an empty access unit".into());
        }
        Ok((data, key))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let api = self.api;
        let _g = MtLock::enter(&self.mt);
        // SAFETY: every handle was created on this session and is released exactly once; no
        // surface is mapped (`encode` unmaps before returning); the session is destroyed last.
        unsafe {
            for s in self.surfaces.drain(..) {
                let _ = nv!(api, nvEncUnregisterResource(self.enc, s.reg));
                drop(s.tex);
            }
            if !self.bitstream.is_null() {
                let _ = nv!(api, nvEncDestroyBitstreamBuffer(self.enc, self.bitstream));
            }
            let _ = nv!(api, nvEncDestroyEncoder(self.enc));
        }
    }
}

fn set_rate(cfg: &mut sys::NV_ENC_CONFIG, p: &VideoParams) {
    let rc = &mut cfg.rcParams;
    rc.rateControlMode = sys::NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CBR;
    rc.averageBitRate = p.bitrate_bps;
    rc.maxBitRate = p.bitrate_bps;
    // One frame of VBV: flat per-frame size, so a frame never waits behind its predecessor.
    let vbv = (p.bitrate_bps / p.fps.max(1)).max(1);
    rc.vbvBufferSize = vbv;
    rc.vbvInitialDelay = vbv;
    rc.set_zeroReorderDelay(1);
    rc.set_enableLookahead(0);
}

fn set_vui(v: &mut sys::NV_ENC_CONFIG_H264_VUI_PARAMETERS) {
    v.videoSignalTypePresentFlag = 1;
    v.videoFormat = sys::NV_ENC_VUI_VIDEO_FORMAT::NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
    v.videoFullRangeFlag = 0;
    v.colourDescriptionPresentFlag = 1;
    v.colourPrimaries = sys::NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT709;
    v.transferCharacteristics =
        sys::NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
    v.colourMatrix = sys::NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_BT709;
}

// ---- public encoder ----------------------------------------------------------------------------

/// NVENC's encoded-size limits for one codec on this GPU (inclusive), see
/// [`NvencEncoder::probe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeLimits {
    /// Smallest (width, height).
    pub min: (u32, u32),
    /// Largest (width, height).
    pub max: (u32, u32),
}

impl SizeLimits {
    pub fn contains(&self, width: u32, height: u32) -> bool {
        (self.min.0..=self.max.0).contains(&width) && (self.min.1..=self.max.1).contains(&height)
    }
}

fn check_params(p: &VideoParams) -> Result<(), VideoError> {
    if p.width < 2 || p.height < 2 || !p.width.is_multiple_of(2) || !p.height.is_multiple_of(2) {
        return Err(VideoError::Codec(format!(
            "encoded size {}x{} must be even and non-zero",
            p.width, p.height
        )));
    }
    if p.fps == 0 || p.bitrate_bps == 0 {
        return Err(VideoError::Codec("fps and bitrate must be > 0".into()));
    }
    Ok(())
}

/// One NVENC session (one per lease): BGRA textures of the shared capture device in, Annex-B
/// access units out. See the [module docs](self).
pub struct NvencEncoder {
    params: VideoParams,
    preset: u8,
    next_surface: usize,
    frame_idx: u64,
    need_idr: bool,
    // Drop order (declaration order): the converter's views, then the session (unregister,
    // destroy), then our device references.
    conv: Option<Converter>,
    /// `None` only after a failed `reconfigure`.
    session: Option<Session>,
    dev: Dev,
}

// SAFETY: the encoder owns COM pointers to the shared D3D11 device (free-threaded; its immediate
// context is multithread-protected and every use here also holds `ID3D11Multithread`'s lock)
// and an NVENC session, whose handles may be used from any thread as long as calls do not
// overlap — guaranteed by `&mut self` on every method. Deliberately not `Sync`.
unsafe impl Send for NvencEncoder {}

impl NvencEncoder {
    /// Cheap, cached check that NVENC can encode `codec` here: `nvEncodeAPI64.dll` loads, the
    /// driver's API version is at least the bindings' (12.1) and a session on the shared capture
    /// device lists the codec. Returns the encoded-size limits (clamp the PiP size into them
    /// before [`new`](Self::new)). "No free session" is not cached (it is transient).
    pub fn probe(codec: VideoCodec) -> Result<SizeLimits, VideoError> {
        static CACHE: Mutex<[Option<Result<SizeLimits, String>>; 2]> = Mutex::new([None, None]);
        let idx = match codec {
            VideoCodec::Hevc => 0,
            VideoCodec::H264 => 1,
        };
        if let Some(r) = &CACHE.lock().unwrap_or_else(|e| e.into_inner())[idx] {
            return r.clone().map_err(VideoError::Unavailable);
        }
        let api = api()?;
        let (d3d, _ctx) = crate::capture::create_standalone_d3d_device()
            .map_err(|e| VideoError::Unavailable(format!("D3D11 device: {e}")))?;
        let s = Session::open_raw(api, &d3d)?;
        let guid = codec_guid(codec);
        let r = match s.supports(guid) {
            Ok(true) => Ok(s.size_limits(guid)),
            Ok(false) => Err(format!("this GPU's NVENC has no {codec:?} encoder")),
            Err(e) => return Err(VideoError::Unavailable(e)),
        };
        drop(s);
        CACHE.lock().unwrap_or_else(|e| e.into_inner())[idx] = Some(r.clone());
        r.map_err(VideoError::Unavailable)
    }

    /// Cheap, cached check that this GPU's NVENC supports HEVC YUV 4:4:4 encoding.
    pub fn probe_hevc_444() -> bool {
        static CACHE: OnceLock<bool> = OnceLock::new();
        *CACHE.get_or_init(|| {
            let Ok(api) = api() else { return false };
            let Ok((d3d, _ctx)) = crate::capture::create_standalone_d3d_device() else {
                return false;
            };
            let Ok(s) = Session::open_raw(api, &d3d) else {
                return false;
            };
            s.supports(sys::NV_ENC_CODEC_HEVC_GUID).unwrap_or(false)
                && s.cap(
                    sys::NV_ENC_CODEC_HEVC_GUID,
                    sys::NV_ENC_CAPS::NV_ENC_CAPS_SUPPORT_YUV444_ENCODE,
                ) == Some(1)
        })
    }

    /// Opens a session on the shared capture device. `params.width x params.height` is the
    /// encoded size (even). The first encoded frame is an IDR.
    pub fn new(params: VideoParams) -> Result<Self, VideoError> {
        Self::with_preset(params, PRESET)
    }

    fn with_preset(params: VideoParams, preset: u8) -> Result<Self, VideoError> {
        check_params(&params)?;
        let api = api()?;
        let dev = Dev::shared().map_err(VideoError::Unavailable)?;
        let session = Session::open(api, &dev, &params, preset)?;
        let conv = if params.chroma_444 {
            None
        } else {
            Some(
                Converter::new(
                    &dev,
                    (params.width, params.height),
                    (params.width, params.height),
                    params.fps,
                    DXGI_FORMAT_NV12,
                    &session.surfaces,
                )
                .map_err(VideoError::Unavailable)?,
            )
        };
        Ok(NvencEncoder {
            params,
            preset,
            dev,
            conv,
            session: Some(session),
            next_surface: 0,
            frame_idx: 0,
            need_idr: true,
        })
    }

    /// The current settings.
    pub fn params(&self) -> VideoParams {
        self.params
    }

    /// Encodes the `src_box` rectangle (x, y, w, h in texels) of `src` scaled to the encoded size.
    ///
    /// `src` must be a single-sampled B8G8R8A8 texture created on the shared capture device (WGC
    /// frame textures are; they can be larger than the window content, hence the box). The call
    /// is synchronous (measured on an RTX 3090: p50 ~2-3 ms at 1080p, ~7-8 ms at 2160p): the
    /// returned access unit is complete and `src` may be released or reused right after (the GPU
    /// copy out of it has finished). `force_idr` makes this frame an IDR carrying the parameter
    /// sets; so does the first frame after [`new`](Self::new)/[`reconfigure`](Self::reconfigure)
    /// and the frame after a failed one.
    pub fn encode(
        &mut self,
        src: &ID3D11Texture2D,
        src_box: Rect,
        force_idr: bool,
    ) -> Result<EncodedFrame, VideoError> {
        let r = self.encode_inner(src, src_box, force_idr);
        if r.is_err() {
            self.need_idr = true;
        }
        r.map_err(VideoError::Codec)
    }

    fn encode_inner(
        &mut self,
        src: &ID3D11Texture2D,
        src_box: Rect,
        force_idr: bool,
    ) -> Result<EncodedFrame, String> {
        let Some(session) = self.session.as_ref() else {
            return Err("the encoder has no session (a reconfigure failed)".into());
        };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid out pointer.
        unsafe { src.GetDesc(&mut desc) };
        if !matches!(
            desc.Format,
            DXGI_FORMAT_B8G8R8A8_UNORM
                | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
                | DXGI_FORMAT_B8G8R8A8_TYPELESS
        ) || desc.SampleDesc.Count != 1
        {
            return Err(format!(
                "source must be single-sampled B8G8R8A8, is {:?} x{}",
                desc.Format, desc.SampleDesc.Count
            ));
        }
        let Rect { x, y, w, h } = src_box;
        if w == 0
            || h == 0
            || x.checked_add(w).is_none_or(|r| r > desc.Width)
            || y.checked_add(h).is_none_or(|b| b > desc.Height)
        {
            return Err(format!(
                "source box {x},{y} {w}x{h} outside the {}x{} texture",
                desc.Width, desc.Height
            ));
        }
        // SAFETY: plain query.
        let src_dev = unsafe { src.GetDevice() }.map_err(|e| format!("GetDevice: {e}"))?;
        // COM identity: compare IUnknown pointers (interface pointers of one object may differ).
        let src_unk: IUnknown = src_dev.cast().map_err(|e| format!("IUnknown: {e}"))?;
        if src_unk.as_raw() != self.dev.unk.as_raw() {
            return Err("the source texture is not on the shared capture device".into());
        }
        let d3d_box = D3D11_BOX {
            left: x,
            top: y,
            front: 0,
            right: x + w,
            bottom: y + h,
            back: 1,
        };
        let slot = self.next_surface;
        self.next_surface = (slot + 1) % SURFACES;
        let idr = force_idr || self.need_idr;
        let frame_idx = self.frame_idx;
        let direct_444 =
            self.params.chroma_444 && (w, h) == (self.params.width, self.params.height);
        if !direct_444 && self.conv.as_ref().is_none_or(|c| c.in_size != (w, h)) {
            let out_fmt = if self.params.chroma_444 {
                DXGI_FORMAT_B8G8R8A8_UNORM
            } else {
                DXGI_FORMAT_NV12
            };
            self.conv = None;
            self.conv = Some(Converter::new(
                &self.dev,
                (w, h),
                (self.params.width, self.params.height),
                self.params.fps,
                out_fmt,
                &session.surfaces,
            )?);
        }

        let mapped = {
            let _g = MtLock::enter(&self.dev.mt);
            if direct_444 {
                // SAFETY: `d3d_box` is within `src` and matches `surfaces[slot].tex` dimensions.
                unsafe {
                    self.dev.ctx.CopySubresourceRegion(
                        &session.surfaces[slot].tex,
                        0,
                        0,
                        0,
                        0,
                        src,
                        0,
                        Some(&d3d_box),
                    );
                    self.dev.ctx.Flush();
                }
            } else {
                let Some(conv) = self.conv.as_ref() else {
                    return Err("no converter".into());
                };
                conv.run(&self.dev, src, &d3d_box, slot)?;
            }
            let m = session.map(slot)?;
            if let Err(e) = session.submit(&m, idr, frame_idx) {
                let _ = session.unmap(m);
                return Err(e);
            }
            m
        };
        let out = session.collect();
        let unmapped = session.unmap(mapped);
        let (data, keyframe) = out?;
        unmapped?;
        self.frame_idx += 1;
        self.need_idr = false;
        Ok(EncodedFrame {
            data: data.into(),
            keyframe,
        })
    }

    /// Applies new settings. A bitrate/fps change at the same size and codec reconfigures the
    /// running session; anything else (or a failed reconfigure) replaces the session. Either way
    /// the next frame is an IDR. On error the encoder has no session and `encode` fails until a
    /// later `reconfigure` succeeds; dropping it and falling back to tiles is the simple answer.
    pub fn reconfigure(&mut self, params: VideoParams) -> Result<(), VideoError> {
        check_params(&params)?;
        self.need_idr = true;
        if params == self.params && self.session.is_some() {
            return Ok(());
        }
        let same_shape = params.codec == self.params.codec
            && params.chroma_444 == self.params.chroma_444
            && (params.width, params.height) == (self.params.width, self.params.height);
        if same_shape
            && let Some(s) = self.session.as_mut()
            && s.reconfigure_rate(&params).is_ok()
        {
            self.params = params;
            return Ok(());
        }
        // Free the old session first: GeForce boards limit concurrent sessions.
        self.conv = None;
        self.session = None;
        let api = api()?;
        let session = Session::open(api, &self.dev, &params, self.preset)?;
        self.session = Some(session);
        self.params = params;
        self.next_surface = 0;
        Ok(())
    }
}

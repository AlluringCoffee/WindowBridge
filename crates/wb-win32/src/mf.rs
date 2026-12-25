//! Universal Windows Media Foundation video codecs (`MfEncoder`, `MfDecoder`, and `WinEncoder`).
//!
//! Covers every Windows 10/11 machine without third-party DLLs:
//! - [`WinEncoder`]: tries `NvencEncoder` (zero-copy D3D11 GPU path on NVIDIA) first, then falls
//!   back to [`MfEncoder`] (Media Foundation H.264 / HEVC encoder MFT, supporting Intel QuickSync,
//!   AMD AMF, Qualcomm, and Microsoft's built-in software H.264 MFT `CMSH264EncoderMFT`).
//!   `WB_VIDEO_ENCODER=nvenc|mf` selects a specific backend.
//! - [`MfDecoder`]: implements [`wb_codec::video::VideoDecoder`] using Windows Media Foundation
//!   (`MFVideoFormat_HEVC` / `MFVideoFormat_H264` -> `MFVideoFormat_NV12`, low-latency mode,
//!   dynamic stream-change handling), powering the Windows viewer (Phase 4).

use crate::capture::shared_gpu;
use crate::nvenc::{NvencEncoder, SizeLimits};
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::{Mutex, OnceLock};
use wb_codec::video::{
    EncodedFrame, Nv12Frame, VideoCodec, VideoDecoder, VideoError, VideoParams, is_keyframe,
};
use wb_proto::frame::Rect;
use windows::Win32::Foundation::VARIANT_TRUE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_TYPELESS, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncVideoForceKeyFrame,
    CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer, IMFActivate, IMFDXGIDeviceManager,
    IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE,
    MF_VERSION, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFSTARTUP_NOSOCKET, MFStartup, MFT_CATEGORY_VIDEO_DECODER,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoArea, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoFormat_IYUV, MFVideoFormat_NV12, MFVideoFormat_YV12, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
use windows::core::{GUID, Interface};

/// Standard MFT H.264/HEVC size bounds (64x64 .. 4096x2304; H.264 SW MFT caps at 1920x1088 on older builds, checked on open).
const MF_H264_LIMITS: SizeLimits = SizeLimits {
    min: (64, 64),
    max: (1920, 1088),
};
const MF_HEVC_LIMITS: SizeLimits = SizeLimits {
    min: (64, 64),
    max: (3840, 2160),
};

fn ensure_mf() -> Result<(), String> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    // Each thread calling into COM/MFT also needs COM initialized (RPC_E_CHANGED_MODE is fine).
    // SAFETY: plain COM thread init; harmless if already STA/MTA.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    INIT.get_or_init(|| {
        // SAFETY: process-wide Media Foundation startup without network sockets.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.map_err(|e| format!("MFStartup: {e}"))
    })
    .clone()
}

fn codec_subtype(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        VideoCodec::H264 => MFVideoFormat_H264,
    }
}

fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

fn unpack_u32_pair(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

unsafe fn set_codec_bool(mft: &IMFTransform, key: &GUID, val: bool) {
    // SAFETY: set on both IMFAttributes and ICodecAPI (different MFTs honour one or the other).
    unsafe {
        if let Ok(attrs) = mft.GetAttributes() {
            let _ = attrs.SetUINT32(key, u32::from(val));
        }
        if let Ok(api) = mft.cast::<ICodecAPI>() {
            let mut v = VARIANT::default();
            (*v.Anonymous.Anonymous).vt = VT_BOOL;
            (*v.Anonymous.Anonymous).Anonymous.boolVal = if val {
                VARIANT_TRUE
            } else {
                windows::Win32::Foundation::VARIANT_FALSE
            };
            let _ = api.SetValue(key, &v);
        }
    }
}

unsafe fn set_codec_u32(mft: &IMFTransform, key: &GUID, val: u32) {
    // SAFETY: valid GUID and VT_UI4 variant.
    unsafe {
        if let Ok(attrs) = mft.GetAttributes() {
            let _ = attrs.SetUINT32(key, val);
        }
        if let Ok(api) = mft.cast::<ICodecAPI>() {
            let mut v = VARIANT::default();
            (*v.Anonymous.Anonymous).vt = VT_UI4;
            (*v.Anonymous.Anonymous).Anonymous.ulVal = val;
            let _ = api.SetValue(key, &v);
        }
    }
}

/// Enumerate synchronous MFTs matching `(category, in_sub, out_sub)` and activate the first usable one.
fn activate_sync_mft(
    category: GUID,
    in_sub: Option<GUID>,
    out_sub: Option<GUID>,
) -> Result<IMFTransform, String> {
    ensure_mf()?;
    let in_info = in_sub.map(|sub| MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: sub,
    });
    let out_info = out_sub.map(|sub| MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: sub,
    });
    let flags = MFT_ENUM_FLAG(
        MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_LOCALMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
    );
    let mut list: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: valid type-info pointers; returned array and its COM elements are freed below.
    unsafe {
        MFTEnumEx(
            category,
            flags,
            in_info.as_ref().map(|r| r as *const _),
            out_info.as_ref().map(|r| r as *const _),
            &mut list,
            &mut count,
        )
        .map_err(|e| format!("MFTEnumEx: {e}"))?;
    }
    if count == 0 || list.is_null() {
        return Err("no matching Media Foundation transform installed".into());
    }
    let mut chosen: Result<IMFTransform, String> =
        Err("failed to activate Media Foundation transform".into());
    // SAFETY: `list` holds `count` `Option<IMFActivate>` slots allocated with CoTaskMemAlloc.
    unsafe {
        for i in 0..count as usize {
            let slot = (&mut *list.add(i)).take();
            if chosen.is_err()
                && let Some(act) = &slot
            {
                match act.ActivateObject::<IMFTransform>() {
                    Ok(t) => chosen = Ok(t),
                    Err(e) => chosen = Err(format!("ActivateObject: {e}")),
                }
            }
            drop(slot);
        }
        CoTaskMemFree(Some(list as *const _));
    }
    chosen
}

/// Convert tight or pitched BGRA8 (with optional box-nearest scale) to tight BT.709 limited-range NV12.
pub fn bgra_to_nv12_bt709(
    src: &[u8],
    src_stride: usize,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    out_nv12: &mut Vec<u8>,
) {
    let (dw, dh) = (dst_w as usize, dst_h as usize);
    let (sw, sh) = (src_w.max(1) as usize, src_h.max(1) as usize);
    let y_len = dw * dh;
    let uv_len = dw * (dh / 2);
    out_nv12.resize(y_len + uv_len, 0);
    let (y_plane, uv_plane) = out_nv12.split_at_mut(y_len);
    let same = sw == dw && sh == dh;

    for dy in 0..dh {
        let sy = if same { dy } else { (dy * sh) / dh };
        let row = &src[sy * src_stride..sy * src_stride + sw * 4];
        let y_out = &mut y_plane[dy * dw..(dy + 1) * dw];
        if same {
            for (x, y_px) in y_out.iter_mut().enumerate() {
                let b = i32::from(row[x * 4]);
                let g = i32::from(row[x * 4 + 1]);
                let r = i32::from(row[x * 4 + 2]);
                *y_px = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16).clamp(16, 235) as u8;
            }
        } else {
            for (x, y_px) in y_out.iter_mut().enumerate() {
                let sx = (x * sw) / dw;
                let b = i32::from(row[sx * 4]);
                let g = i32::from(row[sx * 4 + 1]);
                let r = i32::from(row[sx * 4 + 2]);
                *y_px = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16).clamp(16, 235) as u8;
            }
        }
    }

    let cw = dw / 2;
    let ch = dh / 2;
    for cy in 0..ch {
        let sy = if same { cy * 2 } else { (cy * 2 * sh) / dh };
        let row = &src[sy * src_stride..sy * src_stride + sw * 4];
        let uv_out = &mut uv_plane[cy * dw..(cy + 1) * dw];
        for cx in 0..cw {
            let sx = if same { cx * 2 } else { (cx * 2 * sw) / dw };
            let b = i32::from(row[sx * 4]);
            let g = i32::from(row[sx * 4 + 1]);
            let r = i32::from(row[sx * 4 + 2]);
            let u = (((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
            let v = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
            uv_out[cx * 2] = u;
            uv_out[cx * 2 + 1] = v;
        }
    }
}

/// Ensure an H.264/HEVC sample buffer starts with Annex-B start codes (MFTs emit Annex-B; if
/// length-prefixed AVCC/HVCC is ever encountered, convert 4-byte lengths to `00 00 00 01`).
fn ensure_annex_b(mut raw: Vec<u8>) -> Vec<u8> {
    if raw.starts_with(&[0, 0, 0, 1]) || raw.starts_with(&[0, 0, 1]) {
        return raw;
    }
    let mut i = 0usize;
    while i + 4 <= raw.len() {
        let len = u32::from_be_bytes([raw[i], raw[i + 1], raw[i + 2], raw[i + 3]]) as usize;
        if len == 0 || i + 4 + len > raw.len() {
            return raw;
        }
        raw[i..i + 4].copy_from_slice(&[0, 0, 0, 1]);
        i += 4 + len;
    }
    raw
}

// =============================================================================================
// MfEncoder
// =============================================================================================

/// Windows Media Foundation video encoder (H.264 / HEVC).
pub struct MfEncoder {
    params: VideoParams,
    mft: IMFTransform,
    pts_100ns: i64,
    dur_100ns: i64,
    need_idr: bool,
    nv12_buf: Vec<u8>,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

// SAFETY: accessed from one thread at a time via `&mut self`; MTA COM is initialized per thread.
unsafe impl Send for MfEncoder {}

impl MfEncoder {
    /// Cached check whether Media Foundation can encode `codec` on this machine.
    pub fn probe(codec: VideoCodec) -> Result<SizeLimits, VideoError> {
        static CACHE: Mutex<[Option<Result<SizeLimits, String>>; 2]> = Mutex::new([None, None]);
        let idx = match codec {
            VideoCodec::Hevc => 0,
            VideoCodec::H264 => 1,
        };
        if let Some(r) = &CACHE.lock().unwrap_or_else(|e| e.into_inner())[idx] {
            return r.clone().map_err(VideoError::Unavailable);
        }
        let test_params = VideoParams {
            codec,
            width: 320,
            height: 240,
            fps: 60,
            bitrate_bps: 8_000_000,
            chroma_444: false,
        };
        let r = Self::open_mft(&test_params).map(|_| match codec {
            VideoCodec::Hevc => MF_HEVC_LIMITS,
            VideoCodec::H264 => MF_H264_LIMITS,
        });
        CACHE.lock().unwrap_or_else(|e| e.into_inner())[idx] = Some(r.clone());
        r.map_err(VideoError::Unavailable)
    }

    fn open_mft(params: &VideoParams) -> Result<IMFTransform, String> {
        if params.width < 2
            || params.height < 2
            || !params.width.is_multiple_of(2)
            || !params.height.is_multiple_of(2)
        {
            return Err(format!(
                "encoded size {}x{} must be even",
                params.width, params.height
            ));
        }
        let sub = codec_subtype(params.codec);
        let mft = activate_sync_mft(
            MFT_CATEGORY_VIDEO_ENCODER,
            Some(MFVideoFormat_NV12),
            Some(sub),
        )?;
        // SAFETY: valid COM calls on newly activated synchronous encoder MFT.
        unsafe {
            set_codec_bool(&mft, &MF_LOW_LATENCY, true);
            set_codec_bool(&mft, &CODECAPI_AVLowLatencyMode, true);
            set_codec_u32(&mft, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);

            // 1. Output type MUST be set first on Media Foundation encoders.
            let out_mt: IMFMediaType =
                MFCreateMediaType().map_err(|e| format!("MFCreateMediaType: {e}"))?;
            out_mt
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("SetGUID major: {e}"))?;
            out_mt
                .SetGUID(&MF_MT_SUBTYPE, &sub)
                .map_err(|e| format!("SetGUID subtype: {e}"))?;
            out_mt
                .SetUINT32(&MF_MT_AVG_BITRATE, params.bitrate_bps.max(500_000))
                .map_err(|e| format!("SetUINT32 bitrate: {e}"))?;
            out_mt
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| format!("SetUINT32 interlace: {e}"))?;
            out_mt
                .SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    pack_u32_pair(params.width, params.height),
                )
                .map_err(|e| format!("SetUINT64 size: {e}"))?;
            out_mt
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(params.fps.max(1), 1))
                .map_err(|e| format!("SetUINT64 fps: {e}"))?;
            if params.codec == VideoCodec::H264 {
                // eAVEncH264VProfile_Main = 77 (universally supported by HW + SW MFTs, zero B-frames).
                let _ = out_mt.SetUINT32(&MF_MT_MPEG2_PROFILE, 77);
            }
            mft.SetOutputType(0, &out_mt, 0)
                .map_err(|e| format!("SetOutputType({}x{}): {e}", params.width, params.height))?;

            // 2. Choose/set NV12 input type matching the output frame size and rate.
            let mut in_set = false;
            for idx in 0..32 {
                let Ok(cand) = mft.GetInputAvailableType(0, idx) else {
                    break;
                };
                if cand.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                    let _ = cand.SetUINT64(
                        &MF_MT_FRAME_SIZE,
                        pack_u32_pair(params.width, params.height),
                    );
                    let _ = cand.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(params.fps.max(1), 1));
                    let _ = cand
                        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
                    if mft.SetInputType(0, &cand, 0).is_ok() {
                        in_set = true;
                        break;
                    }
                }
            }
            if !in_set {
                let in_mt = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType: {e}"))?;
                in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok();
                in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).ok();
                in_mt
                    .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                    .ok();
                in_mt
                    .SetUINT64(
                        &MF_MT_FRAME_SIZE,
                        pack_u32_pair(params.width, params.height),
                    )
                    .ok();
                in_mt
                    .SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(params.fps.max(1), 1))
                    .ok();
                mft.SetInputType(0, &in_mt, 0)
                    .map_err(|e| format!("SetInputType(NV12): {e}"))?;
            }

            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        Ok(mft)
    }

    pub fn new(params: VideoParams) -> Result<Self, VideoError> {
        let mft = Self::open_mft(&params).map_err(VideoError::Unavailable)?;
        let dur_100ns = (10_000_000i64 / i64::from(params.fps.max(1))).max(1);
        Ok(Self {
            params,
            mft,
            pts_100ns: 0,
            dur_100ns,
            need_idr: true,
            nv12_buf: Vec::new(),
            staging: None,
        })
    }

    pub fn params(&self) -> VideoParams {
        self.params
    }

    pub fn reconfigure(&mut self, params: VideoParams) -> Result<(), VideoError> {
        if params == self.params {
            self.need_idr = true;
            return Ok(());
        }
        let mft = Self::open_mft(&params).map_err(VideoError::Codec)?;
        self.mft = mft;
        self.params = params;
        self.pts_100ns = 0;
        self.dur_100ns = (10_000_000i64 / i64::from(params.fps.max(1))).max(1);
        self.need_idr = true;
        Ok(())
    }

    /// Encode a tight BGRA8 buffer in system memory (`src_w * src_h * 4` bytes).
    pub fn encode_bgra(
        &mut self,
        bgra: &[u8],
        src_w: u32,
        src_h: u32,
        force_idr: bool,
    ) -> Result<EncodedFrame, VideoError> {
        let row_bytes = src_w as usize * 4;
        if bgra.len() < row_bytes * src_h as usize {
            return Err(VideoError::Codec(
                "BGRA buffer smaller than dimensions".into(),
            ));
        }
        let (dw, dh) = (self.params.width, self.params.height);
        bgra_to_nv12_bt709(bgra, row_bytes, src_w, src_h, dw, dh, &mut self.nv12_buf);
        self.submit_nv12(force_idr)
    }

    /// Encode `src_box` of a D3D11 B8G8R8A8 texture on the shared capture device.
    pub fn encode(
        &mut self,
        src: &ID3D11Texture2D,
        src_box: Rect,
        force_idr: bool,
    ) -> Result<EncodedFrame, VideoError> {
        ensure_mf().map_err(VideoError::Codec)?;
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
            return Err(VideoError::Codec(format!(
                "source must be single-sampled B8G8R8A8, got {:?}",
                desc.Format
            )));
        }
        let Rect { x, y, w, h } = src_box;
        if w == 0 || h == 0 || x + w > desc.Width || y + h > desc.Height {
            return Err(VideoError::Codec("source box outside texture".into()));
        }
        let gpu = shared_gpu().map_err(|e| VideoError::Codec(format!("shared_gpu: {e}")))?;
        let mt: ID3D11Multithread = gpu
            .d3d
            .cast()
            .map_err(|e| VideoError::Codec(format!("ID3D11Multithread: {e}")))?;
        if self
            .staging
            .as_ref()
            .is_none_or(|(_, sw, sh)| (*sw, *sh) != (w, h))
        {
            let st = create_staging_tex(&gpu.d3d, w, h).map_err(VideoError::Codec)?;
            self.staging = Some((st, w, h));
        }
        let staging = self.staging.as_ref().unwrap().0.clone();
        let (dw, dh) = (self.params.width, self.params.height);
        copy_and_convert_bgra(
            &gpu.ctx,
            &mt,
            src,
            &staging,
            src_box,
            (dw, dh),
            &mut self.nv12_buf,
        )
        .map_err(VideoError::Codec)?;
        self.submit_nv12(force_idr)
    }

    fn submit_nv12(&mut self, force_idr: bool) -> Result<EncodedFrame, VideoError> {
        ensure_mf().map_err(VideoError::Codec)?;
        let idr = force_idr || self.need_idr;
        // SAFETY: COM MFT ProcessInput + ProcessOutput with owned buffers.
        unsafe {
            if idr {
                set_codec_u32(&self.mft, &CODECAPI_AVEncVideoForceKeyFrame, 1);
            }
            let sample = create_memory_sample(&self.nv12_buf, self.pts_100ns, self.dur_100ns)
                .map_err(VideoError::Codec)?;
            self.pts_100ns += self.dur_100ns;
            if let Err(e) = self.mft.ProcessInput(0, &sample, 0) {
                self.need_idr = true;
                return Err(VideoError::Codec(format!("MFT ProcessInput: {e}")));
            }
            let mut combined = Vec::new();
            while let Some(chunk) =
                pull_mft_output(&self.mft, 1024 * 1024).map_err(VideoError::Codec)?
            {
                combined.extend_from_slice(&ensure_annex_b(chunk));
            }
            if combined.is_empty() {
                self.need_idr = true;
                return Err(VideoError::Codec(
                    "MFT encoder produced no immediate output in low-latency mode".into(),
                ));
            }
            self.need_idr = false;
            let keyframe = is_keyframe(self.params.codec, &combined);
            Ok(EncodedFrame {
                data: combined.into(),
                keyframe,
            })
        }
    }
}

fn create_staging_tex(d3d: &ID3D11Device, w: u32, h: u32) -> Result<ID3D11Texture2D, String> {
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
    let mut out = None;
    // SAFETY: valid descriptor and output pointer.
    unsafe { d3d.CreateTexture2D(&desc, None, Some(&mut out)) }
        .map_err(|e| format!("CreateTexture2D staging: {e}"))?;
    out.ok_or_else(|| "CreateTexture2D returned None".into())
}

fn copy_and_convert_bgra(
    ctx: &ID3D11DeviceContext,
    mt: &ID3D11Multithread,
    src: &ID3D11Texture2D,
    staging: &ID3D11Texture2D,
    src_box: Rect,
    (dw, dh): (u32, u32),
    nv12_out: &mut Vec<u8>,
) -> Result<(), String> {
    let b = D3D11_BOX {
        left: src_box.x,
        top: src_box.y,
        front: 0,
        right: src_box.x + src_box.w,
        bottom: src_box.y + src_box.h,
        back: 1,
    };
    // SAFETY: multithread lock guards immediate context; mapped slice stays within RowPitch * h.
    unsafe {
        mt.Enter();
        ctx.CopySubresourceRegion(staging, 0, 0, 0, 0, src, 0, Some(&b));
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let mr = ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped));
        if let Err(e) = mr {
            mt.Leave();
            return Err(format!("Map staging: {e}"));
        }
        let pitch = mapped.RowPitch as usize;
        let total = pitch * src_box.h as usize;
        let bytes = std::slice::from_raw_parts(mapped.pData as *const u8, total);
        bgra_to_nv12_bt709(bytes, pitch, src_box.w, src_box.h, dw, dh, nv12_out);
        ctx.Unmap(staging, 0);
        mt.Leave();
    }
    Ok(())
}

unsafe fn create_memory_sample(data: &[u8], pts: i64, dur: i64) -> Result<IMFSample, String> {
    // SAFETY: allocates an IMFMediaBuffer of `data.len()`, copies `data` into it, and wraps in IMFSample.
    unsafe {
        let len = u32::try_from(data.len()).map_err(|_| "buffer too large".to_string())?;
        let buf: IMFMediaBuffer =
            MFCreateMemoryBuffer(len).map_err(|e| format!("MFCreateMemoryBuffer: {e}"))?;
        let mut ptr: *mut u8 = ptr::null_mut();
        buf.Lock(&mut ptr, None, None)
            .map_err(|e| format!("IMFMediaBuffer::Lock: {e}"))?;
        ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        buf.Unlock()
            .map_err(|e| format!("IMFMediaBuffer::Unlock: {e}"))?;
        buf.SetCurrentLength(len)
            .map_err(|e| format!("SetCurrentLength: {e}"))?;
        let sample: IMFSample = MFCreateSample().map_err(|e| format!("MFCreateSample: {e}"))?;
        sample
            .AddBuffer(&buf)
            .map_err(|e| format!("AddBuffer: {e}"))?;
        let _ = sample.SetSampleTime(pts);
        let _ = sample.SetSampleDuration(dur);
        Ok(sample)
    }
}

unsafe fn pull_mft_output(
    mft: &IMFTransform,
    fallback_size: u32,
) -> Result<Option<Vec<u8>>, String> {
    // SAFETY: queries stream allocation flags and calls ProcessOutput once, cleaning up ManuallyDrop fields.
    unsafe {
        let info = mft
            .GetOutputStreamInfo(0)
            .map_err(|e| format!("GetOutputStreamInfo: {e}"))?;
        let provides = (info.dwFlags
            & ((MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32))
            != 0;
        let pre_sample = if provides {
            None
        } else {
            let cap = info.cbSize.max(fallback_size);
            let buf =
                MFCreateMemoryBuffer(cap).map_err(|e| format!("MFCreateMemoryBuffer: {e}"))?;
            let s = MFCreateSample().map_err(|e| format!("MFCreateSample: {e}"))?;
            s.AddBuffer(&buf).map_err(|e| format!("AddBuffer: {e}"))?;
            Some(s)
        };
        let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(pre_sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        let res = mft.ProcessOutput(0, &mut out_buf, &mut status);
        let sample_opt = ManuallyDrop::take(&mut out_buf[0].pSample);
        let _events_opt = ManuallyDrop::take(&mut out_buf[0].pEvents);

        match res {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
            Err(e) => return Err(format!("ProcessOutput: {e}")),
        }
        let Some(sample) = sample_opt else {
            return Ok(None);
        };
        let media_buf = sample
            .ConvertToContiguousBuffer()
            .map_err(|e| format!("ConvertToContiguousBuffer: {e}"))?;
        let mut raw_ptr: *mut u8 = ptr::null_mut();
        let mut cur_len = 0u32;
        media_buf
            .Lock(&mut raw_ptr, None, Some(&mut cur_len))
            .map_err(|e| format!("Lock output: {e}"))?;
        let vec = if cur_len > 0 && !raw_ptr.is_null() {
            std::slice::from_raw_parts(raw_ptr, cur_len as usize).to_vec()
        } else {
            Vec::new()
        };
        let _ = media_buf.Unlock();
        Ok(Some(vec))
    }
}

// =============================================================================================
// WinEncoder (NVENC -> Media Foundation cascade)
// =============================================================================================

/// Unified Windows video encoder: zero-copy GPU NVENC when available, Media Foundation fallback
/// on AMD, Intel, ARM, VMs, or when NVENC concurrent sessions are exhausted.
pub enum WinEncoder {
    Nvenc(NvencEncoder),
    Mf(MfEncoder),
}

/// Lightweight primary GPU adapter + UMD driver fingerprint (`< 2 ms`, zero D3D11 handles).
/// Used to key the persistent startup video-probe cache so subsequent launches skip the 5 s probe.
pub fn gpu_adapter_fingerprint() -> Option<String> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1};
    // SAFETY: read-only DXGI factory/adapter enumeration; all COM interfaces are dropped before return.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let adapter = factory.EnumAdapters1(0).ok()?;
        let desc = adapter.GetDesc1().ok()?;
        let umd = adapter
            .CheckInterfaceSupport(&IDXGIDevice::IID)
            .unwrap_or(0);
        Some(format!(
            "{:04x}:{:04x}:{:04x}:{:02x}:{:016x}",
            desc.VendorId, desc.DeviceId, desc.SubSysId, desc.Revision, umd as u64
        ))
    }
}

impl WinEncoder {
    /// True if NVENC HEVC YUV 4:4:4 encoding is available and not disabled by `WB_VIDEO_ENCODER=mf`.
    pub fn probe_hevc_444() -> bool {
        let force_mf = std::env::var("WB_VIDEO_ENCODER")
            .ok()
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("mf") || s.eq_ignore_ascii_case("mf-sw"));
        !force_mf && NvencEncoder::probe_hevc_444()
    }

    /// Probe the best available encoder for `codec`, returning `(SizeLimits, backend_name)`.
    pub fn probe(codec: VideoCodec) -> Result<(SizeLimits, &'static str), VideoError> {
        let pref = std::env::var("WB_VIDEO_ENCODER").ok();
        let force_mf = pref
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("mf") || s.eq_ignore_ascii_case("mf-sw"));
        let force_nvenc = pref
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("nvenc"));

        if !force_mf && let Ok(limits) = NvencEncoder::probe(codec) {
            let name = match codec {
                VideoCodec::Hevc => "nvenc-hevc",
                VideoCodec::H264 => "nvenc-h264",
            };
            return Ok((limits, name));
        }
        if force_nvenc {
            return Err(VideoError::Unavailable(
                "WB_VIDEO_ENCODER=nvenc set, and NVENC is unavailable".into(),
            ));
        }
        let limits = MfEncoder::probe(codec)?;
        let name = match codec {
            VideoCodec::Hevc => "mf-hevc",
            VideoCodec::H264 => "mf-h264",
        };
        Ok((limits, name))
    }

    pub fn new(params: VideoParams) -> Result<Self, VideoError> {
        let pref = std::env::var("WB_VIDEO_ENCODER").ok();
        let force_mf = pref
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("mf") || s.eq_ignore_ascii_case("mf-sw"));
        let force_nvenc = pref
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("nvenc"));

        if !force_mf {
            match NvencEncoder::new(params) {
                Ok(enc) => return Ok(Self::Nvenc(enc)),
                Err(e) if force_nvenc => return Err(e),
                Err(_) => {}
            }
        }
        MfEncoder::new(params).map(Self::Mf)
    }

    pub fn params(&self) -> VideoParams {
        match self {
            Self::Nvenc(e) => e.params(),
            Self::Mf(e) => e.params(),
        }
    }

    pub fn reconfigure(&mut self, params: VideoParams) -> Result<(), VideoError> {
        match self {
            Self::Nvenc(e) => e.reconfigure(params),
            Self::Mf(e) => e.reconfigure(params),
        }
    }

    pub fn encode(
        &mut self,
        src: &ID3D11Texture2D,
        src_box: Rect,
        force_idr: bool,
    ) -> Result<EncodedFrame, VideoError> {
        match self {
            Self::Nvenc(e) => e.encode(src, src_box, force_idr),
            Self::Mf(e) => e.encode(src, src_box, force_idr),
        }
    }
}

// =============================================================================================
// MfDecoder (Windows Viewer VideoDecoder)
// =============================================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecSub {
    Nv12,
    Iyuv,
    Yv12,
}

/// Windows Media Foundation video decoder implementing [`wb_codec::video::VideoDecoder`].
pub struct MfDecoder {
    codec: VideoCodec,
    mft: IMFTransform,
    d3d_mgr: Option<IMFDXGIDeviceManager>,
    out_sub: DecSub,
    width: u32,
    height: u32,
    crop_w: u32,
    crop_h: u32,
    stride: usize,
    pts_100ns: i64,
}

// SAFETY: accessed from one thread at a time via `&mut self`; MTA COM is initialized per thread.
unsafe impl Send for MfDecoder {}

impl MfDecoder {
    pub fn new(codec: VideoCodec) -> Result<Self, VideoError> {
        let allow_d3d = std::env::var("WB_VIDEO_DECODER")
            .ok()
            .is_none_or(|s| !s.eq_ignore_ascii_case("mf-sw"));
        Self::new_with_d3d(codec, allow_d3d)
    }

    pub fn new_with_d3d(codec: VideoCodec, allow_d3d: bool) -> Result<Self, VideoError> {
        let sub = codec_subtype(codec);
        let mft = activate_sync_mft(MFT_CATEGORY_VIDEO_DECODER, Some(sub), None)
            .map_err(VideoError::Unavailable)?;
        // SAFETY: configure low latency, optional D3D11 device manager, initial input type, and NV12/YUV420 output type.
        unsafe {
            set_codec_bool(&mft, &MF_LOW_LATENCY, true);
            set_codec_bool(&mft, &CODECAPI_AVLowLatencyMode, true);

            let mut d3d_mgr: Option<IMFDXGIDeviceManager> = None;
            if allow_d3d
                && mft
                    .GetAttributes()
                    .and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE))
                    .unwrap_or(0)
                    != 0
                && let Ok((d3d, _ctx)) = crate::capture::create_standalone_d3d_device()
            {
                let mut token = 0u32;
                let mut mgr: Option<IMFDXGIDeviceManager> = None;
                if MFCreateDXGIDeviceManager(&mut token, &mut mgr).is_ok()
                    && let Some(mgr) = mgr
                    && mgr.ResetDevice(&d3d, token).is_ok()
                    && mft
                        .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)
                        .is_ok()
                {
                    d3d_mgr = Some(mgr);
                }
            }

            let in_mt = MFCreateMediaType()
                .map_err(|e| VideoError::Unavailable(format!("MFCreateMediaType: {e}")))?;
            in_mt
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| VideoError::Unavailable(format!("SetGUID major: {e}")))?;
            in_mt
                .SetGUID(&MF_MT_SUBTYPE, &sub)
                .map_err(|e| VideoError::Unavailable(format!("SetGUID sub: {e}")))?;
            let _ = in_mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
            let _ = in_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(1920, 1080));
            if mft.SetInputType(0, &in_mt, 0).is_err() && d3d_mgr.take().is_some() {
                let _ = mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
                mft.SetInputType(0, &in_mt, 0).map_err(|e| {
                    VideoError::Unavailable(format!("SetInputType({codec:?}): {e}"))
                })?;
            }

            let mut this = Self {
                codec,
                mft,
                d3d_mgr,
                out_sub: DecSub::Nv12,
                width: 1920,
                height: 1080,
                crop_w: 1920,
                crop_h: 1080,
                stride: 1920,
                pts_100ns: 0,
            };
            if this.negotiate_output_type().is_err() && this.d3d_mgr.take().is_some() {
                let _ = this.mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
                this.negotiate_output_type()
                    .map_err(VideoError::Unavailable)?;
            }
            let _ = this
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = this
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            Ok(this)
        }
    }

    pub fn probe(codec: VideoCodec) -> Result<&'static str, VideoError> {
        Self::new(codec).map(|d| d.backend())
    }

    unsafe fn negotiate_output_type(&mut self) -> Result<(), String> {
        // SAFETY: iterates output media types offered by the decoder MFT, preferring NV12.
        unsafe {
            let prefs = [
                (MFVideoFormat_NV12, DecSub::Nv12),
                (MFVideoFormat_IYUV, DecSub::Iyuv),
                (MFVideoFormat_YV12, DecSub::Yv12),
            ];
            for (want_guid, kind) in prefs {
                for idx in 0..64 {
                    let Ok(mt) = self.mft.GetOutputAvailableType(0, idx) else {
                        break;
                    };
                    if mt.GetGUID(&MF_MT_SUBTYPE).ok() != Some(want_guid) {
                        continue;
                    }
                    self.mft
                        .SetOutputType(0, &mt, 0)
                        .map_err(|e| format!("decoder SetOutputType: {e}"))?;
                    self.out_sub = kind;
                    if let Ok(packed) = mt.GetUINT64(&MF_MT_FRAME_SIZE) {
                        let (w, h) = unpack_u32_pair(packed);
                        if w > 0 && h > 0 {
                            self.width = w;
                            self.height = h;
                            self.crop_w = w;
                            self.crop_h = h;
                        }
                    }
                    // Cropped visible aperture (e.g. 1920x1080 coded inside 1920x1088 macroblocks).
                    let mut area = MFVideoArea::default();
                    let area_bytes = std::slice::from_raw_parts_mut(
                        (&mut area as *mut MFVideoArea).cast::<u8>(),
                        std::mem::size_of::<MFVideoArea>(),
                    );
                    if mt
                        .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, area_bytes, None)
                        .is_ok()
                        && area.Area.cx > 0
                        && area.Area.cy > 0
                    {
                        self.crop_w = (area.Area.cx as u32).min(self.width);
                        self.crop_h = (area.Area.cy as u32).min(self.height);
                    }
                    let stride_i32 = mt
                        .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                        .map(|u| u as i32)
                        .unwrap_or(self.width as i32);
                    self.stride = stride_i32.unsigned_abs().max(self.width) as usize;
                    return Ok(());
                }
            }
            Err("decoder MFT offered neither NV12 nor IYUV/YV12 output".into())
        }
    }

    fn unpack_frame(&self, buf: &[u8]) -> Result<Nv12Frame, VideoError> {
        self.unpack_frame_strided(buf, self.stride)
    }

    fn unpack_frame_strided(
        &self,
        buf: &[u8],
        stride_hint: usize,
    ) -> Result<Nv12Frame, VideoError> {
        let w = self.crop_w as usize;
        let h = self.crop_h as usize;
        let coded_h = self.height as usize;
        let stride = stride_hint.max(w);
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);

        let (mut y, mut uv) = wb_codec::video::take_nv12_planes(w * h, cw * 2 * ch);

        match self.out_sub {
            DecSub::Nv12 => {
                let y_plane_end = stride * coded_h;
                let min_needed = stride * (h.saturating_sub(1)) + w;
                if buf.len() < min_needed || buf.len() < y_plane_end + cw * 2 {
                    return Err(VideoError::Codec(format!(
                        "MF NV12 buffer {} smaller than {}x{} (stride {})",
                        buf.len(),
                        w,
                        h,
                        stride
                    )));
                }
                for r in 0..h {
                    y[r * w..(r + 1) * w].copy_from_slice(&buf[r * stride..r * stride + w]);
                }
                let uv_src = &buf[y_plane_end..];
                for r in 0..ch {
                    let off = r * stride;
                    if off + cw * 2 <= uv_src.len() {
                        uv[r * cw * 2..(r + 1) * cw * 2]
                            .copy_from_slice(&uv_src[off..off + cw * 2]);
                    }
                }
            }
            DecSub::Iyuv | DecSub::Yv12 => {
                let c_stride = stride / 2;
                let u_off = stride * coded_h;
                let v_off = u_off + c_stride * (coded_h / 2);
                if buf.len() < v_off + c_stride * ch.saturating_sub(1) + cw {
                    return Err(VideoError::Codec("MF YUV420 buffer too small".into()));
                }
                for r in 0..h {
                    y[r * w..(r + 1) * w].copy_from_slice(&buf[r * stride..r * stride + w]);
                }
                let (first_plane, second_plane) = if self.out_sub == DecSub::Iyuv {
                    (&buf[u_off..], &buf[v_off..])
                } else {
                    (&buf[v_off..], &buf[u_off..])
                };
                for r in 0..ch {
                    let u_row = &first_plane[r * c_stride..r * c_stride + cw];
                    let v_row = &second_plane[r * c_stride..r * c_stride + cw];
                    for x in 0..cw {
                        uv[r * cw * 2 + x * 2] = u_row[x];
                        uv[r * cw * 2 + x * 2 + 1] = v_row[x];
                    }
                }
            }
        }

        Ok(Nv12Frame {
            width: w as u32,
            height: h as u32,
            y,
            y_stride: w,
            uv,
            uv_stride: cw * 2,
            full_range: false,
            chroma_444: false,
        })
    }
}

impl VideoDecoder for MfDecoder {
    fn decode(&mut self, access_unit: &[u8]) -> Result<Option<Nv12Frame>, VideoError> {
        if access_unit.is_empty() {
            return Err(VideoError::Codec("empty access unit".into()));
        }
        ensure_mf().map_err(VideoError::Codec)?;
        // SAFETY: feeds one compressed Annex-B sample and drains all ready output pictures,
        // renegotiating NV12 output media type whenever SPS/PPS changes dimensions.
        unsafe {
            let sample = create_memory_sample(access_unit, self.pts_100ns, 166_666)
                .map_err(VideoError::Codec)?;
            self.pts_100ns += 166_666;
            if let Err(e) = self.mft.ProcessInput(0, &sample, 0) {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                return Err(VideoError::Codec(format!("decoder ProcessInput: {e}")));
            }
            let mut newest: Option<Nv12Frame> = None;
            for _ in 0..16 {
                let alloc_bytes =
                    ((self.stride.max(self.width as usize)) * (self.height as usize) * 2)
                        .max(1024 * 1024) as u32;
                let info = self
                    .mft
                    .GetOutputStreamInfo(0)
                    .map_err(|e| VideoError::Codec(format!("GetOutputStreamInfo: {e}")))?;
                let provides = (info.dwFlags
                    & ((MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32))
                    != 0;
                let pre_sample = if provides {
                    None
                } else {
                    let cap = info.cbSize.max(alloc_bytes);
                    let b = MFCreateMemoryBuffer(cap)
                        .map_err(|e| VideoError::Codec(format!("MFCreateMemoryBuffer: {e}")))?;
                    let s = MFCreateSample()
                        .map_err(|e| VideoError::Codec(format!("MFCreateSample: {e}")))?;
                    s.AddBuffer(&b)
                        .map_err(|e| VideoError::Codec(format!("AddBuffer: {e}")))?;
                    Some(s)
                };
                let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(pre_sample),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let res = self.mft.ProcessOutput(0, &mut out_buf, &mut status);
                let sample_opt = ManuallyDrop::take(&mut out_buf[0].pSample);
                let _events_opt = ManuallyDrop::take(&mut out_buf[0].pEvents);

                match res {
                    Ok(()) => {
                        if let Some(out_sample) = sample_opt {
                            let mut frame_res = None;
                            if let Ok(b0) = out_sample.GetBufferByIndex(0)
                                && let Ok(b2d) = b0.cast::<IMF2DBuffer>()
                            {
                                let mut p2d: *mut u8 = ptr::null_mut();
                                let mut pitch2d: i32 = 0;
                                if b2d.Lock2D(&mut p2d, &mut pitch2d).is_ok() {
                                    if !p2d.is_null() && pitch2d != 0 {
                                        let actual_stride = pitch2d.unsigned_abs() as usize;
                                        let total_rows = (self.height as usize) * 3 / 2;
                                        let slice = std::slice::from_raw_parts(
                                            p2d,
                                            actual_stride * total_rows,
                                        );
                                        frame_res =
                                            Some(self.unpack_frame_strided(slice, actual_stride));
                                    }
                                    let _ = b2d.Unlock2D();
                                }
                            }
                            if frame_res.is_none() {
                                let mb = out_sample.ConvertToContiguousBuffer().map_err(|e| {
                                    VideoError::Codec(format!("ConvertToContiguousBuffer: {e}"))
                                })?;
                                let mut p: *mut u8 = ptr::null_mut();
                                let mut n = 0u32;
                                mb.Lock(&mut p, None, Some(&mut n))
                                    .map_err(|e| VideoError::Codec(format!("Lock decoded: {e}")))?;
                                if n > 0 && !p.is_null() {
                                    let slice = std::slice::from_raw_parts(p, n as usize);
                                    frame_res = Some(self.unpack_frame(slice));
                                }
                                let _ = mb.Unlock();
                            }
                            if let Some(fr) = frame_res
                                && let Some(prev) = newest.replace(fr?)
                            {
                                wb_codec::video::recycle_nv12_planes(prev.y, prev.uv);
                            }
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.negotiate_output_type().map_err(VideoError::Codec)?;
                        continue;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => {
                        let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                        return Err(VideoError::Codec(format!("decoder ProcessOutput: {e}")));
                    }
                }
            }
            Ok(newest)
        }
    }

    fn backend(&self) -> &'static str {
        match (self.codec, self.d3d_mgr.is_some()) {
            (VideoCodec::Hevc, true) => "mf-d3d11-hevc",
            (VideoCodec::H264, true) => "mf-d3d11-h264",
            (VideoCodec::Hevc, false) => "mf-hevc",
            (VideoCodec::H264, false) => "mf-h264",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wb_codec::video::nv12_to_rgb;

    #[test]
    fn bgra_to_nv12_round_trips_bt709_colours() {
        // 4x4 solid red BGRA = [0, 0, 255, 255].
        let bgra: Vec<u8> = [0u8, 0, 255, 255].repeat(16);
        let mut nv12 = Vec::new();
        bgra_to_nv12_bt709(&bgra, 16, 4, 4, 4, 4, &mut nv12);
        assert_eq!(nv12.len(), 16 + 8);
        let rgb = nv12_to_rgb(nv12[0], nv12[16], nv12[17], false);
        assert!(rgb[0] > 245 && rgb[1] < 10 && rgb[2] < 10, "got {rgb:?}");
    }

    #[test]
    fn mf_h264_encode_decode_round_trip() {
        let params = VideoParams {
            codec: VideoCodec::H264,
            width: 320,
            height: 240,
            fps: 60,
            bitrate_bps: 8_000_000,
            chroma_444: false,
        };
        let mut enc = MfEncoder::new(params).expect("Windows 10/11 includes H.264 MFT");
        let mut dec =
            MfDecoder::new(VideoCodec::H264).expect("Windows 10/11 includes H.264 decoder MFT");

        // Feed a few frames (some MFTs emit on frame 1, or buffer at most 1 frame before emitting
        // decoded pictures; verify keyframes + colour fidelity).
        let (w, h) = (320usize, 240usize);
        let mut bgra = vec![0u8; w * h * 4];
        for px in bgra.as_chunks_mut::<4>().0 {
            // Vivid green [B=20, G=220, R=30, A=255]
            *px = [20, 220, 30, 255];
        }
        let mut decoded_frames = Vec::new();
        for i in 0..8 {
            let au = enc
                .encode_bgra(&bgra, w as u32, h as u32, i == 0)
                .expect("encode_bgra");
            if i == 0 {
                assert!(au.keyframe, "first AU must be an IDR keyframe");
            }
            if let Some(f) = dec.decode(&au.data).expect("MfDecoder::decode") {
                decoded_frames.push(f);
            }
        }
        assert!(
            !decoded_frames.is_empty(),
            "MfDecoder should produce decoded NV12 frames within 8 AUs"
        );
        let last = decoded_frames.last().unwrap();
        assert_eq!((last.width, last.height), (320, 240));
        let mid_y = last.y[(120 * last.y_stride) + 160];
        let mid_u = last.uv[(60 * last.uv_stride) + 160];
        let mid_v = last.uv[(60 * last.uv_stride) + 161];
        let rgb = nv12_to_rgb(mid_y, mid_u, mid_v, last.full_range);
        assert!(
            rgb[1] > 180 && rgb[0] < 80 && rgb[2] < 80,
            "decoded colour should be green, got {rgb:?}"
        );
    }

    #[test]
    fn mf_h264_d3d11_and_sw_decode_round_trip_with_resize() {
        for allow_d3d in [true, false] {
            let mut dec = MfDecoder::new_with_d3d(VideoCodec::H264, allow_d3d)
                .expect("Windows 10/11 includes H.264 decoder MFT");
            for (w, h) in [(320u32, 240u32), (640u32, 360u32)] {
                let mut enc = MfEncoder::new(VideoParams {
                    codec: VideoCodec::H264,
                    width: w,
                    height: h,
                    fps: 60,
                    bitrate_bps: 8_000_000,
                    chroma_444: false,
                })
                .expect("MfEncoder");
                let bgra = [20u8, 220, 30, 255].repeat((w * h) as usize);
                let mut got = None;
                for i in 0..8 {
                    let au = enc.encode_bgra(&bgra, w, h, i == 0).unwrap();
                    if let Some(f) = dec.decode(&au.data).unwrap() {
                        got = Some(f);
                    }
                }
                let f = got.expect("decoded frame");
                assert_eq!((f.width, f.height), (w, h));
            }
        }
    }
}

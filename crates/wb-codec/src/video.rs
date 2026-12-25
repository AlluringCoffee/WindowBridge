//! Motion-mode video (M7): types shared by the origin's hardware encoder and the viewer's decoder.
//!
//! Backends: NVENC on Windows (`wb-win32::nvenc`, D3D11 input), FFmpeg with NVDEC on Linux
//! (feature `ffmpeg`, [`ffmpeg`] module). One [`EncodedFrame`] = one Annex-B access unit = one
//! `Frame::Video` message. Pictures are NV12, BT.709; the encoder signals the range in the VUI.

use bytes::Bytes;
pub use wb_proto::VideoCodec;

/// Default encode rate while in motion.
pub const DEFAULT_FPS: u32 = 60;
/// Default bitrate = width x height x fps x this / 1000 bits (0.3 bit per pixel per frame).
pub const DEFAULT_MILLIBITS_PER_PIXEL: u64 = 300;
/// Lower bound of the default bitrate.
pub const MIN_BITRATE_BPS: u32 = 8_000_000;
/// Default upper bound (`--video-max-mbps`); ~10 % of the 1 Gbit/s LAN.
pub const DEFAULT_MAX_BITRATE_BPS: u32 = 80_000_000;
/// Smallest encoded dimension.
pub const MIN_DIM: u32 = 64;

/// Settings of one encoder session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoParams {
    pub codec: VideoCodec,
    /// Encoded size (even), see [`fit_video_size`].
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub chroma_444: bool,
}

/// Default bitrate for an encoded size, clamped to `[MIN_BITRATE_BPS, cap_bps]`.
pub fn default_bitrate(width: u32, height: u32, fps: u32, cap_bps: u32) -> u32 {
    let bits =
        u64::from(width) * u64::from(height) * u64::from(fps) * DEFAULT_MILLIBITS_PER_PIXEL / 1000;
    let cap = cap_bps.max(MIN_BITRATE_BPS);
    bits.clamp(u64::from(MIN_BITRATE_BPS), u64::from(cap)) as u32
}

/// Encoded size for a `src` capture shown in a `view` picture (both in physical pixels): the
/// source scaled down, never up, to fit the view with its aspect kept; even dimensions, at least
/// [`MIN_DIM`] (or the source size when the source is smaller). `view` of 0x0 = unknown = source.
pub fn fit_video_size(src_w: u32, src_h: u32, view_w: u32, view_h: u32) -> (u32, u32) {
    let even = |v: u32| (v & !1).max(2);
    if src_w == 0 || src_h == 0 {
        return (2, 2);
    }
    if view_w == 0 || view_h == 0 || (view_w >= src_w && view_h >= src_h) {
        return (even(src_w), even(src_h));
    }
    // scale = min(view_w / src_w, view_h / src_h), in integer math.
    let (w, h) = if u64::from(view_w) * u64::from(src_h) <= u64::from(view_h) * u64::from(src_w) {
        (
            view_w,
            (u64::from(src_h) * u64::from(view_w) / u64::from(src_w)) as u32,
        )
    } else {
        (
            (u64::from(src_w) * u64::from(view_h) / u64::from(src_h)) as u32,
            view_h,
        )
    };
    let floor_w = MIN_DIM.min(src_w);
    let floor_h = MIN_DIM.min(src_h);
    (even(w.max(floor_w)), even(h.max(floor_h)))
}

/// One encoded access unit (Annex-B start codes; a keyframe carries its parameter sets).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedFrame {
    pub data: Bytes,
    pub keyframe: bool,
}

/// A decoded picture in system memory: NV12 (Y plane, then interleaved CbCr at half size),
/// BT.709; `full_range` false = limited (16-235). Rows may be padded (`*_stride` >= width).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nv12Frame {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub y_stride: usize,
    pub uv: Vec<u8>,
    pub uv_stride: usize,
    pub full_range: bool,
    pub chroma_444: bool,
}

const MAX_POOLED_PLANE_BYTES: usize = 32 * 1024 * 1024;
const MAX_NV12_POOL: usize = 4;
static NV12_POOL: std::sync::Mutex<Vec<(Vec<u8>, Vec<u8>)>> = std::sync::Mutex::new(Vec::new());

/// Rent `(y, uv)` plane buffers sized to `(y_len, uv_len)` from the bounded free-list, or
/// allocate fresh ones when empty.
pub fn take_nv12_planes(y_len: usize, uv_len: usize) -> (Vec<u8>, Vec<u8>) {
    if let Ok(mut pool) = NV12_POOL.lock()
        && let Some(idx) = pool
            .iter()
            .position(|(y, uv)| y.capacity() >= y_len && uv.capacity() >= uv_len)
            .or_else(|| (!pool.is_empty()).then_some(0))
    {
        let (mut y, mut uv) = pool.swap_remove(idx);
        y.resize(y_len, 0);
        uv.resize(uv_len, 0);
        return (y, uv);
    }
    (vec![0u8; y_len], vec![0u8; uv_len])
}

/// Return `(y, uv)` plane buffers to the bounded free-list for reuse on the next decoded frame.
pub fn recycle_nv12_planes(mut y: Vec<u8>, mut uv: Vec<u8>) {
    if y.capacity() == 0
        || y.capacity() > MAX_POOLED_PLANE_BYTES
        || uv.capacity() > MAX_POOLED_PLANE_BYTES
    {
        return;
    }
    if let Ok(mut pool) = NV12_POOL.lock()
        && pool.len() < MAX_NV12_POOL
    {
        y.clear();
        uv.clear();
        pool.push((y, uv));
    }
}

/// Drop all pooled `(y, uv)` plane buffers to release memory when no video leases are active.
pub fn clear_nv12_pool() {
    if let Ok(mut pool) = NV12_POOL.lock() {
        pool.clear();
        pool.shrink_to_fit();
    }
}

#[cfg(test)]
mod nv12_pool_tests {
    use super::*;

    #[test]
    fn take_recycle_and_clear_pool() {
        clear_nv12_pool();
        let (y, uv) = take_nv12_planes(4096, 2048);
        assert_eq!(y.len(), 4096);
        assert_eq!(uv.len(), 2048);
        recycle_nv12_planes(y, uv);
        assert_eq!(NV12_POOL.lock().unwrap().len(), 1);
        clear_nv12_pool();
        assert_eq!(NV12_POOL.lock().unwrap().len(), 0);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum VideoError {
    /// No usable backend (no driver, library or hardware); callers fall back to tiles.
    #[error("video backend unavailable: {0}")]
    Unavailable(String),
    /// The backend failed on this stream; the viewer asks for a keyframe and carries on.
    #[error("video codec error: {0}")]
    Codec(String),
}

/// Viewer-side decoder. Fed one access unit per call, in order; returns the picture as soon as
/// it is decoded (no reordering: the encoder never uses B-frames).
pub trait VideoDecoder: Send {
    fn decode(&mut self, access_unit: &[u8]) -> Result<Option<Nv12Frame>, VideoError>;
    /// "nvdec", "software", ... for logs and status.
    fn backend(&self) -> &'static str;
}

/// Convert tightly packed `w x h` BGRA (`4 * w` stride) into BT.709 limited-range NV12 (`y_out`,
/// `uv_out`). Used by software-fed hardware encoders (Media Foundation on Windows, `FfmpegEncoder`
/// on Linux).
pub fn bgra_to_nv12(
    bgra: &[u8],
    w: u32,
    h: u32,
    y_out: &mut [u8],
    y_stride: usize,
    uv_out: &mut [u8],
    uv_stride: usize,
) {
    let (wu, hu) = (w as usize, h as usize);
    if wu == 0 || hu == 0 || bgra.len() < wu * hu * 4 {
        return;
    }
    let src_stride = wu * 4;
    for row in 0..hu {
        let srow = &bgra[row * src_stride..(row + 1) * src_stride];
        let drow = &mut y_out[row * y_stride..row * y_stride + wu];
        for x in 0..wu {
            let b = i32::from(srow[4 * x]);
            let g = i32::from(srow[4 * x + 1]);
            let r = i32::from(srow[4 * x + 2]);
            // BT.709 studio swing: Y = 16 + (47*R + 157*G + 16*B + 128) >> 8
            drow[x] = (16 + ((47 * r + 157 * g + 16 * b + 128) >> 8)).clamp(16, 235) as u8;
        }
    }
    let cw = wu.div_ceil(2);
    let ch = hu.div_ceil(2);
    for cy in 0..ch {
        let r0 = &bgra[(2 * cy) * src_stride..(2 * cy + 1) * src_stride];
        let r1 = if 2 * cy + 1 < hu {
            &bgra[(2 * cy + 1) * src_stride..(2 * cy + 2) * src_stride]
        } else {
            r0
        };
        let duv = &mut uv_out[cy * uv_stride..cy * uv_stride + cw * 2];
        for cx in 0..cw {
            let x0 = 2 * cx;
            let x1 = (x0 + 1).min(wu - 1);
            let b = (i32::from(r0[4 * x0])
                + i32::from(r0[4 * x1])
                + i32::from(r1[4 * x0])
                + i32::from(r1[4 * x1])
                + 2)
                >> 2;
            let g = (i32::from(r0[4 * x0 + 1])
                + i32::from(r0[4 * x1 + 1])
                + i32::from(r1[4 * x0 + 1])
                + i32::from(r1[4 * x1 + 1])
                + 2)
                >> 2;
            let r = (i32::from(r0[4 * x0 + 2])
                + i32::from(r0[4 * x1 + 2])
                + i32::from(r1[4 * x0 + 2])
                + i32::from(r1[4 * x1 + 2])
                + 2)
                >> 2;
            let cb = (128 + ((-26 * r - 87 * g + 112 * b + 128) >> 8)).clamp(16, 240) as u8;
            let cr = (128 + ((112 * r - 102 * g - 10 * b + 128) >> 8)).clamp(16, 240) as u8;
            duv[2 * cx] = cb;
            duv[2 * cx + 1] = cr;
        }
    }
}

/// Convert tightly packed `w x h` BGRA (`4 * w` stride) into BT.709 limited-range planar YUV 4:4:4.
#[allow(clippy::too_many_arguments)]
pub fn bgra_to_yuv444_planar(
    bgra: &[u8],
    w: u32,
    h: u32,
    y_out: &mut [u8],
    y_stride: usize,
    u_out: &mut [u8],
    u_stride: usize,
    v_out: &mut [u8],
    v_stride: usize,
) {
    let (wu, hu) = (w as usize, h as usize);
    if wu == 0 || hu == 0 || bgra.len() < wu * hu * 4 {
        return;
    }
    let src_stride = wu * 4;
    for row in 0..hu {
        let srow = &bgra[row * src_stride..(row + 1) * src_stride];
        let dy = &mut y_out[row * y_stride..row * y_stride + wu];
        let du = &mut u_out[row * u_stride..row * u_stride + wu];
        let dv = &mut v_out[row * v_stride..row * v_stride + wu];
        for x in 0..wu {
            let b = i32::from(srow[4 * x]);
            let g = i32::from(srow[4 * x + 1]);
            let r = i32::from(srow[4 * x + 2]);
            dy[x] = (16 + ((47 * r + 157 * g + 16 * b + 128) >> 8)).clamp(16, 235) as u8;
            du[x] = (128 + ((-26 * r - 87 * g + 112 * b + 128) >> 8)).clamp(16, 240) as u8;
            dv[x] = (128 + ((112 * r - 102 * g - 10 * b + 128) >> 8)).clamp(16, 240) as u8;
        }
    }
}

/// Fast bilinear BGRA resizer from `sw x sh` into `dst` (`dw * dh * 4` bytes).
pub fn bgra_scale_into(src: &[u8], sw: u32, sh: u32, dst: &mut Vec<u8>, dw: u32, dh: u32) {
    let (swu, shu, dwu, dhu) = (sw as usize, sh as usize, dw as usize, dh as usize);
    if swu == 0 || shu == 0 || dwu == 0 || dhu == 0 || src.len() < swu * shu * 4 {
        dst.clear();
        return;
    }
    let need = dwu * dhu * 4;
    dst.resize(need, 0);
    if swu == dwu && shu == dhu {
        dst.copy_from_slice(&src[..need]);
        return;
    }
    let src_stride = swu * 4;
    let dst_stride = dwu * 4;
    for y in 0..dhu {
        let sy_fp = ((y as u64 * shu as u64) << 16) / dhu as u64;
        let sy0 = ((sy_fp >> 16) as usize).min(shu - 1);
        let sy1 = (sy0 + 1).min(shu - 1);
        let fy = (sy_fp & 0xFFFF) as u32;
        let iy = 65536 - fy;
        let r0 = &src[sy0 * src_stride..(sy0 + 1) * src_stride];
        let r1 = &src[sy1 * src_stride..(sy1 + 1) * src_stride];
        let out = &mut dst[y * dst_stride..(y + 1) * dst_stride];
        for x in 0..dwu {
            let sx_fp = ((x as u64 * swu as u64) << 16) / dwu as u64;
            let sx0 = ((sx_fp >> 16) as usize).min(swu - 1);
            let sx1 = (sx0 + 1).min(swu - 1);
            let fx = (sx_fp & 0xFFFF) as u32;
            let ix = 65536 - fx;
            let w00 = (ix >> 8) * (iy >> 8);
            let w10 = (fx >> 8) * (iy >> 8);
            let w01 = (ix >> 8) * (fy >> 8);
            let w11 = (fx >> 8) * (fy >> 8);
            let wsum = (w00 + w10 + w01 + w11).max(1);
            for c in 0..4 {
                let v = u32::from(r0[sx0 * 4 + c]) * w00
                    + u32::from(r0[sx1 * 4 + c]) * w10
                    + u32::from(r1[sx0 * 4 + c]) * w01
                    + u32::from(r1[sx1 * 4 + c]) * w11;
                out[x * 4 + c] = (v / wsum) as u8;
            }
        }
    }
}

/// NAL unit types found in an Annex-B access unit (HEVC: 6 bits after the forbidden bit; H.264:
/// low 5 bits). Used by tests and by the viewer to check a stream starts at a keyframe.
pub fn nal_types(codec: VideoCodec, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        let sc = if data[i..].starts_with(&[0, 0, 1]) {
            3
        } else if data[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else {
            i += 1;
            continue;
        };
        if let Some(&b) = data.get(i + sc) {
            out.push(match codec {
                VideoCodec::Hevc => (b >> 1) & 0x3F,
                VideoCodec::H264 => b & 0x1F,
            });
        }
        i += sc;
    }
    out
}

/// True when the access unit holds an IDR/IRAP picture.
pub fn is_keyframe(codec: VideoCodec, data: &[u8]) -> bool {
    nal_types(codec, data).into_iter().any(|t| match codec {
        VideoCodec::Hevc => (16..=21).contains(&t),
        VideoCodec::H264 => t == 5,
    })
}

/// CPU reference NV12 -> RGB conversion (BT.709 matrix; `full_range` false = limited, Y 16-235 and
/// CbCr 16-240). The viewer's GPU shader mirrors this.
pub fn nv12_to_rgb(y: u8, u: u8, v: u8, full_range: bool) -> [u8; 3] {
    let (yf, cb, cr) = if full_range {
        (f32::from(y), f32::from(u) - 128.0, f32::from(v) - 128.0)
    } else {
        (
            (f32::from(y) - 16.0) * (255.0 / 219.0),
            (f32::from(u) - 128.0) * (255.0 / 224.0),
            (f32::from(v) - 128.0) * (255.0 / 224.0),
        )
    };
    let r = yf + 1.5748 * cr;
    let g = yf - 0.187_324 * cb - 0.468_124 * cr;
    let b = yf + 1.8556 * cb;
    [r, g, b].map(|c| c.round().clamp(0.0, 255.0) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_aspect_and_never_upscales() {
        assert_eq!(fit_video_size(1920, 1080, 3840, 2160), (1920, 1080));
        assert_eq!(fit_video_size(1920, 1080, 0, 0), (1920, 1080));
        assert_eq!(fit_video_size(3169, 2160, 1584, 1080), (1584, 1078));
        assert_eq!(fit_video_size(1282, 1056, 962, 564), (684, 564));
        assert_eq!(fit_video_size(1281, 721, 4000, 4000), (1280, 720));
        let (w, h) = fit_video_size(4000, 100, 200, 200);
        assert_eq!((w % 2, h % 2), (0, 0));
        assert!(w <= 200 && h >= 2);
    }

    #[test]
    fn bitrate_is_clamped() {
        assert_eq!(
            default_bitrate(1920, 1080, 60, DEFAULT_MAX_BITRATE_BPS),
            37_324_800
        );
        assert_eq!(
            default_bitrate(320, 240, 60, DEFAULT_MAX_BITRATE_BPS),
            MIN_BITRATE_BPS
        );
        assert_eq!(
            default_bitrate(3840, 2160, 60, DEFAULT_MAX_BITRATE_BPS),
            80_000_000
        );
        assert_eq!(default_bitrate(3840, 2160, 60, 1), MIN_BITRATE_BPS);
    }

    #[test]
    fn nv12_to_rgb_bt709() {
        // Limited range: black, white, mid grey.
        assert_eq!(nv12_to_rgb(16, 128, 128, false), [0, 0, 0]);
        assert_eq!(nv12_to_rgb(235, 128, 128, false), [255, 255, 255]);
        assert_eq!(nv12_to_rgb(126, 128, 128, false), [128, 128, 128]);
        // Limited-range BT.709 red / green / blue (Y,Cb,Cr = 63,102,240 / 173,42,26 / 32,240,118).
        let near = |a: [u8; 3], b: [u8; 3]| a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= 1);
        assert!(near(nv12_to_rgb(63, 102, 240, false), [255, 0, 0]));
        assert!(near(nv12_to_rgb(173, 42, 26, false), [0, 255, 0]));
        assert!(near(nv12_to_rgb(32, 240, 118, false), [0, 0, 255]));
        // Full range is the identity on grey and clamps out-of-gamut values.
        assert_eq!(nv12_to_rgb(77, 128, 128, true), [77, 77, 77]);
        assert_eq!(nv12_to_rgb(0, 128, 128, false), [0, 0, 0]);
    }

    #[test]
    fn finds_keyframes() {
        // HEVC: VPS(32) SPS(33) PPS(34) IDR_W_RADL(19); then a TRAIL_R(1) picture.
        let idr = [
            0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 1, 0, 0, 1, 0x44, 1, 0, 0, 1, 0x26, 1,
        ];
        assert_eq!(nal_types(VideoCodec::Hevc, &idr), vec![32, 33, 34, 19]);
        assert!(is_keyframe(VideoCodec::Hevc, &idr));
        assert!(!is_keyframe(VideoCodec::Hevc, &[0, 0, 1, 0x02, 1]));
        // H.264: SPS(7) PPS(8) IDR(5).
        assert!(is_keyframe(
            VideoCodec::H264,
            &[0, 0, 0, 1, 0x67, 0, 0, 1, 0x68, 0, 0, 1, 0x65]
        ));
        assert!(!is_keyframe(VideoCodec::H264, &[0, 0, 1, 0x41]));
    }

    #[test]
    fn bgra_to_nv12_round_trips_bt709_primaries() {
        let mut bgra = [0u8; 4 * 4];
        // Pure red (B=0, G=0, R=255, A=255) across 2x2 block.
        for px in bgra.as_chunks_mut::<4>().0 {
            *px = [0, 0, 255, 255];
        }
        let mut y = [0u8; 4];
        let mut uv = [0u8; 2];
        bgra_to_nv12(&bgra, 2, 2, &mut y, 2, &mut uv, 2);
        let rgb = nv12_to_rgb(y[0], uv[0], uv[1], false);
        assert!(rgb[0] >= 250 && rgb[1] <= 5 && rgb[2] <= 5, "got {rgb:?}");
    }

    #[test]
    fn bgra_to_yuv444_preserves_1px_alternating_stripes() {
        // 4x2 alternating 1px red and blue vertical stripes.
        let mut bgra = Vec::with_capacity(4 * 2 * 4);
        for _y in 0..2 {
            for x in 0..4 {
                if x % 2 == 0 {
                    bgra.extend_from_slice(&[0, 0, 255, 255]); // red
                } else {
                    bgra.extend_from_slice(&[255, 0, 0, 255]); // blue
                }
            }
        }
        let mut y = vec![0u8; 8];
        let mut u = vec![0u8; 8];
        let mut v = vec![0u8; 8];
        bgra_to_yuv444_planar(&bgra, 4, 2, &mut y, 4, &mut u, 4, &mut v, 4);
        let even = nv12_to_rgb(y[0], u[0], v[0], false);
        let odd = nv12_to_rgb(y[1], u[1], v[1], false);
        assert!(even[0] > 220 && even[2] < 30, "even={even:?}");
        assert!(odd[2] > 220 && odd[0] < 30, "odd={odd:?}");
    }

    #[test]
    fn bgra_scale_into_handles_odd_dimensions() {
        let src = vec![42u8; 801 * 601 * 4];
        let mut dst = Vec::new();
        bgra_scale_into(&src, 801, 601, &mut dst, 800, 600);
        assert_eq!(dst.len(), 800 * 600 * 4);
        assert_eq!(&dst[0..4], &[42, 42, 42, 42]);
    }
}

//! GPU tests, `#[ignore]`d by default (they need an NVIDIA GPU):
//!
//! `cargo test -p wb-win32 nvenc -- --ignored --nocapture --test-threads=1`
//!
//! Synthetic textures only (CPU-generated BGRA uploaded with `UpdateSubresource`): nothing
//! captures or touches a window. The ffmpeg/ffprobe checks are skipped with a message when the
//! binaries are missing (`WB_FFMPEG_DIR` overrides their directory).

use super::*;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use wb_codec::video::{
    DEFAULT_MAX_BITRATE_BPS, default_bitrate, fit_video_size, is_keyframe, nal_types,
};
use windows::Win32::Graphics::Direct3D11::{D3D11_QUERY_DESC, D3D11_QUERY_EVENT};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;

const FFMPEG_DIR: &str = "";
const FPS: u32 = 60;
const WARM_UP: usize = 30;

fn tool(name: &str) -> Option<PathBuf> {
    let dir = std::env::var_os("WB_FFMPEG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(FFMPEG_DIR));
    let p = dir.join(format!("{name}.exe"));
    if p.is_file() {
        Some(p)
    } else {
        println!(
            "{name}.exe not found in {}: skipping its checks",
            dir.display()
        );
        None
    }
}

fn dev() -> Dev {
    Dev::shared().expect("shared D3D11 device")
}

fn params(codec: VideoCodec, w: u32, h: u32, bitrate_bps: u32) -> VideoParams {
    VideoParams {
        codec,
        width: w,
        height: h,
        fps: FPS,
        bitrate_bps,
        chroma_444: false,
    }
}

fn default_params(codec: VideoCodec, w: u32, h: u32) -> VideoParams {
    params(
        codec,
        w,
        h,
        default_bitrate(w, h, FPS, DEFAULT_MAX_BITRATE_BPS),
    )
}

fn source_texture(dev: &Dev, w: u32, h: u32) -> ID3D11Texture2D {
    create_texture(
        &dev.d3d,
        w,
        h,
        DXGI_FORMAT_B8G8R8A8_UNORM,
        D3D11_BIND_SHADER_RESOURCE.0 as u32,
    )
    .expect("source texture")
}

fn upload(dev: &Dev, tex: &ID3D11Texture2D, data: &[u8], w: u32) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: valid out pointer.
    unsafe { tex.GetDesc(&mut desc) };
    assert_eq!(data.len(), (desc.Width * desc.Height * 4) as usize);
    {
        let _g = MtLock::enter(&dev.mt);
        // SAFETY: `data` covers the whole texture (checked above) with row pitch `w * 4`.
        unsafe {
            dev.ctx
                .UpdateSubresource(tex, 0, None, data.as_ptr().cast(), w * 4, 0)
        };
    }
    gpu_idle(dev);
}

/// Waits until the GPU has executed everything submitted so far, so that encode timings measure
/// the encoder and not the CPU→GPU upload of the synthetic frame (a WGC texture is already on
/// the GPU).
fn gpu_idle(dev: &Dev) {
    let desc = D3D11_QUERY_DESC {
        Query: D3D11_QUERY_EVENT,
        MiscFlags: 0,
    };
    let mut q = None;
    // SAFETY: valid desc and out pointer.
    unsafe { dev.d3d.CreateQuery(&desc, Some(&mut q)) }.expect("CreateQuery");
    let q = q.expect("query");
    {
        let _g = MtLock::enter(&dev.mt);
        // SAFETY: plain context calls on our query.
        unsafe {
            dev.ctx.End(&q);
            dev.ctx.Flush();
        }
    }
    loop {
        let mut done = windows::core::BOOL(0);
        // SAFETY: `done` is a BOOL, the size an event query returns.
        let r = unsafe {
            dev.ctx.GetData(
                &q,
                Some((&raw mut done).cast()),
                size_of::<windows::core::BOOL>() as u32,
                0,
            )
        };
        if r.is_err() || done.as_bool() {
            return;
        }
        std::thread::yield_now();
    }
}

/// A BGRA texture on a second, unrelated D3D11 device.
fn other_device_texture(w: u32, h: u32) -> ID3D11Texture2D {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
    };
    let mut d = None;
    // SAFETY: out pointer is a valid local; hardware driver, no software module.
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
            None,
        )
    }
    .expect("second device");
    create_texture(
        &d.expect("device"),
        w,
        h,
        DXGI_FORMAT_B8G8R8A8_UNORM,
        D3D11_BIND_SHADER_RESOURCE.0 as u32,
    )
    .expect("texture on the second device")
}

fn fmt_name(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::Hevc => "hevc",
        VideoCodec::H264 => "h264",
    }
}

fn has_param_sets(codec: VideoCodec, au: &[u8]) -> bool {
    let t = nal_types(codec, au);
    match codec {
        VideoCodec::Hevc => [32, 33, 34].iter().all(|n| t.contains(n)),
        VideoCodec::H264 => [7, 8].iter().all(|n| t.contains(n)),
    }
}

fn pct(sorted: &[Duration], p: f64) -> f64 {
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i].as_secs_f64() * 1e3
}

fn timing_line(label: &str, times: &[Duration], sizes: &[usize]) -> (f64, f64, f64) {
    let mut t: Vec<Duration> = times.to_vec();
    t.sort();
    let (p50, p95, max) = (pct(&t, 0.5), pct(&t, 0.95), pct(&t, 1.0));
    let avg = sizes.iter().sum::<usize>() as f64 / sizes.len().max(1) as f64;
    println!(
        "{label}: encode p50 {p50:.2} ms, p95 {p95:.2} ms, max {max:.2} ms over {} frames; \
         avg AU {:.1} KB",
        t.len(),
        avg / 1024.0
    );
    (p50, p95, max)
}

/// Animated synthetic content in a `tex_w x tex_h` BGRA buffer: a smooth diagonal colour
/// gradient that scrolls plus a moving white box, inside `content`; opaque magenta outside it
/// (which must never show up in the encoded picture).
struct Scene {
    tex_w: u32,
    content: Rect,
    pattern: Vec<u8>,
    buf: Vec<u8>,
    /// Pseudo-random bytes for [`Scene::noise`] (lazily made).
    noise: Vec<u8>,
}

const PERIOD: usize = 512;

impl Scene {
    fn new(tex_w: u32, tex_h: u32, content: Rect) -> Self {
        let tri = |i: usize| {
            let v = i % PERIOD;
            (if v < 256 { v } else { PERIOD - 1 - v }) as u8
        };
        let n = content.w as usize + PERIOD;
        let mut pattern = Vec::with_capacity(n * 4);
        for i in 0..n {
            pattern.extend_from_slice(&[tri(i), tri(i + 170), tri(i + 340), 255]);
        }
        let mut buf = vec![0u8; tex_w as usize * tex_h as usize * 4];
        for px in buf.as_chunks_mut::<4>().0 {
            *px = [255, 0, 255, 255];
        }
        Scene {
            tex_w,
            content,
            pattern,
            buf,
            noise: Vec::new(),
        }
    }

    /// Overwrites the lower half of the content with fresh noise (worst case for the encoder:
    /// nothing to predict, so the AU size hits the CBR target).
    fn noise(&mut self, t: usize) {
        let c = self.content;
        let (cw, half) = (c.w as usize * 4, c.h as usize / 2);
        if self.noise.is_empty() {
            let mut x = 0x9E37_79B9_7F4A_7C15u64;
            self.noise = (0..(cw * half + (1 << 20)) / 8 + 1)
                .flat_map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x.to_le_bytes()
                })
                .collect();
        }
        let shift = (t * 40_961) % (1 << 20);
        for y in 0..half {
            let d =
                ((c.y as usize + c.h as usize - half + y) * self.tex_w as usize + c.x as usize) * 4;
            let s = shift + y * cw;
            self.buf[d..d + cw].copy_from_slice(&self.noise[s..s + cw]);
        }
    }

    fn draw(&mut self, t: usize) {
        let c = self.content;
        let (cw, ch) = (c.w as usize, c.h as usize);
        let row_px =
            |y: usize, x: usize| ((c.y as usize + y) * self.tex_w as usize + c.x as usize + x) * 4;
        for y in 0..ch {
            let off = (t * 6 + y) % PERIOD;
            let d = row_px(y, 0);
            self.buf[d..d + cw * 4].copy_from_slice(&self.pattern[off * 4..(off + cw) * 4]);
        }
        let (bw, bh) = ((cw / 8).max(8), (ch / 6).max(8));
        let (bx, by) = ((t * 9) % (cw - bw), (t * 5) % (ch - bh));
        let white = vec![255u8; bw * 4];
        for y in by..by + bh {
            let d = row_px(y, bx);
            self.buf[d..d + bw * 4].copy_from_slice(&white);
        }
    }
}

struct ProbeInfo {
    width: u64,
    height: u64,
    frames: u64,
    color_range: String,
    color_space: String,
    color_primaries: String,
    color_transfer: String,
}

fn ffprobe(path: &Path, codec: VideoCodec) -> Option<ProbeInfo> {
    let probe = tool("ffprobe")?;
    let out = Command::new(probe)
        .args(["-v", "error", "-f", fmt_name(codec), "-count_frames"])
        .args(["-select_streams", "v:0", "-of", "json", "-show_entries"])
        .arg(
            "stream=codec_name,profile,width,height,pix_fmt,color_range,color_space,\
             color_transfer,color_primaries,nb_read_frames",
        )
        .arg(path)
        .output()
        .expect("run ffprobe");
    assert!(
        out.status.success(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("ffprobe json");
    let s = &v["streams"][0];
    println!("ffprobe {}: {s}", path.display());
    let txt = |k: &str| s[k].as_str().unwrap_or("").to_string();
    Some(ProbeInfo {
        width: s["width"].as_u64().unwrap_or(0),
        height: s["height"].as_u64().unwrap_or(0),
        frames: txt("nb_read_frames").parse().unwrap_or(0),
        color_range: txt("color_range"),
        color_space: txt("color_space"),
        color_primaries: txt("color_primaries"),
        color_transfer: txt("color_transfer"),
    })
}

/// Decodes picture `n` of the elementary stream at `path` to full-range BGRA, interpreting the
/// YCbCr explicitly as BT.709 limited range.
fn decode_bgra(path: &Path, codec: VideoCodec, n: usize, w: u32, h: u32) -> Option<Vec<u8>> {
    let ffmpeg = tool("ffmpeg")?;
    let vf = format!(
        "select=eq(n\\,{n}),scale=in_color_matrix=bt709:in_range=tv:out_range=pc:\
         flags=accurate_rnd+full_chroma_int,format=bgra"
    );
    let out = Command::new(ffmpeg)
        .args(["-v", "error", "-f", fmt_name(codec), "-i"])
        .arg(path)
        .args(["-vf", &vf, "-frames:v", "1", "-f", "rawvideo", "-"])
        .output()
        .expect("run ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout.len(), (w * h * 4) as usize, "decoded frame size");
    Some(out.stdout)
}

fn check_metadata(info: &ProbeInfo, w: u32, h: u32, frames: usize) {
    assert_eq!(
        (info.width, info.height),
        (u64::from(w), u64::from(h)),
        "decoded size"
    );
    assert_eq!(info.frames, frames as u64, "decoded frame count");
    assert_eq!(info.color_range, "tv");
    assert_eq!(info.color_space, "bt709");
    assert_eq!(info.color_primaries, "bt709");
    assert_eq!(info.color_transfer, "bt709");
}

/// Encodes `frames` frames of the animated scene; checks keyframes; returns timings/sizes.
#[allow(clippy::too_many_arguments)]
fn run_stream(
    label: &str,
    codec: VideoCodec,
    tex_size: (u32, u32),
    content: Rect,
    enc: (u32, u32),
    frames: usize,
    force_at: Option<usize>,
) {
    let dev = dev();
    let p = default_params(codec, enc.0, enc.1);
    let t = Instant::now();
    let mut e = NvencEncoder::new(p).expect("NvencEncoder::new");
    println!(
        "{label}: new() {:.1} ms, {}x{} -> {}x{} {:?} at {:.1} Mbit/s",
        t.elapsed().as_secs_f64() * 1e3,
        content.w,
        content.h,
        enc.0,
        enc.1,
        codec,
        f64::from(p.bitrate_bps) / 1e6
    );
    assert_eq!(e.params(), p);
    let tex = source_texture(&dev, tex_size.0, tex_size.1);
    let mut scene = Scene::new(tex_size.0, tex_size.1, content);
    let mut stream = Vec::new();
    let (mut times, mut sizes) = (Vec::new(), Vec::new());
    for i in 0..frames {
        scene.draw(i);
        upload(&dev, &tex, &scene.buf, tex_size.0);
        let t = Instant::now();
        let au = e
            .encode(&tex, content, Some(i) == force_at)
            .expect("encode");
        let dt = t.elapsed();
        assert_eq!(
            au.keyframe,
            is_keyframe(codec, &au.data),
            "frame {i}: keyframe flag vs NAL types"
        );
        if i == 0 || Some(i) == force_at {
            assert!(au.keyframe, "frame {i} must be an IDR");
            assert!(
                has_param_sets(codec, &au.data),
                "frame {i}: IDR without parameter sets: {:?}",
                nal_types(codec, &au.data)
            );
        } else {
            assert!(!au.keyframe, "frame {i} must not be a keyframe");
        }
        if i >= WARM_UP {
            times.push(dt);
            sizes.push(au.data.len());
        }
        stream.extend_from_slice(&au.data);
    }
    timing_line(label, &times, &sizes);
    let target = f64::from(p.bitrate_bps) / f64::from(FPS) / 8.0 / 1024.0;
    println!("{label}: CBR target per frame {target:.1} KB");

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join(format!("stream.{}", fmt_name(codec)));
    std::fs::write(&path, &stream).expect("write stream");
    if let Some(info) = ffprobe(&path, codec) {
        check_metadata(&info, enc.0, enc.1, frames);
    }
    // The magenta outside the content box must not leak in: check the picture's border.
    if let Some(px) = decode_bgra(&path, codec, frames - 1, enc.0, enc.1) {
        let (w, h) = (enc.0 as usize, enc.1 as usize);
        for (x, y) in [
            (0, 0),
            (w - 1, 0),
            (0, h - 1),
            (w - 1, h - 1),
            (w / 2, 0),
            (0, h / 2),
        ] {
            let i = (y * w + x) * 4;
            let (b, g, r) = (px[i], px[i + 1], px[i + 2]);
            let magenta = r > 200 && b > 200 && g < 60;
            assert!(
                !magenta,
                "{label}: magenta at border ({x},{y}): {r},{g},{b}"
            );
        }
    }
}

#[test]
#[ignore = "needs an NVIDIA GPU; run explicitly"]
fn nvenc_probe() {
    for codec in [VideoCodec::Hevc, VideoCodec::H264] {
        let t = Instant::now();
        let r = NvencEncoder::probe(codec);
        let first = t.elapsed();
        let t = Instant::now();
        let r2 = NvencEncoder::probe(codec);
        println!(
            "probe({codec:?}): {r:?} in {:.1} ms; cached {r2:?} in {:.3} ms",
            first.as_secs_f64() * 1e3,
            t.elapsed().as_secs_f64() * 1e3
        );
        let lim = r.expect("probe");
        assert_eq!(r2.expect("cached probe"), lim);
        assert!(lim.contains(1920, 1080) && lim.contains(3840, 2160));
    }
}

#[test]
#[ignore = "needs an NVIDIA GPU; run explicitly"]
fn nvenc_stream_hevc_1080p() {
    run_stream(
        "hevc 1080p",
        VideoCodec::Hevc,
        (1920, 1080),
        Rect::new(0, 0, 1920, 1080),
        (1920, 1080),
        300,
        Some(150),
    );
}

#[test]
#[ignore = "needs an NVIDIA GPU; run explicitly"]
fn nvenc_stream_hevc_scaled() {
    // A WGC-like texture larger than the content, content box at an offset.
    let content = Rect::new(13, 21, 3169, 2160);
    let enc = fit_video_size(3169, 2160, 1584, 1080);
    assert_eq!(enc, (1584, 1078));
    run_stream(
        "hevc 3169x2160->1584x1078",
        VideoCodec::Hevc,
        (3200, 2200),
        content,
        enc,
        300,
        Some(200),
    );
}

#[test]
#[ignore = "needs an NVIDIA GPU; run explicitly"]
fn nvenc_stream_h264() {
    run_stream(
        "h264 1080p",
        VideoCodec::H264,
        (1920, 1080),
        Rect::new(0, 0, 1920, 1080),
        (1920, 1080),
        300,
        Some(100),
    );
    run_stream(
        "h264 3169x2160->1584x1078",
        VideoCodec::H264,
        (3200, 2200),
        Rect::new(13, 21, 3169, 2160),
        (1584, 1078),
        120,
        None,
    );
}

/// RGB patches: black, white, 50 % grey, red, green, blue, two mid colours.
const PATCHES: [[u8; 3]; 8] = [
    [0, 0, 0],
    [255, 255, 255],
    [128, 128, 128],
    [255, 0, 0],
    [0, 255, 0],
    [0, 0, 255],
    [200, 120, 40],
    [40, 160, 200],
];

/// 4 x 2 grid of flat patches.
fn patch_frame(w: u32, h: u32) -> Vec<u8> {
    let (w, h) = (w as usize, h as usize);
    let mut buf = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let [r, g, b] = PATCHES[(y * 2 / h) * 4 + x * 4 / w];
            buf[(y * w + x) * 4..][..4].copy_from_slice(&[b, g, r, 255]);
        }
    }
    buf
}

/// Max abs error per channel over a 16x16 block at each patch centre of a decoded picture.
fn patch_errors(px: &[u8], w: u32, h: u32) -> Vec<([u8; 3], [u8; 3], u8)> {
    let (w, h) = (w as usize, h as usize);
    let mut out = Vec::new();
    for (k, want) in PATCHES.iter().enumerate() {
        let (cx, cy) = ((k % 4) * w / 4 + w / 8, (k / 4) * h / 2 + h / 4);
        let (mut worst, mut at) = (0u8, [0u8; 3]);
        for y in cy - 8..cy + 8 {
            for x in cx - 8..cx + 8 {
                let i = (y * w + x) * 4;
                let got = [px[i + 2], px[i + 1], px[i]];
                let e = (0..3).map(|c| got[c].abs_diff(want[c])).max().unwrap_or(0);
                if e >= worst {
                    (worst, at) = (e, got);
                }
            }
        }
        out.push((*want, at, worst));
    }
    out
}

fn colour_case(codec: VideoCodec, src: (u32, u32), enc: (u32, u32)) {
    const FRAMES: usize = 10;
    let dev = dev();
    let mut e = NvencEncoder::new(params(codec, enc.0, enc.1, DEFAULT_MAX_BITRATE_BPS))
        .expect("NvencEncoder::new");
    let tex = source_texture(&dev, src.0, src.1);
    upload(&dev, &tex, &patch_frame(src.0, src.1), src.0);
    let mut stream = Vec::new();
    for _ in 0..FRAMES {
        let au = e
            .encode(&tex, Rect::new(0, 0, src.0, src.1), false)
            .expect("encode");
        stream.extend_from_slice(&au.data);
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join(format!("patches.{}", fmt_name(codec)));
    std::fs::write(&path, &stream).expect("write stream");
    if let Some(info) = ffprobe(&path, codec) {
        check_metadata(&info, enc.0, enc.1, FRAMES);
    }
    let Some(px) = decode_bgra(&path, codec, FRAMES - 1, enc.0, enc.1) else {
        return;
    };
    let errs = patch_errors(&px, enc.0, enc.1);
    let mut worst = 0;
    for (want, got, err) in &errs {
        println!(
            "{codec:?} {}x{}->{}x{}: want {want:?} got {got:?} max err {err}",
            src.0, src.1, enc.0, enc.1
        );
        worst = worst.max(*err);
    }
    assert!(worst <= 3, "{codec:?}: colour error {worst} > 3/255");
}

#[test]
#[ignore = "needs an NVIDIA GPU; run explicitly"]
fn nvenc_colour_patches() {
    colour_case(VideoCodec::Hevc, (1280, 720), (1280, 720));
    colour_case(VideoCodec::Hevc, (1920, 1080), (960, 540));
    colour_case(VideoCodec::H264, (1280, 720), (1280, 720));
}

#[test]
#[ignore = "needs an NVIDIA GPU; run explicitly"]
fn nvenc_reconfigure() {
    let codec = VideoCodec::Hevc;
    let dev = dev();
    let tex = source_texture(&dev, 1280, 720);
    let content = Rect::new(0, 0, 1280, 720);
    let mut scene = Scene::new(1280, 720, content);
    let mut e = NvencEncoder::new(default_params(codec, 1280, 720)).expect("new");
    let mut stream = Vec::new();
    let mut t = 0;
    let steps = [
        default_params(codec, 1280, 720),
        default_params(codec, 960, 540),
        params(codec, 960, 540, 20_000_000),
        default_params(codec, 640, 360),
    ];
    for (k, p) in steps.iter().enumerate() {
        if k > 0 {
            let t0 = Instant::now();
            e.reconfigure(*p).expect("reconfigure");
            println!(
                "reconfigure to {}x{} @ {} bit/s: {:.1} ms",
                p.width,
                p.height,
                p.bitrate_bps,
                t0.elapsed().as_secs_f64() * 1e3
            );
        }
        assert_eq!(e.params(), *p);
        for i in 0..20 {
            scene.draw(t);
            t += 1;
            upload(&dev, &tex, &scene.buf, 1280);
            let au = e.encode(&tex, content, false).expect("encode");
            assert_eq!(au.keyframe, i == 0, "step {k} frame {i}");
            assert_eq!(au.keyframe, is_keyframe(codec, &au.data));
            stream.extend_from_slice(&au.data);
        }
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("reconf.hevc");
    std::fs::write(&path, &stream).expect("write stream");
    if let Some(info) = ffprobe(&path, codec) {
        assert_eq!(info.frames, 80, "all frames across the size changes decode");
    }
}

#[test]
#[ignore = "needs an NVIDIA GPU; run explicitly"]
fn nvenc_no_session_leak() {
    let dev = dev();
    let tex = source_texture(&dev, 640, 360);
    upload(&dev, &tex, &patch_frame(640, 360), 640);
    let content = Rect::new(0, 0, 640, 360);
    // 16 > the GeForce concurrent-session cap (11 on driver 610.88): a leak fails here.
    for i in 0..16 {
        let mut e = NvencEncoder::new(default_params(VideoCodec::Hevc, 640, 360))
            .unwrap_or_else(|err| panic!("session {i}: {err}"));
        e.encode(&tex, content, false).expect("encode");
    }
    let mut e = NvencEncoder::new(default_params(VideoCodec::Hevc, 640, 360))
        .expect("a session after 16 create/drop cycles");
    e.encode(&tex, content, false).expect("encode");

    // Concurrent sessions until the driver refuses: that is `Unavailable`, and dropping them
    // frees every one.
    let mut held = Vec::new();
    for i in 0..40 {
        match NvencEncoder::new(default_params(VideoCodec::Hevc, 640, 360)) {
            Ok(x) => held.push(x),
            Err(err) => {
                println!("session {} refused: {err}", i + 2);
                assert!(matches!(err, VideoError::Unavailable(_)), "{err:?}");
                break;
            }
        }
    }
    println!("{} concurrent sessions (+1 already open)", held.len());
    drop(held);
    let mut again =
        NvencEncoder::new(default_params(VideoCodec::Hevc, 640, 360)).expect("after dropping all");
    again.encode(&tex, content, false).expect("encode");
    drop(again);

    // Bad input is an error, never a panic, and the encoder keeps working afterwards.
    let r = e.encode(&tex, Rect::new(600, 0, 64, 64), false);
    assert!(matches!(r, Err(VideoError::Codec(_))), "box outside: {r:?}");
    let rgba = create_texture(
        &dev.d3d,
        640,
        360,
        DXGI_FORMAT_R8G8B8A8_UNORM,
        D3D11_BIND_SHADER_RESOURCE.0 as u32,
    )
    .expect("rgba texture");
    let r = e.encode(&rgba, content, false);
    assert!(
        matches!(r, Err(VideoError::Codec(_))),
        "wrong format: {r:?}"
    );
    let other = other_device_texture(640, 360);
    let r = e.encode(&other, content, false);
    assert!(
        matches!(r, Err(VideoError::Codec(_))),
        "other device: {r:?}"
    );
    let au = e.encode(&tex, content, false).expect("encode after errors");
    assert!(au.keyframe, "the frame after a failed one is an IDR");
    let bad = VideoParams {
        width: 641,
        ..default_params(VideoCodec::Hevc, 640, 360)
    };
    assert!(NvencEncoder::new(bad).is_err(), "odd width rejected");
}

/// Measurement only (no assertions beyond success): encode time and AU size per preset, size
/// and content (scrolling gradient + box; the same with noise in the lower half).
#[test]
#[ignore = "needs an NVIDIA GPU; run explicitly"]
fn nvenc_preset_timing() {
    let dev = dev();
    let cases = [
        ((1920u32, 1080u32), (1920u32, 1080u32)),
        ((3169, 2160), (1584, 1078)),
        ((3840, 2160), (3840, 2160)),
    ];
    for (src, enc) in cases {
        let tex = source_texture(&dev, src.0, src.1);
        let content = Rect::new(0, 0, src.0, src.1);
        let mut scene = Scene::new(src.0, src.1, content);
        for noisy in [false, true] {
            for codec in [VideoCodec::Hevc, VideoCodec::H264] {
                for preset in 1..=4u8 {
                    let p = default_params(codec, enc.0, enc.1);
                    let mut e = NvencEncoder::with_preset(p, preset).expect("new");
                    let (mut times, mut sizes) = (Vec::new(), Vec::new());
                    for i in 0..150 {
                        scene.draw(i);
                        if noisy {
                            scene.noise(i);
                        }
                        upload(&dev, &tex, &scene.buf, src.0);
                        let t = Instant::now();
                        let au = e.encode(&tex, content, false).expect("encode");
                        if i >= WARM_UP {
                            times.push(t.elapsed());
                            sizes.push(au.data.len());
                        }
                    }
                    timing_line(
                        &format!(
                            "{codec:?} P{preset} {}x{}->{}x{} {} @{:.1} Mbit/s",
                            src.0,
                            src.1,
                            enc.0,
                            enc.1,
                            if noisy { "noise" } else { "gradient" },
                            f64::from(p.bitrate_bps) / 1e6
                        ),
                        &times,
                        &sizes,
                    );
                }
            }
        }
    }
}

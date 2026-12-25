#![cfg(all(target_os = "linux", feature = "ffmpeg"))]
//! FFmpeg decoder tests: streams are produced by the host's `ffmpeg` CLI (NVENC when available,
//! else libx265/libx264) from generated BGRA frames, split into access units and decoded.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::Instant;

use wb_codec::ffmpeg::FfmpegDecoder;
use wb_codec::video::{Nv12Frame, VideoCodec, VideoDecoder, VideoError, is_keyframe, nv12_to_rgb};

const FRAMES: usize = 60;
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

/// Patch rectangle centre: 4 columns x 2 rows in the top 3/4 of the picture.
fn patch_centre(w: usize, h: usize, i: usize) -> (usize, usize) {
    let (col, row) = (i % 4, i / 4);
    let ph = h * 3 / 4 / 2;
    (col * (w / 4) + w / 8, row * ph + ph / 2)
}

fn bgra_frame(w: usize, h: usize, n: usize) -> Vec<u8> {
    let mut buf = vec![255u8; w * h * 4];
    let ph = h * 3 / 4 / 2;
    for (i, &[r, g, b]) in PATCHES.iter().enumerate() {
        let (col, row) = (i % 4, i / 4);
        for y in row * ph..(row + 1) * ph {
            for x in col * (w / 4)..(col + 1) * (w / 4) {
                buf[(y * w + x) * 4..][..4].copy_from_slice(&[b, g, r, 255]);
            }
        }
    }
    // Moving box in the bottom strip so P-frames carry real data.
    let bx = (n * 23) % (w - 80);
    for y in h * 3 / 4 + 4..(h * 3 / 4 + 44).min(h) {
        for x in bx..bx + 80 {
            buf[(y * w + x) * 4..][..4].copy_from_slice(&[30, 220, 240, 255]);
        }
    }
    buf
}

fn ffmpeg_encode(
    codec: VideoCodec,
    w: usize,
    h: usize,
    gop: usize,
    hw: bool,
) -> Result<Vec<u8>, String> {
    let (enc, fmt, fmt_out): (&str, &str, &str) = match (codec, hw) {
        (VideoCodec::Hevc, true) => ("hevc_nvenc", "hevc", "nv12"),
        (VideoCodec::H264, true) => ("h264_nvenc", "h264", "nv12"),
        (VideoCodec::Hevc, false) => ("libx265", "hevc", "yuv420p"),
        (VideoCodec::H264, false) => ("libx264", "h264", "yuv420p"),
    };
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "bgra"])
        .args(["-s", &format!("{w}x{h}"), "-r", "60", "-i", "-"])
        .args([
            "-vf",
            &format!("scale=out_color_matrix=bt709:out_range=tv:flags=accurate_rnd+full_chroma_int,format={fmt_out}"),
            "-c:v",
            enc,
            "-bf",
            "0",
            "-g",
            &gop.to_string(),
            "-b:v",
            "30M",
        ]);
    if hw {
        cmd.args(["-preset", "p1", "-tune", "ull", "-zerolatency", "1"]);
    } else if codec == VideoCodec::Hevc {
        cmd.args([
            "-x265-params",
            "log-level=error:scenecut=0:repeat-headers=1",
        ]);
        cmd.args(["-preset", "ultrafast", "-tune", "zerolatency"]);
    } else {
        cmd.args([
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-sc_threshold",
            "0",
        ]);
    }
    cmd.args([
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-color_range",
        "tv",
        "-f",
        fmt,
        "-",
    ]);
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn ffmpeg: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || {
        for n in 0..FRAMES {
            if stdin.write_all(&bgra_frame(w, h, n)).is_err() {
                break;
            }
        }
    });
    let mut out = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut out).unwrap();
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    let status = child.wait().unwrap();
    writer.join().unwrap();
    if status.success() && !out.is_empty() {
        Ok(out)
    } else {
        Err(format!("{enc}: {status}: {err}"))
    }
}

/// Test stream: NVENC when it works, else the software encoder.
fn make_stream(codec: VideoCodec, w: usize, h: usize, gop: usize) -> (Vec<Vec<u8>>, &'static str) {
    let (data, how) = match ffmpeg_encode(codec, w, h, gop, true) {
        Ok(d) => (d, "nvenc"),
        Err(e) => {
            eprintln!("nvenc unavailable ({e}); using software encoder");
            (
                ffmpeg_encode(codec, w, h, gop, false).expect("software encode"),
                "x26x",
            )
        }
    };
    (split_access_units(codec, &data), how)
}

/// Split an Annex-B stream into access units: a new AU starts at a parameter set / AUD / prefix
/// SEI that follows a slice, or at a slice whose first-slice flag is set.
fn split_access_units(codec: VideoCodec, data: &[u8]) -> Vec<Vec<u8>> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut aus: Vec<Vec<u8>> = Vec::new();
    let mut has_slice = false;
    let mut au_start = 0;
    for (k, &s) in starts.iter().enumerate() {
        // Include a preceding zero byte (4-byte start code) in the NAL's own span.
        let nal_begin = if s > 0 && data[s - 1] == 0 { s - 1 } else { s };
        let b = data[s + 3];
        let (is_slice, first_slice, starts_au) = match codec {
            VideoCodec::Hevc => {
                let t = (b >> 1) & 0x3f;
                let slice = t < 32;
                let first = slice && data.get(s + 5).is_some_and(|x| x & 0x80 != 0);
                (slice, first, matches!(t, 32..=35 | 39))
            }
            VideoCodec::H264 => {
                let t = b & 0x1f;
                let slice = (1..=5).contains(&t);
                let first = slice && data.get(s + 4).is_some_and(|x| x & 0x80 != 0);
                (slice, first, matches!(t, 6..=9))
            }
        };
        if has_slice && (starts_au || first_slice) {
            aus.push(data[au_start..nal_begin].to_vec());
            au_start = nal_begin;
            has_slice = false;
        }
        if k == 0 {
            au_start = nal_begin;
        }
        has_slice |= is_slice;
    }
    aus.push(data[au_start..].to_vec());
    aus
}

fn centre_rgb(f: &Nv12Frame, x: usize, y: usize) -> [u8; 3] {
    let yy = f.y[y * f.y_stride + x];
    let uvi = (y / 2) * f.uv_stride + (x / 2) * 2;
    nv12_to_rgb(yy, f.uv[uvi], f.uv[uvi + 1], f.full_range)
}

fn check_colours(f: &Nv12Frame) -> i32 {
    let mut worst = 0;
    for (i, want) in PATCHES.iter().enumerate() {
        let (cx, cy) = patch_centre(f.width as usize, f.height as usize, i);
        let got = centre_rgb(f, cx, cy);
        let err = got
            .iter()
            .zip(want)
            .map(|(&a, &b)| (i32::from(a) - i32::from(b)).abs())
            .max()
            .unwrap();
        eprintln!("    patch {i} want {want:?} got {got:?} err {err}");
        worst = worst.max(err);
        assert!(err <= 3, "patch {i}: want {want:?} got {got:?}");
    }
    worst
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    sorted[(((sorted.len() - 1) as f64) * p).round() as usize]
}

fn run_case(codec: VideoCodec, w: usize, h: usize) {
    let (aus, how) = make_stream(codec, w, h, 9999);
    assert_eq!(aus.len(), FRAMES, "{codec:?} {w}x{h}: access unit count");
    assert!(is_keyframe(codec, &aus[0]), "first AU must be a keyframe");
    for software in [false, true] {
        let mut dec = if software {
            FfmpegDecoder::new_software(codec).unwrap()
        } else {
            FfmpegDecoder::new(codec).unwrap()
        };
        if !software && dec.backend() != "nvdec" {
            eprintln!("WARNING: nvdec not available, backend {}", dec.backend());
        }
        let mut times = Vec::new();
        let mut last = None;
        for (n, au) in aus.iter().enumerate() {
            let t = Instant::now();
            let f = dec
                .decode(au)
                .unwrap_or_else(|e| panic!("AU {n}: {e}"))
                .unwrap_or_else(|| panic!("AU {n}: no picture returned (delay)"));
            times.push(t.elapsed().as_secs_f64() * 1000.0);
            assert_eq!((f.width as usize, f.height as usize), (w, h));
            assert!(!f.full_range, "limited range expected");
            last = Some(f);
            if n == 0 {
                eprintln!("  first picture colours:");
                check_colours(last.as_ref().unwrap());
            }
        }
        eprintln!("  last picture colours:");
        let worst = check_colours(last.as_ref().unwrap());
        let mut sorted = times.clone();
        sorted.sort_by(f64::total_cmp);
        eprintln!(
            "RESULT {codec:?} {w}x{h} stream={how} backend={} {} AUs in={} out={} decode ms p50={:.2} p95={:.2} max={:.2} (first {:.2}) worst colour err={worst}",
            dec.backend(),
            if software { "(forced)" } else { "" },
            aus.len(),
            times.len(),
            pct(&sorted, 0.5),
            pct(&sorted, 0.95),
            sorted[sorted.len() - 1],
            times[0],
        );
    }
}

#[test]
fn hevc_1920x1080() {
    run_case(VideoCodec::Hevc, 1920, 1080);
}

#[test]
fn hevc_1584x1078() {
    run_case(VideoCodec::Hevc, 1584, 1078);
}

#[test]
fn h264_1920x1080() {
    run_case(VideoCodec::H264, 1920, 1080);
}

#[test]
fn h264_1584x1078() {
    run_case(VideoCodec::H264, 1584, 1078);
}

#[test]
fn probe_reports_backend() {
    for codec in [VideoCodec::Hevc, VideoCodec::H264] {
        let b = FfmpegDecoder::probe(codec).unwrap();
        eprintln!("probe {codec:?}: {b}");
        assert!(matches!(b, "nvdec" | "vaapi" | "drm" | "v4l2" | "software"));
    }
}

#[test]
fn garbage_does_not_panic_and_recovers_at_next_keyframe() {
    let (w, h) = (640, 360);
    for codec in [VideoCodec::Hevc, VideoCodec::H264] {
        let (aus, _) = make_stream(codec, w, h, 20);
        let next_key = (1..aus.len())
            .find(|&i| is_keyframe(codec, &aus[i]))
            .expect("second keyframe");
        for software in [false, true] {
            let mut dec = if software {
                FfmpegDecoder::new_software(codec).unwrap()
            } else {
                FfmpegDecoder::new(codec).unwrap()
            };
            for au in &aus[..next_key.min(8)] {
                dec.decode(au).unwrap().expect("picture");
            }
            let mut junk = vec![0u8; 5000];
            let mut x = 0x1234_5678u32;
            for b in &mut junk {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *b = (x >> 24) as u8;
            }
            let mut with_sc = vec![0, 0, 0, 1];
            with_sc.extend_from_slice(&junk);
            let zeros = vec![0u8; 4096];
            let half = aus[next_key - 1].len() / 2;
            let cases: Vec<&[u8]> = vec![
                &[],
                &[0],
                &[0, 0, 0, 1],
                &junk,
                &with_sc,
                &aus[next_key - 1][..half],
                &aus[next_key - 1][..3],
                &zeros,
            ];
            for (i, c) in cases.iter().enumerate() {
                match dec.decode(c) {
                    Ok(_) | Err(VideoError::Codec(_)) => {}
                    Err(e) => panic!("case {i}: unexpected {e}"),
                }
            }
            for (n, au) in aus[next_key..].iter().enumerate() {
                let f = dec
                    .decode(au)
                    .unwrap_or_else(|e| panic!("{codec:?} sw={software} after-key AU {n}: {e}"))
                    .unwrap_or_else(|| panic!("{codec:?} sw={software} after-key AU {n}: none"));
                assert_eq!((f.width as usize, f.height as usize), (w, h));
                if n == aus.len() - next_key - 1 {
                    check_colours(&f);
                }
            }
            eprintln!(
                "garbage ok {codec:?} backend {} recovered at AU {next_key}",
                dec.backend()
            );
        }
    }
}

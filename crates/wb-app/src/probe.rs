//! Latency probe: find and decode the fixture's barcode (`wb-testpattern --barcode`) in the mirror.

use crate::common::now_us;
use wb_proto::{BPP, FrameRef};
use wb_testkit::barcode;

const BLOCK: u32 = barcode::DEFAULT_BLOCK_PX;
/// The grid's top-left is searched in this top-left square of the capture.
const SCAN: u32 = 128;
/// A decoded render timestamp must be this close to now on the origin's clock (our clock plus
/// the heartbeat clock offset; PC-Tim and linux-ai were measured 35 s apart in M4).
const PLAUSIBLE_US: u64 = 10_000_000;

/// Remembers where the barcode was found; rescans when it stops decoding.
#[derive(Debug, Default)]
pub struct BarcodeProbe {
    pos: Option<(u32, u32)>,
}

fn px(f: &FrameRef, x: u32, y: u32) -> u32 {
    let i = (y as usize * f.width as usize + x as usize) * BPP;
    u32::from_le_bytes([f.data[i], f.data[i + 1], f.data[i + 2], f.data[i + 3]])
}

fn white(p: u32) -> bool {
    let (r, g, b) = ((p >> 16) & 0xFF, (p >> 8) & 0xFF, p & 0xFF);
    (r * 299 + g * 587 + b * 114) / 1000 >= 128
}

/// Cheap pre-check: the 4 sync blocks of both rows at block centres.
fn sync_ok(f: &FrameRef, x: u32, y: u32) -> bool {
    let h = BLOCK / 2;
    (0..barcode::ROWS).all(|row| {
        (0..4u32).all(|i| white(px(f, x + i * BLOCK + h, y + row * BLOCK + h)) == (i % 2 == 0))
    })
}

/// Full decode with `wb_testkit::barcode::decode` on a copy of the grid region.
fn decode_at(f: &FrameRef, x: u32, y: u32, offset_us: i64) -> Option<[u64; 2]> {
    let (gw, gh) = barcode::grid_size(BLOCK);
    if x + gw > f.width || y + gh > f.height || !sync_ok(f, x, y) {
        return None;
    }
    let mut region = Vec::with_capacity((gw * gh) as usize);
    for row in y..y + gh {
        region.extend(
            f.row_slice(x, row, gw)
                .as_chunks::<BPP>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes(*c)),
        );
    }
    let words = barcode::decode(&region, gw as usize, 0, 0, BLOCK)?;
    // Only the sync blocks are self-checking: reject garbage from look-alike content (e.g. the
    // static pattern's text) by requiring a render timestamp within 10 s of our wall clock.
    let origin_now = (now_us() as i64).saturating_add(offset_us).max(0) as u64;
    (words[1].abs_diff(origin_now) < PLAUSIBLE_US).then_some(words)
}

/// Luma threshold for "white" on a decoded picture (limited range: black 16, white 235).
const LUMA_WHITE: u8 = 126;

/// The top-left `w` x `h` source pixels (the probe's search area) of a decoded video picture,
/// resampled (nearest, pixel centres) from its luma plane to the capture's resolution and
/// thresholded to black/white BGRA, so [`BarcodeProbe::read`] can decode it. The picture covers
/// the whole `src_w` x `src_h` capture, scaled.
fn luma_region(
    pic: &wb_codec::video::Nv12Frame,
    src_w: u32,
    src_h: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    if pic.width == 0 || pic.height == 0 || src_w == 0 || src_h == 0 {
        return None;
    }
    let (gw, gh) = barcode::grid_size(BLOCK);
    let (w, h) = ((SCAN + gw + 2).min(src_w), (SCAN + gh + 2).min(src_h));
    let mut out = Vec::with_capacity(w as usize * h as usize * BPP);
    for y in 0..h {
        let vy = ((2 * u64::from(y) + 1) * u64::from(pic.height) / (2 * u64::from(src_h)))
            .min(u64::from(pic.height - 1)) as usize;
        let row = pic.y.get(vy * pic.y_stride..)?;
        for x in 0..w {
            let vx = ((2 * u64::from(x) + 1) * u64::from(pic.width) / (2 * u64::from(src_w)))
                .min(u64::from(pic.width - 1)) as usize;
            let v = if *row.get(vx)? >= LUMA_WHITE {
                0xFF
            } else {
                0x00
            };
            out.extend_from_slice(&[v, v, v, 0xFF]);
        }
    }
    Some((w, h, out))
}

impl BarcodeProbe {
    /// [`read`](Self::read) on a decoded video picture (M7): the barcode is decoded from the
    /// luma plane, thresholded, at the capture's resolution `src` (`(w, h)` of the mirror).
    pub fn read_luma(
        &mut self,
        pic: &wb_codec::video::Nv12Frame,
        src: (u32, u32),
        offset_us: i64,
    ) -> Option<[u64; 2]> {
        let (w, h, px) = luma_region(pic, src.0, src.1)?;
        let f = FrameRef::new(w, h, &px)?;
        self.read(&f, offset_us)
    }

    /// `[frame_counter, render_wall_us]`, or `None` if no barcode is visible. `offset_us` is the
    /// origin's clock minus ours (`ClockOffset::offset_us`; 0 on one machine).
    pub fn read(&mut self, f: &FrameRef, offset_us: i64) -> Option<[u64; 2]> {
        if f.data.len() != f.width as usize * f.height as usize * BPP {
            return None;
        }
        if let Some((x, y)) = self.pos
            && let Some(w) = decode_at(f, x, y, offset_us)
        {
            return Some(w);
        }
        let (gw, gh) = barcode::grid_size(BLOCK);
        for y in 0..SCAN.min(f.height.saturating_sub(gh)) {
            for x in 0..SCAN.min(f.width.saturating_sub(gw)) {
                if let Some(w) = decode_at(f, x, y, offset_us) {
                    // Sample block centres: the first hit samples block edges, so step in by 1..2 px
                    // when that still decodes (pixels are lossless, but keep a margin).
                    let (cx, cy) = if decode_at(f, x + 1, y + 1, offset_us).is_some() {
                        (x + 1, y + 1)
                    } else {
                        (x, y)
                    };
                    tracing::info!(x = cx, y = cy, "barcode found");
                    self.pos = Some((cx, cy));
                    return Some(w);
                }
            }
        }
        self.pos = None;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wb_testkit::canvas::Canvas;

    #[test]
    fn finds_barcode_at_capture_offset() {
        // Fixture draws the grid at client (4,4); the capture adds the client offset (1,31).
        let (w, h) = (300u32, 120u32);
        let mut c = Canvas::new(w, h);
        c.clear(0xFF80_4020);
        let ts = now_us();
        barcode::encode(&mut c, 5, 35, BLOCK, [1234, ts]);
        let bytes: Vec<u8> = c.pixels.iter().flat_map(|p| p.to_le_bytes()).collect();
        let f = FrameRef::new(w, h, &bytes).unwrap();
        let mut p = BarcodeProbe::default();
        assert_eq!(p.read(&f, 0), Some([1234, ts]));
        assert!(p.pos.is_some());
        assert_eq!(p.read(&f, 0), Some([1234, ts]));
        // Cross-machine: the origin's clock is 35 s behind ours -> needs the offset.
        let mut c3 = Canvas::new(w, h);
        barcode::encode(&mut c3, 5, 35, BLOCK, [7, ts - 35_000_000]);
        let b3: Vec<u8> = c3.pixels.iter().flat_map(|p| p.to_le_bytes()).collect();
        let f3 = FrameRef::new(w, h, &b3).unwrap();
        assert_eq!(BarcodeProbe::default().read(&f3, 0), None);
        assert_eq!(
            BarcodeProbe::default().read(&f3, -35_000_000),
            Some([7, ts - 35_000_000])
        );
        // A look-alike with an implausible timestamp is rejected.
        let mut c2 = Canvas::new(w, h);
        barcode::encode(&mut c2, 5, 35, BLOCK, [1234, 1_700_000_000_000_000]);
        let b2: Vec<u8> = c2.pixels.iter().flat_map(|p| p.to_le_bytes()).collect();
        assert_eq!(
            BarcodeProbe::default().read(&FrameRef::new(w, h, &b2).unwrap(), 0),
            None
        );
        let blank = vec![0u8; bytes.len()];
        assert_eq!(p.read(&FrameRef::new(w, h, &blank).unwrap(), 0), None);
    }

    /// M7: the probe reads the barcode from a decoded video picture (luma, limited range),
    /// also when the picture is scaled down to the PiP size.
    #[test]
    fn finds_barcode_in_a_scaled_video_picture() {
        let (w, h) = (400u32, 200u32);
        let mut c = Canvas::new(w, h);
        c.clear(0xFF80_4020);
        let ts = now_us();
        barcode::encode(&mut c, 5, 35, BLOCK, [99, ts]);
        for (vw, vh) in [(400u32, 200u32), (300, 150), (240, 120)] {
            // Nearest-neighbour downscale + BT.709 limited-range luma, like the encoder's output.
            let mut y = vec![0u8; (vw * vh) as usize];
            for vy in 0..vh {
                for vx in 0..vw {
                    let (sx, sy) = (vx * w / vw, vy * h / vh);
                    let p = c.pixels[(sy * w + sx) as usize];
                    let (r, g, b) = ((p >> 16) & 0xFF, (p >> 8) & 0xFF, p & 0xFF);
                    let l = (2126 * r + 7152 * g + 722 * b) / 10_000;
                    y[(vy * vw + vx) as usize] = (16 + l * 219 / 255) as u8;
                }
            }
            let pic = wb_codec::video::Nv12Frame {
                width: vw,
                height: vh,
                y,
                y_stride: vw as usize,
                uv: vec![128; (vw * vh / 2) as usize],
                uv_stride: vw as usize,
                full_range: false,
                chroma_444: false,
            };
            let mut p = BarcodeProbe::default();
            assert_eq!(p.read_luma(&pic, (w, h), 0), Some([99, ts]), "{vw}x{vh}");
        }
    }
}

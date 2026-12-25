//! Pure dirty-region -> readback planning (no OS calls).

use wb_proto::frame::{Rect, TILE, tile_grid, tile_rect};

/// Fraction of the frame (by tile-covered pixels) at or above which a full readback is used.
pub const FULL_READBACK_FRACTION: f64 = 0.5;

/// How to read a frame back from the GPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Read the whole frame (no usable hint, or the hint covers >= 50 %).
    Full,
    /// Read only these tile-aligned rectangles (horizontal runs of dirty tiles, one per run);
    /// `hint` is the clipped dirty rectangles as reported by the OS.
    Tiles { runs: Vec<Rect>, hint: Vec<Rect> },
}

/// Clips `r` (signed OS rectangle `x, y, w, h`) to a `w` x `h` frame; `None` if nothing remains.
pub fn clip_rect(frame_w: u32, frame_h: u32, x: i32, y: i32, w: i32, h: i32) -> Option<Rect> {
    let x0 = i64::from(x).max(0);
    let y0 = i64::from(y).max(0);
    let x1 = (i64::from(x) + i64::from(w)).min(i64::from(frame_w));
    let y1 = (i64::from(y) + i64::from(h)).min(i64::from(frame_h));
    (x1 > x0 && y1 > y0)
        .then(|| Rect::new(x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32))
}

/// Row-major mask (`tx + ty * tiles_x`) of tiles intersecting any of `rects`.
pub fn tile_mask(frame_w: u32, frame_h: u32, rects: &[Rect]) -> Vec<bool> {
    let (tw, th) = tile_grid(frame_w, frame_h);
    let mut mask = vec![false; (tw * th) as usize];
    for r in rects.iter().filter(|r| !r.is_empty()) {
        let tx1 = ((r.x + r.w - 1) / TILE).min(tw - 1);
        let ty1 = ((r.y + r.h - 1) / TILE).min(th - 1);
        for ty in (r.y / TILE)..=ty1 {
            for tx in (r.x / TILE)..=tx1 {
                mask[(tx + ty * tw) as usize] = true;
            }
        }
    }
    mask
}

/// Pixel-rectangles of horizontal runs of set tiles in `mask`.
pub fn mask_runs(frame_w: u32, frame_h: u32, mask: &[bool]) -> Vec<Rect> {
    let (tw, th) = tile_grid(frame_w, frame_h);
    let mut out = Vec::new();
    for ty in 0..th {
        let mut tx = 0;
        while tx < tw {
            if !mask[(tx + ty * tw) as usize] {
                tx += 1;
                continue;
            }
            let start = tx;
            while tx < tw && mask[(tx + ty * tw) as usize] {
                tx += 1;
            }
            let a = tile_rect(frame_w, frame_h, start, ty);
            let b = tile_rect(frame_w, frame_h, tx - 1, ty);
            out.push(Rect::new(a.x, a.y, b.x + b.w - a.x, a.h));
        }
    }
    out
}

/// Chooses the readback strategy from the (already clipped) dirty rectangles.
/// `None` or an empty list means "unknown" -> full frame.
pub fn plan(frame_w: u32, frame_h: u32, dirty: Option<&[Rect]>) -> Plan {
    let Some(rects) = dirty.filter(|r| !r.is_empty()) else {
        return Plan::Full;
    };
    let mask = tile_mask(frame_w, frame_h, rects);
    let (tw, _) = tile_grid(frame_w, frame_h);
    let covered: u64 = mask
        .iter()
        .enumerate()
        .filter(|(_, set)| **set)
        .map(|(i, _)| {
            let t = tile_rect(frame_w, frame_h, i as u32 % tw, i as u32 / tw);
            u64::from(t.w) * u64::from(t.h)
        })
        .sum();
    let total = u64::from(frame_w) * u64::from(frame_h);
    if total == 0 || covered as f64 >= FULL_READBACK_FRACTION * total as f64 {
        return Plan::Full;
    }
    Plan::Tiles {
        runs: mask_runs(frame_w, frame_h, &mask),
        hint: rects.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip() {
        assert_eq!(
            clip_rect(100, 50, -5, -5, 10, 10),
            Some(Rect::new(0, 0, 5, 5))
        );
        assert_eq!(
            clip_rect(100, 50, 90, 40, 50, 50),
            Some(Rect::new(90, 40, 10, 10))
        );
        assert_eq!(clip_rect(100, 50, 100, 0, 5, 5), None);
        assert_eq!(clip_rect(100, 50, 0, 0, 0, 5), None);
        assert_eq!(clip_rect(100, 50, -10, 0, 10, 5), None);
    }

    #[test]
    fn mask_and_runs() {
        // 200x130 -> 4x3 tiles. A rect spanning tiles (1..=2, 0) and (1..=2, 1).
        let m = tile_mask(200, 130, &[Rect::new(70, 60, 60, 10)]);
        assert_eq!(m.iter().filter(|b| **b).count(), 4);
        let runs = mask_runs(200, 130, &m);
        assert_eq!(
            runs,
            vec![Rect::new(64, 0, 128, 64), Rect::new(64, 64, 128, 64)]
        );
        // Rect exactly on a tile boundary does not bleed into the next tile.
        let m = tile_mask(200, 130, &[Rect::new(0, 0, 64, 64)]);
        assert_eq!(m.iter().filter(|b| **b).count(), 1);
    }

    #[test]
    fn edge_tiles_are_clipped_in_runs() {
        let m = tile_mask(200, 130, &[Rect::new(190, 125, 10, 5)]);
        // Touches tile columns 2..=3 (the last one 8 px wide) and tile rows 1..=2 (the last 2 px high).
        assert_eq!(
            mask_runs(200, 130, &m),
            vec![Rect::new(128, 64, 72, 64), Rect::new(128, 128, 72, 2)]
        );
    }

    #[test]
    fn full_when_unknown_or_large() {
        assert_eq!(plan(256, 256, None), Plan::Full);
        assert_eq!(plan(256, 256, Some(&[])), Plan::Full);
        // 2 of 4 tiles = exactly 50 % -> full.
        assert_eq!(
            plan(128, 128, Some(&[Rect::new(0, 0, 128, 10)])),
            Plan::Full
        );
        // 1 of 4 tiles -> partial.
        match plan(128, 128, Some(&[Rect::new(5, 5, 10, 10)])) {
            Plan::Tiles { runs, hint } => {
                assert_eq!(runs, vec![Rect::new(0, 0, 64, 64)]);
                assert_eq!(hint, vec![Rect::new(5, 5, 10, 10)]);
            }
            Plan::Full => panic!("expected partial"),
        }
    }

    #[test]
    fn partial_edge_tiles_count_by_pixels() {
        // 130x64: tiles 64, 64, 2 wide. Dirty = the thin last tile (2/130 of the frame) -> partial.
        assert!(matches!(
            plan(130, 64, Some(&[Rect::new(129, 0, 1, 1)])),
            Plan::Tiles { .. }
        ));
        // Two big tiles = 128/130 -> full.
        assert_eq!(plan(130, 64, Some(&[Rect::new(0, 0, 100, 1)])), Plan::Full);
    }
}

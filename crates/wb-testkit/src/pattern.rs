//! Deterministic pattern renderers.

use crate::canvas::{BLACK, Canvas, Rect, WHITE, rgb, text_width};

/// Caret width in pixels.
pub const CARET_W: u32 = 2;
/// Caret height in pixels.
pub const CARET_H: u32 = 20;
/// Caret position (top-left).
pub const CARET_X: i32 = 640;
/// Caret position (top-left).
pub const CARET_Y: i32 = 320;
/// Solid background of the panel behind the caret (also the caret-off colour).
pub const CARET_BG: u32 = rgb(0x20, 0x20, 0x20);
/// Caret-on colour.
pub const CARET_FG: u32 = WHITE;

/// The caret rectangle.
pub const fn caret_rect() -> Rect {
    Rect {
        x: CARET_X,
        y: CARET_Y,
        w: CARET_W,
        h: CARET_H,
    }
}

/// Tiny xorshift64* PRNG (no external crates).
#[derive(Debug, Clone)]
pub struct XorShift64(u64);

impl XorShift64 {
    /// Seed deterministically; any seed (including 0) is valid.
    pub fn new(seed: u64) -> Self {
        // splitmix64 step so that adjacent seeds give unrelated streams; never zero.
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        Self(if z == 0 { 0x2545_F491_4F6C_DD1D } else { z })
    }

    /// Next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

/// Fixed gradient + labelled blocks. Identical on every call for a given canvas size.
pub fn draw_static(c: &mut Canvas) {
    let (w, h) = (c.width.max(1), c.height.max(1));
    for y in 0..c.height {
        for x in 0..c.width {
            let r = (x * 255 / w) as u8;
            let g = (y * 255 / h) as u8;
            let b = 128u8;
            c.pixels[(y * c.width + x) as usize] = rgb(r, g, b);
        }
    }
    let blocks: [(&str, u32); 4] = [
        ("RED", rgb(220, 30, 30)),
        ("GREEN", rgb(30, 180, 60)),
        ("BLUE", rgb(40, 70, 230)),
        ("YELLOW", rgb(240, 220, 40)),
    ];
    for (i, (label, color)) in blocks.iter().enumerate() {
        let x = 40 + i as i32 * 140;
        let y = 120;
        c.fill_rect(x, y, 120, 120, *color);
        c.draw_text(x + 8, y + 50, label, 2, BLACK);
    }
    c.draw_text(40, 40, "WB TESTPATTERN STATIC", 3, WHITE);
    // Solid panel the caret lives on.
    c.fill_rect(CARET_X - 20, CARET_Y - 10, 42, 40, CARET_BG);
}

/// Flat colour patches (`--patches`, M7 colour check): 100x100 squares in one column at
/// x = 400, y = 60 + 120 * i, in this order. The harness samples their centres.
pub const PATCH_SIZE: u32 = 100;
pub const PATCH_X: i32 = 400;
pub const PATCH_Y0: i32 = 60;
pub const PATCH_PITCH: i32 = 120;
pub const PATCH_COLORS: [(u8, u8, u8); 8] = [
    (0, 0, 0),
    (255, 255, 255),
    (128, 128, 128),
    (255, 0, 0),
    (0, 255, 0),
    (0, 0, 255),
    (200, 120, 40),
    (40, 160, 200),
];

/// Overlay the flat patches on top of whatever was drawn.
pub fn draw_patches(c: &mut Canvas) {
    for (i, (r, g, b)) in PATCH_COLORS.iter().enumerate() {
        c.fill_rect(
            PATCH_X,
            PATCH_Y0 + PATCH_PITCH * i as i32,
            PATCH_SIZE,
            PATCH_SIZE,
            rgb(*r, *g, *b),
        );
    }
}

/// Moving gradient with a large frame counter.
pub fn draw_animate(c: &mut Canvas, frame: u64) {
    let shift = (frame % 256) as u32 * 4;
    for y in 0..c.height {
        for x in 0..c.width {
            let v = (x + shift) % 512;
            let v = if v > 255 { 511 - v } else { v } as u8;
            let g = (y * 255 / c.height.max(1)) as u8;
            c.pixels[(y * c.width + x) as usize] = rgb(v, g, 255 - v);
        }
    }
    let label = format!("{frame:08}");
    let scale = 12;
    let tw = text_width(label.len() as u32, scale) as i32;
    let x = (c.width as i32 - tw) / 2;
    let y = (c.height as i32 - (7 * scale) as i32) / 2;
    c.fill_rect(x - 16, y - 16, tw as u32 + 32, 7 * scale + 32, BLACK);
    c.draw_text(x, y, &label, scale, WHITE);
}

/// Full-canvas noise seeded by the frame number.
pub fn draw_video(c: &mut Canvas, frame: u64) {
    let mut rng = XorShift64::new(frame);
    for p in &mut c.pixels {
        *p = 0xFF00_0000 | (rng.next_u64() as u32 & 0x00FF_FFFF);
    }
}

/// Draw the caret on or off. Only the caret rectangle changes.
pub fn draw_caret(c: &mut Canvas, on: bool) {
    c.fill(caret_rect(), if on { CARET_FG } else { CARET_BG });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_is_deterministic() {
        let mut a = Canvas::new(1280, 720);
        let mut b = Canvas::new(1280, 720);
        draw_static(&mut a);
        draw_static(&mut b);
        assert_eq!(a, b);
    }

    #[test]
    fn animate_changes_with_frame_and_repeats() {
        let mut a = Canvas::new(320, 240);
        let mut b = Canvas::new(320, 240);
        draw_animate(&mut a, 1);
        draw_animate(&mut b, 2);
        assert_ne!(a, b);
        draw_animate(&mut b, 1);
        assert_eq!(a, b);
    }

    #[test]
    fn video_is_seeded_by_frame() {
        let mut a = Canvas::new(64, 64);
        let mut b = Canvas::new(64, 64);
        draw_video(&mut a, 7);
        draw_video(&mut b, 7);
        assert_eq!(a, b);
        draw_video(&mut b, 8);
        assert_ne!(a, b);
        assert!(a.pixels.iter().all(|p| p >> 24 == 0xFF));
    }

    #[test]
    fn caret_only_touches_its_rect() {
        let mut c = Canvas::new(1280, 720);
        draw_static(&mut c);
        let before = c.clone();
        draw_caret(&mut c, true);
        let r = caret_rect();
        for y in 0..c.height as i32 {
            for x in 0..c.width as i32 {
                let inside = x >= r.x && x < r.x + r.w as i32 && y >= r.y && y < r.y + r.h as i32;
                if inside {
                    assert_eq!(c.get(x, y), Some(CARET_FG));
                } else {
                    assert_eq!(c.get(x, y), before.get(x, y));
                }
            }
        }
        draw_caret(&mut c, false);
        assert_eq!(c, before);
    }
}

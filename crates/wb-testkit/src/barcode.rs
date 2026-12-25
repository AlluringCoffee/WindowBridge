//! Frame-counter + timestamp barcode drawn as black/white blocks.
//!
//! Layout: 2 rows. Each row is 4 sync blocks (white, black, white, black) followed by 64 data
//! blocks, MSB first, white = 1, black = 0. Row 0 carries `words[0]` (frame counter), row 1
//! carries `words[1]` (wall-clock microseconds since the UNIX epoch at render time). The
//! block grid is surrounded by a 4 px black quiet border when encoded.

use crate::canvas::{BLACK, Canvas, WHITE};

/// Default block edge in pixels.
pub const DEFAULT_BLOCK_PX: u32 = 4;
/// Quiet border (black) around the block grid, in pixels.
pub const QUIET_PX: u32 = 4;
/// Blocks per row: 4 sync + 64 data.
pub const BLOCKS_PER_ROW: u32 = 68;
/// Number of rows.
pub const ROWS: u32 = 2;
const SYNC: [bool; 4] = [true, false, true, false];

/// Size in pixels of the block grid (excluding the quiet border).
pub const fn grid_size(block_px: u32) -> (u32, u32) {
    (BLOCKS_PER_ROW * block_px, ROWS * block_px)
}

/// Draw the barcode with its block grid's top-left at (x, y), plus a black quiet border.
pub fn encode(canvas: &mut Canvas, x: i32, y: i32, block_px: u32, words: [u64; 2]) {
    let (gw, gh) = grid_size(block_px);
    let q = QUIET_PX as i32;
    canvas.fill_rect(x - q, y - q, gw + 2 * QUIET_PX, gh + 2 * QUIET_PX, BLACK);
    for (row, word) in words.iter().enumerate() {
        let by = y + (row as u32 * block_px) as i32;
        for i in 0..BLOCKS_PER_ROW {
            let bit = if i < 4 {
                SYNC[i as usize]
            } else {
                (word >> (63 - (i - 4))) & 1 == 1
            };
            if bit {
                canvas.fill_rect(x + (i * block_px) as i32, by, block_px, block_px, WHITE);
            }
        }
    }
}

fn is_white(p: u32) -> bool {
    let r = (p >> 16) & 0xFF;
    let g = (p >> 8) & 0xFF;
    let b = p & 0xFF;
    (r * 299 + g * 587 + b * 114) / 1000 >= 128
}

/// Decode a barcode whose block grid's top-left is at (x, y) in a buffer with the given stride
/// (in pixels). Samples the centre of every block. Returns `None` if any sync block is wrong or
/// the buffer is too small.
pub fn decode(
    pixels: &[u32],
    stride_px: usize,
    x: usize,
    y: usize,
    block_px: u32,
) -> Option<[u64; 2]> {
    let b = block_px as usize;
    let mut words = [0u64; 2];
    for (row, word) in words.iter_mut().enumerate() {
        let cy = y + row * b + b / 2;
        #[allow(clippy::needless_range_loop)]
        for i in 0..BLOCKS_PER_ROW as usize {
            let cx = x + i * b + b / 2;
            let white = is_white(*pixels.get(cy * stride_px + cx)?);
            if i < 4 {
                if white != SYNC[i] {
                    return None;
                }
            } else {
                *word = (*word << 1) | u64::from(white);
            }
        }
    }
    Some(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn canvas_with_noise_bg() -> Canvas {
        let mut c = Canvas::new(400, 100);
        c.clear(0xFF80_8080);
        c
    }

    #[test]
    fn round_trip_random() {
        let mut rng = Rng(0x1234_5678_9ABC_DEF1);
        for _ in 0..50 {
            let words = [rng.next(), rng.next()];
            let mut c = canvas_with_noise_bg();
            encode(&mut c, 4, 4, DEFAULT_BLOCK_PX, words);
            assert_eq!(decode(&c.pixels, 400, 4, 4, DEFAULT_BLOCK_PX), Some(words));
        }
    }

    #[test]
    fn round_trip_extremes_and_block_sizes() {
        for block in [2, 3, 4, 6] {
            for words in [[0, 0], [u64::MAX, u64::MAX], [1, 1 << 63]] {
                let mut c = Canvas::new(500, 60);
                encode(&mut c, 10, 10, block, words);
                assert_eq!(decode(&c.pixels, 500, 10, 10, block), Some(words));
            }
        }
    }

    #[test]
    fn round_trip_offset_positions() {
        let words = [0xDEAD_BEEF_0102_0304, 1_700_000_000_123_456];
        for (x, y) in [(0usize, 0usize), (17, 3), (100, 40), (120, 7)] {
            let mut c = canvas_with_noise_bg();
            encode(&mut c, x as i32, y as i32, 4, words);
            assert_eq!(decode(&c.pixels, 400, x, y, 4), Some(words), "at {x},{y}");
        }
    }

    #[test]
    fn corrupted_sync_returns_none() {
        let words = [42, 43];
        let mut c = canvas_with_noise_bg();
        encode(&mut c, 4, 4, 4, words);
        // Flip the first sync block of row 0 to black.
        c.fill_rect(4, 4, 4, 4, BLACK);
        assert_eq!(decode(&c.pixels, 400, 4, 4, 4), None);
        // Corrupt a sync block of row 1 instead.
        let mut c = canvas_with_noise_bg();
        encode(&mut c, 4, 4, 4, words);
        c.fill_rect(4 + 8, 8, 4, 4, BLACK);
        assert_eq!(decode(&c.pixels, 400, 4, 4, 4), None);
    }

    #[test]
    fn short_buffer_returns_none() {
        let c = Canvas::new(10, 10);
        assert_eq!(decode(&c.pixels, 10, 0, 0, 4), None);
    }
}

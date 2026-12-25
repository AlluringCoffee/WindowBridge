//! 64x64 tile differ (`01 §6` stage 2).

use crate::dirty::DirtySet;
use wb_proto::frame::{FrameRef, Rect, TILE, tile_grid, tile_rect};
use xxhash_rust::xxh3::Xxh3;

/// xxh3_64 of tile (`tx`, `ty`), streamed over its row slices (edge tiles use their clipped size).
pub fn tile_hash(frame: &FrameRef, tx: u32, ty: u32) -> u64 {
    let r = tile_rect(frame.width, frame.height, tx, ty);
    let mut h = Xxh3::new();
    for y in r.y..r.y + r.h {
        h.update(frame.row_slice(r.x, y, r.w));
    }
    h.digest()
}

/// Above this many tiles the hashes are computed on the rayon pool.
const PARALLEL_HASH: usize = 32;

/// `tile_hash` for each listed tile, in order (parallel for large lists: a 720p frame is ~0.8 ms
/// of streaming xxh3 on one core).
fn hash_tiles(frame: &FrameRef, tiles: Vec<(u32, u32)>) -> Vec<u64> {
    use rayon::prelude::*;
    if tiles.len() > PARALLEL_HASH {
        tiles
            .par_iter()
            .with_min_len(8)
            .map(|&(tx, ty)| tile_hash(frame, tx, ty))
            .collect()
    } else {
        tiles
            .iter()
            .map(|&(tx, ty)| tile_hash(frame, tx, ty))
            .collect()
    }
}

/// Stored per-tile hashes of the last frame seen.
#[derive(Debug)]
pub struct TileGrid {
    width: u32,
    height: u32,
    cols: u16,
    rows: u16,
    hashes: Vec<u64>,
    /// False until the first frame at the current size has been hashed.
    primed: bool,
}

impl TileGrid {
    pub fn new(width: u32, height: u32) -> Self {
        let (c, r) = tile_grid(width, height);
        Self {
            width,
            height,
            cols: c as u16,
            rows: r as u16,
            hashes: vec![0; c as usize * r as usize],
            primed: false,
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn cols(&self) -> u16 {
        self.cols
    }

    pub fn rows(&self) -> u16 {
        self.rows
    }

    /// Compare `frame` with the stored grid and return the changed tiles, updating the grid.
    ///
    /// A size change (or the very first frame) resets the grid and marks every tile dirty.
    /// With `hint`, only tiles intersecting a hint rect are hashed; all others are assumed
    /// unchanged (`Some(&[])` therefore yields an empty set).
    pub fn diff(&mut self, frame: &FrameRef, hint: Option<&[Rect]>) -> DirtySet {
        if frame.width != self.width || frame.height != self.height {
            *self = TileGrid::new(frame.width, frame.height);
        }
        let (cols, rows) = (self.cols as u32, self.rows as u32);
        let mut dirty = DirtySet::new(self.cols, self.rows);

        if !self.primed {
            self.hashes = hash_tiles(
                frame,
                (0..rows)
                    .flat_map(|ty| (0..cols).map(move |tx| (tx, ty)))
                    .collect(),
            );
            for ty in 0..rows {
                for tx in 0..cols {
                    dirty.insert(tx as u16, ty as u16);
                }
            }
            self.primed = true;
            return dirty;
        }

        match hint {
            None => {
                let all: Vec<(u32, u32)> = (0..rows)
                    .flat_map(|ty| (0..cols).map(move |tx| (tx, ty)))
                    .collect();
                let hashes = hash_tiles(frame, all);
                for (i, h) in hashes.into_iter().enumerate() {
                    let slot = &mut self.hashes[i];
                    if *slot != h {
                        *slot = h;
                        dirty.insert((i as u32 % cols) as u16, (i as u32 / cols) as u16);
                    }
                }
            }
            Some(rects) => {
                let bounds = Rect::new(0, 0, frame.width, frame.height);
                let mut cand = DirtySet::new(self.cols, self.rows);
                for r in rects {
                    let Some(r) = r.intersect(&bounds) else {
                        continue;
                    };
                    for ty in r.y / TILE..=(r.y + r.h - 1) / TILE {
                        for tx in r.x / TILE..=(r.x + r.w - 1) / TILE {
                            cand.insert(tx as u16, ty as u16);
                        }
                    }
                }
                let list: Vec<(u32, u32)> = cand
                    .iter()
                    .map(|(x, y)| (u32::from(x), u32::from(y)))
                    .collect();
                let hashes = hash_tiles(frame, list.clone());
                for ((tx, ty), h) in list.into_iter().zip(hashes) {
                    let slot = &mut self.hashes[(ty * cols + tx) as usize];
                    if *slot != h {
                        *slot = h;
                        dirty.insert(tx as u16, ty as u16);
                    }
                }
            }
        }
        dirty
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wb_proto::frame::BPP;

    /// Tiny deterministic xorshift64* RNG so failures reproduce.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: u32) -> u32 {
            (self.next() % n as u64) as u32
        }
    }

    fn fill_random(rng: &mut Rng, buf: &mut [u8]) {
        for b in buf {
            *b = rng.next() as u8;
        }
    }

    fn copy_dirty(src: &[u8], mirror: &mut [u8], w: u32, h: u32, dirty: &DirtySet) {
        let f = FrameRef::new(w, h, src).unwrap();
        for (tx, ty) in dirty.iter() {
            let r = tile_rect(w, h, tx as u32, ty as u32);
            for y in r.y..r.y + r.h {
                let s = f.row_slice(r.x, y, r.w);
                let off = (y as usize * w as usize + r.x as usize) * BPP;
                mirror[off..off + s.len()].copy_from_slice(s);
            }
        }
    }

    fn round_trip(w: u32, h: u32, seed: u64, use_hint: bool) {
        let mut rng = Rng(seed);
        let mut src = vec![0u8; w as usize * h as usize * BPP];
        fill_random(&mut rng, &mut src);
        let mut mirror = vec![0u8; src.len()];
        let mut grid = TileGrid::new(w, h);

        let d = grid.diff(&FrameRef::new(w, h, &src).unwrap(), None);
        assert_eq!(
            d.len(),
            grid.cols() as usize * grid.rows() as usize,
            "first frame all dirty"
        );
        copy_dirty(&src, &mut mirror, w, h, &d);
        assert_eq!(src, mirror);

        for step in 0..150 {
            let mut hints = Vec::new();
            for _ in 0..rng.below(4) {
                let rw = 1 + rng.below(w.min(200));
                let rh = 1 + rng.below(h.min(200));
                let rx = rng.below(w - rw + 1);
                let ry = rng.below(h - rh + 1);
                let same = rng.below(5) == 0; // sometimes rewrite identical pixels
                if !same {
                    for y in ry..ry + rh {
                        for x in rx..rx + rw {
                            let o = (y as usize * w as usize + x as usize) * BPP;
                            for b in 0..BPP {
                                src[o + b] = rng.next() as u8;
                            }
                        }
                    }
                }
                hints.push(Rect::new(rx, ry, rw, rh));
            }
            let f = FrameRef::new(w, h, &src).unwrap();
            let d = grid.diff(&f, use_hint.then_some(hints.as_slice()));
            if hints.is_empty() {
                assert!(
                    d.is_empty(),
                    "{w}x{h} step {step}: no edit must be no dirty tiles"
                );
            }
            copy_dirty(&src, &mut mirror, w, h, &d);
            assert_eq!(
                src, mirror,
                "{w}x{h} seed {seed} hint {use_hint} step {step}"
            );
            // An immediate second diff of the same frame is clean.
            assert!(grid.diff(&f, None).is_empty());
        }
    }

    #[test]
    fn round_trip_bit_exact() {
        for (i, &(w, h)) in [
            (1283, 719),
            (64, 64),
            (65, 1),
            (1, 65),
            (130, 129),
            (640, 360),
        ]
        .iter()
        .enumerate()
        {
            for hint in [false, true] {
                round_trip(w, h, 0x9E37_79B9 + i as u64, hint);
            }
        }
    }

    #[test]
    fn size_change_resets_and_marks_all_dirty() {
        let a = vec![7u8; 100 * 100 * BPP];
        let b = vec![7u8; 100 * 101 * BPP];
        let mut g = TileGrid::new(100, 100);
        g.diff(&FrameRef::new(100, 100, &a).unwrap(), None);
        assert!(
            g.diff(&FrameRef::new(100, 100, &a).unwrap(), None)
                .is_empty()
        );
        let d = g.diff(&FrameRef::new(100, 101, &b).unwrap(), None);
        assert_eq!(d.len(), 4);
        assert_eq!((g.width(), g.height()), (100, 101));
    }

    #[test]
    fn hint_limits_candidates() {
        let (w, h) = (256u32, 256u32);
        let mut src = vec![0u8; (w * h) as usize * BPP];
        let mut g = TileGrid::new(w, h);
        g.diff(&FrameRef::new(w, h, &src).unwrap(), None);
        src[0] = 1; // tile (0,0) changes
        src[(200 * w as usize + 200) * BPP] = 1; // tile (3,3) changes
        let f = FrameRef::new(w, h, &src).unwrap();
        // Hint covers only (3,3): tile (0,0) is assumed unchanged.
        let d = g.diff(&f, Some(&[Rect::new(190, 190, 20, 20)]));
        assert_eq!(d.iter().collect::<Vec<_>>(), vec![(3, 3)]);
        // Empty hint list -> nothing is hashed.
        assert!(g.diff(&f, Some(&[])).is_empty());
        // Out-of-frame hint is clipped away.
        assert!(g.diff(&f, Some(&[Rect::new(300, 300, 10, 10)])).is_empty());
    }

    #[test]
    #[ignore = "timing; run: cargo test -p wb-core --release -- --ignored --nocapture"]
    fn time_720p_hash() {
        let (w, h) = (1280u32, 720u32);
        let mut rng = Rng(42);
        let mut src = vec![0u8; (w * h) as usize * BPP];
        fill_random(&mut rng, &mut src);
        let f = FrameRef::new(w, h, &src).unwrap();
        let mut g = TileGrid::new(w, h);
        g.diff(&f, None);
        let n = 200;
        let t = std::time::Instant::now();
        for _ in 0..n {
            assert!(g.diff(&f, None).is_empty());
        }
        let per = t.elapsed().as_secs_f64() * 1000.0 / n as f64;
        println!("720p full-frame diff: {per:.3} ms");
    }
}

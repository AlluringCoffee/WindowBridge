//! Bitset over the tiles of a frame.

use crate::differ::TileGrid;
use wb_proto::frame::tile_grid;

/// Set of dirty tiles for a `cols` x `rows` grid (row-major bit index `ty * cols + tx`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirtySet {
    cols: u16,
    rows: u16,
    bits: Vec<u64>,
}

impl DirtySet {
    /// Empty set for a grid of `cols` x `rows` tiles.
    pub fn new(cols: u16, rows: u16) -> Self {
        let n = cols as usize * rows as usize;
        Self {
            cols,
            rows,
            bits: vec![0; n.div_ceil(64)],
        }
    }

    /// Empty set for a frame of `width` x `height` pixels.
    pub fn for_size(width: u32, height: u32) -> Self {
        let (c, r) = tile_grid(width, height);
        Self::new(c as u16, r as u16)
    }

    /// Every tile of `grid`.
    pub fn all(grid: &TileGrid) -> Self {
        let mut s = Self::new(grid.cols(), grid.rows());
        s.fill();
        s
    }

    fn fill(&mut self) {
        let n = self.capacity();
        for (i, w) in self.bits.iter_mut().enumerate() {
            let rem = n.saturating_sub(i * 64).min(64);
            *w = if rem == 64 {
                u64::MAX
            } else {
                (1u64 << rem) - 1
            };
        }
    }

    pub fn cols(&self) -> u16 {
        self.cols
    }

    pub fn rows(&self) -> u16 {
        self.rows
    }

    /// Total number of tiles in the grid this set covers.
    pub fn capacity(&self) -> usize {
        self.cols as usize * self.rows as usize
    }

    fn index(&self, tx: u16, ty: u16) -> Option<usize> {
        (tx < self.cols && ty < self.rows).then(|| ty as usize * self.cols as usize + tx as usize)
    }

    /// Out-of-grid coordinates are ignored.
    pub fn insert(&mut self, tx: u16, ty: u16) {
        if let Some(i) = self.index(tx, ty) {
            self.bits[i / 64] |= 1 << (i % 64);
        }
    }

    pub fn contains(&self, tx: u16, ty: u16) -> bool {
        self.index(tx, ty)
            .is_some_and(|i| self.bits[i / 64] & (1 << (i % 64)) != 0)
    }

    /// OR `other` into `self`. If the grids differ in size (window resized), `self` becomes a
    /// copy of `other`: the old tile layout is meaningless for the new frame.
    pub fn union_with(&mut self, other: &DirtySet) {
        if self.cols != other.cols || self.rows != other.rows {
            *self = other.clone();
            return;
        }
        for (a, b) in self.bits.iter_mut().zip(&other.bits) {
            *a |= *b;
        }
    }

    /// Dirty tiles in row-major order.
    pub fn iter(&self) -> impl Iterator<Item = (u16, u16)> + '_ {
        let cols = self.cols as usize;
        self.bits.iter().enumerate().flat_map(move |(wi, &w)| {
            let mut w = w;
            std::iter::from_fn(move || {
                if w == 0 {
                    return None;
                }
                let b = w.trailing_zeros() as usize;
                w &= w - 1;
                let i = wi * 64 + b;
                Some(((i % cols) as u16, (i / cols) as u16))
            })
        })
    }

    pub fn len(&self) -> usize {
        self.bits.iter().map(|w| w.count_ones() as usize).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.bits.iter().all(|&w| w == 0)
    }

    /// Dirty tiles / total tiles (0.0 for an empty grid).
    pub fn fraction(&self) -> f32 {
        let cap = self.capacity();
        if cap == 0 {
            0.0
        } else {
            self.len() as f32 / cap as f32
        }
    }

    pub fn clear(&mut self) {
        self.bits.fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_contains_iter_len() {
        let mut s = DirtySet::new(21, 12);
        assert!(s.is_empty());
        s.insert(0, 0);
        s.insert(20, 11);
        s.insert(5, 3);
        s.insert(5, 3);
        s.insert(21, 0); // out of range: ignored
        assert_eq!(s.len(), 3);
        assert!(s.contains(5, 3) && !s.contains(5, 4) && !s.contains(21, 0));
        assert_eq!(s.iter().collect::<Vec<_>>(), vec![(0, 0), (5, 3), (20, 11)]);
        assert!((s.fraction() - 3.0 / 252.0).abs() < 1e-6);
        s.clear();
        assert!(s.is_empty());
    }

    #[test]
    fn union_and_all() {
        let g = TileGrid::new(1283, 719);
        let all = DirtySet::all(&g);
        assert_eq!(all.len(), 21 * 12);
        assert_eq!(all.fraction(), 1.0);
        let mut a = DirtySet::new(21, 12);
        a.insert(1, 1);
        let mut b = DirtySet::new(21, 12);
        b.insert(2, 2);
        a.union_with(&b);
        assert_eq!(a.len(), 2);
        let mut c = DirtySet::new(3, 3);
        c.insert(0, 0);
        c.union_with(&all);
        assert_eq!(c, all);
    }

    #[test]
    fn all_does_not_set_padding_bits() {
        let s = DirtySet::all(&TileGrid::new(65, 1)); // 2x1
        assert_eq!(s.len(), 2);
    }
}

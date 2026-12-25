//! Shared pixel-buffer views (not wire types). Every crate exchanges frames through these so the
//! differ (`wb-core`), tile codec (`wb-codec`), capture (`wb-win32`, `wb-linux`) and renderer agree
//! on one layout: BGRA8, tight rows (stride = width * 4).

/// Tile edge in pixels (`01 §6`).
pub const TILE: u32 = 64;

/// Bytes per pixel (BGRA8).
pub const BPP: usize = 4;

/// Axis-aligned rectangle in frame pixels. `x + w` / `y + h` are exclusive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    /// Intersection with `other`, or `None` if they don't overlap.
    pub fn intersect(&self, other: &Rect) -> Option<Rect> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = (self.x + self.w).min(other.x + other.w);
        let y1 = (self.y + self.h).min(other.y + other.h);
        (x1 > x0 && y1 > y0).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
    }
}

/// Number of tile columns and rows covering a `width` x `height` frame (edge tiles are partial).
pub const fn tile_grid(width: u32, height: u32) -> (u32, u32) {
    (width.div_ceil(TILE), height.div_ceil(TILE))
}

/// Pixel rectangle of tile (`tx`, `ty`), clipped to the frame.
pub fn tile_rect(width: u32, height: u32, tx: u32, ty: u32) -> Rect {
    let x = tx * TILE;
    let y = ty * TILE;
    Rect::new(
        x,
        y,
        TILE.min(width.saturating_sub(x)),
        TILE.min(height.saturating_sub(y)),
    )
}

/// Read-only view of a tight BGRA8 frame.
#[derive(Clone, Copy, Debug)]
pub struct FrameRef<'a> {
    pub width: u32,
    pub height: u32,
    pub data: &'a [u8],
}

impl<'a> FrameRef<'a> {
    /// `None` if `data` is not exactly `width * height * 4` bytes.
    pub fn new(width: u32, height: u32, data: &'a [u8]) -> Option<Self> {
        (data.len() == width as usize * height as usize * BPP).then_some(Self {
            width,
            height,
            data,
        })
    }

    pub const fn stride(&self) -> usize {
        self.width as usize * BPP
    }

    /// Bytes of row `y` restricted to columns `[x, x + w)`.
    pub fn row_slice(&self, x: u32, y: u32, w: u32) -> &'a [u8] {
        let start = y as usize * self.stride() + x as usize * BPP;
        &self.data[start..start + w as usize * BPP]
    }
}

/// Mutable view of a tight BGRA8 frame.
#[derive(Debug)]
pub struct FrameMut<'a> {
    pub width: u32,
    pub height: u32,
    pub data: &'a mut [u8],
}

impl<'a> FrameMut<'a> {
    /// `None` if `data` is not exactly `width * height * 4` bytes.
    pub fn new(width: u32, height: u32, data: &'a mut [u8]) -> Option<Self> {
        (data.len() == width as usize * height as usize * BPP).then_some(Self {
            width,
            height,
            data,
        })
    }

    pub const fn stride(&self) -> usize {
        self.width as usize * BPP
    }

    pub fn as_ref(&self) -> FrameRef<'_> {
        FrameRef {
            width: self.width,
            height: self.height,
            data: self.data,
        }
    }

    /// Mutable bytes of row `y` restricted to columns `[x, x + w)`.
    pub fn row_slice_mut(&mut self, x: u32, y: u32, w: u32) -> &mut [u8] {
        let start = y as usize * self.stride() + x as usize * BPP;
        &mut self.data[start..start + w as usize * BPP]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_and_edge_tiles() {
        assert_eq!(tile_grid(1283, 719), (21, 12));
        assert_eq!(tile_rect(1283, 719, 20, 11), Rect::new(1280, 704, 3, 15));
        assert_eq!(tile_rect(128, 128, 1, 1), Rect::new(64, 64, 64, 64));
    }

    #[test]
    fn intersect() {
        let a = Rect::new(0, 0, 10, 10);
        assert_eq!(
            a.intersect(&Rect::new(5, 5, 10, 10)),
            Some(Rect::new(5, 5, 5, 5))
        );
        assert_eq!(a.intersect(&Rect::new(10, 0, 5, 5)), None);
    }

    #[test]
    fn views_check_length() {
        let buf = vec![0u8; 4 * 3 * 2];
        assert!(FrameRef::new(3, 2, &buf).is_some());
        assert!(FrameRef::new(3, 3, &buf).is_none());
        let f = FrameRef::new(3, 2, &buf).unwrap();
        assert_eq!(f.row_slice(1, 1, 2).len(), 8);
    }
}

//! Pure parking geometry (no OS calls), so it is unit-testable everywhere.

use wb_core::journal::{ParkStrategy, ScreenRect};
use wb_proto::Edge;

/// Gap between a parked-offscreen window and the virtual screen, px.
const OFFSCREEN_GAP: i32 = 100;

/// New top-left of the window rect for `EdgeSliver`: exactly one client column (or row) stays on
/// screen, at the virtual-screen edge **opposite** `kvm_edge` (KVM edge `Left` -> sliver on the
/// right edge, `01 §4`):
///
/// * `Left`:   `left = vright - 1 - client_off.x` (first client column at `vright - 1`)
/// * `Right`:  last client column at `vleft`
/// * `Top`:    first client row at `vbottom - 1`
/// * `Bottom`: last client row at `vtop`
///
/// `rect` is `GetWindowRect`; `client_off` is `ClientToScreen(0,0) - rect.origin`. The axis along
/// the edge keeps its position.
pub fn sliver_pos(
    virt: ScreenRect,
    rect: ScreenRect,
    client_off: (i32, i32),
    client_size: (i32, i32),
    kvm_edge: Edge,
) -> (i32, i32) {
    let (cw, ch) = (client_size.0.max(1), client_size.1.max(1));
    match kvm_edge {
        Edge::Left => (virt.right() - 1 - client_off.0, rect.y),
        Edge::Right => (virt.x - client_off.0 - (cw - 1), rect.y),
        Edge::Top => (rect.x, virt.bottom() - 1 - client_off.1),
        Edge::Bottom => (rect.x, virt.y - client_off.1 - (ch - 1)),
    }
}

/// Top-left that puts `rect` fully outside the virtual screen, beyond the edge opposite
/// `kvm_edge` (never the `-32000` minimise position).
pub fn offscreen_pos(virt: ScreenRect, rect: ScreenRect, kvm_edge: Edge) -> (i32, i32) {
    match kvm_edge {
        Edge::Left => (virt.right() + OFFSCREEN_GAP, rect.y),
        Edge::Right => (virt.x - rect.w - OFFSCREEN_GAP, rect.y),
        Edge::Top => (rect.x, virt.bottom() + OFFSCREEN_GAP),
        Edge::Bottom => (rect.x, virt.y - rect.h - OFFSCREEN_GAP),
    }
}

/// Is at least one client column/row of `rect` inside the virtual screen?
pub fn sliver_visible(
    virt: ScreenRect,
    rect: ScreenRect,
    client_off: (i32, i32),
    client_size: (i32, i32),
) -> bool {
    let client = ScreenRect::new(
        rect.x + client_off.0,
        rect.y + client_off.1,
        client_size.0,
        client_size.1,
    );
    client.overlap_area(&virt) > 0
}

/// After a display change: must a parked `EdgeSliver` / `Offscreen` window be re-positioned?
///
/// * `AlphaGhost` never (position-independent).
/// * `EdgeSliver` when the sliver is no longer exactly where [`sliver_pos`] would put it
///   (monitor removed/added, resolution changed) or no client column is on screen.
/// * `Offscreen` when any part of the window is now inside the virtual screen.
pub fn needs_reposition(
    strategy: ParkStrategy,
    virt: ScreenRect,
    rect: ScreenRect,
    client_off: (i32, i32),
    client_size: (i32, i32),
    kvm_edge: Edge,
) -> bool {
    match strategy {
        ParkStrategy::AlphaGhost => false,
        ParkStrategy::EdgeSliver => {
            !sliver_visible(virt, rect, client_off, client_size)
                || sliver_pos(virt, rect, client_off, client_size, kvm_edge) != (rect.x, rect.y)
        }
        ParkStrategy::Offscreen => rect.overlap_area(&virt) > 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIRT: ScreenRect = ScreenRect::new(0, 0, 3840, 2160);
    // PC-Tim fixture: 1296x759 window, client origin (8, 31) inside the rect, client 1280x720.
    const RECT: ScreenRect = ScreenRect::new(100, 80, 1296, 759);

    #[test]
    fn sliver_for_left_kvm_edge_sits_on_the_right_screen_edge() {
        let (x, y) = sliver_pos(VIRT, RECT, (8, 31), (1280, 720), Edge::Left);
        assert_eq!((x, y), (3840 - 1 - 8, 80));
        // first client column lands exactly on the last screen column
        assert_eq!(x + 8, 3839);
    }

    #[test]
    fn sliver_for_right_kvm_edge_sits_on_the_left_screen_edge() {
        let (x, y) = sliver_pos(VIRT, RECT, (8, 31), (1280, 720), Edge::Right);
        assert_eq!(y, 80);
        // last client column (x + 8 + 1279) lands on screen column 0
        assert_eq!(x + 8 + 1279, 0);
    }

    #[test]
    fn sliver_vertical_edges() {
        let (x, y) = sliver_pos(VIRT, RECT, (8, 31), (1280, 720), Edge::Top);
        assert_eq!((x, y + 31), (100, 2159));
        let (x, y) = sliver_pos(VIRT, RECT, (8, 31), (1280, 720), Edge::Bottom);
        assert_eq!((x, y + 31 + 719), (100, 0));
    }

    #[test]
    fn sliver_with_negative_origin_virtual_screen() {
        let virt = ScreenRect::new(-1920, 0, 5760, 2160); // monitor left of primary
        let (x, _) = sliver_pos(virt, RECT, (8, 31), (1280, 720), Edge::Left);
        assert_eq!(x + 8, 3839);
        let (x, _) = sliver_pos(virt, RECT, (8, 31), (1280, 720), Edge::Right);
        assert_eq!(x + 8 + 1279, -1920);
    }

    #[test]
    fn offscreen_is_fully_outside_on_every_edge() {
        for kvm in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            let (x, y) = offscreen_pos(VIRT, RECT, kvm);
            let r = ScreenRect::new(x, y, RECT.w, RECT.h);
            assert_eq!(r.overlap_area(&VIRT), 0, "{kvm:?}");
            assert!(x > -32000 && y > -32000);
        }
        assert_eq!(offscreen_pos(VIRT, RECT, Edge::Left), (3940, 80));
        assert_eq!(offscreen_pos(VIRT, RECT, Edge::Right), (-1396, 80));
    }

    #[test]
    fn reposition_rules() {
        let (x, y) = sliver_pos(VIRT, RECT, (8, 31), (1280, 720), Edge::Left);
        let parked = ScreenRect::new(x, y, RECT.w, RECT.h);
        let ok = |s, v, r| !needs_reposition(s, v, r, (8, 31), (1280, 720), Edge::Left);
        assert!(ok(ParkStrategy::EdgeSliver, VIRT, parked));
        // monitor on the right was unplugged: virtual screen shrank to 1920 wide
        let small = ScreenRect::new(0, 0, 1920, 1080);
        assert!(!ok(ParkStrategy::EdgeSliver, small, parked));
        // resolution changed but the sliver still happens to be visible at the wrong spot
        let other = ScreenRect::new(0, 0, 3000, 2160);
        assert!(!ok(ParkStrategy::EdgeSliver, other, parked));
        // offscreen window now inside a bigger virtual screen
        let off = ScreenRect::new(3940, 80, 1296, 759);
        assert!(ok(ParkStrategy::Offscreen, VIRT, off));
        assert!(!ok(
            ParkStrategy::Offscreen,
            ScreenRect::new(0, 0, 5120, 2160),
            off
        ));
        assert!(ok(ParkStrategy::AlphaGhost, small, parked));
    }
}

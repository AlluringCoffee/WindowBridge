//! Pure 2D screen map geometry, snapping, directional lookup and multi-peer edge routing (Phase 3).
//!
//! Coordinates are desktop-canvas logical pixels (`x` right, `y` down). Up to [`MAX_MACHINES`]
//! computers sit on the canvas. From one computer's perspective (`me`), [`compute_segments`]
//! derives which interval along each of `me`'s four outer edges leads to which neighbour's facing
//! edge, expressed in resolution-independent basis points (`0..=BP_MAX`, `10_000 == 100 %`).

use serde::{Deserialize, Serialize};
use wb_proto::Edge;

/// Scale target (`ROADMAP-universal.md §6`): up to 8 computers on one desk.
pub const MAX_MACHINES: usize = 8;
/// Basis-point denominator (`10_000` = full length of an edge).
pub const BP_MAX: u32 = 10_000;
/// Maximum gap (canvas px) across which two facing edges still form a seam.
pub const DEFAULT_GAP_TOL: i32 = 96;
/// Minimum orthogonal overlap (canvas px) required for an edge crossing seam.
pub const MIN_OVERLAP_PX: i32 = 48;
/// Default snap distance (canvas px) when dragging a screen in the map editor.
pub const SNAP_DIST_PX: i32 = 48;

/// One computer's rectangle and sharing flags on the 2D desk map.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapNode {
    pub device_id: String,
    /// 1-based slot number (`1..=8`) for number hotkeys.
    pub slot: u8,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub accept_input: bool,
    pub accept_windows: bool,
    pub share_clipboard: bool,
}

impl MapNode {
    pub fn w(&self) -> i32 {
        i32::try_from(self.width.max(1)).unwrap_or(1920)
    }

    pub fn h(&self) -> i32 {
        i32::try_from(self.height.max(1)).unwrap_or(1080)
    }

    pub fn right(&self) -> i32 {
        self.x.saturating_add(self.w())
    }

    pub fn bottom(&self) -> i32 {
        self.y.saturating_add(self.h())
    }

    pub fn centre(&self) -> (i32, i32) {
        (self.x + self.w() / 2, self.y + self.h() / 2)
    }

    pub fn overlaps(&self, other: &MapNode) -> bool {
        self.x < other.right()
            && self.right() > other.x
            && self.y < other.bottom()
            && self.bottom() > other.y
    }
}

/// One active seam along `edge` of `me` leading into `device_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgeSegment {
    pub device_id: String,
    pub edge: Edge,
    pub my_start_bp: u32,
    pub my_end_bp: u32,
    pub peer_start_bp: u32,
    pub peer_end_bp: u32,
}

fn to_bp(offset: i32, total: i32) -> u32 {
    let total = i64::from(total.max(1));
    let off = i64::from(offset).clamp(0, total);
    ((off * i64::from(BP_MAX) + total / 2) / total).clamp(0, i64::from(BP_MAX)) as u32
}

/// Map a coordinate `v` in `[0, my_len - 1]` that falls inside `[my_start_bp, my_end_bp]` onto
/// `[0, peer_len - 1]` inside `[peer_start_bp, peer_end_bp]`.
pub fn map_along_segment(
    v: i32,
    my_len: i32,
    my_start_bp: u32,
    my_end_bp: u32,
    peer_len: i32,
    peer_start_bp: u32,
    peer_end_bp: u32,
) -> i32 {
    let my_len = i64::from(my_len.max(1));
    let peer_len = i64::from(peer_len.max(1));
    if peer_len <= 1 {
        return 0;
    }
    let v_bp = if my_len <= 1 {
        i64::from(my_start_bp)
    } else {
        (i64::from(v.clamp(0, my_len as i32 - 1)) * i64::from(BP_MAX)) / (my_len - 1)
    };
    let my_span = i64::from(my_end_bp.saturating_sub(my_start_bp)).max(1);
    let rel = (v_bp - i64::from(my_start_bp)).clamp(0, my_span);
    let peer_span = i64::from(peer_end_bp.saturating_sub(peer_start_bp));
    let out_bp = i64::from(peer_start_bp) + (rel * peer_span + my_span / 2) / my_span;
    ((out_bp * (peer_len - 1) + i64::from(BP_MAX) / 2) / i64::from(BP_MAX)).clamp(0, peer_len - 1)
        as i32
}

/// True when `v` in `[0, len - 1]` falls within `[start_bp, end_bp]`.
pub fn in_segment(v: i32, len: i32, start_bp: u32, end_bp: u32) -> bool {
    if start_bp >= end_bp || len <= 0 {
        return false;
    }
    let len64 = i64::from(len);
    let v64 = i64::from(v.clamp(0, len - 1));
    let lo = (i64::from(start_bp) * len64) / i64::from(BP_MAX);
    let hi = ((i64::from(end_bp) * len64) + i64::from(BP_MAX) - 1) / i64::from(BP_MAX);
    v64 >= lo && v64 <= hi
}

/// Derive all outgoing KVM edge segments from `me` to `peers` (skipping `me` itself and peers
/// with `accept_input == false`). When two peers overlap on the same edge, the closer peer wins.
pub fn compute_segments(me: &MapNode, peers: &[MapNode], gap_tol: i32) -> Vec<EdgeSegment> {
    #[derive(Clone)]
    struct Cand<'a> {
        peer: &'a MapNode,
        edge: Edge,
        gap: i32,
        ov_lo: i32,
        ov_hi: i32,
    }

    let mut cands: Vec<Cand<'_>> = Vec::new();
    for p in peers {
        if p.device_id.eq_ignore_ascii_case(&me.device_id) || !p.accept_input {
            continue;
        }
        // Left of `me`: `p.right()` near `me.x`, vertical overlap.
        let gap_l = (me.x - p.right()).abs();
        let ov_y_lo = me.y.max(p.y);
        let ov_y_hi = me.bottom().min(p.bottom());
        if gap_l <= gap_tol && p.centre().0 < me.centre().0 && ov_y_hi - ov_y_lo >= MIN_OVERLAP_PX {
            cands.push(Cand {
                peer: p,
                edge: Edge::Left,
                gap: gap_l,
                ov_lo: ov_y_lo,
                ov_hi: ov_y_hi,
            });
        }
        // Right of `me`: `p.x` near `me.right()`, vertical overlap.
        let gap_r = (p.x - me.right()).abs();
        if gap_r <= gap_tol && p.centre().0 > me.centre().0 && ov_y_hi - ov_y_lo >= MIN_OVERLAP_PX {
            cands.push(Cand {
                peer: p,
                edge: Edge::Right,
                gap: gap_r,
                ov_lo: ov_y_lo,
                ov_hi: ov_y_hi,
            });
        }
        // Top of `me`: `p.bottom()` near `me.y`, horizontal overlap.
        let gap_t = (me.y - p.bottom()).abs();
        let ov_x_lo = me.x.max(p.x);
        let ov_x_hi = me.right().min(p.right());
        if gap_t <= gap_tol && p.centre().1 < me.centre().1 && ov_x_hi - ov_x_lo >= MIN_OVERLAP_PX {
            cands.push(Cand {
                peer: p,
                edge: Edge::Top,
                gap: gap_t,
                ov_lo: ov_x_lo,
                ov_hi: ov_x_hi,
            });
        }
        // Bottom of `me`: `p.y` near `me.bottom()`, horizontal overlap.
        let gap_b = (p.y - me.bottom()).abs();
        if gap_b <= gap_tol && p.centre().1 > me.centre().1 && ov_x_hi - ov_x_lo >= MIN_OVERLAP_PX {
            cands.push(Cand {
                peer: p,
                edge: Edge::Bottom,
                gap: gap_b,
                ov_lo: ov_x_lo,
                ov_hi: ov_x_hi,
            });
        }
    }

    let mut edge_counts = [0usize; 4];
    for c in &cands {
        let idx = match c.edge {
            Edge::Left => 0,
            Edge::Right => 1,
            Edge::Top => 2,
            Edge::Bottom => 3,
        };
        edge_counts[idx] += 1;
    }

    // Sort by smallest gap first (tie-break by slot, then device_id) and clip against earlier segments on the same edge.
    cands.sort_by(|a, b| {
        a.gap
            .cmp(&b.gap)
            .then_with(|| a.peer.slot.cmp(&b.peer.slot))
            .then_with(|| a.peer.device_id.cmp(&b.peer.device_id))
    });

    let mut taken: Vec<(Edge, i32, i32)> = Vec::new();
    let mut out = Vec::new();
    for c in cands {
        let mut intervals = vec![(c.ov_lo, c.ov_hi)];
        for &(te, tlo, thi) in &taken {
            if te != c.edge {
                continue;
            }
            let mut next = Vec::new();
            for (lo, hi) in intervals {
                if thi <= lo || tlo >= hi {
                    next.push((lo, hi));
                } else {
                    if lo < tlo {
                        next.push((lo, tlo));
                    }
                    if thi < hi {
                        next.push((thi, hi));
                    }
                }
            }
            intervals = next;
        }
        for (lo, hi) in intervals {
            if hi - lo < MIN_OVERLAP_PX {
                continue;
            }
            taken.push((c.edge, lo, hi));
            let edge_idx = match c.edge {
                Edge::Left => 0,
                Edge::Right => 1,
                Edge::Top => 2,
                Edge::Bottom => 3,
            };
            let (my_origin, my_len, peer_origin, peer_len) = match c.edge {
                Edge::Left | Edge::Right => (me.y, me.h(), c.peer.y, c.peer.h()),
                Edge::Top | Edge::Bottom => (me.x, me.w(), c.peer.x, c.peer.w()),
            };
            let (my_start_bp, my_end_bp, peer_start_bp, peer_end_bp) =
                if edge_counts[edge_idx] == 1 && (hi - lo) == my_len.min(peer_len) {
                    (0, BP_MAX, 0, BP_MAX)
                } else {
                    (
                        to_bp(lo - my_origin, my_len),
                        to_bp(hi - my_origin, my_len),
                        to_bp(lo - peer_origin, peer_len),
                        to_bp(hi - peer_origin, peer_len),
                    )
                };
            if my_end_bp > my_start_bp && peer_end_bp > peer_start_bp {
                out.push(EdgeSegment {
                    device_id: c.peer.device_id.clone(),
                    edge: c.edge,
                    my_start_bp,
                    my_end_bp,
                    peer_start_bp,
                    peer_end_bp,
                });
            }
        }
    }
    out
}

/// Primary cardinal direction from `me` to `peer` (for PiP docking edge & legacy 1D sync).
pub fn primary_direction(me: &MapNode, peer: &MapNode) -> Edge {
    let (mx, my) = me.centre();
    let (px, py) = peer.centre();
    let (dx, dy) = (px - mx, py - my);
    if dx.abs() >= dy.abs() {
        if dx < 0 { Edge::Left } else { Edge::Right }
    } else if dy < 0 {
        Edge::Top
    } else {
        Edge::Bottom
    }
}

/// Nearest window-accepting peer in direction `dir` from `me`.
pub fn peer_in_direction<'a>(me: &MapNode, peers: &'a [MapNode], dir: Edge) -> Option<&'a MapNode> {
    let (mx, my) = me.centre();
    peers
        .iter()
        .filter(|p| !p.device_id.eq_ignore_ascii_case(&me.device_id) && p.accept_windows)
        .filter_map(|p| {
            let (px, py) = p.centre();
            let (dx, dy) = (px - mx, py - my);
            let ok = match dir {
                Edge::Left => dx < 0 && dx.abs() >= dy.abs(),
                Edge::Right => dx > 0 && dx.abs() >= dy.abs(),
                Edge::Top => dy < 0 && dy.abs() > dx.abs(),
                Edge::Bottom => dy > 0 && dy.abs() > dx.abs(),
            };
            if !ok {
                return None;
            }
            let dist2 = i64::from(dx) * i64::from(dx) + i64::from(dy) * i64::from(dy);
            Some((dist2, p))
        })
        .min_by_key(|(d, p)| (*d, p.slot))
        .map(|(_, p)| p)
}

/// Snap a dragged rectangle `(x, y, w, h)` against `others` within `snap_dist` and resolve overlaps
/// by pushing to the nearest non-overlapping edge of any collided node.
pub fn snap_position(
    mut x: i32,
    mut y: i32,
    w: u32,
    h: u32,
    others: &[MapNode],
    snap_dist: i32,
) -> (i32, i32) {
    let wi = i32::try_from(w.max(1)).unwrap_or(1920);
    let hi = i32::try_from(h.max(1)).unwrap_or(1080);

    let mut best_dx: Option<i32> = None;
    let mut best_dy: Option<i32> = None;
    for o in others {
        for cand_x in [o.x - wi, o.right(), o.x, o.right() - wi] {
            let d = cand_x - x;
            if d.abs() <= snap_dist && best_dx.is_none_or(|b| d.abs() < b.abs()) {
                best_dx = Some(d);
            }
        }
        for cand_y in [o.y - hi, o.bottom(), o.y, o.bottom() - hi] {
            let d = cand_y - y;
            if d.abs() <= snap_dist && best_dy.is_none_or(|b| d.abs() < b.abs()) {
                best_dy = Some(d);
            }
        }
    }
    if let Some(dx) = best_dx {
        x += dx;
    }
    if let Some(dy) = best_dy {
        y += dy;
    }

    // Push out of any overlap cleanly (at most a few iterations for <= 8 nodes).
    for _ in 0..8 {
        let probe = MapNode {
            device_id: String::new(),
            slot: 0,
            x,
            y,
            width: w,
            height: h,
            accept_input: true,
            accept_windows: true,
            share_clipboard: true,
        };
        let Some(hit) = others.iter().find(|o| probe.overlaps(o)) else {
            break;
        };
        let pushes = [
            (hit.x - wi - x, 0),
            (hit.right() - x, 0),
            (0, hit.y - hi - y),
            (0, hit.bottom() - y),
        ];
        if let Some(&(px, py)) = pushes.iter().min_by_key(|(dx, dy)| dx.abs() + dy.abs()) {
            x += px;
            y += py;
        }
    }
    (x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, slot: u8, x: i32, y: i32, w: u32, h: u32) -> MapNode {
        MapNode {
            device_id: id.into(),
            slot,
            x,
            y,
            width: w,
            height: h,
            accept_input: true,
            accept_windows: true,
            share_clipboard: true,
        }
    }

    #[test]
    fn four_machines_l_shape_routing_and_directions() {
        // L-shaped 4-machine layout:
        //   [D: 1920x1080] above [C: 1920x1080]
        //                        [B: 1920x1080] [A (me): 1920x1080]
        // And let's also test A having B on Left and D above-right or C on Top!
        // Specifically:
        //   [D (slot 4): x=960, y=-1080]
        //   [C (slot 3): x=-3840, y=0] [B (slot 2): x=-1920, y=0] [A (me, slot 1): x=0, y=0]
        let a = node("aaaa", 1, 0, 0, 1920, 1080);
        let b = node("bbbb", 2, -1920, 0, 1920, 1080);
        let c = node("cccc", 3, -3840, 0, 1920, 1080);
        let d = node("dddd", 4, 960, -1080, 1920, 1080);
        let all = vec![a.clone(), b.clone(), c.clone(), d.clone()];

        // From A: B is on Left (full edge), D is on Top (right half `[5000, 10000]` -> D's left half `[0, 5000]`).
        let segs_a = compute_segments(&a, &all, DEFAULT_GAP_TOL);
        assert_eq!(segs_a.len(), 2);
        let left = segs_a.iter().find(|s| s.edge == Edge::Left).unwrap();
        assert_eq!(left.device_id, "bbbb");
        assert_eq!((left.my_start_bp, left.my_end_bp), (0, 10_000));

        let top = segs_a.iter().find(|s| s.edge == Edge::Top).unwrap();
        assert_eq!(top.device_id, "dddd");
        assert_eq!((top.my_start_bp, top.my_end_bp), (5_000, 10_000));
        assert_eq!((top.peer_start_bp, top.peer_end_bp), (0, 5_000));

        // Crossing A's top edge at x = 1440 (centre of right half) lands at x = 480 on D (centre of left half).
        assert!(!in_segment(400, 1920, top.my_start_bp, top.my_end_bp));
        assert!(in_segment(1440, 1920, top.my_start_bp, top.my_end_bp));
        let dx = map_along_segment(
            1440,
            1920,
            top.my_start_bp,
            top.my_end_bp,
            1920,
            top.peer_start_bp,
            top.peer_end_bp,
        );
        assert!((478..=482).contains(&dx), "dx = {dx}");

        // From B: C is on Left, A is on Right -> pointer reaches all 4 machines across the L-shape!
        let segs_b = compute_segments(&b, &all, DEFAULT_GAP_TOL);
        assert!(
            segs_b
                .iter()
                .any(|s| s.edge == Edge::Left && s.device_id == "cccc")
        );
        assert!(
            segs_b
                .iter()
                .any(|s| s.edge == Edge::Right && s.device_id == "aaaa")
        );

        // Directional lookup from A: Left -> B (nearest, not C), Top -> D.
        assert_eq!(
            peer_in_direction(&a, &all, Edge::Left).unwrap().device_id,
            "bbbb"
        );
        assert_eq!(
            peer_in_direction(&a, &all, Edge::Top).unwrap().device_id,
            "dddd"
        );
        assert!(peer_in_direction(&a, &all, Edge::Bottom).is_none());
    }

    #[test]
    fn snap_aligns_edges_and_prevents_overlap() {
        let me = node("aaaa", 1, 0, 0, 1920, 1080);
        // Dragging near the left edge snaps flush to (-1920, 0).
        assert_eq!(
            snap_position(
                -1905,
                12,
                1920,
                1080,
                std::slice::from_ref(&me),
                SNAP_DIST_PX
            ),
            (-1920, 0)
        );
        // Dropping right on top of `me` pushes flush outside without overlap.
        let (sx, sy) = snap_position(100, 50, 1920, 1080, std::slice::from_ref(&me), SNAP_DIST_PX);
        let moved = node("bbbb", 2, sx, sy, 1920, 1080);
        assert!(!moved.overlaps(&me));
    }

    #[test]
    fn drag_seam_detection_and_peer_routing() {
        let desktop = [0, 0, 3840, 2160];
        let old = [300, 200, 1280, 720];
        // Normal drag across left edge
        let c =
            detect_window_drag_seam(desktop, old, [-150, 200, 1280, 720], Some((4, 500)), false)
                .expect("left crossing");
        assert_eq!(c.edge, Edge::Left);
        assert_eq!(c.ortho_px, 500);
        // Maximized rejected
        assert!(
            detect_window_drag_seam(desktop, old, [-150, 200, 1280, 720], None, true).is_none()
        );
        // Aero-snap resize rejected
        assert!(
            detect_window_drag_seam(desktop, old, [-150, 200, 1920, 2160], None, false).is_none()
        );
        // Small nudge rejected
        assert!(
            detect_window_drag_seam(desktop, old, [-10, 200, 1280, 720], None, false).is_none()
        );
        // 2D multi-peer edge routing
        let me = node("aaaa", 1, 0, 0, 3840, 2160);
        let left_peer = node("bbbb", 2, -3440, 0, 3440, 1440);
        let mut no_win_peer = node("cccc", 3, 3840, 0, 1920, 1080);
        no_win_peer.accept_windows = false;
        let peers = [left_peer, no_win_peer];
        assert_eq!(
            window_peer_at_edge(&me, &peers, DEFAULT_GAP_TOL, Edge::Left, 500)
                .unwrap()
                .device_id,
            "bbbb"
        );
        assert!(window_peer_at_edge(&me, &peers, DEFAULT_GAP_TOL, Edge::Right, 500).is_none());
    }

    #[test]
    fn mixed_height_sole_neighbor_uses_full_proportional_edge() {
        let me = node("aaaa", 1, 0, 0, 3840, 2160);
        let linux = node("bbbb", 2, -3440, 0, 3440, 1440);
        let segs = compute_segments(&me, &[me.clone(), linux], DEFAULT_GAP_TOL);
        assert_eq!(segs.len(), 1);
        let seg = &segs[0];
        assert_eq!(seg.edge, Edge::Left);
        assert_eq!((seg.my_start_bp, seg.my_end_bp), (0, BP_MAX));
        assert_eq!((seg.peer_start_bp, seg.peer_end_bp), (0, BP_MAX));
        assert!(in_segment(2000, 2160, seg.my_start_bp, seg.my_end_bp));
    }

    #[test]
    fn pip_drag_return_matches_only_home_edge_and_rejects_false_positives() {
        let desktop = [0, 0, 3440, 1440];

        // 1. Right-facing home PC (win-desk is right of linux-desk): drag PiP from middle past right edge.
        assert!(detect_pip_drag_return(
            desktop,
            [1800, 200, 960, 540],
            [2600, 200, 960, 540], // right = 3560 (+120 overhang)
            Some((3438, 220)),
            Edge::Right,
            false,
        ));
        // Docked flush on right edge, pushed 60 px past right edge -> return.
        assert!(detect_pip_drag_return(
            desktop,
            [2480, 200, 960, 540],
            [2540, 200, 960, 540], // right = 3500 (+60 overhang)
            None,
            Edge::Right,
            false,
        ));
        // Docked flush on right edge, pushed 20 px past right edge with cursor at seam -> return.
        assert!(detect_pip_drag_return(
            desktop,
            [2480, 200, 960, 540],
            [2500, 200, 960, 540], // right = 3460 (+20 overhang)
            Some((3436, 220)),
            Edge::Right,
            false,
        ));

        // 2. All other edges: Left, Top, Bottom.
        assert!(detect_pip_drag_return(
            desktop,
            [200, 200, 960, 540],
            [-90, 200, 960, 540],
            Some((2, 220)),
            Edge::Left,
            false,
        ));
        assert!(detect_pip_drag_return(
            desktop,
            [600, 200, 960, 540],
            [600, -85, 960, 540],
            Some((900, 3)),
            Edge::Top,
            false,
        ));
        assert!(detect_pip_drag_return(
            desktop,
            [600, 600, 960, 540],
            [600, 990, 960, 540], // bottom = 1530 (+90 overhang)
            Some((900, 1437)),
            Edge::Bottom,
            false,
        ));

        // 3. Wrong edge (dragged across Left/Top/Bottom when home is Right) -> false.
        assert!(!detect_pip_drag_return(
            desktop,
            [200, 200, 960, 540],
            [-120, 200, 960, 540],
            Some((2, 220)),
            Edge::Right,
            false,
        ));
        assert!(!detect_pip_drag_return(
            desktop,
            [600, 200, 960, 540],
            [600, -100, 960, 540],
            Some((900, 2)),
            Edge::Right,
            false,
        ));

        // 4. Vertical reposition along the docked home edge -> false.
        assert!(!detect_pip_drag_return(
            desktop,
            [2480, 100, 960, 540],
            [2480, 500, 960, 540],
            Some((2900, 520)),
            Edge::Right,
            false,
        ));

        // 5. Stationary title-bar click on unclamped desktop -> false.
        assert!(!detect_pip_drag_return(
            desktop,
            [2480, 200, 960, 540],
            [2480, 200, 960, 540],
            Some((3439, 210)),
            Edge::Right,
            false,
        ));

        // 6. Dragging inward away from the home edge -> false.
        assert!(!detect_pip_drag_return(
            desktop,
            [2500, 200, 960, 540],
            [2400, 200, 960, 540],
            Some((2800, 220)),
            Edge::Right,
            false,
        ));

        // 7. Resize near the home edge -> false.
        assert!(!detect_pip_drag_return(
            desktop,
            [2480, 200, 960, 540],
            [2560, 200, 1020, 540],
            Some((3439, 220)),
            Edge::Right,
            false,
        ));

        // 8. Small nudge (< 16 px overhang) -> false.
        assert!(!detect_pip_drag_return(
            desktop,
            [2480, 200, 960, 540],
            [2490, 200, 960, 540],
            Some((3438, 220)),
            Edge::Right,
            false,
        ));

        // 9. Edge-clamped WM (e.g. KDE Wayland): window stops flush at edge while cursor hits seam.
        assert!(detect_pip_drag_return(
            desktop,
            [1800, 200, 960, 540],
            [2480, 200, 960, 540],
            Some((3439, 220)),
            Edge::Right,
            true,
        ));
        assert!(detect_pip_drag_return(
            desktop,
            [2480, 200, 960, 540],
            [2480, 200, 960, 540],
            Some((3439, 220)),
            Edge::Right,
            true,
        ));
        // Clamped vertical slide with cursor in middle of title bar -> false.
        assert!(!detect_pip_drag_return(
            desktop,
            [2480, 100, 960, 540],
            [2480, 500, 960, 540],
            Some((2950, 520)),
            Edge::Right,
            true,
        ));
        // Clamped drag to wrong edge -> false.
        assert!(!detect_pip_drag_return(
            desktop,
            [1000, 200, 960, 540],
            [0, 200, 960, 540],
            Some((0, 220)),
            Edge::Right,
            true,
        ));

        // 10. Multi-monitor negative coordinates: internal monitor boundary does not return,
        //     outer home edge does.
        let multi = [-1920, 0, 5760, 2160];
        assert!(!detect_pip_drag_return(
            multi,
            [200, 200, 960, 540],
            [-120, 200, 960, 540],
            Some((2, 220)),
            Edge::Left,
            false,
        ));
        assert!(detect_pip_drag_return(
            multi,
            [-1700, 200, 960, 540],
            [-2020, 200, 960, 540],
            Some((-1918, 220)),
            Edge::Left,
            false,
        ));

        // 11. Invalid dimensions rejected.
        assert!(!detect_pip_drag_return(
            [0, 0, 0, 1440],
            [200, 200, 960, 540],
            [-100, 200, 960, 540],
            None,
            Edge::Left,
            false,
        ));

        // 12. Diagonal corner drag crossing both Left and Bottom returns when home is Bottom
        //     (must not be masked by fixed Left-first priority in detect_window_drag_seam).
        assert!(detect_pip_drag_return(
            desktop,
            [50, 800, 960, 540],
            [-90, 1020, 960, 540], // left overhang +90, bottom = 1560 (+120 overhang)
            Some((100, 1438)),
            Edge::Bottom,
            false,
        ));
        assert!(detect_pip_drag_return(
            desktop,
            [50, 100, 960, 540],
            [-90, -100, 960, 540], // left overhang +90, top overhang +100
            Some((100, 2)),
            Edge::Top,
            false,
        ));

        // 13. Edge-clamped WM: dragging inward from slight overhang or sliding vertically along
        //     the docked edge must NOT return even if the cursor grazes the edge strip.
        assert!(!detect_pip_drag_return(
            desktop,
            [2500, 200, 960, 540], // started with +20 overhang
            [2480, 200, 960, 540], // moved inward -20 to flush
            Some((3436, 220)),
            Edge::Right,
            true,
        ));
        assert!(!detect_pip_drag_return(
            desktop,
            [2480, 100, 960, 540],
            [2480, 300, 960, 540], // 200 px vertical slide along docked right edge
            Some((3436, 320)),
            Edge::Right,
            true,
        ));
    }
}

/// Result of dragging a window across a monitor seam.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DragCrossing {
    pub edge: Edge,
    /// Orthogonal coordinate along `edge` relative to `desktop` origin (`y - desktop_y` for
    /// Left/Right, `x - desktop_x` for Top/Bottom).
    pub ortho_px: i32,
}

/// Detects whether an OS edge-tile / Aero-Snap action resized a window flush against `edge`
/// while the pointer was inside the `8 px` screen border strip. Strictly requires both a size
/// change and an edge-tile geometry (`nh >= 75% dh` and `nw in 33%..67% dw` for Left/Right,
/// with `(nh - oh).abs() > 16` so manual horizontal border resizing is never misclassified).
fn is_edge_tile_snap(
    desktop: [i32; 4],
    old_win: [i32; 4],
    new_win: [i32; 4],
    cursor: Option<(i32, i32)>,
    edge: Edge,
) -> bool {
    let [dx, dy, dw, dh] = desktop;
    let [_, _, ow, oh] = old_win;
    let [nx, ny, nw, nh] = new_win;
    if dw <= 0 || dh <= 0 || nw <= 0 || nh <= 0 {
        return false;
    }
    if (nw - ow).abs() <= 32 && (nh - oh).abs() <= 32 {
        return false;
    }
    match edge {
        Edge::Left => {
            cursor.is_some_and(|(cx, _)| cx <= dx + 8)
                && (nx - dx).abs() <= 8
                && (nh - oh).abs() > 16
                && nh >= (dh * 3) / 4
                && nw >= dw / 3
                && nw <= (dw * 2) / 3
        }
        Edge::Right => {
            cursor.is_some_and(|(cx, _)| cx >= dx + dw - 8)
                && ((nx + nw) - (dx + dw)).abs() <= 8
                && (nh - oh).abs() > 16
                && nh >= (dh * 3) / 4
                && nw >= dw / 3
                && nw <= (dw * 2) / 3
        }
        Edge::Top => {
            cursor.is_some_and(|(_, cy)| cy <= dy + 8)
                && (ny - dy).abs() <= 8
                && (nw - ow).abs() > 32
                && (nh - oh).abs() > 32
                && nw >= (dw * 7) / 8
                && nh >= (dh * 3) / 4
        }
        Edge::Bottom => false,
    }
}

/// Returns the **viewer's** edge facing `me` (`Left -> Right`, `Right -> Left`, `Top -> Bottom`,
/// `Bottom -> Top`) derived from the 2D screen map, so vertically stacked (`Top`/`Bottom`) and
/// horizontal (`Left`/`Right`) peers both dock PiPs and detect drag-to-return on the exact seam.
pub fn viewer_home_edge(me: &MapNode, peer: &MapNode, gap_tol: i32) -> Option<Edge> {
    let mut p = peer.clone();
    p.accept_input = true;
    let single = [p];
    let segs = compute_segments(me, &single, gap_tol);
    let my_edge = if let Some(s) = segs.first() {
        s.edge
    } else {
        let mut best: Option<(Edge, i64)> = None;
        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            if peer_in_direction(me, &single, edge).is_some() {
                let score = match edge {
                    Edge::Left => i64::from(me.x - (peer.x + peer.w())),
                    Edge::Right => i64::from(peer.x - (me.x + me.w())),
                    Edge::Top => i64::from(me.y - (peer.y + peer.h())),
                    Edge::Bottom => i64::from(peer.y - (me.y + me.h())),
                };
                if best.is_none_or(|(_, b)| score > b) {
                    best = Some((edge, score));
                }
            }
        }
        best?.0
    };
    Some(match my_edge {
        Edge::Left => Edge::Right,
        Edge::Right => Edge::Left,
        Edge::Top => Edge::Bottom,
        Edge::Bottom => Edge::Top,
    })
}

/// Detects whether moving a window from `old_win` to `new_win` (`[x, y, w, h]`) crossed an outer
/// edge of `desktop` (`[dx, dy, dw, dh]`). Rejects maximized windows, manual border resizes, and
/// tiny nudges, while tolerating Left/Right OS edge-tile snaps (Windows Aero Snap / XFCE
/// `tile_on_move`) when the cursor is pushed into the screen border.
pub fn detect_window_drag_seam(
    desktop: [i32; 4],
    old_win: [i32; 4],
    new_win: [i32; 4],
    cursor: Option<(i32, i32)>,
    zoomed: bool,
) -> Option<DragCrossing> {
    let [dx, dy, dw, dh] = desktop;
    let [ox, oy, ow, oh] = old_win;
    let [nx, ny, nw, nh] = new_win;
    if zoomed || dw <= 0 || dh <= 0 || nw <= 0 || nh <= 0 {
        return None;
    }
    let ortho_y = cursor
        .map(|(_, cy)| cy - dy)
        .unwrap_or_else(|| (ny + nh / 2) - dy)
        .clamp(0, dh - 1);
    let ortho_x = cursor
        .map(|(cx, _)| cx - dx)
        .unwrap_or_else(|| (nx + nw / 2) - dx)
        .clamp(0, dw - 1);

    if (nw - ow).abs() > 8 || (nh - oh).abs() > 8 {
        if is_edge_tile_snap(desktop, old_win, new_win, cursor, Edge::Left) {
            return Some(DragCrossing {
                edge: Edge::Left,
                ortho_px: ortho_y,
            });
        }
        if is_edge_tile_snap(desktop, old_win, new_win, cursor, Edge::Right) {
            return Some(DragCrossing {
                edge: Edge::Right,
                ortho_px: ortho_y,
            });
        }
        return None;
    }

    if nx <= ox - 24
        && (nx <= dx - 80 || (nx <= dx - 16 && cursor.is_some_and(|(cx, _)| cx <= dx + 8)))
    {
        return Some(DragCrossing {
            edge: Edge::Left,
            ortho_px: ortho_y,
        });
    }
    if nx >= ox + 24
        && (nx + nw >= dx + dw + 80
            || (nx + nw >= dx + dw + 16 && cursor.is_some_and(|(cx, _)| cx >= dx + dw - 8)))
    {
        return Some(DragCrossing {
            edge: Edge::Right,
            ortho_px: ortho_y,
        });
    }
    if ny <= oy - 24
        && (ny <= dy - 80 || (ny <= dy - 16 && cursor.is_some_and(|(_, cy)| cy <= dy + 8)))
    {
        return Some(DragCrossing {
            edge: Edge::Top,
            ortho_px: ortho_x,
        });
    }
    if ny >= oy + 24
        && (ny + nh >= dy + dh + 80
            || (ny + nh >= dy + dh + 16 && cursor.is_some_and(|(_, cy)| cy >= dy + dh - 8)))
    {
        return Some(DragCrossing {
            edge: Edge::Bottom,
            ortho_px: ortho_x,
        });
    }
    None
}

/// Finds the peer on `edge` at `ortho_px` that accepts teleported windows (`accept_windows`).
pub fn window_peer_at_edge<'a>(
    me: &MapNode,
    peers: &'a [MapNode],
    gap_tol: i32,
    edge: Edge,
    ortho_px: i32,
) -> Option<&'a MapNode> {
    let win_peers: Vec<MapNode> = peers
        .iter()
        .filter(|p| p.accept_windows)
        .cloned()
        .map(|mut p| {
            p.accept_input = true;
            p
        })
        .collect();
    let edge_len = match edge {
        Edge::Left | Edge::Right => me.h(),
        Edge::Top | Edge::Bottom => me.w(),
    };
    let segs = compute_segments(me, &win_peers, gap_tol);
    if let Some(seg) = segs
        .iter()
        .find(|s| s.edge == edge && in_segment(ortho_px, edge_len, s.my_start_bp, s.my_end_bp))
    {
        return peers
            .iter()
            .find(|p| p.accept_windows && p.device_id.eq_ignore_ascii_case(&seg.device_id));
    }
    peer_in_direction(me, peers, edge).filter(|p| p.accept_windows)
}

/// Detects whether dragging a received PiP window from `old_win` to `new_win` (`[x, y, w, h]`)
/// pushed it back across `home_edge` of `desktop` (`[dx, dy, dw, dh]`) so the window should return
/// to its home PC.
///
/// Rejects resizes, drags across other edges, inward drags, vertical/horizontal slides along the
/// docked edge, and (when `edge_clamped == false`) stationary title-bar clicks. Set `edge_clamped`
/// to `true` on compositors (such as KWin Wayland) that clamp dragged window geometry to screen
/// borders even while the pointer pushes against the edge.
pub fn detect_pip_drag_return(
    desktop: [i32; 4],
    old_win: [i32; 4],
    new_win: [i32; 4],
    cursor: Option<(i32, i32)>,
    home_edge: Edge,
    edge_clamped: bool,
) -> bool {
    let [dx, dy, dw, dh] = desktop;
    let [ox, oy, ow, oh] = old_win;
    let [nx, ny, nw, nh] = new_win;
    if dw <= 0 || dh <= 0 || nw <= 0 || nh <= 0 {
        return false;
    }
    if (nw - ow).abs() > 8 || (nh - oh).abs() > 8 {
        return is_edge_tile_snap(desktop, old_win, new_win, cursor, home_edge);
    }

    // Overhang past `home_edge`, signed motion toward `home_edge` (positive = toward home),
    // and orthogonal displacement along `home_edge`.
    let (moved_toward, moved_along, overhang, started_flush, ended_flush, cursor_at_edge) =
        match home_edge {
            Edge::Left => (
                ox - nx,
                (ny - oy).abs(),
                dx - nx,
                ox <= dx + 4,
                nx <= dx + 4,
                cursor.is_some_and(|(cx, _)| cx <= dx + 8),
            ),
            Edge::Right => (
                nx - ox,
                (ny - oy).abs(),
                (nx + nw) - (dx + dw),
                ox + ow >= dx + dw - 4,
                nx + nw >= dx + dw - 4,
                cursor.is_some_and(|(cx, _)| cx >= dx + dw - 8),
            ),
            Edge::Top => (
                oy - ny,
                (nx - ox).abs(),
                dy - ny,
                oy <= dy + 4,
                ny <= dy + 4,
                cursor.is_some_and(|(_, cy)| cy <= dy + 8),
            ),
            Edge::Bottom => (
                ny - oy,
                (nx - ox).abs(),
                (ny + nh) - (dy + dh),
                oy + oh >= dy + dh - 4,
                ny + nh >= dy + dh - 4,
                cursor.is_some_and(|(_, cy)| cy >= dy + dh - 8),
            ),
        };

    // Unclamped desktops (Windows / X11): a PiP pushed outward past its home edge, or dragged
    // from the interior until border-snapping (e.g. xfwm4 `snap_to_border`) stops it flush while
    // the pointer is inside the screen border strip.
    if moved_toward >= 16 && (overhang >= 48 || (overhang >= 4 && cursor_at_edge)) {
        return true;
    }
    if ended_flush && cursor_at_edge && moved_toward >= 24 {
        return true;
    }

    // Edge-clamped compositors (e.g. KWin Wayland): window ends flush against `home_edge` and
    // the pointer reached the edge strip, either after moving toward `home_edge` or pushing out
    // from a docked flush position (without dragging inward or sliding far along the edge).
    if edge_clamped
        && ended_flush
        && cursor_at_edge
        && (moved_toward >= 8 || (started_flush && moved_toward >= 0 && moved_along <= 32))
    {
        return true;
    }

    false
}

#[cfg(test)]
mod drag_v17_tests {
    use super::*;

    fn node(id: &str, x: i32, y: i32, w: u32, h: u32) -> MapNode {
        MapNode {
            device_id: id.into(),
            x,
            y,
            width: w,
            height: h,
            accept_input: true,
            accept_windows: true,
            share_clipboard: true,
            slot: 0,
        }
    }

    #[test]
    fn viewer_home_edge_covers_all_four_2d_directions() {
        let me = node("me", 0, 0, 1920, 1080);
        assert_eq!(
            viewer_home_edge(&me, &node("l", -1920, 0, 1920, 1080), DEFAULT_GAP_TOL),
            Some(Edge::Right)
        );
        assert_eq!(
            viewer_home_edge(&me, &node("r", 1920, 0, 1920, 1080), DEFAULT_GAP_TOL),
            Some(Edge::Left)
        );
        assert_eq!(
            viewer_home_edge(&me, &node("t", 0, -1080, 1920, 1080), DEFAULT_GAP_TOL),
            Some(Edge::Bottom)
        );
        assert_eq!(
            viewer_home_edge(&me, &node("b", 0, 1080, 1920, 1080), DEFAULT_GAP_TOL),
            Some(Edge::Top)
        );
    }

    #[test]
    fn edge_tile_snap_accepted_for_drag_and_rejected_for_manual_resize() {
        let desk = [0, 0, 3840, 2160];
        let old = [600, 300, 900, 650];
        // Windows 11 Aero Snap / xfwm4 tile_on_move to left half at cx=0
        let tiled_left = [0, 0, 1920, 2112];
        assert!(detect_window_drag_seam(desk, old, tiled_left, Some((0, 400)), false).is_some());
        assert!(detect_pip_drag_return(
            desk,
            old,
            tiled_left,
            Some((0, 400)),
            Edge::Left,
            false
        ));
        // Manual left-border resize (height unchanged!) MUST be rejected
        let manual_resize = [0, 300, 1500, 650];
        assert!(detect_window_drag_seam(desk, old, manual_resize, Some((0, 400)), false).is_none());
        assert!(!detect_pip_drag_return(
            desk,
            old,
            manual_resize,
            Some((0, 400)),
            Edge::Left,
            false
        ));
        // xfwm4 snap_to_border interior-to-flush drag (overhang=0, cursor at right edge)
        let desk_x = [0, 0, 3440, 1440];
        let pip_old = [1800, 300, 800, 600];
        let pip_flush = [2640, 300, 800, 600];
        assert!(detect_pip_drag_return(
            desk_x,
            pip_old,
            pip_flush,
            Some((3439, 320)),
            Edge::Right,
            false
        ));
    }
}

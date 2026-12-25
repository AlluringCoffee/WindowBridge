//! Pure placement / fit math (no windowing types, so it is unit-testable).

use wb_proto::msg::Edge;

/// A monitor rectangle in physical pixels (virtual-desktop coordinates).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MonitorRect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// Outer window rectangle in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// The PiP may use at most this fraction of the monitor height (`01 §7`).
pub const MAX_HEIGHT_FRACTION: f64 = 0.40;

/// Largest size with the source aspect ratio that fits in 40 % of the monitor height (and the
/// monitor width). Never upscales beyond 1:1 so small sources stay pixel-exact.
pub fn fit_size(src_w: u32, src_h: u32, mon_w: u32, mon_h: u32) -> (u32, u32) {
    let max_h = ((f64::from(mon_h) * MAX_HEIGHT_FRACTION).floor() as u32).max(1);
    fit_in(src_w, src_h, mon_w, max_h)
}

/// Largest size with the source aspect ratio inside `max_w` x `max_h`, never above 1:1.
pub fn fit_in(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let src_w = src_w.max(1);
    let src_h = src_h.max(1);
    let max_h = max_h.max(1);
    let max_w = max_w.max(1);
    if src_h <= max_h && src_w <= max_w {
        return (src_w, src_h);
    }
    let scale = (f64::from(max_h) / f64::from(src_h)).min(f64::from(max_w) / f64::from(src_w));
    let w = ((f64::from(src_w) * scale).round() as u32).clamp(1, max_w);
    let h = ((f64::from(src_h) * scale).round() as u32).clamp(1, max_h);
    (w, h)
}

/// Whole PiP window (title bar of `bar` px + picture) for a source: the 40 % height budget covers
/// the whole window, the picture gets what the bar leaves and keeps the source aspect.
pub fn fit_window(src_w: u32, src_h: u32, mon_w: u32, mon_h: u32, bar: u32) -> (u32, u32) {
    let max_total = ((f64::from(mon_h) * MAX_HEIGHT_FRACTION).floor() as u32).max(1);
    let (w, h) = fit_in(src_w, src_h, mon_w, max_total.saturating_sub(bar).max(1));
    (w, h + bar)
}

/// Window rectangle (bar + picture) for a source of `src` pixels: fit size, docked to the monitor edge facing the
/// origin (`Left` -> left edge, everything else -> right edge) and vertically centred on
/// `y_ratio` of the monitor height, clamped to stay on the monitor.
pub fn placement(
    mon: MonitorRect,
    src: (u32, u32),
    y_ratio: f32,
    edge: Edge,
    bar: u32,
) -> Placement {
    let (w, h) = fit_window(src.0, src.1, mon.w, mon.h, bar);
    let x = match edge {
        Edge::Left => mon.x,
        _ => mon.x + mon.w as i32 - w as i32,
    };
    let ratio = f64::from(y_ratio).clamp(0.0, 1.0);
    let centre = f64::from(mon.y) + ratio * f64::from(mon.h);
    let max_y = mon.y + (mon.h as i32 - h as i32).max(0);
    let y = ((centre - f64::from(h) / 2.0).round() as i32).clamp(mon.y, max_y);
    Placement { x, y, w, h }
}

/// Placement for a viewer that knows its work area (Linux/KWin, `01 §7`): fit inside 40 % of the
/// **work-area** height (and its width), keep the aspect, never upscale beyond 1:1; dock against the
/// work area's edge facing the origin (`Left` -> left, else right); centre vertically on
/// `y_ratio` of the **output** height (the origin measures `y_ratio` against its monitor), then
/// clamp into the work area.
pub fn placement_in_work_area(
    output: MonitorRect,
    work: MonitorRect,
    src: (u32, u32),
    y_ratio: f32,
    edge: Edge,
    bar: u32,
) -> Placement {
    let (w, h) = fit_window(src.0, src.1, work.w, work.h, bar);
    let x = match edge {
        Edge::Left => work.x,
        _ => work.x + work.w as i32 - w as i32,
    };
    let ratio = f64::from(y_ratio).clamp(0.0, 1.0);
    let centre = f64::from(output.y) + ratio * f64::from(output.h);
    let max_y = work.y + (work.h as i32 - h as i32).max(0);
    let y = ((centre - f64::from(h) / 2.0).round() as i32).clamp(work.y, max_y);
    Placement { x, y, w, h }
}

/// M7: where a new PiP goes when other PiPs are on screen. `target` is its own placement;
/// `others` are the existing PiP windows (same coordinates, e.g. KWin logical px). If `target`
/// overlaps none of them it is used as is. Otherwise it cascades by `(+step, +step)` (one title
/// bar height) from `target`, one more step for every position already taken by a PiP (top-left
/// within half a step), clamped into `work` — so every PiP keeps its own position and the title
/// bars of the ones below stay visible. When clamping pins every downward step (target at the
/// bottom of the work area) the cascade goes up/left instead.
pub fn cascade(target: Placement, others: &[Placement], step: u32, work: MonitorRect) -> Placement {
    let overlaps = |o: &Placement, r: &Placement| {
        o.x < r.x + r.w as i32
            && r.x < o.x + o.w as i32
            && o.y < r.y + r.h as i32
            && r.y < o.y + o.h as i32
    };
    if !others.iter().any(|o| overlaps(o, &target)) {
        return target;
    }
    let s = step.max(2) as i32;
    let max_x = work.x + (work.w as i32 - target.w as i32).max(0);
    let max_y = work.y + (work.h as i32 - target.h as i32).max(0);
    let at = |k: i32| Placement {
        x: (target.x + k * s).clamp(work.x, max_x),
        y: (target.y + k * s).clamp(work.y, max_y),
        ..target
    };
    let taken = |c: &Placement| {
        others
            .iter()
            .any(|o| (o.x - c.x).abs() < s / 2 && (o.y - c.y).abs() < s / 2)
    };
    let n = others.len() as i32 + 1;
    (1..=n)
        .chain((1..=n).map(|k| -k))
        .map(at)
        .find(|c| !taken(c))
        .unwrap_or_else(|| at(n))
}

/// Aspect-preserving rectangle `(x, y, w, h)` of the source inside a `win` surface, centred
/// (letterbox / pillarbox). Identity when the aspect ratios match.
pub fn letterbox(win_w: u32, win_h: u32, src_w: u32, src_h: u32) -> (u32, u32, u32, u32) {
    let (win_w, win_h) = (win_w.max(1), win_h.max(1));
    let (src_w, src_h) = (u64::from(src_w.max(1)), u64::from(src_h.max(1)));
    let (w, h) = if u64::from(win_w) * src_h <= u64::from(win_h) * src_w {
        // Width-limited.
        let h = (u64::from(win_w) * src_h + src_w / 2) / src_w;
        (win_w, (h as u32).clamp(1, win_h))
    } else {
        let w = (u64::from(win_h) * src_w + src_h / 2) / src_h;
        ((w as u32).clamp(1, win_w), win_h)
    };
    ((win_w - w) / 2, (win_h - h) / 2, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    const M4K: MonitorRect = MonitorRect {
        x: 0,
        y: 0,
        w: 3840,
        h: 2160,
    };

    #[test]
    fn small_source_is_not_upscaled() {
        assert_eq!(fit_size(1280, 720, 3840, 2160), (1280, 720));
    }

    #[test]
    fn large_source_fits_40_percent_height() {
        // 40 % of 2160 = 864; 3840x2160 -> 1536x864.
        assert_eq!(fit_size(3840, 2160, 3840, 2160), (1536, 864));
        let (w, h) = fit_size(1283, 1900, 3840, 2160);
        assert_eq!(h, 864);
        let src_ratio = 1283.0 / 1900.0;
        assert!((f64::from(w) / f64::from(h) - src_ratio).abs() < 0.01);
    }

    #[test]
    fn never_exceeds_40_percent_or_monitor_width() {
        for (sw, sh) in [(1, 1), (5000, 100), (100, 5000), (7680, 4320), (1283, 719)] {
            let (w, h) = fit_size(sw, sh, 1920, 1080);
            assert!(
                h <= 432 && (1..=1920).contains(&w) && h >= 1,
                "{sw}x{sh} -> {w}x{h}"
            );
        }
    }

    #[test]
    fn right_edge_placement_and_y_ratio() {
        let p = placement(M4K, (1280, 720), 0.5, Edge::Right, 0);
        assert_eq!(
            p,
            Placement {
                x: 3840 - 1280,
                y: 1080 - 360,
                w: 1280,
                h: 720
            }
        );
    }

    #[test]
    fn left_edge_and_clamping() {
        let p = placement(M4K, (1280, 720), 0.0, Edge::Left, 0);
        assert_eq!((p.x, p.y), (0, 0));
        let p = placement(M4K, (1280, 720), 1.0, Edge::Right, 0);
        assert_eq!(p.y + p.h as i32, 2160);
        let p = placement(M4K, (1280, 720), 7.5, Edge::Right, 0);
        assert_eq!(p.y + p.h as i32, 2160);
    }

    #[test]
    fn offset_monitor() {
        let m = MonitorRect {
            x: -1920,
            y: 100,
            w: 1920,
            h: 1080,
        };
        let p = placement(m, (640, 360), 0.5, Edge::Right, 0);
        assert_eq!(p.x, -640);
        assert_eq!(p.y, 100 + 540 - 180);
        let p = placement(m, (640, 360), 0.5, Edge::Left, 0);
        assert_eq!(p.x, -1920);
    }

    #[test]
    fn work_area_placement_linux_ai() {
        // linux-ai: DP-2 3440x1440, work area 3440x1410 (bottom panel).
        let out = MonitorRect {
            x: 0,
            y: 0,
            w: 3440,
            h: 1440,
        };
        let work = MonitorRect {
            x: 0,
            y: 0,
            w: 3440,
            h: 1410,
        };
        // 1280x720 source: 40 % of 1410 = 564 -> 1003x564 (aspect kept), right edge.
        let p = placement_in_work_area(out, work, (1280, 720), 0.5, Edge::Right, 0);
        assert_eq!((p.w, p.h), (1003, 564));
        assert_eq!(p.x + p.w as i32, 3440);
        assert_eq!(p.y, 720 - 282);
        // Small sources stay 1:1.
        let p = placement_in_work_area(out, work, (400, 300), 0.25, Edge::Right, 0);
        assert_eq!((p.w, p.h), (400, 300));
        assert_eq!(p.y, 360 - 150);
        // Clamped into the work area (not under the panel).
        let p = placement_in_work_area(out, work, (1280, 720), 1.0, Edge::Right, 0);
        assert_eq!(p.y + p.h as i32, 1410);
        let p = placement_in_work_area(out, work, (1280, 720), 0.0, Edge::Left, 0);
        assert_eq!((p.x, p.y), (0, 0));
    }

    #[test]
    fn window_includes_the_title_bar_inside_the_40_percent_budget() {
        // 40 % of 2160 = 864 for bar + picture: picture 836 high, 1486 wide.
        let (w, h) = fit_window(3840, 2160, 3840, 2160, 28);
        assert_eq!(h, 864);
        assert_eq!(w, 1486);
        // Small source: 1:1 picture, bar on top.
        assert_eq!(fit_window(1280, 720, 3840, 2160, 28), (1280, 748));
        // Linux work-area placement, logical bar of 28: 564 total -> 536 picture.
        let out = MonitorRect {
            x: 0,
            y: 0,
            w: 3440,
            h: 1440,
        };
        let work = MonitorRect { h: 1410, ..out };
        let p = placement_in_work_area(out, work, (1280, 720), 0.5, Edge::Right, 28);
        assert_eq!((p.w, p.h), (953, 564));
        assert_eq!(p.x + p.w as i32, 3440);
        for (sw, sh) in [(1, 1), (5000, 100), (100, 5000), (1283, 719)] {
            let (w, h) = fit_window(sw, sh, 1920, 1080, 28);
            assert!(h <= 432 && h > 28 && w >= 1, "{sw}x{sh} -> {w}x{h}");
        }
    }

    #[test]
    fn letterbox_identity_and_bars() {
        assert_eq!(letterbox(1280, 720, 1280, 720), (0, 0, 1280, 720));
        // Wider window than source: pillarbox.
        assert_eq!(letterbox(1000, 500, 100, 100), (250, 0, 500, 500));
        // Taller window than source: letterbox.
        assert_eq!(letterbox(500, 1000, 200, 100), (0, 375, 500, 250));
    }

    #[test]
    fn letterbox_stays_inside() {
        for (ww, wh, sw, sh) in [(1, 1, 1283, 719), (777, 333, 1283, 719), (5, 900, 3, 7)] {
            let (x, y, w, h) = letterbox(ww, wh, sw, sh);
            assert!(w >= 1 && h >= 1 && x + w <= ww && y + h <= wh);
        }
    }

    // linux-ai's right output (logical px): 3440x1440 at x 1920, panel at the bottom.
    const WORK: MonitorRect = MonitorRect {
        x: 1920,
        y: 0,
        w: 3440,
        h: 1410,
    };

    fn pl(x: i32, y: i32, w: u32, h: u32) -> Placement {
        Placement { x, y, w, h }
    }

    #[test]
    fn cascade_keeps_a_free_target() {
        let t = pl(4407, 423, 953, 564);
        assert_eq!(cascade(t, &[], 28, WORK), t);
        // An existing PiP elsewhere (no overlap) changes nothing.
        assert_eq!(cascade(t, &[pl(1920, 0, 400, 300)], 28, WORK), t);
    }

    #[test]
    fn three_pips_at_the_same_target_cascade_by_one_bar() {
        // Three fixtures with the same size and y_ratio: same target, docked at the right edge.
        let t = pl(4407, 423, 953, 564);
        let mut placed: Vec<Placement> = Vec::new();
        for _ in 0..3 {
            let p = cascade(t, &placed, 28, WORK);
            placed.push(p);
        }
        assert_eq!(placed[0], t);
        // +28 in x is clamped by the right edge of the work area; +28 in y per PiP.
        assert_eq!((placed[1].x, placed[1].y), (4407, 451));
        assert_eq!((placed[2].x, placed[2].y), (4407, 479));
        for (i, a) in placed.iter().enumerate() {
            assert!(a.x >= WORK.x && a.x + a.w as i32 <= WORK.x + WORK.w as i32);
            assert!(a.y >= WORK.y && a.y + a.h as i32 <= WORK.y + WORK.h as i32);
            for b in &placed[i + 1..] {
                assert_ne!((a.x, a.y), (b.x, b.y), "distinct positions");
            }
        }
    }

    #[test]
    fn cascade_moves_right_and_down_when_there_is_room() {
        let t = pl(1920, 100, 800, 500);
        let p = cascade(t, &[t], 28, WORK);
        assert_eq!((p.x, p.y), (1948, 128));
    }

    #[test]
    fn cascade_at_the_bottom_goes_up() {
        // Target pinned to the bottom of the work area: every downward step clamps back.
        let t = pl(4407, 1410 - 564, 953, 564);
        let a = cascade(t, &[], 28, WORK);
        let b = cascade(t, &[a], 28, WORK);
        let c = cascade(t, &[a, b], 28, WORK);
        assert_eq!(b.y, t.y - 28);
        assert_eq!(c.y, t.y - 56);
        assert!(c.y >= WORK.y);
    }

    #[test]
    fn cascade_skips_positions_already_taken() {
        // The user moved the first PiP away; the second is at target+1 step: the new one goes
        // to +2 steps (the free target overlaps the second PiP).
        let t = pl(1920, 100, 800, 500);
        let second = pl(1948, 128, 800, 500);
        let p = cascade(t, &[pl(3000, 900, 800, 500), second], 28, WORK);
        assert_eq!((p.x, p.y), (1976, 156));
    }
}

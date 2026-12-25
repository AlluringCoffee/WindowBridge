//! Pure parts of resizing a parked window (`01 §4`, `05 §3` `ResizeRequest`): clamping, the
//! capture <-> window-rect conversion and the latest-wins request slot. No OS calls, no clock
//! (time is passed in).

use std::time::Duration;

/// Smallest capture size the origin applies (source px).
pub const MIN_CAPTURE: (u32, u32) = (160, 120);
/// At most one `SetWindowPos` per lease this often (latest request wins in between).
pub const MIN_APPLY_INTERVAL: Duration = Duration::from_millis(30);

/// Clamps a requested capture size to `MIN_CAPTURE ..= max` (`max` = work area of the monitor the
/// window is on; a `max` below the minimum, e.g. a degenerate work area, never wins over it).
pub fn clamp_capture(req: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    let w = req.0.min(max.0.max(MIN_CAPTURE.0)).max(MIN_CAPTURE.0);
    let h = req.1.min(max.1.max(MIN_CAPTURE.1)).max(MIN_CAPTURE.1);
    (w, h)
}

/// The `GetWindowRect` size that makes the capture (the DWM extended frame bounds, which is what
/// WGC captures) `capture` px: the invisible resize borders (`win - frame`) stay constant.
pub fn window_size_for_capture(
    capture: (u32, u32),
    window: (i32, i32),
    frame: (i32, i32),
) -> (i32, i32) {
    let border = ((window.0 - frame.0).max(0), (window.1 - frame.1).max(0));
    (
        i32::try_from(capture.0)
            .unwrap_or(i32::MAX)
            .saturating_add(border.0),
        i32::try_from(capture.1)
            .unwrap_or(i32::MAX)
            .saturating_add(border.1),
    )
}

/// Latest-wins slot for `ResizeRequest`s of one lease: a newer request replaces an older pending
/// one; [`ResizeSlot::take_due`] hands out at most one per [`MIN_APPLY_INTERVAL`].
#[derive(Debug, Default)]
pub struct ResizeSlot {
    pending: Option<(u32, u32)>,
    last_apply_ms: Option<u64>,
}

impl ResizeSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the newest request (replacing a pending older one). Returns whether an older
    /// pending request was superseded.
    pub fn push(&mut self, w: u32, h: u32) -> bool {
        self.pending.replace((w, h)).is_some()
    }

    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// The pending request if at least [`MIN_APPLY_INTERVAL`] passed since the last one was
    /// handed out (`now_ms` is any monotonic millisecond clock).
    pub fn take_due(&mut self, now_ms: u64) -> Option<(u32, u32)> {
        self.pending?;
        if let Some(t) = self.last_apply_ms
            && now_ms.saturating_sub(t) < MIN_APPLY_INTERVAL.as_millis() as u64
        {
            return None;
        }
        self.last_apply_ms = Some(now_ms);
        self.pending.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_min_max_and_passthrough() {
        let max = (2560, 1400);
        assert_eq!(clamp_capture((900, 600), max), (900, 600));
        assert_eq!(clamp_capture((10, 10), max), (160, 120));
        assert_eq!(clamp_capture((0, 0), max), (160, 120));
        assert_eq!(clamp_capture((9999, 9999), max), (2560, 1400));
        assert_eq!(clamp_capture((9999, 100), max), (2560, 120));
        assert_eq!(clamp_capture((160, 120), max), (160, 120));
        // degenerate work area never pushes below the minimum
        assert_eq!(clamp_capture((500, 500), (0, 0)), (160, 120));
    }

    #[test]
    fn window_size_adds_invisible_borders() {
        // PC-Tim GDI fixture: window 1296x759, visible frame 1294x752 (borders 2x7)
        assert_eq!(
            window_size_for_capture((900, 600), (1296, 759), (1294, 752)),
            (902, 607)
        );
        // no borders (Win10 style / maximised)
        assert_eq!(
            window_size_for_capture((900, 600), (900, 600), (900, 600)),
            (900, 600)
        );
        // frame larger than window (transient): never shrink below the capture size
        assert_eq!(
            window_size_for_capture((900, 600), (800, 500), (810, 510)),
            (900, 600)
        );
    }

    #[test]
    fn slot_is_latest_wins_and_paced() {
        let mut s = ResizeSlot::new();
        assert_eq!(s.take_due(0), None);
        assert!(!s.push(300, 200));
        assert!(s.push(400, 300));
        assert!(s.push(500, 400));
        assert_eq!(s.take_due(1000), Some((500, 400)));
        assert!(!s.has_pending());
        s.push(600, 500);
        assert_eq!(s.take_due(1010), None, "30 ms pacing");
        s.push(700, 600);
        assert_eq!(s.take_due(1029), None);
        assert_eq!(s.take_due(1030), Some((700, 600)));
        assert_eq!(s.take_due(5000), None);
    }
}

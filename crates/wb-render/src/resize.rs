//! User-resize semantics of the PiP (`01 §7`): constant zoom, throttled `ResizeRequest`s, and the
//! hold-off that keeps an incoming `Frame::Resize` from moving the window mid-drag. Pure: callers
//! pass `now`.

use std::time::{Duration, Instant};

use crate::layout::letterbox;

/// At most one request per this interval while the user is resizing.
pub const RESIZE_REQ_INTERVAL: Duration = Duration::from_millis(50);
/// The final request goes out this long after the last resize event.
pub const RESIZE_FINAL_DELAY: Duration = Duration::from_millis(150);
/// A `Frame::Resize` must not resize the window within this long of a user resize.
pub const FRAME_RESIZE_HOLDOFF: Duration = Duration::from_secs(1);
/// After a press on a resize zone the next window resizes count as the user's for this long
/// (Wayland/Windows swallow the release of an interactive resize); each resize extends it.
pub const ARM_WINDOW: Duration = Duration::from_secs(15);
const ARM_EXTEND: Duration = Duration::from_secs(2);

/// Source capture size that keeps `zoom` (picture px per source px) for a new picture size.
pub fn desired_source_size(picture: (u32, u32), zoom: f64) -> (u32, u32) {
    let z = if zoom.is_finite() && zoom > 0.0 {
        zoom
    } else {
        1.0
    };
    let d = |v: u32| ((f64::from(v) / z).round() as u32).max(1);
    (d(picture.0), d(picture.1))
}

/// Zoom of `src` shown in `picture` (letterbox scale): picture px per source px.
pub fn zoom_of(picture: (u32, u32), src: (u32, u32)) -> f64 {
    let (_, _, lw, _) = letterbox(picture.0, picture.1, src.0, src.1);
    f64::from(lw) / f64::from(src.0.max(1))
}

#[derive(Debug, Default)]
pub struct ResizeTracker {
    /// Window resizes count as the user's until this instant (set by a press on a zone or the
    /// debug `pip-resize`).
    armed_until: Option<Instant>,
    /// Inside a resize session: zoom fixed at its start.
    zoom: Option<f64>,
    /// Newest desired size not yet sent.
    pending: Option<(u32, u32)>,
    /// Last size sent (starts as the source size: no request for "unchanged").
    last_value: Option<(u32, u32)>,
    last_sent: Option<Instant>,
    last_event: Option<Instant>,
    hold_until: Option<Instant>,
}

impl ResizeTracker {
    /// The user pressed a resize zone (or the debug command starts one): resizes from now on are
    /// the user's.
    pub fn arm(&mut self, now: Instant) {
        self.armed_until = Some(now + ARM_WINDOW);
        self.hold_until = Some(now + FRAME_RESIZE_HOLDOFF);
    }

    pub fn is_armed(&self, now: Instant) -> bool {
        self.armed_until.is_some_and(|t| now < t)
    }

    /// A window resize event. `prev` and `now_picture` are the picture sizes before/after (px),
    /// `src` the current source size. Ignored unless armed. The first event of a session fixes the
    /// zoom from `prev`.
    pub fn on_resized(
        &mut self,
        now: Instant,
        prev: (u32, u32),
        now_picture: (u32, u32),
        src: (u32, u32),
    ) {
        if !self.is_armed(now) || now_picture.0 == 0 || now_picture.1 == 0 {
            return;
        }
        let zoom = *self.zoom.get_or_insert_with(|| {
            self.last_value = Some(src);
            zoom_of(prev, src)
        });
        self.pending = Some(desired_source_size(now_picture, zoom));
        self.last_event = Some(now);
        self.hold_until = Some(now + FRAME_RESIZE_HOLDOFF);
        self.armed_until = Some(self.armed_until.unwrap_or(now).max(now + ARM_EXTEND));
    }

    /// Is a user resize session running (events seen, final request not yet sent)?
    pub fn active(&self) -> bool {
        self.zoom.is_some()
    }

    /// Must an incoming `Frame::Resize` leave the window alone?
    pub fn holding_off(&self, now: Instant) -> bool {
        self.hold_until.is_some_and(|t| now < t)
    }

    /// The request due now, if any (`(width, height)` source px). Call after events and when
    /// [`Self::deadline`] has passed.
    pub fn poll(&mut self, now: Instant) -> Option<(u32, u32)> {
        let last_event = self.last_event?;
        self.zoom?;
        let final_due = now >= last_event + RESIZE_FINAL_DELAY;
        let throttle_ok = self
            .last_sent
            .is_none_or(|t| now.saturating_duration_since(t) >= RESIZE_REQ_INTERVAL);
        let mut out = None;
        if let Some(p) = self.pending
            && (throttle_ok || final_due)
        {
            self.pending = None;
            if Some(p) != self.last_value {
                self.last_value = Some(p);
                self.last_sent = Some(now);
                out = Some(p);
            }
        }
        if final_due {
            // Session over: the next resize measures its zoom afresh.
            self.zoom = None;
            self.pending = None;
            self.last_value = None;
            self.last_event = None;
        }
        out
    }

    /// When [`Self::poll`] next has something to do (`None`: idle).
    pub fn deadline(&self) -> Option<Instant> {
        self.zoom?;
        let final_at = self.last_event? + RESIZE_FINAL_DELAY;
        match (self.pending, self.last_sent) {
            (Some(_), Some(t)) => Some((t + RESIZE_REQ_INTERVAL).min(final_at)),
            _ => Some(final_at),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(t: Instant, n: u64) -> Instant {
        t + Duration::from_millis(n)
    }

    #[test]
    fn zoom_stays_constant_across_a_resize() {
        // 1280x720 source shown 1:1; user drags to 640x360 / 960x600 / 2560x1440.
        let z = zoom_of((1280, 720), (1280, 720));
        assert!((z - 1.0).abs() < 1e-9);
        assert_eq!(desired_source_size((640, 360), z), (640, 360));
        assert_eq!(desired_source_size((960, 600), z), (960, 600));
        // 50 % zoom: the capture is twice the picture.
        let z = zoom_of((640, 360), (1280, 720));
        assert!((z - 0.5).abs() < 1e-9);
        assert_eq!(desired_source_size((800, 500), z), (1600, 1000));
        // 150 %.
        let z = zoom_of((1920, 1080), (1280, 720));
        assert_eq!(desired_source_size((1500, 900), z), (1000, 600));
        // Letterboxed start: zoom is the letterbox scale (width-limited here).
        let z = zoom_of((1000, 1000), (1000, 500));
        assert!((z - 1.0).abs() < 1e-9);
        assert_eq!(desired_source_size((1000, 800), z), (1000, 800));
        // Never zero.
        assert_eq!(desired_source_size((1, 1), 100.0), (1, 1));
    }

    #[test]
    fn ignored_until_armed() {
        let t = Instant::now();
        let mut r = ResizeTracker::default();
        r.on_resized(t, (1280, 720), (1000, 700), (1280, 720));
        assert!(!r.active() && r.poll(ms(t, 500)).is_none() && r.deadline().is_none());
        assert!(!r.holding_off(t));
    }

    #[test]
    fn leading_edge_then_throttled_then_final() {
        let t = Instant::now();
        let mut r = ResizeTracker::default();
        r.arm(t);
        let src = (1280, 720);
        // First event: goes out at once (nothing sent before).
        r.on_resized(t, (1280, 720), (1200, 700), src);
        assert_eq!(r.poll(t), Some((1200, 700)));
        // Events every 10 ms: nothing before the 50 ms throttle expires.
        r.on_resized(ms(t, 10), (1200, 700), (1100, 650), src);
        assert_eq!(r.poll(ms(t, 10)), None);
        r.on_resized(ms(t, 20), (1100, 650), (1000, 600), src);
        assert_eq!(r.poll(ms(t, 49)), None);
        assert_eq!(r.deadline(), Some(ms(t, 50)));
        // Throttle opens: only the newest value is sent.
        assert_eq!(r.poll(ms(t, 50)), Some((1000, 600)));
        r.on_resized(ms(t, 60), (1000, 600), (900, 500), src);
        assert_eq!(r.poll(ms(t, 60)), None);
        // At most one per 50 ms across a long drag.
        let mut sent = 1 + 1;
        let mut now = ms(t, 60);
        for i in 0..20u32 {
            now = ms(now, 10);
            r.on_resized(now, (900, 500), (900 - i, 500), src);
            if r.poll(now).is_some() {
                sent += 1;
            }
        }
        assert!(sent <= 2 + 4, "sent {sent} in ~260 ms");
        // The final one: 150 ms after the last event, carrying the last size, exactly once.
        let last = now;
        r.on_resized(last, (881, 500), (700, 400), src);
        let mut got = None;
        for d in [0, 49, 50, 100, 149, 150] {
            if let Some(x) = r.poll(ms(last, d)) {
                assert!(got.is_none(), "sent twice");
                got = Some(x);
            }
        }
        assert_eq!(got, Some((700, 400)));
        assert!(!r.active());
        assert_eq!(r.poll(ms(last, 400)), None);
        assert_eq!(r.deadline(), None);
    }

    #[test]
    fn final_request_is_not_duplicated() {
        let t = Instant::now();
        let mut r = ResizeTracker::default();
        r.arm(t);
        r.on_resized(t, (1280, 720), (1000, 600), (1280, 720));
        assert_eq!(r.poll(t), Some((1000, 600)));
        // No further event: nothing new at the final tick.
        assert_eq!(r.poll(ms(t, 150)), None);
        assert!(!r.active());
    }

    #[test]
    fn unchanged_size_sends_nothing_and_a_new_session_remeasures() {
        let t = Instant::now();
        let mut r = ResizeTracker::default();
        r.arm(t);
        r.on_resized(t, (1280, 720), (1280, 720), (1280, 720));
        assert_eq!(r.poll(ms(t, 150)), None);
        // Second drag after the origin delivered 640x360 at zoom 1: starts from the new state.
        r.on_resized(ms(t, 400), (640, 360), (320, 180), (640, 360));
        assert_eq!(r.poll(ms(t, 400)), Some((320, 180)));
    }

    #[test]
    fn constant_zoom_through_a_drag_even_when_the_source_changes_midway() {
        let t = Instant::now();
        let mut r = ResizeTracker::default();
        r.arm(t);
        // Start: 640x360 picture of a 1280x720 source (zoom 0.5).
        r.on_resized(t, (640, 360), (700, 400), (1280, 720));
        assert_eq!(r.poll(t), Some((1400, 800)));
        // The origin already answered with 1400x800; the zoom must not be re-derived.
        r.on_resized(ms(t, 60), (700, 400), (800, 450), (1400, 800));
        assert_eq!(r.poll(ms(t, 60)), Some((1600, 900)));
    }

    #[test]
    fn frame_resize_holdoff_covers_the_drag_and_one_second_after() {
        let t = Instant::now();
        let mut r = ResizeTracker::default();
        assert!(!r.holding_off(t));
        r.arm(t);
        assert!(r.holding_off(ms(t, 900)));
        r.on_resized(ms(t, 2000), (1000, 600), (900, 500), (1000, 600));
        assert!(r.holding_off(ms(t, 2999)));
        assert!(!r.holding_off(ms(t, 3000)));
    }

    #[test]
    fn arming_expires() {
        let t = Instant::now();
        let mut r = ResizeTracker::default();
        r.arm(t);
        assert!(r.is_armed(ms(t, 14_999)));
        assert!(!r.is_armed(ms(t, 15_000)));
    }
}

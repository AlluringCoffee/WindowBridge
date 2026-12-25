//! Backend-independent fixture state: what to render, and when.

use std::time::{Duration, Instant};

use crate::barcode;
use crate::canvas::{Canvas, Rect};
use crate::inputlog::now_us;
use crate::pattern;

/// Caret blink half-period.
pub const CARET_PERIOD: Duration = Duration::from_millis(530);
/// Frame rate of `--video`.
pub const VIDEO_FPS: u32 = 60;

/// Rendering mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Render once, never repaint on its own.
    Static,
    /// Static content plus a blinking caret.
    Caret,
    /// Moving gradient at the given frame rate.
    Animate(u32),
    /// Full-canvas noise at 60 fps.
    Video,
}

impl Mode {
    /// Mode name used in the ready line and default title.
    pub fn name(self) -> &'static str {
        match self {
            Mode::Static => "static",
            Mode::Caret => "caret",
            Mode::Animate(_) => "animate",
            Mode::Video => "video",
        }
    }

    /// Frame rate for modes that re-render continuously.
    pub fn fps(self) -> Option<u32> {
        match self {
            Mode::Animate(f) => Some(f.max(1)),
            Mode::Video => Some(VIDEO_FPS),
            Mode::Static | Mode::Caret => None,
        }
    }
}

/// Pattern state and canvas.
pub struct Fixture {
    pub canvas: Canvas,
    pub mode: Mode,
    pub barcode: bool,
    /// Overlay the flat colour patches (`--patches`) after rendering.
    pub patches: bool,
    /// Times the pattern was re-rendered into the canvas (caret toggles do not count).
    pub frames_rendered: u64,
    frame: u64,
    caret_on: bool,
}

impl Fixture {
    pub fn new(width: u32, height: u32, mode: Mode, barcode: bool) -> Self {
        Self {
            canvas: Canvas::new(width, height),
            mode,
            barcode,
            patches: false,
            frames_rendered: 0,
            frame: 0,
            caret_on: false,
        }
    }

    /// Re-render the whole pattern for the current frame, then advance the frame counter.
    pub fn render(&mut self) {
        match self.mode {
            Mode::Static => pattern::draw_static(&mut self.canvas),
            Mode::Caret => {
                pattern::draw_static(&mut self.canvas);
                pattern::draw_caret(&mut self.canvas, self.caret_on);
            }
            Mode::Animate(_) => pattern::draw_animate(&mut self.canvas, self.frame),
            Mode::Video => pattern::draw_video(&mut self.canvas, self.frame),
        }
        if self.patches {
            pattern::draw_patches(&mut self.canvas);
        }
        if self.barcode {
            barcode::encode(
                &mut self.canvas,
                barcode::QUIET_PX as i32,
                barcode::QUIET_PX as i32,
                barcode::DEFAULT_BLOCK_PX,
                [self.frame, now_us()],
            );
        }
        self.frames_rendered += 1;
        if self.mode.fps().is_some() {
            self.frame += 1;
        }
    }

    /// Toggle the caret and return the rectangle that changed.
    pub fn toggle_caret(&mut self) -> Rect {
        self.caret_on = !self.caret_on;
        pattern::draw_caret(&mut self.canvas, self.caret_on);
        pattern::caret_rect()
    }
}

/// Which deadlines have elapsed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Due {
    pub frame: bool,
    pub caret: bool,
    pub exit: bool,
}

/// Deadline scheduler shared by both backends. Deadlines are anchored to the start time, so
/// frame pacing does not drift; if the consumer falls behind, missed frames coalesce.
pub struct Schedule {
    frame_period: Option<Duration>,
    next_frame: Option<Instant>,
    next_caret: Option<Instant>,
    exit_at: Option<Instant>,
    /// Once reached, frame ticks stop for good (the last frame stays on screen).
    frames_until: Option<Instant>,
}

impl Schedule {
    pub fn new(
        start: Instant,
        fps: Option<u32>,
        caret: bool,
        exit_after: Option<Duration>,
    ) -> Self {
        let frame_period = fps.map(|f| Duration::from_secs_f64(1.0 / f64::from(f.max(1))));
        Self {
            frame_period,
            next_frame: frame_period.map(|p| start + p),
            next_caret: caret.then_some(start + CARET_PERIOD),
            exit_at: exit_after.map(|d| start + d),
            frames_until: None,
        }
    }

    /// Stop reporting frame ticks `limit` after `start`; caret and exit deadlines are unaffected.
    #[must_use]
    pub fn with_frame_limit(mut self, start: Instant, limit: Option<Duration>) -> Self {
        self.frames_until = limit.map(|d| start + d);
        self
    }

    /// Earliest pending deadline, if any.
    pub fn next_deadline(&self) -> Option<Instant> {
        [self.next_frame, self.next_caret, self.exit_at]
            .into_iter()
            .flatten()
            .min()
    }

    /// Report and consume every deadline at or before `now`.
    pub fn due(&mut self, now: Instant) -> Due {
        let mut d = Due::default();
        if self.frames_until.is_some_and(|t| now >= t) {
            self.next_frame = None;
        }
        if let (Some(next), Some(p)) = (self.next_frame.as_mut(), self.frame_period)
            && *next <= now
        {
            d.frame = true;
            while *next <= now {
                *next += p;
            }
        }
        if let Some(next) = self.next_caret.as_mut()
            && *next <= now
        {
            d.caret = true;
            while *next <= now {
                *next += CARET_PERIOD;
            }
        }
        if self.exit_at.is_some_and(|t| t <= now) {
            d.exit = true;
        }
        d
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::barcode::decode;

    #[test]
    fn static_renders_once_per_call_and_counts() {
        let mut f = Fixture::new(640, 360, Mode::Static, false);
        f.render();
        let first = f.canvas.clone();
        assert_eq!(f.frames_rendered, 1);
        f.render();
        assert_eq!(f.canvas, first);
    }

    #[test]
    fn barcode_carries_frame_counter_and_time() {
        let mut f = Fixture::new(640, 360, Mode::Animate(60), true);
        f.render();
        f.render();
        let w = decode(&f.canvas.pixels, 640, 4, 4, 4).unwrap();
        assert_eq!(w[0], 1);
        assert!(w[1] > 1_600_000_000_000_000);
    }

    #[test]
    fn caret_toggle_changes_only_caret() {
        let mut f = Fixture::new(1280, 720, Mode::Caret, false);
        f.render();
        let before = f.canvas.clone();
        let r = f.toggle_caret();
        assert_ne!(f.canvas, before);
        f.canvas.fill(r, 0);
        let mut b2 = before;
        b2.fill(r, 0);
        assert_eq!(f.canvas, b2);
    }

    #[test]
    fn schedule_paces_and_exits() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0, Some(10), true, Some(Duration::from_secs(1)));
        assert_eq!(s.next_deadline(), Some(t0 + Duration::from_millis(100)));
        let d = s.due(t0 + Duration::from_millis(100));
        assert_eq!(
            d,
            Due {
                frame: true,
                caret: false,
                exit: false
            }
        );
        let d = s.due(t0 + Duration::from_millis(540));
        assert!(d.frame && d.caret && !d.exit);
        assert_eq!(s.next_deadline(), Some(t0 + Duration::from_millis(600)));
        assert!(s.due(t0 + Duration::from_secs(1)).exit);
        let mut none = Schedule::new(t0, None, false, None);
        assert_eq!(none.next_deadline(), None);
        assert_eq!(none.due(t0 + Duration::from_secs(99)), Due::default());
    }

    #[test]
    fn frame_limit_stops_frames_only() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut s = Schedule::new(t0, Some(10), true, Some(Duration::from_secs(2)))
            .with_frame_limit(t0, Some(ms(500)));
        assert!(s.due(t0 + ms(400)).frame);
        // At the limit, no further frame is reported even though one was due.
        let d = s.due(t0 + ms(540));
        assert!(!d.frame && d.caret && !d.exit);
        // Only the caret deadline remains.
        assert_eq!(s.next_deadline(), Some(t0 + ms(1060)));
        assert!(!s.due(t0 + ms(1100)).frame);
        let d = s.due(t0 + Duration::from_secs(2));
        assert!(!d.frame && d.exit);
        // Frames-only schedule goes idle after the limit.
        let mut f = Schedule::new(t0, Some(10), false, None).with_frame_limit(t0, Some(ms(250)));
        assert!(f.due(t0 + ms(200)).frame);
        assert!(!f.due(t0 + ms(300)).frame);
        assert_eq!(f.next_deadline(), None);
    }
}

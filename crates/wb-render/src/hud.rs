//! Title bar (HUD) content, colours and the repaint throttle (`03 §5`).

use std::time::{Duration, Instant};

use wb_proto::msg::Os;

/// Dynamic part of the HUD. Compared by value: identical text never triggers a repaint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HudState {
    /// `FROZEN`, `LIVE 60 fps`, `MOTION`, `DISCONNECTED`, ...
    pub state_label: String,
    /// `0 KB/s`, `1.2 MB/s`, ...
    pub rate_text: String,
    /// `Some(reason)` for a view-only lease: the title bar shows a `VIEW-ONLY (reason)` badge.
    pub view_only: Option<String>,
}

impl HudState {
    /// State label with the view-only prefix, as in the status `badge`.
    pub fn full_label(&self) -> String {
        match &self.view_only {
            Some(r) => format!("VIEW-ONLY ({r}) \u{00B7} {}", self.state_label),
            None => self.state_label.clone(),
        }
    }
}

/// Minimum spacing between HUD repaints (<= 2 Hz).
pub const HUD_MIN_INTERVAL: Duration = Duration::from_millis(500);

/// Full pill text: `⚡ <origin> • <process> | <state_label> · <rate_text>`.
pub fn pill_text(origin: &str, process: &str, hud: &HudState) -> String {
    format!(
        "\u{26A1} {origin} \u{2022} {process} | {} \u{00B7} {}",
        hud.full_label(),
        hud.rate_text
    )
}

/// Per-device accent: Windows `#00F0FF`, Linux `#00FF9D` (macOS: neutral light grey).
pub const fn accent_rgb(os: Os) -> [u8; 3] {
    match os {
        Os::Windows => [0x00, 0xF0, 0xFF],
        Os::Linux => [0x00, 0xFF, 0x9D],
        Os::MacOs => [0xD0, 0xD0, 0xD0],
    }
}

/// Title bar background (RGB) and alpha.
pub const PILL_BG_RGB: [u8; 3] = [10, 12, 16];
pub const PILL_ALPHA_HOVER: u8 = 235;
/// Body text colour.
pub const TEXT_RGB: [u8; 3] = [0xEC, 0xEF, 0xF3];

fn lin(c: u8) -> f64 {
    let c = f64::from(c) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn luminance(rgb: [u8; 3]) -> f64 {
    0.2126 * lin(rgb[0]) + 0.7152 * lin(rgb[1]) + 0.0722 * lin(rgb[2])
}

/// WCAG contrast ratio between two opaque colours.
pub fn contrast_ratio(a: [u8; 3], b: [u8; 3]) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Alpha-composite `fg` (alpha `a`) over an opaque `bg`.
pub fn over(fg: [u8; 3], a: u8, bg: [u8; 3]) -> [u8; 3] {
    let a = f64::from(a) / 255.0;
    let mix = |f: u8, b: u8| (f64::from(f) * a + f64::from(b) * (1.0 - a)).round() as u8;
    [mix(fg[0], bg[0]), mix(fg[1], bg[1]), mix(fg[2], bg[2])]
}

/// Tracks what the HUD currently shows and rate-limits repaints to <= 2 Hz.
///
/// No timers of its own: [`HudTracker::deadline`] tells the event loop when to wake (only while a
/// change is waiting), so an unchanged HUD costs nothing.
#[derive(Debug)]
pub struct HudTracker {
    shown: HudState,
    pending: Option<HudState>,
    last_apply: Option<Instant>,
    min_interval: Duration,
}

impl HudTracker {
    pub fn new(initial: HudState) -> Self {
        Self {
            shown: initial,
            pending: None,
            last_apply: None,
            min_interval: HUD_MIN_INTERVAL,
        }
    }

    pub fn shown(&self) -> &HudState {
        &self.shown
    }

    /// Offer new HUD content. Returns `true` if the displayed text changed now (repaint needed).
    /// A change inside the rate limit is parked and applied by [`Self::poll`].
    pub fn set(&mut self, now: Instant, hud: HudState) -> bool {
        if hud == self.shown {
            self.pending = None;
            return false;
        }
        if self.pending.as_ref() == Some(&hud) {
            return false;
        }
        let due = self
            .last_apply
            .is_none_or(|t| now.saturating_duration_since(t) >= self.min_interval);
        if due {
            self.shown = hud;
            self.pending = None;
            self.last_apply = Some(now);
            true
        } else {
            self.pending = Some(hud);
            false
        }
    }

    /// Show `hud` immediately, bypassing the rate limit (state changes that must not wait, e.g.
    /// `DISCONNECTED`). Any parked change is dropped.
    pub fn force(&mut self, now: Instant, hud: HudState) {
        self.shown = hud;
        self.pending = None;
        self.last_apply = Some(now);
    }

    /// Apply a parked change if the rate limit has elapsed. Returns `true` if the text changed.
    pub fn poll(&mut self, now: Instant) -> bool {
        let due = self
            .last_apply
            .is_none_or(|t| now.saturating_duration_since(t) >= self.min_interval);
        if !due {
            return false;
        }
        match self.pending.take() {
            Some(p) => {
                self.shown = p;
                self.last_apply = Some(now);
                true
            }
            None => false,
        }
    }

    /// When a parked change becomes due; `None` when nothing is waiting.
    pub fn deadline(&self) -> Option<Instant> {
        self.pending.as_ref()?;
        self.last_apply.map(|t| t + self.min_interval)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hud(s: &str, r: &str) -> HudState {
        HudState {
            state_label: s.into(),
            rate_text: r.into(),
            view_only: None,
        }
    }

    #[test]
    fn text_format() {
        assert_eq!(
            pill_text("PC-Tim", "chrome.exe", &hud("FROZEN", "0 KB/s")),
            "\u{26A1} PC-Tim \u{2022} chrome.exe | FROZEN \u{00B7} 0 KB/s"
        );
    }

    #[test]
    fn identical_text_never_repaints() {
        let t0 = Instant::now();
        let mut t = HudTracker::new(hud("FROZEN", "0 KB/s"));
        assert!(!t.set(t0, hud("FROZEN", "0 KB/s")));
        assert!(t.deadline().is_none());
        assert!(t.set(t0, hud("LIVE 60 fps", "1.2 MB/s")));
        assert!(!t.set(t0 + Duration::from_secs(5), hud("LIVE 60 fps", "1.2 MB/s")));
    }

    #[test]
    fn changes_are_rate_limited_to_2hz() {
        let t0 = Instant::now();
        let mut t = HudTracker::new(hud("FROZEN", "0 KB/s"));
        assert!(t.set(t0, hud("LIVE 1 fps", "1 KB/s")));
        // 100 ms later: parked, not shown.
        let t1 = t0 + Duration::from_millis(100);
        assert!(!t.set(t1, hud("LIVE 2 fps", "2 KB/s")));
        assert_eq!(t.shown().state_label, "LIVE 1 fps");
        assert_eq!(t.deadline(), Some(t0 + HUD_MIN_INTERVAL));
        // Newer parked value replaces the older one.
        assert!(!t.set(t1, hud("LIVE 3 fps", "3 KB/s")));
        assert!(!t.poll(t0 + Duration::from_millis(499)));
        assert!(t.poll(t0 + HUD_MIN_INTERVAL));
        assert_eq!(t.shown().state_label, "LIVE 3 fps");
        assert!(t.deadline().is_none());
    }

    #[test]
    fn force_bypasses_the_rate_limit_and_drops_parked_changes() {
        let t0 = Instant::now();
        let mut t = HudTracker::new(hud("FROZEN", "0 KB/s"));
        assert!(t.set(t0, hud("LIVE 1 fps", "1 KB/s")));
        assert!(!t.set(t0, hud("LIVE 2 fps", "2 KB/s")));
        t.force(t0, hud("DISCONNECTED", "0 KB/s"));
        assert_eq!(t.shown().state_label, "DISCONNECTED");
        assert!(t.deadline().is_none());
        assert!(!t.poll(t0 + HUD_MIN_INTERVAL));
    }

    #[test]
    fn reverting_to_shown_text_cancels_pending() {
        let t0 = Instant::now();
        let mut t = HudTracker::new(hud("A", "a"));
        assert!(t.set(t0, hud("B", "b")));
        assert!(!t.set(t0, hud("C", "c")));
        assert!(!t.set(t0, hud("B", "b")));
        assert!(t.deadline().is_none());
    }

    #[test]
    fn contrast_meets_4_5_on_worst_case_backdrops() {
        for os in [Os::Windows, Os::Linux, Os::MacOs] {
            for alpha in [PILL_ALPHA_HOVER] {
                for backdrop in [[255, 255, 255], [0, 0, 0], [128, 128, 128]] {
                    let bg = over(PILL_BG_RGB, alpha, backdrop);
                    assert!(contrast_ratio(accent_rgb(os), bg) >= 4.5);
                    assert!(contrast_ratio(TEXT_RGB, bg) >= 4.5);
                }
            }
        }
    }
}

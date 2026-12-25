//! Per-lease Freeze-Frame codec state machine (`01 §6` stage 3). Pure: time is passed in.

use crate::dirty::DirtySet;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CodecState {
    Frozen = 0,
    Delta = 1,
    Motion = 2,
}

impl CodecState {
    pub fn as_str(self) -> &'static str {
        match self {
            CodecState::Frozen => "FROZEN",
            CodecState::Delta => "DELTA",
            CodecState::Motion => "MOTION",
        }
    }

    /// Inverse of `state as u8` (unknown values read as `Frozen`); for atomics holding a state.
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => CodecState::Delta,
            2 => CodecState::Motion,
            _ => CodecState::Frozen,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CodecTuning {
    /// Changed-tile fraction above which a frame counts as "big" (strictly greater).
    pub motion_fraction: f32,
    /// Consecutive big frames needed to enter MOTION.
    pub motion_frames: u32,
    /// Quiet time before DELTA -> FROZEN / MOTION -> SETTLE.
    pub settle: Duration,
    /// Max tile payload bytes per `budget_window` (reported via `on_bytes_sent`) before MOTION.
    pub tile_bytes_per_s_budget: u64,
    /// Sliding window for the byte budget.
    pub budget_window: Duration,
    /// Whether MOTION sends lossy tiles. Until M7 (video) this is false: MOTION sends LZ4
    /// tiles, but taint is tracked regardless so the settle path is exercised.
    pub motion_lossy: bool,
}

impl Default for CodecTuning {
    fn default() -> Self {
        Self {
            motion_fraction: 0.30,
            motion_frames: 3,
            settle: Duration::from_millis(300),
            tile_bytes_per_s_budget: 40 * 1024 * 1024,
            budget_window: Duration::from_secs(1),
            motion_lossy: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Nothing to send.
    None,
    /// Send these tiles (the sender encodes the newest pixels for them).
    SendTiles { tiles: DirtySet, lossy: bool },
    /// Quiet after MOTION: resend every tainted tile losslessly, then the lease is FROZEN.
    Settle { resend: DirtySet },
}

#[derive(Debug)]
pub struct CodecMachine {
    tuning: CodecTuning,
    state: CodecState,
    /// Time of the last frame that carried a change.
    last_change: Option<Instant>,
    big_frames: u32,
    tainted: DirtySet,
    sent: VecDeque<(Instant, u64)>,
    sent_sum: u64,
}

impl CodecMachine {
    pub fn new(tuning: CodecTuning) -> Self {
        Self {
            tuning,
            state: CodecState::Frozen,
            last_change: None,
            big_frames: 0,
            tainted: DirtySet::default(),
            sent: VecDeque::new(),
            sent_sum: 0,
        }
    }

    pub fn state(&self) -> CodecState {
        self.state
    }

    pub fn tuning(&self) -> &CodecTuning {
        &self.tuning
    }

    /// M7: whether MOTION currently goes as lossy video (true only while video is available for
    /// the lease; a failed encoder turns it off until the episode ends).
    pub fn set_motion_lossy(&mut self, lossy: bool) {
        self.tuning.motion_lossy = lossy;
    }

    /// Tiles sent in MOTION that still need a lossless resend.
    pub fn tainted(&self) -> &DirtySet {
        &self.tainted
    }

    /// A frame arrived with `dirty` changed tiles (from the differ). An empty set means the
    /// frame was dropped: no state change, no bytes.
    pub fn on_frame(&mut self, now: Instant, dirty: &DirtySet) -> Action {
        if dirty.is_empty() {
            return Action::None;
        }
        self.last_change = Some(now);

        if dirty.fraction() > self.tuning.motion_fraction {
            self.big_frames += 1;
        } else {
            self.big_frames = 0;
        }
        if self.state == CodecState::Frozen {
            self.state = CodecState::Delta;
        }
        if self.state == CodecState::Delta && self.big_frames >= self.tuning.motion_frames {
            self.state = CodecState::Motion;
        }

        if self.state == CodecState::Motion {
            self.tainted.union_with(dirty);
            Action::SendTiles {
                tiles: dirty.clone(),
                lossy: self.tuning.motion_lossy,
            }
        } else {
            Action::SendTiles {
                tiles: dirty.clone(),
                lossy: false,
            }
        }
    }

    /// Report tile payload bytes handed to the transport. Exceeding the budget inside the
    /// window moves DELTA -> MOTION immediately (ignored while FROZEN/MOTION).
    pub fn on_bytes_sent(&mut self, now: Instant, bytes: u64) {
        self.prune_sent(now);
        self.sent.push_back((now, bytes));
        self.sent_sum += bytes;
        if self.state == CodecState::Delta && self.sent_sum > self.tuning.tile_bytes_per_s_budget {
            self.state = CodecState::Motion;
        }
    }

    fn prune_sent(&mut self, now: Instant) {
        while let Some(&(t, b)) = self.sent.front() {
            if now.saturating_duration_since(t) >= self.tuning.budget_window {
                self.sent.pop_front();
                self.sent_sum -= b;
            } else {
                break;
            }
        }
    }

    /// Call when `next_deadline()` has passed. `Some(Action::Settle{..})` after MOTION;
    /// `Some(Action::None)` when DELTA quietly froze (state changed, nothing to send);
    /// `None` when nothing happened (FROZEN, or the deadline has not been reached).
    pub fn on_timer(&mut self, now: Instant) -> Option<Action> {
        let due = self.next_deadline()?;
        if now < due {
            return None;
        }
        let was = self.state;
        self.state = CodecState::Frozen;
        self.big_frames = 0;
        self.last_change = None;
        self.sent.clear();
        self.sent_sum = 0;
        Some(match was {
            CodecState::Motion => {
                let resend = std::mem::take(&mut self.tainted);
                Action::Settle { resend }
            }
            _ => Action::None,
        })
    }

    /// When `on_timer` should next be called. **`None` while FROZEN: no idle timers.**
    pub fn next_deadline(&self) -> Option<Instant> {
        match self.state {
            CodecState::Frozen => None,
            _ => self.last_change.map(|t| t + self.tuning.settle),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// 10x10 grid = 100 tiles: `n` dirty tiles starting at index `from`.
    fn tiles(from: usize, n: usize) -> DirtySet {
        let mut d = DirtySet::new(10, 10);
        for i in from..from + n {
            d.insert((i % 10) as u16, (i / 10) as u16);
        }
        d
    }

    fn small() -> DirtySet {
        tiles(0, 2)
    }
    fn big() -> DirtySet {
        tiles(0, 50)
    }

    fn machine() -> (CodecMachine, Instant) {
        (CodecMachine::new(CodecTuning::default()), Instant::now())
    }

    fn sends(a: &Action) -> Option<usize> {
        match a {
            Action::SendTiles { tiles, .. } => Some(tiles.len()),
            _ => None,
        }
    }

    #[test]
    fn frozen_initial_no_deadline_and_empty_frames_ignored() {
        let (mut m, t0) = machine();
        assert_eq!(m.state(), CodecState::Frozen);
        assert_eq!(m.next_deadline(), None);
        assert_eq!(m.on_frame(t0, &DirtySet::new(10, 10)), Action::None);
        assert_eq!(m.state(), CodecState::Frozen);
        assert_eq!(m.next_deadline(), None);
        assert_eq!(m.on_timer(t0 + 10_000 * MS), None);
    }

    #[test]
    fn frozen_to_delta_on_any_change() {
        let (mut m, t0) = machine();
        let a = m.on_frame(t0, &tiles(0, 1));
        assert_eq!(
            a,
            Action::SendTiles {
                tiles: tiles(0, 1),
                lossy: false
            }
        );
        assert_eq!(m.state(), CodecState::Delta);
        assert_eq!(m.next_deadline(), Some(t0 + 300 * MS));
    }

    #[test]
    fn delta_stays_delta_at_or_below_30_percent() {
        let (mut m, t0) = machine();
        for i in 0..10u32 {
            // exactly 30 % is not "over" 30 %
            let a = m.on_frame(t0 + i * 10 * MS, &tiles(0, 30));
            assert_eq!(sends(&a), Some(30));
            assert_eq!(m.state(), CodecState::Delta);
        }
        assert!(m.tainted().is_empty());
    }

    #[test]
    fn three_consecutive_big_frames_enter_motion() {
        let (mut m, t0) = machine();
        m.on_frame(t0, &big());
        assert_eq!(m.state(), CodecState::Delta);
        m.on_frame(t0 + 10 * MS, &big());
        assert_eq!(m.state(), CodecState::Delta);
        let a = m.on_frame(t0 + 20 * MS, &big());
        assert_eq!(m.state(), CodecState::Motion);
        assert_eq!(
            a,
            Action::SendTiles {
                tiles: big(),
                lossy: false
            }
        );
        assert_eq!(m.tainted(), &big(), "the entering frame is already tainted");
    }

    #[test]
    fn two_big_then_small_resets_count() {
        let (mut m, t0) = machine();
        m.on_frame(t0, &big());
        m.on_frame(t0 + 10 * MS, &big());
        m.on_frame(t0 + 20 * MS, &small());
        assert_eq!(m.state(), CodecState::Delta);
        m.on_frame(t0 + 30 * MS, &big());
        m.on_frame(t0 + 40 * MS, &big());
        assert_eq!(
            m.state(),
            CodecState::Delta,
            "count restarted after the small frame"
        );
        m.on_frame(t0 + 50 * MS, &big());
        assert_eq!(m.state(), CodecState::Motion);
    }

    #[test]
    fn byte_budget_overflow_enters_motion() {
        let tuning = CodecTuning {
            tile_bytes_per_s_budget: 1000,
            ..CodecTuning::default()
        };
        let mut m = CodecMachine::new(tuning);
        let t0 = Instant::now();
        m.on_frame(t0, &small());
        m.on_bytes_sent(t0, 600);
        assert_eq!(m.state(), CodecState::Delta);
        m.on_bytes_sent(t0 + 100 * MS, 400); // exactly at budget: not over
        assert_eq!(m.state(), CodecState::Delta);
        m.on_bytes_sent(t0 + 200 * MS, 1);
        assert_eq!(m.state(), CodecState::Motion);
        // frames sent in MOTION get tainted even when small
        m.on_frame(t0 + 210 * MS, &small());
        assert_eq!(m.tainted(), &small());
    }

    #[test]
    fn byte_budget_window_slides() {
        let tuning = CodecTuning {
            tile_bytes_per_s_budget: 1000,
            ..CodecTuning::default()
        };
        let mut m = CodecMachine::new(tuning);
        let t0 = Instant::now();
        m.on_frame(t0, &small());
        m.on_bytes_sent(t0, 900);
        m.on_bytes_sent(t0 + 1100 * MS, 900); // first sample aged out
        assert_eq!(m.state(), CodecState::Delta);
    }

    #[test]
    fn motion_quiet_300ms_settles_resending_taint_then_frozen() {
        let (mut m, t0) = machine();
        m.on_frame(t0, &big());
        m.on_frame(t0 + 10 * MS, &big());
        m.on_frame(t0 + 20 * MS, &big());
        m.on_frame(t0 + 30 * MS, &tiles(60, 5)); // small frame in MOTION: stays MOTION, tainted
        assert_eq!(m.state(), CodecState::Motion);
        let mut expect = big();
        expect.union_with(&tiles(60, 5));
        assert_eq!(m.tainted(), &expect);

        let due = m.next_deadline().unwrap();
        assert_eq!(due, t0 + 330 * MS);
        assert_eq!(m.on_timer(due - MS), None, "not yet");
        assert_eq!(m.state(), CodecState::Motion);
        let a = m.on_timer(due).unwrap();
        assert_eq!(a, Action::Settle { resend: expect });
        assert_eq!(m.state(), CodecState::Frozen);
        assert!(m.tainted().is_empty(), "taint cleared");
        assert_eq!(m.next_deadline(), None);
        assert_eq!(m.on_timer(due + 5000 * MS), None);
    }

    #[test]
    fn change_in_motion_pushes_deadline_out() {
        let (mut m, t0) = machine();
        for i in 0..3u32 {
            m.on_frame(t0 + i * 10 * MS, &big());
        }
        m.on_frame(t0 + 250 * MS, &small());
        assert_eq!(m.next_deadline(), Some(t0 + 550 * MS));
        assert_eq!(m.on_timer(t0 + 340 * MS), None);
        assert_eq!(m.state(), CodecState::Motion);
    }

    #[test]
    fn delta_quiet_300ms_freezes_without_resend() {
        let (mut m, t0) = machine();
        m.on_frame(t0, &small());
        m.on_frame(t0 + 50 * MS, &small());
        assert_eq!(m.next_deadline(), Some(t0 + 350 * MS));
        assert_eq!(m.on_timer(t0 + 349 * MS), None);
        assert_eq!(m.state(), CodecState::Delta);
        assert_eq!(m.on_timer(t0 + 350 * MS), Some(Action::None));
        assert_eq!(m.state(), CodecState::Frozen);
        assert_eq!(m.next_deadline(), None);
    }

    #[test]
    fn empty_frames_do_not_extend_deadline() {
        let (mut m, t0) = machine();
        m.on_frame(t0, &small());
        m.on_frame(t0 + 200 * MS, &DirtySet::new(10, 10));
        assert_eq!(m.next_deadline(), Some(t0 + 300 * MS));
    }

    #[test]
    fn frozen_again_after_settle_restarts_cleanly() {
        let (mut m, t0) = machine();
        for i in 0..3u32 {
            m.on_frame(t0 + i * 10 * MS, &big());
        }
        m.on_timer(t0 + 400 * MS);
        assert_eq!(m.state(), CodecState::Frozen);
        let a = m.on_frame(t0 + 500 * MS, &small());
        assert_eq!(sends(&a), Some(2));
        assert_eq!(m.state(), CodecState::Delta);
        assert!(m.tainted().is_empty());
    }

    #[test]
    fn motion_lossy_flag_is_honoured_and_taint_converges_bit_exact_set() {
        let tuning = CodecTuning {
            motion_lossy: true,
            ..CodecTuning::default()
        };
        let mut m = CodecMachine::new(tuning);
        let t0 = Instant::now();
        let mut last = Action::None;
        for i in 0..3u32 {
            last = m.on_frame(t0 + i * 10 * MS, &big());
        }
        assert_eq!(
            last,
            Action::SendTiles {
                tiles: big(),
                lossy: true
            }
        );
        let Some(Action::Settle { resend }) = m.on_timer(t0 + 400 * MS) else {
            panic!("expected settle")
        };
        assert_eq!(resend, big());
    }

    #[test]
    fn grid_resize_in_motion_replaces_taint() {
        let (mut m, t0) = machine();
        for i in 0..3u32 {
            m.on_frame(t0 + i * 10 * MS, &big());
        }
        let mut all = DirtySet::new(5, 5);
        for i in 0..25u16 {
            all.insert(i % 5, i / 5);
        }
        m.on_frame(t0 + 40 * MS, &all);
        assert_eq!(m.tainted(), &all);
    }
}

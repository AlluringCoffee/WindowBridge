//! NTP-style clock-offset estimator fed by `Heartbeat` / `HeartbeatAck` round trips (`05 §3`,
//! `docs/plans/M4.md`). Pure: all times are passed in (microseconds, each on its own clock).
//!
//! Naming: *local* is the clock of the side that sent the heartbeat, *remote* is the peer's clock.
//! For one round trip the sender records `t1` (local, when it sent the heartbeat) and `t4` (local,
//! when the ack arrived); the ack carries `t2` (remote, when the peer received the heartbeat).
//! The ack has no separate "remote send" time, so the peer's processing time is taken as 0:
//!
//! ```text
//! offset = ((t2 - t1) + (t2 - t4)) / 2        // remote - local
//! rtt    = t4 - t1
//! ```
//!
//! `offset` is the amount that must be **added to a local timestamp to get the remote one**
//! (`remote = local + offset`); [`ClockOffset::to_local_us`] converts the other way. End-to-end
//! latency of a frame stamped on the origin's clock and presented on the viewer's clock is
//! `present_us - viewer.to_local_us(stamp_us)`, where `viewer` is the estimator the *viewer*
//! feeds with its own heartbeats (its remote is the origin).
//!
//! The estimate is the median of the last [`WINDOW`] samples, so a single delayed ack (a burst of
//! frame traffic ahead of it) does not move it.

use std::collections::VecDeque;

/// Number of samples the median is taken over.
pub const WINDOW: usize = 8;

#[derive(Debug, Default, Clone)]
pub struct ClockOffset {
    /// (offset_us, rtt_us), oldest first.
    samples: VecDeque<(i64, i64)>,
}

fn median(mut v: Vec<i64>) -> i64 {
    v.sort_unstable();
    let n = v.len();
    match n {
        0 => 0,
        _ if n % 2 == 1 => v[n / 2],
        _ => {
            let (a, b) = (v[n / 2 - 1], v[n / 2]);
            a + (b - a) / 2
        }
    }
}

impl ClockOffset {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one heartbeat round trip. `t1_sent_us`: local send time of the heartbeat;
    /// `t2_remote_recv_us`: the ack's `recv_us` (remote clock); `t4_local_recv_us`: local time the
    /// ack arrived. Returns `false` (sample ignored) when `t4 < t1` (clock stepped backwards).
    pub fn on_ack(
        &mut self,
        t1_sent_us: u64,
        t2_remote_recv_us: u64,
        t4_local_recv_us: u64,
    ) -> bool {
        if t4_local_recv_us < t1_sent_us {
            return false;
        }
        let (t1, t2, t4) = (
            i128::from(t1_sent_us),
            i128::from(t2_remote_recv_us),
            i128::from(t4_local_recv_us),
        );
        let offset = ((t2 - t1) + (t2 - t4)) / 2;
        let rtt = t4 - t1;
        let clamp = |v: i128| v.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
        if self.samples.len() == WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back((clamp(offset), clamp(rtt)));
        true
    }

    /// Median offset (`remote - local`) of the last [`WINDOW`] samples; 0 before the first.
    pub fn offset_us(&self) -> i64 {
        median(self.samples.iter().map(|s| s.0).collect())
    }

    /// Median round-trip time of the last [`WINDOW`] samples; 0 before the first.
    pub fn rtt_us(&self) -> u64 {
        median(self.samples.iter().map(|s| s.1).collect()).max(0) as u64
    }

    pub fn sample_count(&self) -> usize {
        self.samples.len()
    }

    pub fn has_estimate(&self) -> bool {
        !self.samples.is_empty()
    }

    /// Convert a remote timestamp to this side's clock.
    pub fn to_local_us(&self, remote_us: u64) -> i64 {
        remote_us as i64 - self.offset_us()
    }

    pub fn reset(&mut self) {
        self.samples.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Heartbeat sent at local `t1`, one-way delays `d_out`/`d_back`, remote clock = local + `off`.
    fn trip(c: &mut ClockOffset, t1: u64, off: i64, d_out: u64, d_back: u64) {
        let t2 = (t1 as i64 + d_out as i64 + off) as u64;
        let t4 = t1 + d_out + d_back;
        assert!(c.on_ack(t1, t2, t4));
    }

    #[test]
    fn empty_is_zero() {
        let c = ClockOffset::new();
        assert_eq!((c.offset_us(), c.rtt_us(), c.has_estimate()), (0, 0, false));
    }

    #[test]
    fn symmetric_delay_recovers_offset_exactly() {
        let mut c = ClockOffset::new();
        trip(&mut c, 1_000_000, 5_000_000, 300, 300);
        assert_eq!(c.offset_us(), 5_000_000);
        assert_eq!(c.rtt_us(), 600);
        assert_eq!(c.to_local_us(6_000_000 + 5_000_000), 6_000_000);
    }

    #[test]
    fn negative_offset() {
        let mut c = ClockOffset::new();
        trip(&mut c, 9_000_000, -2_500_000, 250, 250);
        assert_eq!(c.offset_us(), -2_500_000);
    }

    #[test]
    fn asymmetry_error_is_bounded_by_half_rtt() {
        let mut c = ClockOffset::new();
        trip(&mut c, 1_000_000, 0, 1_000, 200);
        assert!(c.offset_us().abs() <= 600);
    }

    #[test]
    fn median_rejects_outliers_and_window_slides() {
        let mut c = ClockOffset::new();
        for i in 0..7 {
            trip(&mut c, 1_000_000 + i * 500_000, 1_000, 200, 200);
        }
        // One badly delayed ack (30 ms back): a plain mean would move by ~3.7 ms.
        trip(&mut c, 9_000_000, 1_000, 200, 30_000);
        assert_eq!(c.offset_us(), 1_000);
        assert_eq!(c.sample_count(), WINDOW);
        // The remote clock steps by 10 ms: after more than half the window the median follows.
        for i in 0..5 {
            trip(&mut c, 20_000_000 + i * 500_000, 11_000, 200, 200);
        }
        assert_eq!(c.offset_us(), 11_000);
        assert_eq!(c.sample_count(), WINDOW);
    }

    #[test]
    fn even_count_averages_the_middle_pair() {
        let mut c = ClockOffset::new();
        trip(&mut c, 1_000_000, 100, 10, 10);
        trip(&mut c, 2_000_000, 200, 10, 10);
        assert_eq!(c.offset_us(), 150);
    }

    #[test]
    fn backwards_clock_sample_is_ignored() {
        let mut c = ClockOffset::new();
        assert!(!c.on_ack(2_000, 1_000, 1_500));
        assert_eq!(c.sample_count(), 0);
    }
}

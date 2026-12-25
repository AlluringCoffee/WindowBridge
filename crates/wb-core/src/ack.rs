//! Application-level backpressure bookkeeping for `Control::FrameAck` (M4, `05 §1`).
//!
//! A completed QUIC write only means "buffered", so the origin bounds the number of batches that
//! are written but not yet acknowledged by the viewer ([`AckWindow`], default
//! [`MAX_UNACKED`] = 2). While the window is full the sender simply does not take the pending
//! set: dirty tiles keep OR-ing together (latest wins) and the next batch encodes the newest
//! pixels, so a slow viewer skips frames instead of queueing stale ones.
//!
//! A batch may be split over several `TileBatch` messages ("parts") with the same `frame_seq`
//! (<= [`MAX_PART_BYTES`] each). The viewer acks **every part** it applied (one `FrameAck` with
//! that `frame_seq` per part); the origin knows how many parts it wrote per batch and counts a
//! batch as acknowledged once all its parts are. No wire change and no "last part" guessing.

use std::collections::VecDeque;

/// Un-acked batches the origin allows per lease.
pub const MAX_UNACKED: u64 = 2;

/// Upper bound of one `TileBatch` message's tile payload (`Σ tile.data.len() + TILE_OVERHEAD`).
pub const MAX_PART_BYTES: usize = 8 * 1024 * 1024 - 64 * 1024;
/// Per-tile postcard overhead allowance used when splitting.
pub const TILE_OVERHEAD: usize = 16;

/// One written batch whose parts are not all acknowledged yet.
#[derive(Debug, Clone, Copy)]
struct Open {
    frame_seq: u64,
    parts: u32,
    acked: u32,
}

/// Origin side: how many batches are in flight (written, not fully acknowledged).
#[derive(Debug, Clone)]
pub struct AckWindow {
    max: u64,
    /// Oldest first; `frame_seq` strictly increasing.
    open: VecDeque<Open>,
}

impl AckWindow {
    pub fn new(max_unacked: u64) -> Self {
        Self {
            max: max_unacked.max(1),
            open: VecDeque::new(),
        }
    }

    /// Batch `frame_seq` is about to be written as `parts` `TileBatch` messages. Call **before**
    /// writing the first part, so an ack can never arrive for a batch that is not registered.
    pub fn on_sent(&mut self, frame_seq: u64, parts: u32) {
        if self.open.back().is_some_and(|o| o.frame_seq >= frame_seq) {
            return; // not newer: ignore (per-lease sequence numbers rise by one per batch)
        }
        self.open.push_back(Open {
            frame_seq,
            parts: parts.max(1),
            acked: 0,
        });
    }

    /// The viewer applied one part of batch `frame_seq`. Parts arrive and are acked in stream
    /// order, so an ack for `frame_seq` also completes every older batch. Acks for unknown or
    /// already completed batches are ignored.
    pub fn on_ack(&mut self, frame_seq: u64) {
        while self.open.front().is_some_and(|o| o.frame_seq < frame_seq) {
            self.open.pop_front();
        }
        if let Some(o) = self.open.front_mut()
            && o.frame_seq == frame_seq
        {
            o.acked += 1;
            if o.acked >= o.parts {
                self.open.pop_front();
            }
        }
    }

    pub fn in_flight(&self) -> u64 {
        self.open.len() as u64
    }

    /// Every part of every batch up to and including `frame_seq` was acknowledged (or was
    /// never registered).
    pub fn acked_through(&self, frame_seq: u64) -> bool {
        self.open.front().is_none_or(|o| o.frame_seq > frame_seq)
    }

    /// May another batch be written?
    pub fn can_send(&self) -> bool {
        self.in_flight() < self.max
    }
}

impl Default for AckWindow {
    fn default() -> Self {
        Self::new(MAX_UNACKED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_allows_two_in_flight_then_blocks() {
        let mut w = AckWindow::default();
        assert!(w.can_send());
        w.on_sent(1, 1);
        assert!(w.can_send());
        w.on_sent(2, 1);
        assert!(!w.can_send());
        assert_eq!(w.in_flight(), 2);
        w.on_ack(1);
        assert!(w.can_send());
        w.on_sent(3, 1);
        assert!(!w.can_send());
        // Stale and repeated acks are harmless.
        w.on_ack(3);
        w.on_ack(2);
        w.on_ack(3);
        assert_eq!(w.in_flight(), 0);
        assert!(w.can_send());
    }

    #[test]
    fn window_minimum_is_one() {
        let mut w = AckWindow::new(0);
        assert!(w.can_send());
        w.on_sent(1, 1);
        assert!(!w.can_send());
    }

    #[test]
    fn split_batch_is_acked_after_all_parts() {
        let mut w = AckWindow::new(1);
        w.on_sent(7, 3);
        w.on_ack(7);
        w.on_ack(7);
        assert_eq!(w.in_flight(), 1, "two of three parts acked");
        assert!(!w.can_send());
        w.on_ack(7);
        assert_eq!(w.in_flight(), 0);
        assert!(w.can_send());
    }

    #[test]
    fn ack_of_a_newer_batch_completes_older_ones() {
        let mut w = AckWindow::new(4);
        w.on_sent(1, 2);
        w.on_sent(2, 1);
        w.on_sent(3, 2);
        w.on_ack(1); // 1 of 2
        assert_eq!(w.in_flight(), 3);
        w.on_ack(3); // stream order: batch 1's second part and batch 2 were applied before
        assert_eq!(w.in_flight(), 1);
        w.on_ack(3);
        assert_eq!(w.in_flight(), 0);
    }

    #[test]
    fn ack_before_registration_of_newer_and_unknown_acks_are_ignored() {
        let mut w = AckWindow::default();
        w.on_ack(5); // nothing open
        assert_eq!(w.in_flight(), 0);
        w.on_sent(6, 1);
        w.on_sent(6, 1); // duplicate registration ignored
        assert_eq!(w.in_flight(), 1);
        w.on_ack(9); // unknown newer seq: completes 6 (stream order), nothing else
        assert_eq!(w.in_flight(), 0);
    }

    #[test]
    fn acked_through_waits_for_every_part() {
        let mut w = AckWindow::new(4);
        assert!(w.acked_through(9));
        w.on_sent(1, 1);
        w.on_sent(2, 2);
        assert!(!w.acked_through(1));
        w.on_ack(1);
        assert!(w.acked_through(1));
        w.on_ack(2);
        assert!(!w.acked_through(2), "one of two parts");
        w.on_ack(2);
        assert!(w.acked_through(2));
    }

    #[test]
    fn zero_parts_counts_as_one() {
        let mut w = AckWindow::default();
        w.on_sent(1, 0);
        w.on_ack(1);
        assert_eq!(w.in_flight(), 0);
    }
}

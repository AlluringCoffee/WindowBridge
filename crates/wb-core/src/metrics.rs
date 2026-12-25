//! Lock-free-ish counters shared by the origin and viewer processes (`06 §4` names).

use crate::codec::CodecState;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};

const RING: usize = 1024;

#[derive(Debug)]
struct LatencyRing {
    samples: Vec<u64>,
    next: usize,
}

/// All counters are public atomics; bump with `m.tiles_sent.fetch_add(n, Relaxed)` or the
/// helper [`Metrics::add`]. `snapshot()` renders the `06 §4` JSON.
#[derive(Debug)]
pub struct Metrics {
    pub frames_arrived: AtomicU64,
    pub frames_dropped_unchanged: AtomicU64,
    pub tiles_sent: AtomicU64,
    pub payload_bytes: AtomicU64,
    pub batches_sent: AtomicU64,
    pub socket_bytes_tx: AtomicU64,
    pub socket_bytes_rx: AtomicU64,
    pub leases: AtomicU64,
    pub batches_received: AtomicU64,
    pub tiles_received: AtomicU64,
    pub frames_presented: AtomicU64,
    pub verify_ok: AtomicU64,
    pub verify_mismatch: AtomicU64,
    codec_state: AtomicU8,
    latency: Mutex<LatencyRing>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            frames_arrived: AtomicU64::new(0),
            frames_dropped_unchanged: AtomicU64::new(0),
            tiles_sent: AtomicU64::new(0),
            payload_bytes: AtomicU64::new(0),
            batches_sent: AtomicU64::new(0),
            socket_bytes_tx: AtomicU64::new(0),
            socket_bytes_rx: AtomicU64::new(0),
            leases: AtomicU64::new(0),
            batches_received: AtomicU64::new(0),
            tiles_received: AtomicU64::new(0),
            frames_presented: AtomicU64::new(0),
            verify_ok: AtomicU64::new(0),
            verify_mismatch: AtomicU64::new(0),
            codec_state: AtomicU8::new(CodecState::Frozen as u8),
            latency: Mutex::new(LatencyRing {
                samples: Vec::with_capacity(RING),
                next: 0,
            }),
        }
    }

    /// Convenience: `counter.fetch_add(n, Relaxed)`.
    pub fn add(counter: &AtomicU64, n: u64) {
        counter.fetch_add(n, Relaxed);
    }

    pub fn set_codec_state(&self, s: CodecState) {
        self.codec_state.store(s as u8, Relaxed);
    }

    pub fn codec_state(&self) -> CodecState {
        CodecState::from_u8(self.codec_state.load(Relaxed))
    }

    /// Record one latency sample (microseconds) into the fixed 1024-sample ring.
    pub fn record_latency_us(&self, us: u64) {
        let mut r = self.latency.lock().unwrap_or_else(|e| e.into_inner());
        if r.samples.len() < RING {
            r.samples.push(us);
        } else {
            let i = r.next;
            r.samples[i] = us;
        }
        r.next = (r.next + 1) % RING;
    }

    /// (p50, p95) over the ring in microseconds; zeros when empty (nearest-rank).
    pub fn latency_percentiles_us(&self) -> (u64, u64) {
        let mut v = self
            .latency
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .samples
            .clone();
        if v.is_empty() {
            return (0, 0);
        }
        v.sort_unstable();
        let rank = |p: usize| v[((v.len() * p).div_ceil(100)).clamp(1, v.len()) - 1];
        (rank(50), rank(95))
    }

    pub fn snapshot(&self) -> serde_json::Value {
        let (p50, p95) = self.latency_percentiles_us();
        serde_json::json!({
            "frames_arrived": self.frames_arrived.load(Relaxed),
            "frames_dropped_unchanged": self.frames_dropped_unchanged.load(Relaxed),
            "tiles_sent": self.tiles_sent.load(Relaxed),
            "payload_bytes": self.payload_bytes.load(Relaxed),
            "batches_sent": self.batches_sent.load(Relaxed),
            "socket_bytes_tx": self.socket_bytes_tx.load(Relaxed),
            "socket_bytes_rx": self.socket_bytes_rx.load(Relaxed),
            "codec_state": self.codec_state().as_str(),
            "leases": self.leases.load(Relaxed),
            "batches_received": self.batches_received.load(Relaxed),
            "tiles_received": self.tiles_received.load(Relaxed),
            "frames_presented": self.frames_presented.load(Relaxed),
            "latency_us_p50": p50,
            "latency_us_p95": p95,
            "verify_ok": self.verify_ok.load(Relaxed),
            "verify_mismatch": self.verify_mismatch.load(Relaxed),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_has_exact_fields() {
        let m = Metrics::new();
        m.tiles_sent.fetch_add(5, Relaxed);
        m.set_codec_state(CodecState::Motion);
        let s = m.snapshot();
        let mut keys: Vec<_> = s.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        let mut want = vec![
            "frames_arrived",
            "frames_dropped_unchanged",
            "tiles_sent",
            "payload_bytes",
            "batches_sent",
            "socket_bytes_tx",
            "socket_bytes_rx",
            "codec_state",
            "leases",
            "batches_received",
            "tiles_received",
            "frames_presented",
            "latency_us_p50",
            "latency_us_p95",
            "verify_ok",
            "verify_mismatch",
        ];
        want.sort();
        assert_eq!(keys, want);
        assert_eq!(s["tiles_sent"], 5);
        assert_eq!(s["codec_state"], "MOTION");
        assert_eq!(Metrics::new().snapshot()["codec_state"], "FROZEN");
    }

    #[test]
    fn latency_percentiles_and_ring_wrap() {
        let m = Metrics::new();
        assert_eq!(m.latency_percentiles_us(), (0, 0));
        for us in 1..=100 {
            m.record_latency_us(us);
        }
        assert_eq!(m.latency_percentiles_us(), (50, 95));
        // Overwrite the whole ring with a constant: old samples must be gone.
        for _ in 0..RING {
            m.record_latency_us(7);
        }
        assert_eq!(m.latency_percentiles_us(), (7, 7));
        let s = m.snapshot();
        assert_eq!(s["latency_us_p50"], 7);
        assert_eq!(s["latency_us_p95"], 7);
    }
}

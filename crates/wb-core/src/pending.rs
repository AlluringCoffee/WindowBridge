//! Latest-wins pending set (`01 §6`): never queue frames, OR dirty tiles together.

use crate::dirty::DirtySet;
use std::sync::Mutex;

/// Tiles waiting to be sent. Internally synchronised so the capture callback (`add`) and the
/// sender task (`take`) can share it through an `Arc`. The sender encodes the *newest* pixels
/// for whatever set it takes; nothing is ever queued per frame.
#[derive(Debug, Default)]
pub struct PendingSet {
    inner: Mutex<Option<DirtySet>>,
}

impl PendingSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// OR `dirty` into the pending set. Empty sets are ignored.
    pub fn add(&self, dirty: &DirtySet) {
        if dirty.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match g.as_mut() {
            Some(p) => p.union_with(dirty),
            None => *g = Some(dirty.clone()),
        }
    }

    /// Take everything pending (leaving it empty), or `None` if nothing is pending.
    pub fn take(&self) -> Option<DirtySet> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    pub fn is_empty(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_adds_coalesce_into_one_union() {
        let p = PendingSet::new();
        assert!(p.take().is_none());
        let mut expect = DirtySet::new(10, 10);
        for i in 0..50u16 {
            let mut d = DirtySet::new(10, 10);
            d.insert(i % 10, (i * 7) % 10);
            d.insert(3, 3); // overlapping tile every time
            expect.insert(i % 10, (i * 7) % 10);
            expect.insert(3, 3);
            p.add(&d);
        }
        let got = p.take().expect("pending");
        assert_eq!(got, expect);
        assert!(p.take().is_none(), "take empties the set");
        assert!(p.is_empty());
    }

    #[test]
    fn empty_add_is_ignored() {
        let p = PendingSet::new();
        p.add(&DirtySet::new(4, 4));
        assert!(p.take().is_none());
    }
}

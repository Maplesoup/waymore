//! Input: each viewer's events applied exactly once and in order, whatever
//! order and however many times they arrive ([`Reorder`]), and which of a
//! viewer's events a picture reflects ([`InputLog`]).
//!
//! Pure. The core invariant (exactly once, in order) is property-tested and
//! has a Kani proof (`cargo kani -p pw-input`).

use std::collections::{BTreeMap, VecDeque};

/// The most events held waiting for a gap to fill; beyond this, the oldest
/// gap is given up on (a sender that skips numbers is broken).
pub const MAX_EARLY: usize = 4096;

/// Delivers items numbered from `first` exactly once and in sequence order.
#[derive(Debug, Clone)]
pub struct Reorder<T> {
    next: u64,
    early: BTreeMap<u64, T>,
}

impl<T> Reorder<T> {
    pub fn new(first: u64) -> Self {
        Self { next: first, early: BTreeMap::new() }
    }

    /// The next sequence number expected.
    pub fn next(&self) -> u64 {
        self.next
    }

    /// Accepts an item and returns everything now deliverable, in order, with
    /// its number. Duplicates and items already delivered are dropped.
    pub fn push(&mut self, seq: u64, item: T) -> Vec<(u64, T)> {
        if seq < self.next {
            return Vec::new();
        }
        self.early.entry(seq).or_insert(item);
        if self.early.len() > MAX_EARLY
            && let Some((&first, _)) = self.early.first_key_value()
        {
            self.next = first;
        }
        let mut ready = Vec::new();
        while let Some(item) = self.early.remove(&self.next) {
            ready.push((self.next, item));
            self.next += 1;
        }
        ready
    }
}

/// The most entries an [`InputLog`] keeps.
pub const LOG_LEN: usize = 4096;

/// Maps the serials the host gave a viewer's events (when it passed them to
/// apps) back to the viewer's own numbers, so a picture that reflects serial
/// `s` can tell the viewer which of its events it reflects.
#[derive(Debug, Clone, Default)]
pub struct InputLog {
    /// (serial, viewer seq), both increasing.
    entries: VecDeque<(u64, u64)>,
}

impl InputLog {
    pub fn record(&mut self, serial: u64, seq: u64) {
        if self.entries.len() == LOG_LEN {
            self.entries.pop_front();
        }
        self.entries.push_back((serial, seq));
    }

    /// The viewer's last event with a serial at or before `serial` (0: none).
    pub fn seq_at(&self, serial: u64) -> u64 {
        let i = self.entries.partition_point(|&(s, _)| s <= serial);
        if i == 0 { 0 } else { self.entries[i - 1].1 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// Any arrival order, with any duplicates: each item once, in order.
        #[test]
        fn delivers_each_item_once_in_order(order in Just((1..=40u64).collect::<Vec<_>>()).prop_shuffle(), dups in prop::collection::vec(1..=40u64, 0..40)) {
            let mut r = Reorder::new(1);
            let mut delivered = Vec::new();
            let arrivals = order.iter().copied().chain(dups.iter().copied()).chain(order.iter().copied());
            for seq in arrivals {
                delivered.extend(r.push(seq, seq * 10).into_iter().map(|(s, item)| { assert_eq!(item, s * 10); s }));
            }
            prop_assert_eq!(delivered, (1..=40).collect::<Vec<_>>());
        }
    }

    #[test]
    fn the_log_finds_the_last_event_a_picture_reflects() {
        let mut log = InputLog::default();
        assert_eq!(log.seq_at(5), 0);
        log.record(3, 1);
        log.record(7, 2);
        log.record(9, 5);
        assert_eq!((log.seq_at(2), log.seq_at(3), log.seq_at(8), log.seq_at(100)), (0, 1, 2, 5));
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// For any four arrivals of numbers 1..=4 (duplicates allowed), what comes
    /// out is 1, 2, 3, ... with no gaps or repeats.
    #[kani::proof]
    #[kani::unwind(6)]
    fn reorder_delivers_in_order_without_repeats() {
        let mut r = Reorder::new(1);
        let mut expected = 1u64;
        for _ in 0..4 {
            let seq: u64 = kani::any();
            kani::assume((1..=4).contains(&seq));
            for (s, item) in r.push(seq, seq) {
                assert_eq!(s, expected);
                assert_eq!(item, s);
                expected += 1;
            }
        }
        assert_eq!(r.next(), expected);
    }
}

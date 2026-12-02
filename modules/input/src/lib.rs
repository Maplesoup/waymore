//! Input: each viewer's events applied exactly once and in order, whatever
//! order and however many times they arrive ([`Reorder`]), and which of a
//! viewer's events a picture reflects ([`InputLog`]).
//!
//! Pure. The core invariant (exactly once, in order, nothing lost) is
//! property-tested and has Kani proofs (`cargo kani -p pw-input`, run
//! through `scripts/capped.sh`), which check a 4-slot buffer with any
//! sequence numbers.

use std::collections::VecDeque;

/// How far ahead of the next expected number a viewer's events are held
/// (the production [`Reorder`] window). Input goes on the control stream
/// and also as datagram copies; only copies run ahead of the stream, by
/// however many events the stream is behind (a resend's worth of input:
/// tens, or hundreds from a fast pointer). 4096 covers seconds of that.
pub const REORDER_WINDOW: usize = 4096;

/// What happened to a pushed item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pushed {
    /// Delivered at once, with any held items it unblocked (how many in all).
    Delivered(u64),
    /// Held until the numbers before it arrive.
    Held,
    /// Already delivered or already held: dropped.
    Duplicate,
    /// `N` or more numbers ahead of the next expected: dropped. The limit's
    /// rule. From a correct viewer this is a datagram copy far ahead of a
    /// stalled stream, whose stream copy arrives in order later, so nothing
    /// is lost and nothing is skipped; a viewer that skips numbers stalls
    /// only its own input.
    TooFarAhead,
}

/// Delivers items numbered from `first` exactly once and in sequence order,
/// holding up to `N` numbers ahead (bounded state: a ring of `N` slots,
/// allocated once; item `seq` lives in slot `seq % N` while it waits).
#[derive(Debug, Clone)]
pub struct Reorder<T, const N: usize = REORDER_WINDOW> {
    next: u64,
    /// Bound: N slots made up front; a copy N or more ahead of the next expected is dropped (Pushed::TooFarAhead: the stream copy follows in order).
    /// Slot `i` holds the item numbered `s` for the one `s` in
    /// `next..next + N` with `s % N == i`, once it has arrived.
    slots: Box<[Option<T>]>,
}

impl<T, const N: usize> Reorder<T, N> {
    pub fn new(first: u64) -> Self {
        const { assert!(N > 0, "a reorder window needs a slot") };
        Self { next: first, slots: (0..N).map(|_| None).collect() }
    }

    /// The next sequence number expected.
    pub fn next(&self) -> u64 {
        self.next
    }

    fn slot(seq: u64) -> usize {
        (seq % N as u64) as usize
    }

    /// Accepts an item and passes `deliver` everything now deliverable, in
    /// order, with its number. Allocates nothing.
    pub fn push(&mut self, seq: u64, item: T, mut deliver: impl FnMut(u64, T)) -> Pushed {
        if seq < self.next {
            return Pushed::Duplicate;
        }
        if seq - self.next >= N as u64 {
            return Pushed::TooFarAhead;
        }
        let slot = &mut self.slots[Self::slot(seq)];
        if slot.is_some() {
            return Pushed::Duplicate;
        }
        *slot = Some(item);
        let mut delivered = 0;
        while let Some(item) = self.slots[Self::slot(self.next)].take() {
            deliver(self.next, item);
            self.next += 1;
            delivered += 1;
        }
        if delivered == 0 { Pushed::Held } else { Pushed::Delivered(delivered) }
    }
}

/// The most entries an [`InputLog`] keeps.
pub const LOG_LEN: usize = 4096;

/// Maps the serials the host gave a viewer's events (when it passed them to
/// apps) back to the viewer's own numbers, so a picture that reflects serial
/// `s` can tell the viewer which of its events it reflects.
#[derive(Debug, Clone, Default)]
pub struct InputLog {
    /// Bound: LOG_LEN entries; the oldest is dropped.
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

    fn run<const N: usize>(arrivals: impl IntoIterator<Item = u64>) -> Vec<u64> {
        let mut r = Reorder::<u64, N>::new(1);
        let mut delivered = Vec::new();
        for seq in arrivals {
            r.push(seq, seq * 10, |s, item| {
                assert_eq!(item, s * 10);
                delivered.push(s);
            });
        }
        delivered
    }

    proptest! {
        /// Any arrival order, with any duplicates: each item once, in order.
        #[test]
        fn delivers_each_item_once_in_order(order in Just((1..=40u64).collect::<Vec<_>>()).prop_shuffle(), dups in prop::collection::vec(1..=40u64, 0..40)) {
            let arrivals = order.iter().copied().chain(dups.iter().copied()).chain(order.iter().copied());
            prop_assert_eq!(run::<64>(arrivals), (1..=40).collect::<Vec<_>>());
        }

        /// The transport's shape with a small window: every event on the
        /// stream in order, and datagram copies anywhere, however far ahead.
        /// Copies beyond the window are dropped and nothing is lost.
        #[test]
        fn stream_plus_copies_lose_nothing_with_a_small_window(copies in prop::collection::vec((0..=40usize, 1..=40u64), 0..120)) {
            let mut arrivals: Vec<u64> = (1..=40).collect();
            let mut copies = copies;
            copies.sort_by_key(|&(at, _)| std::cmp::Reverse(at));
            for (at, seq) in copies {
                arrivals.insert(at, seq);
            }
            prop_assert_eq!(run::<8>(arrivals), (1..=40).collect::<Vec<_>>());
        }
    }

    #[test]
    fn copies_beyond_the_window_are_dropped_until_the_gap_fills() {
        let mut r = Reorder::<u64, 4>::new(1);
        let mut out = Vec::new();
        assert_eq!(r.push(5, 5, |s, _| out.push(s)), Pushed::TooFarAhead);
        assert_eq!(r.push(3, 3, |s, _| out.push(s)), Pushed::Held);
        assert_eq!(r.push(3, 3, |s, _| out.push(s)), Pushed::Duplicate);
        assert_eq!(r.push(2, 2, |s, _| out.push(s)), Pushed::Held);
        assert_eq!(r.push(1, 1, |s, _| out.push(s)), Pushed::Delivered(3));
        assert_eq!(r.push(1, 1, |s, _| out.push(s)), Pushed::Duplicate);
        assert_eq!(r.push(5, 5, |s, _| out.push(s)), Pushed::Held, "5 fits now that 1 to 3 are through");
        assert_eq!(r.push(4, 4, |s, _| out.push(s)), Pushed::Delivered(2));
        assert_eq!(out, [1, 2, 3, 4, 5]);
    }

    #[test]
    fn the_production_window_holds_a_window_ahead() {
        let mut r: Reorder<u64> = Reorder::new(1);
        let edge = REORDER_WINDOW as u64;
        assert_eq!(r.push(edge, edge, |_, _| {}), Pushed::Held);
        assert_eq!(r.push(edge + 1, 0, |_, _| {}), Pushed::TooFarAhead);
        let mut n = 0;
        for seq in 1..edge {
            r.push(seq, seq, |_, _| n += 1);
        }
        assert_eq!((n, r.next()), (edge, edge + 1), "1 to the edge, all through");
    }

    #[test]
    fn the_log_keeps_its_last_entries() {
        let mut log = InputLog::default();
        for i in 1..=(LOG_LEN as u64 + 10) {
            log.record(i * 2, i);
        }
        assert_eq!(log.entries.len(), LOG_LEN);
        assert_eq!(log.seq_at(20), 0, "forgotten: older than the log");
        assert_eq!(log.seq_at(2 * (LOG_LEN as u64 + 10)), LOG_LEN as u64 + 10);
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

    /// The ring's invariant: whatever is held is in the window, in its slot.
    fn holds_only_its_window<const N: usize>(r: &Reorder<u64, N>) {
        for (i, slot) in r.slots.iter().enumerate() {
            if let Some(s) = *slot {
                assert!(s >= r.next && s - r.next < N as u64);
                assert_eq!((s % N as u64) as usize, i);
            }
        }
    }

    /// Four arrivals with any numbers at all (late, duplicated, far ahead,
    /// near u64::MAX): what comes out is 1, 2, 3, ... with no gaps or
    /// repeats, each with its own item, and the ring keeps its invariant.
    #[kani::proof]
    #[kani::unwind(6)]
    fn delivers_in_order_without_repeats() {
        let mut r = Reorder::<u64, 4>::new(1);
        let mut expected = 1u64;
        for _ in 0..4 {
            let seq: u64 = kani::any();
            r.push(seq, seq, |s, item| {
                assert_eq!(s, expected);
                assert_eq!(item, s);
                expected += 1;
            });
            holds_only_its_window(&r);
        }
        assert_eq!(r.next(), expected);
    }

    /// Nothing is lost: for four arrivals within the window (1..=4, any
    /// order, duplicates allowed), everything up to the first number that
    /// never arrived is delivered.
    #[kani::proof]
    #[kani::unwind(6)]
    fn delivers_everything_up_to_the_first_missing() {
        let mut r = Reorder::<u64, 4>::new(1);
        let mut arrived = [false; 5];
        let mut delivered = 0u64;
        for _ in 0..4 {
            let seq: u64 = kani::any();
            kani::assume((1..=4).contains(&seq));
            arrived[seq as usize] = true;
            r.push(seq, seq, |_, _| delivered += 1);
        }
        let run = (1..=4).take_while(|&s| arrived[s]).count() as u64;
        assert_eq!(delivered, run);
    }
}

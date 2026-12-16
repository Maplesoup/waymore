//! When the fast path's small datagrams are worth repeating.
//!
//! Input (and the host's focus moves) goes on a reliable stream and as a
//! datagram beside it; on a lossy path also as copies a little later
//! (`DUPLICATE_DELAYS_MS` in the QUIC adapter), so a lost packet costs
//! nothing instead of a resend round trip (spike finding 2). On a clean path
//! those copies are most of what typing sends: three packets an event where
//! one would do, and acknowledgements back for each, past a non-visual
//! viewer's 20 kbit/s budget (docs/design/non-visual-viewer.md). So copies
//! go only while the path has lost a packet within [`REPEAT_AFTER_LOSS_US`].
//! A connection starts clean: a loss before any shows costs one event a
//! resend, about a round trip, and turns copies on.
//!
//! Browsers don't say what their WebTransport loses, so the host tells its
//! viewers what it loses ([`LossTeller`], VP draft 43), and viewers copy
//! while the path loses packets either way: the two counts summed.

/// How long after the path last lost a packet copies keep going: at 1%
/// random loss a typist's own packets show a loss every few seconds, so
/// copies stay on throughout; a burst on an otherwise clean path keeps them
/// on for the half minute after it.
pub const REPEAT_AFTER_LOSS_US: u64 = 30_000_000;

/// Whether to repeat what's sent now, from the path's lost packets so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RepeatPolicy {
    /// The lost packets counted when last asked.
    lost: u64,
    /// Copies go until then (microseconds; 0: never lost).
    until: u64,
}

impl RepeatPolicy {
    /// Whether a datagram sent at `now` (microseconds, never going back)
    /// should be repeated, the path having lost `lost` packets in all so far
    /// (a count that only grows; a smaller one is taken as no new loss).
    pub fn repeat(&mut self, now: u64, lost: u64) -> bool {
        if lost > self.lost {
            self.lost = lost;
            self.until = now.saturating_add(REPEAT_AFTER_LOSS_US);
        }
        now < self.until
    }
}

/// How often at most the host tells a viewer its lost packets.
pub const TELL_LOSS_EVERY_US: u64 = 1_000_000;

/// When the host tells a viewer the packets it has lost sending to it (VP
/// `PathLoss`): when they've risen since last told, and not again within
/// [`TELL_LOSS_EVERY_US`] (a later rise waits for the next ask after it).
/// The first loss is told at once, so copies start a loss after the path
/// starts losing, as they do from the viewer's own count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LossTeller {
    /// The count last told.
    told: u64,
    /// When it was told (microseconds; None: never).
    at: Option<u64>,
}

impl LossTeller {
    /// The count to tell now (`now` in microseconds, never going back;
    /// `lost` the packets lost so far, a count that only grows), if any.
    pub fn tell(&mut self, now: u64, lost: u64) -> Option<u64> {
        let due = self.at.is_none_or(|at| now >= at.saturating_add(TELL_LOSS_EVERY_US));
        (lost > self.told && due).then(|| {
            (self.told, self.at) = (lost, Some(now));
            lost
        })
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn copies_go_for_a_while_after_a_loss_and_not_before() {
        let mut p = RepeatPolicy::default();
        assert!(!p.repeat(0, 0), "a clean start: no copies");
        assert!(!p.repeat(5_000_000, 0));
        assert!(p.repeat(6_000_000, 1), "a loss: copies");
        assert!(p.repeat(6_000_000 + REPEAT_AFTER_LOSS_US - 1, 1));
        assert!(!p.repeat(6_000_000 + REPEAT_AFTER_LOSS_US, 1), "clean for long enough: none");
        assert!(p.repeat(40_000_000, 3), "another loss");
        assert!(p.repeat(40_000_001, 2), "a smaller count is no news");
        assert!(!p.repeat(40_000_000 + REPEAT_AFTER_LOSS_US, 2));
    }

    #[test]
    fn the_host_tells_a_rise_at_once_then_at_most_once_a_second() {
        let mut t = LossTeller::default();
        assert_eq!(t.tell(0, 0), None, "nothing lost: nothing told");
        assert_eq!(t.tell(5_000, 2), Some(2), "the first loss at once");
        assert_eq!(t.tell(6_000, 2), None, "no news");
        assert_eq!(t.tell(10_000, 3), None, "within a second of the last");
        assert_eq!(t.tell(5_000 + TELL_LOSS_EVERY_US, 4), Some(4), "a second on");
        assert_eq!(t.tell(9_000_000, 4), None);
        assert_eq!(t.tell(9_000_001, 5), Some(5), "long after: at once");
    }

    proptest! {
        /// Whatever the asks: what's told only grows, never twice within a
        /// second, and a rise is told by the first ask a second after the
        /// last telling.
        #[test]
        fn tellings_grow_spaced_and_catch_up(steps in proptest::collection::vec((0u64..1_500_000, 0u64..3), 1..64)) {
            let mut t = LossTeller::default();
            let (mut now, mut lost, mut last): (u64, u64, Option<(u64, u64)>) = (0, 0, None);
            for (gap, more) in steps {
                now += gap;
                lost += more;
                let due = last.is_none_or(|(at, _)| now >= at + TELL_LOSS_EVERY_US);
                let behind = lost > last.map_or(0, |(_, told)| told);
                let told = t.tell(now, lost);
                prop_assert_eq!(told, (due && behind).then_some(lost));
                if let Some(n) = told {
                    last = Some((now, n));
                }
            }
        }

        /// Against the rule itself: copies go exactly when the count last
        /// grew within REPEAT_AFTER_LOSS_US.
        #[test]
        fn copies_follow_the_last_loss(steps in proptest::collection::vec((0u64..20_000_000, 0u64..3), 1..64)) {
            let mut p = RepeatPolicy::default();
            let (mut now, mut lost, mut last_loss) = (0u64, 0u64, None);
            for (gap, more) in steps {
                now += gap;
                lost += more;
                if more > 0 {
                    last_loss = Some(now);
                }
                let expected = last_loss.is_some_and(|at| now < at + REPEAT_AFTER_LOSS_US);
                prop_assert_eq!(p.repeat(now, lost), expected);
            }
        }
    }
}

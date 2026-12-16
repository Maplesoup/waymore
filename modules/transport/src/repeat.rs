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

    proptest! {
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

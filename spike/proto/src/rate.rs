//! The path's delivery rate, measured from frame trains: a frame's datagrams
//! leave back to back (or paced faster than the path), so the spread with
//! which they arrive at the viewer is set by the slowest link (packet-pair
//! dispersion, as in Google's SQP and Tencent's Pudica). Pure: samples come in
//! as values, nothing here reads a clock.
//!
//! The host uses the estimate two ways. It paces each frame's datagrams at
//! [`PACING_GAIN`] times the estimate, so a large frame doesn't overflow a
//! shallow bottleneck queue in one burst; pacing above the estimate means a
//! faster path shows up as faster trains, so the estimate climbs. And it keeps
//! the bytes in flight under [`INFLIGHT_GAIN`] times rate × min RTT, so a
//! congestion window that has grown far past the path's capacity (quinn's BBR
//! startup, spike finding 62) can't fill the bottleneck queue. On a path
//! faster than quinn's own pacing, trains only measure that pacing, and both
//! limits sit above what quinn would send anyway.

use std::{collections::VecDeque, time::Duration};

/// Trains shorter than this say little (receive batching, one packet's jitter).
pub const MIN_TRAIN_DATAGRAMS: u16 = 16;
/// Trains that arrived faster than this were bunched by the receiver.
pub const MIN_TRAIN_SPAN: Duration = Duration::from_millis(1);
/// Frames are paced this much faster than the estimate.
pub const PACING_GAIN: f64 = 1.5;
/// Bytes in flight are kept under this many path BDPs.
pub const INFLIGHT_GAIN: f64 = 1.25;
/// A train that arrived at least this fraction of the rate it was sent at
/// measured the sender, not the path.
pub const SENDER_LIMITED: f64 = 0.8;
/// The estimate is the fastest of this many recent trains: a queue or a
/// competing flow can only spread a train out, never bunch it.
const SAMPLES: usize = 8;

#[derive(Debug, Default, Clone)]
pub struct TrainRate {
    /// Recent train rates, bytes per second, newest last.
    samples: VecDeque<u64>,
}

impl TrainRate {
    /// One frame's train: `bytes` arrived after its first datagram, over
    /// `span`, having been sent at about `sent_rate` (bytes per second; the
    /// slower of the transport's pacer and ours). A train that arrived about
    /// as fast as it was sent says the path is at least that fast, which only
    /// raises an estimate; one that arrived clearly slower measured the
    /// bottleneck. Until a train has, there's no estimate, and so no limits:
    /// a path faster than the sender is never held back. Too short a train
    /// is ignored.
    pub fn on_train(&mut self, datagrams: u16, bytes: u64, span: Duration, sent_rate: u64) {
        if datagrams < MIN_TRAIN_DATAGRAMS || span < MIN_TRAIN_SPAN {
            return;
        }
        let rate = (bytes as f64 / span.as_secs_f64()) as u64;
        let path_limited = (rate as f64) < sent_rate as f64 * SENDER_LIMITED;
        if !path_limited && self.rate().is_none_or(|r| rate <= r) {
            return;
        }
        if self.samples.len() == SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(rate);
    }

    /// The path's delivery rate in bytes per second, once a train has been measured.
    pub fn rate(&self) -> Option<u64> {
        self.samples.iter().copied().max()
    }

    /// How fast to send a frame's datagrams.
    pub fn pacing_rate(&self) -> Option<u64> {
        self.rate().map(|r| (r as f64 * PACING_GAIN) as u64)
    }

    /// The most bytes to keep in flight on a path with this minimum RTT.
    pub fn inflight_cap(&self, min_rtt: Duration) -> Option<u64> {
        self.rate().map(|r| (r as f64 * min_rtt.as_secs_f64() * INFLIGHT_GAIN) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_train_as_fast_as_it_was_sent_sets_no_limit_but_can_raise_one() {
        let mut rate = TrainRate::default();
        // Sent at 2 MB/s, arrived at 2 MB/s: the path may be faster.
        rate.on_train(50, 20_000, Duration::from_millis(10), 2_000_000);
        assert_eq!(rate.rate(), None);
        // Sent at 20 MB/s, arrived at 5: a bottleneck.
        rate.on_train(50, 50_000, Duration::from_millis(10), 20_000_000);
        assert_eq!(rate.rate(), Some(5_000_000));
        // Paced at 7.5, arrived at 7.5: at least that fast.
        rate.on_train(50, 75_000, Duration::from_millis(10), 7_500_000);
        assert_eq!(rate.rate(), Some(7_500_000));
        // Arrived at 3 while sent at 3: says nothing new.
        rate.on_train(50, 30_000, Duration::from_millis(10), 3_000_000);
        assert_eq!(rate.rate(), Some(7_500_000));
    }

    #[test]
    fn the_fastest_recent_train_sets_the_rate() {
        let mut rate = TrainRate::default();
        assert_eq!(rate.rate(), None);
        // 50 Mbit/s: 62.5 KB in 10 ms; a queued (slower) train doesn't lower it.
        rate.on_train(50, 62_500, Duration::from_millis(10), 20_000_000);
        rate.on_train(50, 62_500, Duration::from_millis(20), 20_000_000);
        assert_eq!(rate.rate(), Some(6_250_000));
        assert_eq!(rate.inflight_cap(Duration::from_millis(150)), Some(1_171_875));
        assert_eq!(rate.pacing_rate(), Some(9_375_000));
    }

    #[test]
    fn short_or_bunched_trains_are_ignored() {
        let mut rate = TrainRate::default();
        rate.on_train(4, 4_800, Duration::from_millis(5), u64::MAX);
        rate.on_train(40, 48_000, Duration::from_micros(200), u64::MAX);
        assert_eq!(rate.rate(), None);
    }

    #[test]
    fn old_trains_age_out_so_a_slower_path_is_found() {
        let mut rate = TrainRate::default();
        rate.on_train(50, 100_000, Duration::from_millis(10), u64::MAX);
        for _ in 0..SAMPLES {
            rate.on_train(50, 25_000, Duration::from_millis(10), u64::MAX);
        }
        assert_eq!(rate.rate(), Some(2_500_000));
    }
}

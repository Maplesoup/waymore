//! The path's delivery rate, measured from frame trains (spike finding 63):
//! a frame's datagrams leave back to back or paced faster than the path, so
//! the spread with which they arrive is set by the slowest link
//! (packet-pair dispersion). The sender paces frames at [`PACING_GAIN`] times
//! the estimate and keeps bytes in flight under [`INFLIGHT_GAIN`] path
//! bandwidth-delay products, so a congestion window grown past the path's
//! capacity (quinn's BBR startup) can't fill the bottleneck's queue.

use std::collections::VecDeque;

/// Trains shorter than this say little.
pub const MIN_TRAIN_DATAGRAMS: u32 = 16;
/// Trains that arrived faster than this were bunched by the receiver.
pub const MIN_TRAIN_SPAN_US: u32 = 1_000;
pub const PACING_GAIN: f64 = 1.5;
pub const INFLIGHT_GAIN: f64 = 1.25;
/// A train arriving at least this fraction of its sending rate measured the
/// sender, not the path.
pub const SENDER_LIMITED: f64 = 0.8;
/// The estimate is the fastest of this many recent trains: a queue or a
/// competing flow can only spread a train out.
const SAMPLES: usize = 8;
/// Train samples count this long: small frames make no trains, so without
/// expiry one early low sample would cap a path for good.
pub const TRAIN_WINDOW_US: u64 = 10_000_000;

#[derive(Debug, Default, Clone)]
pub struct TrainRate {
    /// Bound: SAMPLES entries; the oldest is dropped (and any older than TRAIN_WINDOW_US).
    /// Recent train rates (when, bytes per second), newest last.
    samples: VecDeque<(u64, u64)>,
}

impl TrainRate {
    /// One frame's train: `bytes` arrived after its first datagram over
    /// `span_us`, sent at about `sent_rate` bytes per second. A train about as
    /// fast as it was sent only raises the estimate; one clearly slower
    /// measured the bottleneck. With no estimate there are no limits.
    pub fn on_train(&mut self, datagrams: u32, bytes: u64, span_us: u32, sent_rate: u64, now: u64) {
        self.expire(now);
        if datagrams < MIN_TRAIN_DATAGRAMS || span_us < MIN_TRAIN_SPAN_US {
            return;
        }
        let rate = bytes * 1_000_000 / u64::from(span_us);
        let path_limited = (rate as f64) < sent_rate as f64 * SENDER_LIMITED;
        if !path_limited && self.rate().is_none_or(|r| rate <= r) {
            return;
        }
        if self.samples.len() == SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back((now, rate));
    }

    /// Forgets samples older than [`TRAIN_WINDOW_US`].
    pub fn expire(&mut self, now: u64) {
        while self.samples.front().is_some_and(|(at, _)| at + TRAIN_WINDOW_US < now) {
            self.samples.pop_front();
        }
    }

    /// Bytes per second, while a train's measurement counts.
    pub fn rate(&self) -> Option<u64> {
        self.samples.iter().map(|(_, r)| *r).max()
    }

    pub fn pacing_rate(&self) -> Option<u64> {
        self.rate().map(|r| (r as f64 * PACING_GAIN) as u64)
    }

    /// The most bytes to keep in flight on a path with this minimum RTT.
    pub fn inflight_cap(&self, min_rtt_us: u64) -> Option<u64> {
        self.rate().map(|r| (r as f64 * min_rtt_us as f64 / 1e6 * INFLIGHT_GAIN) as u64)
    }
}

/// Acknowledgements are remembered this long, and measured over at least
/// [`ACK_MIN_SPAN_US`]: they arrive bunched (decoding, the queue releasing),
/// so a short span overstates the rate.
const ACK_WINDOW_US: u64 = 1_000_000;
const ACK_MIN_SPAN_US: u64 = 250_000;

/// The rate frames are acknowledged at. While frames arrive late the
/// bottleneck has a queue, so acknowledgements come at its service rate: a
/// delivery-rate measurement that small frames (too short for a train) can
/// give. Only for the codec choice, and only while frames are late: as an
/// in-flight cap it spirals down (docs/design/transport.md, finding 4).
#[derive(Debug, Default, Clone)]
pub struct AckRate {
    /// Bound: ACK_SAMPLES entries; the oldest is dropped.
    /// (when, bytes) of recent acknowledged frames, oldest first: the last
    /// ACK_WINDOW_US, and at most [`ACK_SAMPLES`] (each is a frame this host
    /// sent, so a second's worth is normally far fewer; past it the oldest
    /// goes, which only shortens the span measured over).
    recent: VecDeque<(u64, u64)>,
}

/// The most acknowledgements an [`AckRate`] remembers.
pub const ACK_SAMPLES: usize = 1024;

impl AckRate {
    pub fn on_ack(&mut self, now: u64, bytes: u64) {
        while self.recent.front().is_some_and(|(at, _)| at + ACK_WINDOW_US < now) || self.recent.len() >= ACK_SAMPLES {
            self.recent.pop_front();
        }
        self.recent.push_back((now, bytes));
    }

    /// Bytes per second over the remembered acknowledgements (the first's
    /// bytes left before the span began), once they span enough time.
    pub fn rate(&self) -> Option<u64> {
        let (first, last) = (self.recent.front()?, self.recent.back()?);
        let span = last.0.saturating_sub(first.0);
        if self.recent.len() < 4 || span < ACK_MIN_SPAN_US {
            return None;
        }
        let bytes: u64 = self.recent.iter().skip(1).map(|(_, b)| b).sum();
        Some(bytes * 1_000_000 / span)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ack_rate_keeps_at_most_its_samples() {
        let mut a = AckRate::default();
        for i in 0..(ACK_SAMPLES as u64 * 3) {
            a.on_ack(i, 1_000);
        }
        assert_eq!(a.recent.len(), ACK_SAMPLES);
        assert_eq!(a.rate(), None, "too short a span to say");
        // Every 0.5 ms: the cap binds before the 1 s window does.
        let mut a = AckRate::default();
        for i in 0..(ACK_SAMPLES as u64 * 3) {
            a.on_ack(i * 500, 1_000);
        }
        assert_eq!((a.recent.len(), a.rate()), (ACK_SAMPLES, Some(2_000_000)));
    }
}

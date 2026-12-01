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

#[derive(Debug, Default, Clone)]
pub struct TrainRate {
    /// Recent train rates, bytes per second, newest last.
    samples: VecDeque<u64>,
}

impl TrainRate {
    /// One frame's train: `bytes` arrived after its first datagram over
    /// `span_us`, sent at about `sent_rate` bytes per second. A train about as
    /// fast as it was sent only raises the estimate; one clearly slower
    /// measured the bottleneck. With no estimate there are no limits.
    pub fn on_train(&mut self, datagrams: u32, bytes: u64, span_us: u32, sent_rate: u64) {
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
        self.samples.push_back(rate);
    }

    /// Bytes per second, once a train has measured the path.
    pub fn rate(&self) -> Option<u64> {
        self.samples.iter().copied().max()
    }

    pub fn pacing_rate(&self) -> Option<u64> {
        self.rate().map(|r| (r as f64 * PACING_GAIN) as u64)
    }

    /// The most bytes to keep in flight on a path with this minimum RTT.
    pub fn inflight_cap(&self, min_rtt_us: u64) -> Option<u64> {
        self.rate().map(|r| (r as f64 * min_rtt_us as f64 / 1e6 * INFLIGHT_GAIN) as u64)
    }
}

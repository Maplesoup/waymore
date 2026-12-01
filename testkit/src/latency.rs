//! Input-to-picture latency, as the probe measures it: an input counts from
//! when it was sent to the first decoded picture that reflects it (the
//! picture's `input_seq` at or past it). Times come in as values.

use std::{collections::BTreeMap, time::Duration};

#[derive(Debug, Default)]
pub struct Latency {
    /// Inputs waiting for a picture: seq -> when sent.
    pending: BTreeMap<u64, Duration>,
    pub samples: Vec<Duration>,
}

impl Latency {
    pub fn sent(&mut self, seq: u64, at: Duration) {
        self.pending.insert(seq, at);
    }

    /// A picture reflecting inputs up to `input_seq` was decoded at `at`.
    pub fn picture(&mut self, input_seq: u64, at: Duration) {
        let rest = self.pending.split_off(&(input_seq + 1));
        for (_, sent) in std::mem::replace(&mut self.pending, rest) {
            self.samples.push(at.saturating_sub(sent));
        }
    }

    /// "N samples, M missed, S stalls (>p50+50ms) | p50 … | p95 … | p99 … | max …",
    /// the spike probe's format, so runs compare line by line.
    pub fn summary(&self) -> String {
        let mut s = self.samples.clone();
        s.sort();
        let pct = |p: f64| s.get(((s.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or_default();
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let stalls = s.iter().filter(|&&x| x > pct(0.5) + Duration::from_millis(50)).count();
        format!(
            "{} samples, {} missed, {stalls} stalls (>p50+50ms) | p50 {:.1} ms | p95 {:.1} ms | p99 {:.1} ms | max {:.1} ms",
            s.len(),
            self.pending.len(),
            ms(pct(0.5)),
            ms(pct(0.95)),
            ms(pct(0.99)),
            ms(s.last().copied().unwrap_or_default())
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_answers_every_input_it_reflects() {
        let ms = Duration::from_millis;
        let mut l = Latency::default();
        l.sent(1, ms(0));
        l.sent(3, ms(10));
        l.sent(5, ms(20));
        l.picture(3, ms(30));
        assert_eq!(l.samples, [ms(30), ms(20)]);
        l.picture(4, ms(40));
        assert_eq!(l.samples.len(), 2, "5 isn't reflected yet");
        assert!(l.summary().starts_with("2 samples, 1 missed"));
    }
}

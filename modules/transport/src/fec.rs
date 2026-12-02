//! Repair counts, the loss estimate, and rebuilding frames from symbols.

use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
use pw_proto::vp::FrameSymbol;

use crate::{ErasureCoder, FecError};

/// Lowest loss repairs are sized for: on a clean link small frames then get
/// no repairs at all, and a rare loss costs a NACK round trip (finding 20).
pub const LOSS_FLOOR: f64 = 1e-4;
/// Highest loss repairs are sized for, and above which frames go back to the
/// stream: loss that high is congestion, which repair data only worsens.
pub const MAX_FEC_LOSS: f64 = 0.05;
/// Loss below which frames return to datagrams after falling back.
pub const RESUME_FEC_LOSS: f64 = 0.02;
/// Loss assumed before anything is measured: the first keyframe is well
/// protected; measurements pull it down within a second or so.
pub const INITIAL_LOSS: f64 = 0.02;
/// Packets a loss sample covers.
const SAMPLE_PACKETS: u64 = 300;

/// Repair symbols for `k` sources: the fewest that keep the chance of losing
/// more than that many of the k + r under `target`, with independent loss at
/// `loss`; capped at k. A single-symbol frame always gets one: it's usually
/// the answer to a keypress and often has nothing behind it to prove it lost.
pub fn repair_count(k: usize, loss: f64, target: f64) -> usize {
    let p = loss.clamp(LOSS_FLOOR, MAX_FEC_LOSS);
    let min = usize::from(k <= 1);
    (min..k.max(1)).find(|&r| binomial_tail(k + r, p, r) <= target).unwrap_or(k.max(1))
}

/// P(X > r) for X ~ Binomial(n, p).
fn binomial_tail(n: usize, p: f64, r: usize) -> f64 {
    let mut pmf = (1.0 - p).powi(n as i32);
    let mut cdf = pmf;
    for i in 0..r {
        pmf *= (n - i) as f64 / (i + 1) as f64 * p / (1.0 - p);
        cdf += pmf;
    }
    (1.0 - cdf).max(0.0)
}

/// The path's packet loss, from the transport's counters, smoothed over
/// samples of [`SAMPLE_PACKETS`] packets.
#[derive(Clone, Debug)]
pub struct LossEstimate {
    last: Option<(u64, u64)>,
    rate: f64,
}

impl Default for LossEstimate {
    fn default() -> Self {
        Self::starting_at(INITIAL_LOSS)
    }
}

impl LossEstimate {
    /// Starting from a loss rate measured earlier on this path.
    pub fn starting_at(rate: f64) -> Self {
        Self { last: None, rate: rate.clamp(LOSS_FLOOR, 1.0) }
    }

    /// Takes the transport's lost and sent packet counts; returns the estimate.
    pub fn update(&mut self, lost: u64, sent: u64) -> f64 {
        match self.last {
            None => self.last = Some((lost, sent)),
            Some((l, s)) if sent.saturating_sub(s) >= SAMPLE_PACKETS => {
                let sample = lost.saturating_sub(l) as f64 / (sent - s) as f64;
                self.rate = 0.7 * self.rate + 0.3 * sample;
                self.last = Some((lost, sent));
            }
            Some(_) => {}
        }
        self.rate
    }

    pub fn rate(&self) -> f64 {
        self.rate
    }
}

struct Partial {
    len: usize,
    k: usize,
    r: usize,
    size: usize,
    /// When the latest symbol arrived (big frames are paced out).
    last_seen: u64,
    sources: Vec<u8>,
    present: Vec<bool>,
    have: usize,
    repairs: Vec<(usize, Bytes)>,
}

/// How many frames past the oldest undelivered one a window's symbols may
/// be for (the default [`Assembler`] window). The host has at most
/// `MAX_UNACKED` (16) frames of a window waiting for an ack, plus a few
/// refresh bands, so a correct host stays well inside it.
pub const FRAMES_AHEAD: u64 = 64;

/// Collects one window's symbols and rebuilds each frame once.
///
/// Bounded state: frames more than its window ahead of the floor are
/// refused, and a frame's shape must be one the sender makes (at most
/// [`crate::MAX_FEC_FRAME`] bytes, symbols sized to fit it, at most k
/// repairs), so it holds at most window × about `MAX_FEC_FRAME` bytes. A
/// symbol over either limit is an error and allocates nothing.
pub struct Assembler {
    window: u64,
    /// Bytes allocated for unfinished frames.
    bytes: usize,
    partial: BTreeMap<u64, Partial>,
    /// Frames below this are done (delivered or given up on).
    floor: u64,
    /// Frames at or above the floor already rebuilt.
    done: BTreeSet<u64>,
    /// The highest frame a repair symbol arrived for: every symbol of an
    /// earlier frame has been sent (repairs are queued behind everything).
    latest_repair: Option<u64>,
    /// The highest frame any symbol arrived for: every source symbol of an
    /// earlier frame has been sent.
    latest: Option<u64>,
    /// Repair counts known from a frame's symbols or the next one's `prev_r`.
    known_r: BTreeMap<u64, u16>,
    /// Frames that needed repairs.
    pub repaired: u64,
}

impl Assembler {
    /// Frames from `first` on, at most [`FRAMES_AHEAD`] ahead.
    pub fn new(first: u64) -> Self {
        Self::with_window(first, FRAMES_AHEAD)
    }

    /// Frames from `first` on, at most `window` ahead of the oldest
    /// undelivered one.
    pub fn with_window(first: u64, window: u64) -> Self {
        Self {
            window: window.max(1),
            bytes: 0,
            partial: BTreeMap::new(),
            floor: first,
            done: BTreeSet::new(),
            latest_repair: None,
            latest: None,
            known_r: BTreeMap::new(),
            repaired: 0,
        }
    }

    /// Adds a symbol that arrived at `now`; returns the rebuilt frame object
    /// the first time its frame completes.
    pub fn push<E: ErasureCoder>(&mut self, coder: &mut E, s: &FrameSymbol, now: u64) -> Result<Option<Bytes>, FecError> {
        if s.seq >= self.floor && s.seq - self.floor >= self.window {
            return Err(FecError(format!("frame {} is {} or more past frame {}", s.seq, self.window, self.floor)));
        }
        if let Err(why) = shape_ok(s) {
            return Err(FecError(format!("frame {}: {why}", s.seq)));
        }
        if s.index >= s.k {
            self.latest_repair = self.latest_repair.max(Some(s.seq));
        }
        self.latest = self.latest.max(Some(s.seq));
        if s.seq >= self.floor {
            self.known_r.insert(s.seq, s.r);
        }
        if let Some(prev) = s.prev_r
            && s.seq > self.floor
        {
            self.known_r.insert(s.seq - 1, prev);
        }
        if s.seq < self.floor || self.done.contains(&s.seq) {
            return Ok(None);
        }
        let (k, r, size) = (usize::from(s.k), usize::from(s.r), s.data.len());
        let bytes = &mut self.bytes;
        let p = self.partial.entry(s.seq).or_insert_with(|| {
            *bytes += k * size;
            Partial {
                len: s.len as usize,
                k,
                r,
                size,
                last_seen: now,
                sources: vec![0; k * size],
                present: vec![false; k],
                have: 0,
                repairs: Vec::new(),
            }
        });
        if (p.k, p.r, p.size, p.len) != (k, r, size, s.len as usize) {
            return Err(FecError(format!("frame {}: symbols disagree on its shape", s.seq)));
        }
        p.last_seen = now;
        let index = usize::from(s.index);
        if index < k {
            if !p.present[index] {
                p.present[index] = true;
                p.sources[index * size..(index + 1) * size].copy_from_slice(&s.data);
                p.have += 1;
            }
        } else if !p.repairs.iter().any(|(i, _)| *i == index - k) {
            p.repairs.push((index - k, s.data.clone()));
            p.have += 1;
        }
        if p.have < k {
            return Ok(None);
        }
        let mut p = self.partial.remove(&s.seq).expect("present");
        self.bytes -= p.k * p.size;
        self.done.insert(s.seq);
        if p.present.iter().any(|&b| !b) {
            self.repaired += 1;
            let repairs: Vec<(usize, &[u8])> = p.repairs.iter().map(|(i, d)| (*i, &d[..])).collect();
            coder.decode(k, r, size, &mut p.sources, &p.present, &repairs)?;
        }
        p.sources.truncate(p.len);
        Ok(Some(Bytes::from(p.sources)))
    }

    /// Forgets everything below `seq` (delivered).
    pub fn advance(&mut self, seq: u64) {
        self.floor = self.floor.max(seq);
        let keep = self.partial.split_off(&self.floor);
        self.bytes -= self.partial.values().map(|p| p.k * p.size).sum::<usize>();
        self.partial = keep;
        self.done = self.done.split_off(&self.floor);
        self.known_r = self.known_r.split_off(&self.floor);
    }

    /// Unfinished frames whose missing symbols must have been lost, because
    /// everything they'll ever get has been sent: frames below the latest
    /// with a repair symbol, and frames sent without repairs below the latest
    /// with any symbol. Includes frames none of whose symbols arrived, but
    /// only frames known to have gone as datagrams (a frame on the stream
    /// arrives by itself).
    pub fn proven_lost(&self) -> impl Iterator<Item = u64> + '_ {
        let all_sent = self.latest_repair.map_or(self.floor, |s| s.max(self.floor));
        let sources_sent = self.latest.map_or(self.floor, |s| s.max(self.floor));
        (self.floor..sources_sent)
            .filter(move |seq| !self.done.contains(seq) && self.known_r.get(seq).is_some_and(|&r| *seq < all_sent || r == 0))
    }

    /// Unfinished frames with no new symbol since `cutoff`.
    pub fn stuck(&self, cutoff: u64) -> impl Iterator<Item = u64> + '_ {
        self.partial.iter().filter(move |(_, p)| p.last_seen < cutoff).map(|(&seq, _)| seq)
    }

    /// Bytes allocated for unfinished frames.
    pub fn partial_bytes(&self) -> usize {
        self.bytes
    }

    /// The bytes a symbol would allocate if it starts a frame (0 if its
    /// frame is already started or finished).
    pub fn would_allocate(&self, s: &FrameSymbol) -> usize {
        if s.seq < self.floor || self.done.contains(&s.seq) || self.partial.contains_key(&s.seq) {
            0
        } else {
            usize::from(s.k) * s.data.len()
        }
    }

    pub fn has_partial(&self) -> bool {
        !self.partial.is_empty()
    }
}

/// Whether a symbol's frame has a shape the sender makes: the frame at most
/// `MAX_FEC_FRAME` bytes, cut into k symbols of the smallest even size that
/// holds it, with at most max(k, 1) repairs (`repair_count`'s ceiling).
fn shape_ok(s: &FrameSymbol) -> Result<(), &'static str> {
    let (k, r, size, len) = (usize::from(s.k), usize::from(s.r), s.data.len(), s.len as usize);
    if len > crate::MAX_FEC_FRAME {
        return Err("larger than a datagram frame can be");
    }
    // size = ceil(len / k) rounded up to even, so k × size < len + 2k.
    if k * size >= len + 2 * k {
        return Err("symbols larger than the frame needs");
    }
    if r > k.max(1) {
        return Err("more repairs than the sender makes");
    }
    Ok(())
}

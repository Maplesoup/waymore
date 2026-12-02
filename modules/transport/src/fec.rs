//! Repair counts, the loss estimate, and rebuilding frames from symbols.

use bytes::{Bytes, BytesMut};
use pw_arena::Arena;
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

/// One frame's slot in the [`Assembler`]'s ring. Its lists keep their
/// memory from frame to frame; the frame's bytes come from the arena.
#[derive(Default)]
struct Slot {
    /// The frame it holds, if any frame at or above the floor has used it.
    seq: Option<u64>,
    /// Its repair count, known from its symbols or the next frame's `prev_r`.
    known_r: Option<u16>,
    /// Rebuilt already.
    done: bool,
    /// Rebuilding: (len, k, r, size), when the latest symbol arrived (big
    /// frames are paced out), and the source symbols so far.
    shape: (usize, usize, usize, usize),
    last_seen: u64,
    sources: Option<BytesMut>,
    /// Bound: one per source symbol of the frame: k, at most what MAX_FEC_FRAME needs (shape_ok).
    present: Vec<bool>,
    have: usize,
    /// Bound: at most max(k, 1) repair symbols (shape_ok); duplicates aren't kept.
    repairs: Vec<(usize, Bytes)>,
}

impl Slot {
    /// Empty, for frame `seq`; returns the bytes it let go of.
    fn reset(&mut self, seq: Option<u64>) -> usize {
        let freed = if self.sources.take().is_some() { self.shape.1 * self.shape.3 } else { 0 };
        self.seq = seq;
        self.known_r = None;
        self.done = false;
        self.present.clear();
        self.have = 0;
        self.repairs.clear();
        freed
    }

    fn partial(&self) -> bool {
        self.sources.is_some()
    }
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
/// symbol over either limit is an error and allocates nothing. What it
/// knows of each frame sits in a ring of `window` slots made up front (frame
/// `seq` in slot `seq % window`), so symbols allocate no bookkeeping; the
/// frames' bytes are carved from the caller's arena.
pub struct Assembler {
    window: u64,
    /// Bytes held for unfinished frames.
    bytes: usize,
    /// Bound: `window` slots made up front; a symbol `window` or more frames ahead of the floor is refused.
    slots: Box<[Slot]>,
    /// Frames below this are done (delivered or given up on).
    floor: u64,
    /// The highest frame a repair symbol arrived for: every symbol of an
    /// earlier frame has been sent (repairs are queued behind everything).
    latest_repair: Option<u64>,
    /// The highest frame any symbol arrived for: every source symbol of an
    /// earlier frame has been sent.
    latest: Option<u64>,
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
        let window = window.max(1);
        Self {
            window,
            bytes: 0,
            slots: (0..window).map(|_| Slot::default()).collect(),
            floor: first,
            latest_repair: None,
            latest: None,
            repaired: 0,
        }
    }

    /// Frame `seq`'s slot, if `seq` is in the window: emptied first if it
    /// held an older frame.
    fn slot(&mut self, seq: u64) -> Option<&mut Slot> {
        slot_in(&mut self.slots, self.window, self.floor, &mut self.bytes, seq)
    }

    /// Frame `seq`'s slot if it holds that frame.
    fn get(&self, seq: u64) -> Option<&Slot> {
        let slot = &self.slots[(seq % self.window) as usize];
        (slot.seq == Some(seq) && seq >= self.floor).then_some(slot)
    }

    /// Adds a symbol that arrived at `now`; returns the rebuilt frame object
    /// the first time its frame completes (its bytes carved from `arena`).
    pub fn push<E: ErasureCoder>(
        &mut self,
        coder: &mut E,
        arena: &mut Arena,
        s: &FrameSymbol,
        now: u64,
    ) -> Result<Option<Bytes>, FecError> {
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
        if let Some(prev) = s.prev_r
            && s.seq > self.floor
            && let Some(slot) = self.slot(s.seq - 1)
        {
            slot.known_r = Some(prev);
        }
        let Some(slot) = slot_in(&mut self.slots, self.window, self.floor, &mut self.bytes, s.seq) else { return Ok(None) };
        slot.known_r = Some(s.r);
        if slot.done {
            return Ok(None);
        }
        let (k, r, size, len) = (usize::from(s.k), usize::from(s.r), s.data.len(), s.len as usize);
        if !slot.partial() {
            slot.shape = (len, k, r, size);
            slot.sources = Some(arena.take_zeroed(k * size));
            slot.present.resize(k, false);
            self.bytes += k * size;
        }
        if slot.shape != (len, k, r, size) {
            return Err(FecError(format!("frame {}: symbols disagree on its shape", s.seq)));
        }
        slot.last_seen = now;
        let index = usize::from(s.index);
        if index < k {
            if !slot.present[index] {
                slot.present[index] = true;
                slot.sources.as_mut().expect("partial")[index * size..(index + 1) * size].copy_from_slice(&s.data);
                slot.have += 1;
            }
        } else if !slot.repairs.iter().any(|(i, _)| *i == index - k) {
            slot.repairs.push((index - k, s.data.clone()));
            slot.have += 1;
        }
        if slot.have < k {
            return Ok(None);
        }
        let mut sources = slot.sources.take().expect("partial");
        self.bytes -= k * size;
        slot.done = true;
        let decoded = if slot.present.iter().any(|&b| !b) {
            self.repaired += 1;
            let repairs: Vec<(usize, &[u8])> = slot.repairs.iter().map(|(i, d)| (*i, &d[..])).collect();
            coder.decode(k, r, size, &mut sources, &slot.present, &repairs)
        } else {
            Ok(())
        };
        slot.present.clear();
        slot.repairs.clear();
        decoded?;
        sources.truncate(len);
        Ok(Some(sources.freeze()))
    }

    /// Forgets everything below `seq` (delivered).
    pub fn advance(&mut self, seq: u64) {
        let old = self.floor;
        self.floor = self.floor.max(seq);
        // The slots of frames now below the floor (all of them, past a window).
        for done in old..self.floor.min(old + self.window) {
            let slot = &mut self.slots[(done % self.window) as usize];
            if slot.seq.is_some_and(|s| s < self.floor) {
                self.bytes -= slot.reset(None);
            }
        }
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
            .filter(move |&seq| self.get(seq).is_some_and(|slot| !slot.done && slot.known_r.is_some_and(|r| seq < all_sent || r == 0)))
    }

    /// Unfinished frames with no new symbol since `cutoff`, in order.
    pub fn stuck(&self, cutoff: u64) -> impl Iterator<Item = u64> + '_ {
        (self.floor..self.floor + self.window)
            .filter(move |&seq| self.get(seq).is_some_and(|slot| slot.partial() && slot.last_seen < cutoff))
    }

    /// Bytes held for unfinished frames.
    pub fn partial_bytes(&self) -> usize {
        self.bytes
    }

    /// The bytes a symbol would take if it starts a frame (0 if its frame is
    /// already started or finished).
    pub fn would_allocate(&self, s: &FrameSymbol) -> usize {
        if s.seq < self.floor || self.get(s.seq).is_some_and(|slot| slot.done || slot.partial()) {
            0
        } else {
            usize::from(s.k) * s.data.len()
        }
    }

    pub fn has_partial(&self) -> bool {
        self.slots.iter().any(Slot::partial)
    }
}

/// [`Assembler::slot`], on its parts (so the slot and the byte count can be
/// used together).
fn slot_in<'a>(slots: &'a mut [Slot], window: u64, floor: u64, bytes: &mut usize, seq: u64) -> Option<&'a mut Slot> {
    if seq < floor || seq - floor >= window {
        return None;
    }
    let slot = &mut slots[(seq % window) as usize];
    if slot.seq != Some(seq) {
        *bytes -= slot.reset(Some(seq));
    }
    Some(slot)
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

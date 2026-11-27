//! Forward error correction for frames sent as datagrams.
//!
//! A frame (its postcard header followed by the payload) is cut into K equal
//! source symbols that each fit one datagram, plus R Reed-Solomon repair
//! symbols. Any K of the K+R rebuild the frame, so up to R lost datagrams
//! cost nothing instead of a retransmission round trip. The sender sends the
//! source symbols at once and the repair symbols a few milliseconds later, so
//! a short burst of loss doesn't take out both.

use std::{collections::BTreeMap, time::Instant};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::{FrameHeader, WindowId};

/// Largest frame sent with FEC; bigger frames (lossless video keyframes) go on
/// the reliable stream, where FEC would cost more than it saves.
pub const MAX_FEC_FRAME: usize = 256 << 10;
/// Room for a symbol's own header inside a datagram.
const SYMBOL_OVERHEAD: usize = 32;

/// One datagram: symbol `index` of frame `seq`. Indices below `k` are source
/// symbols, the rest repair symbols.
#[derive(Serialize, Deserialize, Debug)]
pub struct Symbol<'a> {
    pub window: WindowId,
    pub seq: u64,
    /// Length of the whole frame object, before padding.
    pub len: u32,
    pub k: u16,
    pub r: u16,
    pub index: u16,
    /// Repair count of frame `seq - 1` if it was sent as datagrams, else
    /// [`NO_PREV`]. A frame sent with no repairs is all source symbols, all
    /// sent before any symbol of the next frame, so the receiver can tell it
    /// was lost as soon as anything later arrives.
    pub prev_r: u16,
    #[serde(borrow)]
    pub data: &'a [u8],
}

/// [`Symbol::prev_r`] when the previous frame went on the reliable stream (or
/// there was none).
pub const NO_PREV: u16 = u16::MAX;

/// Lowest loss rate repairs are sized for. Low enough that on a clean link
/// small frames get no repair symbols at all (a frame of k symbols needs one
/// once k × floor exceeds the target), so FEC costs almost nothing there; a
/// rare loss then costs a NACK round trip instead.
pub const LOSS_FLOOR: f64 = 1e-4;
/// Highest loss rate repairs are sized for, and above which senders should
/// stop using FEC and fall back to the reliable stream. Loss above this is
/// mostly congestion (a full bottleneck queue): adding repair data then only
/// makes it worse (at a 3 Mbit/s bottleneck, uncapped sizing spiralled to 55%
/// measured loss and 100% overhead), and datagram frames that do get lost
/// wait behind the datagram queue for their resend.
pub const MAX_FEC_LOSS: f64 = 0.05;
/// Loss rate below which senders return to FEC after falling back.
pub const RESUME_FEC_LOSS: f64 = 0.02;
/// Loss rate assumed before anything is measured: pessimistic, so the first
/// keyframe is well protected; measurements pull it down within a second or so.
pub const INITIAL_LOSS: f64 = 0.02;

/// Repair symbols for `k` source symbols: the fewest that keep the chance of
/// losing more than that many of the k + r datagrams under `target`, with
/// independent loss at rate `loss`. Capped at k (100%).
///
/// Frames of two or more symbols may get none (on a clean link). A
/// single-symbol frame always gets one: it's typically the answer to a
/// keypress, costs a few hundred bytes, and often has no later frame behind it
/// to prove it lost, so losing it would wait for the sender's timeout. That
/// matters most when the loss estimate is stale (low traffic, or a path that
/// just got worse).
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

/// Packet loss rate from quinn's path counters, smoothed over windows of a
/// few hundred packets.
pub struct LossEstimate {
    last: Option<(u64, u64)>,
    rate: f64,
}

impl Default for LossEstimate {
    fn default() -> Self {
        Self { last: None, rate: INITIAL_LOSS }
    }
}

impl LossEstimate {
    /// Starts from a loss rate measured earlier on this path.
    pub fn starting_at(rate: f64) -> Self {
        Self { last: None, rate: rate.clamp(LOSS_FLOOR, MAX_FEC_LOSS) }
    }

    pub fn update(&mut self, stats: &quinn::ConnectionStats) -> f64 {
        let now = (stats.path.lost_packets, stats.path.sent_packets);
        match self.last {
            None => self.last = Some(now),
            Some((lost, sent)) if now.1 - sent >= 300 => {
                let sample = (now.0 - lost) as f64 / (now.1 - sent) as f64;
                self.rate = 0.7 * self.rate + 0.3 * sample;
                self.last = Some(now);
            }
            Some(_) => {}
        }
        self.rate
    }
}

/// Datagrams for one frame: (source symbols, repair symbols). `max_datagram`
/// is the path's current datagram size limit.
/// `loss` and `target` set the repair count (see [`repair_count`]); `prev_r`
/// is the previous frame's (see [`Symbol::prev_r`]).
pub fn encode(
    header: &FrameHeader,
    payload: &[u8],
    max_datagram: usize,
    loss: f64,
    target: f64,
    prev_r: u16,
) -> Result<(Vec<Bytes>, Vec<Bytes>)> {
    let mut object = postcard::to_stdvec(header)?;
    object.extend_from_slice(payload);
    let max_size = (max_datagram.saturating_sub(SYMBOL_OVERHEAD)) & !1;
    ensure!(max_size >= 64, "datagrams too small for FEC ({max_datagram} bytes)");
    let len = object.len() as u32;
    let k = object.len().div_ceil(max_size);
    // Equal symbols just big enough for the frame, so padding stays under k * 2 bytes.
    let size = object.len().div_ceil(k).next_multiple_of(2);
    let r = repair_count(k, loss, target);
    ensure!(k + r <= u16::MAX as usize, "frame too large for FEC");
    object.resize(k * size, 0);
    let sources: Vec<&[u8]> = object.chunks_exact(size).collect();
    // reed-solomon-simd rejects zero recovery shards.
    let repairs = if r == 0 { Vec::new() } else { reed_solomon_simd::encode(k, r, &sources)? };

    let datagram = |index: usize, data: &[u8]| -> Result<Bytes> {
        let symbol = Symbol {
            window: header.window,
            seq: header.seq,
            len,
            k: k as u16,
            r: r as u16,
            index: index as u16,
            prev_r,
            data,
        };
        Ok(postcard::to_stdvec(&symbol)?.into())
    };
    let sources = sources.iter().enumerate().map(|(i, d)| datagram(i, d)).collect::<Result<_>>()?;
    let repairs = repairs.iter().enumerate().map(|(i, d)| datagram(k + i, d)).collect::<Result<_>>()?;
    Ok((sources, repairs))
}

pub fn parse(datagram: &[u8]) -> Result<Symbol<'_>> {
    postcard::from_bytes(datagram).context("bad FEC symbol")
}

/// Splits a rebuilt frame object into its header and payload.
pub fn split_frame(object: Bytes) -> Result<(FrameHeader, Bytes)> {
    let (header, rest) = postcard::take_from_bytes::<FrameHeader>(&object)?;
    let payload = object.slice_ref(rest);
    ensure!(payload.len() == header.payload_len as usize, "frame length mismatch");
    Ok((header, payload))
}

struct Partial {
    len: usize,
    k: usize,
    r: usize,
    /// When the latest symbol arrived (large frames are paced out over time).
    last_seen: Instant,
    sources: BTreeMap<usize, Vec<u8>>,
    repairs: BTreeMap<usize, Vec<u8>>,
}

/// Collects one window's symbols and rebuilds each frame once.
#[derive(Default)]
pub struct Assembler {
    partial: BTreeMap<u64, Partial>,
    /// Frames below this are done (delivered or given up on).
    floor: u64,
    /// Frames at or above the floor already rebuilt.
    done: std::collections::BTreeSet<u64>,
    /// Frames that needed at least one repair symbol.
    pub repaired: u64,
    /// Highest frame seq a repair symbol has arrived for. Each frame's repair
    /// symbols are queued after its source symbols and after everything queued
    /// before them, so every symbol of an earlier frame has been sent by now.
    latest_repair: Option<u64>,
    /// Highest frame seq any symbol has arrived for. Source symbols go out at
    /// once, in frame order, so every source symbol of an earlier frame has
    /// been sent by now (its repairs may still be on the way).
    latest: Option<u64>,
    /// Repair counts learned from a frame's own symbols or the next frame's
    /// `prev_r`, for frames at or above the floor.
    known_r: BTreeMap<u64, u16>,
}

impl Assembler {
    /// Adds a symbol; returns the rebuilt frame object the first time its frame completes.
    pub fn push(&mut self, symbol: &Symbol<'_>) -> Result<Option<Bytes>> {
        if symbol.index >= symbol.k {
            self.latest_repair = self.latest_repair.max(Some(symbol.seq));
        }
        self.latest = self.latest.max(Some(symbol.seq));
        self.known_r.insert(symbol.seq, symbol.r);
        if symbol.prev_r != NO_PREV && symbol.seq > 0 {
            self.known_r.insert(symbol.seq - 1, symbol.prev_r);
        }
        if symbol.seq < self.floor || self.done.contains(&symbol.seq) {
            return Ok(None);
        }
        let (k, r) = (symbol.k as usize, symbol.r as usize);
        let p = self.partial.entry(symbol.seq).or_insert_with(|| Partial {
            len: symbol.len as usize,
            k,
            r,
            last_seen: Instant::now(),
            sources: BTreeMap::new(),
            repairs: BTreeMap::new(),
        });
        p.last_seen = Instant::now();
        let index = symbol.index as usize;
        if index < k {
            p.sources.entry(index).or_insert_with(|| symbol.data.to_vec());
        } else {
            p.repairs.entry(index - k).or_insert_with(|| symbol.data.to_vec());
        }
        if p.sources.len() + p.repairs.len() < p.k {
            return Ok(None);
        }
        let p = self.partial.remove(&symbol.seq).expect("present");
        self.done.insert(symbol.seq);
        let mut object = Vec::with_capacity(p.k * symbol.data.len());
        if p.sources.len() == p.k {
            for data in p.sources.values() {
                object.extend_from_slice(data);
            }
        } else {
            self.repaired += 1;
            let restored = reed_solomon_simd::decode(
                p.k,
                p.r,
                p.sources.iter().map(|(&i, d)| (i, d)),
                p.repairs.iter().map(|(&i, d)| (i, d)),
            )?;
            for i in 0..p.k {
                object.extend_from_slice(p.sources.get(&i).or_else(|| restored.get(&i)).context("symbol not restored")?);
            }
        }
        object.truncate(p.len);
        Ok(Some(object.into()))
    }

    /// Forgets everything below `seq` (frames already delivered).
    pub fn advance(&mut self, seq: u64) {
        self.floor = self.floor.max(seq);
        self.partial = self.partial.split_off(&self.floor);
        self.done = self.done.split_off(&self.floor);
        self.known_r = self.known_r.split_off(&self.floor);
    }

    /// Incomplete frames whose missing symbols must have been lost, because
    /// every symbol they will ever get has been sent: frames below the latest
    /// frame with a repair symbol, and frames sent without repairs below the
    /// latest frame with any symbol. Includes frames none of whose symbols
    /// arrived.
    pub fn proven_lost(&self) -> impl Iterator<Item = u64> + '_ {
        let all_sent = self.latest_repair.map_or(self.floor, |s| s.max(self.floor));
        let sources_sent = self.latest.map_or(self.floor, |s| s.max(self.floor));
        (self.floor..sources_sent).filter(move |seq| {
            !self.done.contains(seq) && (*seq < all_sent || self.known_r.get(seq) == Some(&0))
        })
    }

    /// Incomplete frames that have had no new symbol since `cutoff`.
    pub fn stuck(&self, cutoff: Instant) -> impl Iterator<Item = u64> + '_ {
        self.partial.iter().filter(move |(_, p)| p.last_seen < cutoff).map(|(&seq, _)| seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Codec;

    fn frame(seq: u64, len: usize) -> (FrameHeader, Vec<u8>) {
        let payload: Vec<u8> = (0..len).map(|i| (i * 7 % 251) as u8).collect();
        let header = FrameHeader {
            window: 3,
            seq,
            width: 10,
            height: 10,
            codec: Codec::ZstdKey,
            encode_us: 0,
            input_seq: 0,
            payload_len: len as u32,
        };
        (header, payload)
    }

    #[test]
    fn rebuilds_from_any_k_symbols() {
        for len in [1, 500, 5_000, 70_000] {
            let (header, payload) = frame(1, len);
            let (sources, repairs) = encode(&header, &payload, 1200, 0.01, 1e-3, NO_PREV).unwrap();
            let (k, r) = (sources.len(), repairs.len());
            assert_eq!(r, repair_count(k, 0.01, 1e-3));
            // Lose the first r source symbols: only repairs can fill the gap.
            let mut asm = Assembler::default();
            let mut out = None;
            for d in sources.iter().skip(r).chain(&repairs) {
                if let Some(o) = asm.push(&parse(d).unwrap()).unwrap() {
                    assert!(out.is_none(), "rebuilt once");
                    out = Some(o);
                }
            }
            let (h, p) = split_frame(out.expect("rebuilt")).unwrap();
            assert_eq!((h.seq, &p[..]), (1, &payload[..]));
            assert_eq!(asm.repaired, 1);
        }
    }

    #[test]
    fn repair_count_follows_loss() {
        // 1% loss, 1e-3 target: one repair for tiny frames, more as frames grow.
        assert_eq!(repair_count(1, 0.01, 1e-3), 1);
        assert_eq!(repair_count(3, 0.01, 1e-3), 1);
        assert_eq!(repair_count(8, 0.01, 1e-3), 2);
        assert!(repair_count(60, 0.01, 1e-3) <= 6);
        // Clean link: one for single-symbol frames, none for small multi-symbol
        // frames, one once k x floor passes the target.
        assert_eq!(repair_count(1, 0.0, 1e-3), 1);
        assert_eq!(repair_count(2, 0.0, 1e-3), 0);
        assert_eq!(repair_count(8, 0.0, 1e-3), 0);
        assert_eq!(repair_count(60, 0.0, 1e-3), 1);
        // Heavy loss: sized for at most MAX_FEC_LOSS, capped at k.
        assert_eq!(repair_count(2, 0.4, 1e-6), 2);
        assert_eq!(repair_count(60, 0.4, 1e-3), repair_count(60, MAX_FEC_LOSS, 1e-3));
    }

    #[test]
    fn too_many_losses_stay_stuck_then_advance_forgets() {
        let (header, payload) = frame(5, 5_000);
        let (sources, repairs) = encode(&header, &payload, 1200, 0.01, 1e-3, NO_PREV).unwrap();
        let mut asm = Assembler::default();
        asm.advance(5); // frames 0-4 already delivered
        for d in sources.iter().skip(repairs.len() + 1).chain(&repairs) {
            assert!(asm.push(&parse(d).unwrap()).unwrap().is_none());
        }
        assert_eq!(asm.stuck(Instant::now() + std::time::Duration::from_secs(1)).collect::<Vec<_>>(), vec![5]);
        // A later frame's repair symbol proves frame 5's missing symbols were lost.
        assert_eq!(asm.proven_lost().count(), 0);
        let (h7, p7) = frame(7, 100);
        let (_, rep7) = encode(&h7, &p7, 1200, 0.01, 1e-3, NO_PREV).unwrap();
        asm.push(&parse(&rep7[0]).unwrap()).unwrap();
        assert_eq!(asm.proven_lost().collect::<Vec<_>>(), vec![5, 6]);
        asm.advance(8);
        assert_eq!(asm.proven_lost().count(), 0);
        assert_eq!(asm.stuck(Instant::now() + std::time::Duration::from_secs(1)).count(), 0);
    }

    #[test]
    fn frame_without_repairs_is_proven_lost_by_any_later_symbol() {
        let mut asm = Assembler::default();
        // Frame 0: two source symbols, no repairs, lost entirely.
        let (h0, p0) = frame(0, 2_000);
        let (s0, r0) = encode(&h0, &p0, 1200, 0.0, 1e-3, NO_PREV).unwrap();
        assert_eq!((s0.len(), r0.len()), (2, 0));
        // Frame 1's source symbol says frame 0 had no repairs: frame 0 is lost.
        let (h1, p1) = frame(1, 100);
        let (s1, _) = encode(&h1, &p1, 1200, 0.0, 1e-3, 0).unwrap();
        asm.push(&parse(&s1[0]).unwrap()).unwrap();
        assert_eq!(asm.proven_lost().collect::<Vec<_>>(), vec![0]);
        // A frame that had repairs isn't proven lost by a later source symbol:
        // its repairs, sent a few milliseconds after its sources, may still come.
        let mut asm = Assembler::default();
        let (s1, _) = encode(&h1, &p1, 1200, 0.0, 1e-3, 1).unwrap();
        asm.push(&parse(&s1[0]).unwrap()).unwrap();
        assert_eq!(asm.proven_lost().count(), 0);
    }
}

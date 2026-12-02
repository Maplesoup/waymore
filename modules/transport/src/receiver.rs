//! The viewer's side: rebuilds frames sent as datagrams, delivers every frame
//! once and in sequence, and reports what arrived and what didn't.

use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
use pw_proto::vp::{FrameSymbol, TransportFeedback, WindowId};

use crate::{Assembler, ErasureCoder, FRAMES_AHEAD, FecError};

/// An unfinished frame with no new symbol for this long counts as lost. Only
/// the newest frame needs it (later frames prove earlier ones lost), and it
/// stays short: a frame lost beyond repair holds the next back through
/// backpressure, so nothing later may come to prove it (finding 21).
pub const STUCK_AFTER_US: u64 = 50_000;
/// Slack for reordering before a frame proven lost is NACKed.
pub const REORDER_GRACE_US: u64 = 3_000;
/// About a QUIC packet's worth of stream data, to count a stream frame's packets.
const STREAM_PACKET: usize = 1_200;
/// How often [`FrameReceiver::tick`] wants calling while frames are pending.
pub const TICK_US: u64 = 2_000;

/// What a [`FrameReceiver`] holds at most (bounded state). A correct host
/// stays well inside each; past one, a symbol is refused with an error (the
/// caller drops it) and a frame is dropped and counted in
/// [`ReceiverStats::refused`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceiverLimits {
    /// Frames past the next undelivered one, per window.
    pub frames_ahead: u64,
    /// Windows with frames in flight.
    pub windows: usize,
    /// Bytes allocated for frames still being rebuilt, over all windows.
    pub partial_bytes: usize,
}

impl Default for ReceiverLimits {
    fn default() -> Self {
        // 64 MiB: 256 frames of the largest datagram frame, far more than a
        // host has in flight.
        Self { frames_ahead: FRAMES_AHEAD, windows: 1024, partial_bytes: 64 << 20 }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReceiverStats {
    pub symbols: u64,
    pub rebuilt: u64,
    pub repaired: u64,
    pub nacks: u64,
    pub duplicates: u64,
    /// Frames dropped for going past a limit.
    pub refused: u64,
}

#[derive(Default)]
struct Train {
    first: u64,
    last: u64,
    /// Bytes after the first datagram.
    bytes: u64,
    datagrams: u32,
}

struct WindowRx<T> {
    asm: Assembler,
    /// The next frame to deliver.
    next: u64,
    held: BTreeMap<u64, T>,
    lost_since: BTreeMap<u64, u64>,
    nacked: BTreeSet<u64>,
    trains: BTreeMap<u64, Train>,
}

impl<T> WindowRx<T> {
    fn new(frames_ahead: u64) -> Self {
        Self {
            asm: Assembler::with_window(1, frames_ahead),
            next: 1,
            held: BTreeMap::new(),
            lost_since: BTreeMap::new(),
            nacked: BTreeSet::new(),
            trains: BTreeMap::new(),
        }
    }
}

/// One host connection's frames, of any item type (decoded frames).
pub struct FrameReceiver<E, T> {
    coder: E,
    limits: ReceiverLimits,
    windows: BTreeMap<WindowId, WindowRx<T>>,
    pub stats: ReceiverStats,
}

impl<E: ErasureCoder, T> FrameReceiver<E, T> {
    pub fn new(coder: E) -> Self {
        Self::with_limits(coder, ReceiverLimits::default())
    }

    pub fn with_limits(coder: E, limits: ReceiverLimits) -> Self {
        Self { coder, limits, windows: BTreeMap::new(), stats: ReceiverStats::default() }
    }

    /// The window's state, made if there's room for another window.
    fn window(windows: &mut BTreeMap<WindowId, WindowRx<T>>, limits: ReceiverLimits, window: WindowId) -> Option<&mut WindowRx<T>> {
        if !windows.contains_key(&window) && windows.len() >= limits.windows {
            return None;
        }
        Some(windows.entry(window).or_insert_with(|| WindowRx::new(limits.frames_ahead)))
    }

    /// Bytes allocated for frames being rebuilt, over all windows.
    pub fn partial_bytes(&self) -> usize {
        self.windows.values().map(|w| w.asm.partial_bytes()).sum()
    }

    /// A symbol arrived at `now` in a datagram of `datagram_len` bytes.
    /// Returns the frame object when this symbol completes it (decode it,
    /// then hand it to [`Self::on_frame`]); its train goes to `feedback`.
    pub fn on_symbol(
        &mut self,
        s: &FrameSymbol,
        datagram_len: usize,
        now: u64,
        feedback: &mut Vec<TransportFeedback>,
    ) -> Result<Option<Bytes>, FecError> {
        self.stats.symbols += 1;
        let (limits, partial) = (self.limits, self.partial_bytes());
        let Some(w) = Self::window(&mut self.windows, limits, s.window) else {
            return Err(FecError(format!("window {}: more than {} windows", s.window, limits.windows)));
        };
        if s.seq < w.next {
            return Ok(None);
        }
        if s.seq - w.next >= limits.frames_ahead {
            return Err(FecError(format!("frame {} is {} or more past frame {}", s.seq, limits.frames_ahead, w.next)));
        }
        if partial + w.asm.would_allocate(s) > limits.partial_bytes {
            return Err(FecError(format!("frame {}: frames being rebuilt would pass {} bytes", s.seq, limits.partial_bytes)));
        }
        if s.index < s.k {
            let train = w.trains.entry(s.seq).or_default();
            if train.datagrams == 0 {
                train.first = now;
            } else {
                train.bytes += datagram_len as u64;
            }
            train.last = now;
            train.datagrams += 1;
        }
        let repaired = w.asm.repaired;
        let Some(object) = w.asm.push(&mut self.coder, s, now)? else { return Ok(None) };
        self.stats.rebuilt += 1;
        self.stats.repaired += w.asm.repaired - repaired;
        if let Some(t) = w.trains.remove(&s.seq) {
            let span_us = u32::try_from(t.last - t.first).unwrap_or(u32::MAX);
            let bytes = u32::try_from(t.bytes).unwrap_or(u32::MAX);
            feedback.push(TransportFeedback::Delivered { window: s.window, seq: s.seq, datagrams: t.datagrams, bytes, span_us });
        }
        Ok(Some(object))
    }

    /// Frame `seq` of `window` arrived (rebuilt, or on the stream). Frames
    /// now deliverable go to `ready` in order; a frame that must wait for an
    /// earlier one is reported received, so the host won't resend it.
    pub fn on_frame(&mut self, window: WindowId, seq: u64, frame: T, ready: &mut Vec<T>, feedback: &mut Vec<TransportFeedback>) {
        let frames_ahead = self.limits.frames_ahead;
        let Some(w) = Self::window(&mut self.windows, self.limits, window) else {
            self.stats.refused += 1;
            return;
        };
        if seq < w.next || w.held.contains_key(&seq) {
            self.stats.duplicates += 1;
            return;
        }
        if seq - w.next >= frames_ahead {
            self.stats.refused += 1;
            return;
        }
        w.held.insert(seq, frame);
        while let Some(f) = w.held.remove(&w.next) {
            ready.push(f);
            w.next += 1;
        }
        if w.held.contains_key(&seq) {
            feedback.push(TransportFeedback::Received { window, seq });
        }
        let next = w.next;
        w.asm.advance(next);
        w.nacked = w.nacked.split_off(&next);
        w.lost_since = w.lost_since.split_off(&next);
        w.trains = w.trains.split_off(&next);
    }

    /// A frame of `bytes` came on a stream, its bytes arriving over `span_us`:
    /// a train like a datagram frame's (the bottleneck spreads stream data the
    /// same way), reported if it's long enough to say anything. Without it a
    /// path whose frames all go on the stream (congestion loss pauses FEC)
    /// would never measure its rate.
    pub fn stream_train(&mut self, window: WindowId, seq: u64, bytes: usize, span_us: u64, feedback: &mut Vec<TransportFeedback>) {
        let packets = bytes / STREAM_PACKET;
        if packets < 16 {
            return;
        }
        feedback.push(TransportFeedback::Delivered {
            window,
            seq,
            datagrams: packets as u32,
            bytes: (bytes - STREAM_PACKET).min(u32::MAX as usize) as u32,
            span_us: span_us.min(u64::from(u32::MAX)) as u32,
        });
    }

    /// NACKs frames proven lost (after a reordering grace) or stuck.
    pub fn tick(&mut self, now: u64, feedback: &mut Vec<TransportFeedback>) {
        for (&window, w) in &mut self.windows {
            for seq in w.asm.proven_lost() {
                if !w.held.contains_key(&seq) {
                    w.lost_since.entry(seq).or_insert(now);
                }
            }
            let mut lost: Vec<u64> = w.asm.stuck(now.saturating_sub(STUCK_AFTER_US)).collect();
            lost.extend(w.lost_since.iter().filter(|&(_, &t)| now - t >= REORDER_GRACE_US).map(|(&seq, _)| seq));
            for seq in lost {
                if seq >= w.next && !w.held.contains_key(&seq) && w.nacked.insert(seq) {
                    self.stats.nacks += 1;
                    feedback.push(TransportFeedback::Nack { window, seq });
                }
            }
        }
    }

    /// Whether anything is pending that [`Self::tick`] may need to NACK.
    pub fn wants_tick(&self) -> bool {
        self.windows.values().any(|w| w.asm.has_partial() || !w.lost_since.is_empty() || !w.held.is_empty())
    }

    pub fn window_removed(&mut self, window: WindowId) {
        self.windows.remove(&window);
    }
}

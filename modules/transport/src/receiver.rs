//! The viewer's side: rebuilds frames sent as datagrams, delivers every frame
//! once and in sequence, and reports what arrived and what didn't.

use std::collections::BTreeMap;

use bytes::Bytes;
use pw_arena::Arena;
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

#[derive(Clone, Copy, Default)]
struct Train {
    first: u64,
    last: u64,
    /// Bytes after the first datagram.
    bytes: u64,
    datagrams: u32,
}

/// What a window knows of one frame it hasn't delivered.
struct RxSlot<T> {
    /// Arrived, waiting for an earlier frame.
    held: Option<T>,
    /// When it was found lost (NACKed after a grace for reordering).
    lost_since: Option<u64>,
    nacked: bool,
    train: Option<Train>,
}

impl<T> Default for RxSlot<T> {
    fn default() -> Self {
        Self { held: None, lost_since: None, nacked: false, train: None }
    }
}

/// One window's frames. Frames from `next` to `next + frames_ahead` (the
/// only ones accepted) each have a slot in a ring made up front, frame `seq`
/// in slot `seq % frames_ahead`; a slot is emptied as `next` passes it.
struct WindowRx<T> {
    asm: Assembler,
    /// The next frame to deliver.
    next: u64,
    /// Bound: `frames_ahead` slots made up front; a frame that far ahead of the next undelivered is refused.
    slots: Box<[RxSlot<T>]>,
    /// Slots holding a frame, and slots with a loss pending.
    held: usize,
    lost: usize,
}

impl<T> WindowRx<T> {
    fn new(frames_ahead: u64) -> Self {
        let frames_ahead = frames_ahead.max(1);
        Self {
            asm: Assembler::with_window(1, frames_ahead),
            next: 1,
            slots: (0..frames_ahead).map(|_| RxSlot::default()).collect(),
            held: 0,
            lost: 0,
        }
    }

    fn slot(&mut self, seq: u64) -> &mut RxSlot<T> {
        let n = self.slots.len() as u64;
        &mut self.slots[(seq % n) as usize]
    }

    fn holds(&self, seq: u64) -> bool {
        let n = self.slots.len() as u64;
        seq >= self.next && seq - self.next < n && self.slots[(seq % n) as usize].held.is_some()
    }
}

/// Frames are rebuilt in memory carved from arena chunks this big, and at
/// most [`ARENA_BYTES`] of them are kept (frames being rebuilt, and rebuilt
/// ones not yet dropped by the caller).
pub const ARENA_CHUNK: usize = 256 << 10;
pub const ARENA_BYTES: usize = 8 << 20;

/// One host connection's frames, of any item type (decoded frames).
pub struct FrameReceiver<E, T> {
    coder: E,
    limits: ReceiverLimits,
    /// Bound: `limits.windows`; a symbol or frame for another is refused.
    windows: BTreeMap<WindowId, WindowRx<T>>,
    arena: Arena,
    pub stats: ReceiverStats,
}

impl<E: ErasureCoder, T> FrameReceiver<E, T> {
    pub fn new(coder: E) -> Self {
        Self::with_limits(coder, ReceiverLimits::default())
    }

    pub fn with_limits(coder: E, limits: ReceiverLimits) -> Self {
        Self { coder, limits, windows: BTreeMap::new(), arena: Arena::new(ARENA_CHUNK, ARENA_BYTES), stats: ReceiverStats::default() }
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
            let train = w.slot(s.seq).train.get_or_insert_default();
            if train.datagrams == 0 {
                train.first = now;
            } else {
                train.bytes += datagram_len as u64;
            }
            train.last = now;
            train.datagrams += 1;
        }
        let repaired = w.asm.repaired;
        let Some(object) = w.asm.push(&mut self.coder, &mut self.arena, s, now)? else { return Ok(None) };
        self.stats.rebuilt += 1;
        self.stats.repaired += w.asm.repaired - repaired;
        if let Some(t) = w.slot(s.seq).train.take() {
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
        if seq < w.next || w.holds(seq) {
            self.stats.duplicates += 1;
            return;
        }
        if seq - w.next >= frames_ahead {
            self.stats.refused += 1;
            return;
        }
        w.slot(seq).held = Some(frame);
        w.held += 1;
        // Deliver what's in order, emptying each slot as `next` passes it.
        let old = w.next;
        while let Some(f) = w.slot(w.next).held.take() {
            w.held -= 1;
            ready.push(f);
            let next = w.next;
            let slot = w.slot(next);
            let was_lost = slot.lost_since.take().is_some();
            (slot.nacked, slot.train) = (false, None);
            w.lost -= usize::from(was_lost);
            w.next += 1;
        }
        if w.holds(seq) {
            feedback.push(TransportFeedback::Received { window, seq });
        }
        if w.next != old {
            let next = w.next;
            w.asm.advance(next);
        }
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
            let WindowRx { asm, next, slots, lost, .. } = w;
            let n = slots.len() as u64;
            for seq in asm.proven_lost() {
                let slot = &mut slots[(seq % n) as usize];
                if slot.held.is_none() && slot.lost_since.is_none() {
                    slot.lost_since = Some(now);
                    *lost += 1;
                }
            }
            // Stuck frames, then frames lost past the grace, each NACKed once.
            let mut nack = |slot: &mut RxSlot<T>, seq: u64| {
                if seq >= *next && slot.held.is_none() && !slot.nacked {
                    slot.nacked = true;
                    self.stats.nacks += 1;
                    feedback.push(TransportFeedback::Nack { window, seq });
                }
            };
            for seq in asm.stuck(now.saturating_sub(STUCK_AFTER_US)) {
                nack(&mut slots[(seq % n) as usize], seq);
            }
            for seq in *next..*next + n {
                let slot = &mut slots[(seq % n) as usize];
                if slot.lost_since.is_some_and(|t| now - t >= REORDER_GRACE_US) {
                    nack(slot, seq);
                }
            }
        }
    }

    /// Whether anything is pending that [`Self::tick`] may need to NACK.
    pub fn wants_tick(&self) -> bool {
        self.windows.values().any(|w| w.asm.has_partial() || w.lost > 0 || w.held > 0)
    }

    pub fn window_removed(&mut self, window: WindowId) {
        self.windows.remove(&window);
    }
}

//! The host's side: chooses how each frame travels and sends it again when
//! it doesn't arrive.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap, VecDeque},
};

use bytes::{BufMut, Bytes};
use pw_arena::Arena;
use pw_proto::vp::{FrameSymbol, HostDatagram, TransportFeedback, WindowId};

use crate::{
    ErasureCoder, FecError, LossEstimate, MAX_FEC_FRAME, MAX_FEC_LOSS, REPAIR_DELAY_US, RESUME_FEC_LOSS, SYMBOL_OVERHEAD, TrainRate,
    repair_count,
};

#[derive(Clone, Copy, Debug)]
pub struct SenderConfig {
    /// Send frames as datagrams with FEC (else always on the stream).
    pub fec: bool,
    /// The chance of a frame needing a resend that repairs are sized for
    /// (keyframes get a tenth of it).
    pub target: f64,
    /// The loss to assume at first (a path measured before, or [`crate::INITIAL_LOSS`]).
    pub initial_loss: f64,
    /// Cap bytes in flight by the measured delivery rate (else the congestion
    /// window alone), and pace by it.
    pub rate_control: bool,
}

impl Default for SenderConfig {
    fn default() -> Self {
        Self { fec: true, target: 1e-3, initial_loss: crate::INITIAL_LOSS, rate_control: true }
    }
}

/// The transport's view of the path, read when the sender acts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PathStats {
    pub rtt_us: u64,
    /// Congestion window, bytes.
    pub cwnd: u64,
    pub sent_packets: u64,
    pub lost_packets: u64,
    /// The largest datagram the path takes now (None: no datagrams).
    pub max_datagram: Option<usize>,
}

/// Bytes to write to a window's stream: (part of) a length-delimited frame message.
#[derive(Clone, Debug, PartialEq)]
pub struct StreamWrite {
    pub window: WindowId,
    pub bytes: Bytes,
}

/// What leaves next, at its time ([`FrameSender::poll`]).
#[derive(Clone, Debug, PartialEq)]
pub enum Outbound {
    Datagram(Bytes),
    Stream(StreamWrite),
}

/// Datagrams and stream pieces are carved from arena chunks this big, and
/// at most [`ARENA_BYTES`] of them are kept: what's queued and not yet sent.
pub const ARENA_CHUNK: usize = 64 << 10;
pub const ARENA_BYTES: usize = 4 << 20;

/// Something queued to leave at `at` (`order` breaks ties: first queued,
/// first out). Ordered for a min-heap on (at, order).
struct Queued {
    at: u64,
    order: u64,
    out: Outbound,
}

impl PartialEq for Queued {
    fn eq(&self, other: &Self) -> bool {
        (self.at, self.order) == (other.at, other.order)
    }
}

impl Eq for Queued {}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Queued {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        Reverse((self.at, self.order)).cmp(&Reverse((other.at, other.order)))
    }
}

/// Stream frames are paced in pieces this big once a rate is measured: quinn
/// sends what it's given at its own pace, and a 300 KB frame written whole
/// overflowed a bandwidth-limited bottleneck's queue (spike finding 64).
pub const STREAM_CHUNK: usize = 16 << 10;
/// A frame acknowledged this long after a round trip was late; the codec
/// choice trusts the rate estimate only while the last [`LATE_FRAMES`] were
/// (the same 100 ms as pw-encode's lossless budget).
pub const LATE_US: u64 = 100_000;
pub const LATE_FRAMES: usize = 3;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SenderStats {
    pub datagram_frames: u64,
    pub stream_frames: u64,
    pub repairs: u64,
    pub nack_resends: u64,
    pub timeout_resends: u64,
}

/// A frame sent and not yet acknowledged.
struct Sent {
    seq: u64,
    /// Bytes put on the wire, repairs included.
    bytes: usize,
    at: u64,
    /// Kept while a resend may be needed (sent as datagrams, not resent, not
    /// reported received).
    object: Option<Bytes>,
    received: bool,
    /// The rate its datagrams left at: a train arriving that fast measured us.
    sent_rate: u64,
}

#[derive(Default)]
struct WindowState {
    /// Bound: the frames the session lets a window have unacknowledged (its MAX_UNACKED, refresh bands included); each leaves when acknowledged.
    unacked: VecDeque<Sent>,
    /// The previous frame's repair count if it went as datagrams.
    prev_r: Option<u16>,
}

/// One viewer connection's frames.
pub struct FrameSender<E> {
    coder: E,
    config: SenderConfig,
    /// Bound: one per window of the session (its Limits::windows); removed with the window.
    windows: BTreeMap<WindowId, WindowState>,
    loss: LossEstimate,
    use_fec: bool,
    rate: TrainRate,
    acks: crate::rate::AckRate,
    /// The acknowledgement rate last measured while frames were late, and when.
    late_rate: Option<(u64, u64)>,
    min_rtt_us: u64,
    /// Bound: the datagrams and stream pieces of the frames in `unacked`, each until its send time.
    /// Datagrams and stream pieces waiting for their send time, soonest
    /// first (a heap: its memory is reused, where a map allocated a node per
    /// datagram).
    queue: BinaryHeap<Queued>,
    /// Bound: LATE_FRAMES entries; the oldest is dropped.
    /// How late the last few acknowledged frames were, microseconds.
    lateness: VecDeque<u64>,
    queued: u64,
    /// When the pacer is next free.
    pace_free: u64,
    /// Datagrams and padded frames are carved from here.
    arena: Arena,
    /// Bound: one frame's repair symbols: at most MAX_FEC_FRAME bytes (r ≤ k).
    repairs: Vec<u8>,
    pub stats: SenderStats,
}

impl<E: ErasureCoder> FrameSender<E> {
    pub fn new(coder: E, config: SenderConfig) -> Self {
        Self {
            coder,
            config,
            windows: BTreeMap::new(),
            loss: LossEstimate::starting_at(config.initial_loss),
            use_fec: true,
            rate: TrainRate::default(),
            acks: crate::rate::AckRate::default(),
            late_rate: None,
            min_rtt_us: u64::MAX,
            queue: BinaryHeap::new(),
            lateness: VecDeque::new(),
            queued: 0,
            pace_free: 0,
            arena: Arena::new(ARENA_CHUNK, ARENA_BYTES),
            repairs: Vec::new(),
            stats: SenderStats::default(),
        }
    }

    /// The loss estimate.
    pub fn loss(&self) -> f64 {
        self.loss.rate()
    }

    /// Whether frames go as datagrams now (off while the path looks congested).
    pub fn using_fec(&self) -> bool {
        self.config.fec && self.use_fec
    }

    /// The path's delivery rate measured from frame trains, bytes per second.
    /// Only frames of at least 16 datagrams make a train (a 4K browser, video,
    /// lossy mode): small frames leave the cap to the congestion window. An
    /// estimate from acknowledged frames was tried and dropped: near a link's
    /// capacity it starves frame-callback-paced apps into keyframe-sized frames
    /// (docs/design/transport.md).
    pub fn delivery_rate(&self) -> Option<u64> {
        self.rate.rate()
    }

    fn pacing_rate(&self) -> Option<u64> {
        self.rate.pacing_rate().filter(|_| self.config.rate_control)
    }

    fn observe(&mut self, path: &PathStats, now: u64) {
        self.rate.expire(now);
        if path.rtt_us > 0 {
            self.min_rtt_us = self.min_rtt_us.min(path.rtt_us);
        }
        let loss = self.loss.update(path.lost_packets, path.sent_packets);
        if self.use_fec && loss > MAX_FEC_LOSS || !self.use_fec && loss < RESUME_FEC_LOSS {
            self.use_fec = !self.use_fec;
        }
    }

    /// Sends frame `seq` of `window` (`object` is its encoded message,
    /// undelimited): it joins the queue, as datagrams or stream pieces.
    pub fn send_frame(&mut self, window: WindowId, seq: u64, key: bool, object: Bytes, now: u64, path: &PathStats) -> Result<(), FecError> {
        self.observe(path, now);
        let quinn_rate = 1.25 * path.cwnd as f64 / (path.rtt_us.max(1_000) as f64 / 1e6);
        let sent_rate = self.pacing_rate().map_or(quinn_rate, |r| (r as f64).min(quinn_rate)) as u64;
        let room = path.max_datagram.filter(|&m| m >= SYMBOL_OVERHEAD + 64);
        let (bytes, kept) = match room {
            Some(max) if self.using_fec() && object.len() <= MAX_FEC_FRAME && !object.is_empty() => {
                let prev_r = self.windows.get(&window).and_then(|w| w.prev_r);
                let target = if key { self.config.target / 10.0 } else { self.config.target };
                let (bytes, r) = self.symbols(window, seq, &object, max, target, prev_r, now)?;
                self.windows.entry(window).or_default().prev_r = Some(r);
                self.stats.datagram_frames += 1;
                (bytes, Some(object))
            }
            _ => {
                let bytes = object.len();
                let delimited = self.delimit(&object);
                self.queue_stream(window, delimited, now);
                self.windows.entry(window).or_default().prev_r = None;
                self.stats.stream_frames += 1;
                (bytes, None)
            }
        };
        let sent = Sent { seq, bytes, at: now, object: kept, received: false, sent_rate };
        self.windows.entry(window).or_default().unacked.push_back(sent);
        Ok(())
    }

    /// Cuts a frame into symbols, queues them paced, returns (wire bytes, r).
    #[allow(clippy::too_many_arguments)]
    fn symbols(
        &mut self,
        window: WindowId,
        seq: u64,
        object: &[u8],
        max: usize,
        target: f64,
        prev_r: Option<u16>,
        now: u64,
    ) -> Result<(usize, u16), FecError> {
        let max_size = (max - SYMBOL_OVERHEAD) & !1;
        let k = object.len().div_ceil(max_size);
        let size = object.len().div_ceil(k).next_multiple_of(2);
        let r = repair_count(k, self.loss.rate(), target);
        if k + r > usize::from(u16::MAX) {
            return Err(FecError(format!("a frame of {} bytes is too big for FEC", object.len())));
        }
        let padded = self.arena.write(k * size, |b| {
            b.put_slice(object);
            b.put_bytes(0, k * size - object.len());
        });
        self.repairs.clear();
        self.repairs.resize(r * size, 0);
        if r > 0 {
            self.coder.encode(k, r, size, &padded, &mut self.repairs)?;
        }
        let repairs = self.arena.carve(&self.repairs);
        // Pace sources at the measured rate (if any) behind earlier frames;
        // repairs follow their sources by REPAIR_DELAY_US.
        let pacing = self.pacing_rate();
        let mut at = now.max(self.pace_free);
        let mut wire = 0;
        for i in 0..k + r {
            let data = if i < k { padded.slice(i * size..(i + 1) * size) } else { repairs.slice((i - k) * size..(i - k + 1) * size) };
            let symbol = FrameSymbol { window, seq, len: object.len() as u32, k: k as u16, r: r as u16, index: i as u16, prev_r, data };
            let datagram = self.arena.write(size + SYMBOL_OVERHEAD, |b| HostDatagram::Symbol(symbol).encode_to(b));
            wire += datagram.len();
            if i == k {
                at += REPAIR_DELAY_US;
            }
            let send_at = at;
            if let Some(rate) = pacing {
                at += datagram.len() as u64 * 1_000_000 / rate.max(1);
            }
            if i < k {
                self.pace_free = at;
            }
            self.queued += 1;
            self.queue.push(Queued { at: send_at, order: self.queued, out: Outbound::Datagram(datagram) });
        }
        self.stats.repairs += r as u64;
        Ok((wire, r as u16))
    }

    fn delimit(&mut self, object: &[u8]) -> Bytes {
        self.arena.write(object.len() + 10, |b| {
            let mut len = object.len() as u64;
            while len >= 0x80 {
                b.put_u8((len as u8 & 0x7f) | 0x80);
                len >>= 7;
            }
            b.put_u8(len as u8);
            b.put_slice(object);
        })
    }

    /// Queues stream bytes behind everything queued: paced in
    /// [`STREAM_CHUNK`] pieces at the measured rate, or all at once without one.
    fn queue_stream(&mut self, window: WindowId, bytes: Bytes, now: u64) {
        let mut at = now.max(self.pace_free);
        let pacing = self.pacing_rate();
        let mut offset = 0;
        while offset < bytes.len() {
            let piece = match pacing {
                Some(_) => bytes.slice(offset..(offset + STREAM_CHUNK).min(bytes.len())),
                None => bytes.slice(offset..),
            };
            offset += piece.len();
            self.queued += 1;
            let len = piece.len() as u64;
            self.queue.push(Queued { at, order: self.queued, out: Outbound::Stream(StreamWrite { window, bytes: piece }) });
            if let Some(rate) = pacing {
                at += len * 1_000_000 / rate.max(1);
            }
        }
        self.pace_free = at;
    }

    /// The next datagram or stream piece due by `now`.
    pub fn poll(&mut self, now: u64) -> Option<Outbound> {
        self.queue.peek().filter(|q| q.at <= now)?;
        self.queue.pop().map(|q| q.out)
    }

    /// When the next queued item is due.
    pub fn next_send_at(&self) -> Option<u64> {
        self.queue.peek().map(|q| q.at)
    }

    fn resend(&mut self, window: WindowId, seq: u64, now: u64) -> bool {
        let Some(object) =
            self.windows.get_mut(&window).and_then(|w| w.unacked.iter_mut().find(|s| s.seq == seq)).and_then(|s| s.object.take())
        else {
            return false;
        };
        let bytes = self.delimit(&object);
        self.queue_stream(window, bytes, now);
        true
    }

    pub fn on_feedback(&mut self, feedback: TransportFeedback, now: u64) {
        match feedback {
            TransportFeedback::Received { window, seq } => {
                if let Some(s) = self.windows.get_mut(&window).and_then(|w| w.unacked.iter_mut().find(|s| s.seq == seq)) {
                    s.received = true;
                    s.object = None;
                }
            }
            TransportFeedback::Delivered { window, seq, datagrams, bytes, span_us } => {
                if let Some(s) = self.windows.get(&window).and_then(|w| w.unacked.iter().find(|s| s.seq == seq)) {
                    self.rate.on_train(datagrams, bytes.into(), span_us, s.sent_rate, now);
                }
            }
            TransportFeedback::Nack { window, seq } => {
                if self.resend(window, seq, now) {
                    self.stats.nack_resends += 1;
                }
            }
        }
    }

    /// The viewer decoded frames of `window` up to `seq` (at `now`).
    pub fn on_ack(&mut self, window: WindowId, seq: u64, now: u64) {
        let Some(w) = self.windows.get_mut(&window) else { return };
        while let Some(s) = w.unacked.pop_front_if(|s| s.seq <= seq) {
            self.acks.on_ack(now, s.bytes as u64);
            if s.seq == seq && self.min_rtt_us != u64::MAX {
                if self.lateness.len() == LATE_FRAMES {
                    self.lateness.pop_front();
                }
                self.lateness.push_back(now.saturating_sub(s.at).saturating_sub(self.min_rtt_us));
            }
        }
        if self.late()
            && let Some(rate) = self.acks.rate()
        {
            self.late_rate = Some((now, rate));
        }
        if self.late_rate.is_some_and(|(at, _)| at + crate::rate::TRAIN_WINDOW_US < now) {
            self.late_rate = None;
        }
    }

    /// Whether each of the last [`LATE_FRAMES`] frames was acknowledged more
    /// than [`LATE_US`] after a round trip.
    pub fn late(&self) -> bool {
        self.lateness.len() == LATE_FRAMES && self.lateness.iter().all(|&l| l > LATE_US)
    }

    /// The delivery rate for the codec choice: frame trains', or the
    /// acknowledgement rate measured while frames were late (the bottleneck
    /// had a queue), which small frames can give; that one is kept for
    /// [`crate::rate::TRAIN_WINDOW_US`], so lossy frames stay sized to the path
    /// once the queue drains.
    pub fn path_rate(&self) -> Option<u64> {
        let acks = self.late_rate.map(|(_, r)| r);
        match (self.rate.rate(), acks) {
            (Some(t), Some(a)) => Some(t.min(a)),
            (t, a) => t.or(a),
        }
    }

    /// Bytes in flight beyond what the path itself holds (rate x min RTT):
    /// waiting at the bottleneck, as far as the estimate tells.
    pub fn queued(&self) -> u64 {
        let held = match (self.path_rate(), self.min_rtt_us) {
            (Some(r), rtt) if rtt != u64::MAX => r * rtt / 1_000_000,
            _ => return 0,
        };
        self.in_flight().saturating_sub(held)
    }

    fn timeout(path: &PathStats) -> u64 {
        2 * path.rtt_us + 50_000
    }

    /// Resends frames sent as datagrams that nothing has acknowledged in two
    /// round trips (every symbol lost, NACK included).
    pub fn on_timer(&mut self, now: u64, path: &PathStats) {
        let timeout = Self::timeout(path);
        let due: Vec<(WindowId, u64)> = self
            .windows
            .iter()
            .flat_map(|(&w, state)| state.unacked.iter().filter(|s| s.object.is_some() && s.at + timeout <= now).map(move |s| (w, s.seq)))
            .collect();
        for (window, seq) in due {
            if self.resend(window, seq, now) {
                self.stats.timeout_resends += 1;
            }
        }
    }

    /// When [`Self::on_timer`] next has work.
    pub fn next_timer(&self, path: &PathStats) -> Option<u64> {
        let timeout = Self::timeout(path);
        self.windows.values().flat_map(|w| w.unacked.iter()).filter(|s| s.object.is_some()).map(|s| s.at + timeout).min()
    }

    pub fn window_removed(&mut self, window: WindowId) {
        self.windows.remove(&window);
    }

    /// Bytes sent and neither acknowledged nor reported received.
    pub fn in_flight(&self) -> u64 {
        self.windows.values().flat_map(|w| w.unacked.iter()).filter(|s| !s.received).map(|s| s.bytes as u64).sum()
    }

    /// The most bytes to have in flight: the congestion window, and what the
    /// measured delivery rate carries in a round trip.
    pub fn flow_limit(&self, path: &PathStats) -> u64 {
        let cap = self
            .path_rate()
            .filter(|_| self.min_rtt_us != u64::MAX && self.config.rate_control)
            .map(|r| (r as f64 * self.min_rtt_us as f64 / 1e6 * crate::INFLIGHT_GAIN) as u64);
        cap.map_or(path.cwnd, |c| c.min(path.cwnd))
    }
}

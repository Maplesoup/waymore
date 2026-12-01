//! The host's side: chooses how each frame travels and sends it again when
//! it doesn't arrive.

use std::collections::{BTreeMap, VecDeque};

use bytes::{BufMut, Bytes, BytesMut};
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

/// Bytes to write to a window's stream: one length-delimited frame message.
#[derive(Clone, Debug, PartialEq)]
pub struct StreamWrite {
    pub window: WindowId,
    pub bytes: Bytes,
}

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
    unacked: VecDeque<Sent>,
    /// The previous frame's repair count if it went as datagrams.
    prev_r: Option<u16>,
}

/// One viewer connection's frames.
pub struct FrameSender<E> {
    coder: E,
    config: SenderConfig,
    windows: BTreeMap<WindowId, WindowState>,
    loss: LossEstimate,
    use_fec: bool,
    rate: TrainRate,
    min_rtt_us: u64,
    /// Datagrams waiting for their send time: (time, order) -> datagram.
    queue: BTreeMap<(u64, u64), Bytes>,
    queued: u64,
    /// When the pacer is next free.
    pace_free: u64,
    /// Datagrams and padded frames are carved from here.
    arena: BytesMut,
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
            min_rtt_us: u64::MAX,
            queue: BTreeMap::new(),
            queued: 0,
            pace_free: 0,
            arena: BytesMut::new(),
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

    fn observe(&mut self, path: &PathStats) {
        if path.rtt_us > 0 {
            self.min_rtt_us = self.min_rtt_us.min(path.rtt_us);
        }
        let loss = self.loss.update(path.lost_packets, path.sent_packets);
        if self.use_fec && loss > MAX_FEC_LOSS || !self.use_fec && loss < RESUME_FEC_LOSS {
            self.use_fec = !self.use_fec;
        }
    }

    /// Sends frame `seq` of `window` (`object` is its encoded message,
    /// undelimited); stream writes go to `writes`, datagrams to the queue.
    #[allow(clippy::too_many_arguments)]
    pub fn send_frame(
        &mut self,
        window: WindowId,
        seq: u64,
        key: bool,
        object: Bytes,
        now: u64,
        path: &PathStats,
        writes: &mut Vec<StreamWrite>,
    ) -> Result<(), FecError> {
        self.observe(path);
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
                writes.push(StreamWrite { window, bytes: self.delimit(&object) });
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
        self.arena.reserve(k * size);
        self.arena.put_slice(object);
        self.arena.put_bytes(0, k * size - object.len());
        let padded = self.arena.split().freeze();
        self.repairs.clear();
        self.repairs.resize(r * size, 0);
        if r > 0 {
            self.coder.encode(k, r, size, &padded, &mut self.repairs)?;
        }
        self.arena.reserve(r * size);
        self.arena.put_slice(&self.repairs);
        let repairs = self.arena.split().freeze();
        // Pace sources at the measured rate (if any) behind earlier frames;
        // repairs follow their sources by REPAIR_DELAY_US.
        let pacing = self.pacing_rate();
        let mut at = now.max(self.pace_free);
        let mut wire = 0;
        for i in 0..k + r {
            let data = if i < k { padded.slice(i * size..(i + 1) * size) } else { repairs.slice((i - k) * size..(i - k + 1) * size) };
            let symbol = FrameSymbol { window, seq, len: object.len() as u32, k: k as u16, r: r as u16, index: i as u16, prev_r, data };
            HostDatagram::Symbol(symbol).encode_to(&mut self.arena);
            let datagram = self.arena.split().freeze();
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
            self.queue.insert((send_at, self.queued), datagram);
        }
        self.stats.repairs += r as u64;
        Ok((wire, r as u16))
    }

    fn delimit(&mut self, object: &[u8]) -> Bytes {
        let mut len = object.len() as u64;
        while len >= 0x80 {
            self.arena.put_u8((len as u8 & 0x7f) | 0x80);
            len >>= 7;
        }
        self.arena.put_u8(len as u8);
        self.arena.put_slice(object);
        self.arena.split().freeze()
    }

    /// The next datagram due by `now`.
    pub fn poll_datagram(&mut self, now: u64) -> Option<Bytes> {
        let (&key, _) = self.queue.first_key_value().filter(|((at, _), _)| *at <= now)?;
        self.queue.remove(&key)
    }

    /// When the next queued datagram is due.
    pub fn next_datagram_at(&self) -> Option<u64> {
        self.queue.first_key_value().map(|((at, _), _)| *at)
    }

    fn resend(&mut self, window: WindowId, seq: u64, writes: &mut Vec<StreamWrite>) -> bool {
        let Some(object) =
            self.windows.get_mut(&window).and_then(|w| w.unacked.iter_mut().find(|s| s.seq == seq)).and_then(|s| s.object.take())
        else {
            return false;
        };
        let bytes = self.delimit(&object);
        writes.push(StreamWrite { window, bytes });
        true
    }

    pub fn on_feedback(&mut self, feedback: TransportFeedback, writes: &mut Vec<StreamWrite>) {
        match feedback {
            TransportFeedback::Received { window, seq } => {
                if let Some(s) = self.windows.get_mut(&window).and_then(|w| w.unacked.iter_mut().find(|s| s.seq == seq)) {
                    s.received = true;
                    s.object = None;
                }
            }
            TransportFeedback::Delivered { window, seq, datagrams, bytes, span_us } => {
                if let Some(s) = self.windows.get(&window).and_then(|w| w.unacked.iter().find(|s| s.seq == seq)) {
                    self.rate.on_train(datagrams, bytes.into(), span_us, s.sent_rate);
                }
            }
            TransportFeedback::Nack { window, seq } => {
                if self.resend(window, seq, writes) {
                    self.stats.nack_resends += 1;
                }
            }
        }
    }

    /// The viewer decoded frames of `window` up to `seq`.
    pub fn on_ack(&mut self, window: WindowId, seq: u64) {
        if let Some(w) = self.windows.get_mut(&window) {
            while w.unacked.front().is_some_and(|s| s.seq <= seq) {
                w.unacked.pop_front();
            }
        }
    }

    fn timeout(path: &PathStats) -> u64 {
        2 * path.rtt_us + 50_000
    }

    /// Resends frames sent as datagrams that nothing has acknowledged in two
    /// round trips (every symbol lost, NACK included).
    pub fn on_timer(&mut self, now: u64, path: &PathStats, writes: &mut Vec<StreamWrite>) {
        let timeout = Self::timeout(path);
        let due: Vec<(WindowId, u64)> = self
            .windows
            .iter()
            .flat_map(|(&w, state)| state.unacked.iter().filter(|s| s.object.is_some() && s.at + timeout <= now).map(move |s| (w, s.seq)))
            .collect();
        for (window, seq) in due {
            if self.resend(window, seq, writes) {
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
        let cap = (self.min_rtt_us != u64::MAX && self.config.rate_control).then(|| self.rate.inflight_cap(self.min_rtt_us)).flatten();
        cap.map_or(path.cwnd, |c| c.min(path.cwnd))
    }
}

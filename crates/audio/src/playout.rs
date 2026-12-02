//! The viewer's side: per-stream jitter buffers, played on the device's clock
//! and mixed.

use std::collections::BTreeMap;

use bytes::Bytes;

use crate::{AudioCodec, AudioDecoder, CodecError, FRAME_SAMPLES, FRAME_US, JUMP_US, PLAY_RATE};

/// Packets a stream holds (640 ms).
const SLOTS: usize = 64;
/// Streams a [`Playout`] plays at once by default (a stream costs its
/// decoder, 64 packet slots and a frame buffer).
pub const MAX_STREAMS: usize = 256;
/// Arrival delays remembered, and how far back the largest counts.
const DELAYS: usize = 256;
const WINDOW_US: u64 = 2_000_000;
/// Played this much later than the latest packet so far would need.
pub const MARGIN_US: i64 = 3_000;
/// The stream is re-timed when it's this far ahead of where it should be
/// (packets would come too late: pad silence, at once, since every packet
/// later than the margin is lost), or this far behind (delay to shed: skip
/// ahead, rarely, since the largest delay seen in the window falls back
/// after jitter and would otherwise re-time the stream back and forth).
pub const SLIP_AHEAD_US: i64 = 2_000;
pub const SLIP_BEHIND_US: i64 = 30_000;
/// Lost packets in a row the decoder conceals before the stream goes quiet.
const MAX_CONCEAL: u32 = 5;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlayoutStats {
    /// Packets decoded.
    pub played: u64,
    /// Packets missing when due, concealed by the decoder.
    pub concealed: u64,
    /// Packets that arrived after their turn (dropped).
    pub late: u64,
    /// Re-timings (silence padded or audio skipped).
    pub slips: u64,
    /// Times a stream started (or restarted after going quiet).
    pub starts: u64,
}

/// Every stream a viewer plays, mixed to 48 kHz stereo.
pub struct Playout<C: AudioCodec> {
    codec: C,
    /// At most this many (a start past it is refused).
    max_streams: usize,
    /// Bound: `max_streams` (MAX_STREAMS by default); a stream past it is refused as it starts.
    streams: BTreeMap<u64, Stream<C::Decoder>>,
    stats: PlayoutStats,
}

struct Slot {
    seq: u64,
    pts: u64,
    data: Bytes,
}

/// Where a stream is: the packet in `frame` and how much of it has played.
#[derive(Clone, Copy)]
struct Cursor {
    seq: u64,
    pts: u64,
    at: usize,
}

struct Stream<D> {
    decoder: D,
    /// Bound: SLOTS packet slots made up front, a ring (packet `seq % SLOTS`); a late packet is dropped (counted late), and one a ring ahead replaces the packet in its slot.
    slots: Vec<Option<Slot>>,
    /// Bound: DELAYS entries, a ring: the oldest is overwritten.
    /// (arrival, arrival - pts) of recent packets, a ring.
    delays: Vec<(u64, i64)>,
    next_delay: usize,
    max_delay: Option<i64>,
    cursor: Option<Cursor>,
    /// Silence still to play before the cursor (after slipping ahead).
    pad: usize,
    frame: Box<[f32; FRAME_SAMPLES]>,
    concealed: u32,
}

impl<C: AudioCodec> Playout<C> {
    pub fn new(codec: C) -> Self {
        Self::with_max_streams(codec, MAX_STREAMS)
    }

    pub fn with_max_streams(codec: C, max_streams: usize) -> Self {
        Self { codec, max_streams, streams: BTreeMap::new(), stats: PlayoutStats::default() }
    }

    /// A stream started (its rate and channels as the app sends them).
    /// Refused past the most streams at once.
    pub fn start(&mut self, stream: u64, rate: u32, channels: u32) -> Result<(), CodecError> {
        if !self.streams.contains_key(&stream) && self.streams.len() >= self.max_streams {
            return Err(CodecError(format!("already playing {} streams", self.max_streams)));
        }
        let decoder = self.codec.decoder(rate, channels)?;
        self.streams.insert(
            stream,
            Stream {
                decoder,
                slots: (0..SLOTS).map(|_| None).collect(),
                delays: Vec::with_capacity(DELAYS),
                next_delay: 0,
                max_delay: None,
                cursor: None,
                pad: 0,
                frame: Box::new([0.0; FRAME_SAMPLES]),
                concealed: 0,
            },
        );
        Ok(())
    }

    pub fn end(&mut self, stream: u64) {
        self.streams.remove(&stream);
    }

    /// Drops everything waiting to play (this viewer stopped listening).
    pub fn clear(&mut self) {
        for s in self.streams.values_mut() {
            s.slots.iter_mut().for_each(|slot| *slot = None);
            s.delays.clear();
            s.next_delay = 0;
            s.max_delay = None;
            s.cursor = None;
            s.pad = 0;
        }
    }

    pub fn stats(&self) -> PlayoutStats {
        self.stats
    }

    /// Whether any stream is playing.
    pub fn is_playing(&self) -> bool {
        self.streams.values().any(|s| s.cursor.is_some())
    }

    /// A packet arrived at `arrival_us` (the viewer's clock, as `render`'s).
    pub fn packet(&mut self, stream: u64, seq: u64, pts_us: u64, data: Bytes, arrival_us: u64) {
        let Some(s) = self.streams.get_mut(&stream) else { return };
        let delay = arrival_us as i64 - pts_us as i64;
        if s.delays.len() < DELAYS {
            s.delays.push((arrival_us, delay));
        } else {
            s.delays[s.next_delay] = (arrival_us, delay);
        }
        s.next_delay = (s.next_delay + 1) % DELAYS;
        let since = arrival_us.saturating_sub(WINDOW_US);
        s.max_delay = s.delays.iter().filter(|(at, _)| *at >= since).map(|(_, d)| *d).max();
        if s.cursor.is_some_and(|c| seq <= c.seq) {
            self.stats.late += 1;
            return;
        }
        let slot = &mut s.slots[(seq % SLOTS as u64) as usize];
        if slot.as_ref().is_some_and(|old| old.seq > seq) {
            self.stats.late += 1;
            return;
        }
        *slot = Some(Slot { seq, pts: pts_us, data });
    }

    /// Mixes every stream into `out` (interleaved 48 kHz stereo, overwritten),
    /// whose first sample is heard at `play_at_us`; `now_us` is when this runs
    /// (so `play_at_us - now_us` is the device's latency).
    pub fn render(&mut self, now_us: u64, play_at_us: u64, out: &mut [f32]) {
        out.fill(0.0);
        let latency = play_at_us.saturating_sub(now_us) as i64;
        for s in self.streams.values_mut() {
            s.render(play_at_us, latency, out, &mut self.stats);
        }
        for o in out.iter_mut() {
            *o = o.clamp(-1.0, 1.0);
        }
    }
}

/// Interleaved stereo samples in `us` microseconds.
fn samples_for(us: i64) -> usize {
    (us.max(0) as usize * PLAY_RATE as usize / 1_000_000) * 2
}

impl<D: AudioDecoder> Stream<D> {
    fn render(&mut self, play_at: u64, latency: i64, out: &mut [f32], stats: &mut PlayoutStats) {
        let Some(max_delay) = self.max_delay else { return };
        // The host time that should be heard at `play_at`: a packet must be
        // here before the render that reaches it, so the buffer counts too.
        let buffer = (out.len() / 2) as i64 * 1_000_000 / i64::from(PLAY_RATE);
        let desired = play_at as i64 - (max_delay + latency + buffer + MARGIN_US);
        let mut pos = 0;
        if self.pad > 0 {
            pos = self.pad.min(out.len());
            self.pad -= pos;
        } else if let Some(c) = self.cursor {
            let err = c.pts as i64 + (c.at / 2) as i64 * 1_000_000 / i64::from(PLAY_RATE) - desired;
            if err > SLIP_AHEAD_US {
                stats.slips += 1;
                self.pad = samples_for(err);
                pos = self.pad.min(out.len());
                self.pad -= pos;
            } else if err < -SLIP_BEHIND_US {
                stats.slips += 1;
                self.cursor = None;
            }
        }
        if self.cursor.is_none() {
            // Start at the packet that's playing now, or the next one.
            for slot in self.slots.iter_mut() {
                if slot.as_ref().is_some_and(|s| (s.pts + FRAME_US) as i64 <= desired) {
                    *slot = None;
                }
            }
            let Some((first_seq, first_pts)) = self.slots.iter().flatten().map(|s| (s.seq, s.pts)).min() else { return };
            let lead = first_pts as i64 - desired;
            let at = if lead > 0 {
                pos = samples_for(lead);
                if pos >= out.len() {
                    return;
                }
                0
            } else {
                samples_for(-lead).min(FRAME_SAMPLES)
            };
            let first = self.slots[(first_seq % SLOTS as u64) as usize].take().expect("present");
            decode(&mut self.decoder, Some(&first.data), &mut self.frame);
            self.cursor = Some(Cursor { seq: first.seq, pts: first.pts, at });
            self.concealed = 0;
            stats.starts += 1;
            stats.played += 1;
        }
        while pos < out.len() {
            let Some(c) = self.cursor.as_mut() else { break };
            if c.at == FRAME_SAMPLES {
                let next = c.seq + 1;
                let index = (next % SLOTS as u64) as usize;
                let slot = self.slots[index].take_if(|s| s.seq == next);
                match slot {
                    Some(slot) if slot.pts.abs_diff(c.pts + FRAME_US) > JUMP_US => {
                        // The app's timeline jumped: start again from there next time.
                        self.slots[index] = Some(slot);
                        self.cursor = None;
                        break;
                    }
                    Some(slot) => {
                        decode(&mut self.decoder, Some(&slot.data), &mut self.frame);
                        self.concealed = 0;
                        stats.played += 1;
                    }
                    None if self.concealed >= MAX_CONCEAL => {
                        self.cursor = None;
                        break;
                    }
                    None => {
                        decode(&mut self.decoder, None, &mut self.frame);
                        self.concealed += 1;
                        stats.concealed += 1;
                    }
                }
                c.seq = next;
                c.pts += FRAME_US;
                c.at = 0;
            }
            let n = (FRAME_SAMPLES - c.at).min(out.len() - pos);
            for (o, s) in out[pos..pos + n].iter_mut().zip(&self.frame[c.at..c.at + n]) {
                *o += s;
            }
            c.at += n;
            pos += n;
        }
    }
}

fn decode<D: AudioDecoder>(decoder: &mut D, packet: Option<&[u8]>, frame: &mut [f32; FRAME_SAMPLES]) {
    if decoder.decode(packet, frame).is_err() {
        frame.fill(0.0);
    }
}

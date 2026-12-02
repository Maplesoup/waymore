//! Audio as both ends handle it (decision 20).
//!
//! The host cuts each app stream's PCM into 10 ms frames for the codec
//! ([`Packetizer`]). The viewer turns packets back into sound on its own clock
//! ([`Playout`]): a jitter buffer per stream that plays sample-continuously,
//! conceals lost packets through the decoder, slips (pads silence or skips)
//! when the network's delay or the clocks drift, and mixes the streams.
//!
//! Timing: an app stamps its samples with when they should be heard on the
//! host's monotonic clock (`pts`). The viewer never learns the host's clock;
//! it plays each stream at `pts + offset`, where the offset is the largest
//! `arrival - pts` it saw lately (clock difference, network delay and jitter
//! in one number) plus the output device's latency and a small margin: the
//! least delay that doesn't run dry.
//!
//! Codecs are ports ([`AudioCodec`]); [`Raw`] is 16-bit PCM for tests.
//! Pure: no clocks, threads or I/O; times come in as microseconds. Nothing is
//! allocated per packet or per render once a stream has started.

mod playout;

pub use playout::{MARGIN_US, Playout, PlayoutStats, SLIP_AHEAD_US, SLIP_BEHIND_US};

/// The rate every stream plays at on the viewer (Opus decodes to it).
pub const PLAY_RATE: u32 = 48_000;
/// Every packet carries 10 ms.
pub const FRAME_US: u64 = 10_000;
/// One decoded packet: 10 ms of 48 kHz stereo, interleaved.
pub const FRAME_SAMPLES: usize = (PLAY_RATE as usize / 100) * 2;

#[derive(Debug, thiserror::Error)]
#[error("audio codec: {0}")]
pub struct CodecError(pub String);

/// Encodes one stream's 10 ms frames.
pub trait AudioEncoder: Send {
    /// Encodes one frame (`rate / 100 * channels` interleaved samples) into
    /// `out` (cleared first).
    fn encode(&mut self, pcm: &[f32], out: &mut Vec<u8>) -> Result<(), CodecError>;
}

/// Decodes one stream's packets to 48 kHz stereo.
pub trait AudioDecoder: Send {
    /// Decodes a packet, or conceals a lost one (`None`), into one frame.
    fn decode(&mut self, packet: Option<&[u8]>, out: &mut [f32; FRAME_SAMPLES]) -> Result<(), CodecError>;
}

/// Makes encoders and decoders for streams of a given rate and channel count.
pub trait AudioCodec {
    type Encoder: AudioEncoder;
    type Decoder: AudioDecoder;
    fn encoder(&self, rate: u32, channels: u32) -> Result<Self::Encoder, CodecError>;
    fn decoder(&self, rate: u32, channels: u32) -> Result<Self::Decoder, CodecError>;
}

/// No audio: every stream fails to open (for sessions built without a codec).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoAudio;

pub enum Never {}

impl AudioEncoder for Never {
    fn encode(&mut self, _: &[f32], _: &mut Vec<u8>) -> Result<(), CodecError> {
        match *self {}
    }
}

impl AudioDecoder for Never {
    fn decode(&mut self, _: Option<&[u8]>, _: &mut [f32; FRAME_SAMPLES]) -> Result<(), CodecError> {
        match *self {}
    }
}

impl AudioCodec for NoAudio {
    type Encoder = Never;
    type Decoder = Never;
    fn encoder(&self, _: u32, _: u32) -> Result<Never, CodecError> {
        Err(CodecError("this host has no audio codec".into()))
    }
    fn decoder(&self, _: u32, _: u32) -> Result<Never, CodecError> {
        Err(CodecError("this viewer has no audio codec".into()))
    }
}

/// 16-bit PCM at the stream's own rate and channels; decoded by repeating
/// samples up to 48 kHz stereo (every allowed rate divides 48 kHz). For tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct Raw;

pub struct RawEncoder;

pub struct RawDecoder {
    repeat: usize,
    channels: usize,
}

impl AudioEncoder for RawEncoder {
    fn encode(&mut self, pcm: &[f32], out: &mut Vec<u8>) -> Result<(), CodecError> {
        out.clear();
        for &s in pcm {
            out.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
        }
        Ok(())
    }
}

impl AudioDecoder for RawDecoder {
    fn decode(&mut self, packet: Option<&[u8]>, out: &mut [f32; FRAME_SAMPLES]) -> Result<(), CodecError> {
        let Some(packet) = packet else {
            out.fill(0.0);
            return Ok(());
        };
        let frames = packet.len() / 2 / self.channels;
        if frames * self.repeat * 2 != FRAME_SAMPLES {
            return Err(CodecError(format!("a raw packet of {} bytes isn't 10 ms", packet.len())));
        }
        let sample = |i: usize| f32::from(i16::from_le_bytes([packet[2 * i], packet[2 * i + 1]])) / 32767.0;
        for (f, chunk) in out.chunks_exact_mut(2 * self.repeat).enumerate() {
            let (l, r) = if self.channels == 1 { (sample(f), sample(f)) } else { (sample(2 * f), sample(2 * f + 1)) };
            for pair in chunk.as_chunks_mut::<2>().0 {
                *pair = [l, r];
            }
        }
        Ok(())
    }
}

impl AudioCodec for Raw {
    type Encoder = RawEncoder;
    type Decoder = RawDecoder;
    fn encoder(&self, _: u32, _: u32) -> Result<RawEncoder, CodecError> {
        Ok(RawEncoder)
    }
    fn decoder(&self, rate: u32, channels: u32) -> Result<RawDecoder, CodecError> {
        if rate == 0 || !PLAY_RATE.is_multiple_of(rate) || !(1..=2).contains(&channels) {
            return Err(CodecError(format!("raw audio at {rate} Hz with {channels} channels")));
        }
        Ok(RawDecoder { repeat: (PLAY_RATE / rate) as usize, channels: channels as usize })
    }
}

/// A pts this far from where the samples before it end starts the stream
/// afresh (an app that paused, seeked or fell behind).
pub const JUMP_US: u64 = 20_000;

/// Cuts a stream's PCM into 10 ms frames, each stamped with when its first
/// sample is heard. Holds at most one partial frame.
#[derive(Debug)]
pub struct Packetizer {
    rate: u64,
    channels: usize,
    frame: usize,
    /// Bound: less than one 10 ms frame (whole frames are handed on as they complete).
    pending: Vec<f32>,
    /// When `pending[0]` is heard.
    pts: u64,
}

impl Packetizer {
    /// `rate` must divide into 10 ms (every allowed rate does).
    pub fn new(rate: u32, channels: u32) -> Self {
        let frame = (rate as usize / 100) * channels as usize;
        Self { rate: rate.into(), channels: channels as usize, frame, pending: Vec::with_capacity(frame), pts: 0 }
    }

    /// Interleaved samples per frame.
    pub fn frame_len(&self) -> usize {
        self.frame
    }

    /// Adds samples (whole sample frames) whose first is heard at `pts_us`,
    /// and hands each completed frame to `emit` with its pts.
    pub fn push(&mut self, pts_us: u64, samples: &[f32], mut emit: impl FnMut(u64, &[f32])) {
        debug_assert_eq!(samples.len() % self.channels, 0);
        if self.pending.is_empty() {
            self.pts = pts_us;
        } else {
            let expected = self.pts + (self.pending.len() / self.channels) as u64 * 1_000_000 / self.rate;
            if expected.abs_diff(pts_us) > JUMP_US {
                self.pending.clear();
                self.pts = pts_us;
            }
        }
        let mut rest = samples;
        if !self.pending.is_empty() {
            let take = (self.frame - self.pending.len()).min(rest.len());
            self.pending.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.pending.len() == self.frame {
                emit(self.pts, &self.pending);
                self.pts += FRAME_US;
                self.pending.clear();
            }
        }
        // Whole frames straight from the input, not copied.
        while rest.len() >= self.frame {
            emit(self.pts, &rest[..self.frame]);
            self.pts += FRAME_US;
            rest = &rest[self.frame..];
        }
        self.pending.extend_from_slice(rest);
    }
}

#[cfg(test)]
mod tests;

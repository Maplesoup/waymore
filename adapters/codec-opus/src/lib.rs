//! The audio codec port on libopus (through audiopus, which links the
//! system's libopus).
//!
//! 10 ms packets in the `Audio` application at 64 kbit/s per channel (music
//! as well as speech); decoding is always to 48 kHz stereo, whatever the
//! stream's rate and channels, and a lost packet is concealed by Opus's own
//! packet-loss concealment. Encoding and decoding allocate nothing after the
//! first packet.

use audiopus::{
    Application, Bitrate, Channels, SampleRate,
    coder::{Decoder, Encoder},
    packet::Packet,
};
use pw_audio::{AudioCodec, AudioDecoder, AudioEncoder, CodecError, FRAME_SAMPLES};

/// The largest Opus packet.
const MAX_PACKET: usize = 1275;
/// Bits per second per channel.
pub const BITRATE_PER_CHANNEL: i32 = 64_000;

#[derive(Clone, Copy, Debug, Default)]
pub struct Opus;

pub struct OpusEncoder(Encoder);

pub struct OpusDecoder(Decoder);

fn err(e: audiopus::Error) -> CodecError {
    CodecError(e.to_string())
}

fn channels(n: u32) -> Result<Channels, CodecError> {
    match n {
        1 => Ok(Channels::Mono),
        2 => Ok(Channels::Stereo),
        _ => Err(CodecError(format!("{n} channels"))),
    }
}

fn rate(hz: u32) -> Result<SampleRate, CodecError> {
    Ok(match hz {
        8000 => SampleRate::Hz8000,
        12000 => SampleRate::Hz12000,
        16000 => SampleRate::Hz16000,
        24000 => SampleRate::Hz24000,
        48000 => SampleRate::Hz48000,
        _ => return Err(CodecError(format!("Opus doesn't take {hz} Hz"))),
    })
}

impl AudioCodec for Opus {
    type Encoder = OpusEncoder;
    type Decoder = OpusDecoder;

    fn encoder(&self, hz: u32, n: u32) -> Result<OpusEncoder, CodecError> {
        let mut e = Encoder::new(rate(hz)?, channels(n)?, Application::Audio).map_err(err)?;
        e.set_bitrate(Bitrate::BitsPerSecond(BITRATE_PER_CHANNEL * n as i32)).map_err(err)?;
        Ok(OpusEncoder(e))
    }

    fn decoder(&self, _: u32, _: u32) -> Result<OpusDecoder, CodecError> {
        Ok(OpusDecoder(Decoder::new(SampleRate::Hz48000, Channels::Stereo).map_err(err)?))
    }
}

impl AudioEncoder for OpusEncoder {
    fn encode(&mut self, pcm: &[f32], out: &mut Vec<u8>) -> Result<(), CodecError> {
        out.resize(MAX_PACKET, 0);
        let n = self.0.encode_float(pcm, out).map_err(err)?;
        out.truncate(n);
        Ok(())
    }
}

impl AudioDecoder for OpusDecoder {
    fn decode(&mut self, packet: Option<&[u8]>, out: &mut [f32; FRAME_SAMPLES]) -> Result<(), CodecError> {
        let packet = packet.map(Packet::try_from).transpose().map_err(err)?;
        let signals = (&mut out[..]).try_into().map_err(err)?;
        let n = self.0.decode_float(packet, signals, false).map_err(err)?;
        if n * 2 != FRAME_SAMPLES {
            out[n * 2..].fill(0.0);
            return Err(CodecError(format!("a packet of {n} samples, not 10 ms")));
        }
        Ok(())
    }
}

//! The audio codec port on opus-pure, Opus in pure Rust (checked against
//! libopus 1.6.1 by its authors, and against the system's libopus here), for
//! viewers where libopus won't build: the browser's.
//!
//! As `pw-codec-opus` does it: 10 ms packets in the `Audio` application at
//! 64 kbit/s per channel; decoding always to 48 kHz stereo, a lost packet
//! concealed by Opus's own packet-loss concealment.

use opus_pure::{Application, MAX_PACKET_BYTES, OpusDecoder, OpusEncoder};
use pw_audio::{AudioCodec, AudioDecoder, AudioEncoder, CodecError, FRAME_SAMPLES, PLAY_RATE};

/// Bits per second per channel.
pub const BITRATE_PER_CHANNEL: i32 = 64_000;

#[derive(Clone, Copy, Debug, Default)]
pub struct OpusPure;

pub struct Encoder {
    encoder: OpusEncoder,
    /// Samples per channel in one 10 ms frame at the stream's rate.
    frame: usize,
}

pub struct Decoder(OpusDecoder);

fn err(e: opus_pure::Error) -> CodecError {
    CodecError(e.to_string())
}

fn check(hz: u32, n: u32) -> Result<(), CodecError> {
    if !matches!(hz, 8000 | 12000 | 16000 | 24000 | 48000) {
        return Err(CodecError(format!("Opus doesn't take {hz} Hz")));
    }
    if !matches!(n, 1 | 2) {
        return Err(CodecError(format!("{n} channels")));
    }
    Ok(())
}

impl AudioCodec for OpusPure {
    type Encoder = Encoder;
    type Decoder = Decoder;

    fn encoder(&self, hz: u32, n: u32) -> Result<Encoder, CodecError> {
        check(hz, n)?;
        let mut encoder = OpusEncoder::new(hz as i32, n as usize, Application::Audio).map_err(err)?;
        encoder.bitrate_bps = BITRATE_PER_CHANNEL * n as i32;
        Ok(Encoder { encoder, frame: hz as usize / 100 })
    }

    fn decoder(&self, _: u32, _: u32) -> Result<Decoder, CodecError> {
        Ok(Decoder(OpusDecoder::new(PLAY_RATE as i32, 2).map_err(err)?))
    }
}

impl AudioEncoder for Encoder {
    fn encode(&mut self, pcm: &[f32], out: &mut Vec<u8>) -> Result<(), CodecError> {
        out.resize(MAX_PACKET_BYTES, 0);
        let n = self.encoder.encode(pcm, self.frame, out).map_err(err)?;
        out.truncate(n);
        Ok(())
    }
}

impl AudioDecoder for Decoder {
    fn decode(&mut self, packet: Option<&[u8]>, out: &mut [f32; FRAME_SAMPLES]) -> Result<(), CodecError> {
        // An empty packet is a lost one: concealed.
        let n = self.0.decode(packet.unwrap_or(&[]), FRAME_SAMPLES / 2, out).map_err(err)?;
        if n * 2 != FRAME_SAMPLES {
            out[n * 2..].fill(0.0);
            return Err(CodecError(format!("a packet of {n} samples, not 10 ms")));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audiopus::{Channels, SampleRate, coder, packet::Packet};

    const FRAME: usize = FRAME_SAMPLES / 2;

    /// Half a second of a chord with a sweep, stereo: music, not silence.
    /// Over a noise floor about 24 dB down, as recorded sound has: concealing
    /// pure tones fits an all-pole filter to a signal that is almost exactly
    /// predictable, and where the fit stops (at Levinson-Durbin's 30 dB gain)
    /// is then decided by rounding. In one such frame, computed exactly, it
    /// sat on the threshold itself; opus-pure's fit stopped a step before
    /// libopus's, so its frame failed the explosion check and went silent.
    /// libopus disagrees with itself there too: its SIMD and plain C builds,
    /// decoding the same packets of 864 such tones, part below 60 dB on 182
    /// (2026-12-21); with the floor, opus-pure and libopus on none (74 dB at
    /// worst). libopus's packets differ by CPU, likely since its PVQ search
    /// takes `rsqrtps`, which Intel and AMD round differently: the tones
    /// alone fell to 27.4 dB on GitHub's Intel runners and nowhere else.
    fn signal(frames: usize) -> Vec<f32> {
        let mut seed = 0x1234_5678u32;
        let mut noise = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0
        };
        (0..frames * FRAME)
            .flat_map(|i| {
                let t = i as f32 / PLAY_RATE as f32;
                let tone = |f: f32| (std::f32::consts::TAU * f * t).sin();
                let sweep = (std::f32::consts::TAU * (200.0 + 1800.0 * t) * t).sin();
                [0.3 * tone(440.0) + 0.2 * tone(660.0) + 0.1 * sweep, 0.3 * tone(330.0) + 0.2 * sweep]
            })
            .map(|x| x + 0.03 * noise())
            .collect()
    }

    /// Signal to noise of `b` against `a`, in dB.
    fn snr(a: &[f32], b: &[f32]) -> f64 {
        let signal: f64 = a.iter().map(|&x| f64::from(x).powi(2)).sum();
        let noise: f64 = a.iter().zip(b).map(|(&x, &y)| f64::from(x - y).powi(2)).sum();
        10.0 * (signal / noise.max(1e-30)).log10()
    }

    fn libopus_decode(decoder: &mut coder::Decoder, packet: Option<&[u8]>) -> [f32; FRAME_SAMPLES] {
        let mut out = [0.0; FRAME_SAMPLES];
        let packet = packet.map(|p| Packet::try_from(p).unwrap());
        let n = decoder.decode_float(packet, (&mut out[..]).try_into().unwrap(), false).unwrap();
        assert_eq!(n, FRAME);
        out
    }

    #[test]
    fn decodes_as_libopus_does_and_libopus_decodes_what_it_makes() {
        let frames = 50;
        let pcm = signal(frames);
        // The host's encoder (libopus, as pw-codec-opus sets it up), and ours.
        let mut host = coder::Encoder::new(SampleRate::Hz48000, Channels::Stereo, audiopus::Application::Audio).unwrap();
        host.set_bitrate(audiopus::Bitrate::BitsPerSecond(2 * BITRATE_PER_CHANNEL)).unwrap();
        let mut ours = OpusPure.encoder(48000, 2).unwrap();
        // Lost packets: every 7th of the host's.
        let lost = |i: usize| i % 7 == 6;
        let (mut a, mut b) = (OpusPure.decoder(48000, 2).unwrap(), coder::Decoder::new(SampleRate::Hz48000, Channels::Stereo).unwrap());
        let (mut c, mut d) = (OpusPure.decoder(48000, 2).unwrap(), coder::Decoder::new(SampleRate::Hz48000, Channels::Stereo).unwrap());
        let (mut by_us, mut by_libopus, mut ours_by_us, mut ours_by_libopus) = (vec![], vec![], vec![], vec![]);
        let (mut packet, mut mine) = (vec![0; 1275], Vec::new());
        for (i, frame) in pcm.as_chunks::<FRAME_SAMPLES>().0.iter().enumerate() {
            let n = host.encode_float(frame, &mut packet).unwrap();
            let p = (!lost(i)).then_some(&packet[..n]);
            let mut out = [0.0; FRAME_SAMPLES];
            a.decode(p, &mut out).unwrap();
            assert!(out.iter().all(|s| s.is_finite()));
            by_us.extend(out);
            by_libopus.extend(libopus_decode(&mut b, p));

            ours.encode(frame, &mut mine).unwrap();
            assert!(!mine.is_empty() && mine.len() <= 1275);
            c.decode(Some(&mine), &mut out).unwrap();
            ours_by_us.extend(out);
            ours_by_libopus.extend(libopus_decode(&mut d, Some(&mine)));
        }
        let agree = snr(&by_libopus, &by_us);
        let interop = snr(&ours_by_libopus, &ours_by_us);
        // The machine, since libopus and opus-pure each choose their code
        // paths by its CPU, and libopus's packets depend on it (see
        // `signal`).
        let cpu = std::fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|c| c.lines().find(|l| l.starts_with("model name")).map(|l| l.split(':').nth(1).unwrap_or("").trim().to_string()))
            .unwrap_or_default();
        #[cfg(target_arch = "x86_64")]
        let features = ["sse4.1", "avx", "avx2", "fma", "avx512f", "avx512vl"]
            .into_iter()
            .filter(|f| match *f {
                "sse4.1" => std::arch::is_x86_feature_detected!("sse4.1"),
                "avx" => std::arch::is_x86_feature_detected!("avx"),
                "avx2" => std::arch::is_x86_feature_detected!("avx2"),
                "fma" => std::arch::is_x86_feature_detected!("fma"),
                "avx512f" => std::arch::is_x86_feature_detected!("avx512f"),
                _ => std::arch::is_x86_feature_detected!("avx512vl"),
            })
            .collect::<Vec<_>>()
            .join(" ");
        #[cfg(not(target_arch = "x86_64"))]
        let features = String::new();
        let machine = format!("{cpu} [{features}]");
        println!("opus-pure against libopus: {agree:.1} dB through loss; its own packets {interop:.1} dB; on {machine}");
        // Against the system's libopus (1.6 on the hosts it's built for,
        // which opus-pure follows exactly). Elsewhere (Windows) audiopus_sys
        // builds the libopus it bundles, 1.3.1, which conceals and mixes
        // differently: there only the round trip below is checked.
        if cfg!(target_os = "linux") {
            assert!(agree > 60.0, "decoding (and concealing) as libopus does: {agree:.1} dB on {machine}");
            assert!(interop > 60.0, "libopus decodes opus-pure's packets as it does: {interop:.1} dB on {machine}");
        }
        // And the round trip sounds like the input (the codec's delay aside).
        let delay = 312;
        let fidelity = snr(&pcm[..pcm.len() - 2 * delay], &ours_by_us[2 * delay..]);
        assert!(fidelity > 10.0, "encoding keeps the signal: {fidelity:.1} dB");
    }

    #[test]
    fn refuses_what_opus_cant_carry() {
        assert!(OpusPure.encoder(44100, 2).is_err());
        assert!(OpusPure.encoder(48000, 3).is_err());
        let mut d = OpusPure.decoder(48000, 2).unwrap();
        let mut out = [0.0; FRAME_SAMPLES];
        assert!(d.decode(Some(&[0xff; 3]), &mut out).is_err() || out.iter().all(|s| s.is_finite()));
    }
}

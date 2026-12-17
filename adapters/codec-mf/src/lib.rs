//! H.264 decoding on Windows through Media Foundation, for the Windows
//! viewer's lossy windows: Microsoft's H.264 decoder (an MFT), synchronous
//! and in low-latency mode, so each access unit's picture comes straight
//! out, as the port wants. Its NV12 pictures are converted to BGRX here
//! ([`nv12`]) by the same BT.601 limited-range matrix FFmpeg's converter
//! uses on the Linux viewer.
//!
//! Media Foundation is COM, so this crate is one of the places `unsafe` is
//! allowed (allowed 2026-12-17), in `mf.rs` alone. Elsewhere than Windows
//! it decodes nothing ([`VideoCodec::decodes`] is false), so the host
//! keeps such a viewer's windows lossless; so too on Windows without Media
//! Foundation (its N editions without the Media Feature Pack).

pub mod nv12;

#[cfg(windows)]
mod mf;

use pw_frame::{Decoded, VideoCodec, VideoDecoder, VideoEncoder, VideoError};

/// Makes decoders; viewers don't encode.
#[derive(Clone, Copy, Debug)]
pub struct MediaFoundation {
    available: bool,
}

impl MediaFoundation {
    /// Starts Media Foundation and checks a decoder can be made.
    pub fn new() -> Self {
        #[cfg(windows)]
        let available = match mf::Decoder::new(64, 64) {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!(error = %e, "no H.264 decoder (Media Foundation): windows stay lossless");
                false
            }
        };
        #[cfg(not(windows))]
        let available = false;
        Self { available }
    }
}

impl Default for MediaFoundation {
    fn default() -> Self {
        Self::new()
    }
}

/// One window's decoder.
pub struct Decoder {
    #[cfg(windows)]
    inner: mf::Decoder,
}

/// Viewers don't encode.
pub enum NoEncoder {}

impl VideoEncoder for NoEncoder {
    fn encode(&mut self, _: &[u8], _: bool, _: i32, _: &mut Vec<u8>) -> Result<bool, VideoError> {
        match *self {}
    }
}

impl VideoCodec for MediaFoundation {
    type Encoder = NoEncoder;
    type Decoder = Decoder;

    fn encoder(&self, _: u32, _: u32) -> Result<NoEncoder, VideoError> {
        Err(VideoError("Media Foundation is used here to decode only".into()))
    }

    fn decoder(&self, width: u32, height: u32) -> Result<Decoder, VideoError> {
        #[cfg(windows)]
        return Ok(Decoder { inner: mf::Decoder::new(width, height)? });
        #[cfg(not(windows))]
        {
            let _ = (width, height);
            Err(VideoError("Media Foundation is Windows'".into()))
        }
    }

    fn decodes(&self) -> bool {
        self.available
    }
}

impl VideoDecoder for Decoder {
    fn decode(&mut self, access_unit: &[u8], out: &mut Vec<u8>) -> Result<Decoded, VideoError> {
        #[cfg(windows)]
        return self.inner.decode(access_unit, out).map(|()| Decoded::Now);
        #[cfg(not(windows))]
        {
            let _ = (access_unit, out);
            Err(VideoError("Media Foundation is Windows'".into()))
        }
    }
}

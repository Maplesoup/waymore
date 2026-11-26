//! Spike wire protocol and codec. THROWAWAY: postcard messages over QUIC,
//! length-prefixed. The real protocol (Stage 1) is schema-first.

use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const DEFAULT_PORT: u16 = 4433;
/// TLS server name the viewer verifies against (the host cert is pinned).
pub const SERVER_NAME: &str = "localhost";
/// Upper bound for a single framed message (a 4K raw keyframe is ~33 MB).
const MAX_MSG: usize = 64 * 1024 * 1024;

pub type WindowId = u32;

/// Where the host writes its per-run certificate and the viewer looks for it.
pub fn default_cert_path() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("pw-spike").join("cert.der")
}

/// Host -> viewer, on the control stream.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum HostMsg {
    WindowNew { id: WindowId, title: String, app_id: String },
    WindowTitle { id: WindowId, title: String },
    WindowClosed { id: WindowId },
}

/// Viewer -> host, on the control stream.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum ViewerMsg {
    Hello { name: String },
    Focus { window: WindowId },
    /// `evdev` is a Linux evdev key code (spike only; Stage 1 uses W3C codes).
    /// `seq` > 0 is echoed back in [`FrameHeader::input_seq`] for latency probing.
    Key { window: WindowId, evdev: u32, pressed: bool, seq: u64 },
    /// Surface-local logical coordinates.
    PointerMove { window: WindowId, x: f64, y: f64 },
    /// `button` is a Linux evdev button code (BTN_LEFT = 0x110).
    PointerButton { window: WindowId, button: u32, pressed: bool },
    Scroll { window: WindowId, dx: f64, dy: f64 },
    Resize { window: WindowId, width: u32, height: u32 },
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// zstd of the raw BGRX frame.
    ZstdKey,
    /// zstd of the frame XORed with the previous one (unchanged pixels become zero).
    ZstdDelta,
}

/// Header of one encoded window frame; `payload_len` bytes of payload follow it
/// on that window's unidirectional stream.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FrameHeader {
    pub window: WindowId,
    pub width: u32,
    pub height: u32,
    pub codec: Codec,
    /// Time the host spent encoding this frame.
    pub encode_us: u32,
    /// Highest probe key `seq` the host had applied when this buffer was committed.
    pub input_seq: u64,
    pub payload_len: u32,
}

/// QUIC transport settings shared by host and viewer: big windows for large
/// keyframes, keepalives so idle sessions survive NAT timeouts.
pub fn transport_config() -> quinn::TransportConfig {
    let mut t = quinn::TransportConfig::default();
    t.max_concurrent_uni_streams(1024u32.into())
        .keep_alive_interval(Some(Duration::from_secs(2)))
        .max_idle_timeout(Some(Duration::from_secs(10).try_into().expect("idle timeout")))
        .stream_receive_window((32u32 << 20).into())
        .receive_window((128u32 << 20).into())
        .send_window(128 << 20);
    t
}

pub async fn write_msg<T: Serialize>(stream: &mut quinn::SendStream, msg: &T) -> Result<()> {
    let bytes = postcard::to_stdvec(msg)?;
    stream.write_all(&(bytes.len() as u32).to_le_bytes()).await?;
    stream.write_all(&bytes).await?;
    Ok(())
}

/// Returns `Ok(None)` when the peer finished the stream cleanly.
pub async fn read_msg<T: DeserializeOwned>(stream: &mut quinn::RecvStream) -> Result<Option<T>> {
    let mut len = [0u8; 4];
    match stream.read_exact(&mut len).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_le_bytes(len) as usize;
    ensure!(len <= MAX_MSG, "message of {len} bytes exceeds limit");
    let mut buf = vec![0; len];
    stream.read_exact(&mut buf).await?;
    Ok(Some(postcard::from_bytes(&buf)?))
}

/// Sends a frame header, then hands the payload to quinn without copying it.
pub async fn write_frame(stream: &mut quinn::SendStream, header: &FrameHeader, payload: Bytes) -> Result<()> {
    write_msg(stream, header).await?;
    stream.write_chunk(payload).await?;
    Ok(())
}

/// Reads a frame header and its payload into `payload` (reused across frames).
pub async fn read_frame(stream: &mut quinn::RecvStream, payload: &mut Vec<u8>) -> Result<Option<FrameHeader>> {
    let Some(header) = read_msg::<FrameHeader>(stream).await? else { return Ok(None) };
    let len = header.payload_len as usize;
    ensure!(len <= MAX_MSG, "payload of {len} bytes exceeds limit");
    payload.resize(len, 0);
    stream.read_exact(payload).await?;
    Ok(Some(header))
}

fn xor_into(dst: &mut [u8], a: &[u8], b: &[u8]) {
    for ((d, x), y) in dst.iter_mut().zip(a).zip(b) {
        *d = x ^ y;
    }
}

/// Per-window encoder. The caller keeps the previous frame, so the encoder
/// never copies whole frames.
pub struct Encoder {
    scratch: Vec<u8>,
    zstd: zstd::bulk::Compressor<'static>,
}

impl Encoder {
    pub fn new(level: i32) -> Result<Self> {
        Ok(Self { scratch: Vec::new(), zstd: zstd::bulk::Compressor::new(level)? })
    }

    /// Frames must be tightly packed BGRX (stride = width * 4). A delta is used
    /// when `prev` has the same size, otherwise a keyframe.
    pub fn encode(&mut self, frame: &[u8], prev: Option<&[u8]>) -> Result<(Codec, Vec<u8>)> {
        match prev {
            Some(prev) if prev.len() == frame.len() => {
                self.scratch.resize(frame.len(), 0);
                xor_into(&mut self.scratch, prev, frame);
                Ok((Codec::ZstdDelta, self.zstd.compress(&self.scratch)?))
            }
            _ => Ok((Codec::ZstdKey, self.zstd.compress(frame)?)),
        }
    }
}

/// Per-window decoder, the mirror of [`Encoder`]. Buffers are reused across frames.
#[derive(Default)]
pub struct Decoder {
    current: Vec<u8>,
    scratch: Vec<u8>,
    zstd: Option<zstd::bulk::Decompressor<'static>>,
}

impl Decoder {
    /// Returns the full decoded BGRX frame.
    pub fn decode(&mut self, header: &FrameHeader, payload: &[u8]) -> Result<&[u8]> {
        let expected = header.width as usize * header.height as usize * 4;
        let zstd = match &mut self.zstd {
            Some(z) => z,
            None => self.zstd.insert(zstd::bulk::Decompressor::new()?),
        };
        let target = match header.codec {
            Codec::ZstdKey => &mut self.current,
            Codec::ZstdDelta => {
                ensure!(self.current.len() == expected, "delta without matching keyframe");
                &mut self.scratch
            }
        };
        target.clear();
        target.reserve(expected);
        let n = zstd.decompress_to_buffer(payload, target).context("zstd decompress")?;
        ensure!(n == expected, "frame size mismatch");
        if header.codec == Codec::ZstdDelta {
            for (c, d) in self.current.iter_mut().zip(&self.scratch) {
                *c ^= d;
            }
        }
        Ok(&self.current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_then_delta_round_trips() {
        let mut enc = Encoder::new(1).unwrap();
        let mut dec = Decoder::default();
        let (w, h) = (64u32, 32u32);
        let a: Vec<u8> = (0..w * h * 4).map(|i| (i % 251) as u8).collect();
        let mut b = a.clone();
        b[100] ^= 0xff;
        for (input, prev, expected_codec) in [(&a, None, Codec::ZstdKey), (&b, Some(&a[..]), Codec::ZstdDelta)] {
            let (codec, payload) = enc.encode(input, prev).unwrap();
            assert_eq!(codec, expected_codec);
            let header = FrameHeader {
                window: 1,
                width: w,
                height: h,
                codec,
                encode_us: 0,
                input_seq: 0,
                payload_len: payload.len() as u32,
            };
            assert_eq!(dec.decode(&header, &payload).unwrap(), &input[..]);
        }
    }
}

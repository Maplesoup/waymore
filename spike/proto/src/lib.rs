//! Spike wire protocol and codec. THROWAWAY: postcard messages over QUIC,
//! length-prefixed on streams, one message per datagram. The real protocol
//! (Stage 1) is schema-first.

use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use anyhow::{Context, Result, ensure};
use bytes::{Bytes, BytesMut};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{io::AsyncReadExt, sync::mpsc, time::Instant};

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

/// Viewer -> host. `Hello` opens the control stream; everything after it is an
/// [`InputEnvelope`].
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum ViewerMsg {
    Hello { name: String },
    Focus { window: WindowId },
    /// `evdev` is a Linux evdev key code (spike only; Stage 1 uses W3C codes).
    Key { window: WindowId, evdev: u32, pressed: bool },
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

/// First input sequence number; 0 means "no input applied yet".
pub const FIRST_INPUT_SEQ: u64 = 1;

/// A sequenced input event. Each one is sent on the reliable control stream and,
/// on the fast path, twice as a datagram; the host applies them once, in order.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct InputEnvelope {
    pub seq: u64,
    pub msg: ViewerMsg,
}

/// Header of one encoded window frame. On the window's stream, `payload_len`
/// bytes of payload follow it; small frames are also sent as datagrams.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FrameHeader {
    pub window: WindowId,
    /// Per-window frame number, starting at 0 for each viewer session.
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub codec: Codec,
    /// Time the host spent encoding this frame.
    pub encode_us: u32,
    /// Highest input `seq` the host had applied when this buffer was committed.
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

/// Reads a frame header and its payload. The payload is read straight into its
/// own buffer (no zero-fill, no copy), so it can be handed off.
pub async fn read_frame(stream: &mut quinn::RecvStream) -> Result<Option<(FrameHeader, Bytes)>> {
    let Some(header) = read_msg::<FrameHeader>(stream).await? else { return Ok(None) };
    let len = header.payload_len as usize;
    ensure!(len <= MAX_MSG, "payload of {len} bytes exceeds limit");
    let mut payload = BytesMut::with_capacity(len);
    while payload.len() < len {
        ensure!(stream.read_buf(&mut payload).await? > 0, "stream ended inside a frame");
    }
    Ok(Some((header, payload.freeze())))
}

/// Encodes one message as one datagram.
pub fn to_datagram<T: Serialize>(msg: &T) -> Result<Bytes> {
    Ok(postcard::to_stdvec(msg)?.into())
}

/// Decodes one datagram; borrowed fields (like a frame payload) point into it.
pub fn from_datagram<'a, T: Deserialize<'a>>(datagram: &'a [u8]) -> Result<T> {
    Ok(postcard::from_bytes(datagram)?)
}

/// Delay before the duplicate copy of a fast-path datagram, so one short loss
/// burst doesn't take out both copies.
pub const DUPLICATE_DELAY: Duration = Duration::from_millis(4);

/// Sends each fast-path datagram now and a duplicate after [`DUPLICATE_DELAY`].
/// One task per connection handles the delayed copies, in order. Datagrams are
/// unreliable, so failures are ignored: the reliable stream copy is the backstop.
#[derive(Clone)]
pub struct DatagramSender {
    conn: quinn::Connection,
    delayed: mpsc::UnboundedSender<(Instant, Bytes)>,
}

impl DatagramSender {
    pub fn new(conn: quinn::Connection) -> Self {
        let (delayed, mut queue) = mpsc::unbounded_channel::<(Instant, Bytes)>();
        let resend = conn.clone();
        tokio::spawn(async move {
            while let Some((due, datagram)) = queue.recv().await {
                tokio::time::sleep_until(due).await;
                let _ = resend.send_datagram(datagram);
            }
        });
        Self { conn, delayed }
    }

    /// Whether `datagram` fits the path's current datagram size limit.
    pub fn fits(&self, datagram: &[u8]) -> bool {
        self.conn.max_datagram_size().is_some_and(|max| datagram.len() <= max)
    }

    pub fn send_twice(&self, datagram: Bytes) {
        let _ = self.conn.send_datagram(datagram.clone());
        let _ = self.delayed.send((Instant::now() + DUPLICATE_DELAY, datagram));
    }
}

/// Delivers items exactly once and in sequence order, whichever path (reliable
/// stream or datagram) brings each one first.
pub struct Reorder<T> {
    next: u64,
    early: BTreeMap<u64, T>,
}

impl<T> Reorder<T> {
    pub fn new(first: u64) -> Self {
        Self { next: first, early: BTreeMap::new() }
    }

    /// Accepts an item and returns everything now deliverable, in order, with its seq.
    pub fn push(&mut self, seq: u64, item: T) -> Vec<(u64, T)> {
        if seq < self.next {
            return Vec::new(); // duplicate
        }
        self.early.insert(seq, item);
        let mut ready = Vec::new();
        while let Some(item) = self.early.remove(&self.next) {
            ready.push((self.next, item));
            self.next += 1;
        }
        ready
    }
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

    fn header(seq: u64, codec: Codec, width: u32, height: u32, payload_len: usize) -> FrameHeader {
        FrameHeader { window: 1, seq, width, height, codec, encode_us: 0, input_seq: 0, payload_len: payload_len as u32 }
    }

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
            let header = header(0, codec, w, h, payload.len());
            assert_eq!(dec.decode(&header, &payload).unwrap(), &input[..]);
        }
    }

    #[test]
    fn frame_datagram_borrows_payload() {
        let payload = vec![7u8; 300];
        let datagram = to_datagram(&(header(9, Codec::ZstdDelta, 1, 1, payload.len()), &payload[..])).unwrap();
        let (parsed, body): (FrameHeader, &[u8]) = from_datagram(&datagram).unwrap();
        assert_eq!((parsed.seq, body), (9, &payload[..]));
    }

    #[test]
    fn reorder_delivers_once_in_order() {
        let mut r = Reorder::new(1);
        assert!(r.push(2, 'b').is_empty());
        assert_eq!(r.push(1, 'a'), vec![(1, 'a'), (2, 'b')]);
        assert!(r.push(2, 'b').is_empty(), "duplicate dropped");
        assert_eq!(r.push(3, 'c'), vec![(3, 'c')]);
    }
}

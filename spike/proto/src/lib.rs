//! Spike wire protocol and codec. THROWAWAY: postcard messages over QUIC,
//! length-prefixed on streams, one message per datagram. The real protocol
//! (Stage 1) is schema-first.

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

pub mod fec;

use anyhow::{Context, Result, bail, ensure};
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
    /// The window's text caret (from text-input-v3), in physical pixels
    /// relative to the window, or None when it has no active text input.
    /// `input_seq` is the last input applied when the app reported it, so the
    /// viewer can tell which of its keystrokes the position already reflects.
    Caret { window: WindowId, rect: Option<(i32, i32, i32, i32)>, input_seq: u64 },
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
    /// zstd of the frame XORed with the previous one (unchanged pixels become
    /// zero). The previous frame is first shifted up by `scroll` rows (down if
    /// negative), so scrolled content also XORs to zero; rows the shift
    /// uncovers keep their previous contents.
    ZstdDelta { scroll: i32 },
    /// H.264 IDR access unit (Annex B). The decoder starts afresh here.
    H264Key,
    /// H.264 access unit predicted from the previous ones.
    H264Delta,
}

/// First input sequence number; 0 means "no input applied yet".
/// Viewer -> host, on the viewer's feedback stream.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum Feedback {
    /// Every frame of `window` up to and including `seq` has been decoded. The
    /// host keeps at most about a congestion window of frames unacknowledged,
    /// so frames are skipped at the source instead of queueing in the transport.
    Ack { window: WindowId, seq: u64 },
    /// Frame `seq` of `window` was lost (too few FEC symbols arrived): resend it
    /// on the reliable stream.
    Nack { window: WindowId, seq: u64 },
    /// Frame `seq` arrived but waits behind a missing earlier one: it's no
    /// longer in flight and needs no resend.
    Received { window: WindowId, seq: u64 },
}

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
/// QUIC congestion controller (the sender's choice governs each direction).
#[derive(Clone, Copy, Debug, Default, clap::ValueEnum)]
pub enum Congestion {
    /// quinn's default: loss-based, so random loss cuts throughput.
    #[default]
    Cubic,
    /// Model-based (quinn's experimental BBRv1): random loss doesn't cut throughput.
    Bbr,
}

impl Codec {
    pub fn is_key(self) -> bool {
        matches!(self, Codec::ZstdKey | Codec::H264Key)
    }
}

pub fn transport_config(congestion: Congestion) -> quinn::TransportConfig {
    transport_config_with_window(congestion, None)
}

/// [`transport_config`] with the congestion controller's initial window set
/// (bytes), for resuming a path whose capacity was measured before.
pub fn transport_config_with_window(congestion: Congestion, initial_window: Option<u64>) -> quinn::TransportConfig {
    let mut t = quinn::TransportConfig::default();
    match (congestion, initial_window) {
        (Congestion::Bbr, window) => {
            let mut bbr = quinn::congestion::BbrConfig::default();
            if let Some(window) = window {
                bbr.initial_window(window);
            }
            t.congestion_controller_factory(Arc::new(bbr));
        }
        (Congestion::Cubic, Some(window)) => {
            let mut cubic = quinn::congestion::CubicConfig::default();
            cubic.initial_window(window);
            t.congestion_controller_factory(Arc::new(cubic));
        }
        (Congestion::Cubic, None) => {}
    }
    t.max_concurrent_uni_streams(1024u32.into())
        .keep_alive_interval(Some(Duration::from_secs(2)))
        .max_idle_timeout(Some(Duration::from_secs(10).try_into().expect("idle timeout")))
        .stream_receive_window((32u32 << 20).into())
        .receive_window((128u32 << 20).into())
        .send_window(128 << 20)
        // Whole FEC-coded frames go out as datagrams; quinn drops the oldest when this fills.
        .datagram_send_buffer_size(8 << 20)
        .datagram_receive_buffer_size(Some(8 << 20));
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
        self.send_now(datagram.clone());
        self.send_later(datagram);
    }

    pub fn send_now(&self, datagram: Bytes) {
        let _ = self.conn.send_datagram(datagram);
    }

    /// Sends after [`DUPLICATE_DELAY`], so a short loss burst doesn't hit both copies.
    pub fn send_later(&self, datagram: Bytes) {
        let _ = self.delayed.send((Instant::now() + DUPLICATE_DELAY, datagram));
    }

    /// The path's current datagram size limit.
    pub fn max_size(&self) -> Option<usize> {
        self.conn.max_datagram_size()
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

    /// The next seq to be delivered.
    pub fn next(&self) -> u64 {
        self.next
    }

    /// Whether `seq` has arrived (delivered, or waiting behind a gap).
    pub fn has(&self, seq: u64) -> bool {
        seq < self.next || self.early.contains_key(&seq)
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

/// Row `y` of the previous frame shifted up by `scroll` rows: the source row,
/// or row `y` itself where the shift uncovers it.
fn source_row(y: usize, scroll: i32, height: usize) -> usize {
    let src = y as i64 + scroll as i64;
    if (0..height as i64).contains(&src) { src as usize } else { y }
}

/// Cheap 64-bit hash of a pixel row, for scroll detection.
/// A fast fingerprint of one row of pixels (FNV-style over 8-byte words).
pub fn row_hash(row: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for word in row.chunks_exact(8) {
        h = (h ^ u64::from_le_bytes(word.try_into().unwrap())).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Finds how many rows the content moved up between two frames (negative:
/// down): rows whose hash is unique in the previous frame vote for a shift.
/// Returns 0 unless the winning shift matches more rows than leaving the frame
/// in place does, counting every row both ways (blank rows match either way,
/// and line-spaced text has hundreds of them).
fn detect_scroll(cur: &[u64], prev: &[u64]) -> i32 {
    let mut seen: HashMap<u64, Option<usize>> = HashMap::with_capacity(prev.len());
    for (y, &h) in prev.iter().enumerate() {
        seen.entry(h).and_modify(|e| *e = None).or_insert(Some(y));
    }
    let mut votes: HashMap<i32, usize> = HashMap::new();
    for (y, h) in cur.iter().enumerate() {
        if let Some(Some(py)) = seen.get(h) {
            *votes.entry(*py as i32 - y as i32).or_default() += 1;
        }
    }
    let Some((&scroll, &count)) = votes.iter().filter(|(dy, _)| **dy != 0).max_by_key(|(_, n)| **n) else { return 0 };
    let unchanged = cur.iter().zip(prev).filter(|(a, b)| a == b).count();
    let shifted = cur.iter().enumerate().filter(|&(y, h)| prev[source_row(y, scroll, cur.len())] == *h).count();
    if count >= 8 && shifted > unchanged { scroll } else { 0 }
}

/// Per-window encoder. The caller keeps the previous frame, so the encoder
/// never copies whole frames; it only remembers the previous frame's row hashes.
pub struct Encoder {
    scratch: Vec<u8>,
    hashes: Vec<u64>,
    prev_hashes: Vec<u64>,
    zstd: zstd::bulk::Compressor<'static>,
}

impl Encoder {
    pub fn new(level: i32) -> Result<Self> {
        Ok(Self { scratch: Vec::new(), hashes: Vec::new(), prev_hashes: Vec::new(), zstd: zstd::bulk::Compressor::new(level)? })
    }

    /// Frames must be tightly packed BGRX (stride = width * 4), and `prev` must
    /// be the frame passed to the previous call. A delta is used when `prev`
    /// has the same size, otherwise a keyframe. When most rows changed (the
    /// content was replaced, not edited or scrolled), the XOR delta is mostly
    /// noise and can come out bigger than a keyframe, so both are tried.
    pub fn encode(&mut self, frame: &[u8], prev: Option<&[u8]>, width: u32) -> Result<(Codec, Vec<u8>)> {
        let stride = width as usize * 4;
        ensure!(stride > 0 && frame.len().is_multiple_of(stride), "frame is not whole rows of {width} pixels");
        let height = frame.len() / stride;
        self.hashes.clear();
        self.hashes.extend(frame.chunks_exact(stride).map(row_hash));
        let out = match prev {
            Some(prev) if prev.len() == frame.len() && self.prev_hashes.len() == height => {
                let scroll = detect_scroll(&self.hashes, &self.prev_hashes);
                self.scratch.resize(frame.len(), 0);
                for (y, (dst, cur)) in self.scratch.chunks_exact_mut(stride).zip(frame.chunks_exact(stride)).enumerate() {
                    let src = source_row(y, scroll, height);
                    for ((d, a), b) in dst.iter_mut().zip(cur).zip(&prev[src * stride..][..stride]) {
                        *d = a ^ b;
                    }
                }
                let delta = self.zstd.compress(&self.scratch)?;
                let matching = (0..height).filter(|&y| self.hashes[y] == self.prev_hashes[source_row(y, scroll, height)]).count();
                if matching < height / 2 && let key = self.zstd.compress(frame)? && key.len() < delta.len() {
                    (Codec::ZstdKey, key)
                } else {
                    (Codec::ZstdDelta { scroll }, delta)
                }
            }
            _ => (Codec::ZstdKey, self.zstd.compress(frame)?),
        };
        std::mem::swap(&mut self.hashes, &mut self.prev_hashes);
        Ok(out)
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
        let stride = header.width as usize * 4;
        let height = header.height as usize;
        let expected = stride * height;
        let zstd = match &mut self.zstd {
            Some(z) => z,
            None => self.zstd.insert(zstd::bulk::Decompressor::new()?),
        };
        let target = match header.codec {
            Codec::ZstdKey => &mut self.current,
            Codec::ZstdDelta { .. } => {
                ensure!(self.current.len() == expected, "delta without matching keyframe");
                &mut self.scratch
            }
            Codec::H264Key | Codec::H264Delta => bail!("H.264 frames are decoded by spike-video"),
        };
        target.clear();
        target.reserve(expected);
        let n = zstd.decompress_to_buffer(payload, target).context("zstd decompress")?;
        ensure!(n == expected, "frame size mismatch");
        if let Codec::ZstdDelta { scroll } = header.codec {
            // Shift in place, the same way the encoder read its reference rows.
            let shift = scroll.unsigned_abs() as usize;
            if shift > 0 && shift < height {
                if scroll > 0 {
                    self.current.copy_within(shift * stride.., 0);
                } else {
                    self.current.copy_within(..(height - shift) * stride, shift * stride);
                }
            }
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
        for (input, prev, expected_codec) in [(&a, None, Codec::ZstdKey), (&b, Some(&a[..]), Codec::ZstdDelta { scroll: 0 })] {
            let (codec, payload) = enc.encode(input, prev, w).unwrap();
            assert_eq!(codec, expected_codec);
            let header = header(0, codec, w, h, payload.len());
            assert_eq!(dec.decode(&header, &payload).unwrap(), &input[..]);
        }
    }

    #[test]
    fn scroll_is_detected_and_round_trips() {
        let (w, h) = (16u32, 64u32);
        let stride = (w * 4) as usize;
        // Distinct rows, like lines of text, plus a few identical blank rows.
        let row = |i: u32| -> Vec<u8> { (0..stride).map(|x| if i % 10 == 9 { 0 } else { ((i * 31 + x as u32 * 7) % 251) as u8 }).collect() };
        let frame = |first: u32| -> Vec<u8> { (first..first + h).flat_map(row).collect() };
        for scroll in [5i32, -3, 40] {
            let mut enc = Encoder::new(1).unwrap();
            let mut dec = Decoder::default();
            let a = frame(100);
            let b = frame((100 + scroll) as u32);
            let (codec, payload) = enc.encode(&a, None, w).unwrap();
            dec.decode(&header(0, codec, w, h, payload.len()), &payload).unwrap();
            let (codec, payload) = enc.encode(&b, Some(&a), w).unwrap();
            assert_eq!(codec, Codec::ZstdDelta { scroll });
            assert_eq!(dec.decode(&header(1, codec, w, h, payload.len()), &payload).unwrap(), &b[..]);
        }
    }

    #[test]
    fn scroll_is_detected_in_line_spaced_text() {
        // Like a web page: each line of text is followed by two blank rows, so
        // most rows are blank and match whether or not the frame moved.
        let (w, h) = (16u32, 90u32);
        let stride = (w * 4) as usize;
        let row = |i: u32| -> Vec<u8> { (0..stride).map(|x| if i % 3 != 0 { 0xff } else { ((i * 31 + x as u32 * 7) % 251) as u8 }).collect() };
        let frame = |first: u32| -> Vec<u8> { (first..first + h).flat_map(row).collect() };
        let a = frame(300);
        for scroll in [7i32, -11, 30] {
            let b = frame((300 + scroll) as u32);
            let mut enc = Encoder::new(1).unwrap();
            enc.encode(&a, None, w).unwrap();
            assert_eq!(enc.encode(&b, Some(&a), w).unwrap().0, Codec::ZstdDelta { scroll });
        }
    }

    #[test]
    fn replaced_content_falls_back_to_a_keyframe() {
        let (w, h) = (64u32, 64u32);
        let len = (w * h * 4) as usize;
        // Noise, then a flat colour: the XOR delta is all noise, the keyframe tiny.
        let mut x = 1u32;
        let noise: Vec<u8> = (0..len).map(|_| { x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345); (x >> 16) as u8 }).collect();
        let flat = vec![0x40u8; len];
        let mut enc = Encoder::new(1).unwrap();
        let mut dec = Decoder::default();
        let (codec, payload) = enc.encode(&noise, None, w).unwrap();
        dec.decode(&header(0, codec, w, h, payload.len()), &payload).unwrap();
        let (codec, payload) = enc.encode(&flat, Some(&noise), w).unwrap();
        assert_eq!(codec, Codec::ZstdKey);
        assert_eq!(dec.decode(&header(1, codec, w, h, payload.len()), &payload).unwrap(), &flat[..]);
        // And deltas resume against the keyframe.
        let (codec, _) = enc.encode(&flat, Some(&flat), w).unwrap();
        assert_eq!(codec, Codec::ZstdDelta { scroll: 0 });
    }

    #[test]
    fn frame_datagram_borrows_payload() {
        let payload = vec![7u8; 300];
        let datagram = to_datagram(&(header(9, Codec::ZstdDelta { scroll: 0 }, 1, 1, payload.len()), &payload[..])).unwrap();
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

/// Socket buffer size asked for; Linux caps it at `net.core.rmem_max` /
/// `wmem_max` (often 4 MB, sometimes only 208 KB).
pub const SOCKET_BUFFER: usize = 4 << 20;

/// A UDP socket with big kernel buffers. With the 208 KB default, a burst at
/// the start of a session (a keyframe plus the frames behind it, sent within
/// a resumed congestion window) overflows the receiver's buffer and the
/// kernel drops packets (`RcvbufErrors` in /proc/net/snmp).
pub fn udp_socket(bind: std::net::SocketAddr) -> Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(bind), Type::DGRAM, Some(Protocol::UDP))?;
    // Best effort: the kernel clamps to its maximum rather than failing.
    let _ = socket.set_recv_buffer_size(SOCKET_BUFFER);
    let _ = socket.set_send_buffer_size(SOCKET_BUFFER);
    socket.bind(&bind.into()).with_context(|| format!("binding {bind}"))?;
    socket.set_nonblocking(true)?;
    let (recv, send) = (socket.recv_buffer_size()?, socket.send_buffer_size()?);
    if recv < SOCKET_BUFFER {
        tracing::warn!(recv, send, "UDP socket buffers capped by the kernel (raise net.core.rmem_max / wmem_max)");
    }
    Ok(socket.into())
}

/// A quinn endpoint on a [`udp_socket`].
pub fn endpoint(bind: std::net::SocketAddr, server: Option<quinn::ServerConfig>) -> Result<quinn::Endpoint> {
    Ok(quinn::Endpoint::new(quinn::EndpointConfig::default(), server, udp_socket(bind)?, Arc::new(quinn::TokioRuntime))?)
}

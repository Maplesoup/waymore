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
pub mod lossy;
pub mod pixels;
pub mod rate;

pub use lossy::Ring;
pub use pixels::Pixels;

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
    /// A delta against the previous frame. The payload is a [`DeltaLayout`]
    /// (postcard) then zstd of the changed rows XORed with their reference
    /// rows. Each row's reference is a row of the previous frame: the zone it
    /// lies in says how far that zone's content moved up (down if negative),
    /// so a scrolled pane between static toolbars costs only its new rows.
    /// `scroll` is the largest moving zone's shift (0 if none moved).
    ZstdDelta { scroll: i32 },
    /// H.264 IDR access unit (Annex B). The decoder starts afresh here. The
    /// picture's rows are laid out by `ring` ([`lossy::Ring`]): rotate them
    /// back for display.
    H264Key { ring: Ring },
    /// H.264 access unit predicted from the previous ones. `scroll` is the
    /// largest moving zone's shift from the previous frame, when the host
    /// tracked it (not for frames it never saw on the CPU).
    H264Delta { scroll: Option<i32>, ring: Ring },
    /// One band of a lossy window's lossless refresh: a delta like
    /// [`Codec::ZstdDelta`] against the last lossless frame, but only display
    /// rows `first..=last` show it; every other row keeps the lossy picture
    /// until a later band reaches it (see [`lossy::RefreshPlan`]).
    ZstdRefresh { first: u32, last: u32 },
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
    /// Frame `seq`'s source datagrams arrived as a train: `datagrams` of them,
    /// with `bytes` after the first spread over `span_us` (see [`rate::TrainRate`]).
    Delivered { window: WindowId, seq: u64, datagrams: u16, bytes: u32, span_us: u32 },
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
        matches!(self, Codec::ZstdKey | Codec::H264Key { .. })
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

/// Sends fast-path datagrams: now, after a delay, or paced. One task per
/// connection sends the delayed and paced ones, in order. Datagrams are
/// unreliable, so failures are ignored: the reliable stream copy is the backstop.
#[derive(Clone)]
pub struct DatagramSender {
    conn: quinn::Connection,
    delayed: mpsc::UnboundedSender<(Instant, Bytes)>,
    paced: Arc<std::sync::Mutex<Pacing>>,
}

/// The path's measured delivery rate, and when the pacer is next free.
#[derive(Default)]
struct Pacing {
    rate: rate::TrainRate,
    next_free: Option<Instant>,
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
        Self { conn, delayed, paced: Arc::default() }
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

    /// Sends one datagram of a frame, no sooner than `min_delay` from now and
    /// paced at the path's measured rate (see [`rate::TrainRate`]); at once
    /// (or after `min_delay`) until a rate is known.
    pub fn send_paced(&self, datagram: Bytes, min_delay: Duration) {
        let now = Instant::now();
        let mut paced = self.paced.lock().unwrap();
        let Some(rate) = paced.rate.pacing_rate().filter(|&r| r > 0) else {
            drop(paced);
            if min_delay.is_zero() { self.send_now(datagram) } else { let _ = self.delayed.send((now + min_delay, datagram)); }
            return;
        };
        let due = paced.next_free.map_or(now, |t| t.max(now)).max(now + min_delay);
        paced.next_free = Some(due + Duration::from_secs_f64(datagram.len() as f64 / rate as f64));
        if due <= now && min_delay.is_zero() {
            drop(paced);
            self.send_now(datagram);
        } else {
            let _ = self.delayed.send((due, datagram));
        }
    }

    /// Books `bytes` of a frame going on a stream into the pacer: how long to
    /// wait before writing it, so it starts once the frames ahead of it have
    /// left. Without this, stream frames leave at quinn's own pacing (1.25 ×
    /// window / RTT, many times a bandwidth-limited path's rate while its BBR
    /// window is oversized: spike finding 62) and overflow the bottleneck's
    /// queue. Stream data is paced at the measured rate itself, not above it:
    /// it comes in big frames (lossless refreshes, resends), where pacing 1.5×
    /// faster than the path queues a third of the frame. Zero until a rate is known.
    pub fn reserve(&self, bytes: usize) -> Duration {
        let now = Instant::now();
        let mut paced = self.paced.lock().unwrap();
        let Some(rate) = paced.rate.rate().filter(|&r| r > 0) else { return Duration::ZERO };
        let due = paced.next_free.map_or(now, |t| t.max(now));
        paced.next_free = Some(due + Duration::from_secs_f64(bytes as f64 / rate as f64));
        due - now
    }

    /// When everything booked into the pacer so far will have left.
    pub fn idle_at(&self) -> Instant {
        let now = Instant::now();
        self.paced.lock().unwrap().next_free.map_or(now, |t| t.max(now))
    }

    /// Records a frame train the viewer measured; the frame was handed to the
    /// transport when its pacer ran at `transport_rate` bytes per second.
    pub fn on_train(&self, datagrams: u16, bytes: u64, span: Duration, transport_rate: u64) {
        let mut paced = self.paced.lock().unwrap();
        let sent_rate = paced.rate.pacing_rate().map_or(transport_rate, |ours| ours.min(transport_rate));
        paced.rate.on_train(datagrams, bytes, span, sent_rate);
    }

    /// The most bytes to keep in flight, once the path's rate is known.
    pub fn inflight_cap(&self, min_rtt: Duration) -> Option<u64> {
        self.paced.lock().unwrap().rate.inflight_cap(min_rtt)
    }

    /// The path's measured delivery rate, bytes per second.
    pub fn rate(&self) -> Option<u64> {
        self.paced.lock().unwrap().rate.rate()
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

/// A fast fingerprint of one row of pixels (XXH3, SIMD). Rows with equal
/// hashes are treated as equal: a 64-bit collision is vanishingly unlikely
/// (Stage 1 should use 128 bits or verify).
pub fn row_hash(row: &[u8]) -> u64 {
    xxhash_rust::xxh3::xxh3_64(row)
}

/// Rows `first..=last` of a frame take their reference rows from the previous
/// frame `shift` rows further down (up if negative). Where that falls outside
/// the frame (rows a scroll uncovered), the reference is all zeros: the new
/// content is sent as it is, not XORed with whatever used to be there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Zone {
    pub first: u32,
    pub last: u32,
    pub shift: i32,
}

/// How a delta frame is laid out: zones covering every row, top to bottom,
/// and the runs of rows (first, last) whose XOR against their reference is in
/// the payload; every other row equals its reference.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DeltaLayout {
    pub zones: Vec<Zone>,
    pub rows: Vec<(u32, u32)>,
}

/// Row `y`'s reference row in the previous frame, for a zone shifted by
/// `shift`; None where the shift uncovers it.
pub(crate) fn zone_source(y: usize, shift: i32, height: usize) -> Option<usize> {
    let src = y as i64 + shift as i64;
    (0..height as i64).contains(&src).then_some(src as usize)
}

/// Splits the frame into a static part and a part that moved by `scroll`:
/// each row whose hash matches its shifted source belongs to the moving part,
/// each that matches the same row to the static part, and rows that match
/// both or neither (blank rows, new content, a moved scrollbar thumb) join
/// the row above (or below, at the top).
pub(crate) fn plan_zones(cur: &[u64], prev: &[u64], scroll: i32) -> Vec<Zone> {
    let h = cur.len();
    let shifted = |y: usize| {
        let src = y as i64 + scroll as i64;
        (0..h as i64).contains(&src) && cur[y] == prev[src as usize]
    };
    let mut choice: Vec<Option<bool>> =
        (0..h).map(|y| match (shifted(y), cur[y] == prev[y]) { (true, false) => Some(true), (false, true) => Some(false), _ => None }).collect();
    let first_known = choice.iter().flatten().next().copied().unwrap_or(scroll != 0);
    let mut last = first_known;
    for c in &mut choice {
        last = *c.get_or_insert(last);
    }
    let mut zones: Vec<Zone> = Vec::new();
    for (y, c) in choice.into_iter().enumerate() {
        let shift = if c.unwrap() { scroll } else { 0 };
        match zones.last_mut() {
            Some(z) if z.shift == shift => z.last = y as u32,
            _ => zones.push(Zone { first: y as u32, last: y as u32, shift }),
        }
    }
    zones
}

/// Finds how many rows the content moved up between two frames (negative:
/// down): rows whose hash is unique in the previous frame vote for a shift.
/// Returns 0 unless the winning shift matches more rows than leaving the frame
/// in place does, counting every row both ways (blank rows match either way,
/// and line-spaced text has hundreds of them).
pub(crate) fn detect_scroll(cur: &[u64], prev: &[u64]) -> i32 {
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

/// Where the last [`Encoder::encode`] call spent its time, and what the delta
/// held (for profiling; the spike logs it per frame).
#[derive(Clone, Debug, Default)]
pub struct EncodeStats {
    pub hash: Duration,
    pub detect: Duration,
    pub xor: Duration,
    pub compress: Duration,
    /// Compressing the whole frame as a keyframe candidate (zero if not tried).
    pub key: Duration,
    /// Rows whose delta isn't all zero.
    pub changed_rows: usize,
    /// Runs of consecutive changed rows (first, last), with each run's
    /// leftmost and rightmost changed byte column.
    pub changed_runs: Vec<(usize, usize, usize, usize)>,
    /// First and last changed row, if any.
    pub changed_span: Option<(usize, usize)>,
    /// Leftmost and rightmost changed byte column (BGRX bytes), if any.
    pub changed_cols: Option<(usize, usize)>,
}

/// Per-window encoder. The caller keeps the previous frame, so the encoder
/// never copies whole frames; it only remembers the previous frame's row hashes.
pub struct Encoder {
    scratch: Vec<u8>,
    hashes: Vec<u64>,
    prev_hashes: Vec<u64>,
    zstd: zstd::bulk::Compressor<'static>,
    pub stats: EncodeStats,
    /// Also fill in the residual fields of `stats` (costs a pass over the delta).
    pub profile: bool,
}

impl Encoder {
    pub fn new(level: i32) -> Result<Self> {
        Ok(Self {
            scratch: Vec::new(),
            hashes: Vec::new(),
            prev_hashes: Vec::new(),
            zstd: zstd::bulk::Compressor::new(level)?,
            stats: EncodeStats::default(),
            profile: false,
        })
    }

    /// `prev` must be the frame passed to the previous call. A delta is used
    /// when `prev` has the same size, otherwise a keyframe. When most rows
    /// changed (the content was replaced, not edited or scrolled), the delta
    /// can come out bigger than a keyframe, so both are tried. Rows `frame`
    /// shares with `prev` aren't hashed again.
    pub fn encode(&mut self, frame: &Pixels, prev: Option<&Pixels>) -> Result<(Codec, Vec<u8>)> {
        self.encode_with(frame, prev, true)
    }

    /// A delta against `prev`, even where a keyframe would be smaller: for a
    /// band of a lossless refresh, whose other rows the viewer doesn't show.
    pub fn encode_delta(&mut self, frame: &Pixels, prev: &Pixels) -> Result<Vec<u8>> {
        ensure!(
            (prev.width(), prev.height()) == (frame.width(), frame.height()) && self.prev_hashes.len() == frame.height() as usize,
            "a delta needs the previous frame"
        );
        Ok(self.encode_with(frame, Some(prev), false)?.1)
    }

    fn encode_with(&mut self, frame: &Pixels, prev: Option<&Pixels>, allow_key: bool) -> Result<(Codec, Vec<u8>)> {
        let stride = frame.width() as usize * 4;
        let height = frame.height() as usize;
        ensure!(stride > 0 && height > 0, "empty frame");
        let prev = prev.filter(|p| (p.width(), p.height()) == (frame.width(), frame.height()) && self.prev_hashes.len() == height);
        let mut stats = EncodeStats::default();
        let t = std::time::Instant::now();
        self.hashes.clear();
        self.hashes.extend((0..height).map(|y| match prev {
            Some(prev) if frame.shares_row(prev, y) => self.prev_hashes[y],
            _ => row_hash(frame.row(y)),
        }));
        stats.hash = t.elapsed();
        let out = match prev {
            Some(prev) => {
                let t = std::time::Instant::now();
                let scroll = detect_scroll(&self.hashes, &self.prev_hashes);
                let zones = plan_zones(&self.hashes, &self.prev_hashes, scroll);
                let mut refs: Vec<Option<usize>> = Vec::with_capacity(height);
                for z in &zones {
                    refs.extend((z.first as usize..=z.last as usize).map(|y| zone_source(y, z.shift, height)));
                }
                let mut layout = DeltaLayout { zones, rows: Vec::new() };
                for y in (0..height).filter(|&y| refs[y].is_none_or(|r| self.hashes[y] != self.prev_hashes[r])) {
                    match layout.rows.last_mut() {
                        Some(run) if run.1 + 1 == y as u32 => run.1 = y as u32,
                        _ => layout.rows.push((y as u32, y as u32)),
                    }
                }
                stats.detect = t.elapsed();
                let t = std::time::Instant::now();
                self.scratch.clear();
                for &(first, last) in &layout.rows {
                    for y in first as usize..=last as usize {
                        let cur = frame.row(y);
                        match refs[y] {
                            Some(r) => self.scratch.extend(cur.iter().zip(prev.row(r)).map(|(a, b)| a ^ b)),
                            None => self.scratch.extend_from_slice(cur),
                        }
                    }
                }
                stats.xor = t.elapsed();
                if self.profile {
                    residual_stats(&self.scratch, stride, &layout.rows, &mut stats);
                }
                let t = std::time::Instant::now();
                let mut delta = postcard::to_stdvec(&layout)?;
                delta.extend_from_slice(&self.zstd.compress(&self.scratch)?);
                stats.compress = t.elapsed();
                let changed: usize = layout.rows.iter().map(|&(a, b)| (b - a + 1) as usize).sum();
                let key = if allow_key && changed > height / 2 {
                    let t = std::time::Instant::now();
                    self.scratch.clear();
                    frame.pack_into(&mut self.scratch);
                    let key = self.zstd.compress(&self.scratch)?;
                    stats.key = t.elapsed();
                    Some(key)
                } else {
                    None
                };
                let scroll = lossy::largest_moving(&layout.zones).map_or(0, |z| z.shift);
                match key {
                    Some(key) if key.len() < delta.len() => (Codec::ZstdKey, key),
                    _ => (Codec::ZstdDelta { scroll }, delta),
                }
            }
            None => {
                let t = std::time::Instant::now();
                self.scratch.clear();
                frame.pack_into(&mut self.scratch);
                let key = self.zstd.compress(&self.scratch)?;
                stats.key = t.elapsed();
                (Codec::ZstdKey, key)
            }
        };
        self.stats = stats;
        std::mem::swap(&mut self.hashes, &mut self.prev_hashes);
        Ok(out)
    }

    /// Forgets the last [`Encoder::encode`] (its output wasn't sent): the next
    /// call's `prev` is the frame before it again.
    pub fn undo(&mut self) {
        std::mem::swap(&mut self.hashes, &mut self.prev_hashes);
    }

    /// Row hashes of the frame last encoded.
    pub fn row_hashes(&self) -> &[u64] {
        &self.prev_hashes
    }
}

/// Fills in which rows and columns of a delta are non-zero. `delta` holds the
/// XOR of the rows in `rows`, packed.
fn residual_stats(delta: &[u8], stride: usize, rows: &[(u32, u32)], stats: &mut EncodeStats) {
    let ys = rows.iter().flat_map(|&(a, b)| a as usize..=b as usize);
    let mut prev_y = None;
    for (y, row) in ys.zip(delta.chunks_exact(stride)) {
        let Some(first) = row.iter().position(|&b| b != 0) else { continue };
        let last = row.iter().rposition(|&b| b != 0).unwrap_or(first);
        stats.changed_rows += 1;
        match stats.changed_runs.last_mut() {
            Some(run) if prev_y == Some(y.wrapping_sub(1)) => *run = (run.0, y, run.2.min(first), run.3.max(last)),
            _ => stats.changed_runs.push((y, y, first, last)),
        }
        prev_y = Some(y);
        stats.changed_span = Some((stats.changed_span.map_or(y, |s| s.0), y));
        stats.changed_cols = Some(stats.changed_cols.map_or((first, last), |(a, b)| (a.min(first), b.max(last))));
    }
}

/// Per-window decoder, the mirror of [`Encoder`]. Buffers are reused across frames.
#[derive(Default)]
pub struct Decoder {
    current: Vec<u8>,
    next: Vec<u8>,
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
        match header.codec {
            Codec::ZstdKey => {
                self.current.clear();
                self.current.reserve(expected);
                let n = zstd.decompress_to_buffer(payload, &mut self.current).context("zstd decompress")?;
                ensure!(n == expected, "frame size mismatch");
            }
            Codec::ZstdDelta { .. } | Codec::ZstdRefresh { .. } => {
                ensure!(self.current.len() == expected, "delta without matching keyframe");
                let (layout, rest) = postcard::take_from_bytes::<DeltaLayout>(payload).context("delta layout")?;
                // Zones must tile the frame top to bottom; runs must be in order, inside it.
                let mut next_row = 0u32;
                for z in &layout.zones {
                    ensure!(z.first == next_row && z.last >= z.first, "bad zones");
                    next_row = z.last + 1;
                }
                ensure!(next_row as usize == height, "zones don't cover the frame");
                let mut after = 0u32;
                for &(a, b) in &layout.rows {
                    ensure!(a >= after && b >= a && (b as usize) < height, "bad row runs");
                    after = b + 1;
                }
                let changed: usize = layout.rows.iter().map(|&(a, b)| (b - a + 1) as usize).sum();
                self.scratch.clear();
                self.scratch.reserve(changed * stride);
                let n = if changed > 0 { zstd.decompress_to_buffer(rest, &mut self.scratch).context("zstd decompress")? } else { 0 };
                ensure!(n == changed * stride, "delta size mismatch");
                // Reference rows: in place when nothing moved, else rebuilt from the old frame.
                if layout.zones.iter().any(|z| z.shift != 0) {
                    self.next.resize(expected, 0);
                    for z in &layout.zones {
                        for y in z.first as usize..=z.last as usize {
                            let dst = &mut self.next[y * stride..][..stride];
                            match zone_source(y, z.shift, height) {
                                Some(src) => dst.copy_from_slice(&self.current[src * stride..][..stride]),
                                None => dst.fill(0),
                            }
                        }
                    }
                    std::mem::swap(&mut self.current, &mut self.next);
                }
                let ys = layout.rows.iter().flat_map(|&(a, b)| a as usize..=b as usize);
                for (y, d) in ys.zip(self.scratch.chunks_exact(stride)) {
                    for (c, d) in self.current[y * stride..][..stride].iter_mut().zip(d) {
                        *c ^= d;
                    }
                }
            }
            Codec::H264Key { .. } | Codec::H264Delta { .. } => bail!("H.264 frames are decoded by spike-video"),
        }
        Ok(&self.current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encodes packed frames (no shared bands).
    fn encode_packed(enc: &mut Encoder, frame: &[u8], prev: Option<&[u8]>, w: u32) -> Result<(Codec, Vec<u8>)> {
        let h = (frame.len() / (w as usize * 4)) as u32;
        let prev = prev.map(|p| Pixels::from_packed(w, (p.len() / (w as usize * 4)) as u32, p));
        enc.encode(&Pixels::from_packed(w, h, frame), prev.as_ref())
    }

    #[test]
    fn shared_bands_are_trusted_and_round_trip() {
        let (w, h) = (4u32, 64u32);
        let mut enc = Encoder::new(1).unwrap();
        let mut dec = Decoder::default();
        let a = Pixels::update(None, w, h, |_, _| true, |y, row| row.fill(y as u8));
        // Only the band holding row 40 is redrawn.
        let b = Pixels::update(Some(&a), w, h, |first, last| (first..=last).contains(&40), |y, row| row.fill(if y == 40 { 0xee } else { y as u8 }));
        for (seq, (frame, prev)) in [(&a, None), (&b, Some(&a))].into_iter().enumerate() {
            let (codec, payload) = enc.encode(frame, prev).unwrap();
            let decoded = dec.decode(&header(seq as u64, codec, w, h, payload.len()), &payload).unwrap();
            assert_eq!(decoded, &frame.to_packed()[..]);
        }
        let (layout, _) = postcard::take_from_bytes::<DeltaLayout>(&enc.encode(&b, Some(&b)).unwrap().1).unwrap();
        assert!(layout.rows.is_empty());
    }

    #[test]
    fn an_undone_encode_leaves_the_reference_where_it_was() {
        // Frame b is encoded but not sent (it went lossy): c's delta must be
        // against a, the last frame the decoder has.
        let (w, h) = (4u32, 64u32);
        let mut enc = Encoder::new(1).unwrap();
        let mut dec = Decoder::default();
        let a = Pixels::update(None, w, h, |_, _| true, |y, row| row.fill(y as u8));
        let b = Pixels::update(Some(&a), w, h, |first, _| first >= 32, |y, row| row.fill(200 - y as u8));
        let c = Pixels::update(Some(&b), w, h, |first, _| first < 16, |y, row| row.fill(100 + y as u8));
        let (codec, payload) = enc.encode(&a, None).unwrap();
        dec.decode(&header(0, codec, w, h, payload.len()), &payload).unwrap();
        enc.encode(&b, Some(&a)).unwrap();
        enc.undo();
        assert_eq!(enc.row_hashes()[40], row_hash(a.row(40)));
        let (codec, payload) = enc.encode(&c, Some(&a)).unwrap();
        assert_eq!(dec.decode(&header(1, codec, w, h, payload.len()), &payload).unwrap(), &c.to_packed()[..]);
    }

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
            let (codec, payload) = encode_packed(&mut enc, input, prev, w).unwrap();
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
            let (codec, payload) = encode_packed(&mut enc, &a, None, w).unwrap();
            dec.decode(&header(0, codec, w, h, payload.len()), &payload).unwrap();
            let (codec, payload) = encode_packed(&mut enc, &b, Some(&a), w).unwrap();
            assert_eq!(codec, Codec::ZstdDelta { scroll });
            assert_eq!(dec.decode(&header(1, codec, w, h, payload.len()), &payload).unwrap(), &b[..]);
        }
    }

    #[test]
    fn a_static_toolbar_stays_put_while_the_page_scrolls() {
        // Like a browser: 10 toolbar rows, then a page that scrolls under it.
        let (w, h, bar) = (16u32, 80u32, 10u32);
        let stride = (w * 4) as usize;
        let row = |i: u32| -> Vec<u8> { (0..stride).map(|x| ((i * 31 + x as u32 * 7) % 251) as u8).collect() };
        let toolbar = |i: u32| -> Vec<u8> { (0..stride).map(|x| ((i * 17 + x as u32 * 3) % 13 + 200) as u8).collect() };
        let frame = |first: u32| -> Vec<u8> { (0..bar).flat_map(toolbar).chain((first..first + h - bar).flat_map(row)).collect() };
        for scroll in [6i32, -4] {
            let mut enc = Encoder::new(1).unwrap();
            let mut dec = Decoder::default();
            let a = frame(100);
            let b = frame((100 + scroll) as u32);
            let (codec, payload) = encode_packed(&mut enc, &a, None, w).unwrap();
            dec.decode(&header(0, codec, w, h, payload.len()), &payload).unwrap();
            let (codec, payload) = encode_packed(&mut enc, &b, Some(&a), w).unwrap();
            assert_eq!(codec, Codec::ZstdDelta { scroll });
            let (layout, _) = postcard::take_from_bytes::<DeltaLayout>(&payload).unwrap();
            // The toolbar is static; the page moves (rows it uncovers may join either zone).
            assert_eq!(layout.zones.len(), 2);
            assert_eq!((layout.zones[0].first, layout.zones[0].shift), (0, 0));
            assert!((bar - 1..bar + scroll.unsigned_abs()).contains(&layout.zones[0].last));
            assert_eq!((layout.zones[1].last, layout.zones[1].shift), (h - 1, scroll));
            // Only the rows the scroll uncovered are sent.
            let changed: u32 = layout.rows.iter().map(|&(a, b)| b - a + 1).sum();
            assert_eq!(changed, scroll.unsigned_abs());
            assert_eq!(dec.decode(&header(1, codec, w, h, payload.len()), &payload).unwrap(), &b[..]);
        }
    }

    #[test]
    fn random_edits_and_scrolls_round_trip() {
        // A seeded walk over frames: scrolls of part of the frame, edits,
        // replaced content; the decoder must always match exactly.
        let (w, h) = (8u32, 48u32);
        let stride = (w * 4) as usize;
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rand = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut enc = Encoder::new(1).unwrap();
        let mut dec = Decoder::default();
        let mut prev: Option<Vec<u8>> = None;
        let mut frame: Vec<u8> = (0..stride * h as usize).map(|i| (i % 7) as u8).collect();
        for seq in 0..300 {
            match rand(4) {
                0 => {
                    // Scroll rows top..bottom by s, filling with new rows.
                    let top = rand(h as u64 / 2) as usize;
                    let bottom = top + 1 + rand((h as usize - top - 1) as u64) as usize;
                    let s = rand(9) as i64 - 4;
                    let old = frame.clone();
                    for y in top..=bottom {
                        let src = y as i64 + s;
                        let row = &mut frame[y * stride..][..stride];
                        if (top as i64..=bottom as i64).contains(&src) {
                            row.copy_from_slice(&old[src as usize * stride..][..stride]);
                        } else {
                            row.iter_mut().for_each(|b| *b = rand(256) as u8);
                        }
                    }
                }
                1 => {
                    let len = frame.len() as u64;
                    (0..rand(20)).for_each(|_| frame[rand(len) as usize] = rand(256) as u8);
                }
                2 => frame.iter_mut().for_each(|b| *b = rand(3) as u8),
                _ => {}
            }
            let (codec, payload) = encode_packed(&mut enc, &frame, prev.as_deref(), w).unwrap();
            assert_eq!(dec.decode(&header(seq, codec, w, h, payload.len()), &payload).unwrap(), &frame[..], "frame {seq}");
            prev = Some(frame.clone());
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
            encode_packed(&mut enc, &a, None, w).unwrap();
            assert_eq!(encode_packed(&mut enc, &b, Some(&a), w).unwrap().0, Codec::ZstdDelta { scroll });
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
        let (codec, payload) = encode_packed(&mut enc, &noise, None, w).unwrap();
        dec.decode(&header(0, codec, w, h, payload.len()), &payload).unwrap();
        let (codec, payload) = encode_packed(&mut enc, &flat, Some(&noise), w).unwrap();
        assert_eq!(codec, Codec::ZstdKey);
        assert_eq!(dec.decode(&header(1, codec, w, h, payload.len()), &payload).unwrap(), &flat[..]);
        // And deltas resume against the keyframe.
        let (codec, _) = encode_packed(&mut enc, &flat, Some(&flat), w).unwrap();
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

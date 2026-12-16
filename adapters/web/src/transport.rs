//! VP over the browser's WebTransport (docs/design/web-viewer.md), as
//! `pw_quic::client` does it over QUIC: the control messages on the first
//! bidirectional stream, transport feedback on the first unidirectional
//! stream, each window's frames on a stream the host opens, frames' symbols
//! and audio as datagrams, input copied to datagrams and repeated.
//!
//! The browser's WebTransport is declared here rather than taken from
//! web-sys, whose bindings need `--cfg=web_sys_unstable_apis`.

use js_sys::{Object, Promise, Reflect, Uint8Array};
use pw_proto::{Deframer, Message, vp};
use pw_transport::{FrameReceiver, TICK_US};
use tokio::sync::mpsc;
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{ReadableStream, ReadableStreamDefaultReader, WritableStream, WritableStreamDefaultWriter};

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = WebTransport)]
    type Transport;
    #[wasm_bindgen(constructor, js_class = "WebTransport", catch)]
    fn new(url: &str, options: &JsValue) -> Result<Transport, JsValue>;
    #[wasm_bindgen(method, getter)]
    fn ready(this: &Transport) -> Promise;
    #[wasm_bindgen(method, js_name = createBidirectionalStream)]
    fn create_bidirectional_stream(this: &Transport) -> Promise;
    #[wasm_bindgen(method, js_name = createUnidirectionalStream)]
    fn create_unidirectional_stream(this: &Transport) -> Promise;
    #[wasm_bindgen(method, getter, js_name = incomingUnidirectionalStreams)]
    fn incoming_unidirectional_streams(this: &Transport) -> ReadableStream;
    #[wasm_bindgen(method, getter)]
    fn datagrams(this: &Transport) -> Duplex;
    #[wasm_bindgen(method)]
    fn close(this: &Transport);
    /// The connection's counters (`packetsLost`, `bytesSent`, ...); a
    /// browser without it throws.
    #[wasm_bindgen(method, js_name = getStats, catch)]
    fn get_stats(this: &Transport) -> Result<Promise, JsValue>;

    /// A bidirectional stream, and the datagrams' duplex: both have these.
    type Duplex;
    #[wasm_bindgen(method, getter)]
    fn readable(this: &Duplex) -> ReadableStream;
    #[wasm_bindgen(method, getter)]
    fn writable(this: &Duplex) -> WritableStream;
}

/// A connected host, as the native client's: send viewer messages, receive
/// host messages (frames in order per window, however they came) and
/// datagrams. The receivers end when the connection does; dropping the
/// closer detaches.
pub struct Host {
    pub outgoing: mpsc::UnboundedSender<vp::ViewerMessage>,
    pub incoming: mpsc::UnboundedReceiver<vp::HostMessage>,
    pub datagrams: mpsc::UnboundedReceiver<vp::HostDatagram>,
    pub closer: Closer,
}

/// Closes the connection when dropped.
pub struct Closer(Transport);

impl Drop for Closer {
    fn drop(&mut self) {
        self.0.close();
    }
}

fn error(e: JsValue) -> String {
    e.as_string().or_else(|| js_sys::JSON::stringify(&e).ok().and_then(|s| s.as_string())).unwrap_or_else(|| format!("{e:?}"))
}

/// The next chunk a reader gives, or None at the stream's end (or error).
async fn next_chunk(reader: &ReadableStreamDefaultReader) -> Option<JsValue> {
    let result = JsFuture::from(reader.read()).await.ok()?;
    if Reflect::get(&result, &"done".into()).ok()?.as_bool().unwrap_or(true) {
        return None;
    }
    Reflect::get(&result, &"value".into()).ok()
}

fn reader(stream: &ReadableStream) -> ReadableStreamDefaultReader {
    stream.get_reader().unchecked_into()
}

fn writer(stream: &WritableStream) -> Result<WritableStreamDefaultWriter, String> {
    stream.get_writer().map_err(error)
}

/// Writes in order, waiting for each (the stream's backpressure).
async fn write(writer: &WritableStreamDefaultWriter, bytes: &[u8]) -> bool {
    JsFuture::from(writer.write_with_chunk(&Uint8Array::from(bytes))).await.is_ok()
}

/// Sends a datagram without waiting: lost if the browser's queue is full,
/// as datagrams may be.
fn send_datagram(writer: &WritableStreamDefaultWriter, bytes: &[u8]) {
    thread_local! {
        static IGNORE: Closure<dyn FnMut(JsValue)> = Closure::new(|_| {});
    }
    let sent = writer.write_with_chunk(&Uint8Array::from(bytes));
    // A refusal is a lost datagram, not an error to report.
    IGNORE.with(|ignore| {
        let _ = sent.catch(ignore);
    });
}

/// Connects to `url` (`https://host:port/vp?…`, the device's proof in the
/// query), pinning the host's certificate for browsers by `cert_hash`.
pub async fn connect<E: pw_transport::ErasureCoder + 'static>(url: &str, cert_hash: &[u8; 32], coder: E) -> Result<Host, String> {
    let hash = Object::new();
    Reflect::set(&hash, &"algorithm".into(), &"sha-256".into()).map_err(error)?;
    Reflect::set(&hash, &"value".into(), &Uint8Array::from(&cert_hash[..])).map_err(error)?;
    let options = Object::new();
    Reflect::set(&options, &"serverCertificateHashes".into(), &js_sys::Array::of1(&hash)).map_err(error)?;
    let transport = Transport::new(url, &options).map_err(error)?;
    JsFuture::from(transport.ready()).await.map_err(error)?;

    let control: Duplex = JsFuture::from(transport.create_bidirectional_stream()).await.map_err(error)?.unchecked_into();
    let feedback: WritableStream = JsFuture::from(transport.create_unidirectional_stream()).await.map_err(error)?.unchecked_into();
    let datagrams = transport.datagrams();
    let (control_out, control_in) = (writer(&control.writable())?, reader(&control.readable()));
    let (datagrams_out, datagrams_in) = (writer(&datagrams.writable())?, reader(&datagrams.readable()));
    let feedback = writer(&feedback)?;

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<vp::ViewerMessage>();
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (frames_tx, frames_rx) = mpsc::unbounded_channel();
    let (dgram_tx, dgram_rx) = mpsc::unbounded_channel();

    // What the path loses: this end's, as the browser's counters last said
    // (where it says), and the host's, as it says (`PathLoss`, draft 43).
    let lost = std::rc::Rc::new(std::cell::Cell::new(0));
    let host_lost = std::rc::Rc::new(std::cell::Cell::new(0));
    spawn_local(watch_stats(transport.clone().unchecked_into(), lost.clone()));
    // Writes: the microphone as datagrams only, input as datagrams too (sent
    // again at +8 and +24 ms while the path loses packets either way, as
    // natively) and on the stream; after a drag's message, the next input on
    // the stream only (`vp::InputCopies`).
    let path_lost = (lost.clone(), host_lost.clone());
    let repeats = datagrams_out.clone();
    spawn_local(async move {
        let mut out = Vec::new();
        let mut copies = vp::InputCopies::default();
        let mut policy = pw_transport::RepeatPolicy::default();
        // Input sent with copies (for the console and tests).
        let mut repeated = 0u32;
        while let Some(msg) = out_rx.recv().await {
            if let vp::ViewerMessage::Microphone(packet) = msg {
                send_datagram(&datagrams_out, &vp::ViewerDatagram::Microphone(packet).encode());
                continue;
            }
            if copies.copy(&msg)
                && let vp::ViewerMessage::Input(input) = &msg
            {
                let bytes = vp::ViewerDatagram::Input(input.clone()).encode();
                send_datagram(&datagrams_out, &bytes);
                if policy.repeat(crate::now_us(), path_lost.0.get() + path_lost.1.get()) {
                    repeated += 1;
                    let _ = Reflect::set(&js_sys::global(), &"waymoreInputRepeated".into(), &repeated.into());
                    let (repeats, bytes) = (repeats.clone(), bytes.clone());
                    spawn_local(async move {
                        let mut last = 0;
                        for at in DUPLICATE_DELAYS_MS {
                            crate::sleep_ms(at - last).await;
                            last = at;
                            send_datagram(&repeats, &bytes);
                        }
                    });
                }
            }
            out.clear();
            msg.encode_delimited_into(&mut out);
            if !write(&control_out, &out).await {
                break;
            }
        }
        let _ = control_out.close();
    });
    spawn_local(frames(coder, frames_rx, in_tx.clone(), feedback));
    spawn_local(read_stream(control_in, in_tx.clone(), frames_tx.clone(), host_lost.clone()));
    let symbols = frames_tx.clone();
    spawn_local(async move {
        while let Some(chunk) = next_chunk(&datagrams_in).await {
            let bytes = Uint8Array::new(&chunk).to_vec();
            let len = bytes.len();
            match vp::HostDatagram::decode(bytes::Bytes::from(bytes)) {
                Ok(vp::HostDatagram::Symbol(s)) => {
                    let _ = symbols.send(FramesIn::Symbol(s, len, crate::now_us()));
                }
                Ok(d) => {
                    if dgram_tx.send(d).is_err() {
                        return;
                    }
                }
                Err(e) => tracing::debug!(error = %e, "host sent a bad datagram"),
            }
        }
    });
    // Each window's frames arrive on a stream the host opens.
    let incoming = reader(&transport.incoming_unidirectional_streams());
    spawn_local(async move {
        while let Some(stream) = next_chunk(&incoming).await {
            spawn_local(read_stream(reader(&stream.unchecked_into()), in_tx.clone(), frames_tx.clone(), host_lost.clone()));
        }
    });
    Ok(Host { outgoing: out_tx, incoming: in_rx, datagrams: dgram_rx, closer: Closer(transport) })
}

/// How often the connection's counters are read.
const STATS_EVERY_MS: u32 = 250;

/// Reads the connection's counters every [`STATS_EVERY_MS`] into `lost`
/// (its lost packets) while anyone else holds it, and leaves them as
/// `globalThis.waymoreTransportStats` (for the console). Ends at once in a
/// browser without them (Chromium, but for its experimental features), the
/// host's count then the only one.
async fn watch_stats(transport: Transport, lost: std::rc::Rc<std::cell::Cell<u64>>) {
    while std::rc::Rc::strong_count(&lost) > 1 {
        let Ok(promise) = transport.get_stats() else { return };
        let Ok(stats) = JsFuture::from(promise).await else { return };
        let _ = Reflect::set(&js_sys::global(), &"waymoreTransportStats".into(), &stats);
        // The connection's lost packets, as natively; else (Chromium) its
        // lost datagrams, which input's copies are.
        let number = |object: &JsValue, name: &str| Reflect::get(object, &name.into()).ok().and_then(|n| n.as_f64());
        let datagrams = Reflect::get(&stats, &"datagrams".into()).unwrap_or(JsValue::UNDEFINED);
        let Some(count) = number(&stats, "packetsLost").or_else(|| number(&datagrams, "lostOutgoing")) else { return };
        lost.set(count as u64);
        crate::sleep_ms(STATS_EVERY_MS).await;
    }
}

/// As `pw_quic::DUPLICATE_DELAYS_MS`.
const DUPLICATE_DELAYS_MS: [u32; 2] = [8, 24];

/// What the frames task takes.
enum FramesIn {
    /// A symbol, its datagram's length, and when it arrived (µs).
    Symbol(vp::FrameSymbol, usize, u64),
    /// A frame, and if it came on a stream, its size and the spread of its
    /// arrival (µs from its first bytes to its last).
    Frame(vp::Frame, Option<(usize, u64)>),
    WindowAdded(vp::WindowId),
    WindowRemoved(vp::WindowId),
}

/// Rebuilds frames sent as datagrams, puts every window's frames in order
/// however they came, and tells the host how they arrived (as natively).
async fn frames<E: pw_transport::ErasureCoder>(
    coder: E,
    mut rx: mpsc::UnboundedReceiver<FramesIn>,
    tx: mpsc::UnboundedSender<vp::HostMessage>,
    feedback: WritableStreamDefaultWriter,
) {
    let mut receiver = FrameReceiver::<E, vp::Frame>::new(coder);
    let (mut fb, mut ready, mut out) = (Vec::new(), Vec::new(), Vec::new());
    // Window ids increase and aren't reused: one at or below the highest
    // announced that isn't live was removed, and its late frames are dropped.
    let (mut live, mut max_announced) = (std::collections::BTreeSet::new(), 0);
    let removed = |live: &std::collections::BTreeSet<vp::WindowId>, max: vp::WindowId, w: vp::WindowId| w <= max && !live.contains(&w);
    loop {
        let ticking = receiver.wants_tick();
        let msg = tokio::select! {
            biased;
            msg = rx.recv() => match msg {
                None => break,
                Some(msg) => Some(msg),
            },
            () = crate::sleep_ms((TICK_US / 1000) as u32), if ticking => None,
        };
        match msg {
            None => receiver.tick(crate::now_us(), &mut fb),
            Some(FramesIn::Symbol(s, _, _)) if removed(&live, max_announced, s.window) => {}
            Some(FramesIn::Symbol(s, len, at)) => match receiver.on_symbol(&s, len, at, &mut fb) {
                Ok(Some(object)) => match vp::HostMessage::decode(object) {
                    Ok(vp::HostMessage::Frame(f)) if (f.window, f.seq) == (s.window, s.seq) => {
                        receiver.on_frame(f.window, f.seq, f, &mut ready, &mut fb)
                    }
                    _ => tracing::warn!(window = s.window, seq = s.seq, "a rebuilt frame didn't decode"),
                },
                Ok(None) => {}
                Err(e) => tracing::debug!(error = %e, "frame symbol"),
            },
            Some(FramesIn::Frame(f, _)) if removed(&live, max_announced, f.window) => {}
            Some(FramesIn::Frame(f, spread)) => {
                if let Some((bytes, span_us)) = spread {
                    receiver.stream_train(f.window, f.seq, bytes, span_us, &mut fb);
                }
                receiver.on_frame(f.window, f.seq, f, &mut ready, &mut fb)
            }
            Some(FramesIn::WindowAdded(w)) => {
                live.insert(w);
                max_announced = max_announced.max(w);
            }
            Some(FramesIn::WindowRemoved(w)) => {
                live.remove(&w);
                max_announced = max_announced.max(w);
                receiver.window_removed(w);
            }
        }
        for f in ready.drain(..) {
            if tx.send(vp::HostMessage::Frame(f)).is_err() {
                return;
            }
        }
        for f in fb.drain(..) {
            out.clear();
            f.encode_delimited_into(&mut out);
            if !write(&feedback, &out).await {
                return;
            }
        }
    }
}

/// Reads a stream: frames go to the frames task, the host's lost packets
/// to `host_lost`, other messages straight on.
async fn read_stream(
    reader: ReadableStreamDefaultReader,
    tx: mpsc::UnboundedSender<vp::HostMessage>,
    frames: mpsc::UnboundedSender<FramesIn>,
    host_lost: std::rc::Rc<std::cell::Cell<u64>>,
) {
    let mut deframer = Deframer::for_message::<vp::HostMessage>();
    // When the message being read started arriving (µs).
    let mut started: Option<u64> = None;
    while let Some(chunk) = next_chunk(&reader).await {
        let chunk = Uint8Array::new(&chunk);
        let was_empty = deframer.pending() == 0;
        let buf = deframer.buffer(chunk.length() as usize);
        let at = buf.len();
        buf.resize(at + chunk.length() as usize, 0);
        chunk.copy_to(&mut buf[at..]);
        if was_empty {
            started = Some(crate::now_us());
        }
        loop {
            match deframer.next_message() {
                Ok(Some(bytes)) => match vp::HostMessage::decode(bytes.clone()) {
                    Ok(vp::HostMessage::Frame(f)) => {
                        let spread = started.map(|t| (bytes.len(), crate::now_us().saturating_sub(t)));
                        started = (deframer.pending() > 0).then(crate::now_us);
                        let _ = frames.send(FramesIn::Frame(f, spread));
                    }
                    Ok(vp::HostMessage::PathLoss { lost_packets }) => host_lost.set(host_lost.get().max(lost_packets)),
                    Ok(msg) => {
                        match &msg {
                            vp::HostMessage::WindowAdded(a) => {
                                let _ = frames.send(FramesIn::WindowAdded(a.window));
                            }
                            vp::HostMessage::WindowRemoved { window } => {
                                let _ = frames.send(FramesIn::WindowRemoved(*window));
                            }
                            _ => {}
                        }
                        if tx.send(msg).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "host sent a bad message");
                        return;
                    }
                },
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(error = %e, "host sent a bad message");
                    return;
                }
            }
        }
    }
}

/// The text at `url` (the page's own origin), never from the browser's cache.
pub async fn fetch_text(url: &str) -> Result<String, String> {
    use wasm_bindgen::JsCast;
    let window = web_sys::window().ok_or("no window")?;
    let init = web_sys::RequestInit::new();
    init.set_cache(web_sys::RequestCache::NoStore);
    let response =
        wasm_bindgen_futures::JsFuture::from(window.fetch_with_str_and_init(url, &init)).await.map_err(|e| format!("{url}: {e:?}"))?;
    let response: web_sys::Response = response.unchecked_into();
    if !response.ok() {
        return Err(format!("{url}: {}", response.status()));
    }
    let text = response.text().map_err(|e| format!("{url}: {e:?}"))?;
    let text = wasm_bindgen_futures::JsFuture::from(text).await.map_err(|e| format!("{url}: {e:?}"))?;
    text.as_string().ok_or_else(|| format!("{url}: not text"))
}

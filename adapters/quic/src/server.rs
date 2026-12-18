//! The host's end: accepts viewers and implements [`ViewerPort`].

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use pw_arena::Arena;
use pw_proto::{Deframer, Message, vp};
use pw_session::{
    Event, PathNow, ViewerId,
    ports::{EventSink, ViewerPort},
};
use pw_transport::{ErasureCoder, FrameSender, Outbound, PathStats, SenderConfig};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
};

use crate::QuicError;

enum Outgoing {
    Msg(vp::HostMessage),
    Close(String),
    /// From the viewer's feedback stream.
    Feedback(vp::TransportFeedback),
    /// The viewer decoded a window's frames up to `seq`.
    Ack {
        window: vp::WindowId,
        seq: u64,
    },
}

/// A viewer's writer, and its connection for datagrams (sent at once, from
/// the caller: they never wait behind messages).
struct Peer {
    tx: mpsc::UnboundedSender<Outgoing>,
    datagrams: Arc<dyn crate::Datagrams>,
    repeater: crate::Repeater,
}

type Connections = Arc<Mutex<BTreeMap<ViewerId, Peer>>>;

/// What the last session from an address measured, so the next starts from
/// it: quinn otherwise paces a 0-RTT connection's first frames as if the RTT
/// were 333 ms, and BBR's fixed initial window can't hold a keyframe and the
/// frames behind it (spike finding 16). The loss seeds the repair count.
/// Keyed by address until Stage 2's device identity; careful resume would
/// also confirm the RTT before trusting it.
#[derive(Clone, Copy, Debug)]
struct PathMemory {
    rtt: std::time::Duration,
    cwnd: u64,
    loss: f64,
}

type Paths = Arc<Mutex<BTreeMap<std::net::IpAddr, PathMemory>>>;

/// Resumed windows: half what the last session ended with (careful resume's
/// rule), within these bounds (the lower is quinn's BBR default).
const MIN_RESUMED_WINDOW: u64 = 200 * 1200;
const MAX_RESUMED_WINDOW: u64 = 4 << 20;
/// A remembered RTT below this isn't trusted as the initial RTT (a viewer
/// that moved from a LAN to a slower network).
const MIN_RESUMED_RTT: std::time::Duration = std::time::Duration::from_millis(20);

/// Sends to connected viewers.
pub struct VpServer {
    connections: Connections,
    /// Datagrams are encoded into memory carved from here.
    arena: Arena,
}

impl Clone for VpServer {
    fn clone(&self) -> Self {
        Self { connections: self.connections.clone(), arena: Arena::new(crate::SMALL_CHUNK, crate::SMALL_BYTES) }
    }
}

impl ViewerPort for VpServer {
    fn send(&mut self, viewer: ViewerId, msg: vp::HostMessage) {
        if let Some(peer) = self.connections.lock().unwrap().get(&viewer) {
            let _ = peer.tx.send(Outgoing::Msg(msg));
        }
    }

    fn send_datagram(&mut self, viewer: ViewerId, datagram: vp::HostDatagram) {
        if let Some(peer) = self.connections.lock().unwrap().get(&viewer) {
            let bytes = datagram.encode_sized(|len, encode| self.arena.write(len, |b| encode(b)));
            // Focus moves are repeated like input, while the path loses
            // packets (the stream carries them too).
            if datagram.repeated() {
                peer.repeater.send(bytes);
            // Fails only if the peer can't take datagrams or the path is too
            // small for this one: then it's lost, as datagrams may be.
            } else if let Err(e) = peer.datagrams.send(bytes) {
                tracing::debug!(viewer = viewer.0, error = %e, "datagram not sent");
            }
        }
    }

    fn close(&mut self, viewer: ViewerId, reason: &str) {
        if let Some(peer) = self.connections.lock().unwrap().get(&viewer) {
            let _ = peer.tx.send(Outgoing::Close(reason.to_string()));
        }
    }
}

/// A listening VP server.
pub struct Listening<F> {
    pub server: VpServer,
    pub local_addr: SocketAddr,
    /// The certificate for browsers (for the page's server: the hash they pin).
    pub web: Arc<crate::web::Web>,
    /// The accept loop, to spawn.
    pub accept: F,
}

/// How the server sends frames.
#[derive(Clone, Copy)]
pub struct ServerOptions<E> {
    /// Makes each connection's erasure coder.
    pub new_coder: fn() -> E,
    pub sender: SenderConfig,
}

/// Listens on `addr` with a fresh self-signed certificate (for this run
/// only), written (DER) to `cert_path` for viewers to pin.
pub fn listen<S, E>(
    addr: SocketAddr,
    cert_path: &Path,
    sink: S,
    options: ServerOptions<E>,
) -> Result<Listening<impl Future<Output = ()> + use<S, E>>, QuicError>
where
    S: EventSink + Clone + 'static,
    E: ErasureCoder + Send + 'static,
{
    listen_with(addr, &crate::trust::HostKey::ephemeral()?, cert_path, sink, options)
}

/// The host's side of the handshake, as `host`: TLS 1.3 with early data (as
/// quinn's own default), asking every client for its device certificate
/// (optional: the session refuses the unknown). Public for in-process
/// handshakes (the fuzzer's).
pub fn config(host: &crate::trust::HostKey) -> Result<quinn::ServerConfig, QuicError> {
    config_with(crate::web::Web::new(host, None)?)
}

/// As [`config`], the certificates (the host's, and browsers') from `web`:
/// native viewers' ALPN or HTTP/3's for WebTransport.
fn config_with(web: Arc<crate::web::Web>) -> Result<quinn::ServerConfig, QuicError> {
    let provider = Arc::new(quinn::rustls::crypto::ring::default_provider());
    let mut tls = quinn::rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&quinn::rustls::version::TLS13])?
        .with_client_cert_verifier(crate::device::AnyDevice::new(&provider))
        .with_cert_resolver(web);
    tls.alpn_protocols = vec![crate::ALPN_VP.to_vec(), crate::ALPN_H3.to_vec()];
    tls.max_early_data_size = u32::MAX;
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).map_err(|e| QuicError::Certificate(e.to_string()))?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(crate::transport());
    Ok(config)
}

/// Listens on `addr` as `host` (its kept key), its certificate written
/// (DER) to `cert_path` for this machine's viewers to pin, and the hash of
/// the certificate browsers pin beside it (`web-cert-hash`, hex). Browsers
/// connect to the same address with WebTransport.
pub fn listen_with<S, E>(
    addr: SocketAddr,
    host: &crate::trust::HostKey,
    cert_path: &Path,
    sink: S,
    options: ServerOptions<E>,
) -> Result<Listening<impl Future<Output = ()> + use<S, E>>, QuicError>
where
    S: EventSink + Clone + 'static,
    E: ErasureCoder + Send + 'static,
{
    let cert = host.cert.clone();
    if let Some(dir) = cert_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(cert_path, &cert)?;
    let web = crate::web::Web::new(host, Some(cert_path.with_file_name("web-cert-hash")))?;
    let config = config_with(web.clone())?;
    let for_page = web.clone();
    let endpoint = crate::endpoint(addr, Some(config.clone()))?;
    let local_addr = endpoint.local_addr()?;
    let connections = Connections::default();
    let paths = Paths::default();
    let server = VpServer { connections: connections.clone(), arena: Arena::new(crate::SMALL_CHUNK, crate::SMALL_BYTES) };
    let next_id = AtomicU64::new(1);
    let mut attempts = crate::limit::Attempts::default();
    let accept = async move {
        while let Some(incoming) = endpoint.accept().await {
            let ip = incoming.remote_address().ip();
            // Handshakes per address are limited (not this machine's).
            if !attempts.allow(ip, std::time::Instant::now()) {
                tracing::info!(%ip, "too many connection attempts from there: refused");
                incoming.refuse();
                continue;
            }
            let viewer = ViewerId(next_id.fetch_add(1, Ordering::Relaxed));
            let (sink, connections, paths) = (sink.clone(), connections.clone(), paths.clone());
            let memory = paths.lock().unwrap().get(&ip).copied();
            let connecting = match memory {
                Some(m) => {
                    let window = (m.cwnd / 2).clamp(MIN_RESUMED_WINDOW, MAX_RESUMED_WINDOW);
                    let mut transport = crate::transport_config(Some(window));
                    transport.initial_rtt(m.rtt.max(MIN_RESUMED_RTT));
                    let mut resumed = config.clone();
                    resumed.transport_config(Arc::new(transport));
                    incoming.accept_with(Arc::new(resumed))
                }
                None => incoming.accept(),
            };
            let connecting = match connecting {
                Ok(c) => c,
                Err(e) => {
                    tracing::info!(viewer = viewer.0, error = %e, "viewer refused");
                    continue;
                }
            };
            let mut sender_config = options.sender;
            if let Some(m) = memory {
                sender_config.initial_loss = m.loss;
            }
            let sender = FrameSender::new((options.new_coder)(), sender_config);
            let web = web.clone();
            tokio::spawn(async move {
                let viewer_ = Viewer { viewer, sink, connections, sender, paths, memory };
                if let Err(e) = route(connecting, web, viewer_).await {
                    tracing::info!(viewer = viewer.0, error = %e, "viewer connection ended");
                }
            });
        }
    };
    Ok(Listening { server, local_addr, web: for_page, accept })
}

fn io(e: impl std::error::Error + Send + Sync + 'static) -> QuicError {
    QuicError::Io(std::io::Error::other(e))
}

/// What serving one viewer needs, whatever its connection.
struct Viewer<S, E> {
    viewer: ViewerId,
    sink: S,
    connections: Connections,
    sender: FrameSender<E>,
    paths: Paths,
    memory: Option<PathMemory>,
}

/// Native viewers (ALPN `waymore-vp`) are served on the QUIC connection;
/// browsers (`h3`) on a WebTransport session on it, once their CONNECT
/// request proves their device key (or as unknown devices without a proof).
async fn route<S, E>(mut connecting: quinn::Connecting, web: Arc<crate::web::Web>, viewer: Viewer<S, E>) -> Result<(), QuicError>
where
    S: EventSink + Clone + 'static,
    E: ErasureCoder + Send + 'static,
{
    let alpn = connecting.handshake_data().await?.downcast::<quinn::crypto::rustls::HandshakeData>().ok().and_then(|data| data.protocol);
    if alpn.as_deref() != Some(crate::ALPN_H3) {
        return serve(connecting, viewer).await;
    }
    let request = wtransport::endpoint::IncomingSessionFuture::with_quic_connecting(connecting).await.map_err(crate::wt)?;
    let device = match web.admit(request.path(), std::time::SystemTime::now()) {
        Ok(key) => Some(key),
        Err(crate::web::Refused::Path) => {
            request.not_found().await;
            return Ok(());
        }
        Err(e) => {
            tracing::info!(viewer = viewer.viewer.0, refused = %e, "a browser's device proof");
            None
        }
    };
    let conn = request.accept().await.map_err(crate::wt)?;
    // No early data over WebTransport: the handshake is done.
    let (_completed, handshaken) = tokio::sync::watch::channel(true);
    run(conn, device, handshaken, viewer).await
}

async fn serve<S, E>(connecting: quinn::Connecting, viewer: Viewer<S, E>) -> Result<(), QuicError>
where
    S: EventSink + Clone + 'static,
    E: ErasureCoder + Send + 'static,
{
    // Serve as soon as the Hello arrives, without waiting for the handshake: a
    // viewer resuming a TLS session sends it as 0-RTT data, and its windows go
    // back as 0.5-RTT data, a round trip sooner. Only the resumed session's
    // holder can read them, and the resumed session carries the device's
    // certificate. Replayed early data must stay harmless, so only the Hello
    // is acted on before the handshake completes: anything after it (input,
    // the microphone) waits for that, a round trip at most.
    let (conn, handshake) = match connecting.into_0rtt() {
        Ok((conn, accepted)) => (conn, Some(accepted)),
        Err(connecting) => (connecting.await?, None),
    };
    // Whether the handshake has completed (true at once without 0-RTT).
    let (completed, handshaken) = tokio::sync::watch::channel(handshake.is_none());
    // The device, before anything of its reaches the session: from the
    // resumed session at once, else once the handshake has proved it.
    let mut device = crate::device::peer_key(&conn);
    if let Some(handshake) = handshake {
        if device.is_none() {
            handshake.await;
            device = crate::device::peer_key(&conn);
            let _ = completed.send(true);
        } else {
            tokio::spawn(async move {
                handshake.await;
                let _ = completed.send(true);
            });
        }
    }
    run(conn, device, handshaken, viewer).await
}

/// Serves a viewer on `conn`, as `device`, holding everything after its Hello
/// until `handshaken`.
async fn run<C, S, E>(
    conn: C,
    device: Option<[u8; 32]>,
    handshaken: tokio::sync::watch::Receiver<bool>,
    Viewer { viewer, sink, connections, sender, paths, memory }: Viewer<S, E>,
) -> Result<(), QuicError>
where
    C: crate::VpConnection,
    S: EventSink + Clone + 'static,
    E: ErasureCoder + Send + 'static,
{
    let (control, mut recv) = conn.accept_bi().await?;
    let remote = conn.quic().remote_address();
    tracing::info!(viewer = viewer.0, %remote, resumed = ?memory, web = conn.quic().handshake_data().and_then(|d| d.downcast::<quinn::crypto::rustls::HandshakeData>().ok()).and_then(|d| d.protocol).as_deref() == Some(crate::ALPN_H3), "viewer connected");
    let (tx, rx) = mpsc::unbounded_channel();
    let datagrams: Arc<dyn crate::Datagrams> = Arc::new(conn.clone());
    let repeater = crate::Repeater::new(datagrams.clone());
    connections.lock().unwrap().insert(viewer, Peer { tx: tx.clone(), datagrams, repeater });
    sink.push(Event::ViewerConnected(viewer));
    sink.push(Event::ViewerDevice { viewer, key: device });
    let writer = tokio::spawn(write_loop(conn.clone(), control, rx, sender, viewer, sink.clone()));
    let feedback = tokio::spawn(read_uni_streams(conn.clone(), tx.clone(), viewer, sink.clone(), handshaken.clone()));
    // Input datagrams go to the session only after the Hello has (they can
    // overtake it, and the session closes a viewer that speaks first).
    let greeted = Arc::new(tokio::sync::Notify::new());
    let datagrams = tokio::spawn(read_datagrams(conn.clone(), viewer, sink.clone(), greeted.clone(), handshaken.clone()));
    let mut handshaken = handshaken;
    let mut hello_seen = false;
    let mut deframer = Deframer::for_message::<vp::ViewerMessage>();
    let result = async {
        loop {
            match recv.read_buf(deframer.buffer(16 << 10)).await {
                Ok(0) => return Ok(()),
                Ok(_) => {}
                Err(e) => return Err(QuicError::Io(e)),
            }
            while let Some(bytes) = deframer.next_message().map_err(io)? {
                let msg = vp::ViewerMessage::decode(bytes).map_err(io)?;
                // After the Hello, nothing more until the handshake completes.
                if hello_seen && handshaken.wait_for(|done| *done).await.is_err() {
                    return Ok(());
                }
                if let vp::ViewerMessage::FrameAck { window, seq } = msg {
                    let _ = tx.send(Outgoing::Ack { window, seq });
                }
                let hello = matches!(msg, vp::ViewerMessage::Hello { .. });
                sink.push(Event::FromViewer(viewer, msg));
                if hello && !hello_seen {
                    hello_seen = true;
                    greeted.notify_one();
                }
            }
        }
    }
    .await;
    connections.lock().unwrap().remove(&viewer);
    feedback.abort();
    datagrams.abort();
    // The writer ends once every sender is gone, logs what it sent and
    // returns the loss it measured.
    drop(tx);
    let loss = tokio::time::timeout(std::time::Duration::from_secs(1), writer).await.ok().and_then(Result::ok).flatten();
    let stats = conn.quic().stats().path;
    let loss = loss.or(memory.map(|m| m.loss)).unwrap_or(pw_transport::INITIAL_LOSS);
    paths.lock().unwrap().insert(remote.ip(), PathMemory { rtt: stats.rtt, cwnd: stats.cwnd, loss });
    conn.close(0, b"bye");
    sink.push(Event::ViewerGone(viewer));
    result
}

/// Passes the viewer's datagrams (input, the microphone) to the session, once
/// it has the Hello and the handshake has completed (never from early data,
/// which can be replayed).
async fn read_datagrams<C: crate::VpConnection, S: EventSink + 'static>(
    conn: C,
    viewer: ViewerId,
    sink: S,
    greeted: Arc<tokio::sync::Notify>,
    mut handshaken: tokio::sync::watch::Receiver<bool>,
) {
    greeted.notified().await;
    if handshaken.wait_for(|done| *done).await.is_err() {
        return;
    }
    while let Some(bytes) = conn.read_datagram().await {
        match vp::ViewerDatagram::decode(bytes) {
            Ok(vp::ViewerDatagram::Input(input)) => sink.push(Event::FromViewer(viewer, vp::ViewerMessage::Input(input))),
            Ok(vp::ViewerDatagram::Microphone(packet)) => sink.push(Event::FromViewer(viewer, vp::ViewerMessage::Microphone(packet))),
            Err(e) => tracing::debug!(viewer = viewer.0, error = %e, "bad datagram"),
        }
    }
}

/// The viewer's unidirectional streams: the first its feedback, any after
/// bulk streams (files' bytes, draft 47: `FileData` only), read once the
/// handshake has completed (never from early data).
async fn read_uni_streams<C: crate::VpConnection, S: EventSink + Clone + 'static>(
    conn: C,
    tx: mpsc::UnboundedSender<Outgoing>,
    viewer: ViewerId,
    sink: S,
    mut handshaken: tokio::sync::watch::Receiver<bool>,
) {
    let Ok(feedback) = conn.accept_uni().await else { return };
    let feedback = tokio::spawn(read_feedback(feedback, tx));
    let mut bulk = Vec::new();
    while let Ok(stream) = conn.accept_uni().await {
        if handshaken.wait_for(|done| *done).await.is_err() {
            break;
        }
        bulk.push(tokio::spawn(read_bulk(stream, viewer, sink.clone())));
    }
    feedback.abort();
    for b in bulk {
        b.abort();
    }
}

/// A viewer's bulk stream: its `FileData`, passed to the session.
async fn read_bulk<R: tokio::io::AsyncRead + Unpin + Send + 'static, S: EventSink + Send + 'static>(
    mut recv: R,
    viewer: ViewerId,
    sink: S,
) {
    let mut deframer = Deframer::for_message::<vp::ViewerMessage>();
    loop {
        match recv.read_buf(deframer.buffer(64 << 10)).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        while let Ok(Some(bytes)) = deframer.next_message() {
            match vp::ViewerMessage::decode(bytes) {
                Ok(msg @ vp::ViewerMessage::FileData { .. }) => sink.push(Event::FromViewer(viewer, msg)),
                Ok(_) => tracing::debug!(viewer = viewer.0, "only files' bytes go on a bulk stream: dropped"),
                Err(e) => return tracing::debug!(viewer = viewer.0, error = %e, "bad bulk stream"),
            }
        }
    }
}

/// Reads the viewer's feedback stream (the first stream it opens).
async fn read_feedback<R: tokio::io::AsyncRead + Unpin>(mut recv: R, tx: mpsc::UnboundedSender<Outgoing>) {
    let mut deframer = Deframer::for_message::<vp::TransportFeedback>();
    loop {
        match recv.read_buf(deframer.buffer(4 << 10)).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        while let Ok(Some(bytes)) = deframer.next_message() {
            match vp::TransportFeedback::decode(bytes) {
                Ok(f) => {
                    let _ = tx.send(Outgoing::Feedback(f));
                }
                Err(e) => tracing::debug!(error = %e, "bad feedback"),
            }
        }
    }
}

fn path_stats<C: crate::VpConnection>(conn: &C) -> PathStats {
    let path = conn.quic().stats().path;
    PathStats {
        rtt_us: path.rtt.as_micros() as u64,
        cwnd: path.cwnd,
        sent_packets: path.sent_packets,
        lost_packets: path.lost_packets,
        max_datagram: conn.max_datagram_size(),
    }
}

/// Writes control messages, and runs the frame sender: frames go as
/// datagrams (paced, at their send times) or on their window's stream, and
/// the session hears when the transport's flow opens and closes. Returns the
/// loss it measured, if the session was long enough to measure it.
async fn write_loop<C: crate::VpConnection, E: ErasureCoder, S: EventSink>(
    conn: C,
    mut control: C::Send,
    mut rx: mpsc::UnboundedReceiver<Outgoing>,
    mut sender: FrameSender<E>,
    viewer: ViewerId,
    sink: S,
) -> Option<f64> {
    let epoch = tokio::time::Instant::now();
    let now = || epoch.elapsed().as_micros() as u64;
    let mut frames: BTreeMap<vp::WindowId, C::Send> = BTreeMap::new();
    // Files' bytes (draft 48) on a low-priority stream of their own.
    let mut bulk = crate::Bulk::new();
    // One buffer for every control message, and an arena frame objects are
    // encoded into: nothing allocated per message in steady state.
    let mut out = Vec::new();
    let mut objects = Arena::new(crate::FRAME_CHUNK, crate::FRAME_BYTES);
    let mut flow_open = true;
    let mut reported = PathNow::default();
    // The viewer told what this end loses (draft 43): browsers can't see
    // their own losses, so they copy input by these.
    let mut losses = pw_transport::LossTeller::default();
    loop {
        let path = path_stats(&conn);
        let wake = [sender.next_send_at(), sender.next_timer(&path)].into_iter().flatten().min();
        let wake_at = epoch + std::time::Duration::from_micros(wake.unwrap_or(0));
        let ok = tokio::select! {
            next = rx.recv() => match next {
                None => break,
                Some(Outgoing::Msg(vp::HostMessage::Frame(frame))) => {
                    let (window, seq) = (frame.window, frame.seq);
                                        let key = matches!(frame.update, vp::Update::Keyframe { .. } | vp::Update::Lossy { key: true, .. });
                    let kind = match &frame.update {
                        vp::Update::Keyframe { .. } => "key",
                        vp::Update::Delta(_) => "delta",
                        vp::Update::Lossy { .. } => "lossy",
                        vp::Update::Refresh { .. } => "band",
                        // Never over the network: the session shares only where the transport says it can.
                        vp::Update::Shared { .. } => "shared",
                        vp::Update::Passed { .. } => "passed",
                    };
                    let object = vp::HostMessage::Frame(frame).encode_sized(|len, encode| objects.write(len, |b| encode(b)));
                    let bytes = object.len();
                    if let Err(e) = sender.send_frame(window, seq, key, object, now(), &path) {
                        tracing::warn!(viewer = viewer.0, window, seq, error = %e, "frame not sent");
                    }
                    tracing::debug!(
                                                window, seq, kind, bytes, in_flight = sender.in_flight(), limit = sender.flow_limit(&path), rate = sender.path_rate(), late = sender.late(),
                        cwnd = path.cwnd, rtt_us = path.rtt_us, fec = sender.using_fec(), "frame sent"
                    );
                    true
                }
                Some(Outgoing::Msg(msg @ vp::HostMessage::FileData { .. })) => {
                    let mut bytes = Vec::new();
                    msg.encode_delimited_into(&mut bytes);
                    bulk.send(&conn, bytes);
                    true
                }
                Some(Outgoing::Msg(msg)) => {
                    if let vp::HostMessage::WindowRemoved { window } = &msg {
                        sender.window_removed(*window);
                        if let Some(mut stream) = frames.remove(window) {
                            let _ = stream.shutdown().await;
                        }
                    }
                    out.clear();
                    msg.encode_delimited_into(&mut out);
                    control.write_all(&out).await.is_ok()
                }
                Some(Outgoing::Feedback(f)) => {
                    sender.on_feedback(f, now());
                    true
                }
                Some(Outgoing::Ack { window, seq }) => {
                    sender.on_ack(window, seq, now());
                    tracing::trace!(window, seq, in_flight = sender.in_flight(), "ack");
                    true
                }
                Some(Outgoing::Close(reason)) => {
                    conn.close(1, reason.as_bytes());
                    break;
                }
            },
            _ = tokio::time::sleep_until(wake_at), if wake.is_some() => {
                sender.on_timer(now(), &path);
                true
            }
        };
        if !ok {
            break;
        }
        while let Some(next) = sender.poll(now()) {
            match next {
                // Fails only when the path can't take datagrams: the frame is
                // then resent on the stream after its timeout.
                Outbound::Datagram(datagram) => {
                    let _ = conn.send_datagram(datagram);
                }
                Outbound::Stream(w) => {
                    let stream = match frames.entry(w.window) {
                        std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                        std::collections::btree_map::Entry::Vacant(e) => match conn.open_uni().await {
                            Ok(s) => e.insert(s),
                            Err(_) => return None,
                        },
                    };
                    if stream.write_all(&w.bytes).await.is_err() {
                        return None;
                    }
                }
            }
        }
        // What the codec choice needs to know, when it changes.
        let report = PathNow { rate: sender.path_rate(), queued: sender.queued(), late: sender.late() };
        if report != reported {
            reported = report;
            sink.push(Event::ViewerPath { viewer, path: report });
        }
        let path = path_stats(&conn);
        if let Some(lost_packets) = losses.tell(now(), path.lost_packets) {
            out.clear();
            vp::HostMessage::PathLoss { lost_packets }.encode_delimited_into(&mut out);
            if control.write_all(&out).await.is_err() {
                break;
            }
        }
        let in_flight = sender.in_flight();
        let open = in_flight == 0 || in_flight <= sender.flow_limit(&path);
        if open != flow_open {
            flow_open = open;
            tracing::trace!(viewer = viewer.0, open, in_flight, "flow");
            sink.push(Event::ViewerFlow { viewer, open });
        }
    }
    let s = sender.stats;
    tracing::info!(
        viewer = viewer.0,
        datagram_frames = s.datagram_frames,
        stream_frames = s.stream_frames,
        repairs = s.repairs,
        nack_resends = s.nack_resends,
        timeout_resends = s.timeout_resends,
        loss = sender.loss(),
        rate = sender.delivery_rate(),
        "frames sent"
    );
    let measured = conn.quic().stats().path.sent_packets >= 300;
    measured.then(|| sender.loss())
}

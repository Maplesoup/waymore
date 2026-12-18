//! The viewer's end: connects to a host and turns the connection into a pair
//! of channels for the viewer shell.

use std::{net::SocketAddr, sync::Arc};

use pw_arena::Arena;
use pw_proto::{Deframer, Message, vp};
use pw_transport::{ErasureCoder, FrameReceiver, TICK_US};
use quinn::rustls::{RootCertStore, pki_types::CertificateDer};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
};

use crate::{QuicError, SERVER_NAME, VpConnection, trust::Trust};

/// A connected host: send viewer messages, receive host messages. The
/// receiver closes when the connection does. Frames arrive in order per
/// window, whether they came on a stream or as datagrams.
pub struct HostConnection {
    pub outgoing: mpsc::UnboundedSender<vp::ViewerMessage>,
    pub incoming: mpsc::UnboundedReceiver<vp::HostMessage>,
    /// Unreliable datagrams other than frame symbols (audio), as they arrive.
    pub datagrams: mpsc::UnboundedReceiver<vp::HostDatagram>,
    /// Sent its first messages as 0-RTT data (a resumed TLS session).
    pub early: bool,
    conn: quinn::Connection,
}

impl HostConnection {
    /// Detaches now (rather than when every task has noticed).
    pub fn close(&self) {
        self.conn.close(0u32.into(), b"detach");
    }

    /// The UDP bytes received and sent on the connection so far, QUIC's own
    /// included (what a link carries; for budgets).
    pub fn udp_bytes(&self) -> (u64, u64) {
        let stats = self.conn.stats();
        (stats.udp_rx.bytes, stats.udp_tx.bytes)
    }
}

/// Connects to one host, again and again: TLS session tickets from earlier
/// connections are kept, so a reconnect sends its Hello in its first flight
/// (0-RTT) and the host answers before the handshake ends, saving a round
/// trip (spike finding 15).
pub struct Client<E> {
    config: quinn::ClientConfig,
    new_coder: fn() -> E,
}

impl<E: ErasureCoder + Send + 'static> Client<E> {
    /// Trusts only the certificate `cert_der` (the one the host wrote at
    /// startup); `new_coder` makes each connection's erasure coder. Presents
    /// no device certificate (a host that checks devices refuses it).
    pub fn new(cert_der: &[u8], new_coder: fn() -> E) -> Result<Self, QuicError> {
        Self::with_device(cert_der, None, new_coder)
    }

    /// As [`Client::new`], presenting `device`'s certificate (draft 14).
    pub fn with_device(cert_der: &[u8], device: Option<&crate::device::DeviceCert>, new_coder: fn() -> E) -> Result<Self, QuicError> {
        Self::trusting(&Trust::Cert(cert_der.to_vec()), device, new_coder)
    }

    /// Trusts the host `trust` names (its certificate, or its fingerprint),
    /// presenting `device`'s certificate if given.
    pub fn trusting(trust: &Trust, device: Option<&crate::device::DeviceCert>, new_coder: fn() -> E) -> Result<Self, QuicError> {
        Ok(Self { config: config(trust, device)?, new_coder })
    }

    pub async fn connect(&self, addr: SocketAddr) -> Result<HostConnection, QuicError> {
        let bind: SocketAddr = if addr.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" }.parse().expect("a valid address");
        let endpoint = crate::endpoint(bind, None)?;
        let connecting = endpoint.connect_with(self.config.clone(), addr, SERVER_NAME)?;
        let (conn, early) = match connecting.into_0rtt() {
            Ok((conn, _accepted)) => (conn, true),
            Err(connecting) => (connecting.await?, false),
        };
        start(Box::new(endpoint), conn, early, (self.new_coder)()).await
    }
}

/// Connects to the host at `addr` as a browser does (VP over WebTransport,
/// docs/design/web-viewer.md): pinning the host's certificate for browsers
/// by its hash `cert_hash`, and proving `key` in the request. For tests and
/// native tools; the web viewer does the same in the page.
pub async fn connect_web<E: ErasureCoder + Send + 'static>(
    addr: SocketAddr,
    cert_hash: [u8; 32],
    key: Option<&crate::web::BrowserKey>,
    new_coder: fn() -> E,
) -> Result<HostConnection, QuicError> {
    let config = wtransport::ClientConfig::builder()
        .with_bind_default()
        .with_server_certificate_hashes([wtransport::tls::Sha256Digest::new(cert_hash)])
        .build();
    let endpoint = wtransport::Endpoint::client(config)?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    let path = key.map_or_else(|| crate::web::PATH.to_string(), |key| key.prove(&cert_hash, now).path());
    let conn = endpoint.connect(format!("https://{addr}{path}")).await.map_err(crate::wt)?;
    start(Box::new(endpoint), conn, false, new_coder()).await
}

/// The device's side of the handshake: trusting the host `trust` names,
/// presenting `device`'s certificate if given. Public for in-process
/// handshakes (the fuzzer's).
pub fn config(trust: &Trust, device: Option<&crate::device::DeviceCert>) -> Result<quinn::ClientConfig, QuicError> {
    let provider = Arc::new(quinn::rustls::crypto::ring::default_provider());
    let versions =
        quinn::rustls::ClientConfig::builder_with_provider(provider.clone()).with_protocol_versions(&[&quinn::rustls::version::TLS13])?;
    let builder = match trust {
        Trust::Cert(cert_der) => {
            let mut roots = RootCertStore::empty();
            roots.add(CertificateDer::from(cert_der.clone()))?;
            versions.with_root_certificates(roots)
        }
        Trust::Fingerprint(fingerprint) => {
            versions.dangerous().with_custom_certificate_verifier(crate::trust::Pinned::new(*fingerprint, &provider))
        }
    };
    let mut tls = match device {
        Some(device) => {
            let (chain, key) = device.chain_and_key();
            builder.with_client_auth_cert(chain, key)?
        }
        None => builder.with_no_client_auth(),
    };
    // 0-RTT reattach (quinn's default does the same).
    tls.enable_early_data = true;
    tls.alpn_protocols = vec![crate::ALPN_VP.to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(|e| QuicError::Certificate(e.to_string()))?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(crate::transport());
    Ok(config)
}

/// Connects once (see [`Client`] to reconnect with 0-RTT).
pub async fn connect<E: ErasureCoder + Send + 'static>(
    addr: SocketAddr,
    cert_der: &[u8],
    new_coder: fn() -> E,
) -> Result<HostConnection, QuicError> {
    Client::new(cert_der, new_coder)?.connect(addr).await
}

/// Connects once as `device`.
pub async fn connect_as<E: ErasureCoder + Send + 'static>(
    addr: SocketAddr,
    cert_der: &[u8],
    device: &crate::device::DeviceCert,
    new_coder: fn() -> E,
) -> Result<HostConnection, QuicError> {
    Client::with_device(cert_der, Some(device), new_coder)?.connect(addr).await
}

/// What the frames task takes.
enum FramesIn {
    /// A symbol, its datagram's length, and when it arrived.
    Symbol(vp::FrameSymbol, usize, u64),
    /// A frame, and if it came on a stream, its size and the spread of its
    /// arrival (microseconds from its first bytes to its last).
    Frame(vp::Frame, Option<(usize, u64)>),
    WindowAdded(vp::WindowId),
    WindowRemoved(vp::WindowId),
}

/// Runs a connection's tasks; `coder` rebuilds frames sent as datagrams.
async fn start<C: VpConnection, E: ErasureCoder + Send + 'static>(
    endpoint: Box<dyn std::any::Any + Send>,
    conn: C,
    early: bool,
    coder: E,
) -> Result<HostConnection, QuicError> {
    let (mut control, recv) = conn.open_bi().await?;
    let feedback = conn.open_uni().await?;
    let closer = conn.quic().clone();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<vp::ViewerMessage>();
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (frames_tx, frames_rx) = mpsc::unbounded_channel();
    let epoch = tokio::time::Instant::now();

    // Writes; holds the endpoint so it lives as long as the connection.
    let repeater = crate::Repeater::new(Arc::new(conn.clone()));
    let peer_lost = repeater.peer_lost.clone();
    let once = conn.clone();
    tokio::spawn(async move {
        let _endpoint = endpoint;
        let mut out = Vec::new();
        let mut datagrams = Arena::new(crate::SMALL_CHUNK, crate::SMALL_BYTES);
        let mut copies = vp::InputCopies::default();
        // Files' bytes (draft 47) go on a stream of their own, opened when
        // first needed, sent only when the control stream has nothing
        // waiting: input never queues behind them.
        let mut bulk: Option<C::Send> = None;
        while let Some(msg) = out_rx.recv().await {
            if let vp::ViewerMessage::FileData { .. } = msg {
                if bulk.is_none() {
                    match once.open_uni().await {
                        Ok(stream) => {
                            C::set_low_priority(&stream);
                            bulk = Some(stream);
                        }
                        Err(_) => break,
                    }
                }
                out.clear();
                msg.encode_delimited_into(&mut out);
                if let Some(stream) = &mut bulk
                    && stream.write_all(&out).await.is_err()
                {
                    break;
                }
                continue;
            }
            // The microphone goes as datagrams only: late audio is worse than lost.
            if let vp::ViewerMessage::Microphone(packet) = msg {
                let datagram = vp::ViewerDatagram::Microphone(packet);
                let _ = once.send_datagram(datagram.encode_sized(|len, encode| datagrams.write(len, |b| encode(b))));
                continue;
            }
            if copies.copy(&msg)
                && let vp::ViewerMessage::Input(input) = &msg
            {
                // Input goes as datagrams too, repeated while the path loses
                // packets (the control stream carries it as well; the host
                // applies it once), but not just after a drag's message
                // (`InputCopies`).
                let datagram = vp::ViewerDatagram::Input(input.clone());
                repeater.send(datagram.encode_sized(|len, encode| datagrams.write(len, |b| encode(b))));
            }
            out.clear();
            msg.encode_delimited_into(&mut out);
            if control.write_all(&out).await.is_err() {
                break;
            }
        }
        let _ = control.shutdown().await;
    });
    tokio::spawn(frames(coder, frames_rx, in_tx.clone(), feedback, epoch));
    tokio::spawn(read_stream(recv, in_tx.clone(), frames_tx.clone(), peer_lost.clone()));
    let (dgram_tx, dgram_rx) = mpsc::unbounded_channel();
    let datagrams = conn.clone();
    let symbols = frames_tx.clone();
    tokio::spawn(async move {
        while let Some(bytes) = datagrams.read_datagram().await {
            let len = bytes.len();
            match vp::HostDatagram::decode(bytes) {
                Ok(vp::HostDatagram::Symbol(s)) => {
                    let _ = symbols.send(FramesIn::Symbol(s, len, epoch.elapsed().as_micros() as u64));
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
    tokio::spawn(async move {
        while let Ok(stream) = conn.accept_uni().await {
            tokio::spawn(read_stream(stream, in_tx.clone(), frames_tx.clone(), peer_lost.clone()));
        }
    });
    Ok(HostConnection { outgoing: out_tx, incoming: in_rx, datagrams: dgram_rx, early, conn: closer })
}

/// Rebuilds frames sent as datagrams, puts every window's frames in order
/// however they came, and tells the host how they arrived.
async fn frames<E: ErasureCoder, W: tokio::io::AsyncWrite + Unpin>(
    coder: E,
    mut rx: mpsc::UnboundedReceiver<FramesIn>,
    tx: mpsc::UnboundedSender<vp::HostMessage>,
    mut feedback: W,
    epoch: tokio::time::Instant,
) {
    let mut receiver = FrameReceiver::<E, vp::Frame>::new(coder);
    let (mut fb, mut ready, mut out) = (Vec::new(), Vec::new(), Vec::new());
    // Window ids increase and aren't reused (vp.proto): a window at or below
    // the highest announced that isn't live was removed, and its late symbols
    // and frames are dropped. Ids above it may be early: frames can overtake
    // their window's announcement. (A set of removed ids grew for good.)
    let (mut live, mut max_announced) = (std::collections::BTreeSet::new(), 0);
    let removed = |live: &std::collections::BTreeSet<vp::WindowId>, max: vp::WindowId, w: vp::WindowId| w <= max && !live.contains(&w);
    let mut tick = tokio::time::interval(std::time::Duration::from_micros(TICK_US));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            msg = rx.recv() => match msg {
                None => break,
                Some(FramesIn::Symbol(s, _, _)) if removed(&live, max_announced, s.window) => {}
                                Some(FramesIn::Symbol(s, len, at)) => match receiver.on_symbol(&s, len, at, &mut fb) {
                    Ok(Some(object)) => match vp::HostMessage::decode(object) {
                        Ok(vp::HostMessage::Frame(f)) if (f.window, f.seq) == (s.window, s.seq) => receiver.on_frame(f.window, f.seq, f, &mut ready, &mut fb),
                        _ => tracing::warn!(window = s.window, seq = s.seq, "a rebuilt frame didn't decode"),
                    },
                    Ok(None) => {}
                    Err(e) => tracing::debug!(error = %e, "frame symbol"),
                },
                Some(FramesIn::Frame(f, _)) if removed(&live, max_announced, f.window) => {}
                Some(FramesIn::Frame(f, spread)) => {
                    tracing::debug!(window = f.window, seq = f.seq, ?spread, "frame on the stream");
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
            },
            _ = tick.tick(), if receiver.wants_tick() => receiver.tick(epoch.elapsed().as_micros() as u64, &mut fb),
        }
        for f in ready.drain(..) {
            if tx.send(vp::HostMessage::Frame(f)).is_err() {
                return;
            }
        }
        for f in fb.drain(..) {
            tracing::debug!(feedback = ?f, "feedback");
            out.clear();
            f.encode_delimited_into(&mut out);
            if feedback.write_all(&out).await.is_err() {
                return;
            }
        }
    }
    let s = receiver.stats;
    tracing::info!(
        symbols = s.symbols,
        rebuilt = s.rebuilt,
        repaired = s.repaired,
        nacks = s.nacks,
        duplicates = s.duplicates,
        "frames received"
    );
}

/// Reads a stream: frames go to the frames task, the host's lost packets
/// to `peer_lost` (the repeater's), other messages straight on.
async fn read_stream<R: tokio::io::AsyncRead + Unpin>(
    mut recv: R,
    tx: mpsc::UnboundedSender<vp::HostMessage>,
    frames: mpsc::UnboundedSender<FramesIn>,
    peer_lost: Arc<std::sync::atomic::AtomicU64>,
) {
    let mut deframer = Deframer::for_message::<vp::HostMessage>();
    // When the message being read started arriving.
    let mut started: Option<std::time::Instant> = None;
    loop {
        let was_empty = deframer.pending() == 0;
        match recv.read_buf(deframer.buffer(64 << 10)).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if was_empty {
            started = Some(std::time::Instant::now());
        }
        loop {
            match deframer.next_message() {
                Ok(Some(bytes)) => match vp::HostMessage::decode(bytes.clone()) {
                    Ok(vp::HostMessage::Frame(f)) => {
                        let spread = started.map(|t| (bytes.len(), t.elapsed().as_micros() as u64));
                        // A message that began in this same read started now.
                        started = (deframer.pending() > 0).then(std::time::Instant::now);
                        let _ = frames.send(FramesIn::Frame(f, spread));
                    }
                    Ok(vp::HostMessage::PathLoss { lost_packets }) => {
                        peer_lost.fetch_max(lost_packets, std::sync::atomic::Ordering::Relaxed);
                    }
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

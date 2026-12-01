//! The viewer's end: connects to a host and turns the connection into a pair
//! of channels for the viewer shell.

use std::{net::SocketAddr, sync::Arc};

use pw_proto::{Deframer, Message, vp};
use pw_transport::{ErasureCoder, FrameReceiver, TICK_US};
use quinn::rustls::{RootCertStore, pki_types::CertificateDer};
use tokio::{io::AsyncReadExt, sync::mpsc};

use crate::{QuicError, SERVER_NAME};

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
    /// startup); `new_coder` makes each connection's erasure coder.
    pub fn new(cert_der: &[u8], new_coder: fn() -> E) -> Result<Self, QuicError> {
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(cert_der.to_vec()))?;
        let mut config = quinn::ClientConfig::with_root_certificates(Arc::new(roots)).map_err(|e| QuicError::Certificate(e.to_string()))?;
        config.transport_config(crate::transport());
        Ok(Self { config, new_coder })
    }

    pub async fn connect(&self, addr: SocketAddr) -> Result<HostConnection, QuicError> {
        let bind: SocketAddr = if addr.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" }.parse().expect("a valid address");
        let endpoint = crate::endpoint(bind, None)?;
        let connecting = endpoint.connect_with(self.config.clone(), addr, SERVER_NAME)?;
        let (conn, early) = match connecting.into_0rtt() {
            Ok((conn, _accepted)) => (conn, true),
            Err(connecting) => (connecting.await?, false),
        };
        start(endpoint, conn, early, (self.new_coder)()).await
    }
}

/// Connects once (see [`Client`] to reconnect with 0-RTT).
pub async fn connect<E: ErasureCoder + Send + 'static>(
    addr: SocketAddr,
    cert_der: &[u8],
    new_coder: fn() -> E,
) -> Result<HostConnection, QuicError> {
    Client::new(cert_der, new_coder)?.connect(addr).await
}

/// What the frames task takes.
enum FramesIn {
    /// A symbol, its datagram's length, and when it arrived.
    Symbol(vp::FrameSymbol, usize, u64),
    /// A frame, and if it came on a stream, its size and the spread of its
    /// arrival (microseconds from its first bytes to its last).
    Frame(vp::Frame, Option<(usize, u64)>),
    WindowRemoved(vp::WindowId),
}

/// Runs a connection's tasks; `coder` rebuilds frames sent as datagrams.
async fn start<E: ErasureCoder + Send + 'static>(
    endpoint: quinn::Endpoint,
    conn: quinn::Connection,
    early: bool,
    coder: E,
) -> Result<HostConnection, QuicError> {
    let (mut control, recv) = conn.open_bi().await?;
    let feedback = conn.open_uni().await?;
    let closer = conn.clone();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<vp::ViewerMessage>();
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (frames_tx, frames_rx) = mpsc::unbounded_channel();
    let epoch = tokio::time::Instant::now();

    // Writes; holds the endpoint so it lives as long as the connection.
    let input_conn = conn.clone();
    tokio::spawn(async move {
        let _endpoint = endpoint;
        let mut out = Vec::new();
        while let Some(msg) = out_rx.recv().await {
            if let vp::ViewerMessage::Input(input) = &msg {
                send_input_datagrams(&input_conn, input);
            }
            out.clear();
            msg.encode_delimited_into(&mut out);
            if control.write_all(&out).await.is_err() {
                break;
            }
        }
        let _ = control.finish();
    });
    tokio::spawn(frames(coder, frames_rx, in_tx.clone(), feedback, epoch));
    tokio::spawn(read_stream(recv, in_tx.clone(), frames_tx.clone()));
    let (dgram_tx, dgram_rx) = mpsc::unbounded_channel();
    let datagrams = conn.clone();
    let symbols = frames_tx.clone();
    tokio::spawn(async move {
        while let Ok(bytes) = datagrams.read_datagram().await {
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
            tokio::spawn(read_stream(stream, in_tx.clone(), frames_tx.clone()));
        }
    });
    Ok(HostConnection { outgoing: out_tx, incoming: in_rx, datagrams: dgram_rx, early, conn: closer })
}

/// Rebuilds frames sent as datagrams, puts every window's frames in order
/// however they came, and tells the host how they arrived.
async fn frames<E: ErasureCoder>(
    coder: E,
    mut rx: mpsc::UnboundedReceiver<FramesIn>,
    tx: mpsc::UnboundedSender<vp::HostMessage>,
    mut feedback: quinn::SendStream,
    epoch: tokio::time::Instant,
) {
    let mut receiver = FrameReceiver::<E, vp::Frame>::new(coder);
    let (mut fb, mut ready, mut out) = (Vec::new(), Vec::new(), Vec::new());
    // Window ids aren't reused: late symbols and frames of removed windows are dropped.
    let mut removed = std::collections::BTreeSet::new();
    let mut tick = tokio::time::interval(std::time::Duration::from_micros(TICK_US));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            msg = rx.recv() => match msg {
                None => break,
                Some(FramesIn::Symbol(s, _, _)) if removed.contains(&s.window) => {}
                                Some(FramesIn::Symbol(s, len, at)) => match receiver.on_symbol(&s, len, at, &mut fb) {
                    Ok(Some(object)) => match vp::HostMessage::decode(object) {
                        Ok(vp::HostMessage::Frame(f)) if (f.window, f.seq) == (s.window, s.seq) => receiver.on_frame(f.window, f.seq, f, &mut ready, &mut fb),
                        _ => tracing::warn!(window = s.window, seq = s.seq, "a rebuilt frame didn't decode"),
                    },
                    Ok(None) => {}
                    Err(e) => tracing::debug!(error = %e, "frame symbol"),
                },
                Some(FramesIn::Frame(f, _)) if removed.contains(&f.window) => {}
                Some(FramesIn::Frame(f, spread)) => {
                    tracing::debug!(window = f.window, seq = f.seq, ?spread, "frame on the stream");
                    if let Some((bytes, span_us)) = spread {
                        receiver.stream_train(f.window, f.seq, bytes, span_us, &mut fb);
                    }
                    receiver.on_frame(f.window, f.seq, f, &mut ready, &mut fb)
                }
                Some(FramesIn::WindowRemoved(w)) => {
                    removed.insert(w);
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

/// When an input's datagram copies leave, after the first: spread so a burst
/// of loss (a few packets, tens of milliseconds) rarely takes them all; the
/// last still lands well before a stream resend would. Input is tiny, so
/// three copies cost little (~20 kbit/s while typing fast).
pub const DUPLICATE_DELAYS_MS: [u64; 2] = [8, 24];

/// Sends an input as a datagram now and at [`DUPLICATE_DELAYS_MS`] (the
/// control stream carries it too; the host applies it once).
fn send_input_datagrams(conn: &quinn::Connection, input: &vp::Input) {
    let bytes = bytes::Bytes::from(vp::ViewerDatagram::Input(input.clone()).encode());
    // Fails only if the host can't take datagrams or the path is too small:
    // the control stream still carries the input.
    let _ = conn.send_datagram(bytes.clone());
    let conn = conn.clone();
    tokio::spawn(async move {
        let mut waited = 0;
        for delay in DUPLICATE_DELAYS_MS {
            tokio::time::sleep(std::time::Duration::from_millis(delay - waited)).await;
            waited = delay;
            let _ = conn.send_datagram(bytes.clone());
        }
    });
}

/// Reads a stream: frames go to the frames task, other messages straight on.
async fn read_stream(mut recv: quinn::RecvStream, tx: mpsc::UnboundedSender<vp::HostMessage>, frames: mpsc::UnboundedSender<FramesIn>) {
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
                    Ok(msg) => {
                        if let vp::HostMessage::WindowRemoved { window } = &msg {
                            let _ = frames.send(FramesIn::WindowRemoved(*window));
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

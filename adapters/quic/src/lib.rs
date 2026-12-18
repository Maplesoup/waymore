//! VP over QUIC (quinn).
//!
//! The viewer opens one bidirectional stream and sends Hello on it; every
//! message except frames travels there. The host sends each window's frames
//! on a unidirectional stream of their own, so a big frame of one window never
//! holds up another window or the control messages.
//!
//! Security: the host has a self-signed certificate (kept across restarts by
//! `pw-host`, `trust::HostKey`; per run for `server::listen`) and writes it
//! where the viewer can pin it; each viewer device presents a certificate of
//! its own (`device`), whose key the session checks against the paired
//! devices (draft 14).
//!
//! Browsers speak the same VP over WebTransport on the same port
//! (docs/design/web-viewer.md): the host routes connections by ALPN, and
//! everything above the connection is generic over [`VpConnection`].

pub mod check;
pub mod client;
pub mod device;
pub mod fuzz;
pub mod limit;
pub mod page;
pub mod server;
pub mod trust;
pub mod web;

use std::{sync::Arc, time::Duration};

/// The name in the host's certificate, which the viewer checks.
pub const SERVER_NAME: &str = "host.post-wayland.invalid";

/// The default VP port.
pub const DEFAULT_PORT: u16 = 4433;

/// Where the host writes its certificate by default, and where a viewer on
/// the same machine looks for it: `$XDG_RUNTIME_DIR/post-wayland/host-cert.der`.
pub fn default_cert_path() -> Option<std::path::PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(|d| std::path::Path::new(&d).join("post-wayland").join("host-cert.der"))
}

/// Native viewers' ALPN. QUIC refuses a client that offers no ALPN once the
/// server lists any, and the host lists `h3` for browsers.
pub const ALPN_VP: &[u8] = b"waymore-vp";
/// HTTP/3, for WebTransport.
pub const ALPN_H3: &[u8] = b"h3";

#[derive(Debug, thiserror::Error)]
pub enum QuicError {
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("certificate: {0}")]
    Certificate(String),
    #[error("TLS: {0}")]
    Tls(#[from] quinn::rustls::Error),
    #[error("connecting: {0}")]
    Connect(#[from] quinn::ConnectError),
    #[error("connection: {0}")]
    Connection(#[from] quinn::ConnectionError),
    #[error("WebTransport: {0}")]
    WebTransport(String),
    #[error("the web viewer's page: {0}")]
    Page(String),
}

/// A connection VP runs over: QUIC itself, or a WebTransport session on a
/// QUIC connection. Streams and datagrams are the session's; path statistics
/// and the address are the QUIC connection's.
pub trait VpConnection: Clone + Send + Sync + 'static {
    type Send: tokio::io::AsyncWrite + Unpin + Send + 'static;
    type Recv: tokio::io::AsyncRead + Unpin + Send + 'static;
    fn open_uni(&self) -> impl Future<Output = Result<Self::Send, QuicError>> + Send;
    fn open_bi(&self) -> impl Future<Output = Result<(Self::Send, Self::Recv), QuicError>> + Send;
    fn accept_uni(&self) -> impl Future<Output = Result<Self::Recv, QuicError>> + Send;
    fn accept_bi(&self) -> impl Future<Output = Result<(Self::Send, Self::Recv), QuicError>> + Send;
    /// Fails if the peer takes no datagrams or this one is too big for the path.
    fn send_datagram(&self, bytes: bytes::Bytes) -> Result<(), String>;
    /// None once the connection is gone.
    fn read_datagram(&self) -> impl Future<Output = Option<bytes::Bytes>> + Send;
    /// The largest datagram [`Self::send_datagram`] takes now.
    fn max_datagram_size(&self) -> Option<usize>;
    /// The QUIC connection underneath.
    fn quic(&self) -> &quinn::Connection;
    /// Sends `stream`'s data only when the others have none waiting (a
    /// viewer's bulk stream: files' bytes, draft 47).
    fn set_low_priority(stream: &Self::Send);
    fn close(&self, code: u32, reason: &[u8]) {
        self.quic().close(code.into(), reason);
    }
}

impl VpConnection for quinn::Connection {
    type Send = quinn::SendStream;
    type Recv = quinn::RecvStream;

    async fn open_uni(&self) -> Result<Self::Send, QuicError> {
        Ok(quinn::Connection::open_uni(self).await?)
    }

    async fn open_bi(&self) -> Result<(Self::Send, Self::Recv), QuicError> {
        Ok(quinn::Connection::open_bi(self).await?)
    }

    async fn accept_uni(&self) -> Result<Self::Recv, QuicError> {
        Ok(quinn::Connection::accept_uni(self).await?)
    }

    async fn accept_bi(&self) -> Result<(Self::Send, Self::Recv), QuicError> {
        Ok(quinn::Connection::accept_bi(self).await?)
    }

    fn send_datagram(&self, bytes: bytes::Bytes) -> Result<(), String> {
        quinn::Connection::send_datagram(self, bytes).map_err(|e| e.to_string())
    }

    async fn read_datagram(&self) -> Option<bytes::Bytes> {
        quinn::Connection::read_datagram(self).await.ok()
    }

    fn max_datagram_size(&self) -> Option<usize> {
        quinn::Connection::max_datagram_size(self)
    }

    fn quic(&self) -> &quinn::Connection {
        self
    }

    fn set_low_priority(stream: &Self::Send) {
        let _ = stream.set_priority(BULK_PRIORITY);
    }
}

/// The priority of a bulk stream (others' is 0: higher goes first).
pub const BULK_PRIORITY: i32 = -1;

/// A bulk stream (files' bytes, drafts 47 and 48), opened when first
/// needed and written by a task of its own: starved by its low priority, a
/// full stream waits there, never in the writer that sends input or
/// frames. What it carries is bounded by the reads the other side has
/// out.
pub(crate) struct Bulk {
    tx: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
}

impl Bulk {
    pub(crate) fn new() -> Self {
        Self { tx: None }
    }

    /// Sends `bytes` (a whole message) on the bulk stream of `conn`.
    pub(crate) fn send<C: VpConnection>(&mut self, conn: &C, bytes: Vec<u8>) {
        let tx = self.tx.get_or_insert_with(|| {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
            let conn = conn.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let Ok(mut stream) = conn.open_uni().await else { return };
                C::set_low_priority(&stream);
                while let Some(bytes) = rx.recv().await {
                    if stream.write_all(&bytes).await.is_err() {
                        return;
                    }
                }
                let _ = stream.shutdown().await;
            });
            tx
        });
        let _ = tx.send(bytes);
    }
}

fn wt(e: impl std::fmt::Display) -> QuicError {
    QuicError::WebTransport(e.to_string())
}

impl VpConnection for wtransport::Connection {
    type Send = wtransport::SendStream;
    type Recv = wtransport::RecvStream;

    async fn open_uni(&self) -> Result<Self::Send, QuicError> {
        wtransport::Connection::open_uni(self).await.map_err(wt)?.await.map_err(wt)
    }

    async fn open_bi(&self) -> Result<(Self::Send, Self::Recv), QuicError> {
        wtransport::Connection::open_bi(self).await.map_err(wt)?.await.map_err(wt)
    }

    async fn accept_uni(&self) -> Result<Self::Recv, QuicError> {
        wtransport::Connection::accept_uni(self).await.map_err(wt)
    }

    async fn accept_bi(&self) -> Result<(Self::Send, Self::Recv), QuicError> {
        wtransport::Connection::accept_bi(self).await.map_err(wt)
    }

    fn send_datagram(&self, bytes: bytes::Bytes) -> Result<(), String> {
        wtransport::Connection::send_datagram(self, bytes).map_err(|e| e.to_string())
    }

    async fn read_datagram(&self) -> Option<bytes::Bytes> {
        wtransport::Connection::receive_datagram(self).await.ok().map(|d| d.payload())
    }

    fn max_datagram_size(&self) -> Option<usize> {
        wtransport::Connection::max_datagram_size(self)
    }

    fn quic(&self) -> &quinn::Connection {
        self.quic_connection()
    }

    fn set_low_priority(stream: &Self::Send) {
        stream.set_priority(BULK_PRIORITY);
    }
}

/// Sends datagrams on some connection (what [`Repeater`] and the server's
/// viewers keep, whatever the connection).
pub(crate) trait Datagrams: Send + Sync + 'static {
    fn send(&self, bytes: bytes::Bytes) -> Result<(), String>;
    /// The packets the connection has lost so far.
    fn lost_packets(&self) -> u64;
}

impl<C: VpConnection> Datagrams for C {
    fn send(&self, bytes: bytes::Bytes) -> Result<(), String> {
        self.send_datagram(bytes)
    }

    fn lost_packets(&self) -> u64 {
        self.quic().stats().path.lost_packets
    }
}

/// UDP socket buffers asked for: the kernel default (208 KB) overflowed in the
/// spike during a resumed connection's first burst (finding 19).
pub const SOCKET_BUFFER: usize = 4 << 20;

/// Transport settings for both ends. BBR (with the spike's patch, see the
/// workspace manifest): quinn's default NewReno shrinks towards its minimum
/// window under random loss, starving audio datagrams and frames
/// (docs/design/audio.md, spike finding 1). `initial_window` resumes a path
/// measured before.
pub(crate) fn transport_config(initial_window: Option<u64>) -> quinn::TransportConfig {
    let mut t = quinn::TransportConfig::default();
    let mut bbr = quinn::congestion::BbrConfig::default();
    if let Some(window) = initial_window {
        bbr.initial_window(window);
    }
    t.congestion_controller_factory(Arc::new(bbr));
    t.max_concurrent_uni_streams(4096u32.into())
        .keep_alive_interval(Some(Duration::from_secs(2)))
        .max_idle_timeout(Some(Duration::from_secs(10).try_into().expect("a valid idle timeout")))
        .stream_receive_window((32u32 << 20).into())
        .receive_window((128u32 << 20).into())
        .send_window(128 << 20)
        // Frames go out as datagrams too; quinn drops the oldest when this fills.
        .datagram_send_buffer_size(8 << 20)
        .datagram_receive_buffer_size(Some(8 << 20));
    t
}

fn transport() -> Arc<quinn::TransportConfig> {
    Arc::new(transport_config(None))
}

/// A UDP socket with [`SOCKET_BUFFER`]-sized buffers (or what the kernel allows).
fn udp_socket(bind: std::net::SocketAddr) -> Result<std::net::UdpSocket, QuicError> {
    use rustix::net::{AddressFamily, SocketType, sockopt};
    // Windows' sockets need Winsock started, which std does only for its
    // own sockets (a program whose first is this one would fail, 10093).
    #[cfg(windows)]
    {
        static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        STARTED.get_or_init(|| {
            let _ = rustix::net::wsa_startup();
        });
    }
    let family = if bind.is_ipv6() { AddressFamily::INET6 } else { AddressFamily::INET };
    let fd = rustix::net::socket(family, SocketType::DGRAM, None).map_err(std::io::Error::from)?;
    // Best effort: the kernel clamps to net.core.rmem_max / wmem_max.
    let _ = sockopt::set_socket_recv_buffer_size(&fd, SOCKET_BUFFER);
    let _ = sockopt::set_socket_send_buffer_size(&fd, SOCKET_BUFFER);
    let got = sockopt::socket_recv_buffer_size(&fd).unwrap_or(0);
    if got < SOCKET_BUFFER {
        tracing::warn!(got, "UDP receive buffer capped by the kernel (raise net.core.rmem_max)");
    }
    rustix::net::bind(&fd, &bind).map_err(std::io::Error::from)?;
    let socket = std::net::UdpSocket::from(fd);
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// A quinn endpoint on a [`udp_socket`].
fn endpoint(bind: std::net::SocketAddr, server: Option<quinn::ServerConfig>) -> Result<quinn::Endpoint, QuicError> {
    Ok(quinn::Endpoint::new(quinn::EndpointConfig::default(), server, udp_socket(bind)?, Arc::new(quinn::TokioRuntime))?)
}

/// When a repeated datagram's copies leave, after the first: spread so a
/// burst of loss (a few packets, tens of milliseconds) rarely takes them all;
/// the last still lands well before a stream resend would. What's repeated
/// (input, focus moves) is tiny, but each copy is a packet of its own: on a
/// lossy path three cost ~20 kbit/s while typing fast, so they go only
/// while the path has lately lost packets ([`pw_transport::RepeatPolicy`]).
pub const DUPLICATE_DELAYS_MS: [u64; 2] = [8, 24];

/// Sends datagrams now and, while the path has lately lost packets (this
/// end's, and the peer's as it says: a host's `PathLoss`), again at
/// [`DUPLICATE_DELAYS_MS`]: one task per connection keeps the copies due,
/// rather than a task per datagram. A copy fails only if the peer can't take
/// datagrams or the path is too small: the stream still carries the message.
#[derive(Clone)]
pub(crate) struct Repeater {
    conn: Arc<dyn Datagrams>,
    later: tokio::sync::mpsc::UnboundedSender<bytes::Bytes>,
    policy: Arc<std::sync::Mutex<pw_transport::RepeatPolicy>>,
    epoch: tokio::time::Instant,
    /// The packets the peer has lost sending to this end, as it last said.
    pub(crate) peer_lost: Arc<std::sync::atomic::AtomicU64>,
}

impl Repeater {
    /// Its task, spawned on the current tokio runtime, ends with the connection.
    pub(crate) fn new(conn: Arc<dyn Datagrams>) -> Self {
        let (later, mut rx) = tokio::sync::mpsc::unbounded_channel::<bytes::Bytes>();
        let sending = conn.clone();
        tokio::spawn(async move {
            // Copies due, by delay: each queue is in time order, as datagrams came.
            let mut due: [std::collections::VecDeque<(tokio::time::Instant, bytes::Bytes)>; 2] = Default::default();
            loop {
                let next = due.iter().filter_map(|q| q.front().map(|(at, _)| *at)).min();
                tokio::select! {
                    bytes = rx.recv() => match bytes {
                        Some(bytes) => {
                            let now = tokio::time::Instant::now();
                            for (queue, delay) in due.iter_mut().zip(DUPLICATE_DELAYS_MS) {
                                queue.push_back((now + Duration::from_millis(delay), bytes.clone()));
                            }
                        }
                        None => return,
                    },
                    _ = tokio::time::sleep_until(next.unwrap_or_else(tokio::time::Instant::now)), if next.is_some() => {
                        let now = tokio::time::Instant::now();
                        for queue in &mut due {
                            while let Some((_, bytes)) = queue.pop_front_if(|(at, _)| *at <= now) {
                                let _ = sending.send(bytes);
                            }
                        }
                    }
                }
            }
        });
        Self { conn, later, policy: Default::default(), epoch: tokio::time::Instant::now(), peer_lost: Default::default() }
    }

    pub(crate) fn send(&self, bytes: bytes::Bytes) {
        let now = self.epoch.elapsed().as_micros() as u64;
        let repeat = {
            let mut policy = self.policy.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let was = *policy;
            let lost = self.conn.lost_packets() + self.peer_lost.load(std::sync::atomic::Ordering::Relaxed);
            let repeat = policy.repeat(now, lost);
            if *policy != was {
                tracing::debug!(lost, "the path lost packets: datagrams repeated");
            }
            repeat
        };
        let _ = self.conn.send(bytes.clone());
        if repeat {
            let _ = self.later.send(bytes);
        }
    }
}

/// Payload arenas: datagrams the server sends besides frames (audio, focus
/// moves) and the client's input, small; frame objects, up to the frames a
/// connection has in flight.
pub(crate) const SMALL_CHUNK: usize = 16 << 10;
pub(crate) const SMALL_BYTES: usize = 256 << 10;
pub(crate) const FRAME_CHUNK: usize = 256 << 10;
pub(crate) const FRAME_BYTES: usize = 16 << 20;

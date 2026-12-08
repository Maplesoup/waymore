//! VP on a Unix socket, for viewers on the host's own machine (Stage 3's
//! local VP transport, first slice): no QUIC, TLS, erasure coding or
//! datagrams. A desktop's own viewer, a compositor integrating as a viewer
//! (migration step 2) or the reference viewer with `--local` attaches here.
//!
//! - **Who may connect:** only processes of the host's user, as the kernel
//!   says (the socket's peer credentials); others are closed at once. The
//!   socket's directory is private to the user too.
//! - **The device:** a connection's device key is derived from its user, so
//!   the session's identity sees one device per user here. It admits it as
//!   any device of the same user: by the local proof in its Hello.
//! - **Framing:** the viewer sends length-delimited `ViewerMessage`s. The
//!   host sends each message after a tag byte (0 a `HostMessage`, 1 a
//!   `HostDatagram`), length-delimited. Datagrams go in order with the rest:
//!   nothing is lost on a local socket.
//! - **Viewer numbers** have [`LOCAL_VIEWERS`] set, so a host can serve these
//!   and its QUIC viewers through one [`pw_session::ports::Joined`] port.
//!
//! Not yet: frames still go encoded as for the network (zstd), copied into
//! the socket; sharing pictures as memory and GPU buffers beside messages
//! (no encoding, no copies) is the next slice.

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use pw_proto::{Deframer, Message, vp};
use pw_session::{Event, ViewerId, ports::EventSink};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::mpsc,
};

/// Set in the viewer numbers of local connections.
pub const LOCAL_VIEWERS: u64 = pw_session::ports::SECOND_PORT;

const TAG_MESSAGE: u8 = 0;
const TAG_DATAGRAM: u8 = 1;
const READ_SIZE: usize = 64 << 10;

/// Where the host listens by default, and where viewers on its machine look:
/// `$XDG_RUNTIME_DIR/post-wayland/viewer.sock`.
pub fn default_path() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(|d| Path::new(&d).join("post-wayland").join("viewer.sock"))
}

/// The device key of connections from user `uid`.
pub fn device_key(uid: u32) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"post-wayland local viewer of user ");
    h.update(uid.to_string().as_bytes());
    h.finalize().into()
}

enum Outgoing {
    Msg(vp::HostMessage),
    Datagram(vp::HostDatagram),
    Close,
}

type Connections = Arc<Mutex<HashMap<ViewerId, mpsc::UnboundedSender<Outgoing>>>>;

/// The local VP server: the session's port to its local viewers.
#[derive(Clone, Default)]
pub struct LocalServer {
    /// Bound: one per connection; the session closes connections past its
    /// viewer limit as they're reported.
    connections: Connections,
}

impl pw_session::ports::ViewerPort for LocalServer {
    fn send(&mut self, viewer: ViewerId, msg: vp::HostMessage) {
        if let Some(tx) = self.connections.lock().unwrap().get(&viewer) {
            let _ = tx.send(Outgoing::Msg(msg));
        }
    }

    fn send_datagram(&mut self, viewer: ViewerId, datagram: vp::HostDatagram) {
        if let Some(tx) = self.connections.lock().unwrap().get(&viewer) {
            let _ = tx.send(Outgoing::Datagram(datagram));
        }
    }

    fn close(&mut self, viewer: ViewerId, reason: &str) {
        tracing::info!(viewer = viewer.0, reason, "closing a local viewer");
        if let Some(tx) = self.connections.lock().unwrap().get(&viewer) {
            let _ = tx.send(Outgoing::Close);
        }
    }
}

/// Listens at `path` (replacing a stale socket there; its directory made
/// private to the user). Returns the port and the accept loop to spawn.
pub fn listen<S: EventSink + Clone + 'static>(path: &Path, sink: S) -> io::Result<(LocalServer, impl Future<Output = ()> + use<S>)> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    let server = LocalServer::default();
    let connections = server.connections.clone();
    let me = rustix::process::getuid().as_raw();
    let next = AtomicU64::new(1);
    let accept = async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    // The kernel's word for who connected.
                    let uid = stream.peer_cred().map(|c| c.uid()).ok();
                    if uid != Some(me) {
                        tracing::warn!(?uid, "a local viewer of another user: refused");
                        continue;
                    }
                    let viewer = ViewerId(LOCAL_VIEWERS | next.fetch_add(1, Ordering::Relaxed));
                    tokio::spawn(serve(stream, viewer, me, sink.clone(), connections.clone()));
                }
                Err(e) => tracing::warn!(error = %e, "accepting a local viewer"),
            }
        }
    };
    Ok((server, accept))
}

async fn serve<S: EventSink>(stream: UnixStream, viewer: ViewerId, uid: u32, sink: S, connections: Connections) {
    let (mut read, mut write) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel();
    connections.lock().unwrap().insert(viewer, tx);
    sink.push(Event::ViewerConnected(viewer));
    sink.push(Event::ViewerDevice { viewer, key: Some(device_key(uid)) });
    let writer = tokio::spawn(async move {
        // One buffer for every message: nothing allocated per message.
        let mut out = Vec::new();
        while let Some(item) = rx.recv().await {
            out.clear();
            match item {
                Outgoing::Msg(m) => {
                    out.push(TAG_MESSAGE);
                    m.encode_delimited_into(&mut out);
                }
                Outgoing::Datagram(d) => {
                    out.push(TAG_DATAGRAM);
                    d.encode_delimited_into(&mut out);
                }
                Outgoing::Close => break,
            }
            if write.write_all(&out).await.is_err() {
                break;
            }
        }
        let _ = write.shutdown().await;
    });
    let mut deframer = Deframer::for_message::<vp::ViewerMessage>();
    let mut buf = vec![0u8; READ_SIZE];
    let result = async {
        loop {
            let n = read.read(&mut buf).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Ok::<(), String>(());
            }
            deframer.push(&buf[..n]);
            while let Some(bytes) = deframer.next_message().map_err(|e| e.to_string())? {
                sink.push(Event::FromViewer(viewer, vp::ViewerMessage::decode(bytes).map_err(|e| e.to_string())?));
            }
        }
    };
    let result = tokio::select! {
        r = result => r,
        _ = writer => Ok(()),
    };
    if let Err(e) = result {
        tracing::warn!(viewer = viewer.0, error = %e, "local viewer connection ended");
    }
    connections.lock().unwrap().remove(&viewer);
    sink.push(Event::ViewerGone(viewer));
}

/// Splits the host's stream into tagged messages: a tag byte, then a
/// length-delimited message of at most `max` bytes.
struct Envelopes {
    buf: bytes::BytesMut,
    max: usize,
}

impl Envelopes {
    fn next(&mut self) -> Result<Option<(u8, bytes::Bytes)>, &'static str> {
        use bytes::Buf;
        let Some((&tag, rest)) = self.buf.split_first() else { return Ok(None) };
        let mut len: u64 = 0;
        let mut header = None;
        for (i, &b) in rest.iter().enumerate().take(10) {
            len |= u64::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                header = Some(i + 1);
                break;
            }
        }
        let Some(header) = header else {
            return if rest.len() >= 10 { Err("a length prefix") } else { Ok(None) };
        };
        let len = usize::try_from(len).ok().filter(|&l| l <= self.max).ok_or("a message too long")?;
        if rest.len() < header + len {
            return Ok(None);
        }
        self.buf.advance(1 + header);
        Ok(Some((tag, self.buf.split_to(len).freeze())))
    }
}

/// A viewer's connection to a local host: as the QUIC client's, its
/// messages, datagrams and a sender for its own.
pub struct LocalConnection {
    pub incoming: mpsc::UnboundedReceiver<vp::HostMessage>,
    pub datagrams: mpsc::UnboundedReceiver<vp::HostDatagram>,
    pub outgoing: mpsc::UnboundedSender<vp::ViewerMessage>,
}

/// Connects to the host listening at `path` (in a tokio runtime).
pub async fn connect(path: &Path) -> io::Result<LocalConnection> {
    let stream = UnixStream::connect(path).await?;
    let (mut read, mut write) = stream.into_split();
    let (in_tx, incoming) = mpsc::unbounded_channel();
    let (dg_tx, datagrams) = mpsc::unbounded_channel();
    let (outgoing, mut out_rx) = mpsc::unbounded_channel::<vp::ViewerMessage>();
    tokio::spawn(async move {
        let mut out = Vec::new();
        while let Some(msg) = out_rx.recv().await {
            out.clear();
            msg.encode_delimited_into(&mut out);
            if write.write_all(&out).await.is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        let mut envelopes = Envelopes { buf: bytes::BytesMut::new(), max: vp::HostMessage::MAX_LEN.max(vp::HostDatagram::MAX_LEN) };
        let mut buf = vec![0u8; READ_SIZE];
        while let Ok(n @ 1..) = read.read(&mut buf).await {
            envelopes.buf.extend_from_slice(&buf[..n]);
            loop {
                let (tag, bytes) = match envelopes.next() {
                    Ok(Some(e)) => e,
                    Ok(None) => break,
                    Err(e) => return tracing::warn!(error = e, "the local host sent something that isn't framed"),
                };
                // A datagram nobody reads is dropped, as on the network.
                let ok = match tag {
                    TAG_MESSAGE => vp::HostMessage::decode(bytes).map(|m| in_tx.send(m).is_ok()),
                    TAG_DATAGRAM => vp::HostDatagram::decode(bytes).map(|d| {
                        let _ = dg_tx.send(d);
                        true
                    }),
                    _ => return tracing::warn!(tag, "the local host sent an unknown envelope"),
                };
                match ok {
                    Ok(true) => {}
                    Ok(false) => return,
                    Err(e) => return tracing::warn!(error = %e, "the local host sent a message that doesn't decode"),
                }
            }
        }
    });
    Ok(LocalConnection { incoming, datagrams, outgoing })
}

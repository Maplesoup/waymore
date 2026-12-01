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

use pw_proto::{Deframer, Message, vp};
use pw_session::{
    Event, ViewerId,
    ports::{EventSink, ViewerPort},
};
use quinn::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tokio::{io::AsyncReadExt, sync::mpsc};

use crate::{QuicError, SERVER_NAME};

enum Outgoing {
    Msg(vp::HostMessage),
    Close(String),
}

type Connections = Arc<Mutex<BTreeMap<ViewerId, mpsc::UnboundedSender<Outgoing>>>>;

/// Sends to connected viewers.
#[derive(Clone)]
pub struct VpServer {
    connections: Connections,
}

impl ViewerPort for VpServer {
    fn send(&mut self, viewer: ViewerId, msg: vp::HostMessage) {
        if let Some(tx) = self.connections.lock().unwrap().get(&viewer) {
            let _ = tx.send(Outgoing::Msg(msg));
        }
    }

    fn close(&mut self, viewer: ViewerId, reason: &str) {
        if let Some(tx) = self.connections.lock().unwrap().get(&viewer) {
            let _ = tx.send(Outgoing::Close(reason.to_string()));
        }
    }
}

/// A listening VP server.
pub struct Listening<F> {
    pub server: VpServer,
    pub local_addr: SocketAddr,
    /// The accept loop, to spawn.
    pub accept: F,
}

/// Listens on `addr` with a fresh self-signed certificate, written (DER) to
/// `cert_path` for viewers to pin.
pub fn listen<S: EventSink + Clone + 'static>(
    addr: SocketAddr,
    cert_path: &Path,
    sink: S,
) -> Result<Listening<impl Future<Output = ()> + use<S>>, QuicError> {
    let certified = rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_string()]).map_err(|e| QuicError::Certificate(e.to_string()))?;
    let cert = CertificateDer::from(certified.cert.der().to_vec());
    let key = PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
    if let Some(dir) = cert_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(cert_path, &cert)?;
    let mut config = quinn::ServerConfig::with_single_cert(vec![cert], key.into())?;
    config.transport_config(crate::transport());
    let endpoint = quinn::Endpoint::server(config, addr)?;
    let local_addr = endpoint.local_addr()?;
    let connections = Connections::default();
    let server = VpServer { connections: connections.clone() };
    let next_id = AtomicU64::new(1);
    let accept = async move {
        while let Some(incoming) = endpoint.accept().await {
            let viewer = ViewerId(next_id.fetch_add(1, Ordering::Relaxed));
            let (sink, connections) = (sink.clone(), connections.clone());
            tokio::spawn(async move {
                if let Err(e) = serve(incoming, viewer, sink, connections).await {
                    tracing::info!(viewer = viewer.0, error = %e, "viewer connection ended");
                }
            });
        }
    };
    Ok(Listening { server, local_addr, accept })
}

async fn serve<S: EventSink>(incoming: quinn::Incoming, viewer: ViewerId, sink: S, connections: Connections) -> Result<(), QuicError> {
    let conn = incoming.await?;
    let (control, mut recv) = conn.accept_bi().await?;
    tracing::info!(viewer = viewer.0, remote = %conn.remote_address(), "viewer connected");
    let (tx, rx) = mpsc::unbounded_channel();
    connections.lock().unwrap().insert(viewer, tx);
    sink.push(Event::ViewerConnected(viewer));
    let writer = tokio::spawn(write_loop(conn.clone(), control, rx));
    let mut deframer = Deframer::for_message::<vp::ViewerMessage>();
    let result = async {
        loop {
            match recv.read_buf(deframer.buffer(16 << 10)).await {
                Ok(0) => return Ok(()),
                Ok(_) => {}
                Err(e) => return Err(QuicError::Io(e)),
            }
            while let Some(bytes) = deframer.next_message().map_err(|e| QuicError::Io(std::io::Error::other(e)))? {
                let msg = vp::ViewerMessage::decode(bytes).map_err(|e| QuicError::Io(std::io::Error::other(e)))?;
                sink.push(Event::FromViewer(viewer, msg));
            }
        }
    }
    .await;
    connections.lock().unwrap().remove(&viewer);
    writer.abort();
    conn.close(0u32.into(), b"bye");
    sink.push(Event::ViewerGone(viewer));
    result
}

async fn write_loop(conn: quinn::Connection, mut control: quinn::SendStream, mut rx: mpsc::UnboundedReceiver<Outgoing>) {
    let mut frames: BTreeMap<vp::WindowId, quinn::SendStream> = BTreeMap::new();
    // One buffer for every message: nothing allocated per message.
    let mut out = Vec::new();
    while let Some(next) = rx.recv().await {
        let ok = match next {
            Outgoing::Msg(vp::HostMessage::Frame(frame)) => {
                let window = frame.window;
                let stream = match frames.entry(window) {
                    std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::btree_map::Entry::Vacant(e) => match conn.open_uni().await {
                        Ok(s) => e.insert(s),
                        Err(_) => break,
                    },
                };
                out.clear();
                vp::HostMessage::Frame(frame).encode_delimited_into(&mut out);
                stream.write_all(&out).await.is_ok()
            }
            Outgoing::Msg(msg) => {
                if let vp::HostMessage::WindowRemoved { window } = &msg
                    && let Some(mut stream) = frames.remove(window)
                {
                    let _ = stream.finish();
                }
                out.clear();
                msg.encode_delimited_into(&mut out);
                control.write_all(&out).await.is_ok()
            }
            Outgoing::Close(reason) => {
                conn.close(1u32.into(), reason.as_bytes());
                break;
            }
        };
        if !ok {
            break;
        }
    }
}

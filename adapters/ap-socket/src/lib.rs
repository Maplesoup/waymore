//! The AP server on a Unix socket. Each connection gets an [`AppId`]; its
//! messages go to the session as events, and the session's messages come
//! back through [`ApServer`] (the [`AppPort`]). One task reads and one writes
//! per connection, so a slow app never holds up the session.
//!
//! The socket's path is configuration, never part of the protocol: apps find
//! it through libap (`$POST_WAYLAND_SOCKET`, else
//! `$XDG_RUNTIME_DIR/post-wayland/host.sock`).

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use pw_proto::{Deframer, Message, ap};
use pw_session::{
    AppId, Event,
    ports::{AppPort, EventSink},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::mpsc,
};

/// Where the host listens by default.
pub fn default_socket_path() -> Option<PathBuf> {
    std::env::var_os("POST_WAYLAND_SOCKET")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_RUNTIME_DIR").map(|d| Path::new(&d).join("post-wayland").join("host.sock")))
}

enum Outgoing {
    Msg(ap::HostMessage),
    Close,
}

type Connections = Arc<Mutex<BTreeMap<AppId, mpsc::UnboundedSender<Outgoing>>>>;

/// Sends to connected apps.
#[derive(Clone)]
pub struct ApServer {
    connections: Connections,
}

impl AppPort for ApServer {
    fn send(&mut self, app: AppId, msg: ap::HostMessage) {
        if let Some(tx) = self.connections.lock().unwrap().get(&app) {
            let _ = tx.send(Outgoing::Msg(msg));
        }
    }

    fn close(&mut self, app: AppId, _reason: &str) {
        if let Some(tx) = self.connections.lock().unwrap().get(&app) {
            let _ = tx.send(Outgoing::Close);
        }
    }
}

/// Listens at `path` (replacing a stale socket there; the directory is made
/// private to the user). Returns the port and the accept loop to spawn.
pub fn bind<S: EventSink + Clone + 'static>(path: &Path, sink: S) -> io::Result<(ApServer, impl Future<Output = ()> + use<S>)> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    let connections = Connections::default();
    let server = ApServer { connections: connections.clone() };
    let next_id = AtomicU64::new(1);
    let accept = async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let app = AppId(next_id.fetch_add(1, Ordering::Relaxed));
                    tokio::spawn(serve(stream, app, sink.clone(), connections.clone()));
                }
                Err(e) => tracing::warn!(error = %e, "accepting an app connection"),
            }
        }
    };
    Ok((server, accept))
}

async fn serve<S: EventSink>(stream: UnixStream, app: AppId, sink: S, connections: Connections) {
    let (mut read, mut write) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (closed_tx, mut closed) = tokio::sync::oneshot::channel::<()>();
    connections.lock().unwrap().insert(app, tx);
    sink.push(Event::AppConnected(app));
    let writer = tokio::spawn(async move {
        while let Some(out) = rx.recv().await {
            match out {
                Outgoing::Msg(msg) => {
                    if write.write_all(&msg.encode_delimited()).await.is_err() {
                        break;
                    }
                }
                Outgoing::Close => break,
            }
        }
        let _ = write.shutdown().await;
        let _ = closed_tx.send(());
    });
    let mut deframer = Deframer::for_message::<ap::AppMessage>();
    'read: loop {
        let read = tokio::select! {
            read = read.read_buf(deframer.buffer(64 << 10)) => read,
            _ = &mut closed => break,
        };
        match read {
            Ok(0) | Err(_) => break,
            Ok(_) => loop {
                match deframer.next_message() {
                    Ok(Some(bytes)) => match ap::AppMessage::decode(bytes) {
                        Ok(msg) => sink.push(Event::FromApp(app, msg)),
                        Err(e) => {
                            tracing::warn!(app = app.0, error = %e, "app sent a bad message");
                            break 'read;
                        }
                    },
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!(app = app.0, error = %e, "app sent a bad message");
                        break 'read;
                    }
                }
            },
        }
    }
    connections.lock().unwrap().remove(&app);
    writer.abort();
    sink.push(Event::AppGone(app));
}

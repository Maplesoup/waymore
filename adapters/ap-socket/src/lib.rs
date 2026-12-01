//! The AP server on a Unix socket. Each connection gets an [`AppId`]; its
//! messages go to the session as events, and the session's messages come
//! back through [`ApServer`] (the [`AppPort`]). One task reads and one writes
//! per connection, so a slow app never holds up the session.
//!
//! Shared buffers: an app's `AddBuffer` arrives with a file descriptor in
//! `SCM_RIGHTS` ancillary data. The adapter keeps it, and [`SharedBuffers`]
//! (the session's [`SharedMemory`] port) copies the pixels a commit names
//! straight into the host's band buffers: from a mapping if the app sealed
//! the buffer against shrinking, else with `pread` ([`SharedFile`]). A read
//! past the end is an error, not a crash.
//!
//! The socket's path is configuration, never part of the protocol: apps find
//! it through libap (`$POST_WAYLAND_SOCKET`, else
//! `$XDG_RUNTIME_DIR/post-wayland/host.sock`).

mod shared_file;

pub use shared_file::SharedFile;

use std::{
    collections::{BTreeMap, VecDeque},
    io::{self, IoSliceMut},
    mem::MaybeUninit,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use pw_proto::{Deframer, Message, ap};
use pw_session::{
    AppId, Event, SharedMemory,
    ports::{AppPort, EventSink},
};
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags};
use tokio::{
    io::{AsyncWriteExt, Interest},
    net::{UnixListener, UnixStream},
    sync::mpsc,
};

/// Bytes read per system call.
const READ_SIZE: usize = 64 << 10;
/// Descriptors accepted per read (each AddBuffer carries one).
const MAX_FDS_PER_READ: usize = 32;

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
type Buffers = Arc<Mutex<BTreeMap<(AppId, ap::BufferId), SharedFile>>>;

/// Sends to connected apps.
#[derive(Clone)]
pub struct ApServer {
    connections: Connections,
    buffers: Buffers,
}

impl ApServer {
    /// The session's port for reading apps' shared buffers.
    pub fn shared_memory(&self) -> SharedBuffers {
        SharedBuffers { buffers: self.buffers.clone() }
    }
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

    fn forget_buffer(&mut self, app: AppId, buffer: ap::BufferId) {
        self.buffers.lock().unwrap().remove(&(app, buffer));
    }
}

/// Reads apps' shared buffers (the session's [`SharedMemory`] port).
#[derive(Clone)]
pub struct SharedBuffers {
    buffers: Buffers,
}

impl SharedMemory for SharedBuffers {
    fn read(&mut self, app: AppId, buffer: ap::BufferId, offset: u64, dst: &mut [u8]) -> Result<(), String> {
        let mut buffers = self.buffers.lock().unwrap();
        let file = buffers.get_mut(&(app, buffer)).ok_or_else(|| format!("no buffer {buffer}"))?;
        file.read_at(offset, dst).map_err(|e| format!("buffer {buffer} at {offset}: {e}"))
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
    let server = ApServer { connections: Connections::default(), buffers: Buffers::default() };
    let next_id = AtomicU64::new(1);
    let shared = server.clone();
    let accept = async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let app = AppId(next_id.fetch_add(1, Ordering::Relaxed));
                    tokio::spawn(serve(stream, app, sink.clone(), shared.clone()));
                }
                Err(e) => tracing::warn!(error = %e, "accepting an app connection"),
            }
        }
    };
    Ok((server, accept))
}

async fn serve<S: EventSink>(stream: UnixStream, app: AppId, sink: S, server: ApServer) {
    let (read, mut write) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (closed_tx, mut closed) = tokio::sync::oneshot::channel::<()>();
    server.connections.lock().unwrap().insert(app, tx);
    sink.push(Event::AppConnected(app));
    let writer = tokio::spawn(async move {
        // One buffer for every message: nothing allocated per message.
        let mut out = Vec::new();
        while let Some(msg) = rx.recv().await {
            let Outgoing::Msg(msg) = msg else { break };
            out.clear();
            msg.encode_delimited_into(&mut out);
            if write.write_all(&out).await.is_err() {
                break;
            }
        }
        let _ = write.shutdown().await;
        let _ = closed_tx.send(());
    });
    let mut deframer = Deframer::for_message::<ap::AppMessage>();
    let mut buf = vec![0u8; READ_SIZE];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS_PER_READ))];
    let mut fds: VecDeque<OwnedFd> = VecDeque::new();
    let result: Result<(), String> = async {
        loop {
            let read = read.as_ref().async_io(Interest::READABLE, || {
                let mut control = RecvAncillaryBuffer::new(&mut space);
                let mut iov = [IoSliceMut::new(&mut buf)];
                let msg = rustix::net::recvmsg(read.as_ref(), &mut iov, &mut control, RecvFlags::CMSG_CLOEXEC | RecvFlags::DONTWAIT)?;
                for m in control.drain() {
                    if let RecvAncillaryMessage::ScmRights(received) = m {
                        fds.extend(received);
                    }
                }
                if msg.flags.contains(ReturnFlags::CTRUNC) {
                    return Err(io::Error::other("too many descriptors in one read"));
                }
                Ok(msg.bytes)
            });
            let n = tokio::select! {
                read = read => read.map_err(|e| e.to_string())?,
                _ = &mut closed => return Ok(()),
            };
            if n == 0 {
                return Ok(());
            }
            deframer.push(&buf[..n]);
            while let Some(bytes) = deframer.next_message().map_err(|e| e.to_string())? {
                let msg = ap::AppMessage::decode(bytes).map_err(|e| e.to_string())?;
                if let ap::AppMessage::AddBuffer { buffer } = msg {
                    let fd = fds.pop_front().ok_or("AddBuffer without a descriptor")?;
                    let file = SharedFile::new(fd);
                    tracing::debug!(app = app.0, buffer, mapped = file.is_mapped(), "buffer added");
                    let mut buffers = server.buffers.lock().unwrap();
                    if buffers.insert((app, buffer), file).is_some() {
                        return Err(format!("buffer {buffer} added twice"));
                    }
                }
                sink.push(Event::FromApp(app, msg));
            }
        }
    }
    .await;
    if let Err(e) = result {
        tracing::warn!(app = app.0, error = %e, "app connection ended");
    }
    server.connections.lock().unwrap().remove(&app);
    server.buffers.lock().unwrap().retain(|(a, _), _| *a != app);
    writer.abort();
    sink.push(Event::AppGone(app));
}

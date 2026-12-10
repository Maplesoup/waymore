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
//! - **Shared pictures** (VP draft 32): the host tells the session this
//!   transport carries memory (`Event::ViewerShares`). For a viewer that asks,
//!   each window's pictures go in up to three memfds per viewer, one per slot,
//!   made when the session sends a `SharedSlot` and passed beside that message
//!   (`SCM_RIGHTS`). The host writes changed bands into them with `pwrite`,
//!   and the viewer reads the rows a frame names with `pread`. Nothing is
//!   encoded and nothing is mapped. Slots go with their window or connection.
//!
//! - **Passed buffers** (VP draft 38): for a viewer that asks, an app's own
//!   buffer goes to it as is: the session gives the app adapter's duplicated
//!   descriptors ([`pw_session::ports::Handle`]: an `OwnedFd` for memory, a
//!   `Vec<OwnedFd>` of a GPU buffer's planes) to this one, which sends them
//!   beside the `PassedBuffer` message. The viewer reads the rows a frame
//!   names from memory with `pread`, so the host copies nothing. A GPU
//!   buffer's descriptors wait, in the order they came, for the viewer's
//!   presenter to take them ([`GpuArrivals`]) as the SDK tells it of the
//!   buffer; it imports them.

use std::{
    collections::{HashMap, VecDeque},
    io::{self, IoSlice, IoSliceMut},
    mem::MaybeUninit,
    os::fd::{AsFd, OwnedFd},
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
    io::{AsyncReadExt, AsyncWriteExt, Interest},
    net::{UnixListener, UnixStream},
    sync::mpsc,
};

/// Set in the viewer numbers of local connections.
pub const LOCAL_VIEWERS: u64 = pw_session::ports::SECOND_PORT;

const TAG_MESSAGE: u8 = 0;
const TAG_DATAGRAM: u8 = 1;
const READ_SIZE: usize = 64 << 10;
/// Descriptors one read may bring (a slot's memory or a buffer's each, a
/// GPU buffer's up to MAX_GPU_PLANES).
const MAX_FDS_PER_READ: usize = 16;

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
    /// A message with descriptors beside it (a shared slot's memory, a
    /// passed buffer's; 1 to MAX_GPU_PLANES).
    WithFds(vp::HostMessage, Vec<OwnedFd>),
    Datagram(vp::HostDatagram),
    Close,
}

type Connections = Arc<Mutex<HashMap<ViewerId, mpsc::UnboundedSender<Outgoing>>>>;
type HostSlots = Arc<Mutex<HashMap<(ViewerId, vp::WindowId, u32), OwnedFd>>>;

/// The local VP server: the session's port to its local viewers.
#[derive(Clone, Default)]
pub struct LocalServer {
    /// Bound: one per connection; the session closes connections past its
    /// viewer limit as they're reported.
    connections: Connections,
    /// Bound: SHARED_SLOTS per window a connection has (the session's window
    /// limit); removed with the window or the connection.
    slots: HostSlots,
}

/// Memory for a shared slot of `size` bytes: a memfd that can't shrink or
/// grow under either side.
fn slot_memory(size: u64) -> io::Result<OwnedFd> {
    use rustix::fs::{MemfdFlags, SealFlags};
    let fd = rustix::fs::memfd_create("pw-shared-picture", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)?;
    rustix::fs::ftruncate(&fd, size)?;
    rustix::fs::fcntl_add_seals(&fd, SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL)?;
    Ok(fd)
}

/// Writes all of `bytes` at `offset`.
fn write_at(fd: impl AsFd, mut bytes: &[u8], mut offset: u64) -> io::Result<()> {
    while !bytes.is_empty() {
        let n = rustix::io::pwrite(&fd, bytes, offset)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[n..];
        offset += n as u64;
    }
    Ok(())
}

impl pw_session::ports::ViewerPort for LocalServer {
    fn send(&mut self, viewer: ViewerId, msg: vp::HostMessage) {
        let Some(tx) = self.connections.lock().unwrap().get(&viewer).cloned() else { return };
        match msg {
            vp::HostMessage::SharedSlot { window, slot, size } => {
                let memory = slot_memory(size).and_then(|fd| Ok((fd.try_clone()?, fd)));
                match memory {
                    Ok((mine, theirs)) => {
                        self.slots.lock().unwrap().insert((viewer, window, slot), mine);
                        let _ = tx.send(Outgoing::WithFds(msg, vec![theirs]));
                    }
                    Err(e) => {
                        tracing::warn!(viewer = viewer.0, error = %e, "no memory for a shared slot: closing the viewer");
                        let _ = tx.send(Outgoing::Close);
                    }
                }
            }
            vp::HostMessage::WindowRemoved { window } => {
                self.slots.lock().unwrap().retain(|&(v, w, _), _| (v, w) != (viewer, window));
                let _ = tx.send(Outgoing::Msg(msg));
            }
            msg => {
                let _ = tx.send(Outgoing::Msg(msg));
            }
        }
    }

    fn pass_buffer(&mut self, viewer: ViewerId, msg: vp::HostMessage, handle: pw_session::ports::Handle) {
        let Some(tx) = self.connections.lock().unwrap().get(&viewer).cloned() else { return };
        // A memory buffer's descriptor, or a GPU buffer's, one a plane.
        let fds = match handle.0.downcast::<OwnedFd>() {
            Ok(fd) => vec![*fd],
            Err(other) => other.downcast::<Vec<OwnedFd>>().map(|fds| *fds).unwrap_or_default(),
        };
        let wanted = match &msg {
            vp::HostMessage::PassedBuffer { kind: vp::PassedKind::Gpu(g), .. } => g.planes.len(),
            _ => 1,
        };
        if fds.len() != wanted {
            tracing::warn!(viewer = viewer.0, got = fds.len(), wanted, "a buffer's handle that isn't its descriptors: closing the viewer");
            let _ = tx.send(Outgoing::Close);
            return;
        }
        let _ = tx.send(Outgoing::WithFds(msg, fds));
    }

    fn share_picture(&mut self, viewer: ViewerId, window: vp::WindowId, slot: u32, pixels: &pw_frame::Pixels, rows: &[vp::RowRun]) {
        use pw_frame::BAND_ROWS;
        let slots = self.slots.lock().unwrap();
        let Some(fd) = slots.get(&(viewer, window, slot)) else {
            return tracing::warn!(viewer = viewer.0, window, slot, "a picture for a slot with no memory");
        };
        let stride = pixels.stride();
        // A band at a time: its rows are contiguous in the picture and the slot.
        for r in rows {
            let mut y = r.first as usize;
            while y <= r.last as usize {
                let b = y / BAND_ROWS;
                let band = pixels.band(b);
                let top = b * BAND_ROWS;
                let end = (top + band.len() / stride).min(r.last as usize + 1);
                if let Err(e) = write_at(fd, &band[(y - top) * stride..(end - top) * stride], (y * stride) as u64) {
                    return tracing::warn!(viewer = viewer.0, error = %e, "writing a shared picture");
                }
                y = end;
            }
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
    let slots = server.slots.clone();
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
                    tokio::spawn(serve(stream, viewer, me, sink.clone(), connections.clone(), slots.clone()));
                }
                Err(e) => tracing::warn!(error = %e, "accepting a local viewer"),
            }
        }
    };
    Ok((server, accept))
}

async fn serve<S: EventSink>(stream: UnixStream, viewer: ViewerId, uid: u32, sink: S, connections: Connections, slots: HostSlots) {
    let (mut read, mut write) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel();
    connections.lock().unwrap().insert(viewer, tx);
    sink.push(Event::ViewerConnected(viewer));
    sink.push(Event::ViewerDevice { viewer, key: Some(device_key(uid)) });
    sink.push(Event::ViewerShares(viewer));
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
                Outgoing::WithFds(m, fds) => {
                    out.push(TAG_MESSAGE);
                    m.encode_delimited_into(&mut out);
                    // The descriptors ride on the message's first bytes.
                    let sent = write
                        .as_ref()
                        .async_io(Interest::WRITABLE, || {
                            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(pw_proto::ap::MAX_GPU_PLANES))];
                            let mut control = rustix::net::SendAncillaryBuffer::new(&mut space);
                            let mut borrowed = [None; pw_proto::ap::MAX_GPU_PLANES];
                            for (b, fd) in borrowed.iter_mut().zip(&fds) {
                                *b = Some(fd.as_fd());
                            }
                            let fds: Vec<_> = borrowed.into_iter().flatten().collect();
                            control.push(rustix::net::SendAncillaryMessage::ScmRights(&fds));
                            Ok(rustix::net::sendmsg(write.as_ref(), &[IoSlice::new(&out)], &mut control, rustix::net::SendFlags::DONTWAIT)?)
                        })
                        .await;
                    match sent {
                        Ok(n) => out.drain(..n),
                        Err(_) => break,
                    };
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
    slots.lock().unwrap().retain(|&(v, _, _), _| v != viewer);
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
/// messages, datagrams and a sender for its own; the memory of its shared
/// pictures and passed buffers; and the GPU buffers passed to it, for its
/// presenter.
pub struct LocalConnection {
    pub incoming: mpsc::UnboundedReceiver<vp::HostMessage>,
    pub datagrams: mpsc::UnboundedReceiver<vp::HostDatagram>,
    pub outgoing: mpsc::UnboundedSender<vp::ViewerMessage>,
    pub shared: LocalSlots,
    pub gpu: GpuArrivals,
}

/// GPU buffers passed to the viewer whose descriptors its presenter hasn't
/// taken: more and the connection ends (the presenter isn't taking them).
pub const MAX_GPU_ARRIVALS: usize = 64;

/// A GPU buffer passed to the viewer: the window's slot, and its planes'
/// descriptors.
type GpuArrival = ((vp::WindowId, u32), Vec<OwnedFd>);

/// GPU buffers' descriptors as they came, oldest first, for the viewer's
/// presenter to take as the SDK tells it of each buffer (draft 38). They
/// come before the message naming them reaches the SDK, and in its order.
#[derive(Clone, Default)]
pub struct GpuArrivals(Arc<Mutex<VecDeque<GpuArrival>>>);

impl GpuArrivals {
    /// The descriptors of the GPU buffer passed as `window`'s slot `slot`,
    /// the oldest not taken. Those before it were never taken: dropped.
    pub fn take(&self, window: vp::WindowId, slot: u32) -> Option<Vec<OwnedFd>> {
        let mut queue = self.0.lock().unwrap();
        while let Some((key, fds)) = queue.pop_front() {
            if key == (window, slot) {
                return Some(fds);
            }
            tracing::warn!(window = key.0, slot = key.1, "a passed GPU buffer the presenter didn't take");
        }
        None
    }
}

/// Slots a viewer may hold in all: a host naming more is refused.
pub const MAX_VIEWER_SLOTS: usize = 3 * 1024;

/// Passed buffers a viewer may hold in all: a host passing more is refused.
pub const MAX_VIEWER_PASSED: usize = vp::PASSED_SLOTS as usize * 1024;

type Handles = Arc<Mutex<HashMap<(vp::WindowId, u32), OwnedFd>>>;

/// The host's shared slots and passed memory buffers as they came (the
/// viewer's `SharedSlots` port), and the GPU buffers its presenter imports.
#[derive(Clone, Default)]
pub struct LocalSlots {
    /// Bound: MAX_VIEWER_SLOTS; the connection ends past it.
    slots: Handles,
    /// Bound: MAX_VIEWER_PASSED; the connection ends past it.
    passed: Handles,
    /// Bound: the formats a presenter imports, each once, MAX_GPU_LAYOUTS
    /// layouts each (the composition root's, checked on the Hello's decode).
    imports: Vec<pw_proto::ap::GpuFormat>,
}

impl LocalSlots {
    /// Asks for GPU buffers in these formats and layouts, which the
    /// viewer's presenter imports, taking each from the connection's
    /// [`GpuArrivals`]. Before the viewer says hello.
    pub fn import_gpu(&mut self, formats: Vec<pw_proto::ap::GpuFormat>) {
        self.imports = formats;
    }
}

/// Fills all of `out` from `offset` bytes into the memory, or false.
fn read_at(handles: &Handles, key: (vp::WindowId, u32), mut offset: u64, mut out: &mut [u8]) -> bool {
    let handles = handles.lock().unwrap();
    let Some(fd) = handles.get(&key) else { return false };
    while !out.is_empty() {
        match rustix::io::pread(fd, &mut *out, offset) {
            Ok(n @ 1..) => {
                out = &mut out[n..];
                offset += n as u64;
            }
            _ => return false,
        }
    }
    true
}

impl pw_viewer_sdk::SharedSlots for LocalSlots {
    fn read(&mut self, window: vp::WindowId, slot: u32, offset: u64, out: &mut [u8]) -> bool {
        read_at(&self.slots, (window, slot), offset, out)
    }

    fn forget(&mut self, window: vp::WindowId) {
        self.slots.lock().unwrap().retain(|&(w, _), _| w != window);
        self.passed.lock().unwrap().retain(|&(w, _), _| w != window);
    }

    fn takes_passed(&self) -> bool {
        true
    }

    fn read_passed(&mut self, window: vp::WindowId, slot: u32, offset: u64, out: &mut [u8]) -> bool {
        read_at(&self.passed, (window, slot), offset, out)
    }

    fn imports_gpu(&self) -> Vec<pw_proto::ap::GpuFormat> {
        self.imports.clone()
    }
}

/// Connects to the host listening at `path` (in a tokio runtime).
pub async fn connect(path: &Path) -> io::Result<LocalConnection> {
    let stream = UnixStream::connect(path).await?;
    let (read, mut write) = stream.into_split();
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
    let shared = LocalSlots::default();
    let (slots, passed) = (shared.slots.clone(), shared.passed.clone());
    let gpu = GpuArrivals::default();
    let arrivals = gpu.0.clone();
    tokio::spawn(async move {
        let mut envelopes = Envelopes { buf: bytes::BytesMut::new(), max: vp::HostMessage::MAX_LEN.max(vp::HostDatagram::MAX_LEN) };
        let mut buf = vec![0u8; READ_SIZE];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS_PER_READ))];
        let mut fds: VecDeque<OwnedFd> = VecDeque::new();
        loop {
            let n = read
                .as_ref()
                .async_io(Interest::READABLE, || {
                    let mut control = rustix::net::RecvAncillaryBuffer::new(&mut space);
                    let mut iov = [IoSliceMut::new(&mut buf)];
                    let msg = rustix::net::recvmsg(
                        read.as_ref(),
                        &mut iov,
                        &mut control,
                        rustix::net::RecvFlags::CMSG_CLOEXEC | rustix::net::RecvFlags::DONTWAIT,
                    )?;
                    for m in control.drain() {
                        if let rustix::net::RecvAncillaryMessage::ScmRights(received) = m {
                            fds.extend(received);
                        }
                    }
                    if msg.flags.contains(rustix::net::ReturnFlags::CTRUNC) {
                        return Err(io::Error::other("too many descriptors in one read"));
                    }
                    Ok(msg.bytes)
                })
                .await;
            let n = match n {
                Ok(n @ 1..) => n,
                Ok(0) => break,
                Err(e) => return tracing::warn!(error = %e, "reading from the local host"),
            };
            envelopes.buf.extend_from_slice(&buf[..n]);
            loop {
                let (tag, bytes) = match envelopes.next() {
                    Ok(Some(e)) => e,
                    Ok(None) => break,
                    Err(e) => return tracing::warn!(error = e, "the local host sent something that isn't framed"),
                };
                // A datagram nobody reads is dropped, as on the network.
                let ok = match tag {
                    TAG_MESSAGE => vp::HostMessage::decode(bytes).map(|m| {
                        // A slot's memory, kept before the frames naming it are read.
                        if let vp::HostMessage::SharedSlot { window, slot, .. } = &m {
                            let mut slots = slots.lock().unwrap();
                            let Some(fd) = fds.pop_front() else {
                                tracing::warn!("a shared slot came without its memory");
                                return false;
                            };
                            if slots.len() >= MAX_VIEWER_SLOTS && !slots.contains_key(&(*window, *slot)) {
                                tracing::warn!("the local host named too many shared slots");
                                return false;
                            }
                            slots.insert((*window, *slot), fd);
                        }
                        // An app's memory buffer (draft 38), likewise.
                        if let vp::HostMessage::PassedBuffer { window, slot, kind: vp::PassedKind::Memory } = &m {
                            let mut passed = passed.lock().unwrap();
                            let Some(fd) = fds.pop_front() else {
                                tracing::warn!("a passed buffer came without its handle");
                                return false;
                            };
                            if passed.len() >= MAX_VIEWER_PASSED && !passed.contains_key(&(*window, *slot)) {
                                tracing::warn!("the local host passed too many buffers");
                                return false;
                            }
                            passed.insert((*window, *slot), fd);
                        }
                        // A GPU buffer's, one a plane, for the presenter to take.
                        if let vp::HostMessage::PassedBuffer { window, slot, kind: vp::PassedKind::Gpu(g) } = &m {
                            passed.lock().unwrap().remove(&(*window, *slot));
                            if fds.len() < g.planes.len() {
                                tracing::warn!("a passed GPU buffer came without its handles");
                                return false;
                            }
                            let mut arrivals = arrivals.lock().unwrap();
                            if arrivals.len() >= MAX_GPU_ARRIVALS {
                                tracing::warn!("the presenter isn't taking passed GPU buffers");
                                return false;
                            }
                            arrivals.push_back(((*window, *slot), fds.drain(..g.planes.len()).collect()));
                        }
                        if let vp::HostMessage::PassedBufferGone { window, slot } = &m {
                            passed.lock().unwrap().remove(&(*window, *slot));
                        }
                        in_tx.send(m).is_ok()
                    }),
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
    Ok(LocalConnection { incoming, datagrams, outgoing, shared, gpu })
}

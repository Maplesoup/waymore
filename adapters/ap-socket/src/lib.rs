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
//! GPU buffers (AP draft 11): an `AddBuffer` with a GPU buffer arrives with
//! one dmabuf descriptor per plane. With [`bind_with`], the port reads the
//! rectangles a commit names on the GPU (`gpu.rs`: EGL import, GLES
//! readback) and the host offers apps the formats it reads; with [`bind`] it
//! offers none.
//!
//! The socket's path is configuration, never part of the protocol: apps find
//! it through libap (`$POST_WAYLAND_SOCKET`, else
//! `$XDG_RUNTIME_DIR/post-wayland/host.sock`).

mod gpu;
mod program;
mod shared_file;

pub use gpu::render_node;
/// The GPU reader, also for local viewers' tests: a viewer taking passed GPU
/// buffers (VP draft 38) can read them back with it.
pub use gpu::{Gpu, Held};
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

use pw_proto::{Deframer, Message, ap, common::PixelFormat};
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
/// Descriptors accepted per read (each AddBuffer carries one per plane).
const MAX_FDS_PER_READ: usize = 32;
/// GPU regions one commit stages (more: the commit is refused).
const MAX_STAGED: usize = 256;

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

/// A buffer an app shared: memory, or GPU memory.
enum Buffer {
    Memory(SharedFile),
    Gpu(gpu::Held),
}

type Connections = Arc<Mutex<BTreeMap<AppId, mpsc::UnboundedSender<Outgoing>>>>;
type Buffers = Arc<Mutex<BTreeMap<(AppId, ap::BufferId), Buffer>>>;

/// Sends to connected apps.
#[derive(Clone)]
pub struct ApServer {
    connections: Connections,
    buffers: Buffers,
    gpu: Option<Arc<Mutex<gpu::Gpu>>>,
    system: SystemClients,
}

/// The processes the host runs itself (a permission prompt): an app that
/// connects from one of them is a system client (`Event::SystemAppConnected`),
/// whose windows are marked system and whose decisions count. A process is
/// known by its id, which can't be reused while the host, its parent, hasn't
/// reaped it: add it once spawned, remove it once reaped.
#[derive(Clone, Default)]
pub struct SystemClients(Arc<Mutex<std::collections::HashSet<u32>>>);

impl SystemClients {
    pub fn add(&self, pid: u32) {
        self.0.lock().unwrap().insert(pid);
    }

    pub fn remove(&self, pid: u32) {
        self.0.lock().unwrap().remove(&pid);
    }

    fn contains(&self, pid: u32) -> bool {
        self.0.lock().unwrap().contains(&pid)
    }
}

/// Restarts of a system client within a minute, at most; past that it's left
/// stopped (something is wrong with it).
const SYSTEM_RESTARTS: usize = 5;

/// Runs `program` as a system client of the host at `socket`, restarting it
/// if it stops (at most [`SYSTEM_RESTARTS`] a minute). It's told it's
/// registered by a line on its stdin, so it never connects before the host
/// knows it (`PW_SYSTEM_CLIENT=1` in its environment says to wait for it).
pub fn run_system_client(program: std::path::PathBuf, socket: std::path::PathBuf, clients: SystemClients) {
    std::thread::spawn(move || {
        let mut starts: std::collections::VecDeque<std::time::Instant> = std::collections::VecDeque::new();
        loop {
            starts.retain(|t| t.elapsed() < std::time::Duration::from_secs(60));
            if starts.len() >= SYSTEM_RESTARTS {
                tracing::warn!(program = %program.display(), "a system client keeps stopping: left stopped");
                return;
            }
            starts.push_back(std::time::Instant::now());
            let child = std::process::Command::new(&program)
                .env("POST_WAYLAND_SOCKET", &socket)
                .env("PW_SYSTEM_CLIENT", "1")
                .stdin(std::process::Stdio::piped())
                .spawn();
            let mut child = match child {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(program = %program.display(), error = %e, "can't run a system client");
                    return;
                }
            };
            let pid = child.id();
            clients.add(pid);
            if let Some(mut stdin) = child.stdin.take() {
                use std::io::Write;
                let _ = stdin.write_all(b"registered\n");
            }
            tracing::info!(program = %program.display(), pid, "system client running");
            let status = child.wait();
            clients.remove(pid);
            tracing::warn!(program = %program.display(), ?status, "a system client stopped");
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    });
}

impl ApServer {
    /// The processes whose connections are system clients.
    pub fn system_clients(&self) -> SystemClients {
        self.system.clone()
    }

    /// The session's port for reading apps' shared buffers.
    pub fn shared_memory(&self) -> SharedBuffers {
        SharedBuffers { buffers: self.buffers.clone(), gpu: self.gpu.clone(), staged: Vec::new(), slots: Vec::new() }
    }

    /// The GPU buffers the port reads (for the session to offer apps).
    pub fn gpu_formats(&self) -> Vec<ap::GpuFormat> {
        self.gpu.as_ref().map(|g| g.lock().unwrap().formats().to_vec()).unwrap_or_default()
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

    /// The buffer's descriptors, duplicated (draft 38): a memory buffer's
    /// as an `OwnedFd`, a GPU buffer's planes' as a `Vec<OwnedFd>`.
    fn buffer_handle(&mut self, app: AppId, buffer: ap::BufferId) -> Option<pw_session::ports::Handle> {
        let duplicated = match self.buffers.lock().unwrap().get(&(app, buffer))? {
            Buffer::Memory(file) => file.duplicate().map(|fd| pw_session::ports::Handle(Box::new(fd))),
            Buffer::Gpu(held) => held
                .fds
                .iter()
                .map(OwnedFd::try_clone)
                .collect::<io::Result<Vec<OwnedFd>>>()
                .map(|fds| pw_session::ports::Handle(Box::new(fds))),
        };
        duplicated.map_err(|e| tracing::warn!(app = app.0, buffer, error = %e, "can't duplicate a buffer's descriptors")).ok()
    }
}

/// Reads apps' shared buffers (the session's [`SharedMemory`] port).
pub struct SharedBuffers {
    buffers: Buffers,
    gpu: Option<Arc<Mutex<gpu::Gpu>>>,
    /// The commit's GPU regions read off the GPU, one after another, and
    /// where each starts (Bound: MAX_STAGED regions; kept for the next commit).
    staged: Vec<u8>,
    slots: Vec<std::ops::Range<usize>>,
}

impl SharedMemory for SharedBuffers {
    fn read(&mut self, app: AppId, buffer: ap::BufferId, offset: u64, dst: &mut [u8]) -> Result<(), String> {
        let mut buffers = self.buffers.lock().unwrap();
        match buffers.get_mut(&(app, buffer)) {
            Some(Buffer::Memory(file)) => file.read_at(offset, dst).map_err(|e| format!("buffer {buffer} at {offset}: {e}")),
            Some(Buffer::Gpu(_)) => Err(format!("buffer {buffer} is GPU memory")),
            None => Err(format!("no buffer {buffer}")),
        }
    }

    fn stage_gpu(&mut self, app: AppId, buffer: ap::BufferId, format: PixelFormat, rect: [u32; 4], slot: usize) -> Result<(), String> {
        if slot == 0 {
            self.staged.clear();
            self.slots.clear();
        }
        if slot != self.slots.len() || slot >= MAX_STAGED {
            return Err(format!("GPU region {slot} out of order or past {MAX_STAGED}"));
        }
        let gpu = self.gpu.as_ref().ok_or("this host reads no GPU buffers")?;
        let mut buffers = self.buffers.lock().unwrap();
        let Some(Buffer::Gpu(held)) = buffers.get_mut(&(app, buffer)) else { return Err(format!("no GPU buffer {buffer}")) };
        if held.desc.format != format {
            return Err(format!("GPU buffer {buffer} is {:?}, the commit {format:?}", held.desc.format));
        }
        let start = self.staged.len();
        let len = rect[2] as usize * rect[3] as usize * format.bytes_per_pixel();
        self.staged.resize(start + len, 0);
        let started = std::time::Instant::now();
        gpu.lock().unwrap().read(held, rect, &mut self.staged[start..]).map_err(|e| format!("GPU buffer {buffer}: {e}"))?;
        tracing::trace!(buffer, ?rect, took = ?started.elapsed(), "read off the GPU");
        self.slots.push(start..start + len);
        Ok(())
    }

    fn check(&mut self, app: AppId, whole: &ap::Source, format: PixelFormat, width: u32, height: u32) -> Result<(), String> {
        // A GPU buffer by its description: nothing read off the GPU until the picture's needed.
        let &ap::Source::Gpu { buffer, x, y } = whole else {
            return SharedMemory::check(&mut Unchecked(self), app, whole, format, width, height);
        };
        let buffers = self.buffers.lock().unwrap();
        let Some(Buffer::Gpu(held)) = buffers.get(&(app, buffer)) else { return Err(format!("no GPU buffer {buffer}")) };
        let d = &held.desc;
        if d.format != format {
            return Err(format!("GPU buffer {buffer} is {:?}, the commit {format:?}", d.format));
        }
        if x.checked_add(width).is_none_or(|r| r > d.width) || y.checked_add(height).is_none_or(|b| b > d.height) {
            return Err(format!("a {width}x{height} picture at ({x}, {y}) outside GPU buffer {buffer}'s {}x{}", d.width, d.height));
        }
        Ok(())
    }

    fn gpu_layout(&self, app: AppId, buffer: ap::BufferId) -> Option<(PixelFormat, u64)> {
        match self.buffers.lock().unwrap().get(&(app, buffer))? {
            Buffer::Gpu(held) => Some((held.desc.format, held.desc.layout)),
            Buffer::Memory(_) => None,
        }
    }

    fn gpu_buffer(&self, app: AppId, buffer: ap::BufferId) -> Option<ap::GpuBuffer> {
        match self.buffers.lock().unwrap().get(&(app, buffer))? {
            Buffer::Gpu(held) => Some(held.desc.clone()),
            Buffer::Memory(_) => None,
        }
    }

    fn read_staged(&mut self, slot: usize, offset: u64, dst: &mut [u8]) -> Result<(), String> {
        let range = self.slots.get(slot).ok_or_else(|| format!("nothing staged in slot {slot}"))?;
        let start = usize::try_from(offset).ok().and_then(|o| range.start.checked_add(o)).ok_or("offset overflows")?;
        let src =
            self.staged.get(start..start + dst.len()).filter(|_| start + dst.len() <= range.end).ok_or("read past a staged region")?;
        dst.copy_from_slice(src);
        Ok(())
    }
}

/// [`SharedBuffers`] with the port's default checks (for shared memory: a
/// read of the picture's last byte).
struct Unchecked<'a>(&'a mut SharedBuffers);

impl SharedMemory for Unchecked<'_> {
    fn read(&mut self, app: AppId, buffer: ap::BufferId, offset: u64, dst: &mut [u8]) -> Result<(), String> {
        self.0.read(app, buffer, offset, dst)
    }
}

/// Listens at `path` (replacing a stale socket there; the directory is made
/// private to the user), reading no GPU buffers. Returns the port and the
/// accept loop to spawn.
pub fn bind<S: EventSink + Clone + 'static>(path: &Path, sink: S) -> io::Result<(ApServer, impl Future<Output = ()> + use<S>)> {
    bind_with(path, sink, false)
}

/// As [`bind`]; with `gpu`, reading apps' GPU buffers on the render node if
/// this machine can (else none, with a warning).
pub fn bind_with<S: EventSink + Clone + 'static>(
    path: &Path,
    sink: S,
    gpu: bool,
) -> io::Result<(ApServer, impl Future<Output = ()> + use<S>)> {
    let gpu = if !gpu {
        None
    } else {
        match gpu::Gpu::new() {
            Ok(gpu) => {
                tracing::info!(formats = ?gpu.formats().iter().map(|f| (f.format, f.layouts.len())).collect::<Vec<_>>(), "reading GPU buffers");
                Some(Arc::new(Mutex::new(gpu)))
            }
            Err(e) => {
                tracing::warn!(error = %e, "can't read GPU buffers here; apps share memory");
                None
            }
        }
    };
    listen(path, sink, gpu)
}

fn listen<S: EventSink + Clone + 'static>(
    path: &Path,
    sink: S,
    gpu: Option<Arc<Mutex<gpu::Gpu>>>,
) -> io::Result<(ApServer, impl Future<Output = ()> + use<S>)> {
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
    let server = ApServer { connections: Connections::default(), buffers: Buffers::default(), gpu, system: SystemClients::default() };
    let next_id = AtomicU64::new(1);
    let shared = server.clone();
    let accept = async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let app = AppId(next_id.fetch_add(1, Ordering::Relaxed));
                    // The kernel's word for who connected, not the app's.
                    let pid = stream.peer_cred().ok().and_then(|c| c.pid()).map(|p| p as u32);
                    let system = pid.is_some_and(|p| shared.system.contains(p));
                    let program = pid.and_then(program::of);
                    tokio::spawn(serve(stream, app, system, program, sink.clone(), shared.clone()));
                }
                Err(e) => tracing::warn!(error = %e, "accepting an app connection"),
            }
        }
    };
    Ok((server, accept))
}

async fn serve<S: EventSink>(stream: UnixStream, app: AppId, system: bool, program: Option<String>, sink: S, server: ApServer) {
    let (read, mut write) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (closed_tx, mut closed) = tokio::sync::oneshot::channel::<()>();
    server.connections.lock().unwrap().insert(app, tx);
    sink.push(if system { Event::SystemAppConnected(app) } else { Event::AppConnected(app) });
    if let Some(program) = program {
        sink.push(Event::AppProgram(app, program));
    }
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
                if let ap::AppMessage::AddBuffer { buffer, gpu } = &msg {
                    let added = match gpu {
                        None => {
                            let fd = fds.pop_front().ok_or("AddBuffer without a descriptor")?;
                            let file = SharedFile::new(fd);
                            tracing::debug!(app = app.0, buffer, mapped = file.is_mapped(), "buffer added");
                            Buffer::Memory(file)
                        }
                        Some(desc) => {
                            if fds.len() < desc.planes.len() {
                                return Err(format!("GPU buffer {buffer} without a descriptor per plane"));
                            }
                            let fds: Vec<OwnedFd> = fds.drain(..desc.planes.len()).collect();
                            tracing::debug!(
                                app = app.0,
                                buffer,
                                width = desc.width,
                                height = desc.height,
                                layout = desc.layout,
                                "GPU buffer added"
                            );
                            Buffer::Gpu(gpu::Held { desc: desc.clone(), fds, imported: None })
                        }
                    };
                    let mut buffers = server.buffers.lock().unwrap();
                    if buffers.insert((app, *buffer), added).is_some() {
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

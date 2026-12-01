//! libap: how an app talks to the host.
//!
//! ```no_run
//! let mut conn = pw_libap::Connection::connect("org.example.Hello")?;
//! let window = conn.create_window("Hello", 320, 200)?;
//! let pixels = vec![0xff; 320 * 200 * 4];
//! conn.commit(window, 320, 200, 1.0, &pixels, &[], 0)?;
//! loop {
//!     match conn.next_event() {
//!         pw_libap::Event::CloseRequested { .. } | pw_libap::Event::Disconnected => break,
//!         _ => {}
//!     }
//! }
//! # Ok::<(), pw_libap::Error>(())
//! ```
//!
//! The connection is a Unix socket found through `$POST_WAYLAND_SOCKET`, else
//! `$XDG_RUNTIME_DIR/post-wayland/host.sock`; the app never sees it in the
//! protocol. A reader thread turns host messages into [`Event`]s.
//!
//! Pixels can travel two ways. [`Connection::commit`] copies the damaged
//! rectangles into the message (simple; fine for small changes). For big
//! changes, share a buffer once ([`Connection::add_buffer`], or a
//! [`SharedBuffer`]) and commit rectangles of it
//! ([`Connection::commit_regions`] with [`Source::Shared`]): the host reads
//! them straight from the buffer and says so with [`Event::CommitCopied`],
//! after which the app may change them again. Steady state allocates nothing:
//! messages are encoded into one reused buffer and inline pixels are carved
//! from a reused arena.
//!
//! Audio (decision 20): open a stream ([`Connection::open_audio`]) and write
//! interleaved f32 samples stamped with when they should be heard on the
//! host's monotonic clock ([`now_us`]; apps share it, being on the host's
//! machine). Write a little ahead of time and keep the stamps continuous; the
//! host cuts the samples into 10 ms packets for whichever viewer plays them.
//! A picture can carry the same clock ([`Connection::present_at`]) so viewers
//! keep sound and picture together.

use std::{
    fs::File,
    io::{IoSlice, Read, Write},
    mem::MaybeUninit,
    os::{
        fd::{AsFd, BorrowedFd},
        unix::{fs::FileExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};

use bytes::BytesMut;
use pw_proto::{
    Deframer, Message, VERSION,
    ap::{self, AppMessage, Commit, HostMessage},
    common::PixelFormat,
};
pub use pw_proto::{
    ap::{AUDIO_RATES, AudioStream, BufferId, LocalWindow as Window, Region, Source},
    common::{A11yAction, A11yNode, A11yNodeChange, A11yProperty, A11yTextSelection, A11yUpdate, InputEvent, Key, Modifiers},
};

/// How long [`Connection::connect`] waits for the host's Welcome.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no host socket: set POST_WAYLAND_SOCKET or XDG_RUNTIME_DIR")]
    NoSocket,
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("the host refused the connection or didn't answer")]
    Refused,
    #[error("{0}")]
    Invalid(&'static str),
}

/// Something the host told the app.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// A viewer resized the window: draw at this logical size and scale.
    Configure { window: Window, width: u32, height: u32, scale: f64 },
    /// The window's latest commit was taken: a good time to draw the next.
    FrameDone { window: Window },
    /// Input for the window. Report the last serial applied in each commit.
    Input { window: Window, serial: u64, event: InputEvent },
    /// A viewer asked to close the window.
    CloseRequested { window: Window },
    /// The host copied the shared pixels of the window's oldest commit that
    /// named any; that memory may change again.
    CommitCopied { window: Window },
    /// A viewer's assistive technology asked a node of the window's
    /// accessibility tree to act.
    A11yAction { window: Window, action: A11yAction },
    /// The window's accessibility tree didn't hang together and the host
    /// dropped it: send it whole (an update with reset).
    A11yResync { window: Window },
    /// The host went away.
    Disconnected,
}

/// A rectangle of a window's buffer, in buffer pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    /// The smallest rectangle holding both.
    pub fn union(self, other: Rect) -> Rect {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        let right = (self.x + self.width).max(other.x + other.width);
        let bottom = (self.y + self.height).max(other.y + other.height);
        Rect { x, y, width: right - x, height: bottom - y }
    }

    /// The part inside a `width`×`height` buffer (None if nothing is).
    pub fn clip(self, width: u32, height: u32) -> Option<Rect> {
        let (right, bottom) = ((self.x + self.width).min(width), (self.y + self.height).min(height));
        (self.x < right && self.y < bottom).then(|| Rect { x: self.x, y: self.y, width: right - self.x, height: bottom - self.y })
    }
}

/// A connection to the host.
pub struct Connection {
    stream: UnixStream,
    /// None when events go to a callback (`connect_with`).
    events: Option<mpsc::Receiver<Event>>,
    last_window: Window,
    last_buffer: BufferId,
    last_stream: AudioStream,
    /// Audio streams' channel counts, by stream.
    streams: Vec<(AudioStream, u32)>,
    /// The next commit's presentation time.
    next_pts: u64,
    /// Every outgoing message is encoded here.
    out: Vec<u8>,
    /// Inline pixels are carved from here; its memory comes back once the
    /// messages using it are sent.
    arena: BytesMut,
}

impl Connection {
    /// Connects to the host's default socket as `app_id`.
    pub fn connect(app_id: &str) -> Result<Self, Error> {
        Self::connect_to(&default_socket_path().ok_or(Error::NoSocket)?, app_id)
    }

    /// Connects to the host's socket at `path` as `app_id`; events wait for
    /// [`Connection::next_event`] and friends.
    pub fn connect_to(path: &Path, app_id: &str) -> Result<Self, Error> {
        let (events_tx, events) = mpsc::channel();
        let mut conn = Self::connect_with(path, app_id, move |e| {
            let _ = events_tx.send(e);
        })?;
        conn.events = Some(events);
        Ok(conn)
    }

    /// Connects to the host's socket at `path` as `app_id`, handing each event
    /// to `on_event` on libap's reader thread (to feed another event loop).
    /// The `*_event` methods then report [`Event::Disconnected`].
    pub fn connect_with(path: &Path, app_id: &str, on_event: impl FnMut(Event) + Send + 'static) -> Result<Self, Error> {
        let mut stream = UnixStream::connect(path)?;
        stream.write_all(&AppMessage::Hello { version: VERSION, app_id: app_id.to_string() }.encode_delimited())?;
        let (welcome_tx, welcome_rx) = mpsc::channel();
        let reader = stream.try_clone()?;
        thread::Builder::new().name("libap-reader".into()).spawn(move || read_loop(reader, welcome_tx, on_event))?;
        match welcome_rx.recv_timeout(CONNECT_TIMEOUT) {
            Ok(VERSION) => Ok(Self {
                stream,
                events: None,
                last_window: 0,
                last_buffer: 0,
                last_stream: 0,
                streams: Vec::new(),
                next_pts: 0,
                out: Vec::new(),
                arena: BytesMut::new(),
            }),
            _ => Err(Error::Refused),
        }
    }

    /// Opens a window of the given logical size; draw it with [`Connection::commit`].
    pub fn create_window(&mut self, title: &str, width: u32, height: u32) -> Result<Window, Error> {
        self.last_window += 1;
        let window = self.last_window;
        self.send(&AppMessage::CreateWindow { window, title: title.to_string(), width, height })?;
        Ok(window)
    }

    pub fn set_title(&mut self, window: Window, title: &str) -> Result<(), Error> {
        self.send(&AppMessage::SetTitle { window, title: title.to_string() })
    }

    /// Shows `pixels` (packed BGRX, `width`×`height`) in the window, sending
    /// only the `damage` rectangles (all of it if empty, or if the size
    /// changed since the last commit, which the host requires).
    #[allow(clippy::too_many_arguments)]
    pub fn commit(
        &mut self,
        window: Window,
        width: u32,
        height: u32,
        scale: f64,
        pixels: &[u8],
        damage: &[Rect],
        input_serial: u64,
    ) -> Result<(), Error> {
        let stride = width as usize * 4;
        if pixels.len() != stride * height as usize {
            return Err(Error::Invalid("pixels aren't width x height x 4 bytes"));
        }
        let full = [Rect { x: 0, y: 0, width, height }];
        let damage = if damage.is_empty() { &full[..] } else { damage };
        let arena = &mut self.arena;
        let regions = damage
            .iter()
            .filter_map(|r| r.clip(width, height))
            .map(|r| {
                arena.reserve(r.width as usize * r.height as usize * 4);
                for y in r.y..r.y + r.height {
                    let row = &pixels[y as usize * stride..][..stride];
                    arena.extend_from_slice(&row[r.x as usize * 4..(r.x + r.width) as usize * 4]);
                }
                Region { x: r.x, y: r.y, width: r.width, height: r.height, source: Source::Inline(arena.split().freeze()) }
            })
            .collect();
        let pts_us = std::mem::take(&mut self.next_pts);
        self.send(&AppMessage::Commit(Commit {
            window,
            width,
            height,
            scale,
            format: PixelFormat::Bgrx8888,
            regions,
            input_serial,
            pts_us,
        }))
    }

    /// The next commit is meant to be seen at `pts_us` ([`now_us`]'s clock),
    /// as audio stamped the same; viewers then keep the two together.
    pub fn present_at(&mut self, pts_us: u64) {
        self.next_pts = pts_us;
    }

    /// Opens an audio stream of interleaved f32 samples at `rate` (one of
    /// [`AUDIO_RATES`]) with 1 or 2 channels, tied to `window` if given.
    pub fn open_audio(&mut self, window: Option<Window>, rate: u32, channels: u32, name: &str) -> Result<AudioStream, Error> {
        if !AUDIO_RATES.contains(&rate) {
            return Err(Error::Invalid("audio rates are 8, 12, 16, 24 or 48 kHz"));
        }
        if !(1..=2).contains(&channels) {
            return Err(Error::Invalid("audio has 1 or 2 channels"));
        }
        self.last_stream += 1;
        let stream = self.last_stream;
        self.streams.push((stream, channels));
        let open = ap::AudioOpen { stream, window: window.unwrap_or(0), rate, channels, name: name.to_string() };
        self.send(&AppMessage::AudioOpen(open))?;
        Ok(stream)
    }

    /// Sends a stream's next samples (whole sample frames), the first heard at
    /// `pts_us` ([`now_us`]'s clock). Continuous stamps play gaplessly; a jump
    /// starts the stream afresh from there.
    pub fn write_audio(&mut self, stream: AudioStream, pts_us: u64, samples: &[f32]) -> Result<(), Error> {
        let Some(&(_, channels)) = self.streams.iter().find(|(s, _)| *s == stream) else {
            return Err(Error::Invalid("no such audio stream"));
        };
        if !samples.len().is_multiple_of(channels as usize) {
            return Err(Error::Invalid("samples aren't whole frames"));
        }
        self.arena.reserve(samples.len() * 4);
        for s in samples {
            self.arena.extend_from_slice(&s.to_le_bytes());
        }
        let samples = self.arena.split().freeze();
        self.send(&AppMessage::AudioData { stream, pts_us, samples })
    }

    pub fn close_audio(&mut self, stream: AudioStream) -> Result<(), Error> {
        self.streams.retain(|(s, _)| *s != stream);
        self.send(&AppMessage::AudioClose { stream })
    }

    /// Shows a new picture made of `regions` over the previous one (each
    /// region's pixels packed BGRX); the first commit, and any that changes the
    /// size, must include one covering the whole buffer. For callers that have
    /// the changed pixels at hand, such as a bridge reading an app's buffer.
    pub fn commit_regions(
        &mut self,
        window: Window,
        width: u32,
        height: u32,
        scale: f64,
        regions: Vec<Region>,
        input_serial: u64,
    ) -> Result<(), Error> {
        let pts_us = std::mem::take(&mut self.next_pts);
        self.send(&AppMessage::Commit(Commit {
            window,
            width,
            height,
            scale,
            format: PixelFormat::Bgrx8888,
            regions,
            input_serial,
            pts_us,
        }))
    }

    pub fn destroy_window(&mut self, window: Window) -> Result<(), Error> {
        self.send(&AppMessage::DestroyWindow { window })
    }

    /// Shares a buffer of memory (a memfd or other shared-memory file) with
    /// the host; commits may then name rectangles of it. The host keeps its
    /// own handle, so the app may close `fd` afterwards.
    pub fn add_buffer(&mut self, fd: BorrowedFd<'_>) -> Result<BufferId, Error> {
        self.last_buffer += 1;
        let buffer = self.last_buffer;
        self.out.clear();
        AppMessage::AddBuffer { buffer }.encode_delimited_into(&mut self.out);
        // The descriptor rides with the message's first bytes.
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = rustix::net::SendAncillaryBuffer::new(&mut space);
        let fds = [fd];
        control.push(rustix::net::SendAncillaryMessage::ScmRights(&fds));
        let sent = rustix::net::sendmsg(&self.stream, &[IoSlice::new(&self.out)], &mut control, rustix::net::SendFlags::empty())
            .map_err(std::io::Error::from)?;
        self.stream.write_all(&self.out[sent..])?;
        Ok(buffer)
    }

    /// The host forgets the buffer once it has handled the commits before this.
    pub fn remove_buffer(&mut self, buffer: BufferId) -> Result<(), Error> {
        self.send(&AppMessage::RemoveBuffer { buffer })
    }

    /// Changes the window's accessibility tree: node changes (properties set
    /// and cleared), ids removed, root and focus; `input_serial` is the last
    /// input it reflects. A tree that doesn't hang together is dropped and
    /// asked for again ([`Event::A11yResync`]).
    pub fn a11y_update(&mut self, window: Window, update: A11yUpdate, input_serial: u64) -> Result<(), Error> {
        self.send(&AppMessage::A11yUpdate { window, update, input_serial })
    }

    /// Waits for the next event.
    pub fn next_event(&self) -> Event {
        self.events.as_ref().and_then(|e| e.recv().ok()).unwrap_or(Event::Disconnected)
    }

    /// The next event if one is waiting.
    pub fn poll_event(&self) -> Option<Event> {
        let Some(events) = &self.events else { return Some(Event::Disconnected) };
        match events.try_recv() {
            Ok(e) => Some(e),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Event::Disconnected),
        }
    }

    /// Waits up to `timeout` for the next event.
    pub fn wait_event(&self, timeout: Duration) -> Option<Event> {
        let Some(events) = &self.events else { return Some(Event::Disconnected) };
        match events.recv_timeout(timeout) {
            Ok(e) => Some(e),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => Some(Event::Disconnected),
        }
    }

    fn send(&mut self, msg: &AppMessage) -> Result<(), Error> {
        self.out.clear();
        msg.encode_delimited_into(&mut self.out);
        Ok(self.stream.write_all(&self.out)?)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// Now on the host's monotonic clock, in microseconds: the clock audio and
/// presentation times use.
pub fn now_us() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1_000
}

/// Where the host listens: `$POST_WAYLAND_SOCKET`, else
/// `$XDG_RUNTIME_DIR/post-wayland/host.sock`.
pub fn default_socket_path() -> Option<PathBuf> {
    std::env::var_os("POST_WAYLAND_SOCKET")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_RUNTIME_DIR").map(|d| Path::new(&d).join("post-wayland").join("host.sock")))
}

fn read_loop(mut stream: UnixStream, welcome: mpsc::Sender<u32>, mut on_event: impl FnMut(Event)) {
    let mut deframer = Deframer::for_message::<HostMessage>();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        deframer.push(&buf[..n]);
        loop {
            let msg = match deframer.next_message() {
                Ok(Some(bytes)) => match HostMessage::decode(bytes) {
                    Ok(msg) => msg,
                    Err(_) => return on_event(Event::Disconnected),
                },
                Ok(None) => break,
                Err(_) => return on_event(Event::Disconnected),
            };
            let event = match msg {
                HostMessage::Welcome { version } => {
                    let _ = welcome.send(version);
                    continue;
                }
                ap::HostMessage::Configure { window, width, height, scale } => Event::Configure { window, width, height, scale },
                ap::HostMessage::FrameDone { window } => Event::FrameDone { window },
                ap::HostMessage::Input { window, serial, event } => Event::Input { window, serial, event },
                ap::HostMessage::CloseRequested { window } => Event::CloseRequested { window },
                ap::HostMessage::CommitCopied { window } => Event::CommitCopied { window },
                ap::HostMessage::A11yAction { window, action } => Event::A11yAction { window, action },
                ap::HostMessage::A11yResync { window } => Event::A11yResync { window },
            };
            on_event(event);
        }
    }
    on_event(Event::Disconnected);
}

/// A buffer of shared memory to commit from, for apps that don't map memory
/// themselves: write pixels with [`SharedBuffer::write_at`], share it once
/// with [`Connection::add_buffer`], then commit rectangles of it. A memfd,
/// sealed so it can't shrink under the host.
pub struct SharedBuffer {
    file: File,
}

impl SharedBuffer {
    pub fn new(len: u64) -> Result<Self, Error> {
        use rustix::fs::{MemfdFlags, SealFlags};
        let fd = rustix::fs::memfd_create("libap", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).map_err(std::io::Error::from)?;
        let file = File::from(fd);
        file.set_len(len)?;
        rustix::fs::fcntl_add_seals(&file, SealFlags::SHRINK | SealFlags::SEAL).map_err(std::io::Error::from)?;
        Ok(Self { file })
    }

    /// Writes `data` at `offset` (writing past the end grows the buffer).
    pub fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        Ok(self.file.write_all_at(data, offset)?)
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

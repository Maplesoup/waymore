//! The session's clipboard and primary selection on an X11 desktop, both
//! ways, for the winit backend (decision 27: the driving viewer's device is
//! a party to the session's broker). The Wayland backend's counterpart is
//! `wayland/clipboard.rs`; this is the same, by X11's selections (ICCCM),
//! on a connection and window of its own, run on a thread.
//!
//! - **Session to desktop.** The session's selection changed: the viewer
//!   owns `CLIPBOARD` (or `PRIMARY`), at a time the server gave it (a
//!   property changed on its window). A program pasting asks for a target:
//!   `TARGETS` and `TIMESTAMP` are answered at once; a type the session
//!   offers is asked of the host (`ClipboardRead`), and the answer is
//!   written to the program's property: at once up to the largest request
//!   the server takes (with BIG-REQUESTS about 16 MiB, past the host's
//!   limit), as toolkits do, else in chunks (`INCR`). (GNOME's mutter never
//!   finishes reading a chunked answer of ours: its read is dropped.)
//!   Text is offered as X's text targets too (`UTF8_STRING`, `STRING`,
//!   `TEXT`).
//! - **Desktop to session.** XFixes says when another program owns a
//!   selection: its `TARGETS` are read and offered to the host (text as
//!   `text/plain;charset=utf-8`), and types the host asks for are converted
//!   into a property of the viewer's window and read from it (`INCR` too).
//!   The viewer's own ownership coming back is ignored, so nothing echoes.
//!
//! - **Drags** (XDND, [`dnd`]): the session's drags run on the desktop as
//!   this window's, and the desktop's drags over the viewer's windows come
//!   to it, as their proxy; the drag's data is a third selection
//!   (`XdndSelection`), read and answered as the others are.
//!
//! The winit thread hands it commands through a queue and wakes it with a
//! client message to its own window, so it waits on the display alone.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use pw_proto::{
    common::{CursorImage, Selection},
    vp::WindowId,
};
use pw_viewer_sdk::UiEvent;
use tokio::sync::mpsc;
use x11rb::{
    CURRENT_TIME, NONE,
    connection::{Connection, RequestConnection as _},
    protocol::{
        Event,
        xfixes::{self, ConnectionExt as _},
        xproto::{
            Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
            Property, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent, Timestamp, Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

/// Commands waiting for the thread; more are dropped (said in the log).
const MAX_QUEUED: usize = 256;
/// Programs' pastes waiting on the host at once; more are refused.
const MAX_PASTES: usize = 64;
/// Large answers being written to programs in chunks at once.
const MAX_SENDS: usize = 16;
/// The host's reads of the desktop's selections at once (each its own
/// property of the viewer's window); more get nothing.
const MAX_READS: usize = 16;
/// The most bytes read from the desktop for one type (the host keeps no
/// more), and the most the host's answer may be.
const MAX_BYTES: usize = 16 << 20;
/// The most types offered either way.
const MAX_TYPES: usize = 64;
/// Interned atoms kept (cleared when full: they're asked again).
const MAX_ATOMS: usize = 512;
/// How long a program or the host may take to answer before it's given up.
const PATIENCE: Duration = Duration::from_secs(10);
/// The text type the session's broker speaks.
const TEXT: &str = "text/plain;charset=utf-8";

/// What the winit thread asks of the clipboard.
enum Command {
    /// The session's selection changed (its types; none: it's empty).
    Offered(Selection, Vec<String>),
    /// The host wants a type of the desktop's selection.
    Request(u32, Selection, String),
    /// The host's answer to a program's paste.
    Contents(u32, Option<Vec<u8>>),
    /// Drag and drop's.
    Dnd(dnd::Command),
}

/// The winit thread's handle: commands go to the clipboard's thread.
pub(crate) struct Clipboard {
    connection: Arc<RustConnection>,
    window: Window,
    wake: Atom,
    queue: Arc<Mutex<VecDeque<Command>>>,
    /// The session's drag runs on the desktop (the thread clears it when
    /// the drag ends).
    dragging: Arc<AtomicBool>,
}

impl Clipboard {
    /// Connects to the display (`DISPLAY`) and starts the thread; None (said
    /// in the log) if there's no X display or no XFixes.
    pub(crate) fn start(ui: mpsc::UnboundedSender<UiEvent>) -> Option<Clipboard> {
        let started = (|| -> Result<Clipboard, String> {
            let (connection, screen) = x11rb::connect(None).map_err(|e| e.to_string())?;
            let connection = Arc::new(connection);
            let c = &*connection;
            let root = c.setup().roots[screen].root;
            c.xfixes_query_version(5, 0).map_err(|e| e.to_string())?.reply().map_err(|e| format!("XFixes: {e}"))?;
            let window = c.generate_id().map_err(|e| e.to_string())?;
            let aux = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
            c.create_window(0, window, root, -1, -1, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &aux).map_err(|e| e.to_string())?;
            let mut atoms = Atoms::new(connection.clone());
            let known = Known::new(&mut atoms).map_err(|e| e.to_string())?;
            dnd::proxy(c, &known.dnd, window).map_err(|e| e.to_string())?;
            let mask = xfixes::SelectionEventMask::SET_SELECTION_OWNER
                | xfixes::SelectionEventMask::SELECTION_WINDOW_DESTROY
                | xfixes::SelectionEventMask::SELECTION_CLIENT_CLOSE;
            for selection in [known.clipboard, AtomEnum::PRIMARY.into()] {
                c.xfixes_select_selection_input(window, selection, mask).map_err(|e| e.to_string())?;
            }
            c.flush().map_err(|e| e.to_string())?;
            let queue = Arc::new(Mutex::new(VecDeque::new()));
            let dragging = Arc::new(AtomicBool::new(false));
            let handle =
                Clipboard { connection: connection.clone(), window, wake: known.wake, queue: queue.clone(), dragging: dragging.clone() };
            let mut thread = Thread {
                c: connection,
                window,
                root,
                atoms,
                known,
                ui,
                queue,
                owned: [None, None, None],
                offered: [HashMap::new(), HashMap::new(), HashMap::new()],
                pastes: Vec::new(),
                sends: Vec::new(),
                reads: Vec::new(),
                last_paste: 0,
                dnd: dnd::Dnd::default(),
                dragging,
            };
            std::thread::Builder::new()
                .name("x11-clipboard".into())
                .spawn(move || {
                    if let Err(error) = thread.run() {
                        tracing::warn!(%error, "the X display's clipboard stopped");
                    }
                })
                .map_err(|e| e.to_string())?;
            Ok(handle)
        })();
        match started {
            Ok(clipboard) => Some(clipboard),
            Err(error) => {
                tracing::warn!(%error, "no clipboard on the X display");
                None
            }
        }
    }

    pub(crate) fn offered(&self, selection: Selection, types: Vec<String>) {
        self.send(Command::Offered(selection, types));
    }

    pub(crate) fn request(&self, request: u32, selection: Selection, mime: String) {
        self.send(Command::Request(request, selection, mime));
    }

    pub(crate) fn contents(&self, request: u32, data: Option<Vec<u8>>) {
        self.send(Command::Contents(request, data));
    }

    /// A viewer window's X id, a drop target as `window` at `scale`, or
    /// (None) gone.
    pub(crate) fn window(&self, xid: Window, window: Option<(WindowId, f64)>) {
        self.send(Command::Dnd(dnd::Command::Window(xid, window)));
    }

    /// The session's drag from `window` runs on the desktop from now on,
    /// following the pointer ([`Self::drag_motion`]) until the button is let
    /// go ([`Self::drag_release`]).
    pub(crate) fn drag_start(&self, window: WindowId, types: Vec<String>, actions: u32, icon: Option<CursorImage>) {
        if self.send(Command::Dnd(dnd::Command::Start(window, types, actions, icon))) {
            self.dragging.store(true, Ordering::Release);
        } else {
            tracing::warn!("the session's drag couldn't start on the X display");
        }
    }

    /// The session's drag runs on the desktop: the pointer is the drag's.
    pub(crate) fn dragging(&self) -> bool {
        self.dragging.load(Ordering::Acquire)
    }

    pub(crate) fn drag_motion(&self) {
        self.send(Command::Dnd(dnd::Command::Motion));
    }

    /// The button was let go. The pointer stays the drag's until the
    /// thread has dropped it, so the app hears nothing of the pointer
    /// before the drop.
    pub(crate) fn drag_release(&self) {
        if !self.send(Command::Dnd(dnd::Command::Release)) {
            self.dragging.store(false, Ordering::Release);
        }
    }

    /// The session's app under a drag answered, or (`finished`) is done with
    /// a drop.
    pub(crate) fn drag_status(&self, window: WindowId, accepted: bool, action: u32, finished: bool) {
        self.send(Command::Dnd(dnd::Command::Status(window, accepted, action, finished)));
    }

    /// Queues a command (false: the queue is full and it's dropped).
    fn send(&self, command: Command) -> bool {
        {
            let mut queue = self.queue.lock().unwrap();
            // Motion waiting already: the thread looks where the pointer is then.
            if matches!(command, Command::Dnd(dnd::Command::Motion)) && matches!(queue.back(), Some(Command::Dnd(dnd::Command::Motion))) {
                return true;
            }
            if queue.len() >= MAX_QUEUED {
                tracing::warn!("the X clipboard's queue is full; a command is dropped");
                return false;
            }
            queue.push_back(command);
        }
        // Sent to its own window, with no mask: to the client that made it.
        let wake = ClientMessageEvent::new(32, self.window, self.wake, [0u32; 5]);
        let sent = self.connection.send_event(false, self.window, EventMask::NO_EVENT, wake).map(|_| ());
        if let Err(error) = sent.and_then(|()| self.connection.flush()) {
            tracing::warn!(%error, "waking the X clipboard");
        }
        true
    }
}

/// Atoms interned on the display, by name, both ways.
struct Atoms {
    c: Arc<RustConnection>,
    /// Bound: MAX_ATOMS, cleared when full.
    by_name: HashMap<String, Atom>,
    /// Bound: MAX_ATOMS, cleared when full.
    names: HashMap<Atom, String>,
}

impl Atoms {
    fn new(c: Arc<RustConnection>) -> Atoms {
        Atoms { c, by_name: HashMap::new(), names: HashMap::new() }
    }

    fn atom(&mut self, name: &str) -> Result<Atom, String> {
        if let Some(&a) = self.by_name.get(name) {
            return Ok(a);
        }
        let a = self.c.intern_atom(false, name.as_bytes()).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?.atom;
        self.keep(a, name);
        Ok(a)
    }

    /// The names of `atoms`, asked together (unnamed ones left out).
    fn names(&mut self, atoms: &[Atom]) -> Vec<String> {
        let c = self.c.clone();
        let cookies: Vec<_> = atoms.iter().filter(|a| !self.names.contains_key(a)).map(|&a| (a, c.get_atom_name(a))).collect();
        for (a, cookie) in cookies {
            if let Some(name) = cookie.ok().and_then(|c| c.reply().ok()).and_then(|r| String::from_utf8(r.name).ok()) {
                self.keep(a, &name);
            }
        }
        atoms.iter().filter_map(|a| self.names.get(a).cloned()).collect()
    }

    fn keep(&mut self, atom: Atom, name: &str) {
        if self.by_name.len() >= MAX_ATOMS {
            self.by_name.clear();
            self.names.clear();
        }
        self.by_name.insert(name.to_string(), atom);
        self.names.insert(atom, name.to_string());
    }
}

/// The atoms the protocol uses.
struct Known {
    clipboard: Atom,
    targets: Atom,
    timestamp: Atom,
    incr: Atom,
    utf8: Atom,
    text: Atom,
    atom: Atom,
    integer: Atom,
    /// Our own: the wake message, the property changed for a timestamp,
    /// the one the desktop's targets are read into.
    wake: Atom,
    time: Atom,
    their_targets: Atom,
    /// The properties the host's reads go into, one for each at once.
    reads: [Atom; MAX_READS],
    /// XDND's.
    dnd: dnd::Known,
}

impl Known {
    fn new(atoms: &mut Atoms) -> Result<Known, String> {
        Ok(Known {
            clipboard: atoms.atom("CLIPBOARD")?,
            targets: atoms.atom("TARGETS")?,
            timestamp: atoms.atom("TIMESTAMP")?,
            incr: atoms.atom("INCR")?,
            utf8: atoms.atom("UTF8_STRING")?,
            text: atoms.atom("TEXT")?,
            atom: AtomEnum::ATOM.into(),
            integer: AtomEnum::INTEGER.into(),
            wake: atoms.atom("_PW_CLIPBOARD_WAKE")?,
            time: atoms.atom("_PW_CLIPBOARD_TIME")?,
            their_targets: atoms.atom("_PW_CLIPBOARD_TARGETS")?,
            reads: {
                let mut reads = [0; MAX_READS];
                for (n, read) in reads.iter_mut().enumerate() {
                    *read = atoms.atom(&format!("_PW_CLIPBOARD_READ_{n}"))?;
                }
                reads
            },
            dnd: dnd::Known::new(atoms)?,
        })
    }

    /// X's text targets, which all mean the session's text.
    fn is_text(&self, target: Atom) -> bool {
        target == self.utf8 || target == self.text || target == Atom::from(AtomEnum::STRING)
    }
}

/// The session's selection as the viewer's own on the display.
struct Owned {
    /// Bound: MAX_TYPES.
    types: Vec<String>,
    /// When it took it (None: waiting for the server's time).
    time: Option<Timestamp>,
}

/// A program's paste, waiting on the host.
struct Paste {
    request: u32,
    requestor: Window,
    property: Atom,
    /// The type the answer is written as.
    kind: Atom,
    event: SelectionRequestEvent,
    asked: Instant,
}

/// A large answer being written to a program in chunks (`INCR`).
struct Send {
    requestor: Window,
    property: Atom,
    kind: Atom,
    data: Vec<u8>,
    sent: usize,
    at: Instant,
}

/// The host's read of the desktop's selection.
struct Read {
    request: u32,
    /// What it converts the selection to, into which property of ours.
    target: Atom,
    property: Atom,
    /// Chunks so far, once the owner sends it in chunks (`INCR`).
    chunks: Option<Vec<u8>>,
    asked: Instant,
}

struct Thread {
    c: Arc<RustConnection>,
    window: Window,
    root: Window,
    atoms: Atoms,
    known: Known,
    ui: mpsc::UnboundedSender<UiEvent>,
    /// Bound: MAX_QUEUED (see Clipboard::send).
    queue: Arc<Mutex<VecDeque<Command>>>,
    /// The clipboard's, primary selection's and drag's, when the session's.
    owned: [Option<Owned>; 3],
    /// The desktop's selections' types as offered to the host, and the
    /// target each is read as. Bound: MAX_TYPES each.
    offered: [HashMap<String, Atom>; 3],
    /// Bound: MAX_PASTES; past it a paste is refused.
    pastes: Vec<Paste>,
    /// Bound: MAX_SENDS; past it an answer too large for one write is refused.
    sends: Vec<Send>,
    /// Bound: MAX_READS; past it the host's read gets nothing.
    reads: Vec<Read>,
    last_paste: u32,
    /// Drags both ways.
    dnd: dnd::Dnd,
    /// Shared with the winit thread's handle.
    dragging: Arc<AtomicBool>,
}

/// Index of a selection's state.
fn index(selection: Selection) -> Option<usize> {
    match selection {
        Selection::Clipboard => Some(0),
        Selection::Primary => Some(1),
        Selection::Drag => Some(2),
    }
}

/// The selection at an index.
fn selection_of(i: usize) -> Selection {
    match i {
        0 => Selection::Clipboard,
        1 => Selection::Primary,
        _ => Selection::Drag,
    }
}

type Result<T, E = Box<dyn std::error::Error>> = std::result::Result<T, E>;

impl Thread {
    fn run(&mut self) -> Result<()> {
        loop {
            let event = self.c.wait_for_event()?;
            self.event(event)?;
            // More may have come meanwhile: handled before waiting again.
            while let Some(event) = self.c.poll_for_event()? {
                self.event(event)?;
            }
            self.give_up_late();
            self.dnd_late()?;
            self.c.flush()?;
        }
    }

    fn selection_atom(&self, i: usize) -> Atom {
        match i {
            0 => self.known.clipboard,
            1 => AtomEnum::PRIMARY.into(),
            _ => self.known.dnd.selection,
        }
    }

    fn selection_index(&self, atom: Atom) -> Option<usize> {
        if atom == self.known.clipboard {
            Some(0)
        } else if atom == Atom::from(AtomEnum::PRIMARY) {
            Some(1)
        } else if atom == self.known.dnd.selection {
            Some(2)
        } else {
            None
        }
    }

    fn event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::ClientMessage(m) if m.type_ != self.known.wake => self.dnd_message(&m)?,
            Event::ClientMessage(_) => {
                let commands: Vec<Command> = self.queue.lock().unwrap().drain(..).collect();
                for command in commands {
                    self.command(command)?;
                }
            }
            Event::XfixesSelectionNotify(n) => self.desktop_selection(n.selection, n.owner, n.selection_timestamp)?,
            Event::SelectionNotify(n) if n.requestor == self.window => self.converted(n)?,
            Event::SelectionRequest(r) => self.paste(r)?,
            Event::SelectionClear(c) => {
                if let Some(i) = self.selection_index(c.selection) {
                    self.owned[i] = None;
                }
            }
            Event::PropertyNotify(p) => self.property(p.window, p.atom, p.state, p.time)?,
            Event::DestroyNotify(d) => self.dnd_destroyed(d.window)?,
            _ => {}
        }
        Ok(())
    }

    fn command(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Offered(selection, types) => {
                let Some(i) = index(selection) else { return Ok(()) };
                if types.is_empty() {
                    // Emptied in the session: let go of it, if it's still ours.
                    if self.owned[i].take().is_some_and(|o| o.time.is_some()) {
                        self.c.set_selection_owner(NONE, self.selection_atom(i), CURRENT_TIME)?;
                    }
                    return Ok(());
                }
                let mut types = types;
                types.truncate(MAX_TYPES);
                self.owned[i] = Some(Owned { types, time: None });
                // Taken at the server's time, which a property change on
                // our window brings back.
                self.c.change_property8(PropMode::APPEND, self.window, self.known.time, AtomEnum::STRING, &[])?;
            }
            Command::Request(request, selection, mime) => {
                let answer_none = |t: &Self| -> Result<()> {
                    let _ = t.ui.send(UiEvent::ClipboardData { request, data: None });
                    Ok(())
                };
                let Some(i) = index(selection) else { return answer_none(self) };
                if self.reads.len() >= MAX_READS {
                    tracing::warn!("too many reads of the X selection at once; this one gets nothing");
                    return answer_none(self);
                }
                let target = match self.offered[i].get(&mime) {
                    Some(&t) => t,
                    None => self.atoms.atom(&mime)?,
                };
                // A drag's is read only once it's dropped, at the drop's time.
                let time = match i {
                    2 => match self.dnd.drop_time() {
                        Some(t) => t,
                        None => return answer_none(self),
                    },
                    _ => CURRENT_TIME,
                };
                // A property of our own for each read at once.
                let free = self.known.reads.iter().copied().find(|&p| !self.reads.iter().any(|r| r.property == p));
                let Some(property) = free else { return answer_none(self) };
                self.c.convert_selection(self.window, self.selection_atom(i), target, property, time)?;
                self.reads.push(Read { request, target, property, chunks: None, asked: Instant::now() });
            }
            Command::Contents(request, data) => {
                let Some(at) = self.pastes.iter().position(|p| p.request == request) else { return Ok(()) };
                let paste = self.pastes.swap_remove(at);
                match data.filter(|d| d.len() <= MAX_BYTES) {
                    Some(data) => self.answer(&paste, data)?,
                    None => self.refuse(&paste.event)?,
                }
            }
            Command::Dnd(command) => self.dnd_command(command)?,
        }
        Ok(())
    }

    /// Another program (or none) owns a selection now: its types offered to
    /// the host, once read.
    fn desktop_selection(&mut self, selection: Atom, owner: Window, time: Timestamp) -> Result<()> {
        let Some(i) = self.selection_index(selection) else { return Ok(()) };
        if owner == self.window {
            return Ok(());
        }
        // No longer the session's, if it was.
        self.owned[i] = None;
        if owner != NONE {
            self.c.convert_selection(self.window, selection, self.known.targets, self.known.their_targets, time)?;
        }
        Ok(())
    }

    /// The owner answered our conversion: the desktop's targets, or a type
    /// the host asked for.
    fn converted(&mut self, n: SelectionNotifyEvent) -> Result<()> {
        if n.target == self.known.targets && (n.property == self.known.their_targets || n.property == NONE) {
            let Some(i) = self.selection_index(n.selection) else { return Ok(()) };
            if n.property == NONE {
                return Ok(());
            }
            let reply = self.c.get_property(true, self.window, n.property, AtomEnum::ANY, 0, 4096)?.reply()?;
            let atoms: Vec<Atom> = reply.value32().map(|v| v.collect()).unwrap_or_default();
            self.offer(i, &atoms);
            return Ok(());
        }
        let Some(at) = self.reads.iter().position(|r| r.property == n.property) else {
            // Refused (no property): the oldest read of that type still waiting.
            if n.property == NONE
                && let Some(at) = self.reads.iter().position(|r| r.target == n.target && r.chunks.is_none())
            {
                let read = self.reads.remove(at);
                let _ = self.ui.send(UiEvent::ClipboardData { request: read.request, data: None });
            }
            return Ok(());
        };
        let reply = self.c.get_property(true, self.window, n.property, AtomEnum::ANY, 0, (MAX_BYTES / 4 + 1) as u32)?.reply()?;
        if reply.type_ == self.known.incr {
            // In chunks: each a new value of the property, the last empty.
            self.reads[at].chunks = Some(Vec::new());
            return Ok(());
        }
        let read = self.reads.remove(at);
        let data = (reply.bytes_after == 0 && reply.value.len() <= MAX_BYTES).then(|| bytes::Bytes::from(reply.value));
        let _ = self.ui.send(UiEvent::ClipboardData { request: read.request, data });
        Ok(())
    }

    /// The desktop's selection's targets as the host's types.
    fn offer(&mut self, i: usize, atoms: &[Atom]) {
        let types = self.mime_types(atoms);
        if types.is_empty() {
            return;
        }
        let mut list: Vec<String> = types.keys().cloned().collect();
        list.sort();
        tracing::debug!(selection = i, types = ?list, "the X display's selection, offered to the session");
        self.offered[i] = types;
        let _ = self.ui.send(UiEvent::ClipboardOffer { selection: selection_of(i), types: list });
    }

    /// X targets as the host's types (MIME types, text as the broker's),
    /// with the target each is read as.
    fn mime_types(&mut self, atoms: &[Atom]) -> HashMap<String, Atom> {
        let mut types = HashMap::new();
        let text = atoms.iter().find(|&&a| a == self.known.utf8).or_else(|| atoms.iter().find(|&&a| self.known.is_text(a)));
        if let Some(&text) = text {
            types.insert(TEXT.to_string(), text);
        }
        let named: Vec<Atom> = atoms.iter().copied().filter(|&a| !self.known.is_text(a)).take(MAX_TYPES).collect();
        let names = self.atoms.names(&named);
        for (name, &atom) in names.iter().zip(&named) {
            // MIME types only: X's own targets (TARGETS, TIMESTAMP,
            // SAVE_TARGETS, ...) aren't data.
            if name.contains('/') && types.len() < MAX_TYPES {
                types.entry(name.clone()).or_insert(atom);
            }
        }
        types
    }

    /// A program pastes the session's selection.
    fn paste(&mut self, r: SelectionRequestEvent) -> Result<()> {
        let Some(i) = self.selection_index(r.selection) else { return self.refuse(&r) };
        let Some(owned) = self.owned[i].as_ref().filter(|o| o.time.is_some()) else { return self.refuse(&r) };
        // Obsolete programs name no property: the target is.
        let property = if r.property == NONE { r.target } else { r.property };
        if r.target == self.known.targets {
            let mut targets = vec![self.known.targets, self.known.timestamp];
            let types = owned.types.clone();
            if types.iter().any(|t| t.starts_with("text/plain")) {
                targets.extend([self.known.utf8, AtomEnum::STRING.into(), self.known.text]);
            }
            for t in &types {
                targets.push(self.atoms.atom(t)?);
            }
            self.c.change_property32(PropMode::REPLACE, r.requestor, property, self.known.atom, &targets)?;
            return self.notify(&r, property);
        }
        if r.target == self.known.timestamp {
            let time = owned.time.unwrap_or(CURRENT_TIME);
            self.c.change_property32(PropMode::REPLACE, r.requestor, property, self.known.integer, &[time])?;
            return self.notify(&r, property);
        }
        // The type asked for: X's text targets are the session's text.
        let mime = if self.known.is_text(r.target) {
            owned.types.iter().find(|t| *t == TEXT).or_else(|| owned.types.iter().find(|t| t.starts_with("text/plain"))).cloned()
        } else {
            let names = self.atoms.names(&[r.target]);
            names.into_iter().next().filter(|n| owned.types.contains(n))
        };
        tracing::debug!(requestor = r.requestor, target = r.target, property, ?mime, "an X program pastes the session's selection");
        let Some(mime) = mime else { return self.refuse(&r) };
        if self.pastes.len() >= MAX_PASTES {
            tracing::warn!("too many X pastes waiting on the host; this one is refused");
            return self.refuse(&r);
        }
        self.last_paste = self.last_paste.wrapping_add(1);
        let kind = if r.target == self.known.text { self.known.utf8 } else { r.target };
        let request = self.last_paste;
        self.pastes.push(Paste { request, requestor: r.requestor, property, kind, event: r, asked: Instant::now() });
        let _ = self.ui.send(UiEvent::ClipboardRead { request, selection: selection_of(i), mime });
        Ok(())
    }

    /// The host's answer to a paste, written to the program's property: at
    /// once, or in chunks if it's larger than a request takes.
    fn answer(&mut self, paste: &Paste, data: Vec<u8>) -> Result<()> {
        let chunk = self.chunk();
        if data.len() <= chunk {
            self.c.change_property8(PropMode::REPLACE, paste.requestor, paste.property, paste.kind, &data)?;
            return self.notify(&paste.event, paste.property);
        }
        // The program asked again into the same property: the last is over.
        self.sends.retain(|s| (s.requestor, s.property) != (paste.requestor, paste.property));
        if self.sends.len() >= MAX_SENDS {
            tracing::warn!("too many large X pastes at once; this one is refused");
            return self.refuse(&paste.event);
        }
        tracing::debug!(requestor = paste.requestor, bytes = data.len(), "a paste answered in chunks");
        // INCR: its size first; each chunk once the program deletes the last.
        let watch = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        self.c.change_window_attributes(paste.requestor, &watch)?;
        let len = u32::try_from(data.len()).unwrap_or(u32::MAX);
        self.c.change_property32(PropMode::REPLACE, paste.requestor, paste.property, self.known.incr, &[len])?;
        self.notify(&paste.event, paste.property)?;
        self.sends.push(Send { requestor: paste.requestor, property: paste.property, kind: paste.kind, data, sent: 0, at: Instant::now() });
        Ok(())
    }

    /// The largest property written at once: what a request takes, less
    /// the request's own header.
    fn chunk(&self) -> usize {
        self.c.maximum_request_bytes().saturating_sub(64)
    }

    /// A property changed: our timestamp, a chunk the desktop sent us, or
    /// a program ready for our next.
    fn property(&mut self, window: Window, atom: Atom, state: Property, time: Timestamp) -> Result<()> {
        if window == self.window && atom == self.known.time && state == Property::NEW_VALUE {
            for i in 0..2 {
                if self.owned[i].as_ref().is_some_and(|o| o.time.is_none()) {
                    let selection = self.selection_atom(i);
                    self.c.set_selection_owner(self.window, selection, time)?;
                    let ours = self.c.get_selection_owner(selection)?.reply()?.owner == self.window;
                    match (ours, self.owned[i].as_mut()) {
                        (true, Some(o)) => {
                            o.time = Some(time);
                            tracing::debug!(selection = i, types = ?o.types, "the session's selection, the X display's");
                        }
                        _ => self.owned[i] = None,
                    }
                }
            }
            return Ok(());
        }
        if window == self.window && state == Property::NEW_VALUE {
            let Some(at) = self.reads.iter().position(|r| r.property == atom && r.chunks.is_some()) else { return Ok(()) };
            let reply = self.c.get_property(true, self.window, atom, AtomEnum::ANY, 0, (MAX_BYTES / 4 + 1) as u32)?.reply()?;
            let read = &mut self.reads[at];
            let chunks = read.chunks.as_mut().expect("chunked");
            read.asked = Instant::now();
            if reply.value.is_empty() {
                let read = self.reads.remove(at);
                let data = read.chunks.map(bytes::Bytes::from);
                let _ = self.ui.send(UiEvent::ClipboardData { request: read.request, data });
            } else if chunks.len() + reply.value.len() > MAX_BYTES {
                // Too large: given up (its remaining chunks are ignored).
                let read = self.reads.remove(at);
                let _ = self.ui.send(UiEvent::ClipboardData { request: read.request, data: None });
            } else {
                chunks.extend_from_slice(&reply.value);
            }
            return Ok(());
        }
        if state == Property::DELETE
            && let Some(at) = self.sends.iter().position(|s| s.requestor == window && s.property == atom)
        {
            let chunk = self.chunk();
            let send = &mut self.sends[at];
            let end = (send.sent + chunk).min(send.data.len());
            let (requestor, property, kind) = (send.requestor, send.property, send.kind);
            let part = send.data[send.sent..end].to_vec();
            tracing::trace!(requestor, from = send.sent, bytes = part.len(), "a chunk of a paste");
            send.sent = end;
            send.at = Instant::now();
            // The last write is empty: done.
            if part.is_empty() {
                self.sends.swap_remove(at);
            }
            self.c.change_property8(PropMode::REPLACE, requestor, property, kind, &part)?;
        }
        Ok(())
    }

    /// Tells the program its paste is in `property` (NONE: refused).
    fn notify(&self, r: &SelectionRequestEvent, property: Atom) -> Result<()> {
        let event = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: r.time,
            requestor: r.requestor,
            selection: r.selection,
            target: r.target,
            property,
        };
        self.c.send_event(false, r.requestor, EventMask::NO_EVENT, event)?;
        Ok(())
    }

    fn refuse(&self, r: &SelectionRequestEvent) -> Result<()> {
        self.notify(r, NONE)
    }

    /// Pastes, chunked answers and reads nobody answered in time.
    fn give_up_late(&mut self) {
        let late = |at: Instant| at.elapsed() > PATIENCE;
        let (gone, kept): (Vec<Paste>, Vec<Paste>) = std::mem::take(&mut self.pastes).into_iter().partition(|p| late(p.asked));
        self.pastes = kept;
        for paste in gone {
            let _ = self.refuse(&paste.event);
        }
        self.sends.retain(|s| !late(s.at));
        let (gone, kept): (Vec<Read>, Vec<Read>) = std::mem::take(&mut self.reads).into_iter().partition(|r| late(r.asked));
        self.reads = kept;
        for read in gone {
            let _ = self.ui.send(UiEvent::ClipboardData { request: read.request, data: None });
        }
    }
}

mod dnd;

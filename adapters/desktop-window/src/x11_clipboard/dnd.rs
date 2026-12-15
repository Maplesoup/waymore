//! X11's drag and drop (XDND, version 5) for the winit backend, run on the
//! clipboard's thread (`super`), its window the drags' end on the display.
//!
//! - **The desktop's drags into the session.** Each of the viewer's windows
//!   names the thread's window its `XdndProxy`, so a program dragging over
//!   one talks to the thread, not to winit (which knows only files): its
//!   `XdndEnter`, `XdndPosition`, `XdndLeave` and `XdndDrop` become the
//!   window's `DragOver`, `DragLeave` and `Drop`, its types MIME types as
//!   the clipboard's are, and the session's answer its `XdndStatus`
//!   (unasked too, when the answer comes after the position it was for).
//!   Dropped, the host's reads convert `XdndSelection` at the drop's time;
//!   the app's `FinishDrop` is its `XdndFinished`. GTK 4 honours a proxy
//!   only at its first message to a window (after it, `proxy = dest` in
//!   `gdk_x11_drag_find_surface`, so it talks to winit), so once a drag
//!   comes over a window the thread covers it with a window of its own,
//!   input only and aware (the cover), on top while the drag lasts: the
//!   program finds the cover under the pointer and talks to it. A leave
//!   followed within [`LEAVE_GRACE`] by an enter or position of the same
//!   drag (from the window to the cover, which may come apart when the
//!   program is slow) is the drag going on: the cover stays meanwhile.
//! - **The session's drags out to the desktop.** The app's button is held
//!   in one of the viewer's windows, so winit has the pointer (an X client's
//!   implicit grab) and passes on its motion; at each the thread looks where
//!   the pointer is (`QueryPointer`, down from the root to the first window
//!   that says `XdndAware`) and speaks XDND to that program (through its
//!   proxy if it has one), as the owner of `XdndSelection` with the
//!   session's types; programs reading them ask the host. Over one of the
//!   viewer's own windows it's the session's own drag: `DragOver` and
//!   `Drop` straight to it, as on Wayland. Letting go drops where a program
//!   accepted (its `XdndFinished` the session's `DragDone`) or ends it
//!   (`DragDone` with no action); so does a button found up (let go before
//!   the drag reached the viewer). The drag's icon goes with the pointer
//!   until it's let go: a window of 32-bit ARGB (the icon's premultiplied
//!   BGRA as it is, a buffer pixel a screen pixel), override-redirect and
//!   typed `_NET_WM_WINDOW_TYPE_DND`, that the pointer passes through (an
//!   empty input shape), so what's under it is found as if it weren't there.
//!
//! Every reply asked of the server is allowed to fail (a window may go at
//! any time): the drag goes on as if the window weren't there.

use std::{
    borrow::Cow,
    time::{Duration, Instant},
};

use pw_proto::{common::CursorImage, vp::WindowId};
use pw_viewer_sdk::UiEvent;
use x11rb::{
    CURRENT_TIME, NONE,
    connection::{Connection as _, RequestConnection as _},
    image::{BitsPerPixel, Image, ImageOrder, ScanlinePad},
    protocol::{
        shape::{self, SK, SO},
        xproto::{
            Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ClipOrdering, Colormap, ColormapAlloc, ConfigureWindowAux,
            ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, KeyButMask, PropMode, StackMode, Timestamp, VisualClass, Visualid,
            Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use super::{Atoms, MAX_TYPES, Owned, PATIENCE, Result, TEXT, Thread};

/// The XDND version spoken (the latest, since 2002).
const VERSION: u32 = 5;
/// The oldest a program may speak to be dragged to.
const OLDEST: u32 = 3;
/// The viewer's windows that are drop targets; past it, a window isn't.
const MAX_WINDOWS: usize = 256;
/// How deep the windows under the pointer are looked through for a target.
const MAX_DEPTH: usize = 16;
/// The largest drag icon shown, a side in pixels (the protocol's limit for
/// pictures of the pointer); a larger one isn't shown.
const MAX_ICON: u32 = 256;
/// How long a desktop drag that left one of the viewer's windows may take
/// to come back (to the cover) before it's over there.
const LEAVE_GRACE: Duration = Duration::from_millis(150);
/// The session's drag actions' bits (draft 33).
const COPY: u32 = 1;
const MOVE: u32 = 2;
const ASK: u32 = 4;

/// What the winit thread asks of drags.
pub(super) enum Command {
    /// A viewer window's X id: a drop target as a window at a scale, or
    /// (None) gone.
    Window(Window, Option<(WindowId, f64)>),
    /// The session's drag from a window, with its types, actions and icon.
    Start(WindowId, Vec<String>, u32, Option<CursorImage>),
    /// The pointer moved while the session's drag runs.
    Motion,
    /// Its button was let go.
    Release,
    /// The session's app under a drag answered (window, accepted, action),
    /// or (finished) is done with a drop.
    Status(WindowId, bool, u32, bool),
}

/// XDND's atoms.
pub(super) struct Known {
    aware: Atom,
    proxy: Atom,
    enter: Atom,
    position: Atom,
    status: Atom,
    leave: Atom,
    drop: Atom,
    finished: Atom,
    pub(super) selection: Atom,
    type_list: Atom,
    copy: Atom,
    move_: Atom,
    ask: Atom,
}

impl Known {
    pub(super) fn new(atoms: &mut Atoms) -> Result<Known, String> {
        Ok(Known {
            aware: atoms.atom("XdndAware")?,
            proxy: atoms.atom("XdndProxy")?,
            enter: atoms.atom("XdndEnter")?,
            position: atoms.atom("XdndPosition")?,
            status: atoms.atom("XdndStatus")?,
            leave: atoms.atom("XdndLeave")?,
            drop: atoms.atom("XdndDrop")?,
            finished: atoms.atom("XdndFinished")?,
            selection: atoms.atom("XdndSelection")?,
            type_list: atoms.atom("XdndTypeList")?,
            copy: atoms.atom("XdndActionCopy")?,
            move_: atoms.atom("XdndActionMove")?,
            ask: atoms.atom("XdndActionAsk")?,
        })
    }

    /// The session's actions as the one XDND action asked for: a copy if
    /// it may be (as X's programs suggest by default), else a move or ask.
    fn action(&self, bits: u32) -> Atom {
        if bits & COPY != 0 {
            self.copy
        } else if bits & MOVE != 0 {
            self.move_
        } else if bits & ASK != 0 {
            self.ask
        } else {
            NONE
        }
    }

    /// An XDND action as the session's (another one, such as a link or a
    /// private action, as a copy: the data is read either way).
    fn bits(&self, action: Atom) -> u32 {
        match action {
            NONE => 0,
            a if a == self.move_ => MOVE,
            a if a == self.ask => ASK,
            _ => COPY,
        }
    }
}

/// Makes `window` the proxy for drags to the viewer's windows: it says it's
/// aware and its own proxy, as the protocol asks of proxies.
pub(super) fn proxy(c: &RustConnection, known: &Known, window: Window) -> Result<(), x11rb::errors::ConnectionError> {
    c.change_property32(PropMode::REPLACE, window, known.aware, AtomEnum::ATOM, &[VERSION])?;
    c.change_property32(PropMode::REPLACE, window, known.proxy, AtomEnum::WINDOW, &[window])?;
    Ok(())
}

/// Drags both ways.
#[derive(Default)]
pub(super) struct Dnd {
    /// The viewer's windows, drop targets. Bound: MAX_WINDOWS; past it a
    /// window isn't a target.
    windows: Vec<Target>,
    /// A desktop program's drag over one of them.
    incoming: Option<Incoming>,
    /// One dropped on one, until its app is done with it.
    dropped: Option<Dropped>,
    /// The session's drag on the desktop.
    outgoing: Option<Outgoing>,
    /// The cover (made at the first drag in), the window it covers or last
    /// covered, and whether it's shown.
    cover: Option<Window>,
    covered: Window,
    shown: bool,
    /// The session's drag's icon, while it's dragged.
    icon: Option<Icon>,
    /// The screen's 32-bit visual and a colormap of it, for icons (made at
    /// the first).
    argb: Option<(Visualid, Colormap)>,
}

/// A drag icon's window.
struct Icon {
    window: Window,
    hotspot: (i16, i16),
    mapped: bool,
}

impl Dnd {
    /// When the desktop's drag dropped on the session was dropped: its
    /// reads are at that time (None: there's none).
    pub(super) fn drop_time(&self) -> Option<Timestamp> {
        self.dropped.as_ref().map(|d| d.time)
    }

    fn target(&self, xid: Window) -> Option<&Target> {
        self.windows.iter().find(|t| t.xid == xid)
    }

    /// The viewer's window a program's message is for: the cover's is the
    /// window it covers.
    fn resolve(&self, window: Window) -> Window {
        if self.cover == Some(window) { self.covered } else { window }
    }
}

struct Target {
    xid: Window,
    window: WindowId,
    scale: f64,
}

struct Incoming {
    source: Window,
    target: Window,
    /// The window the program addresses (the target, or the cover): its
    /// answers name it.
    addressed: Window,
    /// When it left (the window or the cover): over after LEAVE_GRACE,
    /// unless it comes back meanwhile.
    leaving: Option<Instant>,
    window: WindowId,
    version: u32,
    /// The program's types. Bound: MAX_TYPES.
    types: Vec<Atom>,
    /// Told to the session (it has MIME types): DragOver sent.
    told: bool,
    /// Where it last was, in the window's logical pixels.
    at: (f64, f64),
    /// The session's answer.
    accepted: bool,
    action: u32,
}

struct Dropped {
    source: Window,
    /// The window the program addressed.
    target: Window,
    window: WindowId,
    time: Timestamp,
    since: Instant,
}

/// What the session's drag is over.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Over {
    Nothing,
    /// One of the viewer's windows.
    Own {
        window: WindowId,
        xid: Window,
    },
    /// A program's window that's XDND aware, the window messages go to
    /// (its proxy, or it), and the version spoken.
    Desktop {
        target: Window,
        deliver: Window,
        version: u32,
    },
}

struct Outgoing {
    actions: u32,
    /// Its types as atoms, the first three in `XdndEnter`. Bound: MAX_TYPES + 1.
    types: Vec<Atom>,
    over: Over,
    /// Where the pointer last was on the screen.
    root: (i16, i16),
    /// Over one of the viewer's windows: told (DragOver sent), and the
    /// session's answer there.
    told: bool,
    own: Option<(bool, u32)>,
    /// Over a program: its last answer (accepted, with this action).
    status: Option<u32>,
    /// A position waits for its answer (the next goes after it), and the
    /// pointer moved meanwhile.
    waiting: bool,
    moved: bool,
    /// Let go (dropped once the answer comes, if one is waited for).
    released: bool,
    /// Dropped on a program, waiting for its XdndFinished.
    dropped: bool,
    /// Since the last thing that happened (given up after PATIENCE once let go).
    since: Instant,
}

impl Thread {
    pub(super) fn dnd_command(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Window(xid, Some((window, scale))) => {
                let d = &mut self.dnd;
                let full = d.windows.len() >= MAX_WINDOWS;
                match d.windows.iter_mut().find(|t| t.xid == xid) {
                    Some(t) => (t.window, t.scale) = (window, scale),
                    None if !full => {
                        d.windows.push(Target { xid, window, scale });
                        // Its drags come to us (winit says it's aware).
                        self.c.change_property32(PropMode::REPLACE, xid, self.known.dnd.proxy, AtomEnum::WINDOW, &[self.window])?;
                    }
                    None => tracing::warn!("too many windows for drags; this one isn't a drop target"),
                }
            }
            Command::Window(xid, None) => self.dnd.windows.retain(|t| t.xid != xid),
            Command::Start(window, types, actions, icon) => self.start(window, types, actions, icon.as_ref())?,
            Command::Motion => self.motion()?,
            Command::Release => self.release()?,
            Command::Status(window, accepted, action, finished) => self.status_from_session(window, accepted, action, finished)?,
        }
        Ok(())
    }

    /// A client message: XDND's, to us as a drag's source or as the
    /// viewer's windows' proxy.
    pub(super) fn dnd_message(&mut self, m: &ClientMessageEvent) -> Result<()> {
        let k = &self.known.dnd;
        let data = m.data.as_data32();
        let target = self.dnd.resolve(m.window);
        match m.type_ {
            t if t == k.enter => self.entered(m.window, target, data),
            t if t == k.position => self.positioned(m.window, target, data),
            t if t == k.leave => {
                if let Some(i) = self.dnd.incoming.as_mut().filter(|i| i.source == data[0] && i.target == target && i.leaving.is_none()) {
                    i.leaving = Some(Instant::now());
                    self.wake_after(LEAVE_GRACE);
                }
                Ok(())
            }
            t if t == k.drop => self.dropped(target, data),
            t if t == k.status => self.status_from_target(data),
            t if t == k.finished => self.finished(data),
            _ => Ok(()),
        }
    }

    /// After a batch of events: a drag that left and didn't come back in
    /// time is over, and so are drags nobody answered in time.
    pub(super) fn dnd_late(&mut self) -> Result<()> {
        if let Some(i) = self.dnd.incoming.take_if(|i| i.leaving.is_some_and(|at| at.elapsed() >= LEAVE_GRACE)) {
            self.left(&i)?;
        }
        if self.dnd.dropped.as_ref().is_some_and(|d| d.since.elapsed() > PATIENCE) {
            let d = self.dnd.dropped.take().expect("late");
            tracing::debug!(window = d.window, "a drop the session never finished");
            self.send_to(d.source, d.source, self.known.dnd.finished, [d.target, 0, NONE, 0, 0])?;
        }
        if self.dnd.outgoing.as_ref().is_some_and(|o| o.released && o.since.elapsed() > PATIENCE) {
            tracing::debug!("the program the session's drag was dropped on never finished");
            self.end(Some(0))?;
        }
        Ok(())
    }

    /// Wakes the thread after `delay` (a thread of its own sleeping, then
    /// sending the winit thread's wake), for what waits on time alone.
    fn wake_after(&self, delay: Duration) {
        let (c, window, wake) = (self.c.clone(), self.window, self.known.wake);
        let spawned = std::thread::Builder::new().name("x11-clipboard-wake".into()).spawn(move || {
            std::thread::sleep(delay);
            let message = ClientMessageEvent::new(32, window, wake, [0u32; 5]);
            let _ = c.send_event(false, window, EventMask::NO_EVENT, message).map(|_| ()).and_then(|()| c.flush());
        });
        if let Err(error) = spawned {
            tracing::warn!(%error, "a wake-up for the X clipboard");
        }
    }

    fn send_to(&self, to: Window, window: Window, kind: Atom, data: [u32; 5]) -> Result<()> {
        self.c.send_event(false, to, EventMask::NO_EVENT, ClientMessageEvent::new(32, window, kind, data))?;
        Ok(())
    }

    /// A window was destroyed: a drag's program gone is a drag over.
    pub(super) fn dnd_destroyed(&mut self, window: Window) -> Result<()> {
        if let Some(i) = self.dnd.incoming.take_if(|i| i.source == window) {
            self.left(&i)?;
        }
        Ok(())
    }

    // The desktop's drags into the session.

    /// A drag went (left, gone, or another came): the session is told and
    /// the cover goes.
    fn left(&mut self, i: &Incoming) -> Result<()> {
        if i.told {
            let _ = self.ui.send(UiEvent::DragLeave { window: i.window });
        }
        self.uncover()
    }

    /// The cover over `target`, on top.
    fn cover(&mut self, target: Window) -> Result<()> {
        let cover = match self.dnd.cover {
            Some(c) => c,
            None => {
                let c = self.c.generate_id()?;
                let aux = CreateWindowAux::new().override_redirect(1);
                self.c.create_window(0, c, self.root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &aux)?;
                self.c.change_property32(PropMode::REPLACE, c, self.known.dnd.aware, AtomEnum::ATOM, &[VERSION])?;
                self.dnd.cover = Some(c);
                c
            }
        };
        let at = self.c.translate_coordinates(target, self.root, 0, 0)?.reply().ok();
        let size = self.c.get_geometry(target)?.reply().ok();
        let (Some(at), Some(size)) = (at, size) else { return Ok(()) };
        let place = ConfigureWindowAux::new()
            .x(i32::from(at.dst_x))
            .y(i32::from(at.dst_y))
            .width(u32::from(size.width.max(1)))
            .height(u32::from(size.height.max(1)))
            .stack_mode(StackMode::ABOVE);
        self.c.configure_window(cover, &place)?;
        self.c.map_window(cover)?;
        (self.dnd.covered, self.dnd.shown) = (target, true);
        Ok(())
    }

    fn uncover(&mut self) -> Result<()> {
        if let Some(cover) = self.dnd.cover.filter(|_| self.dnd.shown) {
            self.c.unmap_window(cover)?;
            self.dnd.shown = false;
        }
        Ok(())
    }

    fn entered(&mut self, addressed: Window, target: Window, data: [u32; 5]) -> Result<()> {
        let source = data[0];
        let Some(window) = self.dnd.target(target).map(|t| t.window) else { return Ok(()) };
        if source == self.window {
            return Ok(());
        }
        // The same drag, now addressing the cover (shown again if it went).
        if let Some(i) = self.dnd.incoming.as_mut().filter(|i| i.source == source && i.target == target) {
            (i.leaving, i.addressed) = (None, addressed);
            if Some(addressed) == self.dnd.cover && !self.dnd.shown {
                self.cover(target)?;
            }
            return Ok(());
        }
        if let Some(old) = self.dnd.incoming.take() {
            self.left(&old)?;
        }
        if Some(addressed) != self.dnd.cover || !self.dnd.shown {
            self.cover(target)?;
        }
        // Its program going is the drag's end.
        let watch = ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY);
        self.c.change_window_attributes(source, &watch)?;
        let version = data[1] >> 24;
        let mut types: Vec<Atom> = if data[1] & 1 != 0 {
            let list = self.c.get_property(false, source, self.known.dnd.type_list, AtomEnum::ATOM, 0, MAX_TYPES as u32)?.reply().ok();
            list.and_then(|l| l.value32().map(|v| v.collect())).unwrap_or_default()
        } else {
            data[2..].iter().copied().filter(|&a| a != NONE).collect()
        };
        types.truncate(MAX_TYPES);
        self.dnd.incoming = Some(Incoming {
            source,
            target,
            addressed,
            leaving: None,
            window,
            version,
            types,
            told: false,
            at: (0.0, 0.0),
            accepted: false,
            action: 0,
        });
        Ok(())
    }

    fn positioned(&mut self, addressed: Window, target: Window, data: [u32; 5]) -> Result<()> {
        let Some(i) = self.dnd.incoming.as_mut().filter(|i| i.source == data[0] && i.target == target) else { return Ok(()) };
        (i.leaving, i.addressed) = (None, addressed);
        let (told, version, types) = (i.told, i.version, i.types.clone());
        let scale = self.dnd.target(target).map_or(1.0, |t| t.scale);
        let (x, y) = ((data[2] >> 16) as i16, data[2] as i16);
        let local = self.c.translate_coordinates(self.root, target, x, y)?.reply().ok();
        let at = local.map_or((0.0, 0.0), |l| (f64::from(l.dst_x) / scale, f64::from(l.dst_y) / scale));
        let actions = if version >= 2 { self.known.dnd.bits(data[4]) } else { COPY };
        let mut tell = None;
        if !told {
            let offered = self.mime_types(&types);
            if !offered.is_empty() {
                let mut list: Vec<String> = offered.keys().cloned().collect();
                list.sort();
                tracing::debug!(types = ?list, ?at, actions, suggested = data[4], "a desktop drag over the session's window");
                self.offered[2] = offered;
                tell = Some(list);
            }
        }
        let i = self.dnd.incoming.as_mut().expect("found");
        i.at = at;
        let event = match tell {
            Some(types) => {
                i.told = true;
                Some(UiEvent::DragOver { window: i.window, x: at.0, y: at.1, types, actions })
            }
            None if told => Some(UiEvent::DragOver { window: i.window, x: at.0, y: at.1, types: Vec::new(), actions: 0 }),
            // Nothing the session could take: refused.
            None => None,
        };
        if let Some(event) = event {
            let _ = self.ui.send(event);
        }
        self.status_to_source()
    }

    /// Tells the program dragging over the session what the session said.
    fn status_to_source(&self) -> Result<()> {
        let Some(i) = &self.dnd.incoming else { return Ok(()) };
        let accepted = i.told && i.accepted;
        let action = if accepted { self.known.dnd.action(i.action) } else { NONE };
        tracing::trace!(source = i.source, target = i.target, accepted, "the session's answer to a desktop drag");
        // Bit 1: positions within the window are wanted, each one.
        self.send_to(i.source, i.source, self.known.dnd.status, [i.addressed, u32::from(accepted) | 2, 0, 0, action])
    }

    fn dropped(&mut self, target: Window, data: [u32; 5]) -> Result<()> {
        let Some(i) = self.dnd.incoming.take_if(|i| i.source == data[0] && i.target == target) else { return Ok(()) };
        tracing::debug!(window = i.window, told = i.told, accepted = i.accepted, "a desktop drag dropped on the session's window");
        self.uncover()?;
        if !i.told {
            return self.send_to(i.source, i.source, self.known.dnd.finished, [i.addressed, 0, NONE, 0, 0]);
        }
        let time = if i.version >= 1 { data[2] } else { CURRENT_TIME };
        let action = if i.accepted { i.action } else { 0 };
        let _ = self.ui.send(UiEvent::Drop { window: i.window, x: i.at.0, y: i.at.1, action });
        self.dnd.dropped = Some(Dropped { source: i.source, target: i.addressed, window: i.window, time, since: Instant::now() });
        Ok(())
    }

    fn status_from_session(&mut self, window: WindowId, accepted: bool, action: u32, finished: bool) -> Result<()> {
        tracing::debug!(window, accepted, action, finished, "the session's app answered a drag");
        if finished {
            if let Some(d) = self.dnd.dropped.take_if(|d| d.window == window) {
                let action = if accepted { self.known.dnd.action(action) } else { NONE };
                self.send_to(d.source, d.source, self.known.dnd.finished, [d.target, u32::from(accepted), action, 0, 0])?;
                self.offered[2].clear();
            }
            return Ok(());
        }
        if let Some(o) = self.dnd.outgoing.as_mut().filter(|o| matches!(o.over, Over::Own { window: w, .. } if w == window)) {
            o.own = Some((accepted, action));
        }
        if let Some(i) = self.dnd.incoming.as_mut().filter(|i| i.window == window) {
            (i.accepted, i.action) = (accepted, action);
            self.status_to_source()?;
        }
        Ok(())
    }

    // The session's drags out to the desktop.

    fn start(&mut self, from: WindowId, types: Vec<String>, actions: u32, icon: Option<&CursorImage>) -> Result<()> {
        if self.dnd.outgoing.is_some() {
            self.end(Some(0))?;
        }
        let mut types = types;
        types.truncate(MAX_TYPES);
        let mut atoms = Vec::with_capacity(types.len() + 1);
        for t in &types {
            atoms.push(self.atoms.atom(t)?);
        }
        // Text by X's name too, for programs that know only it.
        if types.iter().any(|t| t == TEXT || t.starts_with("text/plain")) {
            atoms.push(self.known.utf8);
        }
        tracing::debug!(window = from, ?types, actions, "the session's drag, on the X display");
        let k = &self.known.dnd;
        self.c.change_property32(PropMode::REPLACE, self.window, k.type_list, AtomEnum::ATOM, &atoms)?;
        self.c.set_selection_owner(self.window, k.selection, CURRENT_TIME)?;
        self.owned[2] = Some(Owned { types, time: Some(CURRENT_TIME) });
        self.dnd.outgoing = Some(Outgoing {
            actions,
            types: atoms,
            over: Over::Nothing,
            root: (0, 0),
            told: false,
            own: None,
            status: None,
            waiting: false,
            moved: false,
            released: false,
            dropped: false,
            since: Instant::now(),
        });
        self.dnd.icon = match icon {
            Some(icon) => self.make_icon(icon)?,
            None => None,
        };
        self.motion()
    }

    /// An icon's window, unmapped; None if it can't be shown (too large, or
    /// the display has no 32-bit visual or no SHAPE extension).
    fn make_icon(&mut self, icon: &CursorImage) -> Result<Option<Icon>> {
        let (w, h) = (icon.width, icon.height);
        let sized = (1..=MAX_ICON).contains(&w) && (1..=MAX_ICON).contains(&h) && icon.pixels.len() == (w * h * 4) as usize;
        if !sized || self.c.extension_information(shape::X11_EXTENSION_NAME)?.is_none() {
            return Ok(None);
        }
        let Some((visual, colormap)) = self.argb()? else { return Ok(None) };
        let Ok(image) =
            Image::new(w as u16, h as u16, ScanlinePad::Pad32, 32, BitsPerPixel::B32, ImageOrder::LsbFirst, Cow::Borrowed(&icon.pixels))
        else {
            return Ok(None);
        };
        let window = self.c.generate_id()?;
        let aux = CreateWindowAux::new().override_redirect(1).border_pixel(0).background_pixel(0).colormap(colormap);
        self.c.create_window(32, window, self.root, 0, 0, w as u16, h as u16, 0, WindowClass::INPUT_OUTPUT, visual, &aux)?;
        shape::rectangles(&self.c, SO::SET, SK::INPUT, ClipOrdering::UNSORTED, window, 0, 0, &[])?;
        let (kind, dnd) = (self.atoms.atom("_NET_WM_WINDOW_TYPE")?, self.atoms.atom("_NET_WM_WINDOW_TYPE_DND")?);
        self.c.change_property32(PropMode::REPLACE, window, kind, AtomEnum::ATOM, &[dnd])?;
        // The picture as the window's background, which the server keeps.
        let (pixmap, gc) = (self.c.generate_id()?, self.c.generate_id()?);
        self.c.create_pixmap(32, pixmap, window, w as u16, h as u16)?;
        self.c.create_gc(gc, pixmap, &CreateGCAux::new())?;
        image.put(&self.c, pixmap, gc, 0, 0)?;
        self.c.free_gc(gc)?;
        self.c.change_window_attributes(window, &ChangeWindowAttributesAux::new().background_pixmap(pixmap))?;
        self.c.free_pixmap(pixmap)?;
        // Within MAX_ICON, as the protocol keeps hotspots within pictures.
        let hotspot = (icon.hotspot_x.min(MAX_ICON) as i16, icon.hotspot_y.min(MAX_ICON) as i16);
        Ok(Some(Icon { window, hotspot, mapped: false }))
    }

    /// The screen's 32-bit TrueColor visual and a colormap for it.
    fn argb(&mut self) -> Result<Option<(Visualid, Colormap)>> {
        if self.dnd.argb.is_some() {
            return Ok(self.dnd.argb);
        }
        let screen = self.c.setup().roots.iter().find(|s| s.root == self.root);
        let depths = screen.into_iter().flat_map(|s| &s.allowed_depths).filter(|d| d.depth == 32);
        let Some(visual) = depths.flat_map(|d| &d.visuals).find(|v| v.class == VisualClass::TRUE_COLOR).map(|v| v.visual_id) else {
            return Ok(None);
        };
        let colormap = self.c.generate_id()?;
        self.c.create_colormap(ColormapAlloc::NONE, colormap, self.root, visual)?;
        self.dnd.argb = Some((visual, colormap));
        Ok(self.dnd.argb)
    }

    /// The icon at the pointer, on top.
    fn place_icon(&mut self, root: (i16, i16)) -> Result<()> {
        let Some(icon) = self.dnd.icon.as_mut() else { return Ok(()) };
        let at = (i32::from(root.0) - i32::from(icon.hotspot.0), i32::from(root.1) - i32::from(icon.hotspot.1));
        self.c.configure_window(icon.window, &ConfigureWindowAux::new().x(at.0).y(at.1).stack_mode(StackMode::ABOVE))?;
        if !icon.mapped {
            self.c.map_window(icon.window)?;
            icon.mapped = true;
        }
        Ok(())
    }

    fn drop_icon(&mut self) -> Result<()> {
        if let Some(icon) = self.dnd.icon.take() {
            self.c.destroy_window(icon.window)?;
        }
        Ok(())
    }

    /// Ends the session's drag: `DragDone` with the action, unless None (it
    /// ended in the session, which knows).
    fn end(&mut self, done: Option<u32>) -> Result<()> {
        self.dnd.outgoing = None;
        self.drop_icon()?;
        self.dragging.store(false, std::sync::atomic::Ordering::Release);
        if self.owned[2].take().is_some() {
            self.c.set_selection_owner(NONE, self.known.dnd.selection, CURRENT_TIME)?;
        }
        if let Some(action) = done {
            let _ = self.ui.send(UiEvent::DragDone { action });
        }
        Ok(())
    }

    /// Where the pointer is now: what the drag is over, and whether a
    /// button is still held.
    fn motion(&mut self) -> Result<()> {
        if self.dnd.outgoing.as_ref().is_none_or(|o| o.released) {
            return Ok(());
        }
        let Some(p) = self.c.query_pointer(self.root)?.reply().ok() else { return Ok(()) };
        let buttons = KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3 | KeyButMask::BUTTON4 | KeyButMask::BUTTON5;
        let held = u16::from(p.mask & buttons) != 0;
        self.place_icon((p.root_x, p.root_y))?;
        let over = self.under_pointer(p.child)?;
        self.move_to(over, (p.root_x, p.root_y))?;
        if !held {
            tracing::debug!("the session's drag's button is up: dropped");
            self.release()?;
        }
        Ok(())
    }

    /// The drag target under the pointer, looking down from `child` (the
    /// root's child under it).
    fn under_pointer(&mut self, child: Window) -> Result<Over> {
        let mut w = child;
        for _ in 0..MAX_DEPTH {
            if w == NONE {
                break;
            }
            if let Some(t) = self.dnd.target(w) {
                return Ok(Over::Own { window: t.window, xid: w });
            }
            let aware = self.c.get_property(false, w, self.known.dnd.aware, AtomEnum::ATOM, 0, 1)?.reply().ok();
            if let Some(version) = aware.and_then(|a| a.value32().and_then(|mut v| v.next())) {
                if version < OLDEST {
                    return Ok(Over::Nothing);
                }
                let deliver = self.proxy_of(w)?;
                return Ok(Over::Desktop { target: w, deliver, version: version.min(VERSION) });
            }
            w = self.c.query_pointer(w)?.reply().ok().map_or(NONE, |p| p.child);
        }
        Ok(Over::Nothing)
    }

    /// Where messages for `w` go: its proxy, if it names one that names
    /// itself (the protocol's check against a stale property), else it.
    fn proxy_of(&self, w: Window) -> Result<Window> {
        let read = |w: Window| -> Result<Option<Window>> {
            let p = self.c.get_property(false, w, self.known.dnd.proxy, AtomEnum::WINDOW, 0, 1)?.reply().ok();
            Ok(p.and_then(|p| p.value32().and_then(|mut v| v.next())))
        };
        Ok(match read(w)? {
            Some(p) if read(p)? == Some(p) => p,
            _ => w,
        })
    }

    fn move_to(&mut self, over: Over, root: (i16, i16)) -> Result<()> {
        let k = &self.known.dnd;
        let window = self.window;
        let Some(o) = self.dnd.outgoing.as_mut() else { return Ok(()) };
        o.root = root;
        o.since = Instant::now();
        if over != o.over {
            match o.over {
                Over::Own { window, .. } if o.told => {
                    let _ = self.ui.send(UiEvent::DragLeave { window });
                }
                Over::Desktop { target, deliver, .. } => {
                    self.c.send_event(
                        false,
                        deliver,
                        EventMask::NO_EVENT,
                        ClientMessageEvent::new(32, target, k.leave, [window, 0, 0, 0, 0]),
                    )?;
                }
                _ => {}
            }
            tracing::trace!(?over, "the session's drag moved over");
            (o.over, o.told, o.own, o.status, o.waiting, o.moved) = (over, false, None, None, false, false);
            if let Over::Desktop { target, deliver, version } = over {
                let more = u32::from(o.types.len() > 3);
                let first = |n: usize| o.types.get(n).copied().unwrap_or(NONE);
                let data = [window, (version << 24) | more, first(0), first(1), first(2)];
                self.c.send_event(false, deliver, EventMask::NO_EVENT, ClientMessageEvent::new(32, target, k.enter, data))?;
            }
        }
        match over {
            Over::Own { window, xid } => {
                let scale = self.dnd.target(xid).map_or(1.0, |t| t.scale);
                let local = self.c.translate_coordinates(self.root, xid, root.0, root.1)?.reply().ok();
                let (x, y) = local.map_or((0.0, 0.0), |l| (f64::from(l.dst_x) / scale, f64::from(l.dst_y) / scale));
                let o = self.dnd.outgoing.as_mut().expect("dragging");
                let (types, actions) = (Vec::new(), if o.told { 0 } else { o.actions });
                o.told = true;
                let _ = self.ui.send(UiEvent::DragOver { window, x, y, types, actions });
            }
            Over::Desktop { .. } => self.position()?,
            Over::Nothing => {}
        }
        Ok(())
    }

    /// The drag's position to the program under it, unless one waits for
    /// its answer (then after it).
    fn position(&mut self) -> Result<()> {
        let Some(o) = self.dnd.outgoing.as_mut() else { return Ok(()) };
        let Over::Desktop { target, deliver, .. } = o.over else { return Ok(()) };
        if o.waiting {
            o.moved = true;
            return Ok(());
        }
        (o.waiting, o.moved) = (true, false);
        let at = (u32::from(o.root.0 as u16) << 16) | u32::from(o.root.1 as u16);
        let data = [self.window, 0, at, CURRENT_TIME, self.known.dnd.action(o.actions)];
        self.c.send_event(false, deliver, EventMask::NO_EVENT, ClientMessageEvent::new(32, target, self.known.dnd.position, data))?;
        Ok(())
    }

    /// The program under the drag answered a position.
    fn status_from_target(&mut self, data: [u32; 5]) -> Result<()> {
        let k = &self.known.dnd;
        let Some(o) = self.dnd.outgoing.as_mut().filter(|o| matches!(o.over, Over::Desktop { target, .. } if target == data[0])) else {
            return Ok(());
        };
        o.waiting = false;
        o.status = (data[1] & 1 != 0).then(|| match k.bits(data[4]) {
            0 => COPY,
            bits => bits,
        });
        tracing::trace!(status = ?o.status, "a program answered the session's drag");
        if o.released && !o.dropped {
            return self.drop_or_leave();
        }
        if o.moved { self.position() } else { Ok(()) }
    }

    /// The button was let go: dropped (or ended), and then the pointer is
    /// the app's again.
    fn release(&mut self) -> Result<()> {
        self.drop_icon()?;
        self.drop_here()?;
        self.dragging.store(false, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    fn drop_here(&mut self) -> Result<()> {
        let Some(o) = self.dnd.outgoing.as_mut().filter(|o| !o.released) else { return Ok(()) };
        o.released = true;
        o.since = Instant::now();
        match o.over {
            Over::Nothing => self.end(Some(0)),
            // The session's own: dropped there, as its app answered.
            Over::Own { window, xid } => {
                let (told, own, root) = (o.told, o.own, o.root);
                let action = own.filter(|(accepted, _)| *accepted).map_or(0, |(_, a)| a);
                let scale = self.dnd.target(xid).map_or(1.0, |t| t.scale);
                let local = self.c.translate_coordinates(self.root, xid, root.0, root.1)?.reply().ok();
                let (x, y) = local.map_or((0.0, 0.0), |l| (f64::from(l.dst_x) / scale, f64::from(l.dst_y) / scale));
                if told {
                    let _ = self.ui.send(UiEvent::Drop { window, x, y, action });
                    self.end(None)
                } else {
                    self.end(Some(0))
                }
            }
            // Dropped once the program has answered the last position.
            Over::Desktop { .. } if o.waiting => Ok(()),
            Over::Desktop { .. } => self.drop_or_leave(),
        }
    }

    /// Let go over a program: dropped if it accepted, else left.
    fn drop_or_leave(&mut self) -> Result<()> {
        let window = self.window;
        let Some(o) = self.dnd.outgoing.as_mut() else { return Ok(()) };
        let Over::Desktop { target, deliver, .. } = o.over else { return Ok(()) };
        let k = &self.known.dnd;
        if o.status.is_some() {
            o.dropped = true;
            o.since = Instant::now();
            tracing::debug!(target, "the session's drag dropped on a program");
            let event = ClientMessageEvent::new(32, target, k.drop, [window, 0, CURRENT_TIME, 0, 0]);
            self.c.send_event(false, deliver, EventMask::NO_EVENT, event)?;
            Ok(())
        } else {
            let event = ClientMessageEvent::new(32, target, k.leave, [window, 0, 0, 0, 0]);
            self.c.send_event(false, deliver, EventMask::NO_EVENT, event)?;
            self.end(Some(0))
        }
    }

    /// The program the session's drag was dropped on is done with it.
    fn finished(&mut self, data: [u32; 5]) -> Result<()> {
        let Some(o) = self.dnd.outgoing.as_ref().filter(|o| o.dropped) else { return Ok(()) };
        let Over::Desktop { target, version, .. } = o.over else { return Ok(()) };
        if target != data[0] {
            return Ok(());
        }
        // Before version 5 a finish says nothing more: as the last answer.
        let taken = version < 5 || data[1] & 1 != 0;
        let action = match (taken, self.known.dnd.bits(data[2])) {
            (false, _) => 0,
            (true, 0) => o.status.unwrap_or(COPY),
            (true, bits) => bits,
        };
        tracing::debug!(action, "a program finished the session's drag");
        self.end(Some(action))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known() -> Known {
        let [aware, proxy, enter, position, status, leave, drop, finished, selection, type_list, copy, move_, ask] =
            std::array::from_fn(|k| 100 + k as Atom);
        Known { aware, proxy, enter, position, status, leave, drop, finished, selection, type_list, copy, move_, ask }
    }

    /// Every set of the session's actions asks for one XDND action, a copy
    /// first; every XDND action is read back as the session's, an unknown
    /// one as a copy.
    #[test]
    fn actions_map_both_ways() {
        let k = known();
        for bits in 0..8 {
            let asked = k.action(bits);
            let expected = match bits {
                0 => NONE,
                b if b & COPY != 0 => k.copy,
                b if b & MOVE != 0 => k.move_,
                _ => k.ask,
            };
            assert_eq!(asked, expected, "{bits:03b}");
            assert_eq!(k.bits(asked), bits.isolate_lowest_one(), "{bits:03b}");
        }
        assert_eq!(k.bits(999), COPY);
    }
}

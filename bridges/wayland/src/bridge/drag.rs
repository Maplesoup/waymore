//! Drag and drop between the bridge's Wayland clients and the session
//! (draft 33; docs/design/drag-and-drop.md). The driving viewer's device
//! runs every drag; the bridge maps it to `wl_data_device` both ways.
//!
//! - **A client's drag** (its `wl_data_device.start_drag` with a source)
//!   becomes its app's `StartDrag` with the source's types. The host's reads
//!   of the drag selection are written by the source into a pipe, as for
//!   the clipboard; `DragEnded` becomes the source's `dnd_drop_performed`,
//!   `action` and `dnd_finished` (or nothing: Smithay's own grab cancels
//!   the source when the session lets go of the button). Its icon surface's
//!   picture goes with it: clients usually draw the icon just after
//!   starting, so the start waits for the icon's first picture, up to
//!   [`ICON_WAIT`], and goes without one past that.
//! - **The session's drag over a bridged window** becomes a server-side
//!   drag into the bridge's seat: Smithay's drag grab with a source of the
//!   bridge's own ([`SessionSource`]) offering the drag's types. The
//!   client's `accept` and `set_actions` go back as `DragFeedback`, its
//!   `receive` reads the drag selection from the host, its `finish` becomes
//!   `FinishDrop`. It ends when the drag leaves the window (cancelled) or is
//!   dropped (a button let go).
//! - **A client's drag over a window of the bridge's** (the same app or
//!   another bridged one) can't be a second grab on the seat's pointer:
//!   Smithay's client grab is fed the motion and the drop, so the target
//!   reads straight from the source, and the target's chosen action is
//!   passed on as its feedback.
//!
//! Drags are seat 0's: a client's drag on a seat of its own isn't sent.

use std::{
    any::Any,
    collections::BTreeMap,
    os::fd::OwnedFd,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use pw_libap::Window as ApWindow;
use smithay::{
    backend::input::ButtonState,
    input::{
        Seat,
        dnd::{DnDGrab, DndAction, DndGrabHandler, DndTarget, GrabType, Source, SourceMetadata},
        pointer::{ButtonEvent, Focus, GrabStartData as PointerGrabStartData, MotionEvent},
    },
    reexports::{
        calloop::channel::{Event as ChannelEvent, Sender},
        wayland_server::{
            Resource,
            protocol::{
                wl_data_device_manager::DndAction as WlDndAction,
                wl_data_source::{self, WlDataSource},
                wl_surface::WlSurface,
            },
        },
    },
    utils::{IsAlive, Logical, Point, SERIAL_COUNTER, Serial},
    wayland::selection::data_device::{DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler, default_action_chooser},
    xwayland::{X11Surface, xwm::XwmDndSource},
};
use tracing::debug;

use super::{AppKey, Bridge, clipboard};

/// Reads of a drop's data waiting on the host at once; more get nothing.
const MAX_READS: usize = clipboard::MAX_PASTES;
/// The button a server-side drag says it started from (BTN_LEFT).
const BTN_LEFT: u32 = 0x110;
/// How long a client's drag waits for its icon's first picture: only drags
/// given an icon wait, and a client under load can take several frames to
/// draw it (50 ms lost GTK's icon under CI's load).
pub(super) const ICON_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

/// A client's drag, sent to the host as its app's.
struct Outgoing {
    client: AppKey,
    source: Dragged,
    /// Not yet sent: waiting for its icon's picture.
    waiting: Option<Waiting>,
}

/// What a client's drag is read from and told its outcome through.
enum Dragged {
    Wayland(WlDataSource),
    X11(Arc<XRelay>),
}

/// An X11 app's drag (Smithay's window manager's source), relayed. While
/// the device runs it (sent to the host, and not over one of the bridge's
/// windows) the app is told a target would take it, so it drops when its
/// button goes up, and the grab's own outcome (nothing took it here) is
/// withheld: the host's `DragEnded` is the outcome. Over a bridged window
/// the window's answers are the app's, as for any drag in the bridge.
pub(crate) struct XRelay {
    inner: XwmDndSource,
    events: std::sync::Mutex<Sender<(u32, SourceEvent)>>,
    host_runs: AtomicBool,
    /// The host's outcome was given.
    done: AtomicBool,
}

impl XRelay {
    fn withheld(&self) -> bool {
        self.host_runs.load(Ordering::Acquire) || self.done.load(Ordering::Acquire)
    }

    /// The device runs the drag: the app hears its drag is acceptable (as a
    /// move if it offers one), so its release drops.
    fn run_by_host(&self) {
        self.host_runs.store(true, Ordering::Release);
        let moves = Source::metadata(&self.inner).is_some_and(|m| m.dnd_actions.contains(&DndAction::Move));
        self.inner.choose_action(if moves { DndAction::Move } else { DndAction::Copy });
    }
}

/// A Wayland client's drag's source in the bridge's grab: its targets'
/// answers reach the bridge too (an X11 window's go to the source only).
struct Reporting<S> {
    inner: S,
    events: std::sync::Mutex<Sender<(u32, SourceEvent)>>,
}

impl<S: Source> IsAlive for Reporting<S> {
    fn alive(&self) -> bool {
        self.inner.alive()
    }
}

impl<S: Source> Source for Reporting<S> {
    fn is_client_local(&self, target: &dyn Any) -> bool {
        self.inner.is_client_local(target)
    }
    fn metadata(&self) -> Option<SourceMetadata> {
        self.inner.metadata()
    }
    fn accepted(&self, mime_type: Option<String>) {
        self.inner.accepted(mime_type);
    }
    fn choose_action(&self, action: DndAction) {
        self.inner.choose_action(action);
        if let Ok(events) = self.events.lock() {
            let _ = events.send((0, SourceEvent::TargetAction(action)));
        }
    }
    fn send(&self, mime_type: &str, fd: OwnedFd) {
        self.inner.send(mime_type, fd);
    }
    fn drop_performed(&self) {
        self.inner.drop_performed();
    }
    fn cancel(&self) {
        self.inner.cancel();
    }
    fn finished(&self) {
        self.inner.finished();
    }
}

/// The grab's view of an [`XRelay`].
struct XGrabSource(Arc<XRelay>);

impl IsAlive for XGrabSource {
    fn alive(&self) -> bool {
        self.0.inner.alive()
    }
}

impl Source for XGrabSource {
    /// Never: over another X11 window the window manager relays the drag
    /// (rather than leaving it to the two clients), so the bridge hears the
    /// target's answers.
    fn is_client_local(&self, _: &dyn Any) -> bool {
        false
    }
    fn metadata(&self) -> Option<SourceMetadata> {
        self.0.inner.metadata()
    }
    fn accepted(&self, mime_type: Option<String>) {
        self.0.inner.accepted(mime_type);
    }
    fn choose_action(&self, action: DndAction) {
        self.0.inner.choose_action(action);
        if let Ok(events) = self.0.events.lock() {
            let _ = events.send((0, SourceEvent::TargetAction(action)));
        }
    }
    fn send(&self, mime_type: &str, fd: OwnedFd) {
        self.0.inner.send(mime_type, fd);
    }
    fn drop_performed(&self) {
        if !self.0.withheld() {
            self.0.inner.drop_performed();
        }
    }
    fn cancel(&self) {
        if !self.0.withheld() {
            self.0.inner.cancel();
        }
    }
    fn finished(&self) {
        if !self.0.withheld() {
            self.0.inner.finished();
        }
    }
}

/// How long an X11 app's drag is looked at for its types and actions (they
/// come with its first XdndEnter and XdndPosition, once it sees the window
/// manager's drop proxy).
const X11_TYPES_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
const X11_TYPES_EVERY: std::time::Duration = std::time::Duration::from_millis(10);
/// How many of an X11 app's windows are held back while its drag starts
/// (GTK 4 maps two: its icon and a helper).
const X11_HELD: usize = 4;

/// A drag's start, held for its icon.
struct Waiting {
    window: ApWindow,
    types: Vec<String>,
    actions: u32,
    icon: Option<WlSurface>,
}

/// How a drag over one of the bridge's windows reaches its client.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Grab {
    /// Smithay's server-side drag, with the session's types.
    Server,
    /// The bridge's own client's drag (its grab, fed the motion).
    Client,
}

/// The session's drag over one of the bridge's windows.
struct Incoming {
    client: AppKey,
    window: ApWindow,
    grab: Grab,
    /// The first of the drag's types (what a client grab's target is
    /// reported to take), what the client accepted and the action it chose.
    first: Option<String>,
    accepted: Option<String>,
    action: u32,
    /// The drop happened (a server drag waits for the client's finish).
    dropped: bool,
}

/// The bridge's drags. Bound: one of each kind (the session runs one drag
/// at a time); reads by request, Bound: MAX_READS.
pub(super) struct Drags {
    outgoing: Option<Outgoing>,
    incoming: Option<Incoming>,
    /// The session's drags' sources tell the bridge here; each server drag
    /// is numbered, so a gone one's late word is dropped.
    events: Sender<(u32, SourceEvent)>,
    last_server: u32,
    /// A drop's reads of the host's drag selection, by request: the target
    /// client's pipe.
    reads: BTreeMap<u32, OwnedFd>,
    last_read: u32,
    /// The outgoing drag's icon surface's offset so far (surface-local).
    pub(super) icon_offset: (i32, i32),
    /// The latest X11 drag icon: never a window here, the icon of its app's
    /// drag.
    x_icon: Option<(X11Surface, WlSurface)>,
    /// The window the outgoing X11 drag started in.
    x_from: Option<X11Surface>,
    /// Bound: [`X11_HELD`]; past it, windows show as they would.
    /// Override-redirect windows of an X11 app whose drag is starting, one
    /// of which may be its icon.
    x_held: Vec<(X11Surface, WlSurface)>,
}

impl Drags {
    pub(super) fn new(events: Sender<(u32, SourceEvent)>) -> Drags {
        Drags {
            outgoing: None,
            incoming: None,
            events,
            last_server: 0,
            reads: BTreeMap::new(),
            last_read: 0,
            icon_offset: (0, 0),
            x_icon: None,
            x_from: None,
            x_held: Vec::with_capacity(X11_HELD),
        }
    }
}

/// What a client did with the session's drag (its offer of a
/// [`SessionSource`]).
#[derive(Debug)]
pub(super) enum SourceEvent {
    Accepted(Option<String>),
    Action(DndAction),
    Read(String, OwnedFd),
    Cancelled,
    Finished,
    /// A target's answer to a client's drag: an X11 window's (through the
    /// window manager) as a Wayland target's `action_choice`.
    TargetAction(DndAction),
}

/// The session's drag as a source in the bridge's seat: its types, and the
/// clients' answers passed to the bridge's loop.
struct SessionSource {
    drag: u32,
    metadata: SourceMetadata,
    events: std::sync::Mutex<Sender<(u32, SourceEvent)>>,
}

impl SessionSource {
    fn tell(&self, event: SourceEvent) {
        let _ = self.events.lock().unwrap_or_else(|e| e.into_inner()).send((self.drag, event));
    }
}

impl IsAlive for SessionSource {
    fn alive(&self) -> bool {
        true
    }
}

impl Source for SessionSource {
    fn metadata(&self) -> Option<SourceMetadata> {
        Some(self.metadata.clone())
    }

    fn accepted(&self, mime_type: Option<String>) {
        self.tell(SourceEvent::Accepted(mime_type));
    }

    /// A Wayland target's action comes as `DataDeviceHandler::action_choice`
    /// too; an X11 target's only here.
    fn choose_action(&self, action: DndAction) {
        self.tell(SourceEvent::Action(action));
    }

    fn send(&self, mime_type: &str, fd: OwnedFd) {
        self.tell(SourceEvent::Read(mime_type.to_owned(), fd));
    }

    fn drop_performed(&self) {}

    fn cancel(&self) {
        self.tell(SourceEvent::Cancelled);
    }

    fn finished(&self) {
        self.tell(SourceEvent::Finished);
    }
}

/// The protocol's action bits (copy 1, move 2, ask 4) as Smithay's actions.
fn actions<C: FromIterator<DndAction>>(bits: u32) -> C {
    [(1, DndAction::Copy), (2, DndAction::Move), (4, DndAction::Ask)].into_iter().filter(|(b, _)| bits & b != 0).map(|(_, a)| a).collect()
}

/// Smithay's actions as the protocol's bits.
fn action_bits(actions: &[DndAction]) -> u32 {
    actions
        .iter()
        .map(|a| match a {
            DndAction::Copy => 1,
            DndAction::Move => 2,
            DndAction::Ask => 4,
            DndAction::None => 0,
        })
        .fold(0, |a, b| a | b)
}

/// Wayland's actions are the protocol's bits (copy 1, move 2, ask 4).
fn bits(a: WlDndAction) -> u32 {
    a.bits() & pw_proto::records::DRAG_ACTIONS
}

impl Bridge {
    /// A client's window under (logical) `x`, `y` in an AP window: its
    /// surface and the location in the seat's space.
    fn drag_spot(&self, client: &AppKey, window: ApWindow, x: f64, y: f64) -> Option<(WlSurface, (f64, f64))> {
        self.by_ap(client, window).map(|w| (w.surface().clone(), (x + f64::from(w.origin.0), y + f64::from(w.origin.1))))
    }

    fn drag_pointer_motion(&mut self, to: Option<(WlSurface, (f64, f64))>) {
        let pointer = self.seat.get_pointer().expect("the seat has a pointer");
        let (serial, time) = (SERIAL_COUNTER.next_serial(), self.now());
        let location = to.as_ref().map_or((0.0, 0.0), |(_, l)| *l);
        let to = to.map(|(s, _)| (self.pointer_target(&s), (0.0, 0.0).into()));
        pointer.motion(self, to, &MotionEvent { location: location.into(), serial, time });
        pointer.frame(self);
    }

    /// The host's drag entered one of a client's windows.
    pub(super) fn drag_entered(&mut self, client: &AppKey, window: ApWindow, x: f64, y: f64, types: Vec<String>, actions: u32) {
        let Some(spot) = self.drag_spot(client, window, x, y) else { return };
        // Another window had it: it left (its DragLeft may come later, from its app's connection).
        if self.drag.incoming.as_ref().is_some_and(|i| i.grab == Grab::Server && (i.client != *client || i.window != window)) {
            self.end_server_drag();
        }
        let grab = if self.drag.outgoing.is_some() { Grab::Client } else { Grab::Server };
        // Over a bridged window, its answers are an X11 app's drag's.
        if let Some(Outgoing { source: Dragged::X11(relay), .. }) = &self.drag.outgoing {
            relay.host_runs.store(false, Ordering::Release);
        }
        debug!(?client, window, ?grab, ?types, actions, "the session's drag entered a window");
        if grab == Grab::Server && self.drag.incoming.is_none() {
            let pointer = self.seat.get_pointer().expect("the seat has a pointer");
            let start = PointerGrabStartData { focus: None, button: BTN_LEFT, location: spot.1.into() };
            self.drag.last_server = self.drag.last_server.wrapping_add(1);
            let source = SessionSource {
                drag: self.drag.last_server,
                metadata: SourceMetadata { mime_types: types.clone(), dnd_actions: self::actions(actions) },
                events: std::sync::Mutex::new(self.drag.events.clone()),
            };
            let grab = DnDGrab::new_pointer(&self.display_handle, start, source, self.seat.clone());
            pointer.set_grab(self, grab, SERIAL_COUNTER.next_serial(), Focus::Keep);
            debug_assert!(pointer.is_grabbed());
        }
        self.drag.incoming = Some(Incoming {
            client: client.clone(),
            window,
            grab,
            first: types.into_iter().next(),
            accepted: None,
            action: 0,
            dropped: false,
        });
        self.drag_pointer_motion(Some(spot));
    }

    pub(super) fn drag_motion(&mut self, client: &AppKey, window: ApWindow, x: f64, y: f64) {
        if self.drag.incoming.as_ref().is_some_and(|i| i.client == *client && i.window == window && !i.dropped) {
            let spot = self.drag_spot(client, window, x, y);
            self.drag_pointer_motion(spot);
        }
    }

    pub(super) fn drag_left(&mut self, client: &AppKey, window: ApWindow) {
        let Some(grab) = self.drag.incoming.as_ref().filter(|i| i.client == *client && i.window == window && !i.dropped).map(|i| i.grab)
        else {
            return;
        };
        match grab {
            Grab::Server => self.end_server_drag(),
            Grab::Client => {
                self.drag.incoming = None;
                self.drag_pointer_motion(None);
                if let Some(Outgoing { source: Dragged::X11(relay), .. }) = &self.drag.outgoing {
                    relay.run_by_host();
                }
            }
        }
    }

    /// Ends the server-side drag without a drop (the grab's end, unless a
    /// button let go, cancels): out of the window first.
    fn end_server_drag(&mut self) {
        self.drag.incoming = None;
        self.drag_pointer_motion(None);
        let pointer = self.seat.get_pointer().expect("the seat has a pointer");
        pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), self.now());
    }

    /// The drag was dropped on a client's window.
    pub(super) fn drag_dropped(&mut self, client: &AppKey, window: ApWindow, x: f64, y: f64) {
        let Some(grab) = self.drag.incoming.as_mut().filter(|i| i.client == *client && i.window == window && !i.dropped).map(|i| {
            i.dropped = true;
            i.grab
        }) else {
            // Not ours to take (no drag here that the bridge knows of).
            return self.finish_drop(client, window, 0);
        };
        debug!(?client, window, ?grab, "dropped on a window");
        let spot = self.drag_spot(client, window, x, y);
        self.drag_pointer_motion(spot);
        // Either grab drops when its button goes up (the server drag's held
        // none: letting go leaves none held). The client takes it or not
        // (a server drag's: the SessionSource's events).
        let pointer = self.seat.get_pointer().expect("the seat has a pointer");
        let (serial, time) = (SERIAL_COUNTER.next_serial(), self.now());
        let button = pointer.grab_start_data().map_or(BTN_LEFT, |d| d.button);
        pointer.button(self, &ButtonEvent { button, state: ButtonState::Released, serial, time });
        pointer.frame(self);
    }

    /// A client answered the session's drag (its SessionSource).
    pub(super) fn session_source_event(&mut self, drag: u32, event: SourceEvent) {
        if let SourceEvent::TargetAction(action) = event {
            let bits = action_bits(&[action]);
            if let Some(i) = self.drag.incoming.as_mut().filter(|i| i.grab == Grab::Client && !i.dropped && i.action != bits) {
                i.action = bits;
                i.accepted = if bits == 0 { None } else { i.first.clone() };
                self.drag_feedback();
            }
            return;
        }
        if drag != self.drag.last_server {
            return debug!(drag, ?event, "word of an earlier drag");
        }
        let server = |i: &Incoming| i.grab == Grab::Server;
        match event {
            SourceEvent::Accepted(mime) => {
                if let Some(i) = self.drag.incoming.as_mut().filter(|i| server(i) && !i.dropped) {
                    i.accepted = mime;
                    self.drag_feedback();
                }
            }
            SourceEvent::Action(action) => {
                let bits = action_bits(&[action]);
                if let Some(i) = self.drag.incoming.as_mut().filter(|i| server(i) && !i.dropped && i.action != bits) {
                    i.action = bits;
                    self.drag_feedback();
                }
            }
            // The client reads the drop: from the host's drag selection.
            SourceEvent::Read(mime, fd) => {
                let Some(client) = self.drag.incoming.as_ref().filter(|i| server(i) && i.dropped).map(|i| i.client.clone()) else {
                    return;
                };
                if self.drag.reads.len() >= MAX_READS {
                    return debug!("too many drop reads waiting on the host; this one gets nothing");
                }
                self.drag.last_read = self.drag.last_read.wrapping_add(1);
                let request = self.drag.last_read;
                self.drag.reads.insert(request, fd);
                if let Some(app) = self.apps.get_mut(&client)
                    && let Err(e) = app.conn.clipboard_read(request, pw_libap::Selection::Drag, &mime)
                {
                    debug!(?client, error = %e, "reading a drop");
                    self.drag.reads.remove(&request);
                }
            }
            // Dropped where the client took nothing (or it left first).
            SourceEvent::Cancelled => {
                if let Some(i) = self.drag.incoming.take_if(|i| server(i) && i.dropped) {
                    self.finish_drop(&i.client, i.window, 0);
                }
            }
            // Taken above.
            SourceEvent::TargetAction(_) => {}
            SourceEvent::Finished => {
                if let Some(i) = self.drag.incoming.take_if(|i| server(i) && i.dropped) {
                    self.finish_drop(&i.client, i.window, i.action);
                }
            }
        }
    }

    fn finish_drop(&mut self, client: &AppKey, window: ApWindow, action: u32) {
        debug!(?client, window, action, "a drop finished");
        if let Some(app) = self.apps.get_mut(client)
            && let Err(e) = app.conn.finish_drop(window, action)
        {
            debug!(?client, error = %e, "finishing a drop");
        }
    }

    /// Tells the host what the client under the drag would take.
    fn drag_feedback(&mut self) {
        let Some(i) = &self.drag.incoming else { return };
        let (client, window, accepted, action) = (i.client.clone(), i.window, i.accepted.clone(), i.action);
        if let Some(app) = self.apps.get_mut(&client)
            && let Err(e) = app.conn.drag_feedback(window, accepted.as_deref(), action)
        {
            debug!(?client, error = %e, "drag feedback");
        }
    }

    /// The host's drag of a client's data ended (0: cancelled or nothing taken).
    pub(super) fn drag_ended(&mut self, client: &AppKey, action: u32) {
        // Dropped on one of the bridge's own windows, the client's grab told it already.
        let Some(out) = self.drag.outgoing.take_if(|o| o.client == *client) else { return };
        match out.source {
            Dragged::Wayland(source) => {
                if action == 0 || !source.is_alive() || source.version() < wl_data_source::EVT_DND_FINISHED_SINCE {
                    return;
                }
                source.action(WlDndAction::from_bits_truncate(action));
                source.dnd_drop_performed();
                source.dnd_finished();
            }
            // The app's drop (its button let go, after this) is answered
            // with it.
            Dragged::X11(relay) => {
                relay.done.store(true, Ordering::Release);
                if action == 0 {
                    return relay.inner.cancel();
                }
                let chosen = if action & 2 != 0 { DndAction::Move } else { DndAction::Copy };
                relay.inner.choose_action(chosen);
                relay.inner.drop_performed();
                relay.inner.finished();
            }
        }
    }

    /// The host reads the client's drag: from its source, through a pipe.
    pub(super) fn read_drag_source(&mut self, client: &AppKey, request: u32, mime: String) {
        let source = self.drag.outgoing.as_ref().filter(|o| o.client == *client).map(|o| match &o.source {
            Dragged::Wayland(s) => Dragged::Wayland(s.clone()),
            Dragged::X11(r) => Dragged::X11(r.clone()),
        });
        self.read_for_host(Some(client.clone()), request, &mime, |fd| match source {
            Some(Dragged::Wayland(source)) if source.is_alive() => {
                source.send(mime.clone(), std::os::fd::AsFd::as_fd(&fd));
                true
            }
            Some(Dragged::X11(relay)) if relay.inner.alive() => {
                relay.inner.send(&mime, fd);
                true
            }
            _ => false,
        });
    }

    /// A drop's read answered by the host.
    pub(super) fn drag_contents(&mut self, request: u32, data: Option<Vec<u8>>) {
        match self.drag.reads.remove(&request) {
            Some(fd) => clipboard::write_in_background(fd, data),
            None => debug!(request, "a drop's contents for no read"),
        }
    }

    /// A client went: drags it was part of end.
    /// A surface's picture came: if it's the icon a drag waits for, it starts.
    pub(super) fn drag_icon_pictured(&mut self, surface: &WlSurface) {
        if self.drag.outgoing.as_ref().and_then(|o| o.waiting.as_ref()).is_some_and(|w| w.icon.as_ref() == Some(surface)) {
            self.send_drag_start();
        }
    }

    /// Sends the waiting drag's start, with its icon's picture if it has one.
    fn send_drag_start(&mut self) {
        let Some(o) = self.drag.outgoing.as_mut() else { return };
        let Some(w) = o.waiting.take() else { return };
        let client = o.client.clone();
        let icon = w.icon.as_ref().and_then(|i| self.icon_image(i));
        if let Some(app) = self.apps.get_mut(&client)
            && let Err(e) = app.conn.start_drag(w.window, w.types, w.actions, icon)
        {
            debug!(?client, error = %e, "starting a drag");
        }
    }

    /// A drag icon's picture, its hotspot where the pointer is: the
    /// surface's offset (from `attach` or `offset`) the other way.
    fn icon_image(&self, icon: &WlSurface) -> Option<pw_proto::common::CursorImage> {
        let picture = self.cursor_pictures.iter().rev().find(|(id, _)| *id == icon.id()).map(|(_, p)| p)?;
        let (dx, dy) = self.drag.icon_offset;
        let to_buffer = |v: i32, side: u32| ((f64::from((-v).max(0)) * picture.scale).round() as u32).min(side - 1);
        Some(pw_proto::common::CursorImage {
            width: picture.width,
            height: picture.height,
            scale: picture.scale,
            hotspot_x: to_buffer(dx, picture.width),
            hotspot_y: to_buffer(dy, picture.height),
            pixels: bytes::Bytes::from(picture.pixels.clone()),
        })
    }

    /// An X11 app's drag (XDND, through the window manager): the bridge's
    /// grab of the seat, and its app's drag at the host once its types are
    /// known.
    pub(crate) fn x11_drag_requested(&mut self, source: XwmDndSource, seat: Seat<Self>, serial: Serial, type_: GrabType) {
        let relay = Arc::new(XRelay {
            inner: source,
            events: std::sync::Mutex::new(self.drag.events.clone()),
            host_runs: AtomicBool::new(false),
            done: AtomicBool::new(false),
        });
        let dh = self.display_handle.clone();
        let start = seat.get_pointer().and_then(|p| p.grab_start_data());
        match type_ {
            GrabType::Pointer => {
                let (Some(pointer), Some(start)) = (seat.get_pointer(), start.clone()) else { return relay.inner.cancel() };
                pointer.set_grab(self, DnDGrab::new_pointer(&dh, start, XGrabSource(relay.clone()), seat.clone()), serial, Focus::Keep);
            }
            GrabType::Touch => {
                let Some(touch) = seat.get_touch() else { return relay.inner.cancel() };
                let Some(start) = touch.grab_start_data() else { return relay.inner.cancel() };
                touch.set_grab(self, DnDGrab::new_touch(&dh, start, XGrabSource(relay), seat.clone()), serial);
                return;
            }
        }
        if seat != self.seat {
            return;
        }
        let Some(surface) = start.and_then(|d| d.focus).and_then(|(f, _)| f.surface()) else { return };
        let Some((client, window)) = self.shown(&surface) else { return };
        self.drag.x_from = self.window_index(&surface).and_then(|i| match &self.windows[i].shell {
            super::Shell::X11(x, _) => Some(x.clone()),
            _ => None,
        });
        debug!(?client, window, "an X11 app started a drag");
        let waiting = Waiting { window, types: Vec::new(), actions: 0, icon: None };
        self.drag.outgoing = Some(Outgoing { client, source: Dragged::X11(relay), waiting: Some(waiting) });
        let started = std::time::Instant::now();
        let timer =
            self.handle.insert_source(smithay::reexports::calloop::timer::Timer::from_duration(X11_TYPES_EVERY), move |_, _, bridge| {
                use smithay::reexports::calloop::timer::TimeoutAction;
                let waited = started.elapsed();
                if bridge.x11_drag_types(waited) {
                    return TimeoutAction::Drop;
                }
                if waited <= X11_TYPES_WAIT {
                    return TimeoutAction::ToDuration(X11_TYPES_EVERY);
                }
                // No types: nothing to offer the host.
                debug!("an X11 app's drag gave no types");
                if let Some(o) = bridge.drag.outgoing.as_mut() {
                    o.waiting = None;
                }
                bridge.x11_release_held();
                TimeoutAction::Drop
            });
        if let Err(e) = timer {
            debug!(error = %e, "X11 drag timer");
        }
    }

    /// Sends the waiting X11 drag's start once its types are known, and its
    /// icon's picture (for up to [`ICON_WAIT`]); true when there's nothing
    /// more to wait for.
    fn x11_drag_types(&mut self, waited: std::time::Duration) -> bool {
        let Some(Outgoing { client, source: Dragged::X11(relay), waiting: Some(_) }) = &self.drag.outgoing else { return true };
        let (client, relay) = (client.0.clone(), relay.clone());
        let Some(metadata) = Source::metadata(&relay.inner) else { return true };
        // Types come with the app's XdndEnter, actions with its first XdndPosition.
        let types = clipboard::offerable(metadata.mime_types);
        if types.is_empty() || metadata.dnd_actions.is_empty() {
            return false;
        }
        // The app's icon: its own window, at the pointer less the hotspot.
        let pointer = self.x11_pointer();
        let under = |(x, _): &&(X11Surface, WlSurface)| pointer.is_some_and(|p| x.last_configure().contains(p));
        let mut icon = None;
        let candidate = self.drag.x_icon.as_ref().filter(|(x, _)| x.alive()).or_else(|| self.drag.x_held.iter().find(under));
        if let Some((x, surface)) = candidate.filter(|(_, s)| s.client().is_some_and(|c| c.id() == client)) {
            // Once it shows something: Xwayland commits a new window's
            // picture blank (all transparent) before the app paints it.
            let drawn = self
                .cursor_pictures
                .iter()
                .rev()
                .find(|(id, _)| *id == surface.id())
                .is_some_and(|(_, p)| p.pixels.iter().any(|&b| b != 0));
            if !drawn && waited < ICON_WAIT {
                return false;
            }
            let at = x.last_configure().loc;
            icon = pointer.map(|root| ((at.x - root.0, at.y - root.1), surface.clone()));
        }
        let Some(w) = self.drag.outgoing.as_mut().and_then(|o| o.waiting.as_mut()) else { return true };
        if let Some((offset, surface)) = icon {
            self.drag.icon_offset = offset;
            w.icon = Some(surface);
        }
        w.types = types;
        // XDND always allows copying.
        w.actions = action_bits(&metadata.dnd_actions) | 1;
        debug!(types = ?w.types, actions = w.actions, icon = w.icon.is_some(), "an X11 app's drag's types");
        relay.run_by_host();
        self.send_drag_start();
        self.x11_release_held();
        true
    }

    /// Where the pointer is on the X11 root, while an X11 app drags.
    fn x11_pointer(&self) -> Option<(i32, i32)> {
        let from = self.drag.x_from.as_ref()?.geometry().loc;
        let pointer = self.seat.get_pointer()?.current_location();
        // As the X server has it: whole pixels, the fraction dropped.
        Some((from.x + pointer.x.floor() as i32, from.y + pointer.y.floor() as i32))
    }

    /// Holds an X11 window back while its app's drag starts, if it may be
    /// the drag's icon (one typed so, _NET_WM_WINDOW_TYPE_DND, is): an
    /// override-redirect window, which GTK 4 makes untyped and moves under
    /// the pointer only after mapping (where it is: `last_configure`, which
    /// Smithay keeps for such windows, not `geometry`). Decided when the drag's types come
    /// ([`Self::x11_release_held`]). True when it's held.
    pub(crate) fn x11_hold(&mut self, window: &X11Surface, surface: &WlSurface) -> bool {
        if window.window_type() == Some(smithay::xwayland::xwm::WmWindowType::Dnd) {
            self.drag.x_icon = Some((window.clone(), surface.clone()));
            return true;
        }
        let client = surface.client().map(|c| c.id());
        let starting = self
            .drag
            .outgoing
            .as_ref()
            .is_some_and(|o| Some(&o.client.0) == client.as_ref() && o.waiting.is_some() && matches!(o.source, Dragged::X11(_)));
        if !starting || !window.is_override_redirect() || self.drag.x_held.len() >= X11_HELD {
            return false;
        }
        self.drag.x_held.push((window.clone(), surface.clone()));
        true
    }

    /// An X11 window went: as a drag's icon too.
    pub(crate) fn x11_icon_gone(&mut self, window: &X11Surface) {
        self.drag.x_icon.take_if(|(x, _)| x == window);
        self.drag.x_held.retain(|(x, _)| x != window);
    }

    /// Whether a surface's pictures are kept as a drag icon's may be.
    pub(crate) fn x11_icon_surface(&self, surface: &WlSurface) -> bool {
        self.drag.x_icon.iter().chain(&self.drag.x_held).any(|(_, s)| s == surface)
    }

    /// The held X11 windows: the one under the pointer is the drag's icon;
    /// the others are windows after all.
    fn x11_release_held(&mut self) {
        let pointer = self.x11_pointer();
        while let Some((x, surface)) = self.drag.x_held.pop() {
            if pointer.is_some_and(|p| x.last_configure().contains(p)) && !self.drag.x_icon.as_ref().is_some_and(|(i, _)| i.alive()) {
                self.drag.x_icon = Some((x, surface));
            } else if x.alive() {
                self.x11_associated(x, surface);
            }
        }
    }

    pub(super) fn drag_client_gone(&mut self, client: &smithay::reexports::wayland_server::backend::ClientId) {
        self.drag.outgoing.take_if(|o| o.client.0 == *client);
        if self.drag.incoming.as_ref().is_some_and(|i| i.client.0 == *client) {
            match self.drag.incoming.as_ref().map(|i| i.grab) {
                Some(Grab::Server) => self.end_server_drag(),
                _ => self.drag.incoming = None,
            }
        }
    }
}

impl DataDeviceHandler for Bridge {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device_state
    }

    /// Every target's `set_actions` comes here (server and client grabs):
    /// the action is the client's feedback.
    fn action_choice(&mut self, available: WlDndAction, preferred: WlDndAction) -> WlDndAction {
        let chosen = default_action_chooser(available, preferred);
        debug!(?available, ?preferred, ?chosen, "a drop target chose an action");
        if let Some(i) = self.drag.incoming.as_mut().filter(|i| !i.dropped) {
            i.action = bits(chosen);
            // A client grab's target says only its action: it takes the drag's first type.
            if i.grab == Grab::Client {
                i.accepted = if chosen.is_empty() { None } else { i.first.clone() };
            }
            self.drag_feedback();
        }
        chosen
    }
}

impl WaylandDndGrabHandler for Bridge {
    /// A client's drag from its window: the bridge's grab of the seat (as
    /// any compositor's), and its app's drag at the host.
    fn dnd_requested<S: Source>(&mut self, source: S, icon: Option<WlSurface>, seat: Seat<Self>, serial: Serial, type_: GrabType) {
        // Smithay's source for a client's wl_data_source; another kind (a
        // drag with no source) stays inside its client, which handles it.
        let data_source = (&source as &dyn Any).downcast_ref::<WlDataSource>().cloned();
        let source = Reporting { inner: source, events: std::sync::Mutex::new(self.drag.events.clone()) };
        let (dh, start) = (self.display_handle.clone(), seat.get_pointer().and_then(|p| p.grab_start_data()));
        match type_ {
            GrabType::Pointer => {
                let (Some(pointer), Some(start)) = (seat.get_pointer(), start.clone()) else { return source.cancel() };
                pointer.set_grab(self, DnDGrab::new_pointer(&dh, start, source, seat.clone()), serial, Focus::Keep);
            }
            GrabType::Touch => {
                let Some(touch) = seat.get_touch() else { return source.cancel() };
                let Some(start) = touch.grab_start_data() else { return source.cancel() };
                touch.set_grab(self, DnDGrab::new_touch(&dh, start, source, seat.clone()), serial);
                return;
            }
        }
        let Some(source) = data_source.filter(|_| seat == self.seat) else { return };
        let Some((client, window)) = start.and_then(|d| d.focus).and_then(|(f, _)| f.surface()).and_then(|s| self.shown(&s)) else {
            return;
        };
        let Some((types, actions)) = Source::metadata(&source).map(|m| (m.mime_types, action_bits(&m.dnd_actions))) else { return };
        let types = clipboard::offerable(types);
        if types.is_empty() {
            return;
        }
        debug!(?client, ?types, actions, icon = icon.is_some(), "a client started a drag");
        let waiting = Waiting { window, types, actions, icon: icon.clone() };
        self.drag.outgoing = Some(Outgoing { client, source: Dragged::Wayland(source.clone()), waiting: Some(waiting) });
        self.drag.icon_offset = (0, 0);
        let pictured = icon.as_ref().is_some_and(|i| self.cursor_pictures.iter().any(|(id, _)| *id == i.id()));
        if icon.is_none() || pictured {
            return self.send_drag_start();
        }
        // This drag's, if it's still waiting: not a later one's (an X11
        // app's, waiting for its types).
        let timer = self.handle.insert_source(smithay::reexports::calloop::timer::Timer::from_duration(ICON_WAIT), move |_, _, bridge| {
            if matches!(&bridge.drag.outgoing, Some(Outgoing { source: Dragged::Wayland(s), .. }) if *s == source) {
                bridge.send_drag_start();
            }
            smithay::reexports::calloop::timer::TimeoutAction::Drop
        });
        if let Err(e) = timer {
            debug!(error = %e, "drag icon timer");
            self.send_drag_start();
        }
    }
}

impl DndGrabHandler for Bridge {
    /// A grab dropped. A client's (on a bridged window: the session's drop
    /// fed it): the target read from the source itself; the session hears
    /// the target is done. A server drag's outcome comes from its source.
    fn dropped(&mut self, _target: Option<DndTarget<'_, Self>>, validated: bool, _seat: Seat<Self>, _: Point<f64, Logical>) {
        debug!(validated, incoming = self.drag.incoming.is_some(), "a drag dropped");
        let Some(i) = self.drag.incoming.take_if(|i| i.grab == Grab::Client && i.dropped) else { return };
        self.drag.outgoing = None;
        self.finish_drop(&i.client, i.window, if validated { i.action } else { 0 });
    }
}

/// The session's drags' sources' words reach the bridge's loop.
pub(super) fn on_source_event(event: ChannelEvent<(u32, SourceEvent)>, bridge: &mut Bridge) {
    if let ChannelEvent::Msg((drag, event)) = event {
        bridge.session_source_event(drag, event);
    }
}

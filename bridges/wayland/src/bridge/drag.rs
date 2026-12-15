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

use std::{any::Any, collections::BTreeMap, os::fd::OwnedFd};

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
    source: WlDataSource,
    /// Not yet sent: waiting for its icon's picture.
    waiting: Option<Waiting>,
}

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
}

impl Drags {
    pub(super) fn new(events: Sender<(u32, SourceEvent)>) -> Drags {
        Drags { outgoing: None, incoming: None, events, last_server: 0, reads: BTreeMap::new(), last_read: 0, icon_offset: (0, 0) }
    }
}

/// What a client did with the session's drag (its offer of a
/// [`SessionSource`]).
#[derive(Debug)]
pub(super) enum SourceEvent {
    Accepted(Option<String>),
    Read(String, OwnedFd),
    Cancelled,
    Finished,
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

    /// The action comes as `DataDeviceHandler::action_choice` too, for
    /// every grab: taken there.
    fn choose_action(&self, _: DndAction) {}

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
        pointer.motion(self, to.map(|(s, _)| (s, (0.0, 0.0).into())), &MotionEvent { location: location.into(), serial, time });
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
        let Some(out) = self.drag.outgoing.take_if(|o| o.client == *client) else { return };
        // Dropped on one of the bridge's own windows, the client's grab told it already.
        if action == 0 || !out.source.is_alive() || out.source.version() < wl_data_source::EVT_DND_FINISHED_SINCE {
            return;
        }
        out.source.action(WlDndAction::from_bits_truncate(action));
        out.source.dnd_drop_performed();
        out.source.dnd_finished();
    }

    /// The host reads the client's drag: from its source, through a pipe.
    pub(super) fn read_drag_source(&mut self, client: &AppKey, request: u32, mime: String) {
        let source = self.drag.outgoing.as_ref().filter(|o| o.client == *client && o.source.is_alive()).map(|o| o.source.clone());
        self.read_for_host(Some(client.clone()), request, &mime, |fd| match source {
            Some(source) => {
                source.send(mime.clone(), std::os::fd::AsFd::as_fd(&fd));
                true
            }
            None => false,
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
        let Some((client, window)) = start.and_then(|d| d.focus).and_then(|(s, _)| self.shown(&s)) else { return };
        let Some((types, actions)) = Source::metadata(&source).map(|m| (m.mime_types, action_bits(&m.dnd_actions))) else { return };
        let types = clipboard::offerable(types);
        if types.is_empty() {
            return;
        }
        debug!(?client, ?types, actions, icon = icon.is_some(), "a client started a drag");
        let waiting = Waiting { window, types, actions, icon: icon.clone() };
        self.drag.outgoing = Some(Outgoing { client, source, waiting: Some(waiting) });
        self.drag.icon_offset = (0, 0);
        let pictured = icon.as_ref().is_some_and(|i| self.cursor_pictures.iter().any(|(id, _)| *id == i.id()));
        if icon.is_none() || pictured {
            return self.send_drag_start();
        }
        let timer = self.handle.insert_source(smithay::reexports::calloop::timer::Timer::from_duration(ICON_WAIT), |_, _, bridge| {
            bridge.send_drag_start();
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

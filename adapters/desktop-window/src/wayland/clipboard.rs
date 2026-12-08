//! The session's clipboard and primary selection on the Wayland desktop,
//! both ways (decision 27: the driving viewer's device is a party to the
//! session's broker).
//!
//! - **Session to desktop.** The session's selection changed: the viewer
//!   offers its types as its own selection. Wayland lets a client set the
//!   selection only while it has the keyboard, with a recent serial, so a
//!   change while another program has it waits for the viewer's next focus
//!   (copying in a remote app happens in the viewer anyway). A desktop
//!   program pasting asks the host; the answer is written to its pipe on a
//!   thread.
//! - **Desktop to session.** The desktop's selection (sent to the viewer
//!   when it has the keyboard) is offered to the host; types the host asks
//!   for are read from the desktop on a thread. The viewer's own selection
//!   coming back as an offer is ignored, so nothing echoes.
//! - **Drags (draft 33).** A session app's drag becomes the viewer's own
//!   drag from that window (a `wl_data_source` with its types; a desktop
//!   program reading one asks the host, selection drag). Its end outside the
//!   session becomes `DragDone`. A drag over one of the viewer's windows,
//!   from anywhere, becomes `DragOver`, `DragLeave` and `Drop`; the types
//!   come only with a desktop program's drag (the session's own is the
//!   session's already). The target app's answer sets the offer's accepted
//!   type and action; a desktop drag dropped into the session is read from
//!   the offer when the host asks, and finished when the app has.

use std::{
    collections::BTreeMap,
    io::{Read, Write},
};

use super::State;
use pw_proto::common::Selection;
use pw_viewer_sdk::UiEvent;
use smithay_client_toolkit::{
    data_device_manager::{
        DataDeviceManagerState, ReadPipe, WritePipe,
        data_device::{DataDevice, DataDeviceHandler},
        data_offer::{DataOfferHandler, DragOffer},
        data_source::{CopyPasteSource, DataSourceHandler, DragSource},
    },
    primary_selection::{
        PrimarySelectionManagerState,
        device::{PrimarySelectionDevice, PrimarySelectionDeviceHandler},
        selection::{PrimarySelectionSource, PrimarySelectionSourceHandler},
    },
    reexports::{
        client::{
            Connection, QueueHandle,
            globals::GlobalList,
            protocol::{
                wl_data_device::WlDataDevice, wl_data_device_manager::DndAction, wl_data_source::WlDataSource, wl_seat::WlSeat, wl_shm,
                wl_surface::WlSurface,
            },
        },
        protocols::wp::{
            primary_selection::zv1::client::{
                zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1,
            },
            viewporter::client::wp_viewport::WpViewport,
        },
    },
    shm::slot::Buffer,
};

/// Desktop pastes waiting on the host at once; more get nothing.
const MAX_PASTES: usize = 64;
/// The most bytes read from the desktop for one type (the host keeps no more).
const MAX_BYTES: usize = 16 << 20;

/// The desktop's data devices, and what's waiting on them.
#[derive(Default)]
pub struct Clipboard {
    manager: Option<DataDeviceManagerState>,
    device: Option<DataDevice>,
    primary_manager: Option<PrimarySelectionManagerState>,
    primary_device: Option<PrimarySelectionDevice>,
    /// The session's selections as this viewer's own on the desktop.
    source: Option<CopyPasteSource>,
    primary_source: Option<PrimarySelectionSource>,
    /// The session's selections waiting for the keyboard (by
    /// [`index`]): their types.
    waiting: [Option<Vec<String>>; 2],
    /// Desktop pastes waiting on the host, by request (Bound: MAX_PASTES).
    pastes: BTreeMap<u32, WritePipe>,
    last_paste: u32,
    /// The session's drag as this viewer's own, and the action the desktop
    /// last chose for it.
    drag_source: Option<DragSource>,
    drag_action: u32,
    /// The session drag's icon: its surface and picture, kept while it runs.
    drag_icon: Option<(WlSurface, Option<WpViewport>, Buffer)>,
    /// A drag over one of the viewer's windows (the window, the offer), and
    /// one dropped into the session waiting for the app to finish with it.
    drag_target: Option<(pw_proto::vp::WindowId, DragOffer)>,
    dropped: Option<DragOffer>,
}

/// Wayland's drag actions are the protocol's bits: copy 1, move 2, ask 4.
fn bits(a: DndAction) -> u32 {
    a.bits() & pw_proto::records::DRAG_ACTIONS
}

/// The clipboard's or primary selection's slot; None for a drag's (draft
/// 33), which the session never offers as a selection.
fn index(selection: Selection) -> Option<usize> {
    match selection {
        Selection::Clipboard => Some(0),
        Selection::Primary => Some(1),
        Selection::Drag => None,
    }
}

impl Clipboard {
    pub fn bind(globals: &GlobalList, qh: &QueueHandle<State>) -> Clipboard {
        Clipboard {
            manager: DataDeviceManagerState::bind(globals, qh).ok(),
            primary_manager: PrimarySelectionManagerState::bind(globals, qh).ok(),
            ..Default::default()
        }
    }

    /// The seat's devices (once it's known).
    pub fn seat(&mut self, qh: &QueueHandle<State>, seat: &WlSeat) {
        if self.device.is_none() {
            self.device = self.manager.as_ref().map(|m| m.get_data_device(qh, seat));
        }
        if self.primary_device.is_none() {
            self.primary_device = self.primary_manager.as_ref().map(|m| m.get_selection_device(qh, seat));
        }
    }
}

impl State {
    /// The session's selection changed: the viewer's own on the desktop, now
    /// if it has the keyboard, else when it next does.
    pub(super) fn session_selection(&mut self, selection: Selection, types: Vec<String>) {
        let Some(i) = index(selection) else { return };
        self.clipboard.waiting[i] = Some(types);
        if self.keyboard_focus.is_some() {
            self.set_waiting_selections();
        }
    }

    /// Sets the session's selections that were waiting (the viewer has the keyboard).
    pub(super) fn set_waiting_selections(&mut self) {
        let serial = self.input_serial;
        let qh = self.qh.clone();
        let c = &mut self.clipboard;
        if let Some(types) = c.waiting[0].take()
            && let (Some(manager), Some(device)) = (&c.manager, &c.device)
        {
            if types.is_empty() {
                c.source = None;
                device.unset_selection(serial);
            } else {
                let source = manager.create_copy_paste_source(&qh, types);
                source.set_selection(device, serial);
                c.source = Some(source);
            }
        }
        if let Some(types) = c.waiting[1].take()
            && let (Some(manager), Some(device)) = (&c.primary_manager, &c.primary_device)
        {
            if types.is_empty() {
                c.primary_source = None;
                device.unset_selection(serial);
            } else {
                let source = manager.create_selection_source(&qh, types);
                source.set_selection(device, serial);
                c.primary_source = Some(source);
            }
        }
    }

    /// The host wants a type the desktop offered: read it on a thread.
    pub(super) fn read_desktop_selection(&mut self, request: u32, selection: Selection, mime: String) {
        let c = &self.clipboard;
        let pipe: Option<ReadPipe> = match selection {
            Selection::Clipboard => c.device.as_ref().and_then(|d| d.data().selection_offer()).and_then(|o| o.receive(mime).ok()),
            Selection::Primary => c.primary_device.as_ref().and_then(|d| d.data().selection_offer()).and_then(|o| o.receive(mime).ok()),
            // A desktop drag dropped into the session.
            Selection::Drag => c.dropped.as_ref().and_then(|o| o.receive(mime).ok()),
        };
        let Some(pipe) = pipe else {
            let _ = self.ui.send(UiEvent::ClipboardData { request, data: None });
            return;
        };
        let ui = self.ui.clone();
        let spawned = std::thread::Builder::new().name("copy".into()).spawn(move || {
            let mut data = Vec::new();
            let read = pipe.take(MAX_BYTES as u64 + 1).read_to_end(&mut data).is_ok() && data.len() <= MAX_BYTES;
            let _ = ui.send(UiEvent::ClipboardData { request, data: read.then(|| bytes::Bytes::from(data)) });
        });
        if spawned.is_err() {
            let _ = self.ui.send(UiEvent::ClipboardData { request, data: None });
        }
    }

    /// The host's answer to a desktop program's paste: written on a thread.
    pub(super) fn paste_contents(&mut self, request: u32, data: Option<Vec<u8>>) {
        let Some(mut pipe) = self.clipboard.pastes.remove(&request) else { return };
        let Some(data) = data else { return };
        let _ = std::thread::Builder::new().name("paste".into()).spawn(move || {
            if let Err(e) = pipe.write_all(&data) {
                tracing::debug!(error = %e, "a program stopped reading a paste");
            }
        });
    }

    /// A desktop program pastes the session's selection: ask the host.
    fn desktop_paste(&mut self, selection: Selection, mime: String, pipe: WritePipe) {
        let c = &mut self.clipboard;
        if c.pastes.len() >= MAX_PASTES {
            return tracing::warn!("too many pastes waiting on the host; this one gets nothing");
        }
        c.last_paste = c.last_paste.wrapping_add(1);
        c.pastes.insert(c.last_paste, pipe);
        let _ = self.ui.send(UiEvent::ClipboardRead { request: c.last_paste, selection, mime });
    }

    /// The desktop's selection, offered to the session (unless it's ours).
    fn desktop_selection(&mut self, selection: Selection) {
        let c = &self.clipboard;
        let (ours, types) = match selection {
            Selection::Clipboard => (
                c.source.is_some(),
                c.device.as_ref().and_then(|d| d.data().selection_offer()).map(|o| o.with_mime_types(<[String]>::to_vec)),
            ),
            Selection::Primary => (
                c.primary_source.is_some(),
                c.primary_device.as_ref().and_then(|d| d.data().selection_offer()).map(|o| o.with_mime_types(<[String]>::to_vec)),
            ),
            Selection::Drag => return,
        };
        // Ours coming back, or cleared (the session keeps what it has).
        if ours {
            return;
        }
        if let Some(types) = types.filter(|t| !t.is_empty()) {
            tracing::debug!(?selection, ?types, "the desktop's selection, offered to the session");
            let _ = self.ui.send(UiEvent::ClipboardOffer { selection, types });
        }
    }
}

impl State {
    /// A session app started a drag in `window`: the viewer's own, from it.
    pub(super) fn start_session_drag(
        &mut self,
        window: pw_proto::vp::WindowId,
        types: Vec<String>,
        actions: u32,
        icon: Option<pw_proto::common::CursorImage>,
    ) {
        let surface = self.natives.get(&window).map(|n| n.surface().clone());
        let icon = icon.and_then(|i| self.drag_icon(&i));
        let c = &mut self.clipboard;
        let (Some(manager), Some(device), Some(surface)) = (c.manager.as_ref(), c.device.as_ref(), surface) else {
            let _ = self.ui.send(UiEvent::DragDone { action: 0 });
            return;
        };
        let source = manager.create_drag_and_drop_source(&self.qh, types, DndAction::from_bits_truncate(actions));
        source.start_drag(device, &surface, icon.as_ref().map(|(s, _, _)| s), self.input_serial);
        // The icon's picture, committed now it has its role.
        if let Some((s, _, _)) = &icon {
            s.commit();
        }
        c.drag_source = Some(source);
        c.drag_action = 0;
        c.drag_icon = icon;
    }

    /// The session's drag ended on the desktop: its icon goes.
    fn end_drag_icon(&mut self) {
        if let Some((surface, viewport, _)) = self.clipboard.drag_icon.take() {
            if let Some(v) = viewport {
                v.destroy();
            }
            surface.destroy();
        }
    }

    /// A surface showing a drag icon (premultiplied BGRA, wl_shm's ARGB8888
    /// as is), placed so the pointer is at its hotspot; not yet committed.
    fn drag_icon(&mut self, image: &pw_proto::common::CursorImage) -> Option<(WlSurface, Option<WpViewport>, Buffer)> {
        let (w, h) = (i32::try_from(image.width).ok()?, i32::try_from(image.height).ok()?);
        if image.pixels.len() != (image.width as usize) * (image.height as usize) * 4 {
            return None;
        }
        let surface = self.compositor.create_surface(&self.qh);
        let viewport = self.viewporter.as_ref().map(|(v, _)| v.get_viewport(&surface, &self.qh, ()));
        let (buffer, canvas) = self.pool.create_buffer(w, h, w * 4, wl_shm::Format::Argb8888).ok()?;
        canvas.copy_from_slice(&image.pixels);
        let logical = |v: u32| ((f64::from(v) / image.scale).round() as i32).max(1);
        // Without a viewport the icon is shown a buffer pixel a pixel.
        let at = |v: u32| if viewport.is_some() { (f64::from(v) / image.scale).round() as i32 } else { v as i32 };
        if let Some(v) = &viewport {
            v.set_destination(logical(image.width), logical(image.height));
        }
        if smithay_client_toolkit::reexports::client::Proxy::version(&surface) >= 5 {
            surface.offset(-at(image.hotspot_x), -at(image.hotspot_y));
        }
        surface.damage_buffer(0, 0, w, h);
        buffer.attach_to(&surface).ok()?;
        Some((surface, viewport, buffer))
    }

    /// The app under a drag answered, or (`finished`) the app a desktop drag
    /// was dropped on is done with it.
    pub(super) fn drag_status(&mut self, window: pw_proto::vp::WindowId, accepted: bool, action: u32, finished: bool) {
        let c = &mut self.clipboard;
        if finished {
            if let Some(offer) = c.dropped.take()
                && accepted
            {
                offer.finish();
            }
            return;
        }
        let Some((_, offer)) = c.drag_target.as_ref().filter(|(w, _)| *w == window) else { return };
        // Any type the offer has: the app reads what it wants through the session.
        let accept = accepted.then(|| offer.with_mime_types(|t| t.first().cloned())).flatten();
        offer.accept_mime_type(offer.serial, accept);
        let a = DndAction::from_bits_truncate(if accepted { action } else { 0 });
        offer.set_actions(a, a);
    }

    fn drag_offer(&self) -> Option<DragOffer> {
        self.clipboard.device.as_ref().and_then(|d| d.data().drag_offer())
    }
}

impl DataDeviceHandler for State {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataDevice,
        x: f64,
        y: f64,
        surface: &smithay_client_toolkit::reexports::client::protocol::wl_surface::WlSurface,
    ) {
        let (Some(window), Some(offer)) = (self.by_surface(surface), self.drag_offer()) else { return };
        // The session's own drag is the session's already: no types.
        let types = if self.clipboard.drag_source.is_some() { Vec::new() } else { offer.with_mime_types(<[String]>::to_vec) };
        let actions = bits(offer.source_actions);
        self.clipboard.drag_target = Some((window, offer));
        let _ = self.ui.send(UiEvent::DragOver { window, x, y, types, actions });
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {
        if let Some((window, _)) = self.clipboard.drag_target.take() {
            let _ = self.ui.send(UiEvent::DragLeave { window });
        }
    }

    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice, x: f64, y: f64) {
        if let Some((window, _)) = self.clipboard.drag_target {
            let _ = self.ui.send(UiEvent::DragOver { window, x, y, types: Vec::new(), actions: 0 });
        }
    }

    fn drop_performed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {
        let Some((window, _)) = self.clipboard.drag_target.take() else { return };
        let Some(offer) = self.drag_offer() else { return };
        let (x, y, action) = (offer.x, offer.y, bits(offer.selected_action));
        let _ = self.ui.send(UiEvent::Drop { window, x, y, action });
        if self.clipboard.drag_source.is_some() {
            // The session's own drag: its data goes through the session, so
            // the desktop's offer is done with now.
            if action != 0 {
                offer.finish();
            }
        } else {
            self.clipboard.dropped = Some(offer);
        }
    }

    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {
        self.desktop_selection(Selection::Clipboard);
    }
}

/// The offer's actions are read when they matter (enter, drop).
impl DataOfferHandler for State {
    fn source_actions(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &mut DragOffer, _: DndAction) {}
    fn selected_action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &mut DragOffer, _: DndAction) {}
}

impl DataSourceHandler for State {
    fn accept_mime(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, _: Option<String>) {}

    fn send_request(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource, mime: String, pipe: WritePipe) {
        let drag = self.clipboard.drag_source.as_ref().is_some_and(|s| s.inner() == source);
        self.desktop_paste(if drag { Selection::Drag } else { Selection::Clipboard }, mime, pipe);
    }

    /// Another program copied: the selection isn't ours any more. Or the
    /// session's drag was cancelled, or dropped where nothing took it.
    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if self.clipboard.source.as_ref().is_some_and(|s| s.inner() == source) {
            self.clipboard.source = None;
        }
        if self.clipboard.drag_source.as_ref().is_some_and(|s| s.inner() == source) {
            self.clipboard.drag_source = None;
            self.end_drag_icon();
            let _ = self.ui.send(UiEvent::DragDone { action: 0 });
        }
    }

    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}

    /// A desktop program took the session's drag.
    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if self.clipboard.drag_source.as_ref().is_some_and(|s| s.inner() == source) {
            self.clipboard.drag_source = None;
            self.end_drag_icon();
            let _ = self.ui.send(UiEvent::DragDone { action: self.clipboard.drag_action });
        }
    }

    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource, action: DndAction) {
        if self.clipboard.drag_source.as_ref().is_some_and(|s| s.inner() == source) {
            self.clipboard.drag_action = bits(action);
        }
    }
}

impl PrimarySelectionDeviceHandler for State {
    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &ZwpPrimarySelectionDeviceV1) {
        self.desktop_selection(Selection::Primary);
    }
}

impl PrimarySelectionSourceHandler for State {
    fn send_request(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &ZwpPrimarySelectionSourceV1, mime: String, pipe: WritePipe) {
        self.desktop_paste(Selection::Primary, mime, pipe);
    }

    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &ZwpPrimarySelectionSourceV1) {
        if self.clipboard.primary_source.as_ref().is_some_and(|s| s.inner() == source) {
            self.clipboard.primary_source = None;
        }
    }
}

smithay_client_toolkit::delegate_data_device!(State);
smithay_client_toolkit::delegate_primary_selection!(State);

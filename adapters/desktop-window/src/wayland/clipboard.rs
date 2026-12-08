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
        data_source::{CopyPasteSource, DataSourceHandler},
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
            protocol::{wl_data_device::WlDataDevice, wl_data_device_manager::DndAction, wl_data_source::WlDataSource, wl_seat::WlSeat},
        },
        protocols::wp::primary_selection::zv1::client::{
            zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1,
        },
    },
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
            // Drags from the desktop aren't carried yet: nothing to read.
            Selection::Drag => None,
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

impl DataDeviceHandler for State {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataDevice,
        _: f64,
        _: f64,
        _: &smithay_client_toolkit::reexports::client::protocol::wl_surface::WlSurface,
    ) {
    }
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}
    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice, _: f64, _: f64) {}
    fn drop_performed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}

    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {
        self.desktop_selection(Selection::Clipboard);
    }
}

/// Drag and drop isn't carried yet.
impl DataOfferHandler for State {
    fn source_actions(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &mut DragOffer, _: DndAction) {}
    fn selected_action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &mut DragOffer, _: DndAction) {}
}

impl DataSourceHandler for State {
    fn accept_mime(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, _: Option<String>) {}

    fn send_request(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, mime: String, pipe: WritePipe) {
        self.desktop_paste(Selection::Clipboard, mime, pipe);
    }

    /// Another program copied: the selection isn't ours any more.
    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if self.clipboard.source.as_ref().is_some_and(|s| s.inner() == source) {
            self.clipboard.source = None;
        }
    }

    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}
    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}
    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, _: DndAction) {}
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

//! winit's data transfer (winit-core 0.31: the clipboard and drag and drop)
//! on the session's broker (draft 33): MIME types are the transfer types;
//! the clipboard and an incoming drag are [`DataTransfer`]s fetched from the
//! session; an outgoing drag is the app's `StartDrag`, which the device
//! runs.
//!
//! - **Clipboard.** `set_clipboard` offers the app's types; the host's reads
//!   are answered from its [`DataTransferSend`]. `clipboard` is the
//!   session's latest copy (or the app's own), fetched through the session.
//!   The primary selection (winit's `PrimarySelectionExt`) likewise.
//! - **Incoming drags.** `DragEntered`, `DragPosition`, `DragLeft` and
//!   `DragDropped` from the host's; `set_valid_dnd_actions` is the app's
//!   feedback (taken as the offer's first type); a drop is finished when
//!   the fetches the app makes while handling `DragDropped` have come (or
//!   at once if it makes none).
//! - **Outgoing drags.** `start_drag` while a button is held; reads come
//!   from the app's data; `DragEnded` becomes `OutgoingDragDropped` or
//!   `OutgoingDragCanceled`.

use std::{collections::BTreeMap, fmt, io, ops::ControlFlow, sync::Arc};

use pw_libap::{Connection, Selection};
use winit_core::{
    data_transfer::{DataTransfer, DataTransferId, DataTransferSend, SendData, TransferType, TypeHint, TypedData},
    error::TransferError,
    event::WindowEvent,
    event_loop::{AsyncRequestSerial, DndAction},
    window::WindowId,
};

/// Fetches waiting on the host at once; past it, a fetch fails.
pub const MAX_FETCHES: usize = 64;

/// A MIME type: the session's transfer type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mime(pub String);

impl TransferType for Mime {
    fn hint(&self) -> Option<TypeHint> {
        let m = self.0.as_str();
        let ext = |m: &str| -> Option<&'static str> {
            match m.rsplit('/').next() {
                Some("png") => Some("png"),
                Some("jpeg") => Some("jpeg"),
                Some("gif") => Some("gif"),
                Some("webp") => Some("webp"),
                Some("svg+xml") => Some("svg"),
                Some("ogg") => Some("ogg"),
                Some("mpeg") => Some("mp3"),
                Some("wav") => Some("wav"),
                _ => None,
            }
        };
        if m == "text/plain" || m.starts_with("text/plain;") || m == "UTF8_STRING" || m == "STRING" || m == "TEXT" {
            Some(TypeHint::Plaintext)
        } else if m == "text/uri-list" {
            Some(TypeHint::UriList)
        } else if m == "text/html" || m.starts_with("text/html;") {
            Some(TypeHint::Html)
        } else if m == "text/rtf" || m == "application/rtf" {
            Some(TypeHint::Rtf)
        } else if m.starts_with("image/") {
            Some(TypeHint::Image { extension_hint: ext(m) })
        } else if m.starts_with("audio/") {
            Some(TypeHint::Audio { extension_hint: ext(m) })
        } else {
            None
        }
    }

    fn matches(&self, other: &dyn TransferType) -> bool {
        match other.cast_ref::<Mime>() {
            Some(m) => m == self,
            None => match (self.hint(), other.hint()) {
                (Some(a), Some(b)) => a.matches(&b),
                _ => false,
            },
        }
    }
}

/// The MIME types for an app's transfer type: its own if it's a [`Mime`],
/// else the usual ones for its hint.
fn mimes_for(ty: &dyn TransferType) -> Vec<String> {
    if let Some(m) = ty.cast_ref::<Mime>() {
        return vec![m.0.clone()];
    }
    match ty.hint() {
        Some(TypeHint::Plaintext) => vec!["text/plain;charset=utf-8".into(), "text/plain".into()],
        Some(TypeHint::UriList) => vec!["text/uri-list".into()],
        Some(TypeHint::Html) => vec!["text/html".into()],
        Some(TypeHint::Rtf) => vec!["text/rtf".into()],
        Some(TypeHint::Image { extension_hint }) => vec![format!("image/{}", extension_hint.unwrap_or("png"))],
        Some(TypeHint::Audio { extension_hint }) => vec![format!("audio/{}", extension_hint.unwrap_or("ogg"))],
        _ => Vec::new(),
    }
}

/// Every MIME type an app's data offers, in its order, without repeats.
pub fn offered(data: &dyn DataTransfer) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    data.for_each_available_type(&mut |ty| {
        for m in mimes_for(ty) {
            if !out.contains(&m) {
                out.push(m);
            }
        }
        ControlFlow::Continue(())
    });
    out
}

/// What the session offers: its types.
#[derive(Debug)]
struct Offer(Vec<Mime>);

impl DataTransfer for Offer {
    fn for_each_available_type<'this>(&'this self, func: &'_ mut dyn FnMut(&'this dyn TransferType) -> ControlFlow<()>) {
        let _ = self.0.iter().try_for_each(|m| func(m));
    }
}

/// Data fetched from the session.
#[derive(Debug)]
struct Received {
    mime: Mime,
    data: Vec<u8>,
}

impl TypedData for Received {
    fn type_(&self) -> &dyn TransferType {
        &self.mime
    }

    fn try_read(&self) -> Option<Box<dyn io::BufRead>> {
        Some(Box::new(io::Cursor::new(self.data.clone())))
    }

    fn try_as_uris(&self) -> io::Result<Vec<String>> {
        let text = std::str::from_utf8(&self.data).map_err(io::Error::other)?;
        Ok(text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_string).collect())
    }

    fn try_as_string(&self) -> io::Result<String> {
        String::from_utf8(self.data.clone()).map_err(io::Error::other)
    }
}

/// The bytes the app gives for `mime` from `data`.
fn bytes_of(data: &dyn DataTransferSend, mime: &str) -> Option<Vec<u8>> {
    Some(match data.data_for_type(&Mime(mime.to_string()))? {
        SendData::Bytes(b) => b,
        SendData::String(s) => s.into_bytes(),
        SendData::Uris(uris) => uris.iter().flat_map(|u| [u.as_bytes(), b"\r\n"]).flatten().copied().collect(),
        _ => return None,
    })
}

pub fn action_bits(a: DndAction) -> u32 {
    match a {
        DndAction::Copy => 1,
        DndAction::Move => 2,
        DndAction::Ask => 4,
        _ => 0,
    }
}

pub fn action_of(bits: u32) -> Option<DndAction> {
    match bits {
        1 => Some(DndAction::Copy),
        2 => Some(DndAction::Move),
        4 => Some(DndAction::Ask),
        _ => None,
    }
}

/// The first action in `bits` (copy, then move, then ask).
fn first_action(bits: u32) -> Option<DndAction> {
    [1, 2, 4].into_iter().find(|b| bits & b != 0).and_then(action_of)
}

/// A drag over one of the app's windows.
struct Incoming {
    id: DataTransferId,
    window: u32,
    winit: WindowId,
    types: Vec<Mime>,
    /// What the app said it takes (first: preferred).
    valid: Vec<DndAction>,
    /// The drop's action, once dropped (finished when the fetches are in).
    dropped: Option<u32>,
}

/// A fetch waiting on the host.
struct Fetch {
    id: DataTransferId,
    serial: AsyncRequestSerial,
    mime: Mime,
    window: WindowId,
}

/// The clipboard or the primary selection.
#[derive(Default)]
struct Board {
    /// The session's latest (its id and types).
    offer: Option<(DataTransferId, Vec<Mime>)>,
    /// The app's own data while it owns the selection.
    own: Option<Box<dyn DataTransferSend>>,
}

/// The board for a selection: the clipboard 0, the primary selection 1.
fn board(selection: Selection) -> Option<usize> {
    match selection {
        Selection::Clipboard => Some(0),
        Selection::Primary => Some(1),
        _ => None,
    }
}

/// The loop's transfers. Bound: the clipboard and the primary selection,
/// one drag each way (the session runs one drag at a time); fetches by
/// request, Bound: MAX_FETCHES.
#[derive(Default)]
pub struct Transfers {
    last_id: i64,
    last_request: u32,
    boards: [Board; 2],
    incoming: Option<Incoming>,
    outgoing: Option<(DataTransferId, WindowId, Box<dyn DataTransferSend>)>,
    fetches: BTreeMap<u32, Fetch>,
}

impl fmt::Debug for Transfers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transfers").finish_non_exhaustive()
    }
}

fn failed(_: pw_libap::Error) -> TransferError {
    TransferError::Failed
}

impl Transfers {
    fn next_id(&mut self) -> DataTransferId {
        self.last_id += 1;
        DataTransferId::from_raw(self.last_id)
    }

    /// The clipboard's or primary selection's latest offer.
    pub fn selection(&self, selection: Selection) -> Option<DataTransferId> {
        self.boards[board(selection)?].offer.as_ref().map(|(id, _)| *id)
    }

    /// The app copies (or selects) `data`.
    pub fn set_selection(
        &mut self,
        conn: &mut Connection,
        selection: Selection,
        data: Box<dyn DataTransferSend>,
    ) -> Result<(), TransferError> {
        let b = board(selection).ok_or(TransferError::Failed)?;
        let types = offered(&*data);
        conn.clipboard_offer(selection, types.clone(), false).map_err(failed)?;
        let id = self.next_id();
        self.boards[b] = Board { offer: Some((id, types.into_iter().map(Mime).collect())), own: Some(data) };
        Ok(())
    }

    fn types_of(&self, id: DataTransferId) -> Option<(&[Mime], Selection)> {
        for (board, selection) in self.boards.iter().zip([Selection::Clipboard, Selection::Primary]) {
            if let Some((c, types)) = &board.offer
                && *c == id
            {
                return Some((types, selection));
            }
        }
        self.incoming.as_ref().filter(|i| i.id == id).map(|i| (&i.types[..], Selection::Drag))
    }

    pub fn data_transfer(&self, id: DataTransferId) -> Result<Box<dyn DataTransfer>, TransferError> {
        self.types_of(id).map(|(t, _)| Box::new(Offer(t.to_vec())) as Box<dyn DataTransfer>).ok_or(TransferError::UnknownTransfer(id))
    }

    /// Asks the session for `ty` of transfer `id`; the data comes to
    /// `window` (the drag's, or for the clipboard the one given).
    pub fn fetch(
        &mut self,
        conn: &mut Connection,
        id: DataTransferId,
        ty: &dyn TransferType,
        window: Option<WindowId>,
    ) -> Result<AsyncRequestSerial, TransferError> {
        let (types, selection) = self.types_of(id).ok_or(TransferError::UnknownTransfer(id))?;
        let mime = types.iter().find(|m| m.matches(ty)).cloned().ok_or(TransferError::Failed)?;
        let window = self.incoming.as_ref().filter(|i| i.id == id).map(|i| i.winit).or(window).ok_or(TransferError::Failed)?;
        if self.fetches.len() >= MAX_FETCHES {
            return Err(TransferError::Failed);
        }
        self.last_request = self.last_request.wrapping_add(1);
        let request = self.last_request;
        conn.clipboard_read(request, selection, &mime.0).map_err(failed)?;
        let serial = AsyncRequestSerial::get();
        self.fetches.insert(request, Fetch { id, serial, mime, window });
        Ok(serial)
    }

    pub fn set_valid_dnd_actions(&mut self, conn: &mut Connection, id: DataTransferId, actions: &[DndAction]) -> Result<(), TransferError> {
        let incoming = self.incoming.as_mut().filter(|i| i.id == id).ok_or(TransferError::UnknownTransfer(id))?;
        incoming.valid = actions.to_vec();
        let action = actions.iter().map(|a| action_bits(*a)).find(|b| *b != 0).unwrap_or(0);
        let accepted = (action != 0).then(|| incoming.types.first().map(|m| m.0.as_str())).flatten();
        conn.drag_feedback(incoming.window, accepted, action).map_err(failed)
    }

    pub fn start_drag(
        &mut self,
        conn: &mut Connection,
        window: u32,
        winit: WindowId,
        data: Box<dyn DataTransferSend>,
        actions: &[DndAction],
    ) -> Result<DataTransferId, TransferError> {
        let bits = actions.iter().fold(0, |b, a| b | action_bits(*a));
        conn.start_drag(window, offered(&*data), bits, None).map_err(failed)?;
        let id = self.next_id();
        self.outgoing = Some((id, winit, data));
        Ok(id)
    }

    /// The session's selection changed.
    pub fn offered(&mut self, selection: Selection, types: Vec<String>) {
        let Some(b) = board(selection) else { return };
        let id = self.next_id();
        self.boards[b] = Board { offer: (!types.is_empty()).then(|| (id, types.into_iter().map(Mime).collect())), own: None };
    }

    /// The host reads the app's copy or drag.
    pub fn answer(&self, conn: &mut Connection, request: u32, selection: Selection, mime: &str) {
        let data = match board(selection) {
            Some(b) => self.boards[b].own.as_deref(),
            None if selection == Selection::Drag => self.outgoing.as_ref().map(|(_, _, d)| &**d),
            None => None,
        };
        let _ = conn.clipboard_data(request, data.and_then(|d| bytes_of(d, mime)));
    }

    /// A fetch's answer: the window and event for it, if it brought data;
    /// finishes a drop whose fetches are all in.
    pub fn contents(&mut self, conn: &mut Connection, request: u32, data: Option<Vec<u8>>) -> Option<(WindowId, WindowEvent)> {
        let fetch = self.fetches.remove(&request)?;
        self.finish_if_done(conn);
        let value: Arc<dyn TypedData> = Arc::new(Received { mime: fetch.mime, data: data? });
        Some((fetch.window, WindowEvent::DataTransferReceived { id: fetch.id, serial: fetch.serial, value }))
    }

    /// A dropped drag whose fetches are in is finished with its action.
    pub fn finish_if_done(&mut self, conn: &mut Connection) {
        let Some(i) = self.incoming.as_ref().filter(|i| i.dropped.is_some()) else { return };
        if self.fetches.values().any(|f| f.id == i.id) {
            return;
        }
        let _ = conn.finish_drop(i.window, i.dropped.unwrap_or(0));
        self.incoming = None;
    }

    /// The host's drag entered a window: its events.
    pub fn entered(&mut self, window: u32, winit: WindowId, types: Vec<String>, actions: u32) -> (DataTransferId, Option<DndAction>) {
        let id = self.next_id();
        self.incoming =
            Some(Incoming { id, window, winit, types: types.into_iter().map(Mime).collect(), valid: Vec::new(), dropped: None });
        (id, first_action(actions))
    }

    /// The drag over `window`, if it's this one: its id, and the action the
    /// app takes (feedback again: each motion asks for it).
    pub fn moved(&mut self, conn: &mut Connection, window: u32) -> Option<(DataTransferId, Option<DndAction>)> {
        let i = self.incoming.as_ref().filter(|i| i.window == window && i.dropped.is_none())?;
        let (id, valid) = (i.id, i.valid.clone());
        if !valid.is_empty() {
            let _ = self.set_valid_dnd_actions(conn, id, &valid);
        }
        Some((id, valid.first().copied()))
    }

    pub fn left(&mut self, window: u32) -> Option<DataTransferId> {
        let id = self.incoming.as_ref().filter(|i| i.window == window && i.dropped.is_none())?.id;
        self.incoming = None;
        Some(id)
    }

    /// Dropped on `window` with `action`: DragDropped if the app takes it
    /// (finished once its fetches are in), else DragLeft and finished at once.
    pub fn dropped(&mut self, conn: &mut Connection, window: u32, action: u32) -> Option<WindowEvent> {
        let i = self.incoming.as_mut().filter(|i| i.window == window && i.dropped.is_none())?;
        let id = i.id;
        if i.valid.is_empty() {
            let _ = conn.finish_drop(window, 0);
            self.incoming = None;
            return Some(WindowEvent::DragLeft { id });
        }
        let action = if action != 0 { action } else { i.valid.first().map_or(0, |a| action_bits(*a)) };
        i.dropped = Some(action);
        Some(WindowEvent::DragDropped { id, proposed_action: action_of(action) })
    }

    /// The app's drag ended: its window and event.
    pub fn ended(&mut self, action: u32) -> Option<(WindowId, WindowEvent)> {
        let (id, window, _) = self.outgoing.take()?;
        Some((
            window,
            match action {
                0 => WindowEvent::OutgoingDragCanceled { id },
                a => WindowEvent::OutgoingDragDropped { id, action: action_of(a) },
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit_core::data_transfer::DataTransferSendBuilder;

    #[test]
    fn mime_types_match_winits_hints_and_the_apps_types_offer_mime_types() {
        let plain = Mime("text/plain;charset=utf-8".into());
        assert!(plain.matches(&TypeHint::Plaintext) && !plain.matches(&TypeHint::UriList));
        assert!(Mime("image/png".into()).matches(&TypeHint::Image { extension_hint: Some("png") }));
        assert!(!Mime("image/png".into()).matches(&TypeHint::Image { extension_hint: Some("gif") }));
        assert!(Mime("application/x-thing".into()).matches(&Mime("application/x-thing".into())));
        let data = DataTransferSendBuilder::new(())
            .with_type(TypeHint::Plaintext, |_, _| Some("hi".to_string()))
            .with_type(TypeHint::UriList, |_, _| Some(SendData::Uris(vec!["file:///a".into(), "file:///b".into()])))
            .build();
        assert_eq!(offered(&*data), ["text/plain;charset=utf-8", "text/plain", "text/uri-list"]);
        assert_eq!(bytes_of(&*data, "text/plain").as_deref(), Some(b"hi".as_slice()));
        assert_eq!(bytes_of(&*data, "text/uri-list").as_deref(), Some(b"file:///a\r\nfile:///b\r\n".as_slice()));
        assert_eq!(bytes_of(&*data, "image/png"), None);
        let got = Received { mime: Mime("text/uri-list".into()), data: b"# c\r\nfile:///a\r\nfile:///b\r\n".to_vec() };
        assert_eq!(got.try_as_uris().unwrap(), ["file:///a", "file:///b"]);
        assert_eq!((action_of(2), first_action(6), action_bits(DndAction::Ask)), (Some(DndAction::Move), Some(DndAction::Move), 4));
    }
}

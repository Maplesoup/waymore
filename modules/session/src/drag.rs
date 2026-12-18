//! Drag and drop (draft 33; docs/design/drag-and-drop.md). The driving
//! viewer's device runs every drag; the session routes it. What a drag
//! carries is the broker's drag selection, owned by its source and read by
//! the drop's target with ClipboardRead. At most one drag at a time (seat
//! 0's), so the state is one `Option`.

use pw_clipboard::Party;

use super::*;

/// A drag with no message for this long is cancelled when the next event
/// comes (a device that lost it, an app that never finished a drop).
pub const IDLE_US: u64 = 60_000_000;

/// Where a drag came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// A session app, from its window (the session's id).
    App(AppId, WindowId),
    /// A program on the driving viewer's device.
    Device(ViewerId),
}

#[derive(Debug)]
pub(crate) struct Drag {
    source: Source,
    /// The device running it: the driving viewer when it started.
    viewer: ViewerId,
    actions: u32,
    /// The window it's over, and the window it was dropped on (waiting for
    /// that app's FinishDrop).
    over: Option<WindowId>,
    dropped: Option<WindowId>,
    /// When it last heard from anyone.
    last: u64,
}

impl<C: Compressor, S: SharedMemory, A: AudioCodec, V: VideoCodec> Session<C, S, A, V> {
    /// An app starts a drag from its window: only while it holds a pointer
    /// button the driving viewer pressed in one of its windows.
    pub(crate) fn start_drag(
        &mut self,
        app: AppId,
        id: WindowId,
        types: Vec<String>,
        actions: u32,
        icon: Option<pw_proto::common::CursorImage>,
        out: &mut Vec<Effect>,
    ) {
        let Some(viewer) = self.driver() else { return out.push(Effect::ToApp(app, ap::HostMessage::DragEnded { action: 0 })) };
        let pressed = self.viewers.get(&viewer).is_some_and(|v| {
            v.held.iter().any(|(w, h)| matches!(h, Held::Button(_)) && self.windows.get(*w).is_some_and(|w| w.app == app))
        });
        if !pressed {
            return out.push(Effect::ToApp(app, ap::HostMessage::DragEnded { action: 0 }));
        }
        self.cancel_drag(out);
        let mut clip = Vec::new();
        self.clipboard.offer_drag(Party::App(app), types.clone(), &mut clip);
        self.deliver_clipboard(clip, out);
        self.drag = Some(Drag { source: Source::App(app, id), viewer, actions, over: None, dropped: None, last: self.now });
        // Dragged files, offered as their contents too (draft 48), as an
        // app's copied files are.
        let mut types = types;
        let list = pw_proto::records::FILE_LIST;
        if self.serving.is_some() && pw_files::serve::Serving::<ViewerId>::paths_type(&types).is_some() && !types.iter().any(|t| t == list)
        {
            types.insert(0, list.to_string());
        }
        out.push(Effect::ToViewer(viewer, vp::HostMessage::DragStarted { window: id, types, actions, icon }));
    }

    /// The driving viewer's drag is over a session window. With types and
    /// no drag running, it's the device's own drag starting.
    pub(crate) fn drag_over(
        &mut self,
        viewer: ViewerId,
        id: WindowId,
        (x, y): (f64, f64),
        types: Vec<String>,
        actions: u32,
        out: &mut Vec<Effect>,
    ) {
        if self.driver() != Some(viewer) || self.windows.get(id).is_none() {
            return;
        }
        if self.drag.is_none() {
            if types.is_empty() {
                return;
            }
            let mut clip = Vec::new();
            self.clipboard.offer_drag(Party::Viewer(viewer), types, &mut clip);
            self.deliver_clipboard(clip, out);
            self.drag = Some(Drag { source: Source::Device(viewer), viewer, actions, over: None, dropped: None, last: self.now });
        }
        let now = self.now;
        let Some(drag) = self.drag.as_mut().filter(|d| d.viewer == viewer && d.dropped.is_none()) else { return };
        drag.last = now;
        let (before, actions) = (drag.over.replace(id), drag.actions);
        if before == Some(id) {
            if let Some(w) = self.windows.get(id) {
                out.push(Effect::ToApp(w.app, ap::HostMessage::DragMotion { window: w.local, x, y }));
            }
            return;
        }
        self.left(before, out);
        if let Some(w) = self.windows.get(id) {
            let types = self.clipboard.types(pw_clipboard::Selection::Drag).to_vec();
            out.push(Effect::ToApp(w.app, ap::HostMessage::DragEntered { window: w.local, x, y, types, actions }));
        }
    }

    pub(crate) fn drag_leave(&mut self, viewer: ViewerId, id: WindowId, out: &mut Vec<Effect>) {
        let now = self.now;
        let Some(drag) = self.drag.as_mut().filter(|d| d.viewer == viewer && d.over == Some(id)) else { return };
        drag.over = None;
        drag.last = now;
        self.left(Some(id), out);
    }

    pub(crate) fn drop_on(&mut self, viewer: ViewerId, id: WindowId, x: f64, y: f64, action: u32, out: &mut Vec<Effect>) {
        let now = self.now;
        let Some((app, local)) = self.windows.get(id).map(|w| (w.app, w.local)) else { return };
        let Some(drag) = self.drag.as_mut().filter(|d| d.viewer == viewer && d.dropped.is_none()) else { return };
        // Dropped where it was, or (a device that sent no DragOver) straight here.
        let elsewhere = drag.over.take().filter(|&o| o != id);
        drag.dropped = Some(id);
        drag.last = now;
        self.left(elsewhere, out);
        out.push(Effect::ToApp(app, ap::HostMessage::Dropped { window: local, x, y, action }));
    }

    /// The app under the drag answers: passed to the device for its cursor.
    pub(crate) fn drag_feedback(&mut self, app: AppId, id: WindowId, accepted_type: &str, action: u32, out: &mut Vec<Effect>) {
        let now = self.now;
        let Some(drag) = self.drag.as_mut().filter(|d| d.over == Some(id)) else { return };
        if self.windows.get(id).is_none_or(|w| w.app != app) {
            return;
        }
        drag.last = now;
        let accepted = !accepted_type.is_empty();
        out.push(Effect::ToViewer(drag.viewer, vp::HostMessage::DragStatus { window: id, accepted, action, finished: false }));
    }

    /// The drop's target is done: the source hears the action, and the drag ends.
    pub(crate) fn finish_drop(&mut self, app: AppId, id: WindowId, action: u32, out: &mut Vec<Effect>) {
        if self.drag.as_ref().is_none_or(|d| d.dropped != Some(id)) || self.windows.get(id).is_none_or(|w| w.app != app) {
            return;
        }
        self.end_drag(action, out);
    }

    /// The session's drag ended on the device, outside the session's windows.
    pub(crate) fn drag_done(&mut self, viewer: ViewerId, action: u32, out: &mut Vec<Effect>) {
        if self.drag.as_ref().is_some_and(|d| d.viewer == viewer && matches!(d.source, Source::App(..)) && d.dropped.is_none()) {
            let over = self.drag.as_mut().and_then(|d| d.over.take());
            self.left(over, out);
            self.end_drag(action, out);
        }
    }

    /// Cancels the drag if there is one: its target is told it left, its
    /// source that nothing was taken.
    pub(crate) fn cancel_drag(&mut self, out: &mut Vec<Effect>) {
        let Some(over) = self.drag.as_ref().map(|d| d.over) else { return };
        self.left(over, out);
        self.end_drag(0, out);
    }

    /// Cancels the drag when its source app goes, its device stops driving,
    /// or the window it was dropped on goes; forgets a window under it that went.
    pub(crate) fn drag_party_changed(&mut self, out: &mut Vec<Effect>) {
        let driver = self.driver();
        let windows = &self.windows;
        let Some(drag) = self.drag.as_mut() else { return };
        if drag.over.is_some_and(|w| windows.get(w).is_none()) {
            drag.over = None;
        }
        if drag.dropped.is_some_and(|w| windows.get(w).is_none()) {
            return self.end_drag(0, out);
        }
        let source_gone = match drag.source {
            Source::App(app, _) => !self.apps.contains_key(&app),
            Source::Device(_) => false,
        };
        if source_gone || driver != Some(drag.viewer) {
            self.cancel_drag(out);
        }
    }

    /// Cancels a drag nothing has happened to for [`IDLE_US`].
    pub(crate) fn drag_idle(&mut self, out: &mut Vec<Effect>) {
        if self.drag.as_ref().is_some_and(|d| self.now.saturating_sub(d.last) > IDLE_US) {
            self.cancel_drag(out);
        }
    }

    fn left(&mut self, window: Option<WindowId>, out: &mut Vec<Effect>) {
        if let Some(w) = window.and_then(|id| self.windows.get(id)) {
            out.push(Effect::ToApp(w.app, ap::HostMessage::DragLeft { window: w.local }));
        }
    }

    /// Ends the drag with `action`: the source hears it (an app, and its
    /// held button is let go, since the device's drag took the release; or
    /// the device, for its drop into the session), and the selection goes.
    fn end_drag(&mut self, action: u32, out: &mut Vec<Effect>) {
        let Some(drag) = self.drag.take() else { return };
        match drag.source {
            Source::App(app, _) => {
                if self.apps.contains_key(&app) {
                    out.push(Effect::ToApp(app, ap::HostMessage::DragEnded { action }));
                }
                self.release_buttons(drag.viewer, app, out);
            }
            Source::Device(viewer) => {
                if let Some(window) = drag.dropped {
                    out.push(Effect::ToViewer(
                        viewer,
                        vp::HostMessage::DragStatus { window, accepted: action != 0, action, finished: true },
                    ));
                }
            }
        }
        let mut clip = Vec::new();
        self.clipboard.end_drag(&mut clip);
        self.deliver_clipboard(clip, out);
    }

    /// Lets go, at `app`, of the buttons `viewer` holds in its windows.
    fn release_buttons(&mut self, viewer: ViewerId, app: AppId, out: &mut Vec<Effect>) {
        let Some(state) = self.viewers.get_mut(&viewer) else { return };
        let seat = state.seat;
        let windows = &self.windows;
        let mine = |(w, h): &(WindowId, Held)| matches!(h, Held::Button(_)) && windows.get(*w).is_some_and(|w| w.app == app);
        let released: Vec<(WindowId, Held)> = state.held.iter().filter(|h| mine(h)).cloned().collect();
        state.held.retain(|h| !mine(h));
        for (window, held) in released {
            let (Some(w), Held::Button(button)) = (self.windows.get(window), held) else { continue };
            self.last_serial += 1;
            let event = pw_proto::common::InputEvent::PointerButton { button, pressed: false };
            out.push(Effect::ToApp(w.app, ap::HostMessage::Input { window: w.local, serial: self.last_serial, event, seat }));
        }
    }
}

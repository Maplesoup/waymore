//! The v0 additions: windows' extras (menus, the text field, scroll areas,
//! pointer constraints), session records (theme, accessibility settings,
//! keyboard layout, the layout record), the clipboard, activation tokens,
//! capabilities and the control channel (decisions 8, 11, 12, 15, 16, 18,
//! 21-23, 26-28).

use pw_clipboard::{Effect as Clip, Party};
use pw_proto::common::{ColorScheme, ConstraintKind, Cursor, CursorKind, PixelFormat, Selection, Setting, StatusRecord, Theme};

use super::*;

/// Activation tokens are valid this long, minted from input this recent.
pub const TOKEN_LIFETIME_US: u64 = 30_000_000;
pub const TOKEN_INPUT_AGE_US: u64 = 10_000_000;
/// Inputs remembered for minting tokens.
pub(crate) const RECENT_INPUTS: usize = 256;

fn to_clip(s: Selection) -> pw_clipboard::Selection {
    match s {
        Selection::Clipboard => pw_clipboard::Selection::Clipboard,
        Selection::Primary => pw_clipboard::Selection::Primary,
        Selection::Drag => pw_clipboard::Selection::Drag,
    }
}

fn from_clip(s: pw_clipboard::Selection) -> Selection {
    match s {
        pw_clipboard::Selection::Clipboard => Selection::Clipboard,
        pw_clipboard::Selection::Primary => Selection::Primary,
        pw_clipboard::Selection::Drag => Selection::Drag,
    }
}

fn picture_bytes(c: &Cursor) -> usize {
    match &c.cursor {
        Some(CursorKind::Image(i)) => i.pixels.len(),
        _ => 0,
    }
}

/// Takes a window out of the layout record; whether it was in it.
pub(crate) fn remove_from_layout(layout: &mut vp::LayoutRecord, id: WindowId) -> bool {
    use vp::layout_node::Node;
    fn prune(node: &mut Option<vp::LayoutNode>, id: WindowId) -> bool {
        let Some(n) = node else { return false };
        match &mut n.node {
            Some(Node::Window(w)) if *w == id => {
                *node = None;
                true
            }
            Some(Node::Split(split)) => {
                let mut changed = false;
                let mut i = 0;
                while i < split.children.len() {
                    let mut child = Some(split.children[i].clone());
                    if prune(&mut child, id) {
                        changed = true;
                        match child {
                            Some(c) => split.children[i] = c,
                            None => {
                                split.children.remove(i);
                                split.sizes.remove(i);
                                continue;
                            }
                        }
                    }
                    i += 1;
                }
                if split.children.is_empty() {
                    *node = None;
                } else if split.children.len() == 1 {
                    *node = Some(split.children.remove(0));
                }
                changed
            }
            _ => false,
        }
    }
    let mut changed = layout.focus == id;
    if changed {
        layout.focus = 0;
    }
    for ws in &mut layout.workspaces {
        let before = ws.floating.len();
        ws.floating.retain(|f| f.window != id);
        changed |= ws.floating.len() != before;
        changed |= prune(&mut ws.tiles, id);
    }
    changed
}

/// The windows a layout record names.
fn layout_windows(layout: &vp::LayoutRecord) -> Vec<WindowId> {
    use vp::layout_node::Node;
    let mut out = Vec::new();
    for ws in &layout.workspaces {
        out.extend(ws.floating.iter().map(|f| f.window));
        let mut stack: Vec<&vp::LayoutNode> = ws.tiles.iter().collect();
        while let Some(n) = stack.pop() {
            match &n.node {
                Some(Node::Window(w)) => out.push(*w),
                Some(Node::Split(s)) => stack.extend(&s.children),
                None => {}
            }
        }
    }
    if layout.focus != 0 {
        out.push(layout.focus);
    }
    out
}

/// A device's light or dark as a colour scheme.
pub(crate) fn scheme(dark: bool) -> ColorScheme {
    if dark { ColorScheme::Dark } else { ColorScheme::Light }
}

/// A theme's settings as carried: none in org.freedesktop.appearance (the
/// typed fields are that namespace), and one per namespace and key, the
/// last given, in the order given. At most the decoder's limit come in, so
/// the quadratic search stays small.
pub(crate) fn tidy_settings(settings: &mut Vec<Setting>) {
    let mut i = 0;
    while i < settings.len() {
        let s = &settings[i];
        let later = settings[i + 1..].iter().any(|t| t.namespace == s.namespace && t.key == s.key);
        if later || s.namespace == "org.freedesktop.appearance" {
            settings.remove(i);
        } else {
            i += 1;
        }
    }
}

impl<C: Compressor, S: SharedMemory, A: AudioCodec, V: VideoCodec> Session<C, S, A, V> {
    fn greeted_apps(&self) -> Vec<AppId> {
        self.apps.iter().filter(|(_, a)| a.greeted).map(|(&id, _)| id).collect()
    }

    /// The driving viewer's light or dark into a theme that follows the device (no broadcast).
    fn follow_device_quietly(&mut self, driver: ViewerId) {
        if self.theme.follow_device
            && let Some(dark) = self.viewers.get(&driver).and_then(|v| v.dark)
        {
            self.theme.set_color_scheme(scheme(dark));
        }
    }

    /// The theme set whole (by a viewer that controls the session, or an app
    /// granted the theme capability), its settings tidied, and told to all.
    pub(crate) fn set_theme(&mut self, mut theme: Theme, out: &mut Vec<Effect>) {
        tidy_settings(&mut theme.settings);
        self.theme = theme;
        // Following the device: the driving one's light or dark wins.
        if let Some(driver) = self.driver() {
            self.follow_device_quietly(driver);
        }
        self.records_changed(true, out);
    }

    pub(crate) fn to_greeted_apps(&self, out: &mut Vec<Effect>, msg: ap::HostMessage) {
        for app in self.greeted_apps() {
            out.push(Effect::ToApp(app, msg.clone()));
        }
    }

    /// After an app's Welcome: the session's records.
    pub(crate) fn app_greeted(&mut self, app: AppId, out: &mut Vec<Effect>) {
        out.push(Effect::ToApp(app, ap::HostMessage::Theme(Box::new(self.theme.clone()))));
        out.push(Effect::ToApp(app, ap::HostMessage::AccessibilitySettings(self.settings)));
        let seats = self.seats();
        if !seats.is_empty() {
            out.push(Effect::ToApp(app, ap::HostMessage::SeatsChanged(seats)));
        }
        if let Some(layout) = self.driver().and_then(|v| self.viewers.get(&v)).and_then(|v| v.keyboard.clone()) {
            out.push(Effect::ToApp(app, ap::HostMessage::KeyboardLayout(layout)));
        }
        // Each seat of another person's own (draft 50).
        if self.apps.get(&app).is_some_and(|a| a.version >= SEAT_LAYOUT_DRAFT) {
            for v in self.viewers.values().filter(|v| v.seat != 0) {
                if let Some(layout) = v.keyboard.clone() {
                    out.push(Effect::ToApp(app, ap::HostMessage::SeatKeyboardLayout { seat: v.seat, layout }));
                }
            }
        }
        for (selection, types) in [Selection::Clipboard, Selection::Primary].map(|s| (s, self.clipboard.types(to_clip(s)).to_vec())) {
            if !types.is_empty() {
                out.push(Effect::ToApp(app, ap::HostMessage::ClipboardOffered { selection, types }));
            }
        }
    }

    /// After a viewer's Welcome and window list: the session's records and
    /// what each window shows besides pixels.
    pub(crate) fn viewer_greeted(&mut self, viewer: ViewerId, out: &mut Vec<Effect>) {
        out.push(Effect::ToViewer(viewer, vp::HostMessage::Theme(Box::new(self.theme.clone()))));
        out.push(Effect::ToViewer(viewer, vp::HostMessage::AccessibilitySettings(self.settings)));
        let authority = self.layout_authority == Some(viewer);
        out.push(Effect::ToViewer(viewer, vp::HostMessage::Layout { record: self.layout.clone(), authority }));
        let Some(shown) = self.viewers.get(&viewer).map(|v| &v.windows) else { return };
        for w in self.windows.iter().filter(|w| shown.contains_key(&w.id)) {
            self.window_extras_to(viewer, w, out);
        }
        for (&window, cursor) in self.cursors.iter().filter(|(w, _)| shown.contains_key(w)) {
            out.push(Effect::ToViewer(viewer, vp::HostMessage::WindowCursor { window, cursor: cursor.clone() }));
        }
        if !self.in_control.is_empty() {
            self.tell_in_control(Some(viewer), out);
        }
        self.actions_to(viewer, out);
        for (&window, records) in self.statuses.iter().filter(|(w, _)| shown.contains_key(w)) {
            for record in records.iter() {
                out.push(Effect::ToViewer(viewer, vp::HostMessage::WindowStatus { window, record: record.clone() }));
            }
        }
    }

    /// A window's menus, icon, scroll areas, constraint and shortcut inhibition, to one viewer.
    fn window_extras_to(&self, viewer: ViewerId, w: &crate::Window, out: &mut Vec<Effect>) {
        if !w.menu_bar.items.is_empty() {
            out.push(Effect::ToViewer(viewer, vp::HostMessage::WindowMenuBar { window: w.id, menu: w.menu_bar.clone() }));
        }
        if !w.icon.images.is_empty() {
            out.push(Effect::ToViewer(viewer, vp::HostMessage::WindowIcon { window: w.id, icon: w.icon.clone() }));
        }
        if !w.scroll_areas.is_empty() {
            out.push(Effect::ToViewer(viewer, vp::HostMessage::ScrollAreas { window: w.id, areas: w.scroll_areas.clone() }));
        }
        if w.constraint.0 != ConstraintKind::None {
            out.push(Effect::ToViewer(
                viewer,
                vp::HostMessage::PointerConstraint { window: w.id, kind: w.constraint.0, region: w.constraint.1 },
            ));
        }
        if w.inhibit_shortcuts {
            out.push(Effect::ToViewer(viewer, vp::HostMessage::ShortcutsInhibited { window: w.id, inhibit: true }));
        }
    }

    /// Everything about window `id` beyond its being added, to one viewer
    /// shown it after attaching.
    pub(crate) fn window_state_to(&self, viewer: ViewerId, id: WindowId, out: &mut Vec<Effect>) {
        if let Some(w) = self.windows.get(id) {
            self.window_extras_to(viewer, w, out);
        }
        if let Some(cursor) = self.cursors.get(&id) {
            out.push(Effect::ToViewer(viewer, vp::HostMessage::WindowCursor { window: id, cursor: cursor.clone() }));
        }
        for record in self.statuses.get(&id).into_iter().flat_map(|r| r.iter()) {
            out.push(Effect::ToViewer(viewer, vp::HostMessage::WindowStatus { window: id, record: record.clone() }));
        }
    }

    /// A window's program status record, or a clear (draft 24): kept as far
    /// as [`Limits::status_bytes`] allows, and sent to the viewers attached
    /// after clears for any records it pushed out. The same record again
    /// (a program reporting on a timer) goes nowhere.
    fn set_status(&mut self, id: WindowId, record: StatusRecord, out: &mut Vec<Effect>) {
        let records = self.statuses.entry(id).or_default();
        let had = status_bytes(records);
        let pw_status::Applied::Changed { evicted, .. } = records.apply(record.clone()) else { return };
        let now = status_bytes(records);
        if self.status_bytes - had + now > self.limits.status_bytes {
            // Past the budget: sent on, not kept.
            records.remove(&record.id);
        }
        self.status_bytes = self.status_bytes - had + status_bytes(records);
        if records.is_empty() {
            self.statuses.remove(&id);
        }
        for gone in evicted {
            let clear = StatusRecord { id: gone, ..Default::default() };
            self.to_viewers_of(id, out, |_| vp::HostMessage::WindowStatus { window: id, record: clear.clone() });
        }
        self.to_viewers_of(id, out, |_| vp::HostMessage::WindowStatus { window: id, record: record.clone() });
    }

    pub(crate) fn forget_statuses(&mut self, id: WindowId) {
        if let Some(records) = self.statuses.remove(&id) {
            self.status_bytes -= status_bytes(&records);
        }
    }

    /// A window's new cursor: to the viewers attached, and kept for later
    /// ones as far as [`Limits::cursor_bytes`] allows. The same cursor again
    /// (an app sets it each time the pointer enters) goes nowhere.
    fn set_cursor(&mut self, id: WindowId, cursor: Cursor, out: &mut Vec<Effect>) {
        let unchanged = match self.cursors.get(&id) {
            Some(kept) => *kept == cursor,
            None => cursor == Cursor::default(),
        };
        if unchanged {
            return;
        }
        self.forget_cursor(id);
        let bytes = picture_bytes(&cursor);
        if cursor != Cursor::default() && self.cursor_bytes + bytes <= self.limits.cursor_bytes {
            self.cursor_bytes += bytes;
            self.cursors.insert(id, cursor.clone());
        }
        self.to_viewers_of(id, out, |_| vp::HostMessage::WindowCursor { window: id, cursor: cursor.clone() });
    }

    pub(crate) fn forget_cursor(&mut self, id: WindowId) {
        if let Some(old) = self.cursors.remove(&id) {
            self.cursor_bytes -= picture_bytes(&old);
        }
    }

    /// A new viewer drives: it gets the text fields, apps get its keyboard
    /// layout, its device gets the session's selections.
    pub(crate) fn driver_changed(&mut self, viewer: ViewerId, out: &mut Vec<Effect>) {
        let Some(state) = self.viewers.get(&viewer) else { return };
        for w in self.windows.iter() {
            // What apps asked for (draft 34), for the new driver to decide.
            use pw_proto::common::WindowState as S;
            for (kind, on) in [(S::Fullscreen, w.wanted.fullscreen), (S::Maximized, w.wanted.maximized)] {
                if on && state.windows.contains_key(&w.id) {
                    out.push(Effect::ToViewer(viewer, vp::HostMessage::WindowStateRequested { window: w.id, state: kind, on }));
                }
            }
            if let Some((field, serial)) = &w.text_field {
                let input_seq = state.log.seq_at(*serial);
                out.push(Effect::ToViewer(viewer, vp::HostMessage::TextField { window: w.id, field: field.clone(), input_seq }));
            }
        }
        // Its table, or none (unknown) if apps had another's: never the
        // last driver's.
        let layout = state.keyboard.clone();
        if layout.is_some() || self.layout_told {
            self.layout_told = layout.is_some();
            self.to_greeted_apps(out, ap::HostMessage::KeyboardLayout(layout.unwrap_or_default()));
        }
        let mut clip = Vec::new();
        self.clipboard.new_device(viewer, &mut clip);
        self.deliver_clipboard(clip, out);
    }

    /// A viewer left: its menus close, its device's selections stay as copied,
    /// it's no longer the layout's authority.
    pub(crate) fn viewer_left(&mut self, viewer: ViewerId, out: &mut Vec<Effect>) {
        let closed: Vec<(WindowId, u32)> = self.menus.iter().filter(|(_, v)| **v == viewer).map(|(&k, _)| k).collect();
        for (window, menu) in closed {
            self.menus.remove(&(window, menu));
            if let Some(w) = self.windows.get(window) {
                out.push(Effect::ToApp(w.app, ap::HostMessage::MenuClosed { window: w.local, menu }));
            }
        }
        let mut clip = Vec::new();
        self.clipboard.gone(Party::Viewer(viewer), &mut clip);
        self.deliver_clipboard(clip, out);
        let mut files = Vec::new();
        if let Some(f) = &mut self.files {
            f.device_gone(viewer, &mut files);
        }
        self.deliver_files(files, out);
        if let Some(s) = &mut self.serving {
            s.device_gone(viewer);
        }
        if self.layout_authority == Some(viewer) {
            self.layout_authority = None;
        }
    }

    pub(crate) fn deliver_clipboard(&mut self, effects: Vec<Clip<AppId, ViewerId>>, out: &mut Vec<Effect>) {
        for e in effects {
            let effect = match e {
                // The session's own read of an app's paths, for a device
                // (draft 48).
                Clip::Contents { to: Party::Host, request, data } if request & pw_files::serve::SERVE_BIT != 0 => {
                    let mut serve = Vec::new();
                    if let Some(s) = &mut self.serving {
                        s.paths(request, data, &mut serve);
                    }
                    self.deliver_serving(serve, out);
                    continue;
                }
                // The session's own read: a device's file list (draft 47).
                Clip::Contents { to: Party::Host, request, data } => {
                    let mut files = Vec::new();
                    if let Some(f) = &mut self.files {
                        f.list(request, data, &mut files);
                    }
                    self.deliver_files(files, out);
                    continue;
                }
                // The session never owns a selection or hears of offers.
                Clip::Fetch { from: Party::Host, .. } | Clip::Offered { to: Party::Host, .. } => continue,
                Clip::Fetch { from: Party::App(a), request, selection, mime } => {
                    Effect::ToApp(a, ap::HostMessage::ClipboardRequest { request, selection: from_clip(selection), mime })
                }
                Clip::Fetch { from: Party::Viewer(v), request, selection, mime } => {
                    Effect::ToViewer(v, vp::HostMessage::ClipboardRequest { request, selection: from_clip(selection), mime })
                }
                Clip::Offered { to: Party::App(a), selection, types } => {
                    Effect::ToApp(a, ap::HostMessage::ClipboardOffered { selection: from_clip(selection), types })
                }
                Clip::Offered { to: Party::Viewer(v), selection, mut types } => {
                    // An app's copied files, offered as their contents too
                    // (draft 48), when the session serves them.
                    let list = pw_proto::records::FILE_LIST;
                    if self.serving.is_some()
                        && pw_files::serve::Serving::<ViewerId>::paths_type(&types).is_some()
                        && !types.iter().any(|t| t == list)
                        && matches!(self.clipboard.owner(selection), Some(Party::App(_)))
                    {
                        types.insert(0, list.to_string());
                    }
                    Effect::ToViewer(v, vp::HostMessage::ClipboardOffered { selection: from_clip(selection), types })
                }
                // Too big for one message: in parts to apps that join them
                // (draft 46), missing to those that can't.
                Clip::Contents { to: Party::App(a), request, data: Some(data) } if data.len() > CLIPBOARD_PART => {
                    if self.apps.get(&a).is_some_and(|app| app.version >= PARTS_DRAFT) {
                        let (parts, last) = pw_proto::parts::split(&data);
                        for part in parts {
                            out.push(Effect::ToApp(a, ap::HostMessage::ClipboardPart { request, data: part }));
                        }
                        Effect::ToApp(a, ap::HostMessage::ClipboardContents { request, data: Some(last) })
                    } else {
                        let fits = data.len() <= <ap::HostMessage as pw_proto::Message>::MAX_LEN - CONTENTS_OVERHEAD;
                        Effect::ToApp(a, ap::HostMessage::ClipboardContents { request, data: fits.then_some(data) })
                    }
                }
                Clip::Contents { to: Party::App(a), request, data } => {
                    Effect::ToApp(a, ap::HostMessage::ClipboardContents { request, data })
                }
                Clip::Contents { to: Party::Viewer(v), request, data } => {
                    Effect::ToViewer(v, vp::HostMessage::ClipboardContents { request, data })
                }
            };
            out.push(effect);
        }
    }

    /// The device whose files an app reading `mime` from `selection` gets
    /// pulled (draft 47): the selection's owner, if it's a device offering a
    /// file list and the session keeps transfers.
    fn pulls_files(&self, selection: Selection, mime: &str) -> Option<ViewerId> {
        let selection = to_clip(selection);
        let offers_list = self.clipboard.types(selection).iter().any(|t| t == pw_proto::records::FILE_LIST);
        match self.clipboard.owner(selection) {
            Some(Party::Viewer(v)) if self.files.is_some() && offers_list && pw_files::wants_files(mime) => Some(v),
            _ => None,
        }
    }

    pub(crate) fn deliver_serving(&mut self, effects: Vec<pw_files::serve::ServeEffect<ViewerId>>, out: &mut Vec<Effect>) {
        use pw_files::serve::ServeEffect as S;
        for e in effects {
            match e {
                S::FetchPaths { request, selection, mime } => {
                    let mut clip = Vec::new();
                    self.clipboard.read(Party::Host, request, to_clip(selection), mime, &mut clip);
                    self.deliver_clipboard(clip, out);
                }
                S::Storage(op) => out.push(Effect::Serve(op)),
                S::List { to, request, data } => out.push(Effect::ToViewer(to, vp::HostMessage::ClipboardContents { request, data })),
                S::Data { to, read, data } => out.push(Effect::ToViewer(to, vp::HostMessage::FileData { read, data })),
            }
        }
    }

    pub(crate) fn deliver_files(&mut self, effects: Vec<pw_files::Effect<AppId, ViewerId>>, out: &mut Vec<Effect>) {
        use pw_files::Effect as F;
        for e in effects {
            match e {
                F::FetchList { request, selection } => {
                    let mut clip = Vec::new();
                    let mime = pw_proto::records::FILE_LIST.to_string();
                    self.clipboard.read(Party::Host, request, to_clip(selection), mime, &mut clip);
                    self.deliver_clipboard(clip, out);
                }
                F::Read { from, read, transfer, entry, offset, length } => {
                    out.push(Effect::ToViewer(from, vp::HostMessage::FileRead { read, transfer, entry, offset, length }));
                }
                F::Store(op) => out.push(Effect::Store(op)),
                // As any answer: in parts if it's big.
                F::Answer { to, request, data } => self.deliver_clipboard(vec![Clip::Contents { to: Party::App(to), request, data }], out),
            }
        }
    }

    pub(crate) fn broadcast_layout(&self, out: &mut Vec<Effect>) {
        let authority = self.layout_authority;
        self.to_greeted_viewers(out, |v| vp::HostMessage::Layout { record: self.layout.clone(), authority: authority == Some(v) });
    }

    fn mint_token(&mut self, app: AppId, input_serial: u64) -> Option<String> {
        self.mint_from_input(app, Some(input_serial))
    }

    /// A token for `app` if the driving viewer's recent input includes the
    /// one numbered `input_serial` (None: any of it, for a launch the user
    /// asked for on the control channel).
    fn mint_from_input(&mut self, app: AppId, input_serial: Option<u64>) -> Option<String> {
        let driver = self.driver()?;
        let recent = self.recent_input.iter().any(|&(serial, v, at)| {
            input_serial.is_none_or(|s| s == serial) && v == driver && self.now.saturating_sub(at) <= TOKEN_INPUT_AGE_US
        });
        if !recent {
            return None;
        }
        Some(self.issue_token(app, driver))
    }

    /// A new token for `app`, for the driving viewer `driver`.
    pub(crate) fn issue_token(&mut self, app: AppId, driver: ViewerId) -> String {
        self.tokens_minted += 1;
        let n = self.tokens_minted;
        // 128 bits of HMAC-SHA256 under the session's secret key: knowing
        // tokens it was given tells an app nothing about others.
        let token: String = hmac_sha256(&self.token_key, &n.to_le_bytes())[..16].iter().map(|b| format!("{b:02x}")).collect();
        self.tokens.retain(|_, (_, at, _)| self.now.saturating_sub(*at) <= TOKEN_LIFETIME_US);
        // At the app's limit its oldest token goes (other apps' stay).
        let mine = || self.tokens.iter().filter(|(_, t)| t.2 == app);
        if mine().count() >= self.limits.tokens_per_app
            && let Some(oldest) = mine().min_by_key(|(_, t)| t.1).map(|(k, _)| k.clone())
        {
            self.tokens.remove(&oldest);
        }
        self.tokens.insert(token.clone(), (driver, self.now, app));
        token
    }

    /// Spends a token: the viewer it was minted for, if it's still valid and
    /// that viewer still drives.
    fn spend_token(&mut self, token: &str) -> Option<ViewerId> {
        let (viewer, at, _) = self.tokens.remove(token)?;
        (self.now.saturating_sub(at) <= TOKEN_LIFETIME_US && self.driver() == Some(viewer)).then_some(viewer)
    }

    /// The v0 app messages (the rest are in `on_app`).
    pub(crate) fn app_v0(&mut self, app: AppId, msg: ap::AppMessage, out: &mut Vec<Effect>) -> Result<(), String> {
        let id_of = |s: &Self, window: ap::LocalWindow| s.windows.id_of(app, window).ok_or_else(|| format!("no window {window}"));
        match msg {
            ap::AppMessage::SetMenuBar { window, menu } => {
                let id = self.windows.update(app, window, |w| w.menu_bar = menu.clone()).map_err(|e| e.to_string())?;
                self.to_viewers_of(id, out, |_| vp::HostMessage::WindowMenuBar { window: id, menu: menu.clone() });
            }
            ap::AppMessage::SetActions { actions } => self.set_actions(app, actions, out),
            ap::AppMessage::SetWindowIcon { window, icon } => {
                let id = self.windows.update(app, window, |w| w.icon = icon.clone()).map_err(|e| e.to_string())?;
                self.to_viewers_of(id, out, |_| vp::HostMessage::WindowIcon { window: id, icon: icon.clone() });
            }
            ap::AppMessage::ShowMenu { window, menu, items, anchor, input_serial } => {
                let id = id_of(self, window)?;
                match self.driver().and_then(|v| self.viewers.get(&v).map(|s| (v, s.log.seq_at(input_serial)))) {
                    // Past the window's limit of open menus, answered closed.
                    Some(_)
                        if !self.menus.contains_key(&(id, menu))
                            && self.menus.range((id, 0)..=(id, u32::MAX)).count() >= self.limits.menus_per_window =>
                    {
                        out.push(Effect::ToApp(app, ap::HostMessage::MenuClosed { window, menu }))
                    }
                    Some((viewer, input_seq)) => {
                        self.menus.insert((id, menu), viewer);
                        out.push(Effect::ToViewer(viewer, vp::HostMessage::ShowMenu { window: id, menu, items, anchor, input_seq }));
                    }
                    None => out.push(Effect::ToApp(app, ap::HostMessage::MenuClosed { window, menu })),
                }
            }
            ap::AppMessage::SetTextField { window, field, input_serial } => {
                let stored = field.enabled.then(|| (field.clone(), input_serial));
                let id = self.windows.update(app, window, |w| w.text_field = stored).map_err(|e| e.to_string())?;
                if let Some((viewer, input_seq)) = self.driver().and_then(|v| self.viewers.get(&v).map(|s| (v, s.log.seq_at(input_serial))))
                {
                    out.push(Effect::ToViewer(viewer, vp::HostMessage::TextField { window: id, field, input_seq }));
                }
            }
            ap::AppMessage::SetScrollAreas { window, areas } => {
                let id = self.windows.update(app, window, |w| w.scroll_areas = areas.clone()).map_err(|e| e.to_string())?;
                self.to_viewers_of(id, out, |_| vp::HostMessage::ScrollAreas { window: id, areas: areas.clone() });
            }
            ap::AppMessage::PointerConstraint { window, kind, region } => {
                let id = self.windows.update(app, window, |w| w.constraint = (kind, region)).map_err(|e| e.to_string())?;
                self.to_viewers_of(id, out, |_| vp::HostMessage::PointerConstraint { window: id, kind, region });
            }
            ap::AppMessage::WarpPointer { window, x, y } => {
                let id = id_of(self, window)?;
                if let Some(viewer) = self.driver() {
                    out.push(Effect::ToViewer(viewer, vp::HostMessage::WarpPointer { window: id, x, y }));
                }
            }
            ap::AppMessage::InhibitShortcuts { window, inhibit } => {
                let id = self.windows.update(app, window, |w| w.inhibit_shortcuts = inhibit).map_err(|e| e.to_string())?;
                self.to_viewers_of(id, out, |_| vp::HostMessage::ShortcutsInhibited { window: id, inhibit });
            }
            ap::AppMessage::RequestWindowState { window, state, on } => {
                use pw_proto::common::WindowState as S;
                let id = self
                    .windows
                    .update(app, window, |w| match state {
                        S::Fullscreen => w.wanted.fullscreen = on,
                        S::Maximized => w.wanted.maximized = on,
                        S::Minimized | S::None => {}
                    })
                    .map_err(|e| e.to_string())?;
                // The driving viewer decides (it sizes windows).
                if let Some(driver) = self.driver()
                    && self.viewers.get(&driver).is_some_and(|v| v.greeted && v.windows.contains_key(&id))
                {
                    out.push(Effect::ToViewer(driver, vp::HostMessage::WindowStateRequested { window: id, state, on }));
                }
            }
            ap::AppMessage::SetWindowStatus { window, record } => {
                let id = id_of(self, window)?;
                self.set_status(id, record, out);
            }
            // A drag's selection is offered by starting the drag.
            ap::AppMessage::ClipboardOffer { selection: Selection::Drag, .. } => {}
            ap::AppMessage::ClipboardOffer { selection, types, sensitive } => {
                let (apps, device, mut clip) = (self.greeted_apps(), self.driver(), Vec::new());
                self.clipboard.offer(
                    Party::App(app),
                    pw_clipboard::Offer { selection: to_clip(selection), types, sensitive },
                    &apps,
                    device,
                    &mut clip,
                );
                self.deliver_clipboard(clip, out);
            }
            ap::AppMessage::ClipboardData { request, data } => {
                let mut clip = Vec::new();
                self.clipboard.data(Party::App(app), request, data, &mut clip);
                self.deliver_clipboard(clip, out);
            }
            // Files a device offered, pasted: their contents pulled into
            // the session first (draft 47).
            ap::AppMessage::ClipboardRead { request, selection, mime } if self.pulls_files(selection, &mime).is_some() => {
                let from = self.pulls_files(selection, &mime).expect("checked");
                let mut files = Vec::new();
                if let Some(f) = &mut self.files {
                    f.paste(app, request, &mime, selection, from, &mut files);
                }
                self.deliver_files(files, out);
            }
            ap::AppMessage::ClipboardRead { request, selection, mime } => {
                let mut clip = Vec::new();
                self.clipboard.read(Party::App(app), request, to_clip(selection), mime, &mut clip);
                self.deliver_clipboard(clip, out);
            }
            ap::AppMessage::RequestActivationToken { request, input_serial } => {
                let token = self.mint_token(app, input_serial);
                out.push(Effect::ToApp(app, ap::HostMessage::ActivationToken { request, token }));
            }
            ap::AppMessage::Activate { window, token } => {
                let id = id_of(self, window)?;
                match self.spend_token(&token) {
                    Some(viewer) => out.push(Effect::ToViewer(viewer, vp::HostMessage::FocusWindow { window: id })),
                    None => self.to_viewers_of(id, out, |_| vp::HostMessage::DemandsAttention { window: id }),
                }
            }
            ap::AppMessage::RequestAttention { window } => {
                let id = id_of(self, window)?;
                self.to_viewers_of(id, out, |_| vp::HostMessage::DemandsAttention { window: id });
            }
            // The system bell (draft 36): to the viewers showing the window,
            // or every viewer for none; too soon after the last, dropped.
            ap::AppMessage::RingBell { window } => {
                let id = if window == 0 { 0 } else { id_of(self, window)? };
                let now = self.now;
                let Some(a) = self.apps.get_mut(&app) else { return Ok(()) };
                if a.last_bell_us.is_some_and(|last| now.saturating_sub(last) < crate::BELL_INTERVAL_US) {
                    return Ok(());
                }
                a.last_bell_us = Some(now);
                match id {
                    0 => {
                        for (&viewer, _) in self.viewers.iter().filter(|(_, v)| v.greeted) {
                            out.push(Effect::ToViewer(viewer, vp::HostMessage::Bell { window: 0 }));
                        }
                    }
                    id => self.to_viewers_of(id, out, |_| vp::HostMessage::Bell { window: id }),
                }
            }
            // The broker: a remembered grant is answered at once; anything
            // else waits for a controlling device to decide (SetPermission).
            ap::AppMessage::RequestCapability { capability, reason, scope } => {
                if self.permissions.ask(asker(&self.apps, app), capability, &scope, &reason, self.now) == pw_permissions::Asked::Granted {
                    out.push(Effect::ToApp(app, ap::HostMessage::CapabilityResult { capability, granted: true }));
                }
            }
            ap::AppMessage::A11yAnnounce { window, text, assertive } => {
                let id = id_of(self, window)?;
                let system = self.apps.get(&app).is_some_and(|a| a.system);
                for (&viewer, _) in self.viewers.iter().filter(|(_, v)| v.greeted && v.screen_reader) {
                    out.push(Effect::ToViewer(
                        viewer,
                        vp::HostMessage::A11yAnnouncement { window: id, text: text.clone(), assertive, system },
                    ));
                }
            }
            ap::AppMessage::SetAppId { window, app_id } => {
                let app_id = match app_id.is_empty() {
                    true => self.apps.get(&app).map(|a| a.app_id.clone()).unwrap_or_default(),
                    false => app_id,
                };
                let id = self.windows.update(app, window, |w| w.app_id = app_id.clone()).map_err(|e| e.to_string())?;
                self.to_viewers_of(id, out, |_| vp::HostMessage::WindowAppId { window: id, app_id: app_id.clone() });
            }
            ap::AppMessage::SetCursor { window, cursor } => {
                let id = id_of(self, window)?;
                self.set_cursor(id, cursor, out);
            }
            ap::AppMessage::StartDrag { window, types, actions, icon } => {
                let id = id_of(self, window)?;
                self.start_drag(app, id, types, actions, icon, out);
            }
            ap::AppMessage::DragFeedback { window, accepted_type, action } => {
                let id = id_of(self, window)?;
                self.drag_feedback(app, id, &accepted_type, action, out);
            }
            ap::AppMessage::FinishDrop { window, action } => {
                let id = id_of(self, window)?;
                self.finish_drop(app, id, action, out);
            }
            ap::AppMessage::SetPositioner { window, positioner } => {
                let id = id_of(self, window)?;
                if self.windows.get(id).is_some_and(|w| w.positioner.is_none()) {
                    return Err(format!("window {window} isn't a popup: it has no positioner to change"));
                }
                self.windows.update(app, window, |w| w.new_rules(positioner)).map_err(|e| e.to_string())?;
                let rules = self.windows.get(id).map_or(0, |w| w.rules);
                self.to_viewers_of(id, out, |_| vp::HostMessage::WindowPositioner { window: id, positioner, rules });
            }
            other => unreachable!("handled in on_app: {other:?}"),
        }
        Ok(())
    }

    /// The v0 viewer messages (the rest are in `on_viewer`).
    pub(crate) fn viewer_v0(&mut self, viewer: ViewerId, msg: vp::ViewerMessage, out: &mut Vec<Effect>) {
        let driving = self.driver() == Some(viewer);
        match msg {
            vp::ViewerMessage::MenuChoice { window, menu, item } => {
                if self.menus.get(&(window, menu)) != Some(&viewer) {
                    return;
                }
                self.menus.remove(&(window, menu));
                if let Some(w) = self.windows.get(window) {
                    let msg = match item {
                        0 => ap::HostMessage::MenuClosed { window: w.local, menu },
                        item => ap::HostMessage::MenuChosen { window: w.local, menu, item },
                    };
                    out.push(Effect::ToApp(w.app, msg));
                }
            }
            // A menu bar's choice (draft 44): from the driving viewer, of an
            // item the bar has that can be chosen, told to apps that can
            // tell it from a menu's (an app before draft 44 can't).
            vp::ViewerMessage::InvokeAction { app_id, action } => self.invoke_action(viewer, &app_id, &action, out),
            vp::ViewerMessage::MenuBarChoice { window, item } => {
                let Some(w) = self.windows.get(window).filter(|_| driving) else { return };
                let speaks = self.apps.get(&w.app).is_some_and(|a| a.version >= MENU_BAR_DRAFT);
                if speaks && choosable(&w.menu_bar, item, 0) {
                    out.push(Effect::ToApp(w.app, ap::HostMessage::MenuBarChosen { window: w.local, item }));
                }
            }
            // A placement by rules since replaced crossed the new ones (it
            // would move the popup back, and GTK closes a popup told so);
            // the viewer places it again by them.
            vp::ViewerMessage::PopupPlaced { window, geometry, rules } => {
                let current = |w: &&Window| rules == 0 || rules == w.rules;
                if let Some(w) = self.windows.get(window).filter(|w| driving && w.positioner.is_some()).filter(current) {
                    out.push(Effect::ToApp(w.app, ap::HostMessage::PopupConfigured { window: w.local, geometry }));
                }
            }
            vp::ViewerMessage::ConstraintChanged { window, active } => {
                if let Some(w) = self.windows.get(window) {
                    out.push(Effect::ToApp(w.app, ap::HostMessage::PointerConstraintChanged { window: w.local, active }));
                }
            }
            vp::ViewerMessage::KeyboardLayout(layout) => {
                let seat = self.viewers.get_mut(&viewer).map_or(0, |state| {
                    state.keyboard = Some(layout.clone());
                    state.seat
                });
                // A seat of another person's types by its own (draft 50).
                if seat != 0 {
                    let msg = ap::HostMessage::SeatKeyboardLayout { seat, layout: layout.clone() };
                    for app in self.greeted_apps() {
                        if self.apps.get(&app).is_some_and(|a| a.version >= SEAT_LAYOUT_DRAFT) {
                            out.push(Effect::ToApp(app, msg.clone()));
                        }
                    }
                }
                if driving {
                    self.layout_told = true;
                    self.to_greeted_apps(out, ap::HostMessage::KeyboardLayout(layout));
                }
            }
            vp::ViewerMessage::ClipboardOffer { selection: Selection::Drag, .. } => {}
            vp::ViewerMessage::DragOver { window, x, y, types, actions } => self.drag_over(viewer, window, (x, y), types, actions, out),
            vp::ViewerMessage::DragLeave { window } => self.drag_leave(viewer, window, out),
            vp::ViewerMessage::Drop { window, x, y, action } => self.drop_on(viewer, window, x, y, action, out),
            vp::ViewerMessage::DragDone { action } => self.drag_done(viewer, action, out),
            vp::ViewerMessage::ClipboardOffer { selection, types } if driving => {
                let (apps, mut clip) = (self.greeted_apps(), Vec::new());
                self.clipboard.offer(
                    Party::Viewer(viewer),
                    pw_clipboard::Offer { selection: to_clip(selection), types, sensitive: false },
                    &apps,
                    None,
                    &mut clip,
                );
                self.deliver_clipboard(clip, out);
            }
            // An answer too big for one message, in parts (draft 46).
            vp::ViewerMessage::ClipboardPart { request, data } => {
                if let Some(state) = self.viewers.get_mut(&viewer) {
                    state.joining.part(request, &data);
                }
            }
            vp::ViewerMessage::FileData { read, data } => {
                let mut files = Vec::new();
                if let Some(f) = &mut self.files {
                    f.data(viewer, read, data, &mut files);
                }
                self.deliver_files(files, out);
            }
            vp::ViewerMessage::ClipboardData { request, data } => {
                let data = match self.viewers.get_mut(&viewer) {
                    Some(state) => state.joining.last(request, data),
                    None => data,
                };
                let mut clip = Vec::new();
                self.clipboard.data(Party::Viewer(viewer), request, data, &mut clip);
                self.deliver_clipboard(clip, out);
            }
            // An app's copied files read as a file list (draft 48): made by
            // the session, which serves them.
            vp::ViewerMessage::ClipboardRead { request, selection, mime }
                if driving
                    && mime == pw_proto::records::FILE_LIST
                    && self.serving.is_some()
                    && matches!(self.clipboard.owner(to_clip(selection)), Some(Party::App(_))) =>
            {
                let types = self.clipboard.types(to_clip(selection)).to_vec();
                let mut serve = Vec::new();
                if let Some(s) = &mut self.serving {
                    s.ask(viewer, request, selection, &types, &mut serve);
                }
                self.deliver_serving(serve, out);
            }
            vp::ViewerMessage::FileRead { read, transfer, entry, offset, length } => {
                let mut serve = Vec::new();
                match &mut self.serving {
                    Some(s) if driving => s.read(viewer, pw_files::serve::FileRead { read, transfer, entry, offset, length }, &mut serve),
                    _ => serve.push(pw_files::serve::ServeEffect::Data { to: viewer, read, data: None }),
                }
                self.deliver_serving(serve, out);
            }
            vp::ViewerMessage::ClipboardRead { request, selection, mime } => {
                let mut clip = Vec::new();
                if driving {
                    self.clipboard.read(Party::Viewer(viewer), request, to_clip(selection), mime, &mut clip);
                } else {
                    clip.push(Clip::Contents { to: Party::Viewer(viewer), request, data: None });
                }
                self.deliver_clipboard(clip, out);
            }
            // A device that isn't driving keeps its clipboard to itself.
            vp::ViewerMessage::ClipboardOffer { .. } => {}
            vp::ViewerMessage::SetTheme(theme) => self.set_theme(*theme, out),
            vp::ViewerMessage::SetAccessibilitySettings(settings) => {
                self.settings = settings;
                self.records_changed(false, out);
            }
            vp::ViewerMessage::SetLayout(record) => {
                // Only the authority writes it, naming windows that exist (one
                // removed meanwhile makes it stale: the next update fixes it).
                if self.layout_authority == Some(viewer) && layout_windows(&record).iter().all(|&w| self.windows.get(w).is_some()) {
                    self.layout = record;
                    self.broadcast_layout(out);
                }
            }
            vp::ViewerMessage::ClaimLayout => {
                // A desktop-mode viewer: authority while it drives (and now if nobody holds it).
                if let Some(v) = self.viewers.get_mut(&viewer) {
                    v.desktop = true;
                }
                if self.layout_authority.is_none_or(|a| !self.viewers.contains_key(&a)) || self.driver() == Some(viewer) {
                    self.layout_authority = Some(viewer);
                }
                self.broadcast_layout(out);
            }
            vp::ViewerMessage::Control(request) => self.control_request(viewer, request, out),
            // The geometry tier: only for a running screen reader, only text
            // runs the tree has (the app needn't trust viewers' ids).
            vp::ViewerMessage::A11yGeometry { window, nodes } => {
                let reading = self.viewers.get(&viewer).is_some_and(|v| v.screen_reader);
                let (Some(tree), Some(w), true) = (self.trees.get(&window), self.windows.get(window), reading) else { return };
                let nodes: Vec<u64> = nodes.into_iter().filter(|&n| tree.get(n).is_some_and(|n| n.role == "TextRun")).collect();
                if !nodes.is_empty() {
                    out.push(Effect::ToApp(w.app, ap::HostMessage::A11yGeometryRequest { window: w.local, nodes }));
                }
            }
            other => unreachable!("handled in on_viewer: {other:?}"),
        }
    }

    /// Runs a control-channel command (decision 15).
    /// Carries out a control request (from a viewer or a control client) and replies.
    /// A window as it is, its held picture (draft 38) copied in first.
    fn taken_in(&mut self, id: WindowId, out: &mut Vec<Effect>) -> Option<pw_windows::Window> {
        self.take_in(id, out);
        self.windows.get(id).cloned()
    }

    pub(crate) fn control_request(&mut self, viewer: ViewerId, request: vp::ControlRequest, out: &mut Vec<Effect>) {
        let result = if self.viewers.get(&viewer).is_some_and(|v| v.view_only) {
            vp::control_reply::Result::Error("this device may only watch the session".into())
        } else {
            self.control(viewer, request.command, out)
        };
        out.push(Effect::ToViewer(viewer, vp::HostMessage::ControlReply(vp::ControlReply { id: request.id, result: Some(result) })));
    }

    /// An app's control-channel command (draft 21): each behind its
    /// capability; devices' and permissions' commands aren't for apps.
    pub(crate) fn app_control(&mut self, app: AppId, request: vp::ControlRequest, out: &mut Vec<Effect>) {
        use pw_proto::common::Capability;
        use vp::{control_reply::Result as R, control_request::Command};
        let needs = match &request.command {
            Some(
                Command::ListWindows(_)
                | Command::Focus(_)
                | Command::Close(_)
                | Command::ForceQuit(_)
                | Command::Move(_)
                | Command::Resize(_)
                | Command::SwitchWorkspace(_),
            ) => Some(Capability::WindowControl),
            Some(Command::Input(_)) => Some(Capability::InputInjection),
            Some(Command::Screenshot(_) | Command::PickColor(_)) => Some(Capability::ScreenCapture),
            Some(Command::SetTheme(_)) => Some(Capability::Theme),
            _ => None,
        };
        // Whether it acts on another app's window (rather than listing them
        // or reading and setting the theme).
        let acts = !matches!(request.command, Some(Command::ListWindows(_) | Command::GetTheme(_) | Command::SetTheme(_)) | None);
        // The window it acts on, if one.
        let target = match &request.command {
            Some(Command::Focus(c) | Command::Close(c) | Command::ForceQuit(c) | Command::Screenshot(c)) => Some(c.window),
            Some(Command::Move(m)) => Some(m.window),
            Some(Command::Resize(r)) => Some(r.window),
            Some(Command::PickColor(p)) => Some(p.window),
            Some(Command::Input(i)) => Some(i.window),
            _ => None,
        };
        let result = match needs {
            // Every app is told the theme anyway.
            None if matches!(request.command, Some(Command::GetTheme(_))) => R::Theme(Box::new(self.theme.clone())),
            None => R::Error("only devices that control the session may do that".into()),
            Some(c) if !self.permissions.granted(asker(&self.apps, app), c) => {
                R::Error(format!("{} isn't granted to this app (RequestCapability first)", pw_permissions::name(c)))
            }
            // A grant scoped to some apps reaches only their windows.
            Some(c) if target.is_some_and(|w| !self.permissions.reaches(asker(&self.apps, app), c, self.window_app_id(w))) => R::Error(
                format!("{} isn't granted for that window's app ({})", pw_permissions::name(c), self.window_app_id(target.unwrap_or(0))),
            ),
            // Listing shows only the windows the grant reaches.
            Some(c) if matches!(request.command, Some(Command::ListWindows(_))) => match self.control(ViewerId(0), request.command, out) {
                R::Windows(mut list) => {
                    list.windows.retain(|w| self.permissions.reaches(asker(&self.apps, app), c, &w.app_id));
                    R::Windows(list)
                }
                other => other,
            },
            // The host's own windows (the permission prompt, the lock screen)
            // answer only the user's devices: an app that could click the
            // prompt could grant itself anything.
            Some(_) if target.is_some_and(|w| self.system_window(w)) => R::Error("the host's own windows answer only the user".into()),
            // Apps aren't devices: the commands that care which viewer asked don't reach here.
            Some(_) => self.control(ViewerId(0), request.command, out),
        };
        if acts && !matches!(result, R::Error(_)) {
            self.acted(app, out);
        }
        out.push(Effect::ToApp(app, ap::HostMessage::HostControlReply(vp::ControlReply { id: request.id, result: Some(result) })));
    }

    fn control(
        &mut self,
        viewer: ViewerId,
        command: Option<vp::control_request::Command>,
        out: &mut Vec<Effect>,
    ) -> vp::control_reply::Result {
        use vp::{control_reply::Result as R, control_request::Command};
        let err = |m: &str| R::Error(m.to_string());
        let Some(command) = command else { return err("no command") };
        let window = |s: &Self, id: WindowId| s.windows.get(id).cloned();
        match command {
            // For a launch (hostctl token): minted from the driving viewer's
            // recent input, any of it; counted against app 0's limit.
            Command::MintActivationToken(_) => match self.mint_from_input(AppId(0), None) {
                Some(token) => R::ActivationToken(token),
                None => err("no recent input on the driving viewer to mint a token from"),
            },
            Command::PairDevice(p) => match self.identity.as_mut() {
                None => err("this host doesn't pair devices"),
                Some(identity) => {
                    let role = if p.view_only { Role::View } else { Role::Control };
                    let code = identity.new_code(role, &p.name, self.now);
                    R::PairingCode(vp::PairingCode { code, expires_in_s: (pw_identity::CODE_LIFETIME_US / 1_000_000) as u32 })
                }
            },
            Command::ListDevices(_) => match &self.identity {
                None => err("this host doesn't pair devices"),
                Some(identity) => {
                    let asking = self.viewers.get(&viewer).and_then(|v| v.device);
                    R::Devices(vp::DeviceList {
                        devices: identity
                            .devices()
                            .iter()
                            .map(|d| vp::DeviceInfo {
                                id: d.id(),
                                name: d.name.clone(),
                                view_only: d.role == Role::View,
                                this_device: asking == Some(d.key),
                            })
                            .collect(),
                    })
                }
            },
            Command::RevokeDevice(id) => {
                let Some(identity) = self.identity.as_mut() else { return err("this host doesn't pair devices") };
                let Some(key) = identity.revoke(&id) else { return err("no single paired device has that id") };
                out.push(Effect::StoreDevices(identity.devices().to_vec()));
                // Its live connections end now.
                let live: Vec<ViewerId> = self.viewers.iter().filter(|(_, v)| v.device == Some(key)).map(|(&id, _)| id).collect();
                for id in live {
                    self.close_viewer(id, "this device was unpaired".into(), out);
                }
                R::Ok(true)
            }
            Command::GetTheme(_) => R::Theme(Box::new(self.theme.clone())),
            Command::GetStats(_) => {
                R::Stats(vp::HostStats { copied_into_windows: self.windows.copied_bytes(), copied_into_slots: self.copied_into_slots })
            }
            // Checked when decoded (pw_proto::records::control).
            Command::SetTheme(theme) => {
                self.set_theme(*theme, out);
                R::Ok(true)
            }
            Command::ListPermissions(_) => R::Permissions(vp::PermissionList {
                grants: self
                    .permissions
                    .grants()
                    .into_iter()
                    .map(|g| vp::AppCapability {
                        scope: Some(g.scope.to_wire(self.now)),
                        program: g.scope.program.clone(),
                        app_id: g.app_id,
                        capability: g.capability as i32,
                    })
                    .collect(),
                pending: self
                    .permissions
                    .pending()
                    .iter()
                    .map(|p| vp::PendingCapability {
                        app_id: p.app_id.clone(),
                        capability: p.capability as i32,
                        reason: p.reason.clone(),
                        scope: Some(p.scope.clone()),
                        program: p.program.clone(),
                        allowed_for: p.allowed_for.clone(),
                    })
                    .collect(),
                log: self.permissions.log().cloned().collect(),
            }),
            Command::SetPermission(p) => {
                let Ok(capability) = pw_proto::common::Capability::try_from(p.capability) else { return err("no such capability") };
                let scope = p.scope.unwrap_or_default();
                if pw_proto::records::grant_scope(&scope).is_err() {
                    return err("a grant names at most 16 apps");
                }
                // Granted by app id from a controlling device: any program.
                match self.decide(&p.app_id, capability, p.granted, &scope, "", out) {
                    Err(e) => err(e),
                    Ok(()) => R::Ok(true),
                }
            }
            Command::ListWindows(_) => R::Windows(vp::WindowList {
                windows: self
                    .windows
                    .iter()
                    .map(|w| vp::WindowInfo {
                        window: w.id,
                        title: w.title.clone(),
                        app_id: self.apps.get(&w.app).map(|a| a.app_id.clone()).unwrap_or_default(),
                        width: w.width,
                        height: w.height,
                        role: w.role as i32,
                        parent: w.parent,
                    })
                    .collect(),
            }),
            Command::Focus(c) => match (window(self, c.window), self.driver()) {
                (Some(_), Some(driver)) => {
                    out.push(Effect::ToViewer(driver, vp::HostMessage::FocusWindow { window: c.window }));
                    R::Ok(true)
                }
                (None, _) => err("no such window"),
                (_, None) => err("no viewer to focus it on"),
            },
            Command::Close(c) => match window(self, c.window) {
                Some(w) => {
                    out.push(Effect::ToApp(w.app, ap::HostMessage::CloseRequested { window: w.local }));
                    R::Ok(true)
                }
                None => err("no such window"),
            },
            Command::ForceQuit(c) => match window(self, c.window) {
                Some(w) => {
                    self.close_app(w.app, "force-quit through the control channel".into(), out);
                    R::Ok(true)
                }
                None => err("no such window"),
            },
            Command::Move(m) => {
                if window(self, m.window).is_none() {
                    return err("no such window");
                }
                let Some(ws) = self.layout.workspaces.iter_mut().find(|ws| ws.id == self.layout.active_workspace) else {
                    return err("no active workspace in the layout");
                };
                let (w, h) = self.windows.get(m.window).map_or((0, 0), |w| (w.width, w.height));
                let rect = pw_proto::common::Rect { x: m.x, y: m.y, width: f64::from(w), height: f64::from(h) };
                match ws.floating.iter_mut().find(|f| f.window == m.window) {
                    Some(f) => f.rect = Some(rect),
                    None => ws.floating.push(vp::FloatingWindow { window: m.window, rect: Some(rect) }),
                }
                self.broadcast_layout(out);
                R::Ok(true)
            }
            Command::Resize(r) => {
                if !(1..=MAX_DIMENSION).contains(&r.width) || !(1..=MAX_DIMENSION).contains(&r.height) {
                    return err("size out of range");
                }
                let (scale, states) = self.windows.get(r.window).map(|w| (w.scale, w.states)).unwrap_or((1.0, Default::default()));
                match self.windows.configure(r.window, r.width, r.height, scale, states) {
                    Ok(w) => {
                        out.push(Effect::ToApp(
                            w.app,
                            ap::HostMessage::Configure { window: w.local, width: r.width, height: r.height, scale, states },
                        ));
                        R::Ok(true)
                    }
                    Err(_) => err("no such window"),
                }
            }
            Command::SwitchWorkspace(id) => {
                if !self.layout.workspaces.iter().any(|ws| ws.id == id) {
                    return err("no such workspace");
                }
                self.layout.active_workspace = id;
                self.broadcast_layout(out);
                R::Ok(true)
            }
            Command::Screenshot(c) => match self.taken_in(c.window, out).and_then(|w| w.picture) {
                Some(p) => R::Screenshot(vp::Screenshot {
                    width: p.pixels.width(),
                    height: p.pixels.height(),
                    format: p.format.to_wire_value(),
                    pixels: p.pixels.to_packed().into(),
                }),
                None => err("no such window, or nothing drawn yet"),
            },
            Command::PickColor(c) => match self.taken_in(c.window, out).and_then(|w| w.picture) {
                Some(p) if c.x < p.pixels.width() && c.y < p.pixels.height() => {
                    let px = &p.pixels.row(c.y as usize)[c.x as usize * 4..][..4];
                    let alpha = if p.format == PixelFormat::Bgra8888Premultiplied { px[3] } else { 0xff };
                    R::Color(u32::from_be_bytes([px[2], px[1], px[0], alpha]))
                }
                _ => err("no such pixel"),
            },
            Command::Input(i) => match (window(self, i.window), pw_proto::common::InputEvent::from_wire(i.event)) {
                (Some(w), Ok(event)) => {
                    self.last_serial += 1;
                    let _ = viewer;
                    out.push(Effect::ToApp(w.app, ap::HostMessage::Input { window: w.local, serial: self.last_serial, event, seat: 0 }));
                    R::Ok(true)
                }
                (None, _) => err("no such window"),
                (_, Err(_)) => err("not an input event"),
            },
        }
    }
}

/// What a window's records cost against [`Limits::status_bytes`]: their
/// text, and a fixed amount each.
fn status_bytes(records: &pw_status::Records) -> usize {
    records.iter().map(|r| 64 + r.id.len() + r.app.len() + r.title.len() + r.message.len()).sum()
}

impl<C: Compressor, S: SharedMemory, A: AudioCodec, V: VideoCodec> Session<C, S, A, V> {
    /// Whether the window is the host's own (a system client's: the
    /// permission prompt, the lock screen).
    pub(crate) fn system_window(&self, id: WindowId) -> bool {
        self.windows.get(id).is_some_and(|w| self.apps.get(&w.app).is_some_and(|a| a.system))
    }

    /// The app id of the window's app (as ListWindows names it; empty if none).
    pub(crate) fn window_app_id(&self, id: WindowId) -> &str {
        self.windows.get(id).and_then(|w| self.apps.get(&w.app)).map_or("", |a| a.app_id.as_str())
    }
}

/// HMAC-SHA256 (RFC 2104) of `message` under `key` (32 bytes, under SHA-256's
/// 64-byte block).
fn hmac_sha256(key: &[u8; 32], message: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let (mut inner, mut outer) = ([0x36u8; 64], [0x5cu8; 64]);
    for (i, k) in key.iter().enumerate() {
        inner[i] ^= k;
        outer[i] ^= k;
    }
    let inner = Sha256::new().chain_update(inner).chain_update(message).finalize();
    Sha256::new().chain_update(outer).chain_update(inner).finalize().into()
}

/// The draft that brought menu bars' choices.
const MENU_BAR_DRAFT: u32 = 44;
/// The draft whose apps join selection data sent in parts.
const PARTS_DRAFT: u32 = 46;
/// The draft whose apps hear each seat's keyboard layout.
const SEAT_LAYOUT_DRAFT: u32 = 50;
/// More than a ClipboardContents' fields and framing take besides its data.
const CONTENTS_OVERHEAD: usize = 64;
use pw_proto::records::CLIPBOARD_PART;

/// The deepest a menu's submenus are searched for a choice; an item deeper
/// isn't one (protobuf's own decoding stops at 100 levels).
const MAX_MENU_DEPTH: usize = 16;

/// Whether `item` is one of `menu`'s that can be chosen: there, enabled
/// (and every submenu on the way), not a separator or a submenu.
fn choosable(menu: &pw_proto::common::Menu, item: u32, depth: usize) -> bool {
    use pw_proto::common::MenuItemKind;
    if item == 0 || depth >= MAX_MENU_DEPTH {
        return false;
    }
    menu.items.iter().filter(|i| !i.disabled).any(|i| {
        let kind = MenuItemKind::try_from(i.kind).unwrap_or(MenuItemKind::Normal);
        match i.submenu.as_ref().filter(|s| kind == MenuItemKind::Submenu || !s.items.is_empty()) {
            Some(sub) => choosable(sub, item, depth + 1),
            None => i.id == item && kind != MenuItemKind::Separator && kind != MenuItemKind::Submenu,
        }
    })
}

#[cfg(test)]
mod hmac_tests {
    /// Against Python's `hmac` module for a 32-byte key.
    #[test]
    fn hmac_sha256_matches_a_reference() {
        let key: [u8; 32] = std::array::from_fn(|i| i as u8);
        let mac = super::hmac_sha256(&key, b"waymore");
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "9a14c4e312c32f0c978450ca4654c83d3e4ccc06e29b20f1b87b7304f4abd0b5");
    }
}

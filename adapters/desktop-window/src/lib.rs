//! Remote windows as native windows on a desktop, drawn on the CPU, with
//! their accessibility trees served to the platform's screen reader through
//! AccessKit from a mirror here, so no query crosses the network: per-window
//! mode, one native window per remote window, popups included.
//!
//! Two backends behind one presenter ([`DesktopPresenter`]):
//! - **Wayland** (`wayland.rs`, smithay-client-toolkit), on a Wayland
//!   desktop: popups are the desktop's own popups (xdg_popup, placed by the
//!   compositor from the app's rules, with its grab) and dialogs are
//!   children of their window (xdg_toplevel.set_parent), which winit can't
//!   do. Fractional scales are drawn at the exact scale (viewporter).
//! - **winit** (`winit_app.rs`, softbuffer) elsewhere (X11; Windows and
//!   macOS later): popups are borderless windows this viewer places itself
//!   ([`pw_viewer_sdk::place`]), override-redirect on X11.
//!
//! `PW_VIEWER_BACKEND=winit` picks winit on Wayland too.
//!
//! The presenter half runs on the viewer shell's thread and posts to the
//! event loop, which owns the main thread; the loop keeps only the newest
//! picture per window and draws it when the window can take one, so a slow
//! display skips pictures instead of queueing them. A picture is dropped as
//! soon as it's drawn (the compositor keeps showing the last buffer), so the
//! SDK can change the next one in place instead of copying it. Pictures are
//! scaled to the window by nearest neighbour when the window's scale isn't
//! the picture's.

// Elsewhere what only the Wayland backend reads (damage, app ids, its
// keysyms and AccessKit adapters) goes unused.
#![cfg_attr(not(all(unix, not(target_vendor = "apple"))), allow(dead_code))]

mod a11y;
#[cfg(all(unix, not(target_vendor = "apple")))]
pub mod appearance;
mod cursor;
pub mod desktop_mode;
pub mod echo;
mod files;
mod fit;
mod icon;
pub mod jump_list;
mod keys;
#[cfg(all(unix, not(target_vendor = "apple")))]
mod layout_table;
pub mod notify;
mod paint;
#[cfg(all(unix, not(target_vendor = "apple")))]
mod wayland;
#[cfg(windows)]
mod windows;
// Windows' clipboard images (tested everywhere).
#[cfg(any(windows, test))]
mod cf_html;
#[cfg(any(windows, test))]
mod clip_image;
mod offered;
#[cfg(windows)]
mod windows_clipboard;
#[cfg(windows)]
mod windows_drag;
#[cfg(windows)]
mod windows_grab;
#[cfg(windows)]
mod windows_jump;
#[cfg(windows)]
mod windows_layout;
#[cfg(windows)]
mod windows_menu;
#[cfg(windows)]
mod windows_notify;
#[cfg(windows)]
mod windows_render;
#[cfg(windows)]
mod windows_taskbar;
mod winit_app;
#[cfg(all(unix, not(target_vendor = "apple")))]
mod x11;
#[cfg(all(unix, not(target_vendor = "apple")))]
mod x11_clipboard;

use std::{collections::HashMap, sync::Arc};

use pw_proto::{
    common::{A11yUpdate, Positioner, Selection, StatusRecord, WindowRole},
    vp::WindowId,
};
use pw_viewer_sdk::{Presenter, RemoteWindow, UiEvent};
use tokio::sync::mpsc;

/// Logical pixels per wheel line.
const LINE_PIXELS: f64 = 40.0;

/// A picture to show: packed BGRX at `scale` buffer pixels per logical
/// pixel (premultiplied BGRA if `alpha`), with what's predicted over it.
struct Shown {
    width: u32,
    height: u32,
    scale: f64,
    pixels: Arc<Vec<u8>>,
    /// Its fourth byte is alpha: the window has transparent parts (a menu's
    /// rounded corners), shown so where the backend can.
    alpha: bool,
    text: Option<pw_viewer_sdk::predict::TextOverlay>,
    scroll: Option<Scroll>,
    /// What changed since the picture before it, in picture pixels (x, y,
    /// width, height); None: anything may have.
    damage: Option<[u32; 4]>,
    /// The colour filter painted over it (the settings' visual aid).
    filter: Option<pw_viewer_sdk::visual::Filter>,
}

/// A predicted scroll: the region's rows shifted up `offset` picture rows
/// (negative: down), the rows it uncovers from those remembered (by row
/// relative to the region's top).
struct Scroll {
    offset: i64,
    region: (u32, u32),
    rows: HashMap<i64, Vec<u8>>,
}

impl Scroll {
    /// The scroll predicted in `w`, if any, with the rows it uncovers (a few).
    fn of(w: &RemoteWindow) -> Option<Scroll> {
        w.scroll_prediction.zip(w.scroll_region()).map(|(offset, region)| {
            let len = i64::from(region.1 - region.0);
            let uncovered = if offset > 0 { len..len + offset } else { offset..0 };
            let rows = uncovered.filter_map(|r| w.remembered_row(r).map(|row| (r, row.to_vec()))).collect();
            Scroll { offset, region, rows }
        })
    }

    /// Picture row `y` as it shows under the scroll, `picture(r)` the
    /// picture's own row `r`: the row shifted into its place, or one the
    /// region showed before; None if neither is there.
    fn row<'a>(&'a self, y: usize, picture: impl Fn(usize) -> Option<&'a [u8]>) -> Option<&'a [u8]> {
        let (r0, r1) = (i64::from(self.region.0), i64::from(self.region.1));
        if !(r0..r1).contains(&(y as i64)) {
            return picture(y);
        }
        let from = y as i64 + self.offset;
        if (r0..r1).contains(&from) { picture(from as usize) } else { self.rows.get(&(from - r0)).map(Vec::as_slice) }
    }
}

/// A remote window to show.
struct NewNative {
    id: WindowId,
    title: String,
    app_id: String,
    width: u32,
    height: u32,
    role: WindowRole,
    parent: WindowId,
    positioner: Option<Positioner>,
    /// Which of its rules `positioner` is (draft 41): said with where it went.
    rules: u32,
    grab: bool,
}

impl NewNative {
    /// A popup or tooltip shown beside its parent (else a window of its own).
    fn is_popup(&self) -> bool {
        self.parent != 0 && self.positioner.is_some() && matches!(self.role, WindowRole::Popup | WindowRole::Tooltip)
    }
}

/// What a platform's accessibility layer asked of a window.
enum A11yRequest {
    InitialTree,
    Action(accesskit::ActionRequest),
    Deactivated,
}

enum Command {
    Add(NewNative),
    Cursor(WindowId, pw_proto::common::Cursor),
    /// A popup's new placement rules, and which they are (draft 41).
    Reposition(WindowId, Positioner, u32),
    /// The session's selection changed (its types).
    ClipboardOffered(Selection, Vec<String>),
    /// The host wants a type the device offered.
    ClipboardRequest(u32, Selection, String),
    /// The answer to the device's paste.
    ClipboardContents(u32, Option<Vec<u8>>),
    /// A session app's drag from this window: run it (types, actions, icon).
    DragStarted(WindowId, Vec<String>, u32, Option<pw_proto::common::CursorImage>),
    /// The target app's answer, or (`finished`) its end of a desktop drag.
    DragStatus(WindowId, bool, u32, bool),
    Remove(WindowId),
    /// Desktop mode's canvas covers the screen.
    Fullscreen(WindowId),
    /// The window's focused text field (decision 23; None: none), for the
    /// desktop's input method: its candidates by the caret, its edits
    /// around it.
    TextField(WindowId, Option<pw_proto::common::TextField>),
    /// The window's app asks to enter (or leave) a state (draft 34).
    State(WindowId, pw_proto::common::WindowState, bool),
    /// The window takes the desktop's keyboard shortcuts while it has the
    /// keys (its app asked: a VM client's, a remote desktop's), or no longer.
    Grab(WindowId, bool),
    /// A key Windows keeps, taken for the session by the keyboard grab.
    #[cfg(windows)]
    GrabbedKey(windows_grab::Grabbed),
    /// The window's app locks or confines the pointer (or lets it go).
    Constrain(WindowId, pw_proto::common::ConstraintKind),
    /// The window's menu bar (no items: none), drawn natively where the
    /// desktop has menu bars (Windows).
    MenuBar(WindowId, pw_proto::common::Menu),
    /// The window's icon (no pictures: none), shown as the desktop shows a
    /// window's (Windows' title bar and taskbar, X11's `_NET_WM_ICON`).
    Icon(WindowId, pw_proto::common::Icon),
    /// Show a menu natively at the rectangle (the window's logical pixels)
    /// and answer with the choice (Windows).
    ShowMenu(WindowId, u32, pw_proto::common::Menu, pw_proto::common::Rect),
    Title(WindowId, String),
    Present(WindowId, Shown),
    A11y(WindowId, A11yUpdate),
    Announce(WindowId, String, bool),
    /// Flash or badge the window (the desktop marks it urgent); don't focus it.
    Attention(WindowId),
    /// Show cursors at this size, logical pixels (None: the desktop's own;
    /// large cursors, decision 18).
    CursorSize(Option<f64>),
    /// Ring the desktop's bell, for the window (0: none; draft 36).
    Bell(WindowId),
    /// A visual alert: the window's next pictures are painted inverted for
    /// a moment ([`pw_viewer_sdk::visual::FLASH_MS`]); its picture follows.
    Flash(WindowId),
    /// Focus the window: the user clicked its notification (with the
    /// notification service's activation token, if it gave one).
    Activate(WindowId, Option<String>),
    /// Desktop mode: a window's tree update, grafted under the canvas
    /// (the canvas's id, the window's).
    GraftA11y(WindowId, WindowId, A11yUpdate),
    /// Desktop mode: where the windows are on the canvas, and which has the keys.
    GraftPlaces(WindowId, Vec<a11y::Place>, WindowId),
    /// Desktop mode: a window went.
    GraftGone(WindowId, WindowId),
    /// winit's AccessKit adapter (it names windows by winit's ids).
    AccessKit(accesskit_winit::Event),
    /// The Wayland backend's AccessKit adapters.
    Accessibility(WindowId, A11yRequest),
    Quit,
}

impl From<accesskit_winit::Event> for Command {
    fn from(event: accesskit_winit::Event) -> Self {
        Command::AccessKit(event)
    }
}

/// Where the presenter posts: the running backend's event loop.
#[derive(Clone)]
enum Sink {
    /// winit's, and whether it has the device's clipboard (an X display's).
    Winit(winit::event_loop::EventLoopProxy<Command>, bool),
    #[cfg(all(unix, not(target_vendor = "apple")))]
    Wayland(wayland::Sender),
}

impl Sink {
    /// Whether the device's clipboard is this backend's.
    fn has_clipboard(&self) -> bool {
        match self {
            Sink::Winit(_, clipboard) => *clipboard,
            #[cfg(all(unix, not(target_vendor = "apple")))]
            Sink::Wayland(_) => true,
        }
    }

    /// Whether the device's drags are: Wayland's, X11's with its
    /// clipboard (XDND's data is a selection), and Windows' (OLE's).
    fn has_drags(&self) -> bool {
        (cfg!(all(unix, not(target_vendor = "apple"))) && self.has_clipboard()) || cfg!(windows)
    }

    fn send(&self, command: Command) {
        match self {
            Sink::Winit(proxy, _) => {
                let _ = proxy.send_event(command);
            }
            #[cfg(all(unix, not(target_vendor = "apple")))]
            Sink::Wayland(sender) => {
                let _ = sender.send(command);
            }
        }
    }
}

/// The presenter: posts to the event loop. Cheap to clone.
#[derive(Clone)]
pub struct DesktopPresenter {
    sink: Sink,
    fonts: echo::Fonts,
    /// The apps hearing this device's microphone (empty: none), marked in
    /// every window's title while it's on. Shared by the clones.
    microphone: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    /// The apps in control (draft 25; empty: none), marked in every window's
    /// title while any are. Shared by the clones.
    in_control: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    /// What the input aids hold, in words ([`pw_viewer_sdk::aids::Held`];
    /// None: nothing), marked in every window's title. Shared by the clones.
    held: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// The desktop's notification service, if given one.
    notifier: Option<notify::Notifier>,
    /// The window that has the device's keys, kept by the backend.
    focus: Focus,
    /// The settings' colour filter, painted over every picture.
    filter: Option<pw_viewer_sdk::visual::Filter>,
    /// The menu bars sent to the backend, so one is sent again only when it
    /// changes (`window_changed` comes for every caret move too). Bound: one
    /// per window with a menu bar (the session's windows are bounded), each
    /// removed with its window.
    menu_bars: HashMap<WindowId, pw_proto::common::Menu>,
    /// The icons sent to the backend, likewise. Bound: one per window with
    /// an icon, each removed with its window.
    icons: HashMap<WindowId, pw_proto::common::Icon>,
    /// The text fields sent to the backend, likewise. Bound: one per window
    /// with a text field, each removed with its window.
    fields: HashMap<WindowId, pw_proto::common::TextField>,
    /// Files this device offered (draft 47), shared with the backend.
    files: offered::OfferedFiles,
    /// Where apps' files pulled for the device's pastes go (draft 48), if
    /// the viewer pulls them. Shared by the clones.
    file_store: Option<std::sync::Arc<std::sync::Mutex<FileStore>>>,
    /// Where apps' actions are offered (draft 49: Windows' jump lists), if
    /// given. Shared by the clones.
    jump_lists: Option<std::sync::Arc<jump_list::JumpLists>>,
}

/// Carries out the transfers folder's operations (the viewer's storage).
pub type FileStore = Box<dyn FnMut(&pw_files::Store) + Send>;

/// Which of the session's windows has the device's keys (none: another
/// program's), written by the backend's event loop and read by the
/// presenter to decide how to tell the user something.
#[derive(Clone, Default)]
pub(crate) struct Focus(std::sync::Arc<std::sync::atomic::AtomicU64>);

impl Focus {
    /// Window ids count from 1; 0 is none.
    pub(crate) fn set(&self, window: Option<WindowId>) {
        self.0.store(window.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn get(&self) -> Option<WindowId> {
        Some(self.0.load(std::sync::atomic::Ordering::Relaxed)).filter(|&w| w != 0)
    }
}

impl DesktopPresenter {
    /// The fonts predictive echo measures and draws with: give them to the
    /// viewer core (`Viewer::set_text_measure`).
    pub fn fonts(&self) -> echo::Fonts {
        self.fonts.clone()
    }

    /// Shows apps' notifications through the desktop's notification service.
    pub fn set_notifier(&mut self, notifier: notify::Notifier) {
        self.notifier = Some(notifier);
    }

    /// Offers apps' actions in their jump lists (draft 49; Windows).
    pub fn set_jump_lists(&mut self, lists: jump_list::JumpLists) {
        self.jump_lists = Some(std::sync::Arc::new(lists));
    }

    /// Where apps' files pulled for the device's pastes go (draft 48; with
    /// the viewer's `set_transfers`). Before the presenter is cloned.
    pub fn set_file_store(&mut self, store: FileStore) {
        self.file_store = Some(std::sync::Arc::new(std::sync::Mutex::new(store)));
    }

    /// Ends the event loop (the connection ended).
    pub fn quit(&self) {
        self.sink.send(Command::Quit);
    }
}

impl Presenter for DesktopPresenter {
    fn settings_changed(&mut self, settings: &pw_proto::common::AccessibilitySettings) {
        self.filter = pw_viewer_sdk::visual::Filter::from_setting(settings.color_filter);
    }

    fn state_requested(&mut self, w: &RemoteWindow, state: pw_proto::common::WindowState, on: bool) {
        // The desktop decides; its configure brings the states back with the size.
        if w.role == WindowRole::Toplevel && w.parent == 0 {
            self.sink.send(Command::State(w.id, state, on));
        }
    }

    fn window_added(&mut self, w: &RemoteWindow) {
        self.sink.send(Command::Add(NewNative {
            id: w.id,
            title: self.shown_title(w),
            app_id: w.app_id.clone(),
            width: w.width,
            height: w.height,
            role: w.role,
            parent: w.parent,
            positioner: w.positioner,
            rules: w.rules,
            grab: w.grab,
        }));
        self.present(w);
    }

    fn window_removed(&mut self, id: WindowId) {
        self.menu_bars.remove(&id);
        self.icons.remove(&id);
        self.fields.remove(&id);
        self.sink.send(Command::Remove(id));
        self.alert_gone(id);
    }

    fn title_changed(&mut self, w: &RemoteWindow) {
        self.sink.send(Command::Title(w.id, self.shown_title(w)));
    }

    fn microphone_in_use(&mut self, apps: &[String]) {
        *self.microphone.lock().unwrap() = apps.to_vec();
    }

    /// Marked in every window's title (the shell re-titles them), and said
    /// by the screen reader in the window with the keys when it begins.
    fn apps_in_control(&mut self, apps: &[String]) {
        let began = {
            let mut kept = self.in_control.lock().unwrap();
            let began = kept.is_empty() && !apps.is_empty();
            *kept = apps.to_vec();
            began
        };
        if began && let Some(window) = self.focus.get() {
            self.sink.send(Command::Announce(window, in_control_words(apps), true));
        }
    }

    /// Marked in every window's title (the shell re-titles them), and each
    /// change said by the screen reader in the window with the keys.
    fn aids_held(&mut self, held: &pw_viewer_sdk::aids::Held, before: &pw_viewer_sdk::aids::Held) {
        *self.held.lock().unwrap() = held.shown();
        if let (Some(told), Some(window)) = (held.told(before), self.focus.get()) {
            self.sink.send(Command::Announce(window, told, false));
        }
    }

    fn app_actions(&mut self, app_id: &str, actions: &[pw_proto::common::AppAction]) {
        if let Some(lists) = &self.jump_lists {
            lists.set(app_id, actions);
        }
    }

    fn notification(&mut self, n: &pw_viewer_sdk::Notification) {
        if let Some(notifier) = &self.notifier {
            notifier.send(notify::Command::Show(n.clone()));
        }
    }

    fn notification_withdrawn(&mut self, id: u64) {
        if let Some(notifier) = &self.notifier {
            notifier.send(notify::Command::Withdraw(id));
        }
    }

    fn window_changed(&mut self, w: &RemoteWindow) {
        self.sink.send(Command::Grab(w.id, w.inhibit_shortcuts));
        self.sink.send(Command::Constrain(w.id, w.constraint.0));
        let bar = &w.menu_bar;
        if self.menu_bars.get(&w.id).map_or(!bar.items.is_empty(), |sent| sent != bar) {
            if bar.items.is_empty() {
                self.menu_bars.remove(&w.id);
            } else {
                self.menu_bars.insert(w.id, bar.clone());
            }
            self.sink.send(Command::MenuBar(w.id, bar.clone()));
        }
        let icon = &w.icon;
        if self.icons.get(&w.id).map_or(!icon.images.is_empty(), |sent| sent != icon) {
            if icon.images.is_empty() {
                self.icons.remove(&w.id);
            } else {
                self.icons.insert(w.id, icon.clone());
            }
            self.sink.send(Command::Icon(w.id, icon.clone()));
        }
        let field = w.text_field.as_ref().map(|(f, _)| f).filter(|f| f.enabled);
        if self.fields.get(&w.id) != field {
            match field {
                Some(f) => self.fields.insert(w.id, f.clone()),
                None => self.fields.remove(&w.id),
            };
            self.sink.send(Command::TextField(w.id, field.cloned()));
        }
    }

    fn show_menu(&mut self, w: &RemoteWindow, menu: u32, items: &pw_proto::common::Menu, anchor: pw_proto::common::Rect) {
        self.sink.send(Command::ShowMenu(w.id, menu, items.clone(), anchor));
    }

    fn present(&mut self, w: &RemoteWindow) {
        if let Some(p) = &w.picture {
            // A predicted scroll takes the rows it uncovers along (a few).
            let scroll = Scroll::of(w);
            let shown = Shown {
                width: p.width,
                height: p.height,
                scale: p.scale,
                pixels: p.pixels.clone(),
                alpha: p.alpha(),
                text: w.text_prediction.clone(),
                scroll,
                // The frame's changed rows (a repeat for a prediction-only redraw: harmless).
                damage: p.damage,
                filter: self.filter,
            };
            self.sink.send(Command::Present(w.id, shown));
        }
    }

    fn accessibility_changed(&mut self, w: &RemoteWindow, update: &A11yUpdate) {
        self.sink.send(Command::A11y(w.id, update.clone()));
    }

    fn announce(&mut self, w: &RemoteWindow, text: &str, assertive: bool) {
        self.sink.send(Command::Announce(w.id, text.to_string(), assertive));
    }

    /// The app spent an activation token the person's act gave it (a
    /// launch, an action invoked): the window comes forward as the desktop
    /// allows (Windows: winit takes the foreground; Wayland: a token is
    /// asked for, so the desktop may only mark it).
    fn focus(&mut self, w: &RemoteWindow) {
        self.sink.send(Command::Activate(w.id, None));
    }

    fn demand_attention(&mut self, w: &RemoteWindow) {
        self.sink.send(Command::Attention(w.id));
    }

    fn bell(&mut self, w: Option<&RemoteWindow>) {
        self.sink.send(Command::Bell(w.map_or(0, |w| w.id)));
    }

    fn flash(&mut self, w: &RemoteWindow) {
        self.sink.send(Command::Flash(w.id));
        self.present(w);
    }

    fn status_changed(&mut self, w: &RemoteWindow, record: &StatusRecord, before: Option<&StatusRecord>) {
        self.sink.send(Command::Title(w.id, self.shown_title(w)));
        let focused = self.focus.get() == Some(w.id);
        self.tell(w.id, w, record, before, focused);
    }

    fn app_id_changed(&mut self, w: &RemoteWindow) {
        // Both backends set a window's app id only as it's made.
        tracing::debug!(window = w.id, app_id = %w.app_id, "app id changed; the native window keeps its first");
    }

    fn cursor(&mut self, w: &RemoteWindow, cursor: &pw_proto::common::Cursor) {
        self.sink.send(Command::Cursor(w.id, cursor.clone()));
    }

    fn clipboard_offered(&mut self, selection: Selection, types: &[String]) {
        // The session's file list is the viewer's to read (draft 48): the
        // device's programs see the paths' types, pasted through it.
        let types = types.iter().filter(|t| *t != pw_proto::records::FILE_LIST).cloned().collect();
        self.sink.send(Command::ClipboardOffered(selection, types));
    }

    fn file_store(&mut self, op: &pw_files::Store) {
        if let Some(store) = &self.file_store
            && let Ok(mut store) = store.lock()
        {
            store(op);
        }
    }

    /// The Wayland backend has the desktop's clipboard, and winit an X
    /// display's or Windows'; winit elsewhere has none, but answers for
    /// files dragged in from the desktop.
    fn clipboard_request(&mut self, request: u32, selection: Selection, mime: &str) -> bool {
        let answers = self.sink.has_clipboard() || selection == Selection::Drag;
        if answers {
            self.sink.send(Command::ClipboardRequest(request, selection, mime.to_string()));
        }
        answers
    }

    fn clipboard_contents(&mut self, request: u32, data: Option<&[u8]>) {
        self.sink.send(Command::ClipboardContents(request, data.map(<[u8]>::to_vec)));
    }

    /// Files this device offered, read where they are (draft 47).
    fn file_read(&mut self, read: u32, transfer: u32, entry: u32, offset: u64, length: u32) -> bool {
        self.files.read(read, transfer, entry, offset, length)
    }

    /// The Wayland backend runs drags on the desktop, and winit on an X
    /// display (with its clipboard: XDND's data is a selection) and on
    /// Windows; winit elsewhere has none.
    fn drag_started(&mut self, w: &RemoteWindow, types: &[String], actions: u32, icon: Option<&pw_proto::common::CursorImage>) -> bool {
        let runs = self.sink.has_drags();
        if runs {
            // The file list is the viewer's to read, as the clipboard's.
            let types = types.iter().filter(|t| *t != pw_proto::records::FILE_LIST).cloned().collect();
            self.sink.send(Command::DragStarted(w.id, types, actions, icon.cloned()));
        }
        runs
    }

    fn drag_status(&mut self, window: WindowId, accepted: bool, action: u32, finished: bool) {
        // Read by Windows' drop targets, which may be answering in Windows'
        // modal loop, where the command below waits.
        #[cfg(windows)]
        windows_drag::status(window, accepted, action);
        self.sink.send(Command::DragStatus(window, accepted, action, finished));
    }

    fn repositioned(&mut self, w: &RemoteWindow) {
        if let Some(positioner) = w.positioner {
            self.sink.send(Command::Reposition(w.id, positioner, w.rules));
        }
    }
}

/// A host-made window's title says so, in the title bar and to screen readers
/// (decision 18: apps can't pass for a system prompt).
impl DesktopPresenter {
    /// A window's title as shown: a host-made window's marked system, and
    /// every one marked while the microphone is on.
    fn shown_title(&self, w: &RemoteWindow) -> String {
        let title = marked_title(&w.title, w.system, &self.microphone.lock().unwrap(), &w.status, self.held.lock().unwrap().as_deref());
        let in_control = self.in_control.lock().unwrap();
        if in_control.is_empty() { title } else { format!("[{}] {title}", in_control_words(&in_control)) }
    }

    pub(crate) fn alert_gone(&self, window: WindowId) {
        if let Some(notifier) = &self.notifier {
            notifier.send(notify::Command::AlertGone(window));
        }
    }

    /// Tells the user of a status record's change if the SDK's rule says
    /// to: said by the screen reader while the window has the keys, else a
    /// notification (one per window, replaced; a click focuses the window)
    /// and the window marked urgent. A record that needed the user and no
    /// longer does takes the notification down (answered on another device,
    /// say). `native`: the native window that shows `w` (desktop mode's canvas).
    pub(crate) fn tell(&self, native: WindowId, w: &RemoteWindow, record: &StatusRecord, before: Option<&StatusRecord>, focused: bool) {
        use pw_viewer_sdk::status;
        let app = w.status.app_of(record);
        let name = if app.is_empty() { w.title.as_str() } else { app };
        match status::alert(name, before, record) {
            Some(alert) if focused => self.sink.send(Command::Announce(native, alert.spoken(), alert.urgency >= 2)),
            Some(alert) => {
                self.sink.send(Command::Attention(native));
                if let Some(notifier) = &self.notifier {
                    let sink = self.sink.clone();
                    let activate = Box::new(move |token| sink.send(Command::Activate(native, token)));
                    notifier.send(notify::Command::Alert { window: w.id, app_id: w.app_id.clone(), alert, activate });
                }
            }
            None if before.is_some_and(status::needs_user) && !status::needs_user(record) => self.alert_gone(w.id),
            None => {}
        }
    }
}

/// Apps in control, in words: "Agent in control: org.waymore.claude
/// (Ctrl+Alt+Esc takes it back)".
pub(crate) fn in_control_words(apps: &[String]) -> String {
    format!("Agent in control: {} (Ctrl+Alt+Esc takes it back)", apps.join(", "))
}

/// A title marked as a host-made window's, while the microphone is on, with
/// what its work is doing ("[Waiting for you] foot"), and with what the
/// input aids hold ("[Shift latched] foot"): in the title bar, the taskbar,
/// the window list, and to screen readers.
fn marked_title(title: &str, system: bool, microphone: &[String], status: &pw_viewer_sdk::status::Records, held: Option<&str>) -> String {
    let title = if system { format!("System: {title}") } else { title.to_string() };
    let title = match pw_viewer_sdk::status::mark(status) {
        Some(mark) => format!("[{mark}] {title}"),
        None => title,
    };
    let title = if microphone.is_empty() { title } else { format!("[Microphone on: {}] {title}", microphone.join(", ")) };
    match held {
        Some(held) => format!("[{held}] {title}"),
        None => title,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn titles_say_when_the_microphone_is_on_which_windows_the_host_made_and_their_status() {
        use pw_proto::common::{StatusRecord, WorkState};
        let none = pw_viewer_sdk::status::Records::default();
        assert_eq!(super::marked_title("foot", false, &[], &none, None), "foot");
        assert_eq!(super::marked_title("Allow?", true, &[], &none, None), "System: Allow?");
        let apps = ["org.example.Call".to_string(), "pw-record".to_string()];
        assert_eq!(super::marked_title("foot", false, &apps, &none, None), "[Microphone on: org.example.Call, pw-record] foot");
        let mut working = none.clone();
        working.apply(StatusRecord { state: WorkState::Working as i32, progress: Some(40), ..Default::default() });
        assert_eq!(
            super::marked_title("foot", false, &apps, &working, None),
            "[Microphone on: org.example.Call, pw-record] [Working 40%] foot"
        );
        assert_eq!(
            super::marked_title("foot", false, &[], &none, Some("Shift latched · Ctrl locked")),
            "[Shift latched · Ctrl locked] foot",
            "what the input aids hold"
        );
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("winit: {0}")]
    Winit(#[from] winit::error::EventLoopError),
    #[cfg(all(unix, not(target_vendor = "apple")))]
    #[error("wayland: {0}")]
    Wayland(String),
}

/// Runs the event loop on this (the main) thread. `start` gets the presenter
/// and should start the connection on another thread; user input goes to
/// `ui`. On a Wayland desktop the Wayland backend runs, else winit.
pub fn run(ui: mpsc::UnboundedSender<UiEvent>, start: impl FnOnce(DesktopPresenter)) -> Result<(), Error> {
    #[cfg(all(unix, not(target_vendor = "apple")))]
    let forced_winit = std::env::var("PW_VIEWER_BACKEND").is_ok_and(|b| b == "winit");
    #[cfg(all(unix, not(target_vendor = "apple")))]
    if std::env::var_os("WAYLAND_DISPLAY").is_some() && !forced_winit {
        match wayland::connect() {
            Ok(connected) => return wayland::run(connected, ui, start),
            Err(e) => tracing::warn!(error = %e, "the Wayland backend can't start here; using winit"),
        }
    }
    winit_app::run(ui, start)
}

//! Sessions and attachment: the host's core state machine.
//!
//! Apps and viewers come and go; windows outlive viewers. Each event from an
//! adapter goes in as an [`Event`]; what the host must send comes out as
//! [`Effect`]s. Per viewer and window, a frame is encoded only when the
//! window has a picture the viewer hasn't seen and fewer than
//! [`MAX_UNACKED`] frames are waiting for the viewer's ack, so frames are
//! skipped at the source rather than queued. An app hears `FrameDone` once a
//! viewer takes its latest commit, so the slowest path paces drawing and a
//! session with no viewer costs nothing.
//!
//! Pure: deterministic, no I/O, clocks or randomness. Compression and reading
//! apps' shared buffers are ports passed in at construction (both on the
//! frame path). The ports adapters implement are in [`ports`].

pub mod ports;

use std::collections::BTreeMap;

use pw_a11y::Tree;
use pw_encode::WindowEncoder;
use pw_frame::Compressor;
use pw_input::{InputLog, Reorder};
use pw_proto::{
    VERSION, ap,
    vp::{self, WindowId},
};
pub use pw_windows::{AppId, NoSharedMemory, SharedMemory};
use pw_windows::{MAX_DIMENSION, Window, Windows};

/// A viewer connection, numbered by its adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ViewerId(pub u64);

/// Frames per window a viewer may have unacknowledged. Fixed for slice 1;
/// the transport's delivery-rate estimate replaces it (spike finding 63).
pub const MAX_UNACKED: u64 = 3;

/// Something that happened at an adapter.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    AppConnected(AppId),
    FromApp(AppId, ap::AppMessage),
    AppGone(AppId),
    ViewerConnected(ViewerId),
    FromViewer(ViewerId, vp::ViewerMessage),
    ViewerGone(ViewerId),
}

/// Something the host must do.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    ToApp(AppId, ap::HostMessage),
    /// Close the app's connection: it broke the protocol.
    CloseApp(AppId, String),
    /// The app removed a shared buffer and every commit naming it is handled:
    /// the transport may drop its handle.
    ForgetBuffer(AppId, ap::BufferId),
    ToViewer(ViewerId, vp::HostMessage),
    CloseViewer(ViewerId, String),
}

#[derive(Debug, Default)]
struct App {
    greeted: bool,
}

#[derive(Debug)]
struct Viewer {
    greeted: bool,
    /// Its own screen reader runs: it gets accessibility trees.
    screen_reader: bool,
    input: Reorder<vp::Input>,
    log: InputLog,
    windows: BTreeMap<WindowId, ViewerWindow>,
}

/// One window as one viewer has it.
#[derive(Debug, Default)]
struct ViewerWindow {
    encoder: WindowEncoder,
    /// The last frame sent, and the last acknowledged.
    sent: u64,
    acked: u64,
    /// The commit of the last frame sent.
    commit: u64,
}

pub struct Session<C, S = NoSharedMemory> {
    windows: Windows,
    apps: BTreeMap<AppId, App>,
    viewers: BTreeMap<ViewerId, Viewer>,
    /// Per window, the last commit an app was told was taken.
    taken: BTreeMap<WindowId, u64>,
    /// Per window, its accessibility tree, for viewers that attach later.
    trees: BTreeMap<WindowId, Tree>,
    last_serial: u64,
    compressor: C,
    shared: S,
}

impl<C: Compressor> Session<C> {
    /// A session whose apps can't share buffers (they send pixels inline).
    pub fn new(compressor: C) -> Self {
        Self::with_shared_memory(compressor, NoSharedMemory)
    }
}

impl<C: Compressor, S: SharedMemory> Session<C, S> {
    /// A session that reads apps' shared buffers through `shared`.
    pub fn with_shared_memory(compressor: C, shared: S) -> Self {
        Self {
            windows: Windows::default(),
            apps: BTreeMap::new(),
            viewers: BTreeMap::new(),
            taken: BTreeMap::new(),
            trees: BTreeMap::new(),
            last_serial: 0,
            compressor,
            shared,
        }
    }

    /// The window model, for inspection.
    pub fn windows(&self) -> &Windows {
        &self.windows
    }

    pub fn handle(&mut self, event: Event) -> Vec<Effect> {
        let mut out = Vec::new();
        match event {
            Event::AppConnected(app) => {
                self.apps.insert(app, App::default());
            }
            Event::FromApp(app, msg) => self.on_app(app, msg, &mut out),
            Event::AppGone(app) => self.drop_app(app, &mut out),
            Event::ViewerConnected(viewer) => {
                self.viewers.insert(
                    viewer,
                    Viewer {
                        greeted: false,
                        screen_reader: false,
                        input: Reorder::new(1),
                        log: InputLog::default(),
                        windows: BTreeMap::new(),
                    },
                );
            }
            Event::FromViewer(viewer, msg) => self.on_viewer(viewer, msg, &mut out),
            Event::ViewerGone(viewer) => {
                self.viewers.remove(&viewer);
            }
        }
        out
    }

    fn on_app(&mut self, app: AppId, msg: ap::AppMessage, out: &mut Vec<Effect>) {
        let Some(state) = self.apps.get_mut(&app) else { return };
        if !state.greeted {
            match msg {
                ap::AppMessage::Hello { version: VERSION, .. } => {
                    state.greeted = true;
                    out.push(Effect::ToApp(app, ap::HostMessage::Welcome { version: VERSION }));
                }
                ap::AppMessage::Hello { version, .. } => self.close_app(app, format!("protocol draft {version} isn't {VERSION}"), out),
                _ => self.close_app(app, "the first message must be Hello".into(), out),
            }
            return;
        }
        let result = match msg {
            ap::AppMessage::Hello { .. } => Err("Hello sent twice".to_string()),
            ap::AppMessage::CreateWindow { window, title, width, height } => {
                self.windows.create(app, window, title, width, height).map(|id| self.announce(id, out)).map_err(|e| e.to_string())
            }
            ap::AppMessage::SetTitle { window, title } => self
                .windows
                .set_title(app, window, title.clone())
                .map(|id| self.to_greeted_viewers(out, |_| vp::HostMessage::WindowTitle { window: id, title: title.clone() }))
                .map_err(|e| e.to_string()),
            ap::AppMessage::Commit(commit) => match self.windows.commit(app, &mut self.shared, &commit) {
                Ok(_) => {
                    if commit.regions.iter().any(|r| matches!(r.source, ap::Source::Shared { .. })) {
                        out.push(Effect::ToApp(app, ap::HostMessage::CommitCopied { window: commit.window }));
                    }
                    self.pump(out);
                    Ok(())
                }
                Err(e) => Err(e.to_string()),
            },
            // The transport took the handle when the message arrived.
            ap::AppMessage::AddBuffer { .. } => Ok(()),
            ap::AppMessage::RemoveBuffer { buffer } => {
                out.push(Effect::ForgetBuffer(app, buffer));
                Ok(())
            }
            ap::AppMessage::A11yUpdate { window, update, input_serial } => {
                self.a11y_update(app, window, update, input_serial, out);
                Ok(())
            }
            ap::AppMessage::DestroyWindow { window } => {
                self.windows.destroy(app, window).map(|id| self.window_removed(id, out)).map_err(|e| e.to_string())
            }
        };
        if let Err(reason) = result {
            self.close_app(app, reason, out);
        }
    }

    fn on_viewer(&mut self, viewer: ViewerId, msg: vp::ViewerMessage, out: &mut Vec<Effect>) {
        let Some(state) = self.viewers.get_mut(&viewer) else { return };
        if !state.greeted {
            match msg {
                vp::ViewerMessage::Hello { version: VERSION, .. } => {
                    state.greeted = true;
                    out.push(Effect::ToViewer(viewer, vp::HostMessage::Welcome { version: VERSION }));
                    for w in self.windows.iter() {
                        state.windows.insert(w.id, ViewerWindow::default());
                        out.push(Effect::ToViewer(viewer, window_added(w)));
                    }
                    self.pump(out);
                }
                vp::ViewerMessage::Hello { version, .. } => {
                    self.close_viewer(viewer, format!("protocol draft {version} isn't {VERSION}"), out)
                }
                _ => self.close_viewer(viewer, "the first message must be Hello".into(), out),
            }
            return;
        }
        match msg {
            vp::ViewerMessage::Hello { .. } => self.close_viewer(viewer, "Hello sent twice".into(), out),
            vp::ViewerMessage::Input(input) => {
                for (_, input) in state.input.push(input.seq, input) {
                    let Some(window) = self.windows.get(input.window) else { continue };
                    self.last_serial += 1;
                    state.log.record(self.last_serial, input.seq);
                    let msg = ap::HostMessage::Input { window: window.local, serial: self.last_serial, event: input.event };
                    out.push(Effect::ToApp(window.app, msg));
                }
            }
            vp::ViewerMessage::FrameAck { window, seq } => {
                let Some(vw) = state.windows.get_mut(&window) else { return };
                if seq > vw.sent {
                    return self.close_viewer(viewer, format!("ack for frame {seq} of window {window}, which wasn't sent"), out);
                }
                vw.acked = vw.acked.max(seq);
                self.pump(out);
            }
            vp::ViewerMessage::ResizeWindow { window, width, height } => {
                if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
                    return self.close_viewer(viewer, format!("window size {width}x{height} is out of range"), out);
                }
                if let Ok(w) = self.windows.configure(window, width, height) {
                    out.push(Effect::ToApp(w.app, ap::HostMessage::Configure { window: w.local, width, height, scale: 1.0 }));
                }
            }
            vp::ViewerMessage::CloseWindow { window } => {
                if let Some(w) = self.windows.get(window) {
                    out.push(Effect::ToApp(w.app, ap::HostMessage::CloseRequested { window: w.local }));
                }
            }
            vp::ViewerMessage::ScreenReader { active } => {
                // Trees flow only while the viewer's own screen reader runs; it starts from whole trees.
                if active && !state.screen_reader {
                    for (&id, tree) in self.trees.iter().filter(|(_, t)| !t.is_empty()) {
                        out.push(Effect::ToViewer(
                            viewer,
                            vp::HostMessage::A11yUpdate { window: id, update: tree.snapshot(), input_seq: 0 },
                        ));
                    }
                }
                state.screen_reader = active;
            }
            vp::ViewerMessage::A11yAction { window, action } => {
                // Only nodes the tree has: the app needn't trust viewers' ids.
                let known = self.trees.get(&window).is_some_and(|t| t.get(action.node()).is_some());
                if let (true, Some(w)) = (known, self.windows.get(window)) {
                    out.push(Effect::ToApp(w.app, ap::HostMessage::A11yAction { window: w.local, action }));
                }
            }
        }
    }

    /// Sends each greeted viewer whatever frames it has room for.
    fn pump(&mut self, out: &mut Vec<Effect>) {
        let Self { windows, viewers, taken, compressor, .. } = self;
        for (&viewer, state) in viewers.iter_mut().filter(|(_, v)| v.greeted) {
            for (&id, vw) in state.windows.iter_mut() {
                let Some(window) = windows.get(id) else { continue };
                let Some(picture) = &window.picture else { continue };
                if picture.commit <= vw.commit || vw.sent - vw.acked >= MAX_UNACKED {
                    continue;
                }
                let update = vw.encoder.encode(&picture.pixels, compressor);
                vw.sent += 1;
                vw.commit = picture.commit;
                out.push(Effect::ToViewer(
                    viewer,
                    vp::HostMessage::Frame(vp::Frame {
                        window: id,
                        seq: vw.sent,
                        width: picture.pixels.width(),
                        height: picture.pixels.height(),
                        scale: picture.scale,
                        format: picture.format,
                        input_seq: state.log.seq_at(picture.input_serial),
                        update,
                    }),
                ));
                let last_taken = taken.entry(id).or_default();
                if *last_taken < picture.commit {
                    *last_taken = picture.commit;
                    out.push(Effect::ToApp(window.app, ap::HostMessage::FrameDone { window: window.local }));
                }
            }
        }
    }

    fn announce(&mut self, id: WindowId, out: &mut Vec<Effect>) {
        let Some(window) = self.windows.get(id) else { return };
        let added = window_added(window);
        for (&viewer, state) in self.viewers.iter_mut().filter(|(_, v)| v.greeted) {
            state.windows.insert(id, ViewerWindow::default());
            out.push(Effect::ToViewer(viewer, added.clone()));
        }
    }

    /// Applies an app's change to a window's tree and passes it to viewers
    /// whose screen reader runs, telling each which of its inputs the change
    /// reflects. A change that doesn't hang together drops the window's tree
    /// (viewers get it empty) and asks the app for it whole: a bridge serves
    /// many windows, so its connection stays up.
    fn a11y_update(
        &mut self,
        app: AppId,
        window: ap::LocalWindow,
        update: pw_proto::common::A11yUpdate,
        input_serial: u64,
        out: &mut Vec<Effect>,
    ) {
        let Some(id) = self.windows.iter().find(|w| w.app == app && w.local == window).map(|w| w.id) else { return };
        let tree = self.trees.entry(id).or_default();
        let update = match tree.apply(&update) {
            Ok(()) => update,
            Err(_) => {
                *tree = Tree::default();
                out.push(Effect::ToApp(app, ap::HostMessage::A11yResync { window }));
                pw_proto::common::A11yUpdate { reset: true, ..Default::default() }
            }
        };
        for (&viewer, state) in self.viewers.iter().filter(|(_, v)| v.greeted && v.screen_reader) {
            let input_seq = state.log.seq_at(input_serial);
            out.push(Effect::ToViewer(viewer, vp::HostMessage::A11yUpdate { window: id, update: update.clone(), input_seq }));
        }
    }

    fn window_removed(&mut self, id: WindowId, out: &mut Vec<Effect>) {
        self.taken.remove(&id);
        self.trees.remove(&id);
        for state in self.viewers.values_mut() {
            state.windows.remove(&id);
        }
        self.to_greeted_viewers(out, |_| vp::HostMessage::WindowRemoved { window: id });
    }

    fn to_greeted_viewers(&self, out: &mut Vec<Effect>, msg: impl Fn(ViewerId) -> vp::HostMessage) {
        for (&viewer, _) in self.viewers.iter().filter(|(_, v)| v.greeted) {
            out.push(Effect::ToViewer(viewer, msg(viewer)));
        }
    }

    fn drop_app(&mut self, app: AppId, out: &mut Vec<Effect>) {
        if self.apps.remove(&app).is_none() {
            return;
        }
        for id in self.windows.remove_app(app) {
            self.window_removed(id, out);
        }
    }

    fn close_app(&mut self, app: AppId, reason: String, out: &mut Vec<Effect>) {
        out.push(Effect::CloseApp(app, reason));
        self.drop_app(app, out);
    }

    fn close_viewer(&mut self, viewer: ViewerId, reason: String, out: &mut Vec<Effect>) {
        out.push(Effect::CloseViewer(viewer, reason));
        self.viewers.remove(&viewer);
    }
}

fn window_added(w: &Window) -> vp::HostMessage {
    vp::HostMessage::WindowAdded { window: w.id, title: w.title.clone(), width: w.width, height: w.height }
}

#[cfg(test)]
mod tests;

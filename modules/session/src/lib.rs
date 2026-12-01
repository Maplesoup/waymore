//! Sessions and attachment: the host's core state machine.
//!
//! Apps and viewers come and go; windows outlive viewers. Each event from an
//! adapter goes in as an [`Event`]; what the host must send comes out as
//! [`Effect`]s. Per viewer and window, a frame is encoded only when the
//! window has a picture the viewer hasn't seen and fewer than
//! [`MAX_UNACKED`] frames are waiting for the viewer's ack, and while the
//! transport's flow to that viewer is open ([`Event::ViewerFlow`]), so frames are
//! skipped at the source rather than queued. An app hears `FrameDone` once a
//! viewer takes its latest commit, so the slowest path paces drawing and a
//! session with no viewer costs nothing.
//!
//! Audio (decision 20): apps' streams are cut into 10 ms packets, encoded once
//! and sent as datagrams to the viewers that play audio: the one the user is
//! driving (the last to attach or send input) and any that asked to always
//! play it. With no one listening nothing is encoded. Every viewer hears of
//! every stream, so it can show what's playing.
//!
//! Pure: deterministic, no I/O, clocks or randomness. Compression, reading
//! apps' shared buffers and the audio codec are ports passed in at
//! construction. The ports adapters implement are in [`ports`].

pub mod ports;

use std::collections::BTreeMap;

use pw_a11y::Tree;
use pw_audio::{AudioCodec, AudioEncoder, NoAudio, Packetizer};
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

/// Frames per window a viewer may have unacknowledged: only a bound on what
/// the host holds for a viewer that stops acknowledging. The pacing comes
/// from the transport ([`Event::ViewerFlow`]: bytes in flight against the
/// congestion window and the measured delivery rate). A count this low would
/// cap frame rate at count / RTT (3 frames: 20 fps at 150 ms).
pub const MAX_UNACKED: u64 = 16;

/// Something that happened at an adapter.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    AppConnected(AppId),
    FromApp(AppId, ap::AppMessage),
    AppGone(AppId),
    ViewerConnected(ViewerId),
    FromViewer(ViewerId, vp::ViewerMessage),
    ViewerGone(ViewerId),
    /// The transport can take more of this viewer's frames (`open`), or has
    /// as many bytes in flight as the path carries: frames wait at the
    /// source rather than queue (spike finding 63).
    ViewerFlow {
        viewer: ViewerId,
        open: bool,
    },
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
    /// Send unreliably (a QUIC datagram): late is worse than lost.
    DatagramToViewer(ViewerId, vp::HostDatagram),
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
    /// It asked to play audio even when not driving; whether it plays now;
    /// when the user last attached or used it (the latest drives).
    audio_always: bool,
    listening: bool,
    active: u64,
    /// The transport has room for its frames.
    flow_open: bool,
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

/// An app's audio stream.
struct Stream<E> {
    app: AppId,
    local: ap::AudioStream,
    start: vp::AudioStart,
    packetizer: Packetizer,
    encoder: E,
    /// The last packet's number (packets no one heard count too).
    seq: u64,
}

pub struct Session<C, S = NoSharedMemory, A: AudioCodec = NoAudio> {
    windows: Windows,
    apps: BTreeMap<AppId, App>,
    viewers: BTreeMap<ViewerId, Viewer>,
    /// Per window, the last commit an app was told was taken.
    taken: BTreeMap<WindowId, u64>,
    /// Per window, its accessibility tree, for viewers that attach later.
    trees: BTreeMap<WindowId, Tree>,
    last_serial: u64,
    streams: BTreeMap<vp::AudioStreamId, Stream<A::Encoder>>,
    last_stream: vp::AudioStreamId,
    /// Counts attachments and changes of driving viewer.
    activity: u64,
    /// Reused per AudioData: the samples as floats, an encoded packet, and
    /// who's listening.
    pcm: Vec<f32>,
    packet: Vec<u8>,
    listeners: Vec<ViewerId>,
    compressor: C,
    shared: S,
    audio: A,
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
            streams: BTreeMap::new(),
            last_stream: 0,
            activity: 0,
            pcm: Vec::new(),
            packet: Vec::new(),
            listeners: Vec::new(),
            compressor,
            shared,
            audio: NoAudio,
        }
    }
}

impl<C: Compressor, S: SharedMemory> Session<C, S, NoAudio> {
    /// The session with `audio` encoding apps' streams.
    pub fn with_audio<A: AudioCodec>(self, audio: A) -> Session<C, S, A> {
        Session {
            windows: self.windows,
            apps: self.apps,
            viewers: self.viewers,
            taken: self.taken,
            trees: self.trees,
            last_serial: self.last_serial,
            streams: BTreeMap::new(),
            last_stream: self.last_stream,
            activity: self.activity,
            pcm: self.pcm,
            packet: self.packet,
            listeners: self.listeners,
            compressor: self.compressor,
            shared: self.shared,
            audio,
        }
    }
}

impl<C: Compressor, S: SharedMemory, A: AudioCodec> Session<C, S, A> {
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
                        audio_always: false,
                        listening: false,
                        active: 0,
                        flow_open: true,
                        input: Reorder::new(1),
                        log: InputLog::default(),
                        windows: BTreeMap::new(),
                    },
                );
            }
            Event::FromViewer(viewer, msg) => self.on_viewer(viewer, msg, &mut out),
            Event::ViewerGone(viewer) => {
                self.viewers.remove(&viewer);
                self.route_audio(&mut out);
            }
            Event::ViewerFlow { viewer, open } => {
                if let Some(v) = self.viewers.get_mut(&viewer) {
                    v.flow_open = open;
                    if open {
                        self.pump(&mut out);
                    }
                }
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
            ap::AppMessage::AudioOpen(open) => self.audio_open(app, open, out),
            ap::AppMessage::AudioData { stream, pts_us, samples } => self.audio_data(app, stream, pts_us, &samples, out),
            ap::AppMessage::AudioClose { stream } => match self.streams.iter().find(|(_, s)| s.app == app && s.local == stream) {
                Some((&id, _)) => {
                    self.streams.remove(&id);
                    self.to_greeted_viewers(out, |_| vp::HostMessage::AudioEnd { stream: id });
                    Ok(())
                }
                None => Err(format!("audio stream {stream} isn't open")),
            },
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
                    for s in self.streams.values() {
                        out.push(Effect::ToViewer(viewer, vp::HostMessage::AudioStart(s.start.clone())));
                    }
                    // Attaching counts as using it: it drives until another viewer is used.
                    self.activity += 1;
                    state.active = self.activity;
                    self.route_audio(out);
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
                if self.driver() != Some(viewer) {
                    self.activity += 1;
                    if let Some(state) = self.viewers.get_mut(&viewer) {
                        state.active = self.activity;
                    }
                    self.route_audio(out);
                }
                let Some(state) = self.viewers.get_mut(&viewer) else { return };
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
            vp::ViewerMessage::AudioPreference { always } => {
                state.audio_always = always;
                self.route_audio(out);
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

    /// The viewer the user is driving: the greeted one used last.
    fn driver(&self) -> Option<ViewerId> {
        self.viewers.iter().filter(|(_, v)| v.greeted).max_by_key(|(_, v)| v.active).map(|(&id, _)| id)
    }

    /// Tells each viewer whose part in audio changed: the driver plays it, as
    /// does any viewer that asked to always. A viewer that stops listening
    /// drops what it had queued.
    fn route_audio(&mut self, out: &mut Vec<Effect>) {
        let driver = self.driver();
        for (&id, state) in self.viewers.iter_mut().filter(|(_, v)| v.greeted) {
            let listening = Some(id) == driver || state.audio_always;
            if listening != state.listening {
                state.listening = listening;
                out.push(Effect::ToViewer(id, vp::HostMessage::AudioRouting { listening }));
            }
        }
    }

    fn audio_open(&mut self, app: AppId, open: ap::AudioOpen, out: &mut Vec<Effect>) -> Result<(), String> {
        if self.streams.values().any(|s| s.app == app && s.local == open.stream) {
            return Err(format!("audio stream {} is already open", open.stream));
        }
        let encoder = self.audio.encoder(open.rate, open.channels).map_err(|e| e.to_string())?;
        self.last_stream += 1;
        let id = self.last_stream;
        let window =
            if open.window == 0 { 0 } else { self.windows.iter().find(|w| w.app == app && w.local == open.window).map_or(0, |w| w.id) };
        let start =
            vp::AudioStart { stream: id, window, rate: open.rate, channels: open.channels, codec: vp::AudioCodec::Opus, name: open.name };
        self.to_greeted_viewers(out, |_| vp::HostMessage::AudioStart(start.clone()));
        let packetizer = Packetizer::new(open.rate, open.channels);
        self.streams.insert(id, Stream { app, local: open.stream, start, packetizer, encoder, seq: 0 });
        Ok(())
    }

    /// Cuts the samples into packets, encoding each once for every listener.
    fn audio_data(
        &mut self,
        app: AppId,
        stream: ap::AudioStream,
        pts_us: u64,
        samples: &[u8],
        out: &mut Vec<Effect>,
    ) -> Result<(), String> {
        let Self { streams, viewers, pcm, packet, listeners, .. } = self;
        let Some((&id, s)) = streams.iter_mut().find(|(_, s)| s.app == app && s.local == stream) else {
            return Err(format!("audio stream {stream} isn't open"));
        };
        if !samples.len().is_multiple_of(4 * s.start.channels as usize) {
            return Err("audio samples aren't whole frames of f32".into());
        }
        pcm.clear();
        pcm.extend(samples.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
        listeners.clear();
        listeners.extend(viewers.iter().filter(|(_, v)| v.greeted && v.listening).map(|(&id, _)| id));
        let Stream { packetizer, encoder, seq, .. } = s;
        packetizer.push(pts_us, pcm, |pts, frame| {
            *seq += 1;
            if listeners.is_empty() || encoder.encode(frame, packet).is_err() {
                return;
            }
            let data = bytes::Bytes::copy_from_slice(packet);
            for &viewer in listeners.iter() {
                let packet = vp::AudioPacket { stream: id, seq: *seq, pts_us: pts, data: data.clone() };
                out.push(Effect::DatagramToViewer(viewer, vp::HostDatagram::Audio(packet)));
            }
        });
        Ok(())
    }

    /// Sends each greeted viewer whatever frames it has room for.
    fn pump(&mut self, out: &mut Vec<Effect>) {
        let Self { windows, viewers, taken, compressor, .. } = self;
        for (&viewer, state) in viewers.iter_mut().filter(|(_, v)| v.greeted && v.flow_open) {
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
                        pts_us: picture.pts_us,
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
        let gone: Vec<_> = self.streams.iter().filter(|(_, s)| s.app == app).map(|(&id, _)| id).collect();
        for id in gone {
            self.streams.remove(&id);
            self.to_greeted_viewers(out, |_| vp::HostMessage::AudioEnd { stream: id });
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
        self.route_audio(out);
    }
}

fn window_added(w: &Window) -> vp::HostMessage {
    vp::HostMessage::WindowAdded { window: w.id, title: w.title.clone(), width: w.width, height: w.height }
}

#[cfg(test)]
mod tests;

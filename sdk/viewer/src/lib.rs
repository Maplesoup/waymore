//! The viewer SDK core: a mirror of the host session as one viewer sees it.
//!
//! Host messages go in ([`Viewer::handle`]); what the viewer must do comes out
//! as [`Effect`]s: send an ack, open or close a native window, show a new
//! picture. Every frame is decoded (deltas need the one before), but showing
//! is the presenter's business: one slower than decoding shows the newest
//! picture and skips the rest. User input goes out through [`Viewer::input`],
//! numbered in the order it happened.
//!
//! Audio: the core tracks the session's streams and whether this viewer plays
//! them (the host decides: decision 20); packets arrive as datagrams
//! ([`Viewer::datagram`]) and go to a [`Speaker`] while it listens.
//!
//! Pure: no I/O, clocks or threads. Decompression is a port
//! ([`pw_frame::Decompressor`]); the presenter, speaker and UI events are the
//! ports a platform adapter implements ([`Presenter`], [`Speaker`], [`UiEvent`]).
//!
//! Steady state allocates nothing: payloads decompress into reused buffers; a
//! delta is applied in place when the presenter has let go of the picture,
//! and otherwise builds the next picture in one pass into a spare buffer
//! taken back from an earlier frame the presenter has since dropped.

use std::{collections::BTreeMap, sync::Arc};

pub use pw_a11y::{Tree as A11yTree, TreeError};
use pw_frame::{Decompressor, FrameError, apply_delta, apply_delta_into};
use pw_proto::{
    VERSION,
    common::{A11yAction, A11yUpdate, InputEvent},
    vp::{self, AudioStreamId, HostDatagram, HostMessage, Update, ViewerMessage, WindowId},
};

/// Frames held for a window not yet announced (its frames travel on another
/// stream than the announcement, so they can arrive first).
pub const MAX_EARLY_FRAMES: usize = 64;

/// A window of the session, as this viewer has it.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteWindow {
    pub id: WindowId,
    pub title: String,
    /// Logical size, as the host last announced or the viewer last asked.
    pub width: u32,
    pub height: u32,
    pub picture: Option<Picture>,
    /// The window's accessibility tree, which the platform's screen reader
    /// queries locally (decision 18).
    pub a11y: A11yTree,
}

/// A decoded picture: packed BGRX, `width`×`height` buffer pixels at `scale`.
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub seq: u64,
    /// The last of this viewer's inputs it reflects.
    pub input_seq: u64,
    /// Shared with the presenter, which should drop it once drawn: the next
    /// delta then changes it in place.
    pub pixels: Arc<Vec<u8>>,
}

/// What the viewer must do after a host message.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    Send(ViewerMessage),
    /// The host accepted us.
    Welcomed,
    WindowAdded(WindowId),
    WindowRemoved(WindowId),
    TitleChanged(WindowId),
    /// The window has a new picture to show.
    Present(WindowId),
    /// The window's accessibility tree changed (already applied to
    /// [`RemoteWindow::a11y`]); `input_seq` is the last input it reflects.
    A11yChanged {
        window: WindowId,
        update: A11yUpdate,
        input_seq: u64,
    },
    AudioStarted(vp::AudioStart),
    AudioEnded(AudioStreamId),
    /// This viewer started or stopped playing audio.
    AudioRouting {
        listening: bool,
    },
    /// A packet to play.
    AudioPacket(vp::AudioPacket),
}

/// The host broke the protocol; the connection can't continue.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ViewerError {
    #[error("the host speaks protocol draft {0}, not {VERSION}")]
    Version(u32),
    #[error("message before Welcome")]
    NotWelcomed,
    #[error("frame {got} of window {window} came after {expected}")]
    OutOfOrder { window: WindowId, got: u64, expected: u64 },
    #[error("too many frames for window {0} before it was announced")]
    TooEarly(WindowId),
    #[error("frame {seq} of window {window}: {error}")]
    Frame { window: WindowId, seq: u64, error: FrameError },
    #[error("accessibility tree of window {window}: {error}")]
    A11y { window: WindowId, error: TreeError },
}

/// Something the user did, for the shell to pass on (sent by a platform adapter).
#[derive(Clone, Debug, PartialEq)]
pub enum UiEvent {
    Input {
        window: WindowId,
        event: InputEvent,
    },
    Resize {
        window: WindowId,
        width: u32,
        height: u32,
    },
    Close {
        window: WindowId,
    },
    /// The platform's assistive technology asked a node to act.
    A11yAction {
        window: WindowId,
        action: A11yAction,
    },
    /// The platform's screen reader started or stopped (trees flow only while it runs).
    ScreenReader {
        active: bool,
    },
    /// Play audio even when not the viewer the user is driving.
    AudioPreference {
        always: bool,
    },
}

/// Shows remote windows (implemented by a platform adapter: one native window
/// per remote window, decision 11's per-window mode).
pub trait Presenter {
    fn window_added(&mut self, window: &RemoteWindow);
    fn window_removed(&mut self, id: WindowId);
    fn title_changed(&mut self, window: &RemoteWindow);
    /// The window has a new picture; a presenter slower than this shows only the newest.
    fn present(&mut self, window: &RemoteWindow);
    /// The window's accessibility tree changed by `update` (valid: the core checked it).
    fn accessibility_changed(&mut self, window: &RemoteWindow, update: &A11yUpdate);
}

/// Plays audio (implemented by a platform adapter). Packets come only while
/// this viewer listens.
pub trait Speaker {
    fn stream_started(&mut self, start: &vp::AudioStart);
    fn stream_ended(&mut self, stream: AudioStreamId);
    /// Whether this viewer plays audio now; on false, drop what's queued.
    fn listening(&mut self, listening: bool);
    /// A packet arrived (stamp its arrival on the clock the device plays by).
    fn packet(&mut self, packet: vp::AudioPacket);
}

/// No speaker (None) plays nothing: for a viewer whose output didn't open.
impl<S: Speaker> Speaker for Option<S> {
    fn stream_started(&mut self, start: &vp::AudioStart) {
        if let Some(s) = self {
            s.stream_started(start);
        }
    }
    fn stream_ended(&mut self, stream: AudioStreamId) {
        if let Some(s) = self {
            s.stream_ended(stream);
        }
    }
    fn listening(&mut self, listening: bool) {
        if let Some(s) = self {
            s.listening(listening);
        }
    }
    fn packet(&mut self, packet: vp::AudioPacket) {
        if let Some(s) = self {
            s.packet(packet);
        }
    }
}

/// For viewers that don't play audio.
pub struct NoSpeaker;

impl Speaker for NoSpeaker {
    fn stream_started(&mut self, _: &vp::AudioStart) {}
    fn stream_ended(&mut self, _: AudioStreamId) {}
    fn listening(&mut self, _: bool) {}
    fn packet(&mut self, _: vp::AudioPacket) {}
}

pub struct Viewer<D> {
    welcomed: bool,
    windows: BTreeMap<WindowId, RemoteWindow>,
    early: BTreeMap<WindowId, Vec<vp::Frame>>,
    /// The highest window id announced (ids increase and aren't reused).
    max_announced: WindowId,
    last_input: u64,
    streams: BTreeMap<AudioStreamId, vp::AudioStart>,
    listening: bool,
    decompressor: D,
    scratch: Vec<u8>,
    /// A delta's decompressed rows.
    xor: Vec<u8>,
    pictures: Pictures,
}

/// Picture buffers coming back from the presenter.
#[derive(Default)]
struct Pictures {
    /// Replaced pictures the presenter may still hold.
    retired: Vec<Arc<Vec<u8>>>,
    /// Unshared buffers ready for the next picture.
    spares: Vec<Arc<Vec<u8>>>,
}

/// Retired pictures tracked at most (a presenter holding more is leaking
/// them; they're then left to free themselves).
const MAX_RETIRED: usize = 8;
/// Spare picture buffers kept.
const MAX_SPARES: usize = 2;

impl Pictures {
    fn retire(&mut self, picture: Arc<Vec<u8>>) {
        if self.retired.len() == MAX_RETIRED {
            self.retired.remove(0);
        }
        self.retired.push(picture);
    }

    /// An unshared buffer for the next picture (reused if one has come back).
    fn spare(&mut self) -> Arc<Vec<u8>> {
        let mut i = 0;
        while i < self.retired.len() {
            if Arc::strong_count(&self.retired[i]) == 1 {
                let back = self.retired.swap_remove(i);
                if self.spares.len() < MAX_SPARES {
                    self.spares.push(back);
                }
            } else {
                i += 1;
            }
        }
        self.spares.pop().unwrap_or_default()
    }
}

impl<D: Decompressor> Viewer<D> {
    pub fn new(decompressor: D) -> Self {
        Self {
            welcomed: false,
            windows: BTreeMap::new(),
            early: BTreeMap::new(),
            max_announced: 0,
            last_input: 0,
            streams: BTreeMap::new(),
            listening: false,
            decompressor,
            scratch: Vec::new(),
            xor: Vec::new(),
            pictures: Pictures::default(),
        }
    }

    /// The first message to send.
    pub fn hello(&self, name: &str) -> ViewerMessage {
        ViewerMessage::Hello { version: VERSION, name: name.to_string() }
    }

    pub fn window(&self, id: WindowId) -> Option<&RemoteWindow> {
        self.windows.get(&id)
    }

    pub fn windows(&self) -> impl Iterator<Item = &RemoteWindow> {
        self.windows.values()
    }

    pub fn handle(&mut self, msg: HostMessage) -> Result<Vec<Effect>, ViewerError> {
        let mut out = Vec::new();
        if !self.welcomed {
            return match msg {
                HostMessage::Welcome { version: VERSION } => {
                    self.welcomed = true;
                    Ok(vec![Effect::Welcomed])
                }
                HostMessage::Welcome { version } => Err(ViewerError::Version(version)),
                // Frames travel on their own streams and can overtake the Welcome.
                HostMessage::Frame(frame) => self.hold(frame).map(|()| Vec::new()),
                _ => Err(ViewerError::NotWelcomed),
            };
        }
        match msg {
            HostMessage::Welcome { .. } => {}
            HostMessage::WindowAdded { window, title, width, height } => {
                self.max_announced = self.max_announced.max(window);
                self.windows.insert(window, RemoteWindow { id: window, title, width, height, picture: None, a11y: A11yTree::default() });
                out.push(Effect::WindowAdded(window));
                for frame in self.early.remove(&window).unwrap_or_default() {
                    self.frame(frame, &mut out)?;
                }
            }
            HostMessage::WindowRemoved { window } => {
                self.early.remove(&window);
                if self.windows.remove(&window).is_some() {
                    out.push(Effect::WindowRemoved(window));
                }
            }
            HostMessage::WindowTitle { window, title } => {
                if let Some(w) = self.windows.get_mut(&window) {
                    w.title = title;
                    out.push(Effect::TitleChanged(window));
                }
            }
            HostMessage::A11yUpdate { window, update, input_seq } => {
                // Like frames, trees of removed windows may still be in flight.
                if let Some(w) = self.windows.get_mut(&window) {
                    w.a11y.apply(&update).map_err(|error| ViewerError::A11y { window, error })?;
                    out.push(Effect::A11yChanged { window, update, input_seq });
                }
            }
            HostMessage::AudioStart(start) => {
                self.streams.insert(start.stream, start.clone());
                out.push(Effect::AudioStarted(start));
            }
            HostMessage::AudioEnd { stream } => {
                if self.streams.remove(&stream).is_some() {
                    out.push(Effect::AudioEnded(stream));
                }
            }
            HostMessage::AudioRouting { listening } => {
                self.listening = listening;
                out.push(Effect::AudioRouting { listening });
            }
            HostMessage::Frame(frame) => {
                if self.windows.contains_key(&frame.window) {
                    self.frame(frame, &mut out)?;
                } else if frame.window <= self.max_announced {
                    // A removed window's frame, still in flight when it went.
                } else {
                    self.hold(frame)?;
                }
            }
        }
        Ok(out)
    }

    /// A datagram arrived: a packet to play if this viewer listens and knows
    /// its stream (datagrams can overtake the stream's announcement, and
    /// outlive it; those are dropped).
    pub fn datagram(&mut self, datagram: HostDatagram) -> Option<Effect> {
        match datagram {
            HostDatagram::Audio(p) if self.welcomed && self.listening && self.streams.contains_key(&p.stream) => {
                Some(Effect::AudioPacket(p))
            }
            HostDatagram::Audio(_) => None,
            // The transport rebuilds frames from symbols before the core sees them.
            HostDatagram::Symbol(_) => None,
        }
    }

    /// The session's audio streams.
    pub fn audio_streams(&self) -> impl Iterator<Item = &vp::AudioStart> {
        self.streams.values()
    }

    /// Whether this viewer plays audio now.
    pub fn listening(&self) -> bool {
        self.listening
    }

    /// Ask to play audio even when not driving (or stop asking).
    pub fn audio_preference(&self, always: bool) -> ViewerMessage {
        ViewerMessage::AudioPreference { always }
    }

    /// Numbers an input event for the host.
    pub fn input(&mut self, window: WindowId, event: InputEvent) -> ViewerMessage {
        self.last_input += 1;
        ViewerMessage::Input(vp::Input { seq: self.last_input, window, event })
    }

    /// The user resized the window (logical size).
    pub fn resize(&mut self, window: WindowId, width: u32, height: u32) -> ViewerMessage {
        if let Some(w) = self.windows.get_mut(&window) {
            (w.width, w.height) = (width, height);
        }
        ViewerMessage::ResizeWindow { window, width, height }
    }

    pub fn close(&self, window: WindowId) -> ViewerMessage {
        ViewerMessage::CloseWindow { window }
    }

    /// The platform's assistive technology asked a node to act.
    pub fn a11y_action(&self, window: WindowId, action: A11yAction) -> ViewerMessage {
        ViewerMessage::A11yAction { window, action }
    }

    /// The platform's screen reader started or stopped: the host sends trees
    /// only while it runs (a viewer without one pays nothing for them).
    pub fn screen_reader(&self, active: bool) -> ViewerMessage {
        ViewerMessage::ScreenReader { active }
    }

    /// Keeps a frame of a window not yet announced.
    fn hold(&mut self, frame: vp::Frame) -> Result<(), ViewerError> {
        let early = self.early.entry(frame.window).or_default();
        if early.len() == MAX_EARLY_FRAMES {
            return Err(ViewerError::TooEarly(frame.window));
        }
        early.push(frame);
        Ok(())
    }

    fn frame(&mut self, frame: vp::Frame, out: &mut Vec<Effect>) -> Result<(), ViewerError> {
        let window = self.windows.get_mut(&frame.window).expect("caller checked");
        let expected = window.picture.as_ref().map_or(1, |p| p.seq + 1);
        if frame.seq != expected {
            return Err(ViewerError::OutOfOrder { window: frame.window, got: frame.seq, expected });
        }
        let err = |error| ViewerError::Frame { window: frame.window, seq: frame.seq, error };
        let len = frame.width as usize * frame.height as usize * frame.format.bytes_per_pixel();
        let same_size = |p: &Picture| (p.width, p.height) == (frame.width, frame.height);
        let pixels = match frame.update {
            Update::Keyframe { compression, pixels: data } => {
                // Reuse the current picture's buffer if the presenter let go of it.
                let mut target = match window.picture.take() {
                    Some(p) if Arc::strong_count(&p.pixels) == 1 => p.pixels,
                    Some(p) => {
                        self.pictures.retire(p.pixels);
                        self.pictures.spare()
                    }
                    None => self.pictures.spare(),
                };
                let buf = Arc::get_mut(&mut target).expect("unshared");
                buf.resize(len, 0);
                self.decompressor.decompress_into(compression, &data, buf).map_err(err)?;
                target
            }
            Update::Delta(d) => {
                let Some(prev) = window.picture.take().filter(same_size) else {
                    return Err(err(FrameError::NoReference));
                };
                let changed: usize = d.rows.iter().map(|r| (r.last.saturating_sub(r.first) + 1) as usize).sum();
                let stride = frame.width as usize * frame.format.bytes_per_pixel();
                self.xor.resize(changed * stride, 0);
                self.decompressor.decompress_into(d.compression, &d.data, &mut self.xor).map_err(err)?;
                let mut pixels = prev.pixels;
                match Arc::get_mut(&mut pixels) {
                    Some(current) => {
                        apply_delta(current, &mut self.scratch, frame.width, frame.height, &d.zones, &d.rows, &self.xor).map_err(err)?;
                        pixels
                    }
                    None => {
                        let mut next = self.pictures.spare();
                        let buf = Arc::get_mut(&mut next).expect("unshared");
                        buf.resize(len, 0);
                        apply_delta_into(&pixels, buf, frame.width, frame.height, &d.zones, &d.rows, &self.xor).map_err(err)?;
                        self.pictures.retire(pixels);
                        next
                    }
                }
            }
        };
        window.picture = Some(Picture {
            width: frame.width,
            height: frame.height,
            scale: frame.scale,
            seq: frame.seq,
            input_seq: frame.input_seq,
            pixels,
        });
        out.push(Effect::Send(ViewerMessage::FrameAck { window: frame.window, seq: frame.seq }));
        out.push(Effect::Present(frame.window));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use pw_frame::Uncompressed;
    use pw_proto::{
        common::PixelFormat,
        vp::{Compression, Delta, RowRun, Zone},
    };

    fn frame(seq: u64, update: Update) -> HostMessage {
        HostMessage::Frame(vp::Frame {
            window: 7,
            seq,
            width: 1,
            height: 2,
            scale: 1.0,
            format: PixelFormat::Bgrx8888,
            input_seq: 0,
            pts_us: 0,
            update,
        })
    }

    fn welcomed() -> Viewer<Uncompressed> {
        let mut v = Viewer::new(Uncompressed);
        assert_eq!(v.handle(HostMessage::Welcome { version: VERSION }), Ok(vec![Effect::Welcomed]));
        v
    }

    #[test]
    fn audio_packets_play_only_while_listening_to_a_known_stream() {
        let mut v = welcomed();
        let packet = |stream| HostDatagram::Audio(vp::AudioPacket { stream, seq: 1, pts_us: 0, data: Bytes::from_static(b"x") });
        let start = vp::AudioStart { stream: 3, window: 0, rate: 48_000, channels: 2, codec: vp::AudioCodec::Opus, name: "M".into() };
        assert_eq!(v.handle(HostMessage::AudioStart(start.clone())), Ok(vec![Effect::AudioStarted(start)]));
        assert_eq!(v.datagram(packet(3)), None, "not listening yet");
        v.handle(HostMessage::AudioRouting { listening: true }).unwrap();
        assert!(matches!(v.datagram(packet(3)), Some(Effect::AudioPacket(_))));
        assert_eq!(v.datagram(packet(4)), None, "unknown stream");
        assert_eq!(v.handle(HostMessage::AudioEnd { stream: 3 }), Ok(vec![Effect::AudioEnded(3)]));
        assert_eq!(v.datagram(packet(3)), None, "ended");
        assert_eq!(v.audio_preference(true), ViewerMessage::AudioPreference { always: true });
    }

    #[test]
    fn frames_before_their_window_wait_for_it() {
        let mut v = welcomed();
        let key = Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[1, 2, 3, 4, 5, 6, 7, 8]) };
        assert_eq!(v.handle(frame(1, key)), Ok(vec![]));
        let out = v.handle(HostMessage::WindowAdded { window: 7, title: "T".into(), width: 1, height: 2 }).unwrap();
        assert_eq!(out, [Effect::WindowAdded(7), Effect::Send(ViewerMessage::FrameAck { window: 7, seq: 1 }), Effect::Present(7)]);
        // A delta that moves row 1 up into row 0 and changes row 1.
        let delta = Update::Delta(Delta {
            zones: vec![Zone { first: 0, last: 1, shift: 1 }],
            rows: vec![RowRun { first: 1, last: 1 }],
            compression: Compression::None,
            data: Bytes::from_static(&[9, 9, 9, 9]),
        });
        v.handle(frame(2, delta)).unwrap();
        assert_eq!(&v.window(7).unwrap().picture.as_ref().unwrap().pixels[..], &[5, 6, 7, 8, 9, 9, 9, 9]);
    }

    #[test]
    fn frames_may_overtake_the_welcome() {
        let mut v = Viewer::new(Uncompressed);
        let key = Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[0; 8]) };
        assert_eq!(v.handle(frame(1, key)), Ok(vec![]));
        v.handle(HostMessage::Welcome { version: VERSION }).unwrap();
        let out = v.handle(HostMessage::WindowAdded { window: 7, title: String::new(), width: 1, height: 2 }).unwrap();
        assert!(out.contains(&Effect::Present(7)));
    }

    #[test]
    fn frames_of_removed_windows_are_dropped() {
        let mut v = welcomed();
        v.handle(HostMessage::WindowAdded { window: 7, title: String::new(), width: 1, height: 2 }).unwrap();
        v.handle(HostMessage::WindowRemoved { window: 7 }).unwrap();
        for seq in 1..=MAX_EARLY_FRAMES as u64 + 1 {
            let key = Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[0; 8]) };
            assert_eq!(v.handle(frame(seq, key)), Ok(vec![]));
        }
    }

    #[test]
    fn broken_streams_are_errors() {
        let mut v = Viewer::new(Uncompressed);
        assert_eq!(v.handle(HostMessage::WindowRemoved { window: 1 }), Err(ViewerError::NotWelcomed));
        let mut v = welcomed();
        v.handle(HostMessage::WindowAdded { window: 7, title: String::new(), width: 1, height: 2 }).unwrap();
        let key = Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[0; 8]) };
        assert!(matches!(v.handle(frame(2, key.clone())), Err(ViewerError::OutOfOrder { got: 2, expected: 1, .. })));
        let short = Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[0; 7]) };
        assert!(matches!(v.handle(frame(1, short)), Err(ViewerError::Frame { .. })));
    }

    #[test]
    fn pictures_are_changed_in_place_or_built_into_a_spare() {
        let mut v = welcomed();
        v.handle(HostMessage::WindowAdded { window: 7, title: String::new(), width: 1, height: 2 }).unwrap();
        let key = Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[1; 8]) };
        v.handle(frame(1, key)).unwrap();
        let first = v.window(7).unwrap().picture.as_ref().unwrap().pixels.as_ptr();
        let delta = |seq| {
            frame(
                seq,
                Update::Delta(Delta {
                    zones: vec![Zone { first: 0, last: 1, shift: 0 }],
                    rows: vec![RowRun { first: 0, last: 0 }],
                    compression: Compression::None,
                    data: Bytes::from_static(&[3; 4]),
                }),
            )
        };
        // Nobody holds the picture: the delta changes it in place.
        v.handle(delta(2)).unwrap();
        assert_eq!(v.window(7).unwrap().picture.as_ref().unwrap().pixels.as_ptr(), first);
        // The presenter holds it: the next goes into another buffer, and the held one is untouched.
        let held = v.window(7).unwrap().picture.as_ref().unwrap().pixels.clone();
        v.handle(delta(3)).unwrap();
        let now = v.window(7).unwrap().picture.as_ref().unwrap().pixels.clone();
        assert_ne!(now.as_ptr(), held.as_ptr());
        assert_eq!((&held[..4], &now[..4]), (&[2u8; 4][..], &[1u8; 4][..]));
        // Once the presenter lets go, its buffer comes back for the next spare.
        let held_ptr = held.as_ptr();
        drop((held, now));
        let keep = v.window(7).unwrap().picture.as_ref().unwrap().pixels.clone();
        v.handle(delta(4)).unwrap();
        assert_eq!(v.window(7).unwrap().picture.as_ref().unwrap().pixels.as_ptr(), held_ptr, "the dropped buffer was reused");
        drop(keep);
    }

    #[test]
    fn input_is_numbered_in_order() {
        let mut v = welcomed();
        let a = v.input(1, InputEvent::PointerLeave);
        let b = v.input(2, InputEvent::Text("x".into()));
        assert!(matches!((a, b), (ViewerMessage::Input(a), ViewerMessage::Input(b)) if (a.seq, b.seq) == (1, 2)));
    }
}

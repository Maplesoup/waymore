//! The viewer SDK core: a mirror of the host session as one viewer sees it.
//!
//! Host messages go in ([`Viewer::handle`]); what the viewer must do comes out
//! as [`Effect`]s: send an ack, open or close a native window, show a new
//! picture. Every frame is decoded (deltas need the one before), but showing
//! is the presenter's business: one slower than decoding shows the newest
//! picture and skips the rest. User input goes out through [`Viewer::input`],
//! numbered in the order it happened.
//!
//! Pure: no I/O, clocks or threads. Decompression is a port
//! ([`pw_frame::Decompressor`]); the presenter and UI events are the ports a
//! platform adapter implements ([`Presenter`], [`UiEvent`]).

use std::{collections::BTreeMap, sync::Arc};

use pw_frame::{Decompressor, FrameError, apply_delta};
use pw_proto::{
    VERSION,
    common::InputEvent,
    vp::{self, HostMessage, Update, ViewerMessage, WindowId},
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
    /// Shared with the presenter; the next delta copies it only if the
    /// presenter still holds it.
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
}

/// Something the user did, for the shell to pass on (sent by a platform adapter).
#[derive(Clone, Debug, PartialEq)]
pub enum UiEvent {
    Input { window: WindowId, event: InputEvent },
    Resize { window: WindowId, width: u32, height: u32 },
    Close { window: WindowId },
}

/// Shows remote windows (implemented by a platform adapter: one native window
/// per remote window, decision 11's per-window mode).
pub trait Presenter {
    fn window_added(&mut self, window: &RemoteWindow);
    fn window_removed(&mut self, id: WindowId);
    fn title_changed(&mut self, window: &RemoteWindow);
    /// The window has a new picture; a presenter slower than this shows only the newest.
    fn present(&mut self, window: &RemoteWindow);
}

pub struct Viewer<D> {
    welcomed: bool,
    windows: BTreeMap<WindowId, RemoteWindow>,
    early: BTreeMap<WindowId, Vec<vp::Frame>>,
    /// The highest window id announced (ids increase and aren't reused).
    max_announced: WindowId,
    last_input: u64,
    decompressor: D,
    scratch: Vec<u8>,
}

impl<D: Decompressor> Viewer<D> {
    pub fn new(decompressor: D) -> Self {
        Self {
            welcomed: false,
            windows: BTreeMap::new(),
            early: BTreeMap::new(),
            max_announced: 0,
            last_input: 0,
            decompressor,
            scratch: Vec::new(),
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
                self.windows.insert(window, RemoteWindow { id: window, title, width, height, picture: None });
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
        let pixels = match frame.update {
            Update::Keyframe { compression, pixels } => Arc::new(self.decompressor.decompress(compression, &pixels, len).map_err(err)?),
            Update::Delta(d) => {
                let Some(prev) = window.picture.take().filter(|p| (p.width, p.height) == (frame.width, frame.height)) else {
                    return Err(err(FrameError::NoReference));
                };
                let changed: usize = d.rows.iter().map(|r| (r.last.saturating_sub(r.first) + 1) as usize).sum();
                let stride = frame.width as usize * frame.format.bytes_per_pixel();
                let xor = self.decompressor.decompress(d.compression, &d.data, changed * stride).map_err(err)?;
                let mut pixels = prev.pixels;
                apply_delta(Arc::make_mut(&mut pixels), &mut self.scratch, frame.width, frame.height, &d.zones, &d.rows, &xor)
                    .map_err(err)?;
                pixels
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
            update,
        })
    }

    fn welcomed() -> Viewer<Uncompressed> {
        let mut v = Viewer::new(Uncompressed);
        assert_eq!(v.handle(HostMessage::Welcome { version: VERSION }), Ok(vec![Effect::Welcomed]));
        v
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
    fn input_is_numbered_in_order() {
        let mut v = welcomed();
        let a = v.input(1, InputEvent::PointerLeave);
        let b = v.input(2, InputEvent::Text("x".into()));
        assert!(matches!((a, b), (ViewerMessage::Input(a), ViewerMessage::Input(b)) if (a.seq, b.seq) == (1, 2)));
    }
}

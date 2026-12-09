//! Testkit v0.
//!
//! - [`fakes`]: an in-memory fake for every session port.
//! - [`FakeApp`] and [`FakeViewer`]: scripted ends of AP and VP.
//! - [`latency`]: input-to-picture latency, as the probe (`pw-probe`) measures it.
//! - [`process`]: the processes end-to-end tests run, each stopped with
//!   all it started, never seeing the desktop's displays.
//! - [`sim`]: the session core, one fake app and fake viewers wired together
//!   by links that a seeded random schedule drives, with input that can
//!   arrive out of order and twice. Same seed, same run.
//!
//! The tests in `tests/` use these: properties over many seeds, contract
//! tests every adapter of a port must pass, and an end-to-end run through the
//! real adapters.

pub mod bus;
pub mod conformance;
pub mod fakes;
pub mod fuzz;
pub mod latency;
pub mod process;
pub mod sim;
pub mod timed;

use bytes::Bytes;
use pw_frame::Uncompressed;
use pw_proto::{
    VERSION,
    ap::{self, AppMessage, Commit, Region},
    common::{InputEvent, PixelFormat},
    vp::{self, WindowId},
};
use pw_viewer_sdk::{Effect, Viewer};

/// A small deterministic random source (SplitMix64), so the testkit needs no
/// randomness crate and every run replays from its seed.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number in `0..n` (n > 0).
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    /// True with probability `p`.
    pub fn chance(&mut self, p: f64) -> bool {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64 <= p
    }
}

/// A test picture: row `y` is filled with the bytes of `rows[y]`, so pictures
/// are small but scrolls and edits look like real content to the codec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Canvas {
    pub width: u32,
    pub rows: Vec<u16>,
}

impl Canvas {
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, rows: (0..height as u16).collect() }
    }

    pub fn height(&self) -> u32 {
        self.rows.len() as u32
    }

    /// Packed BGRX.
    pub fn pixels(&self) -> Vec<u8> {
        self.rows.iter().flat_map(|&v| (0..self.width * 4).map(move |i| (v >> (8 * (i % 2))) as u8)).collect()
    }

    /// Changes the picture at random: scrolls (with new rows coming in) or
    /// edits a few rows. Returns the rows changed, as (first, last).
    pub fn change(&mut self, rng: &mut Rng, fresh: &mut u16) -> (usize, usize) {
        let h = self.rows.len();
        let mut new_row = || {
            *fresh = fresh.wrapping_add(1).max(1000);
            *fresh
        };
        if rng.chance(0.5) && h > 2 {
            let n = 1 + rng.below(h / 2);
            if rng.chance(0.5) {
                self.rows.rotate_left(n);
                for r in &mut self.rows[h - n..] {
                    *r = new_row();
                }
            } else {
                self.rows.rotate_right(n);
                for r in &mut self.rows[..n] {
                    *r = new_row();
                }
            }
            (0, h - 1)
        } else {
            let first = rng.below(h);
            let last = (first + rng.below(4)).min(h - 1);
            for r in &mut self.rows[first..=last] {
                *r = new_row();
            }
            (first, last)
        }
    }
}

/// A scripted app with one window: draws [`Canvas`] changes and records what
/// the host sends it.
#[derive(Debug)]
pub struct FakeApp {
    pub canvas: Canvas,
    /// Every picture committed, packed, in order.
    pub committed: Vec<Vec<u8>>,
    /// Input received: (serial, event).
    pub inputs: Vec<(u64, InputEvent)>,
    pub frame_dones: usize,
    fresh: u16,
}

impl FakeApp {
    pub fn new(width: u32, height: u32) -> Self {
        Self { canvas: Canvas::new(width, height), committed: Vec::new(), inputs: Vec::new(), frame_dones: 0, fresh: 0 }
    }

    /// Hello, a window, and its first picture.
    pub fn start(&mut self) -> Vec<AppMessage> {
        let (w, h) = (self.canvas.width, self.canvas.height());
        vec![
            AppMessage::Hello { version: VERSION, app_id: "org.post-wayland.FakeApp".into() },
            AppMessage::CreateWindow(ap::NewWindow { window: 1, title: "Fake".into(), width: w, height: h, ..Default::default() }),
            self.commit(0, h as usize - 1),
        ]
    }

    /// A random change, committed with only the changed rows.
    pub fn change(&mut self, rng: &mut Rng) -> AppMessage {
        let (first, last) = self.canvas.change(rng, &mut self.fresh);
        self.commit(first, last)
    }

    fn commit(&mut self, first: usize, last: usize) -> AppMessage {
        let pixels = self.canvas.pixels();
        let stride = self.canvas.width as usize * 4;
        let region = Region {
            x: 0,
            y: first as u32,
            width: self.canvas.width,
            height: (last - first + 1) as u32,
            source: ap::Source::Inline(Bytes::copy_from_slice(&pixels[first * stride..(last + 1) * stride])),
        };
        self.committed.push(pixels);
        let input_serial = self.inputs.last().map_or(0, |(s, _)| *s);
        AppMessage::Commit(Commit {
            whole: None,
            window: 1,
            width: self.canvas.width,
            height: self.canvas.height(),
            scale: 1.0,
            format: PixelFormat::Bgrx8888,
            regions: vec![region],
            input_serial,
            pts_us: 0,
        })
    }

    pub fn receive(&mut self, msg: ap::HostMessage) {
        match msg {
            ap::HostMessage::FrameDone { .. } => self.frame_dones += 1,
            ap::HostMessage::Input { serial, event, .. } => self.inputs.push((serial, event)),
            _ => {}
        }
    }
}

/// A viewer: the real SDK core, recording what it would show.
pub struct FakeViewer {
    pub viewer: Viewer<Uncompressed>,
    /// Pictures shown for each window, packed, in order.
    pub presented: Vec<(WindowId, Vec<u8>)>,
}

impl Default for FakeViewer {
    fn default() -> Self {
        Self { viewer: Viewer::new(Uncompressed), presented: Vec::new() }
    }
}

impl FakeViewer {
    /// Handles a host message; returns what the viewer sends back.
    pub fn receive(&mut self, msg: vp::HostMessage) -> Vec<vp::ViewerMessage> {
        let effects = self.viewer.handle(msg).unwrap_or_else(|e| panic!("the host broke VP: {e}"));
        let mut out = Vec::new();
        for effect in effects {
            match effect {
                Effect::Send(msg) => out.push(msg),
                Effect::Present(id) => {
                    let picture = self.viewer.window(id).and_then(|w| w.picture.as_ref()).expect("a presented window has a picture");
                    self.presented.push((id, picture.pixels.to_vec()));
                }
                _ => {}
            }
        }
        out
    }

    /// The window's current picture, packed.
    pub fn picture(&self, id: WindowId) -> Option<&[u8]> {
        self.viewer.window(id)?.picture.as_ref().map(|p| p.pixels.as_slice())
    }
}

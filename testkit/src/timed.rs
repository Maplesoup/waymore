//! A timed simulation (Stage 1 gate: "accessibility trees and focus events
//! from a fake app reach a fake viewer within the accessibility budget, and
//! audio arrives in sync with its window's frames").
//!
//! The real session core and the real viewer SDK core, on a virtual clock,
//! joined by links that behave like QUIC's: reliable streams deliver in
//! order (a lost packet holds back what follows by a round trip), and
//! datagrams arrive or don't, in any order; frames go as error-corrected
//! datagrams, late only when a repair can't cover a loss. The host repeats focus datagrams
//! at 0, 8 and 24 ms, as the QUIC adapter does, and the viewer repeats its
//! input likewise. A fake app answers every key press by moving focus in its
//! accessibility tree, drawing a frame and playing a click stamped with the
//! same time as the frame.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap},
};

use bytes::Bytes;
use pw_frame::Uncompressed;
use pw_proto::{
    VERSION, ap,
    common::{A11yNode, A11yUpdate, InputEvent, Key, PixelFormat},
    vp,
};
use pw_session::{AppId, Effect, Event, Session, ViewerId};
use pw_viewer_sdk::Viewer;

use crate::Rng;

const APP: AppId = AppId(1);
const VIEWER: ViewerId = ViewerId(1);
/// When repeated datagrams' copies leave, after the first (the QUIC adapter's).
const REPEATS_US: [u64; 2] = [8_000, 24_000];

/// The path between host and viewer.
#[derive(Clone, Copy, Debug)]
pub struct Path {
    pub rtt_ms: u64,
    /// Extra one-way delay, uniformly up to this.
    pub jitter_ms: u64,
    /// Chance a packet is lost (each direction).
    pub loss: f64,
}

/// What a run measured.
#[derive(Debug, Default)]
pub struct Measured {
    /// Key press to the viewer's mirror having the focus it causes (µs).
    pub focus_us: Vec<u64>,
    /// Key presses whose focus never arrived.
    pub focus_missed: usize,
    /// The viewer's tree equals the app's at the end.
    pub trees_match: bool,
    /// Per click heard: its packet's arrival minus its frame's (µs, signed).
    pub audio_after_frame_us: Vec<i64>,
    /// Clicks whose packet or frame never arrived.
    pub audio_missed: usize,
}

#[derive(Debug)]
enum Delivery {
    ToHost(Event),
    ToViewer(vp::HostMessage),
    DatagramToViewer(vp::HostDatagram),
    Wake,
    Key(u64),
}

struct Clock {
    queue: BinaryHeap<Reverse<(u64, u64)>>,
    items: BTreeMap<u64, Delivery>,
    next: u64,
    /// Per reliable stream, the last arrival (in order).
    streams: BTreeMap<&'static str, u64>,
}

impl Clock {
    fn at(&mut self, t: u64, d: Delivery) {
        self.next += 1;
        self.queue.push(Reverse((t, self.next)));
        self.items.insert(self.next, d);
    }
}

/// The fake app: three buttons, focus moving to the next on each key, and a
/// frame and a click per key, stamped alike.
struct App {
    tree: pw_a11y::Tree,
    focus: u64,
    presses: u64,
}

fn button(id: u64) -> A11yNode {
    A11yNode { id, role: "Button".into(), label: format!("Button {id}"), states: A11yNode::FOCUSABLE, ..Default::default() }
}

/// Runs `keys` key presses `interval_ms` apart over `path`, seeded.
pub fn run(seed: u64, path: Path, keys: u64, interval_ms: u64) -> Measured {
    let mut rng = Rng::new(seed);
    let one_way = path.rtt_ms * 500;
    let mut host = Session::new(Uncompressed).with_audio(pw_audio::Raw);
    let mut viewer = Viewer::new(Uncompressed);
    let mut app = App { tree: pw_a11y::Tree::default(), focus: 2, presses: 0 };
    let mut clock = Clock { queue: BinaryHeap::new(), items: BTreeMap::new(), next: 0, streams: BTreeMap::new() };
    let mut m = Measured::default();
    // Key press k: when it happened, and the focus it should cause.
    let mut pressed: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
    let mut focused: BTreeMap<u64, u64> = BTreeMap::new();
    // Clicks by timestamp: frame arrival, packet arrival.
    let mut frames_at: BTreeMap<u64, u64> = BTreeMap::new();
    let mut packets_at: BTreeMap<u64, u64> = BTreeMap::new();
    let mut window = None;

    // Over the path: a reliable stream delivers in order, a lost packet a
    // round trip late; a datagram is lost or arrives.
    macro_rules! stream {
        ($clock:expr, $now:expr, $name:expr, $delivery:expr) => {{
            let mut t = $now + one_way + rng.below(path.jitter_ms as usize * 1000 + 1) as u64;
            // Frames go as datagrams with a Reed-Solomon repair symbol (a
            // small frame: one of each), so one is late (a NACK and a
            // resend) only when both are lost; other messages are on QUIC
            // streams, a round trip late when their packet is lost.
            let lost = if $name == "frames" { rng.chance(path.loss) && rng.chance(path.loss) } else { rng.chance(path.loss) };
            if lost {
                t += path.rtt_ms * 1000;
            }
            let last = $clock.streams.entry($name).or_insert(0);
            t = t.max(*last);
            *last = t;
            $clock.at(t, $delivery);
        }};
    }
    macro_rules! datagram {
        ($clock:expr, $at:expr, $delivery:expr) => {{
            if !rng.chance(path.loss) {
                let t = $at + one_way + rng.below(path.jitter_ms as usize * 1000 + 1) as u64;
                $clock.at(t, $delivery);
            }
        }};
    }

    // Start: the app with its window and tree, the viewer attached with a screen reader.
    let mut out = Vec::new();
    out.extend(host.handle_at(Event::AppConnected(APP), 0));
    out.extend(host.handle_at(Event::FromApp(APP, ap::AppMessage::Hello { version: VERSION, app_id: "sim".into() }), 0));
    let new = ap::NewWindow { window: 1, title: "Sim".into(), width: 8, height: 8, ..Default::default() };
    out.extend(host.handle_at(Event::FromApp(APP, ap::AppMessage::CreateWindow(new)), 0));
    let nodes = [A11yNode { id: 1, role: "Window".into(), children: vec![2, 3, 4], ..Default::default() }, button(2), button(3), button(4)];
    let first = A11yUpdate { nodes: nodes.iter().map(pw_a11y::whole).collect(), root: 1, focus: 2, reset: true, ..Default::default() };
    app.tree.apply(&first).expect("a valid tree");
    out.extend(host.handle_at(Event::FromApp(APP, ap::AppMessage::A11yUpdate { window: 1, update: first, input_serial: 0 }), 0));
    out.extend(host.handle_at(
        Event::FromApp(
            APP,
            ap::AppMessage::AudioOpen(ap::AudioOpen { stream: 1, window: 1, rate: 48_000, channels: 1, name: "Click".into() }),
        ),
        0,
    ));
    out.extend(host.handle_at(Event::FromApp(APP, commit(0, 0)), 0));
    out.extend(host.handle_at(Event::ViewerConnected(VIEWER), 0));
    stream!(clock, 0, "up", Delivery::ToHost(Event::FromViewer(VIEWER, viewer.hello("sim"))));
    stream!(clock, 0, "up", Delivery::ToHost(Event::FromViewer(VIEWER, viewer.screen_reader(true))));
    for k in 0..keys {
        clock.at(1_000_000 + k * interval_ms * 1000, Delivery::Key(k));
    }
    let mut pending: Vec<(u64, Vec<Effect>)> = vec![(0, out)];

    loop {
        // The host's effects, routed over their links (an app's answer adds more).
        while let Some((now, effects)) = pending.pop() {
            for e in effects {
                match e {
                    Effect::ToApp(_, msg) => {
                        // The app is local: it answers at once.
                        if let ap::HostMessage::Input { serial, event: InputEvent::Key(k), .. } = &msg
                            && k.pressed
                        {
                            app.presses += 1;
                            app.focus = 2 + app.presses % 3;
                            let change = A11yUpdate { root: 1, focus: app.focus, ..Default::default() };
                            app.tree.apply(&change).expect("valid");
                            let mut answer = host.handle_at(
                                Event::FromApp(APP, ap::AppMessage::A11yUpdate { window: 1, update: change, input_serial: *serial }),
                                now,
                            );
                            let pts = now;
                            answer.extend(host.handle_at(Event::FromApp(APP, commit(*serial, pts)), now));
                            let samples = Bytes::from(std::iter::repeat_n(0.5f32.to_le_bytes(), 480).flatten().collect::<Vec<u8>>());
                            answer.extend(
                                host.handle_at(Event::FromApp(APP, ap::AppMessage::AudioData { stream: 1, pts_us: pts, samples }), now),
                            );
                            pending.push((now, answer));
                        }
                    }
                    Effect::ToViewer(_, msg) => {
                        let lane = if matches!(msg, vp::HostMessage::Frame(_)) { "frames" } else { "control" };
                        stream!(clock, now, lane, Delivery::ToViewer(msg));
                    }
                    Effect::DatagramToViewer(_, d) => {
                        let repeated = d.repeated();
                        datagram!(clock, now, Delivery::DatagramToViewer(d.clone()));
                        if repeated {
                            for r in REPEATS_US {
                                datagram!(clock, now + r, Delivery::DatagramToViewer(d.clone()));
                            }
                        }
                    }
                    Effect::WakeAt(t) => clock.at(t, Delivery::Wake),
                    _ => {}
                }
            }
        }
        let Some(Reverse((now, id))) = clock.queue.pop() else { break };
        let Some(delivery) = clock.items.remove(&id) else { continue };
        match delivery {
            Delivery::Wake => pending.push((now, host.handle_at(Event::Wake, now))),
            Delivery::ToHost(e) => pending.push((now, host.handle_at(e, now))),
            Delivery::Key(k) => {
                let Some(w) = window else { continue };
                let key = |pressed| InputEvent::Key(Key { code: "Tab".into(), key: "Tab".into(), pressed, ..Default::default() });
                let press = viewer.input(w, key(true));
                pressed.insert(k, (now, 2 + (k + 1) % 3));
                if let vp::ViewerMessage::Input(i) = &press {
                    // The stream, and datagram copies at 0, 8 and 24 ms.
                    for at in std::iter::once(now).chain(REPEATS_US.iter().map(|r| now + r)) {
                        if !rng.chance(path.loss) {
                            clock.at(at + one_way, Delivery::ToHost(Event::FromViewer(VIEWER, vp::ViewerMessage::Input(i.clone()))));
                        }
                    }
                }
                stream!(clock, now, "up", Delivery::ToHost(Event::FromViewer(VIEWER, press)));
                let release = viewer.input(w, key(false));
                stream!(clock, now, "up", Delivery::ToHost(Event::FromViewer(VIEWER, release)));
            }
            Delivery::ToViewer(msg) => {
                if let vp::HostMessage::Frame(f) = &msg
                    && f.pts_us != 0
                {
                    frames_at.entry(f.pts_us).or_insert(now);
                }
                if let vp::HostMessage::WindowAdded(a) = &msg {
                    window = Some(a.window);
                }
                let effects = viewer.handle(msg).expect("the viewer core accepts what the host sends");
                for e in effects {
                    if let pw_viewer_sdk::Effect::Send(reply) = e {
                        stream!(clock, now, "up", Delivery::ToHost(Event::FromViewer(VIEWER, reply)));
                    }
                }
            }
            Delivery::DatagramToViewer(d) => {
                if let vp::HostDatagram::Audio(p) = &d {
                    packets_at.entry(p.pts_us).or_insert(now);
                }
                viewer.datagram(d);
            }
        }
        // The viewer's mirror: whose focus is it now?
        if let Some(f) = window.and_then(|w| viewer.window(w)).map(|w| w.a11y.focus()) {
            for (&k, &(at, want)) in &pressed {
                if f == want && !focused.contains_key(&k) && now >= at {
                    focused.insert(k, now - at);
                }
            }
        }
    }
    for k in pressed.keys() {
        match focused.get(k) {
            Some(&us) => m.focus_us.push(us),
            None => m.focus_missed += 1,
        }
    }
    m.trees_match = window.and_then(|w| viewer.window(w)).is_some_and(|w| w.a11y.snapshot() == app.tree.snapshot());
    for (pts, frame) in &frames_at {
        match packets_at.get(pts) {
            Some(packet) => m.audio_after_frame_us.push(*packet as i64 - *frame as i64),
            None => m.audio_missed += 1,
        }
    }
    m
}

fn commit(input_serial: u64, pts_us: u64) -> ap::AppMessage {
    ap::AppMessage::Commit(ap::Commit {
        whole: None,
        window: 1,
        width: 8,
        height: 8,
        scale: 1.0,
        format: PixelFormat::Bgrx8888,
        regions: vec![ap::Region {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
            source: ap::Source::Inline(Bytes::from(vec![(input_serial % 251) as u8; 256])),
        }],
        input_serial,
        pts_us,
    })
}

//! Deterministic simulation of a session: the real session core, one
//! [`FakeApp`] and any number of [`FakeViewer`]s, joined by links.
//!
//! Each link is a queue. Reliable links deliver in order, like QUIC streams:
//! app to host and back, and per viewer a control stream each way plus a
//! frame stream from the host (so frames can overtake their window's
//! announcement, as on the real transport). Each viewer's input travels on a
//! datagram-like link instead, which may deliver out of order and twice
//! (the spike sends input on datagrams and duplicates it). A seeded schedule
//! picks which link moves next.

use std::collections::{BTreeMap, VecDeque};

use pw_frame::Uncompressed;
use pw_proto::{ap, vp};
use pw_session::{AppId, Effect, Event, Session, ViewerId};

use crate::{FakeApp, FakeViewer, Rng};

pub const APP: AppId = AppId(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Link {
    AppToHost,
    HostToApp,
    ViewerToHost(ViewerId),
    InputToHost(ViewerId),
    HostControl(ViewerId),
    HostFrames(ViewerId),
}

#[derive(Clone, Debug)]
enum Msg {
    App(ap::AppMessage),
    ToApp(ap::HostMessage),
    Viewer(vp::ViewerMessage),
    ToViewer(vp::HostMessage),
}

pub struct Sim {
    pub session: Session<Uncompressed>,
    pub app: FakeApp,
    pub viewers: BTreeMap<ViewerId, FakeViewer>,
    pub rng: Rng,
    /// Chance an input datagram is delivered and also kept for a second delivery.
    pub duplicate: f64,
    links: BTreeMap<Link, VecDeque<Msg>>,
}

impl Sim {
    /// A session with the app connected and its first picture on the way.
    pub fn new(seed: u64, width: u32, height: u32) -> Self {
        let mut sim = Self {
            session: Session::new(Uncompressed),
            app: FakeApp::new(width, height),
            viewers: BTreeMap::new(),
            rng: Rng::new(seed),
            duplicate: 0.2,
            links: BTreeMap::new(),
        };
        sim.session.handle(Event::AppConnected(APP));
        for msg in sim.app.start() {
            sim.queue(Link::AppToHost, Msg::App(msg));
        }
        sim
    }

    pub fn attach(&mut self, viewer: ViewerId) {
        let fake = FakeViewer::default();
        let hello = fake.viewer.hello("sim");
        self.viewers.insert(viewer, fake);
        self.host(Event::ViewerConnected(viewer));
        self.queue(Link::ViewerToHost(viewer), Msg::Viewer(hello));
    }

    /// The viewer's connection drops: whatever was in flight is lost.
    pub fn detach(&mut self, viewer: ViewerId) {
        self.links.retain(|link, _| !matches!(link, Link::ViewerToHost(v) | Link::InputToHost(v) | Link::HostControl(v) | Link::HostFrames(v) if *v == viewer));
        self.viewers.remove(&viewer);
        self.host(Event::ViewerGone(viewer));
    }

    /// The app draws a random change.
    pub fn app_changes(&mut self) {
        let msg = self.app.change(&mut self.rng);
        self.queue(Link::AppToHost, Msg::App(msg));
    }

    /// The user does something in a viewer's window.
    pub fn input(&mut self, viewer: ViewerId, window: vp::WindowId, event: pw_proto::common::InputEvent) {
        let msg = self.viewers.get_mut(&viewer).expect("attached").viewer.input(window, event);
        self.queue(Link::InputToHost(viewer), Msg::Viewer(msg));
    }

    /// Moves one message along a link the schedule picks. False when every
    /// link is empty.
    pub fn step(&mut self) -> bool {
        let busy: Vec<Link> = self.links.iter().filter(|(_, q)| !q.is_empty()).map(|(l, _)| *l).collect();
        if busy.is_empty() {
            return false;
        }
        let link = busy[self.rng.below(busy.len())];
        let queue = self.links.get_mut(&link).expect("busy");
        let msg = if let Link::InputToHost(_) = link {
            let i = self.rng.below(queue.len());
            if self.rng.chance(self.duplicate) { queue[i].clone() } else { queue.remove(i).expect("in range") }
        } else {
            queue.pop_front().expect("busy")
        };
        self.deliver(link, msg);
        true
    }

    /// Steps until nothing is in flight; panics if that takes more than `max` steps.
    pub fn settle(&mut self, max: usize) {
        for _ in 0..max {
            if !self.step() {
                return;
            }
        }
        panic!("the session didn't settle in {max} steps");
    }

    fn deliver(&mut self, link: Link, msg: Msg) {
        match (link, msg) {
            (Link::AppToHost, Msg::App(m)) => self.host(Event::FromApp(APP, m)),
            (Link::HostToApp, Msg::ToApp(m)) => self.app.receive(m),
            (Link::ViewerToHost(v) | Link::InputToHost(v), Msg::Viewer(m)) => self.host(Event::FromViewer(v, m)),
            (Link::HostControl(v) | Link::HostFrames(v), Msg::ToViewer(m)) => {
                let Some(viewer) = self.viewers.get_mut(&v) else { return };
                for reply in viewer.receive(m) {
                    self.queue(Link::ViewerToHost(v), Msg::Viewer(reply));
                }
            }
            (link, msg) => unreachable!("{msg:?} on {link:?}"),
        }
    }

    fn host(&mut self, event: Event) {
        for effect in self.session.handle(event) {
            match effect {
                Effect::ToApp(_, m) => self.queue(Link::HostToApp, Msg::ToApp(m)),
                Effect::ToViewer(v, m @ vp::HostMessage::Frame(_)) => self.queue(Link::HostFrames(v), Msg::ToViewer(m)),
                Effect::ToViewer(v, m) => self.queue(Link::HostControl(v), Msg::ToViewer(m)),
                Effect::CloseApp(_, reason) => panic!("the session closed the app: {reason}"),
                Effect::ForgetBuffer(..)
                | Effect::DatagramToViewer(..)
                | Effect::WakeAt(_)
                | Effect::StoreDevices(_)
                | Effect::StoreGrants(_)
                | Effect::StoreRecords(..)
                | Effect::Store(_)
                | Effect::Serve(_)
                | Effect::SharePicture { .. }
                | Effect::PassBuffer { .. } => {}
                Effect::CloseViewer(v, reason) => panic!("the session closed viewer {v:?}: {reason}"),
            }
        }
    }

    fn queue(&mut self, link: Link, msg: Msg) {
        self.links.entry(link).or_default().push_back(msg);
    }
}

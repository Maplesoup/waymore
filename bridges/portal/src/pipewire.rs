//! The desktop's PipeWire: a host window an app outside the host shares is
//! a video source there (pw-cast's), which the desktop's portal frontend
//! lets the app read and its session manager links. Sources live on this
//! thread; the portal tells it what to make, feed and drop.

use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    sync::mpsc,
    time::{Duration, Instant},
};

use pipewire as pw;
use tracing::{debug, warn};

/// Windows shared at once (Bound: another is refused, and its app hears
/// the portal session closed).
pub(crate) const SOURCES: usize = 16;
/// How long a new source may take to show up in the graph.
const APPEARS: Duration = Duration::from_secs(5);
/// The sources' node names: this, then the portal's number for the cast.
const PREFIX: &str = "waymore-portal-";

enum ToPw {
    /// A source for cast `id`, with its first picture; its node id goes
    /// back once the graph has it.
    Make {
        id: u32,
        width: u32,
        height: u32,
        pixels: bytes::Bytes,
        reply: mpsc::Sender<Result<u32, String>>,
    },
    Frame {
        id: u32,
        width: u32,
        height: u32,
        pixels: bytes::Bytes,
    },
    Close {
        id: u32,
    },
}

/// The PipeWire thread, told what to do.
#[derive(Clone)]
pub(crate) struct Pw {
    tx: pw::channel::Sender<ToPw>,
}

impl Pw {
    /// Starts the thread, connected to the desktop's PipeWire (as
    /// `PIPEWIRE_REMOTE` and `PIPEWIRE_RUNTIME_DIR` say, as for any client).
    pub(crate) fn start() -> anyhow::Result<Pw> {
        let (tx, rx) = pw::channel::channel();
        let (ready, started) = mpsc::channel();
        std::thread::Builder::new().name("pipewire".into()).spawn(move || {
            if let Err(e) = run(rx, &ready) {
                let _ = ready.send(Err(e.to_string()));
            }
        })?;
        started.recv_timeout(APPEARS)?.map_err(anyhow::Error::msg)?;
        Ok(Pw { tx })
    }

    /// Makes cast `id`'s source with its first picture: its node id, once
    /// it's in the graph.
    pub(crate) fn make(&self, id: u32, width: u32, height: u32, pixels: bytes::Bytes) -> Result<u32, String> {
        let (reply, node) = mpsc::channel();
        self.tx.send(ToPw::Make { id, width, height, pixels, reply }).map_err(|_| "PipeWire's thread ended")?;
        node.recv_timeout(APPEARS + Duration::from_secs(1)).map_err(|_| "PipeWire didn't make the source".to_string())?
    }

    pub(crate) fn frame(&self, id: u32, width: u32, height: u32, pixels: bytes::Bytes) {
        let _ = self.tx.send(ToPw::Frame { id, width, height, pixels });
    }

    pub(crate) fn close(&self, id: u32) {
        let _ = self.tx.send(ToPw::Close { id });
    }
}

#[derive(Default)]
struct Sources {
    /// Bound: SOURCES. By the portal's number for the cast.
    live: HashMap<u32, pw_cast::Source>,
    /// Bound: SOURCES. Sources not yet seen in the graph: who waits for
    /// the node id, and until when.
    waiting: HashMap<u32, (mpsc::Sender<Result<u32, String>>, Instant)>,
}

fn run(rx: pw::channel::Receiver<ToPw>, ready: &mpsc::Sender<Result<(), String>>) -> Result<(), pw::Error> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let _errors = core
        .add_listener_local()
        .error(|id, seq, res, message| warn!(id, seq, res, %message, "the desktop's PipeWire refused something"))
        .register();
    let registry = core.get_registry_rc()?;
    let sources = Rc::new(RefCell::new(Sources::default()));
    // A source's node in the graph: whoever made it gets its id.
    let _registry = registry
        .add_listener_local()
        .global({
            let sources = sources.clone();
            move |global| {
                if global.type_ != pw::types::ObjectType::Node {
                    return;
                }
                let Some(id) =
                    global.props.and_then(|p| p.get("node.name")).and_then(|n| n.strip_prefix(PREFIX)).and_then(|n| n.parse().ok())
                else {
                    return;
                };
                let mut s = sources.borrow_mut();
                if let Some(source) = s.live.get_mut(&id) {
                    source.node = Some((global.id, global.id));
                }
                if let Some((reply, _)) = s.waiting.remove(&id) {
                    debug!(cast = id, node = global.id, "the source is in the graph");
                    let _ = reply.send(Ok(global.id));
                }
            }
        })
        .register();
    let _commands = rx.attach(mainloop.loop_(), {
        let (sources, core) = (sources.clone(), core.clone());
        move |msg| command(&mut sources.borrow_mut(), &core, msg)
    });
    // Sources that never showed: their makers hear so.
    let timer = mainloop.loop_().add_timer({
        let sources = sources.clone();
        move |_| {
            let mut s = sources.borrow_mut();
            let late: Vec<u32> = s.waiting.iter().filter(|(_, (_, until))| Instant::now() > *until).map(|(&id, _)| id).collect();
            for id in late {
                if let Some((reply, _)) = s.waiting.remove(&id) {
                    let _ = reply.send(Err("the source didn't show up in PipeWire's graph".into()));
                }
                s.live.remove(&id);
            }
        }
    });
    let second = Some(Duration::from_secs(1));
    if timer.update_timer(second, second).into_result().is_err() {
        warn!("no timer for sources that never show");
    }
    let _ = ready.send(Ok(()));
    mainloop.run();
    Ok(())
}

fn command(s: &mut Sources, core: &pw::core::CoreRc, msg: ToPw) {
    match msg {
        ToPw::Make { id, width, height, pixels, reply } => {
            if s.live.len() >= SOURCES {
                let _ = reply.send(Err(format!("{SOURCES} windows are shared already")));
                return;
            }
            match pw_cast::Source::new(core, &format!("{PREFIX}{id}"), width, height) {
                Ok(mut source) => {
                    source.frame(width, height, pixels);
                    s.live.insert(id, source);
                    s.waiting.insert(id, (reply, Instant::now() + APPEARS));
                }
                Err(e) => {
                    let _ = reply.send(Err(format!("couldn't make the source: {e}")));
                }
            }
        }
        ToPw::Frame { id, width, height, pixels } => {
            if let Some(source) = s.live.get_mut(&id) {
                source.frame(width, height, pixels);
            }
        }
        ToPw::Close { id } => {
            s.live.remove(&id);
            s.waiting.remove(&id);
        }
    }
}

//! Legacy apps' audio (decision 20). The bridge runs a PipeWire of its own,
//! as it runs an Xwayland of its own: apps it launches get `PIPEWIRE_REMOTE`
//! and `PULSE_SERVER` pointing at it, so their sound goes to the session
//! instead of the desktop's speakers (and never touches the desktop's own
//! PipeWire). The daemon has no devices: a timer drives its graph, and one
//! silent sink is there for apps that want a device to play to.
//!
//! The bridge is that daemon's session manager. For each app stream (a
//! `Stream/Output/Audio` node) it opens a capture stream of its own and links
//! the app's ports to it, channel by channel; what the capture stream hears
//! goes, 48 kHz stereo f32, to the app's AP connection as an audio stream
//! ([`Output`]). Which app a stream belongs to comes from its process (see
//! `Bridge::audio_opened`).

use std::{
    cell::RefCell,
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use pipewire as pw;
use pw::{properties::properties, spa, types::ObjectType};
use smithay::reexports::calloop::channel::Sender;
use tracing::{debug, info, warn};

/// The graph's rate and the capture streams' format.
pub(crate) const RATE: u32 = 48_000;
pub(crate) const CHANNELS: u32 = 2;
/// Chunks of samples on their way to the bridge's loop at most; beyond it the
/// newest are dropped (the bridge has stalled; audio late is worse than lost).
const IN_FLIGHT: usize = 64;
/// App streams captured at once (Bound: another is left uncaptured).
const STREAMS: usize = 256;
/// Ports remembered (Bound: the graph's ports; at the limit new ones are ignored).
const PORTS: usize = 4096;
const CAPTURE_PREFIX: &str = "waymore-capture-";
/// The silent sink's node name.
const SINK: &str = "waymore";
/// The session's microphone: a source apps record from.
const SOURCE: &str = "waymore-microphone";
/// Microphone samples waiting for the source at most (200 ms): past it the
/// oldest are dropped (Bound).
const MIC_QUEUE: usize = 9600;

/// What the PipeWire thread tells the bridge.
pub(crate) enum Output {
    /// An app stream appeared: `node` names it from now on.
    Opened {
        node: u32,
        pid: u32,
        name: String,
    },
    /// Its next samples, interleaved stereo at [`RATE`] (hand the vector
    /// back through [`Daemon::recycle`]).
    Samples {
        node: u32,
        samples: Vec<f32>,
    },
    Closed {
        node: u32,
    },
    /// An app began recording (a `Stream/Input/Audio` node): it hears the
    /// session's microphone, the driving viewer's (draft 17).
    RecordOpened {
        node: u32,
        pid: u32,
        name: String,
    },
    RecordClosed {
        node: u32,
    },
    /// A shared window's source is in the graph: `node` names it to apps.
    CastReady {
        cast: u32,
        node: u32,
    },
    /// It couldn't be made (or there are too many): the cast is over.
    CastFailed {
        cast: u32,
    },
}

/// The bridge's PipeWire: the daemon process and the thread that manages it.
pub(crate) struct Daemon {
    child: Child,
    conf: PathBuf,
    /// The daemon's socket name (for `PIPEWIRE_REMOTE`) and its PulseAudio socket.
    pub(crate) remote: String,
    pub(crate) pulse: PathBuf,
    quit: pw::channel::Sender<()>,
    /// Shared windows' pictures, for their sources.
    cast: pw::channel::Sender<crate::cast::ToCast>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Sample vectors handed back for reuse.
    recycle: mpsc::Sender<Vec<f32>>,
    in_flight: Arc<AtomicUsize>,
    /// What the session's microphone heard, for the source to play.
    mic: Arc<std::sync::Mutex<std::collections::VecDeque<f32>>>,
}

/// How long the bridge waits for its PipeWire to take connections.
const READY_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

impl Daemon {
    /// Starts the daemon for the bridge on Wayland socket `socket_name`
    /// (its sockets beside it in `runtime`), and the thread managing it.
    pub(crate) fn start(runtime: &Path, socket_name: &str, out: Sender<Output>) -> std::io::Result<Daemon> {
        let remote = format!("{socket_name}-pipewire");
        let pulse = runtime.join(format!("{socket_name}-pulse"));
        let conf = runtime.join(format!("{socket_name}-pipewire.conf"));
        std::fs::write(&conf, config(&remote, &pulse))?;
        // Ends with the bridge even if the bridge is killed (setpriv's
        // parent-death signal), so no daemon outlives it.
        let mut cmd = if Path::new("/usr/bin/setpriv").exists() {
            let mut c = Command::new("setpriv");
            c.args(["--pdeathsig", "TERM", "pipewire"]);
            c
        } else {
            Command::new("pipewire")
        };
        // Its PulseAudio server connects to the daemon it's in, never the desktop's.
        cmd.arg("-c").arg(&conf).env("PIPEWIRE_REMOTE", &remote).env_remove("PIPEWIRE_PROPS");
        let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::inherit()).spawn()?;
        // Apps launched next connect at once: wait until it takes connections
        // (else an early one fails: "Host is down").
        let started = std::time::Instant::now();
        let listening = |path: &Path| std::os::unix::net::UnixStream::connect(path).is_ok();
        while !(listening(&runtime.join(&remote)) && listening(&pulse)) {
            if let Some(status) = child.try_wait()? {
                return Err(std::io::Error::other(format!("the bridge's PipeWire exited at once ({status})")));
            }
            if started.elapsed() > READY_WITHIN {
                warn!("audio: the bridge's PipeWire isn't taking connections yet; going on");
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        info!(pid = child.id(), %remote, pulse = %pulse.display(), "audio: the bridge's PipeWire started");
        let (quit, quit_rx) = pw::channel::channel();
        let (cast, cast_rx) = pw::channel::channel();
        let (recycle, recycled) = mpsc::channel();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let (thread_remote, thread_flight) = (remote.clone(), in_flight.clone());
        let mic = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::with_capacity(MIC_QUEUE)));
        let thread_mic = mic.clone();
        let thread = std::thread::Builder::new().name("audio".into()).spawn(move || {
            if let Err(e) = manage(&thread_remote, out, quit_rx, cast_rx, recycled, thread_flight, thread_mic) {
                warn!(error = %e, "audio: lost the bridge's PipeWire");
            }
        })?;
        Ok(Daemon { child, conf, remote, pulse, quit, cast, thread: Some(thread), recycle, in_flight, mic })
    }

    /// What the session's microphone heard (48 kHz mono): the source plays
    /// it to apps recording.
    pub(crate) fn heard(&self, samples: impl Iterator<Item = f32>) {
        let mut queue = self.mic.lock().unwrap();
        queue.extend(samples);
        let over = queue.len().saturating_sub(MIC_QUEUE);
        queue.drain(..over);
    }

    /// A shared window's picture, for cast `cast`'s source.
    pub(crate) fn cast_frame(&self, cast: u32, width: u32, height: u32, pixels: bytes::Bytes) {
        let _ = self.cast.send(crate::cast::ToCast::Frame { cast, width, height, pixels });
    }

    /// Cast `cast` is over: its source goes.
    pub(crate) fn cast_close(&self, cast: u32) {
        let _ = self.cast.send(crate::cast::ToCast::Close { cast });
    }

    /// Hands a sample vector back for the next chunk.
    pub(crate) fn recycle(&self, mut samples: Vec<f32>) {
        samples.clear();
        self.in_flight.fetch_sub(1, Ordering::Relaxed);
        let _ = self.recycle.send(samples);
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.quit.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(pid) = rustix::process::Pid::from_raw(self.child.id() as i32) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        }
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(1) {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = std::fs::remove_file(&self.conf);
        let _ = std::fs::remove_file(&self.pulse);
    }
}

/// The daemon's configuration: the native and PulseAudio protocols, links
/// made on request, a timer driving the graph at 10 ms, and a silent sink.
/// Nothing that opens devices, talks to D-Bus or asks for realtime.
fn config(remote: &str, pulse: &Path) -> String {
    format!(
        r#"context.properties = {{
    core.daemon = true
    core.name = "{remote}"
    default.clock.rate = {RATE}
    default.clock.allowed-rates = [ {RATE} ]
    default.clock.quantum = 480
    default.clock.min-quantum = 480
    default.clock.max-quantum = 480
    mem.allow-mlock = false
}}
context.spa-libs = {{
    audio.convert.* = audioconvert/libspa-audioconvert
    audio.adapt     = audioconvert/libspa-audioconvert
    support.*       = support/libspa-support
}}
context.modules = [
    {{ name = libpipewire-module-protocol-native }}
    {{ name = libpipewire-module-metadata }}
    {{ name = libpipewire-module-spa-node-factory }}
    {{ name = libpipewire-module-client-node }}
    {{ name = libpipewire-module-access }}
    {{ name = libpipewire-module-adapter }}
    {{ name = libpipewire-module-link-factory }}
    {{ name = libpipewire-module-protocol-pulse
        args = {{
            server.address = [ "unix:{pulse}" ]
            server.dbus-name = ""
            remote.name = "{remote}"
        }}
    }}
]
stream.properties = {{
    adapter.auto-port-config = {{ mode = dsp }}
}}
context.objects = [
    {{ factory = metadata args = {{ metadata.name = default }} }}
    {{ factory = spa-node-factory
        args = {{
            factory.name    = support.node.driver
            node.name       = Dummy-Driver
            node.group      = pipewire.dummy
            priority.driver = 20000
        }}
    }}
    {{ factory = adapter
        args = {{
            factory.name     = support.null-audio-sink
            node.name        = waymore
            node.description = "The session"
            media.class      = Audio/Sink
            audio.position   = [ FL FR ]
            priority.session = 1000
            adapter.auto-port-config = {{ mode = dsp monitor = false control = false position = preserve }}
        }}
    }}
]
"#,
        pulse = pulse.display()
    )
}

/// A port in the daemon's graph.
struct Port {
    node: u32,
    output: bool,
    channel: String,
}

/// An app stream being captured.
struct Capture {
    stream: pw::stream::StreamRc,
    _listener: pw::stream::StreamListener<()>,
    /// The app's node, bound for its full properties (the registry's
    /// leave out the process), and announced to the bridge once they're in.
    app_node: pw::node::Node,
    _info: pw::node::NodeListener,
    /// A PulseAudio app's stream (made in the daemon), and how many
    /// channels its volumes were last set for: with no session manager to
    /// restore them they start empty, which is silence.
    pulse: bool,
    volumes: usize,
    /// The capture stream's node, once it's in the graph.
    node: Option<u32>,
    /// Its links, by the input port (the capture stream's or the silent
    /// sink's): from which app port, and the link (kept alive here). Bound:
    /// the two ports of each.
    links: HashMap<u32, (u32, pw::link::Link)>,
}

#[derive(Default)]
struct Graph {
    /// Bound: PORTS.
    ports: HashMap<u32, Port>,
    /// Bound: STREAMS, by app node.
    captures: HashMap<u32, Capture>,
    /// Capture nodes' app nodes. Bound: one per capture.
    ours: HashMap<u32, u32>,
    /// Clients' processes (as the daemon saw them connect). Bound: PORTS.
    clients: HashMap<u32, u32>,
    /// The silent sink, and the microphone source.
    sink: Option<u32>,
    source: Option<u32>,
    /// Bound: STREAMS, by node. Apps' recording streams.
    records: HashMap<u32, Record>,
    /// Bound: cast::CASTS (another fails). Shared windows' sources, by the bridge's number.
    casts: HashMap<u32, crate::cast::Cast>,
    /// Bound: STREAMS (another isn't linked). Apps' video streams, by node.
    readers: HashMap<u32, crate::cast::Reader>,
}

/// An app's recording stream, fed by the microphone source.
struct Record {
    node: pw::node::Node,
    _info: pw::node::NodeListener,
    /// As for captures: a PulseAudio app's, and its volumes' channels.
    pulse: bool,
    volumes: usize,
    /// By its input port: from which source port, and the link. Bound: its ports.
    links: HashMap<u32, (u32, pw::link::Link)>,
}

/// The PipeWire thread: connects to the daemon (retrying while it starts),
/// captures app streams as they come and go, until told to quit.
fn manage(
    remote: &str,
    out: Sender<Output>,
    quit: pw::channel::Receiver<()>,
    casts: pw::channel::Receiver<crate::cast::ToCast>,
    recycled: mpsc::Receiver<Vec<f32>>,
    in_flight: Arc<AtomicUsize>,
    mic: Arc<std::sync::Mutex<std::collections::VecDeque<f32>>>,
) -> Result<(), pw::Error> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let started = Instant::now();
    let core = loop {
        match context.connect_rc(Some(properties! { *pw::keys::REMOTE_NAME => remote })) {
            Ok(core) => break core,
            Err(e) if started.elapsed() > Duration::from_secs(5) => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let _quit = quit.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        move |()| mainloop.quit()
    });
    let _errors = core
        .add_listener_local()
        .error(|id, seq, res, message| warn!(id, seq, res, %message, "audio: the bridge's PipeWire refused something"))
        .register();
    let registry = core.get_registry_rc()?;
    let graph = Rc::new(RefCell::new(Graph::default()));
    let _casts = casts.attach(mainloop.loop_(), {
        let (graph, core, out) = (graph.clone(), core.clone(), out.clone());
        move |msg| cast(&mut graph.borrow_mut(), &core, &out, msg)
    });
    // The session's microphone, for apps to record from.
    let (_source, _source_listener) = source(&core, mic)?;
    let recycled = Rc::new(recycled);
    let _registry_listener = registry
        .add_listener_local()
        .global({
            let (graph, core, out, registry) = (graph.clone(), core.clone(), out.clone(), registry.clone());
            move |global| {
                let Some(props) = global.props else { return };
                tracing::trace!(id = global.id, kind = ?global.type_, ?props, "audio: in the graph");
                match global.type_ {
                    ObjectType::Node => {
                        let name = props.get("node.name").unwrap_or_default();
                        if let Some(app) = name.strip_prefix(CAPTURE_PREFIX).and_then(|n| n.parse::<u32>().ok()) {
                            let mut g = graph.borrow_mut();
                            if let Some(c) = g.captures.get_mut(&app) {
                                c.node = Some(global.id);
                                g.ours.insert(global.id, app);
                            }
                            link(&mut g, &core, app);
                            return;
                        }
                        if let Some(n) = name.strip_prefix(crate::cast::PREFIX).and_then(|n| n.parse::<u32>().ok()) {
                            let mut g = graph.borrow_mut();
                            let serial = props.get("object.serial").and_then(|s| s.parse().ok()).unwrap_or(global.id);
                            if let Some(c) = g.casts.get_mut(&n) {
                                c.node = Some((global.id, serial));
                                let _ = out.send(Output::CastReady { cast: n, node: global.id });
                            }
                            link_readers(&mut g, &core);
                            return;
                        }
                        if props.get("media.class") == Some("Stream/Input/Video") {
                            if graph.borrow().readers.len() >= STREAMS {
                                return warn!(node = global.id, "cast: too many video streams; this one isn't linked");
                            }
                            let Ok(node) = registry.bind::<pw::node::Node, _>(global) else { return };
                            let reader = crate::cast::Reader::new(node, {
                                let (graph, core) = (Rc::downgrade(&graph), core.clone());
                                move || {
                                    if let Some(graph) = graph.upgrade() {
                                        link_readers(&mut graph.borrow_mut(), &core);
                                    }
                                }
                            });
                            graph.borrow_mut().readers.insert(global.id, reader);
                            return;
                        }
                        if name == SINK && props.get("media.class") == Some("Audio/Sink") {
                            let mut g = graph.borrow_mut();
                            g.sink = Some(global.id);
                            let apps: Vec<u32> = g.captures.keys().copied().collect();
                            for app in apps {
                                link(&mut g, &core, app);
                            }
                            return;
                        }
                        if name == SOURCE {
                            let mut g = graph.borrow_mut();
                            g.source = Some(global.id);
                            let records: Vec<u32> = g.records.keys().copied().collect();
                            for r in records {
                                link_record(&mut g, &core, r);
                            }
                            return;
                        }
                        let pulse = props.get("client.api") == Some("pipewire-pulse");
                        if props.get("media.class") == Some("Stream/Input/Audio") {
                            if graph.borrow().records.len() >= STREAMS {
                                return warn!(node = global.id, "audio: too many recordings; this one hears nothing");
                            }
                            let Ok(node) = registry.bind::<pw::node::Node, _>(global) else { return };
                            if !pulse {
                                dsp_ports(&node, spa::utils::Direction::Input);
                            }
                            let info = announce(&node, global.id, &out, &graph, true);
                            graph
                                .borrow_mut()
                                .records
                                .insert(global.id, Record { node, _info: info, pulse, volumes: 0, links: HashMap::new() });
                            return;
                        }
                        if props.get("media.class") != Some("Stream/Output/Audio") {
                            return;
                        }
                        if graph.borrow().captures.len() >= STREAMS {
                            warn!(node = global.id, "audio: too many streams; this one isn't captured");
                            return;
                        }
                        let node = match registry.bind::<pw::node::Node, _>(global) {
                            Ok(node) => node,
                            Err(e) => return warn!(error = %e, "audio: couldn't look at a stream"),
                        };
                        // A port per channel, to link from (what a session manager
                        // does; PulseAudio apps' streams, made in the daemon, have theirs).
                        if props.get("client.api") != Some("pipewire-pulse") {
                            dsp_ports(&node, spa::utils::Direction::Output);
                        }
                        let info = announce(&node, global.id, &out, &graph, false);
                        match capture(&core, global.id, &out, &recycled, &in_flight, node, info) {
                            Ok(mut c) => {
                                c.pulse = pulse;
                                graph.borrow_mut().captures.insert(global.id, c);
                            }
                            Err(e) => warn!(error = %e, "audio: couldn't capture a stream"),
                        }
                    }
                    ObjectType::Client => {
                        let mut g = graph.borrow_mut();
                        if let Some(pid) = props.get("pipewire.sec.pid").and_then(|p| p.parse().ok())
                            && g.clients.len() < PORTS
                        {
                            g.clients.insert(global.id, pid);
                        }
                    }
                    ObjectType::Port => {
                        let (Some(node), Some(direction)) =
                            (props.get("node.id").and_then(|n| n.parse::<u32>().ok()), props.get("port.direction"))
                        else {
                            return;
                        };
                        if props.get("port.monitor") == Some("true") {
                            return;
                        }
                        let mut g = graph.borrow_mut();
                        if g.ports.len() >= PORTS {
                            return;
                        }
                        let channel = props.get("audio.channel").unwrap_or_default().to_string();
                        g.ports.insert(global.id, Port { node, output: direction == "out", channel });
                        if Some(node) == g.source {
                            let records: Vec<u32> = g.records.keys().copied().collect();
                            for r in records {
                                link_record(&mut g, &core, r);
                            }
                        } else if g.records.contains_key(&node) {
                            link_record(&mut g, &core, node);
                        } else {
                            let app = g.ours.get(&node).copied().unwrap_or(node);
                            link(&mut g, &core, app);
                        }
                        link_readers(&mut g, &core);
                    }
                    _ => {}
                }
            }
        })
        .global_remove({
            let (graph, out, core) = (graph.clone(), out.clone(), core.clone());
            move |id| {
                let mut g = graph.borrow_mut();
                // A port that goes takes its links (an app's ports are
                // replaced when it's given new ones): link again.
                if let Some(port) = g.ports.remove(&id) {
                    for c in g.captures.values_mut() {
                        c.links.retain(|&input, (output, _)| input != id && *output != id);
                    }
                    for r in g.records.values_mut() {
                        r.links.retain(|&input, (output, _)| input != id && *output != id);
                    }
                    for r in g.readers.values_mut() {
                        r.links.retain(|&input, (output, _)| input != id && *output != id);
                    }
                    let app = g.ours.get(&port.node).copied().unwrap_or(port.node);
                    link(&mut g, &core, app);
                    if g.records.contains_key(&port.node) {
                        link_record(&mut g, &core, port.node);
                    }
                }
                if g.records.remove(&id).is_some() {
                    let _ = out.send(Output::RecordClosed { node: id });
                }
                g.clients.remove(&id);
                g.readers.remove(&id);
                if let Some(c) = g.captures.remove(&id) {
                    if let Some(node) = c.node {
                        g.ours.remove(&node);
                    }
                    let _ = c.stream.disconnect();
                    let _ = out.send(Output::Closed { node: id });
                }
            }
        })
        .register();
    info!("audio: managing the bridge's PipeWire");
    mainloop.run();
    Ok(())
}

/// A capture stream for app node `app`: not linked by itself (there's no
/// session manager; [`link`] does it), its samples sent on as they arrive.
fn capture(
    core: &pw::core::CoreRc,
    app: u32,
    out: &Sender<Output>,
    recycled: &Rc<mpsc::Receiver<Vec<f32>>>,
    in_flight: &Arc<AtomicUsize>,
    app_node: pw::node::Node,
    app_info: pw::node::NodeListener,
) -> Result<Capture, pw::Error> {
    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::NODE_NAME => format!("{CAPTURE_PREFIX}{app}"),
        "node.autoconnect" => "false",
        // A port per channel from the start, to link to.
        "adapter.auto-port-config" => "{ mode = dsp monitor = false control = false position = preserve }",
    };
    let stream = pw::stream::StreamRc::new(core.clone(), &format!("{CAPTURE_PREFIX}{app}"), props)?;
    let (out, recycled, in_flight) = (out.clone(), recycled.clone(), in_flight.clone());
    let listener = stream
        .add_local_listener_with_user_data(())
        .process(move |stream, ()| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let Some(data) = buffer.datas_mut().first_mut() else { return };
            let size = data.chunk().size() as usize;
            let Some(bytes) = data.data() else { return };
            let bytes = &bytes[..size.min(bytes.len())];
            if bytes.is_empty() || in_flight.load(Ordering::Relaxed) >= IN_FLIGHT {
                return;
            }
            let mut samples = recycled.try_recv().unwrap_or_else(|_| Vec::with_capacity(4096));
            samples.extend(bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
            in_flight.fetch_add(1, Ordering::Relaxed);
            let _ = out.send(Output::Samples { node: app, samples });
        })
        .register()?;
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: stereo(spa::param::audio::AudioFormat::F32LE).into(),
    };
    let bytes = spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(object))
        .map_err(|_| pw::Error::CreationFailed)?
        .0
        .into_inner();
    let mut params = [spa::pod::Pod::from_bytes(&bytes).ok_or(pw::Error::CreationFailed)?];
    stream.connect(spa::utils::Direction::Input, None, pw::stream::StreamFlags::MAP_BUFFERS, &mut params)?;
    Ok(Capture { stream, _listener: listener, app_node, _info: app_info, pulse: false, volumes: 0, node: None, links: HashMap::new() })
}

/// Asks a stream node for a port per channel in `direction` (DSP mode, two
/// channels, FL and FR: its adapter mixes whatever it plays to them), as a
/// session manager does before linking it.
fn dsp_ports(node: &pw::node::Node, direction: spa::utils::Direction) {
    use spa::pod::{Property, PropertyFlags, Value};
    let format = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::Format.as_raw(),
        properties: stereo(spa::param::audio::AudioFormat::F32P).into(),
    };
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamPortConfig.as_raw(),
        id: spa::param::ParamType::PortConfig.as_raw(),
        properties: vec![
            Property {
                key: spa::sys::SPA_PARAM_PORT_CONFIG_direction,
                flags: PropertyFlags::empty(),
                value: Value::Id(spa::utils::Id(direction.as_raw())),
            },
            Property {
                key: spa::sys::SPA_PARAM_PORT_CONFIG_mode,
                flags: PropertyFlags::empty(),
                value: Value::Id(spa::utils::Id(spa::sys::SPA_PARAM_PORT_CONFIG_MODE_dsp)),
            },
            Property { key: spa::sys::SPA_PARAM_PORT_CONFIG_format, flags: PropertyFlags::empty(), value: Value::Object(format) },
        ],
    };
    let Ok((bytes, _)) = spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object)) else {
        return;
    };
    let bytes = bytes.into_inner();
    if let Some(pod) = spa::pod::Pod::from_bytes(&bytes) {
        node.set_param(spa::param::ParamType::PortConfig, 0, pod);
    }
}

/// Sets a stream's volume to full on each of its `channels`.
fn full_volume(node: &pw::node::Node, channels: usize) {
    use spa::pod::{Property, PropertyFlags, Value, ValueArray};
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamProps.as_raw(),
        id: spa::param::ParamType::Props.as_raw(),
        properties: vec![Property {
            key: spa::sys::SPA_PROP_channelVolumes,
            flags: PropertyFlags::empty(),
            value: Value::ValueArray(ValueArray::Float(vec![1.0; channels.min(spa::param::audio::MAX_CHANNELS)])),
        }],
    };
    let Ok((bytes, _)) = spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object)) else {
        return;
    };
    let bytes = bytes.into_inner();
    if let Some(pod) = spa::pod::Pod::from_bytes(&bytes) {
        node.set_param(spa::param::ParamType::Props, 0, pod);
    }
}

/// Stereo (FL, FR) at the graph's rate, in `format`.
fn stereo(format: spa::param::audio::AudioFormat) -> spa::param::audio::AudioInfoRaw {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(format);
    info.set_rate(RATE);
    info.set_channels(CHANNELS);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    info
}

/// What the bridge says of a cast: its source made with its first picture
/// (or the cast failed), fed the newer ones, gone when it's over.
fn cast(graph: &mut Graph, core: &pw::core::CoreRc, out: &Sender<Output>, msg: crate::cast::ToCast) {
    match msg {
        crate::cast::ToCast::Frame { cast, width, height, pixels } => {
            if let Some(c) = graph.casts.get_mut(&cast) {
                return c.frame(width, height, pixels);
            }
            if graph.casts.len() >= crate::cast::CASTS {
                warn!(cast, "cast: too many windows shared; this one isn't");
                let _ = out.send(Output::CastFailed { cast });
                return;
            }
            match crate::cast::Cast::new(core, cast, width, height) {
                Ok(mut c) => {
                    c.frame(width, height, pixels);
                    graph.casts.insert(cast, c);
                }
                Err(e) => {
                    warn!(cast, error = %e, "cast: couldn't make the shared window's source");
                    let _ = out.send(Output::CastFailed { cast });
                }
            }
        }
        crate::cast::ToCast::Close { cast } => {
            graph.casts.remove(&cast);
        }
    }
}

/// Links apps' video streams to the sources they target.
fn link_readers(graph: &mut Graph, core: &pw::core::CoreRc) {
    let Graph { ports, casts, readers, .. } = graph;
    for (&node, reader) in readers.iter_mut() {
        let Some(source) = reader.target.get().and_then(|t| crate::cast::source_of(casts, t)) else { continue };
        connect(ports, core, source, node, &mut reader.links);
    }
}

/// Links app node `app`'s output ports to its capture stream's inputs, and
/// to the silent sink's (PipeWire's PulseAudio server confirms a stream
/// only once it plays to a sink; it also gives the app a device to name):
/// each input from the output of its channel (a mono stream's one port to
/// both; unpositioned ports in order), as ports appear.
fn link(graph: &mut Graph, core: &pw::core::CoreRc, app: u32) {
    let Graph { ports, captures, sink, .. } = graph;
    let Some(c) = captures.get_mut(&app) else { return };
    let outputs = ports.values().filter(|p| p.node == app && p.output).count();
    if c.pulse && outputs != c.volumes {
        c.volumes = outputs;
        full_volume(&c.app_node, c.volumes);
    }
    for target in [c.node, *sink].into_iter().flatten() {
        connect(ports, core, app, target, &mut c.links);
    }
}

/// Links the microphone source's ports to recording `node`'s inputs.
fn link_record(graph: &mut Graph, core: &pw::core::CoreRc, node: u32) {
    let Graph { ports, records, source, .. } = graph;
    let Some(r) = records.get_mut(&node) else { return };
    let inputs = ports.values().filter(|p| p.node == node && !p.output).count();
    if r.pulse && inputs != r.volumes {
        r.volumes = inputs;
        full_volume(&r.node, r.volumes);
    }
    if let Some(source) = *source {
        connect(ports, core, source, node, &mut r.links);
    }
}

/// Links node `from`'s outputs to node `to`'s inputs not linked yet: each
/// input from the output of its channel, else a mono output, else the
/// unpositioned ones in order (AUX0 to FL, AUX1 to FR).
fn connect(ports: &HashMap<u32, Port>, core: &pw::core::CoreRc, from: u32, to: u32, links: &mut HashMap<u32, (u32, pw::link::Link)>) {
    for (&input, port) in ports.iter().filter(|(_, p)| p.node == to && !p.output) {
        if links.contains_key(&input) {
            continue;
        }
        let aux = if port.channel == "FR" { "AUX1" } else { "AUX0" };
        let outputs = || ports.iter().filter(|(_, p)| p.node == from && p.output);
        let Some((&output, _)) = outputs()
            .find(|(_, p)| p.channel == port.channel)
            .or_else(|| outputs().find(|(_, p)| p.channel == "MONO"))
            .or_else(|| outputs().find(|(_, p)| p.channel == aux))
        else {
            continue;
        };
        let props = properties! {
            "link.output.node" => from.to_string(),
            "link.output.port" => output.to_string(),
            "link.input.node" => to.to_string(),
            "link.input.port" => input.to_string(),
        };
        match core.create_object::<pw::link::Link>("link-factory", &props) {
            Ok(l) => {
                debug!(from, output, to, input, channel = %port.channel, "audio: linked");
                links.insert(input, (output, l));
            }
            Err(e) => warn!(error = %e, "audio: couldn't link a stream"),
        }
    }
}

/// Watches an app stream's node for its full properties, then tells the
/// bridge whose it is (Opened, or RecordOpened for a recording).
fn announce(node: &pw::node::Node, id: u32, out: &Sender<Output>, graph: &Rc<RefCell<Graph>>, record: bool) -> pw::node::NodeListener {
    let (announced, out, clients) = (std::cell::Cell::new(false), out.clone(), graph.clone());
    node.add_listener_local()
        .info(move |info| {
            let Some(props) = info.props() else { return };
            if announced.replace(true) {
                return;
            }
            // What the app says (a PulseAudio app's arrives this way, its
            // connection being the daemon's own), else the process that connected.
            let client = props.get("client.id").and_then(|c| c.parse::<u32>().ok());
            let known = client.and_then(|c| clients.borrow().clients.get(&c).copied());
            let pid = props.get("application.process.id").and_then(|p| p.parse().ok()).or(known).unwrap_or(0);
            let name =
                props.get("media.name").filter(|n| !n.is_empty()).or_else(|| props.get("application.name")).unwrap_or_default().to_string();
            debug!(node = id, pid, %name, record, "audio: an app stream");
            let _ = out.send(if record { Output::RecordOpened { node: id, pid, name } } else { Output::Opened { node: id, pid, name } });
        })
        .register()
}

/// The session's microphone as a source in the bridge's PipeWire (mono at
/// the graph's rate): each cycle it plays what the session heard, or
/// silence when nothing's waiting.
fn source(
    core: &pw::core::CoreRc,
    mic: Arc<std::sync::Mutex<std::collections::VecDeque<f32>>>,
) -> Result<(pw::stream::StreamRc, pw::stream::StreamListener<()>), pw::Error> {
    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CLASS => "Audio/Source",
        *pw::keys::NODE_NAME => SOURCE,
        *pw::keys::NODE_DESCRIPTION => "The session's microphone",
        "node.autoconnect" => "false",
        "priority.session" => "1000",
        "adapter.auto-port-config" => "{ mode = dsp monitor = false control = false position = preserve }",
    };
    let stream = pw::stream::StreamRc::new(core.clone(), SOURCE, props)?;
    let listener = stream
        .add_local_listener_with_user_data(())
        .process(move |stream, ()| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let requested = buffer.requested() as usize;
            let Some(data) = buffer.datas_mut().first_mut() else { return };
            let Some(bytes) = data.data() else { return };
            let frames = if requested > 0 { requested.min(bytes.len() / 4) } else { bytes.len() / 4 };
            let mut queue = mic.lock().unwrap();
            for chunk in bytes[..frames * 4].as_chunks_mut::<4>().0 {
                *chunk = queue.pop_front().unwrap_or(0.0).to_le_bytes();
            }
            drop(queue);
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = 4;
            *chunk.size_mut() = (frames * 4) as u32;
        })
        .register()?;
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(1);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
    info.set_position(position);
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let bytes = spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(object))
        .map_err(|_| pw::Error::CreationFailed)?
        .0
        .into_inner();
    let mut params = [spa::pod::Pod::from_bytes(&bytes).ok_or(pw::Error::CreationFailed)?];
    stream.connect(spa::utils::Direction::Output, None, pw::stream::StreamFlags::MAP_BUFFERS, &mut params)?;
    Ok((stream, listener))
}

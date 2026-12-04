//! Accessibility for bridged apps (decision 18: bridges translate their
//! apps' AT-SPI trees into AP's). Runs on its own thread with its own
//! runtime: finds each window's app on the accessibility bus by process id,
//! walks the window's tree (capped), and after AT-SPI events refreshes the
//! nodes they name, sending AP tree updates (nodes whole, ids removed, focus)
//! back to the bridge's loop. Actions from viewers are carried out through
//! AT-SPI (grab focus, the default action, set text).
//!
//! Updates are property-level diffs against what the host already has
//! (`sent`), with splices for edited text. Editable text fields carry their
//! text as AccessKit text runs (`pw_a11y::text_runs`) with the caret and
//! selection, so screen readers move by character and word on the viewer.
//! Per-character geometry is a later tier.
//!
//! One D-Bus round trip per property; events coalesced for [`SETTLE`].

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    time::Duration,
};

use atspi::{
    CoordType, Event, EventProperties, Interface, Role, State,
    events::{FocusEvents, ObjectEvents},
    proxy::{
        accessible::{AccessibleProxy, ObjectRefExt},
        action::ActionProxy,
        component::ComponentProxy,
        editable_text::EditableTextProxy,
        text::TextProxy,
    },
};
use futures_util::StreamExt;
use pw_a11y::{diff, position_in_runs, text_runs_at, whole};
use pw_libap::{A11yAction, A11yNode, A11yNodeChange, A11yTextSelection, A11yUpdate, Window as ApWindow};
use smithay::reexports::calloop::channel::Sender;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use zbus::names::OwnedUniqueName;
use zbus::zvariant::OwnedObjectPath;

/// Nodes walked per window at most (the skeleton tier; more comes on demand later).
const MAX_NODES: usize = 5000;
/// Characters of a text field sent at most.
const MAX_TEXT: i32 = 4096;
/// How long events settle before the nodes they name are refreshed.
const SETTLE: Duration = Duration::from_millis(10);
/// How long to look for an app's tree after its window opens.
const FIND_FOR: Duration = Duration::from_secs(10);
/// How long an app may take to answer one question: a busy or stuck app must
/// never stall the reader (and every other window's tree with it).
const CALL_TIMEOUT: Duration = Duration::from_secs(3);

/// Runs one call to an app with [`CALL_TIMEOUT`].
async fn timed<T, E: std::fmt::Display>(what: &str, call: impl std::future::Future<Output = Result<T, E>>) -> Option<T> {
    match tokio::time::timeout(CALL_TIMEOUT, call).await {
        Ok(Ok(v)) => Some(v),
        Ok(Err(e)) => {
            debug!(error = %e, "{what}");
            None
        }
        Err(_) => {
            debug!("{what}: no answer in {CALL_TIMEOUT:?}");
            None
        }
    }
}

pub enum Request {
    /// A window opened: find its app's tree (by the Wayland client's pid).
    Track {
        window: ApWindow,
        pid: u32,
        title: String,
        /// Where the window geometry starts in the surface, and its size
        /// (logical pixels): the picture viewers see.
        origin: (i32, i32),
        size: (u32, u32),
    },
    Untrack {
        window: ApWindow,
    },
    Action {
        window: ApWindow,
        action: A11yAction,
    },
    /// The host dropped the window's tree: read it again and send it whole.
    Resync {
        window: ApWindow,
    },
    /// A viewer's screen reader wants these text runs' character geometry.
    Geometry {
        window: ApWindow,
        nodes: Vec<u64>,
    },
}

pub enum Output {
    /// Stamped by the bridge with the app's last applied input as it's sent.
    Update { window: ApWindow, update: A11yUpdate },
    /// The app announced something (AT-SPI's Object:Announcement).
    Announce { window: ApWindow, text: String, assertive: bool },
}

/// Starts the reader. Its updates arrive on `out`. Windows are named by the
/// bridge's own handles (each app's AP windows are numbered by its
/// connection).
pub fn spawn(out: Sender<Output>) -> mpsc::UnboundedSender<Request> {
    let (tx, rx) = mpsc::unbounded_channel();
    let spawned = std::thread::Builder::new().name("a11y".into()).spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(r) => r,
            Err(e) => return warn!(error = %e, "no accessibility runtime"),
        };
        if let Err(e) = runtime.block_on(run(rx, out)) {
            warn!(error = %e, "accessibility reader stopped");
        }
    });
    if let Err(e) = spawned {
        warn!(error = %e, "no accessibility thread");
    }
    tx
}

struct Tracked {
    bus: OwnedUniqueName,
    root: OwnedObjectPath,
    origin: (i32, i32),
    ids: HashMap<OwnedObjectPath, u64>,
    paths: HashMap<u64, OwnedObjectPath>,
    /// The model, and the nodes as the host has them (changes are diffs between the two).
    nodes: BTreeMap<u64, A11yNode>,
    sent: BTreeMap<u64, A11yNode>,
    /// Text runs' ids, by their field and index.
    run_ids: HashMap<(OwnedObjectPath, usize), u64>,
    /// Text runs: their field and first character, for measuring them.
    run_spans: HashMap<u64, (OwnedObjectPath, usize)>,
    /// Runs a viewer wants character geometry for (the geometry tier).
    geometry: BTreeSet<u64>,
    /// Where each field's text starts a new screen line inside a line (the
    /// toolkit wrapped it), learned by measuring: runs split there.
    wraps: HashMap<OwnedObjectPath, Vec<usize>>,
    focus: u64,
    sent_focus: u64,
    dirty: Vec<OwnedObjectPath>,
    focused: Option<OwnedObjectPath>,
}

/// A window whose app hasn't shown up on the accessibility bus yet: its
/// pid, title, origin and size (see [`Request::Track`]), and when to give up.
type Pending = (u32, String, (i32, i32), (u32, u32), tokio::time::Instant);

/// A node fetched during a walk: id, path, properties, children's paths, text.
type Walked = (u64, OwnedObjectPath, A11yNode, Vec<OwnedObjectPath>, Option<FieldText>);

/// What identifies a node apart from its id and position (see [`recycle`]).
type Shape = (String, String, String, String, u32, u32, Vec<u8>, Vec<u64>);

/// A text field's text, caret and selection (character offsets).
struct FieldText {
    text: String,
    caret: usize,
    selection: Option<(usize, usize)>,
}

struct Reader {
    conn: zbus::Connection,
    out: Sender<Output>,
    tracked: BTreeMap<ApWindow, Tracked>,
    /// Windows whose app hasn't shown up yet.
    pending: BTreeMap<ApWindow, Pending>,
    last_id: u64,
}

async fn run(mut requests: mpsc::UnboundedReceiver<Request>, out: Sender<Output>) -> Result<(), atspi::AtspiError> {
    // AT_SPI_BUS_ADDRESS names the accessibility bus, as for GTK and
    // libatspi; else the session bus is asked for it.
    let a11y = match std::env::var("AT_SPI_BUS_ADDRESS") {
        Ok(address) if !address.is_empty() => atspi::AccessibilityConnection::from_address(address.parse()?).await?,
        _ => atspi::AccessibilityConnection::new().await?,
    };
    a11y.register_event::<ObjectEvents>().await?;
    a11y.register_event::<FocusEvents>().await?;
    // Drain the event stream all the time, even while the reader awaits replies:
    // zbus stops reading the connection (replies included) when a stream's
    // queue fills, and the desktop's own apps keep the bus busy.
    let (event_tx, mut events) = mpsc::unbounded_channel::<Event>();
    let mut stream = Box::pin(a11y.event_stream());
    tokio::spawn(async move {
        while let Some(event) = stream.next().await {
            match event {
                Ok(event) => {
                    if event_tx.send(event).is_err() {
                        return;
                    }
                }
                Err(e) => debug!(error = %e, "accessibility event"),
            }
        }
        warn!("the accessibility event stream ended");
    });
    let mut reader = Reader { conn: a11y.connection().clone(), out, tracked: BTreeMap::new(), pending: BTreeMap::new(), last_id: 0 };
    info!("accessibility reader ready");
    let mut flush_at: Option<tokio::time::Instant> = None;
    let mut retry = tokio::time::interval(Duration::from_millis(250));
    loop {
        let wake = flush_at.unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(3600));
        tokio::select! {
            request = requests.recv() => match request {
                None => return Ok(()),
                Some(Request::Track { window, pid, title, origin, size }) => {
                    debug!(window, pid, %title, "looking for the window's accessibility tree");
                    reader.pending.insert(window, (pid, title, origin, size, tokio::time::Instant::now() + FIND_FOR));
                    reader.find_pending().await;
                }
                Some(Request::Untrack { window }) => {
                    reader.tracked.remove(&window);
                    reader.pending.remove(&window);
                }
                                Some(Request::Action { window, action }) => reader.act(window, action).await,
                Some(Request::Geometry { window, nodes }) => {
                    reader.geometry(window, nodes).await;
                    // Measuring may have found wrapped lines to split.
                    if reader.dirty() && flush_at.is_none() {
                        flush_at = Some(tokio::time::Instant::now() + SETTLE);
                    }
                }
                Some(Request::Resync { window }) => {
                    if let Some(t) = reader.tracked.get_mut(&window) {
                        t.nodes.clear();
                        t.sent.clear();
                    }
                    reader.send_whole(window).await;
                }
            },
            event = events.recv() => {
                let Some(event) = event else { return Ok(()) };
                if reader.note(&event) && flush_at.is_none() {
                    flush_at = Some(tokio::time::Instant::now() + SETTLE);
                }
            }
            _ = tokio::time::sleep_until(wake), if flush_at.is_some() => {
                flush_at = None;
                reader.flush().await;
                if reader.dirty() {
                    flush_at = Some(tokio::time::Instant::now() + SETTLE);
                }
            }
            _ = retry.tick(), if !reader.pending.is_empty() => {
                debug!(pending = reader.pending.len(), "looking again");
                reader.find_pending().await;
            }
        }
    }
}

impl Reader {
    /// Looks for the apps of windows not yet tracked.
    async fn find_pending(&mut self) {
        let now = tokio::time::Instant::now();
        let pending: Vec<_> =
            self.pending.iter().map(|(w, (pid, title, origin, size, until))| (*w, *pid, title.clone(), *origin, *size, *until)).collect();
        for (window, pid, title, origin, size, until) in pending {
            match self.find(pid, &title).await {
                Some((bus, root)) => {
                    self.pending.remove(&window);
                    let origin = self.calibrate(&bus, &root, origin, size).await;
                    let tracked = Tracked {
                        bus,
                        root,
                        origin,
                        ids: HashMap::new(),
                        paths: HashMap::new(),
                        nodes: BTreeMap::new(),
                        sent: BTreeMap::new(),
                        run_ids: HashMap::new(),
                        run_spans: HashMap::new(),
                        geometry: BTreeSet::new(),
                        wraps: HashMap::new(),
                        focus: 0,
                        sent_focus: 0,
                        dirty: Vec::new(),
                        focused: None,
                    };
                    self.tracked.insert(window, tracked);
                    self.send_whole(window).await;
                }
                None if now >= until => {
                    self.pending.remove(&window);
                    info!(window, pid, "no accessibility tree for this window's app");
                }
                None => {}
            }
        }
    }

    /// The app with this pid, and its frame for this window (by title, else the first).
    async fn find(&self, pid: u32, title: &str) -> Option<(OwnedUniqueName, OwnedObjectPath)> {
        let dbus = zbus::fdo::DBusProxy::new(&self.conn).await.inspect_err(|e| debug!(error = %e, "no D-Bus proxy")).ok()?;
        let registry = AccessibleProxy::builder(&self.conn)
            .destination("org.a11y.atspi.Registry")
            .ok()?
            .path("/org/a11y/atspi/accessible/root")
            .ok()?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .inspect_err(|e| debug!(error = %e, "no registry"))
            .ok()?;
        let apps = timed("apps on the bus", registry.get_children()).await?;
        for app in apps {
            let Some(name) = app.name().cloned() else { continue };
            let app_pid = timed("app pid", dbus.get_connection_unix_process_id(zbus::names::BusName::Unique(name.clone()))).await;
            if app_pid != Some(pid) {
                continue;
            }
            let proxy = timed("app proxy", app.as_accessible_proxy(&self.conn)).await?;
            let frames = timed("app's windows", proxy.get_children()).await?;
            let mut first = None;
            for frame in frames {
                let Some(p) = timed("window proxy", frame.as_accessible_proxy(&self.conn)).await else { continue };
                if first.is_none() {
                    first = Some(frame.path().to_owned());
                }
                if timed("window name", p.name()).await.is_some_and(|n| n == title) {
                    return Some((name.into(), frame.path().to_owned().into()));
                }
            }
            return first.map(|p| (name.into(), p.into()));
        }
        None
    }

    /// Where the picture's top-left corner is in the app's "window"
    /// coordinates. Toolkits differ: GTK 4's frame is the window geometry
    /// (the picture), GTK 3's includes the client-side shadow. A frame the
    /// picture's size is the picture; otherwise the geometry's offset in the
    /// surface is the answer.
    async fn calibrate(&self, bus: &OwnedUniqueName, root: &OwnedObjectPath, origin: (i32, i32), size: (u32, u32)) -> (i32, i32) {
        let Ok(builder) = ComponentProxy::builder(&self.conn).destination(bus.as_str().to_string()) else { return origin };
        let Ok(builder) = builder.path(root.as_str().to_string()) else { return origin };
        let Ok(frame) = builder.cache_properties(zbus::proxy::CacheProperties::No).build().await else { return origin };
        let Some((x, y, w, h)) = timed("frame extents", frame.get_extents(CoordType::Window)).await else { return origin };
        let near = |a: i32, b: u32| (i64::from(a) - i64::from(b)).abs() <= 2;
        let picture = near(w, size.0) && near(h, size.1);
        debug!(frame = ?(x, y, w, h), ?size, ?origin, picture, "calibrated accessibility coordinates");
        if picture { (x, y) } else { origin }
    }

    /// Notes an event; true if it names a tracked node.
    fn note(&mut self, event: &Event) -> bool {
        let (sender, path) = (event.sender(), event.path());
        let path = OwnedObjectPath::from(path.to_owned());
        tracing::trace!(event = ?std::mem::discriminant(event), path = %path, "event");
        if let Event::Object(ObjectEvents::Announcement(e)) = event
            && let Some(window) = self.tracked.iter().find(|(_, t)| t.bus.as_str() == sender.as_str()).map(|(&w, _)| w)
            && !e.text.is_empty()
        {
            let assertive = e.live == atspi::Politeness::Assertive;
            let text = e.text.chars().take(1024).collect();
            let _ = self.out.send(Output::Announce { window, text, assertive });
            return false;
        }
        let Some(tracked) = self.tracked.values_mut().find(|t| t.bus.as_str() == sender.as_str()) else { return false };
        let focused = match event {
            Event::Focus(_) => true,
            Event::Object(ObjectEvents::StateChanged(e)) => e.state == State::Focused && e.enabled,
            _ => false,
        };
        if focused {
            tracked.focused = Some(path.clone());
        }
        // Events about nodes not in the tree are dropped: a new node arrives
        // with a children-changed event on a parent the tree has, and
        // refreshing that parent walks it. (Re-reading the whole window
        // instead took ~300 ms against a busy app: GTK sends ~260 events a
        // keystroke while Nautilus filters its list.)
        if tracked.ids.contains_key(&path) {
            if !tracked.dirty.contains(&path) {
                tracked.dirty.push(path);
            }
            return true;
        }
        focused
    }

    /// Refreshes every node events named, and sends what changed.
    async fn flush(&mut self) {
        let windows: Vec<ApWindow> = self.tracked.keys().copied().collect();
        for window in windows {
            let Some(t) = self.tracked.get_mut(&window) else { continue };
            let dirty = std::mem::take(&mut t.dirty);
            let focused = t.focused.take();
            if dirty.is_empty() && focused.is_none() {
                continue;
            }
            let mut changed = Vec::new();
            let mut removed = Vec::new();
            let started = std::time::Instant::now();
            for path in dirty {
                self.refresh(window, &path, &mut changed, &mut removed).await;
            }
            // Wanted runs whose text changed are measured now, so their new
            // text and geometry go in one update.
            let stale = self.stale_geometry(window);
            let measured = self.measure_into(window, stale).await;
            let Some(t) = self.tracked.get_mut(&window) else { continue };
            changed.extend(measured.iter().filter_map(|id| t.nodes.get(id).cloned()));
            repair(t, &mut changed);
            if let Some(id) = focused.and_then(|p| t.ids.get(&p).copied()) {
                t.focus = id;
            }
            if !t.nodes.contains_key(&t.focus) {
                t.focus = 0;
            }
            let root = t.ids.get(&t.root).copied().unwrap_or(0);
            let renamed = recycle(t);
            let touched: BTreeSet<u64> =
                changed.iter().map(|n| n.id).chain(removed.iter().copied()).map(|id| renamed.get(&id).copied().unwrap_or(id)).collect();
            let touched: BTreeSet<u64> = touched.into_iter().chain(renamed.values().copied()).collect();
            let fresh = touched.iter().filter(|id| !t.sent.contains_key(id) && t.nodes.contains_key(id)).count();
            let (nodes, removed) = outgoing(t, touched);
            debug!(
                window,
                new = fresh,
                changed = nodes.len() - fresh,
                removed = removed.len(),
                recycled = renamed.len(),
                "accessibility changes"
            );
            if nodes.is_empty() && removed.is_empty() && t.sent_focus == t.focus {
                continue;
            }
            t.sent_focus = t.focus;
            let update = A11yUpdate { nodes, removed, root, focus: t.focus, reset: false };
            debug!(window, took = ?started.elapsed(), nodes = update.nodes.len(), removed = update.removed.len(), focus = update.focus, "accessibility update");
            self.send(window, update);
        }
    }

    /// Whether any window has nodes to read again.
    fn dirty(&self) -> bool {
        self.tracked.values().any(|t| !t.dirty.is_empty())
    }

    /// Runs whose geometry is wanted but went with a text change.
    fn stale_geometry(&self, window: ApWindow) -> Vec<u64> {
        let Some(t) = self.tracked.get(&window) else { return Vec::new() };
        t.geometry.iter().copied().filter(|id| t.nodes.get(id).is_some_and(|n| n.character_widths.is_empty())).collect()
    }

    /// A viewer wants these runs' geometry: measure them now, and again
    /// whenever their text changes, while they last.
    async fn geometry(&mut self, window: ApWindow, nodes: Vec<u64>) {
        let Some(t) = self.tracked.get_mut(&window) else { return };
        let nodes: Vec<u64> = nodes.into_iter().filter(|id| t.run_spans.contains_key(id)).collect();
        t.geometry.extend(&nodes);
        self.measure(window, nodes).await;
    }

    /// Measures runs and sends the change.
    async fn measure(&mut self, window: ApWindow, ids: Vec<u64>) {
        let started = std::time::Instant::now();
        let touched: BTreeSet<u64> = self.measure_into(window, ids).await.into_iter().collect();
        let Some(t) = self.tracked.get_mut(&window) else { return };
        let root = t.ids.get(&t.root).copied().unwrap_or(0);
        let (nodes, removed) = outgoing(t, touched);
        debug!(window, runs = nodes.len(), took = ?started.elapsed(), "character geometry");
        if !nodes.is_empty() {
            let focus = t.focus;
            self.send(window, A11yUpdate { nodes, removed, root, focus, reset: false });
        }
    }

    /// Reads each character's extents (AT-SPI has no bulk call, so the calls
    /// go out together and are awaited together) and sets the runs' line
    /// bounds and character geometry in the model; returns the runs measured.
    async fn measure_into(&mut self, window: ApWindow, ids: Vec<u64>) -> Vec<u64> {
        let Some(t) = self.tracked.get(&window) else { return Vec::new() };
        let (bus, origin) = (t.bus.clone(), t.origin);
        let jobs: Vec<(u64, OwnedObjectPath, usize, usize, bool)> = ids
            .iter()
            .filter_map(|id| {
                let (path, start) = t.run_spans.get(id)?.clone();
                let run = t.nodes.get(id)?;
                Some((*id, path, start, run.character_lengths.len(), run.value.ends_with('\n')))
            })
            .collect();
        let (mut measured, mut spans) = (Vec::new(), Vec::new());
        for (id, path, start, count, ends_with_break) in jobs {
            let Ok(builder) = TextProxy::builder(&self.conn).destination(bus.as_str().to_string()) else { continue };
            let Ok(builder) = builder.path(path.as_str().to_string()) else { continue };
            let Ok(text) = builder.cache_properties(zbus::proxy::CacheProperties::No).build().await else { continue };
            let calls = (start..start + count).map(|i| text.get_character_extents(i as i32, CoordType::Window));
            let extents: Vec<Option<(i32, i32, i32, i32)>> =
                futures_util::future::join_all(calls).await.into_iter().map(Result::ok).collect();
            spans.push((path.clone(), start, count, line_tops(&extents, ends_with_break)));
            // A run the toolkit wrapped isn't one screen line: no geometry
            // until it's split (below).
            if spans.last().is_some_and(|s| s.3.len() <= 1)
                && let Some(geometry) = run_geometry(&extents, ends_with_break, origin)
            {
                measured.push((id, geometry));
            }
        }
        let Some(t) = self.tracked.get_mut(&window) else { return Vec::new() };
        // Learn where screen lines start: inside runs (wrapped), and whether
        // a run that starts at a remembered wrap still starts a screen line
        // (the run before it ends on a line above).
        let mut refresh: Vec<OwnedObjectPath> = Vec::new();
        spans.sort_by(|a, b| (a.0.as_str(), a.1).cmp(&(b.0.as_str(), b.1)));
        for (i, (path, start, count, tops)) in spans.iter().enumerate() {
            let wraps = t.wraps.entry(path.clone()).or_default();
            let before = wraps.clone();
            wraps.retain(|&w| w <= *start || w >= start + count);
            wraps.extend(tops.iter().skip(1).map(|&(at, _)| start + at));
            if let (Some(prev), Some(&(_, top))) = (i.checked_sub(1).map(|p| &spans[p]), tops.first())
                && prev.0 == *path
                && prev.1 + prev.2 == *start
                && let Some(&(_, prev_top)) = prev.3.last()
                && prev_top >= top
            {
                wraps.retain(|&w| w != *start);
            }
            wraps.sort_unstable();
            wraps.dedup();
            if *wraps != before && !refresh.contains(path) {
                refresh.push(path.clone());
            }
        }
        // Fields whose runs no longer match their screen lines are read again,
        // split anew, at the next flush.
        for path in refresh {
            if !t.dirty.contains(&path) {
                t.dirty.push(path);
            }
        }
        let mut touched = Vec::new();
        for (id, (bounds, positions, widths)) in measured {
            if let Some(n) = t.nodes.get_mut(&id) {
                (n.bounds, n.character_positions, n.character_widths) = (bounds, positions, widths);
                touched.push(id);
            }
        }
        touched
    }

    /// Fetches one node again; walks new children, drops departed ones.
    async fn refresh(&mut self, window: ApWindow, path: &OwnedObjectPath, changed: &mut Vec<A11yNode>, removed: &mut Vec<u64>) {
        let Some(t) = self.tracked.get(&window) else { return };
        let Some(&id) = t.ids.get(path) else { return };
        let (bus, origin) = (t.bus.clone(), t.origin);
        let Some((mut node, children, text)) = self.fetch(&bus, path, origin).await else { return };
        node.id = id;
        let old: BTreeSet<u64> = self.tracked[&window].nodes.get(&id).map(|n| n.children.iter().copied().collect()).unwrap_or_default();
        let mut kids = Vec::new();
        for child in children {
            match self.tracked[&window].ids.get(&child).copied() {
                Some(cid) if self.tracked[&window].nodes.contains_key(&cid) => kids.push(cid),
                _ => {
                    if let Some(cid) = self.walk(window, child, changed).await {
                        kids.push(cid);
                    }
                }
            }
        }
        node.children = kids;
        if let Some(text) = text {
            for run in self.attach_runs(window, path, &mut node, text, removed) {
                changed.retain(|n| n.id != run.id);
                changed.push(run);
            }
        }
        let kept: BTreeSet<u64> = node.children.iter().copied().collect();
        for gone in old.difference(&kept) {
            self.forget(window, *gone, removed);
        }
        if let Some(t) = self.tracked.get_mut(&window) {
            t.nodes.insert(id, node.clone());
        }
        changed.retain(|n| n.id != id);
        changed.push(node);
    }

    /// Drops a node and its descendants from the model, listing them as removed.
    fn forget(&mut self, window: ApWindow, id: u64, removed: &mut Vec<u64>) {
        let Some(t) = self.tracked.get_mut(&window) else { return };
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            if let Some(n) = t.nodes.remove(&id) {
                stack.extend(n.children);
                removed.push(id);
            }
            t.run_spans.remove(&id);
            t.geometry.remove(&id);
            if let Some(path) = t.paths.remove(&id) {
                t.ids.remove(&path);
                t.run_ids.retain(|(field, _), _| *field != path);
            }
        }
    }

    /// Walks a subtree from `path` into the model (capped); returns its id.
    async fn walk(&mut self, window: ApWindow, path: OwnedObjectPath, changed: &mut Vec<A11yNode>) -> Option<u64> {
        let (bus, origin) = {
            let t = self.tracked.get(&window)?;
            (t.bus.clone(), t.origin)
        };
        let top = self.id_for(window, &path);
        let mut queue = std::collections::VecDeque::from([(path, top)]);
        let mut fetched: Vec<Walked> = Vec::new();
        let mut seen = BTreeSet::new();
        while let Some((path, id)) = queue.pop_front() {
            if !seen.insert(id) {
                continue;
            }
            if self.tracked.get(&window)?.nodes.len() + fetched.len() >= MAX_NODES {
                break;
            }
            let Some((mut node, children, text)) = self.fetch(&bus, &path, origin).await else { continue };
            node.id = id;
            let mut kids = Vec::new();
            for child in &children {
                let cid = self.id_for(window, child);
                kids.push((child.clone(), cid));
            }
            fetched.push((id, path, node, kids.iter().map(|(p, _)| p.clone()).collect(), text));
            queue.extend(kids);
        }
        // Keep only children that were fetched, so the tree hangs together.
        let have: BTreeSet<u64> = fetched.iter().map(|(id, ..)| *id).collect();
        let mut first = None;
        let mut runs_removed = Vec::new();
        for (id, path, mut node, kid_paths, text) in fetched {
            let t = self.tracked.get_mut(&window)?;
            node.children =
                kid_paths.iter().filter_map(|p| t.ids.get(p).copied()).filter(|c| have.contains(c) || t.nodes.contains_key(c)).collect();
            if let Some(text) = text {
                changed.extend(self.attach_runs(window, &path, &mut node, text, &mut runs_removed));
            }
            first.get_or_insert(id);
            self.tracked.get_mut(&window)?.nodes.insert(id, node.clone());
            changed.push(node);
        }
        first
    }

    /// Lays a field's text out as text runs under it (stable ids per field and
    /// index), with the caret and selection on the field. Returns the runs;
    /// runs the text no longer needs are forgotten into `removed`.
    fn attach_runs(
        &mut self,
        window: ApWindow,
        path: &OwnedObjectPath,
        node: &mut A11yNode,
        text: FieldText,
        removed: &mut Vec<u64>,
    ) -> Vec<A11yNode> {
        // Screen-line starts move with the edit: those after it shift, those
        // inside it go (measuring finds the rest).
        let t = self.tracked.get_mut(&window).expect("tracked");
        let old_text = t.nodes.get(&node.id).map(|n| n.value.clone()).unwrap_or_default();
        if let Some(wraps) = t.wraps.get_mut(path) {
            shift_wraps(wraps, &old_text, &text.text);
        }
        let runs = text_runs_at(&text.text, t.wraps.get(path).map_or(&[][..], |w| &w[..]));
        let mut ids = Vec::with_capacity(runs.len());
        for i in 0..runs.len() {
            let t = self.tracked.get_mut(&window).expect("tracked");
            let id = match t.run_ids.get(&(path.clone(), i)) {
                Some(&id) => id,
                None => {
                    self.last_id += 1;
                    t.run_ids.insert((path.clone(), i), self.last_id);
                    self.last_id
                }
            };
            ids.push(id);
        }
        let t = self.tracked.get_mut(&window).expect("tracked");
        // Runs past the end of shorter text go.
        let stale: Vec<u64> = t.run_ids.iter().filter(|((field, i), _)| field == path && *i >= runs.len()).map(|(_, &id)| id).collect();
        t.run_ids.retain(|(field, i), _| !(field == path && *i >= runs.len()));
        for id in stale {
            t.run_spans.remove(&id);
            t.geometry.remove(&id);
            if t.nodes.remove(&id).is_some() {
                removed.push(id);
            }
        }
        let mut start = 0;
        for (run, &id) in runs.iter().zip(&ids) {
            t.run_spans.insert(id, (path.clone(), start));
            start += run.character_lengths.len();
        }
        let at = |offset: usize| {
            let (run, character) = position_in_runs(&runs, offset);
            (ids[run], character as u32)
        };
        let (focus_node, focus_character) = at(text.caret);
        let (anchor_node, anchor_character) = match text.selection {
            Some((start, end)) if text.caret == start => at(end),
            Some((start, _)) => at(start),
            None => (focus_node, focus_character),
        };
        node.text_selection = Some(A11yTextSelection { anchor_node, anchor_character, focus_node, focus_character });
        node.children.extend(&ids);
        let nodes: Vec<A11yNode> = runs
            .into_iter()
            .zip(&ids)
            .map(|(run, &id)| A11yNode {
                id,
                role: "TextRun".into(),
                value: run.text,
                bounds: node.bounds,
                character_lengths: run.character_lengths,
                word_starts: run.word_starts,
                ..Default::default()
            })
            .collect();
        // A run whose text didn't change keeps its measured geometry and line
        // bounds; one whose text did is measured again if it's wanted (after
        // the flush, see `remeasure`).
        let nodes: Vec<A11yNode> = nodes
            .into_iter()
            .map(|mut n| {
                if let Some(old) = t.nodes.get(&n.id)
                    && !old.character_widths.is_empty()
                {
                    // The line stays where it was measured until it's measured again.
                    n.bounds = old.bounds;
                    if old.value == n.value && old.character_lengths == n.character_lengths {
                        n.character_positions.clone_from(&old.character_positions);
                        n.character_widths.clone_from(&old.character_widths);
                    }
                }
                n
            })
            .collect();
        for n in &nodes {
            t.nodes.insert(n.id, n.clone());
        }
        nodes
    }

    fn id_for(&mut self, window: ApWindow, path: &OwnedObjectPath) -> u64 {
        let t = self.tracked.get_mut(&window).expect("tracked");
        if let Some(&id) = t.ids.get(path) {
            return id;
        }
        self.last_id += 1;
        t.ids.insert(path.clone(), self.last_id);
        t.paths.insert(self.last_id, path.clone());
        self.last_id
    }

    /// One node's properties (its id unset) and its children's paths on the same bus.
    async fn fetch(
        &self,
        bus: &OwnedUniqueName,
        path: &OwnedObjectPath,
        origin: (i32, i32),
    ) -> Option<(A11yNode, Vec<OwnedObjectPath>, Option<FieldText>)> {
        let proxy = AccessibleProxy::builder(&self.conn)
            .destination(bus.as_ref())
            .ok()?
            .path(path.as_ref())
            .ok()?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .ok()?;
        let (role, name, description, states, children, interfaces) = tokio::join!(
            timed("role", proxy.get_role()),
            timed("name", proxy.name()),
            timed("description", proxy.description()),
            timed("states", proxy.get_state()),
            timed("children", proxy.get_children()),
            timed("interfaces", proxy.get_interfaces())
        );
        let (role, states, interfaces) = (role?, states?, interfaces?);
        let children = children?
            .into_iter()
            .filter(|c| c.name().is_some_and(|n| n.as_str() == bus.as_str()) && !c.is_null())
            .map(|c| OwnedObjectPath::from(c.path().to_owned()))
            .collect();
        let mut node = A11yNode {
            id: 0,
            role: role_name(role, &states).to_string(),
            label: name.unwrap_or_default(),
            description: description.unwrap_or_default(),
            ..Default::default()
        };
        let flags = [
            (State::Focusable, A11yNode::FOCUSABLE),
            (State::Checked, A11yNode::CHECKED),
            (State::Indeterminate, A11yNode::MIXED),
            (State::Expanded, A11yNode::EXPANDED),
            (State::Collapsed, A11yNode::COLLAPSED),
            (State::Selected, A11yNode::SELECTED),
            (State::Editable, A11yNode::EDITABLE),
            (State::MultiLine, A11yNode::MULTILINE),
            (State::ReadOnly, A11yNode::READ_ONLY),
            (State::Required, A11yNode::REQUIRED),
        ];
        for (state, bit) in flags {
            if states.contains(state) {
                node.states |= bit;
            }
        }
        if !states.contains(State::Enabled) && !states.contains(State::Sensitive) {
            node.states |= A11yNode::DISABLED;
        }
        if !states.contains(State::Showing) {
            node.states |= A11yNode::OFFSCREEN;
        }
        if role == Role::PasswordText {
            node.states |= A11yNode::PROTECTED;
        }
        if states.contains(State::Focusable) {
            node.actions |= A11yNode::CAN_FOCUS;
        }
        let builder = |p: &str| (bus.as_str().to_string(), p.to_string());
        let (dest, p) = builder(path.as_str());
        if interfaces.contains(Interface::Component)
            && let Ok(c) = ComponentProxy::builder(&self.conn)
                .destination(dest.clone())
                .ok()?
                .path(p.clone())
                .ok()?
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
            && let Some((x, y, w, h)) = timed("extents", c.get_extents(CoordType::Window)).await
        {
            node.bounds = [f64::from(x - origin.0), f64::from(y - origin.1), f64::from(w), f64::from(h)];
        }
        if interfaces.contains(Interface::Action)
            && let Ok(a) = ActionProxy::builder(&self.conn)
                .destination(dest.clone())
                .ok()?
                .path(p.clone())
                .ok()?
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
            && timed("actions", a.n_actions()).await.is_some_and(|n| n > 0)
        {
            node.actions |= A11yNode::CAN_CLICK;
        }
        if interfaces.contains(Interface::EditableText) {
            node.actions |= A11yNode::CAN_SET_VALUE;
        }
        // Text fields' contents, caret and selection (never a password's).
        let mut field = None;
        if interfaces.contains(Interface::Text)
            && states.contains(State::Editable)
            && role != Role::PasswordText
            && let Ok(t) = TextProxy::builder(&self.conn)
                .destination(dest)
                .ok()?
                .path(p)
                .ok()?
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
            && let Some(count) = timed("text length", t.character_count()).await
            && let Some(text) = timed("text", t.get_text(0, count.min(MAX_TEXT))).await
        {
            let caret = timed("caret", t.caret_offset()).await.unwrap_or(0).max(0) as usize;
            let selection = match timed("selections", t.get_n_selections()).await {
                Some(n) if n > 0 => timed("selection", t.get_selection(0)).await.map(|(a, b)| (a.max(0) as usize, b.max(0) as usize)),
                _ => None,
            };
            node.value.clone_from(&text);
            field = Some(FieldText { text, caret, selection });
        }
        Some((node, children, field))
    }

    async fn send_whole(&mut self, window: ApWindow) {
        let Some(root) = self.tracked.get(&window).map(|t| t.root.clone()) else { return };
        let mut walked = Vec::new();
        let started = std::time::Instant::now();
        let Some(root_id) = self.walk(window, root, &mut walked).await else { return };
        let t = self.tracked.get_mut(&window).expect("tracked");
        repair(t, &mut walked);
        info!(window, nodes = t.nodes.len(), took = ?started.elapsed(), "accessibility tree read");
        t.sent = t.nodes.clone();
        t.sent_focus = t.focus;
        let nodes = t.nodes.values().map(whole).collect();
        let update = A11yUpdate { nodes, removed: Vec::new(), root: root_id, focus: t.focus, reset: true };
        self.send(window, update);
    }

    fn send(&self, window: ApWindow, update: A11yUpdate) {
        let _ = self.out.send(Output::Update { window, update });
    }

    async fn act(&self, window: ApWindow, action: A11yAction) {
        let Some(t) = self.tracked.get(&window) else { return };
        let Some(path) = t.paths.get(&action.node()) else { return };
        let (dest, p) = (t.bus.as_str().to_string(), path.as_str().to_string());
        let result: Result<bool, zbus::Error> = async {
            match &action {
                A11yAction::Focus { .. } => {
                    ComponentProxy::builder(&self.conn)
                        .destination(dest)?
                        .path(p)?
                        .cache_properties(zbus::proxy::CacheProperties::No)
                        .build()
                        .await?
                        .grab_focus()
                        .await
                }
                A11yAction::Click { .. } => {
                    ActionProxy::builder(&self.conn)
                        .destination(dest)?
                        .path(p)?
                        .cache_properties(zbus::proxy::CacheProperties::No)
                        .build()
                        .await?
                        .do_action(0)
                        .await
                }
                A11yAction::SetValue { value, .. } => {
                    EditableTextProxy::builder(&self.conn)
                        .destination(dest)?
                        .path(p)?
                        .cache_properties(zbus::proxy::CacheProperties::No)
                        .build()
                        .await?
                        .set_text_contents(value)
                        .await
                }
            }
        }
        .await;
        debug!(window, ?action, ?result, "accessibility action");
    }
}

/// Makes the model hang together before it's sent: every child exists and
/// has one parent. Nodes move between parents as an app rebuilds a list, and
/// refreshing the old parent can drop a node a new parent (refreshed just
/// before) still names. Parents refreshed in this batch win; any node whose
/// children change goes out again.
fn repair(t: &mut Tracked, changed: &mut Vec<A11yNode>) {
    let fresh: BTreeSet<u64> = changed.iter().map(|n| n.id).collect();
    let mut parent_of: HashMap<u64, u64> = HashMap::new();
    for n in changed.iter().chain(t.nodes.values().filter(|n| !fresh.contains(&n.id))) {
        for &c in &n.children {
            parent_of.entry(c).or_insert(n.id);
        }
    }
    let mut fixed = Vec::new();
    for n in t.nodes.values_mut() {
        let keep: Vec<u64> = n.children.iter().copied().filter(|c| parent_of.get(c) == Some(&n.id)).collect();
        if keep.len() != n.children.len() {
            n.children = keep;
            fixed.push(n.clone());
        }
    }
    let dangling: Vec<u64> = parent_of.keys().copied().filter(|c| !t.nodes.contains_key(c)).collect();
    for n in t.nodes.values_mut() {
        if n.children.iter().any(|c| dangling.contains(c)) {
            n.children.retain(|c| !dangling.contains(c));
            fixed.push(n.clone());
        }
    }
    for n in fixed {
        changed.retain(|c| c.id != n.id);
        changed.push(n);
    }
    // Nodes refreshed in this batch carry the repaired children too.
    for c in changed.iter_mut() {
        if let Some(n) = t.nodes.get(&c.id) {
            c.children.clone_from(&n.children);
        }
    }
    changed.retain(|c| t.nodes.contains_key(&c.id));
}

/// What identifies a node apart from its id and position, for recycling.
fn shape(n: &A11yNode) -> Shape {
    (
        n.role.clone(),
        n.label.clone(),
        n.description.clone(),
        n.value.clone(),
        n.states,
        n.actions,
        n.word_starts.clone(),
        n.children.clone(),
    )
}

/// Gives re-created nodes their old ids. Toolkits rebuild a filtered list's
/// rows as new objects on every keystroke (Nautilus: ~16 rows a key), and new
/// nodes go whole; a new node shaped like one just removed (same properties
/// and, after its own children were matched, the same children) takes the
/// removed one's id, so only what really differs, usually the position, goes
/// out. Deepest nodes first, so parents compare matched children. Returns
/// new id -> old id.
fn recycle(t: &mut Tracked) -> HashMap<u64, u64> {
    let mut renamed = HashMap::new();
    let mut gone: HashMap<Shape, Vec<u64>> = HashMap::new();
    for (id, n) in &t.sent {
        if !t.nodes.contains_key(id) {
            gone.entry(shape(n)).or_default().push(*id);
        }
    }
    if gone.is_empty() {
        return renamed;
    }
    let parent_of: HashMap<u64, u64> = t.nodes.values().flat_map(|n| n.children.iter().map(move |c| (*c, n.id))).collect();
    let depth = |mut id: u64| {
        let mut d = 0;
        while let Some(&p) = parent_of.get(&id) {
            id = p;
            d += 1;
        }
        d
    };
    let mut fresh: Vec<(usize, u64)> = t.nodes.keys().filter(|id| !t.sent.contains_key(id)).map(|&id| (depth(id), id)).collect();
    if tracing::enabled!(tracing::Level::TRACE) {
        for (_, id) in fresh.iter().take(6) {
            tracing::trace!(node = ?t.nodes[id], "new");
        }
        for id in t.sent.keys().filter(|id| !t.nodes.contains_key(id)).take(6) {
            tracing::trace!(node = ?t.sent[id], "gone");
        }
    }
    fresh.sort_by(|a, b| b.cmp(a));
    for (_, new_id) in fresh {
        let Some(node) = t.nodes.get(&new_id) else { continue };
        let Some(old_id) = gone.get_mut(&shape(node)).and_then(Vec::pop) else { continue };
        let mut node = t.nodes.remove(&new_id).expect("present");
        node.id = old_id;
        t.nodes.insert(old_id, node);
        if let Some(path) = t.paths.remove(&new_id) {
            t.ids.insert(path.clone(), old_id);
            t.paths.insert(old_id, path);
        }
        for id in t.run_ids.values_mut().filter(|id| **id == new_id) {
            *id = old_id;
        }
        if let Some(&parent) = parent_of.get(&new_id) {
            let parent = renamed.get(&parent).copied().unwrap_or(parent);
            if let Some(p) = t.nodes.get_mut(&parent) {
                for c in p.children.iter_mut().filter(|c| **c == new_id) {
                    *c = old_id;
                }
            }
        }
        for n in t.nodes.values_mut() {
            if let Some(s) = n.text_selection.as_mut() {
                for id in [&mut s.anchor_node, &mut s.focus_node] {
                    if *id == new_id {
                        *id = old_id;
                    }
                }
            }
        }
        if t.focus == new_id {
            t.focus = old_id;
        }
        renamed.insert(new_id, old_id);
    }
    renamed
}

/// The changes that take the host from `sent` to the model for the nodes
/// touched, and the ids it should drop; `sent` then matches the model.
fn outgoing(t: &mut Tracked, touched: BTreeSet<u64>) -> (Vec<A11yNodeChange>, Vec<u64>) {
    let (mut changes, mut removed) = (Vec::new(), Vec::new());
    for id in touched {
        match (t.sent.get(&id), t.nodes.get(&id)) {
            (old, Some(new)) => {
                let change = match old {
                    Some(old) => diff(old, new),
                    None => Some(whole(new)),
                };
                changes.extend(change);
                t.sent.insert(id, new.clone());
            }
            (Some(_), None) => {
                removed.push(id);
                t.sent.remove(&id);
            }
            (None, None) => {}
        }
    }
    (changes, removed)
}

/// A run's line bounds (window-relative) and each character's start and
/// advance from the line's left edge in 1/8 px, from AT-SPI character extents
/// (window coordinates; `origin` is the window's). Characters with
/// no extents (a failed call) and a line break ending the run (toolkits put
/// it at the start of the next line) sit at the previous one's end with no
/// width. None if no character has extents.
fn run_geometry(
    extents: &[Option<(i32, i32, i32, i32)>],
    ends_with_break: bool,
    origin: (i32, i32),
) -> Option<([f64; 4], Vec<u16>, Vec<u16>)> {
    let extents = if ends_with_break && !extents.is_empty() { &extents[..extents.len() - 1] } else { extents };
    let real = || extents.iter().flatten().filter(|e| e.2 > 0 || e.3 > 0);
    let left = real().map(|e| e.0).min()?;
    let top = real().map(|e| e.1).min()?;
    let right = real().map(|e| e.0 + e.2).max()?;
    let bottom = real().map(|e| e.1 + e.3).max()?;
    let eighths = |v: i32| (i64::from(v) * 8).clamp(0, i64::from(u16::MAX)) as u16;
    let (mut positions, mut widths) = (Vec::with_capacity(extents.len()), Vec::with_capacity(extents.len()));
    let mut end = 0;
    for e in extents {
        match e {
            Some((x, _, w, h)) if *w > 0 || *h > 0 => {
                positions.push(eighths(x - left));
                widths.push(eighths(*w));
                end = x - left + w;
            }
            _ => {
                positions.push(eighths(end));
                widths.push(0);
            }
        }
    }
    if ends_with_break {
        positions.push(eighths(end));
        widths.push(0);
    }
    // Left out when each character starts where the one before ends.
    let mut at = 0u16;
    if positions.iter().zip(&widths).all(|(&p, &w)| {
        let ok = p == at;
        at = at.saturating_add(w);
        ok
    }) {
        positions.clear();
    }
    let bounds = [f64::from(left - origin.0), f64::from(top - origin.1), f64::from(right - left), f64::from(bottom - top)];
    Some((bounds, positions, widths))
}

/// Where a run's screen lines start: (character index, top) of the first
/// character of each, in order (one entry: it's on one line). A trailing
/// line break doesn't count (toolkits put it on the next line).
fn line_tops(extents: &[Option<(i32, i32, i32, i32)>], ends_with_break: bool) -> Vec<(usize, i32)> {
    let extents = if ends_with_break && !extents.is_empty() { &extents[..extents.len() - 1] } else { extents };
    let mut tops: Vec<(usize, i32)> = Vec::new();
    let mut last: Option<(i32, i32)> = None;
    for (i, e) in extents.iter().enumerate() {
        let Some((_, y, w, h)) = *e else { continue };
        if w <= 0 && h <= 0 {
            continue;
        }
        // A new line: below the middle of the last character's.
        if last.is_none_or(|(ly, lh)| y > ly + lh / 2) {
            tops.push((i, y));
        }
        last = Some((y, h));
    }
    tops
}

/// Moves screen-line starts (character offsets) through an edit from `old`
/// to `new`: those before it stay, those after shift, those inside go.
fn shift_wraps(wraps: &mut Vec<usize>, old: &str, new: &str) {
    if old == new {
        return;
    }
    let (o, n): (Vec<char>, Vec<char>) = (old.chars().collect(), new.chars().collect());
    let prefix = o.iter().zip(&n).take_while(|(a, b)| a == b).count();
    let suffix = o[prefix..].iter().rev().zip(n[prefix..].iter().rev()).take_while(|(a, b)| a == b).count();
    let (old_end, new_end) = (o.len() - suffix, n.len() - suffix);
    wraps.retain_mut(|w| {
        if *w <= prefix {
            true
        } else if *w >= old_end {
            *w = *w + new_end - old_end;
            true
        } else {
            false
        }
    });
}

/// AT-SPI roles as AccessKit role names (the AP vocabulary).
fn role_name(role: Role, states: &atspi::StateSet) -> &'static str {
    match role {
        Role::Frame | Role::Window | Role::Dialog if states.contains(State::Modal) => "Dialog",
        Role::Frame | Role::Window => "Window",
        Role::Dialog => "Dialog",
        Role::Alert | Role::Notification => "Alert",
        Role::Button | Role::PushButtonMenu => "Button",
        Role::ToggleButton => "Switch",
        Role::CheckBox => "CheckBox",
        Role::RadioButton => "RadioButton",
        Role::CheckMenuItem => "MenuItemCheckBox",
        Role::RadioMenuItem => "MenuItemRadio",
        Role::MenuItem | Role::TearoffMenuItem => "MenuItem",
        Role::Menu | Role::PopupMenu => "Menu",
        Role::MenuBar => "MenuBar",
        Role::ComboBox => "ComboBox",
        Role::Entry | Role::Text if states.contains(State::MultiLine) => "MultilineTextInput",
        Role::Entry | Role::Text | Role::Editbar | Role::Autocomplete => "TextInput",
        Role::PasswordText => "PasswordInput",
        Role::SpinButton => "SpinButton",
        Role::Slider => "Slider",
        Role::ProgressBar | Role::LevelBar => "ProgressIndicator",
        Role::ScrollBar => "ScrollBar",
        Role::ScrollPane | Role::Viewport => "ScrollView",
        Role::Label | Role::Static | Role::Caption | Role::AcceleratorLabel => "Label",
        Role::Heading => "Heading",
        Role::Paragraph => "Paragraph",
        Role::Link => "Link",
        Role::Image | Role::Icon | Role::Animation => "Image",
        Role::List => "List",
        Role::ListBox => "ListBox",
        Role::ListItem => "ListItem",
        Role::Table | Role::TreeTable => "Table",
        Role::TableRow => "Row",
        Role::TableCell => "Cell",
        Role::TableColumnHeader | Role::ColumnHeader => "ColumnHeader",
        Role::TableRowHeader | Role::RowHeader => "RowHeader",
        Role::Tree => "Tree",
        Role::TreeItem => "TreeItem",
        Role::PageTab => "Tab",
        Role::PageTabList => "TabList",
        Role::ToolBar => "Toolbar",
        Role::StatusBar => "Status",
        Role::ToolTip => "Tooltip",
        Role::Separator => "Splitter",
        Role::Terminal => "Terminal",
        Role::DocumentFrame | Role::DocumentText | Role::DocumentWeb | Role::DocumentEmail => "Document",
        Role::Section | Role::Panel | Role::Filler | Role::Grouping => "Group",
        Role::Form => "Form",
        Role::Article => "Article",
        Role::Log => "Log",
        Role::Timer => "Timer",
        Role::Math => "Math",
        Role::Application => "Application",
        Role::TitleBar => "TitleBar",
        _ => "GenericContainer",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: u64, children: &[u64]) -> A11yNode {
        A11yNode { id, role: "Group".into(), children: children.to_vec(), ..Default::default() }
    }

    fn tracked(nodes: &[A11yNode]) -> Tracked {
        Tracked {
            bus: OwnedUniqueName::try_from(":1.1").unwrap(),
            root: OwnedObjectPath::try_from("/root").unwrap(),
            origin: (0, 0),
            ids: HashMap::new(),
            paths: HashMap::new(),
            nodes: nodes.iter().map(|n| (n.id, n.clone())).collect(),
            sent: BTreeMap::new(),
            run_ids: HashMap::new(),
            run_spans: HashMap::new(),
            geometry: BTreeSet::new(),
            wraps: HashMap::new(),
            focus: 0,
            sent_focus: 0,
            dirty: Vec::new(),
            focused: None,
        }
    }

    #[test]
    fn re_created_rows_take_their_old_ids() {
        // A list (1) had rows 2 and 3 (each with a label child); a refilter
        // rebuilt row 3 as 13 (with child 14) and dropped row 2.
        let row = |id, label: &str, kids: &[u64]| A11yNode {
            id,
            role: "ListItem".into(),
            label: label.into(),
            children: kids.to_vec(),
            ..Default::default()
        };
        let text = |id, label: &str| A11yNode { id, role: "Label".into(), label: label.into(), ..Default::default() };
        let before = [node(1, &[2, 3]), row(2, "a.txt", &[4]), text(4, "a.txt"), row(3, "b.txt", &[5]), text(5, "b.txt")];
        let mut t = tracked(&[node(1, &[13]), row(13, "b.txt", &[14]), text(14, "b.txt")]);
        t.sent = before.iter().map(|n| (n.id, n.clone())).collect();
        let renamed = recycle(&mut t);
        assert_eq!(renamed.get(&14), Some(&5));
        assert_eq!(renamed.get(&13), Some(&3));
        assert_eq!(t.nodes[&1].children, [3]);
        let (changes, removed) = outgoing(&mut t, [1, 2, 3, 4, 5].into_iter().collect());
        assert_eq!(removed, [2, 4]);
        assert_eq!(changes.len(), 1, "only the list's children changed: {changes:?}");
    }

    #[test]
    fn a_node_that_moved_keeps_one_parent_and_nothing_dangles() {
        // 3 moved from 1 to 2 in this batch (2 was refreshed and names it; 1 is stale),
        // and 2 also names 9, which was dropped.
        let mut t = tracked(&[node(1, &[2, 3]), node(2, &[3, 9]), node(3, &[])]);
        let mut changed = vec![node(2, &[3, 9])];
        repair(&mut t, &mut changed);
        assert_eq!(t.nodes[&1].children, [2]);
        assert_eq!(t.nodes[&2].children, [3]);
        let mut sent: Vec<(u64, Vec<u64>)> = changed.iter().map(|n| (n.id, n.children.clone())).collect();
        sent.sort();
        assert_eq!(sent, [(1, vec![2]), (2, vec![3])]);
        // What goes out applies cleanly to a mirror of what came before.
        let mut mirror = pw_a11y::Tree::default();
        let all = vec![whole(&node(1, &[2])), whole(&node(2, &[3])), whole(&node(3, &[]))];
        mirror.apply(&A11yUpdate { nodes: all, removed: vec![], root: 1, focus: 0, reset: true }).unwrap();
        mirror.apply(&A11yUpdate { nodes: changed.iter().map(whole).collect(), removed: vec![], root: 1, focus: 0, reset: false }).unwrap();
    }

    #[test]
    fn wrapped_runs_report_their_screen_lines_and_wraps_follow_edits() {
        let e = |x, y| Some((x, y, 7, 14));
        assert_eq!(line_tops(&[e(0, 10), e(7, 10), e(0, 24), e(7, 24)], false), [(0, 10), (2, 24)]);
        assert_eq!(line_tops(&[e(0, 10), e(7, 10), e(0, 24)], true), [(0, 10)], "a trailing break isn't a line");
        let mut wraps = vec![4, 10];
        shift_wraps(&mut wraps, "abc defghi jkl", "abc dXXefghi jkl");
        assert_eq!(wraps, [4, 12]);
        shift_wraps(&mut wraps, "abc dXXefghi jkl", "abc jkl");
        assert_eq!(wraps, [4], "one inside the deleted part goes");
    }

    #[test]
    fn character_extents_become_line_bounds_and_eighths_from_its_left() {
        // "ab\n" at x 100 and 107 (7 px wide), the line break without extents.
        // "ab\n" at x 100 and 107 (7 px wide), the break where GTK puts it:
        // at the start of the next line.
        let extents = [Some((100, 50, 7, 14)), Some((107, 50, 7, 14)), Some((0, 64, 7, 14))];
        let (bounds, positions, widths) = run_geometry(&extents, true, (90, 40)).unwrap();
        assert_eq!(bounds, [10.0, 10.0, 14.0, 14.0]);
        assert!(positions.is_empty(), "each starts where the one before ends");
        assert_eq!(widths, [56, 56, 0]);
        // Kerned: positions go too.
        let kerned = [Some((100, 50, 7, 14)), Some((106, 50, 7, 14))];
        let (_, positions, _) = run_geometry(&kerned, false, (90, 40)).unwrap();
        assert_eq!(positions, [0, 48]);
        // A character without extents sits at the end of the one before.
        let (_, positions, widths) = run_geometry(&[Some((100, 50, 7, 14)), None], false, (0, 0)).unwrap();
        assert_eq!((positions, widths), (vec![], vec![56, 0]));
        assert!(run_geometry(&[None, Some((0, 0, 0, 0))], false, (0, 0)).is_none());
    }
}

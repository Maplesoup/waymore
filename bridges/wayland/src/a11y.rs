//! Accessibility for bridged apps (decision 18: bridges translate their
//! apps' AT-SPI trees into AP's). Runs on its own thread with its own
//! runtime: finds each window's app on the accessibility bus by process id,
//! walks the window's tree (capped), and after AT-SPI events refreshes the
//! nodes they name, sending AP tree updates (nodes whole, ids removed, focus)
//! back to the bridge's loop. Actions from viewers are carried out through
//! AT-SPI (grab focus, the default action, set text).
//!
//! Spike-grade: one D-Bus round trip per property, events coalesced for
//! [`SETTLE`], text only for editable fields (no per-character geometry yet).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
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
use pw_libap::{A11yAction, A11yNode, A11yUpdate, Window as ApWindow};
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
        origin: (i32, i32),
    },
    Untrack {
        window: ApWindow,
    },
    Action {
        window: ApWindow,
        action: A11yAction,
    },
}

pub struct Output {
    pub window: ApWindow,
    pub update: A11yUpdate,
    pub input_serial: u64,
}

/// Starts the reader. Its updates arrive on `out`; `input_serial` is the
/// bridge's last applied input, stamped on each update.
pub fn spawn(out: Sender<Output>, input_serial: Arc<AtomicU64>) -> mpsc::UnboundedSender<Request> {
    let (tx, rx) = mpsc::unbounded_channel();
    let spawned = std::thread::Builder::new().name("a11y".into()).spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(r) => r,
            Err(e) => return warn!(error = %e, "no accessibility runtime"),
        };
        if let Err(e) = runtime.block_on(run(rx, out, input_serial)) {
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
    nodes: BTreeMap<u64, A11yNode>,
    focus: u64,
    dirty: Vec<OwnedObjectPath>,
    focused: Option<OwnedObjectPath>,
}

struct Reader {
    conn: zbus::Connection,
    out: Sender<Output>,
    input_serial: Arc<AtomicU64>,
    tracked: BTreeMap<ApWindow, Tracked>,
    /// Windows whose app hasn't shown up yet: (pid, title, origin, give up at).
    pending: BTreeMap<ApWindow, (u32, String, (i32, i32), tokio::time::Instant)>,
    last_id: u64,
}

async fn run(
    mut requests: mpsc::UnboundedReceiver<Request>,
    out: Sender<Output>,
    input_serial: Arc<AtomicU64>,
) -> Result<(), atspi::AtspiError> {
    let a11y = atspi::AccessibilityConnection::new().await?;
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
    let mut reader =
        Reader { conn: a11y.connection().clone(), out, input_serial, tracked: BTreeMap::new(), pending: BTreeMap::new(), last_id: 0 };
    info!("accessibility reader ready");
    let mut flush_at: Option<tokio::time::Instant> = None;
    let mut retry = tokio::time::interval(Duration::from_millis(250));
    loop {
        let wake = flush_at.unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(3600));
        tokio::select! {
            request = requests.recv() => match request {
                None => return Ok(()),
                Some(Request::Track { window, pid, title, origin }) => {
                    debug!(window, pid, %title, "looking for the window's accessibility tree");
                    reader.pending.insert(window, (pid, title, origin, tokio::time::Instant::now() + FIND_FOR));
                    reader.find_pending().await;
                }
                Some(Request::Untrack { window }) => {
                    reader.tracked.remove(&window);
                    reader.pending.remove(&window);
                }
                Some(Request::Action { window, action }) => reader.act(window, action).await,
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
            self.pending.iter().map(|(w, (pid, title, origin, until))| (*w, *pid, title.clone(), *origin, *until)).collect();
        for (window, pid, title, origin, until) in pending {
            match self.find(pid, &title).await {
                Some((bus, root)) => {
                    self.pending.remove(&window);
                    let tracked = Tracked {
                        bus,
                        root,
                        origin,
                        ids: HashMap::new(),
                        paths: HashMap::new(),
                        nodes: BTreeMap::new(),
                        focus: 0,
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

    /// Notes an event; true if it names a tracked node.
    fn note(&mut self, event: &Event) -> bool {
        let (sender, path) = (event.sender(), event.path());
        let Some(tracked) = self.tracked.values_mut().find(|t| t.bus.as_str() == sender.as_str()) else { return false };
        let path = OwnedObjectPath::from(path.to_owned());
        tracing::trace!(event = ?std::mem::discriminant(event), path = %path, "event");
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
            let Some(t) = self.tracked.get_mut(&window) else { continue };
            repair(t, &mut changed);
            if let Some(id) = focused.and_then(|p| t.ids.get(&p).copied()) {
                t.focus = id;
            }
            if !t.nodes.contains_key(&t.focus) {
                t.focus = 0;
            }
            let root = t.ids.get(&t.root).copied().unwrap_or(0);
            let update = A11yUpdate { nodes: changed, removed, root, focus: t.focus, reset: false };
            debug!(window, took = ?started.elapsed(), nodes = update.nodes.len(), removed = update.removed.len(), focus = update.focus, "accessibility update");
            self.send(window, update);
        }
    }

    /// Fetches one node again; walks new children, drops departed ones.
    async fn refresh(&mut self, window: ApWindow, path: &OwnedObjectPath, changed: &mut Vec<A11yNode>, removed: &mut Vec<u64>) {
        let Some(t) = self.tracked.get(&window) else { return };
        let Some(&id) = t.ids.get(path) else { return };
        let (bus, origin) = (t.bus.clone(), t.origin);
        let Some((mut node, children)) = self.fetch(&bus, path, origin).await else { return };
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
            if let Some(path) = t.paths.remove(&id) {
                t.ids.remove(&path);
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
        let mut fetched: Vec<(u64, A11yNode, Vec<OwnedObjectPath>)> = Vec::new();
        let mut seen = BTreeSet::new();
        while let Some((path, id)) = queue.pop_front() {
            if !seen.insert(id) {
                continue;
            }
            if self.tracked.get(&window)?.nodes.len() + fetched.len() >= MAX_NODES {
                break;
            }
            let Some((mut node, children)) = self.fetch(&bus, &path, origin).await else { continue };
            node.id = id;
            let mut kids = Vec::new();
            for child in &children {
                let cid = self.id_for(window, child);
                kids.push((child.clone(), cid));
            }
            fetched.push((id, node, kids.iter().map(|(p, _)| p.clone()).collect()));
            queue.extend(kids);
        }
        // Keep only children that were fetched, so the tree hangs together.
        let have: BTreeSet<u64> = fetched.iter().map(|(id, _, _)| *id).collect();
        let t = self.tracked.get_mut(&window)?;
        let mut first = None;
        for (id, mut node, kid_paths) in fetched {
            node.children =
                kid_paths.iter().filter_map(|p| t.ids.get(p).copied()).filter(|c| have.contains(c) || t.nodes.contains_key(c)).collect();
            first.get_or_insert(id);
            t.nodes.insert(id, node.clone());
            changed.push(node);
        }
        first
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
    async fn fetch(&self, bus: &OwnedUniqueName, path: &OwnedObjectPath, origin: (i32, i32)) -> Option<(A11yNode, Vec<OwnedObjectPath>)> {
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
            && let Ok(c) = ComponentProxy::builder(&self.conn).destination(dest.clone()).ok()?.path(p.clone()).ok()?.build().await
            && let Some((x, y, w, h)) = timed("extents", c.get_extents(CoordType::Window)).await
        {
            node.bounds = [f64::from(x - origin.0), f64::from(y - origin.1), f64::from(w), f64::from(h)];
        }
        if interfaces.contains(Interface::Action)
            && let Ok(a) = ActionProxy::builder(&self.conn).destination(dest.clone()).ok()?.path(p.clone()).ok()?.build().await
            && timed("actions", a.n_actions()).await.is_some_and(|n| n > 0)
        {
            node.actions |= A11yNode::CAN_CLICK;
        }
        if interfaces.contains(Interface::EditableText) {
            node.actions |= A11yNode::CAN_SET_VALUE;
        }
        // Text fields' contents (never a password's).
        if interfaces.contains(Interface::Text)
            && states.contains(State::Editable)
            && role != Role::PasswordText
            && let Ok(t) = TextProxy::builder(&self.conn).destination(dest).ok()?.path(p).ok()?.build().await
            && let Some(count) = timed("text length", t.character_count()).await
            && let Some(text) = timed("text", t.get_text(0, count.min(MAX_TEXT))).await
        {
            node.value = text;
        }
        Some((node, children))
    }

    async fn send_whole(&mut self, window: ApWindow) {
        let Some(root) = self.tracked.get(&window).map(|t| t.root.clone()) else { return };
        let mut nodes = Vec::new();
        let started = std::time::Instant::now();
        let Some(root_id) = self.walk(window, root, &mut nodes).await else { return };
        let t = self.tracked.get_mut(&window).expect("tracked");
        info!(window, nodes = nodes.len(), took = ?started.elapsed(), "accessibility tree read");
        let update = A11yUpdate { nodes, removed: Vec::new(), root: root_id, focus: t.focus, reset: true };
        self.send(window, update);
    }

    fn send(&self, window: ApWindow, update: A11yUpdate) {
        let input_serial = self.input_serial.load(Ordering::Relaxed);
        let _ = self.out.send(Output { window, update, input_serial });
    }

    async fn act(&self, window: ApWindow, action: A11yAction) {
        let Some(t) = self.tracked.get(&window) else { return };
        let Some(path) = t.paths.get(&action.node()) else { return };
        let (dest, p) = (t.bus.as_str().to_string(), path.as_str().to_string());
        let result: Result<bool, zbus::Error> = async {
            match &action {
                A11yAction::Focus { .. } => {
                    ComponentProxy::builder(&self.conn).destination(dest)?.path(p)?.build().await?.grab_focus().await
                }
                A11yAction::Click { .. } => ActionProxy::builder(&self.conn).destination(dest)?.path(p)?.build().await?.do_action(0).await,
                A11yAction::SetValue { value, .. } => {
                    EditableTextProxy::builder(&self.conn).destination(dest)?.path(p)?.build().await?.set_text_contents(value).await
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
            focus: 0,
            dirty: Vec::new(),
            focused: None,
        }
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
        mirror
            .apply(&A11yUpdate { nodes: vec![node(1, &[2]), node(2, &[3]), node(3, &[])], removed: vec![], root: 1, focus: 0, reset: true })
            .unwrap();
        mirror.apply(&A11yUpdate { nodes: changed, removed: vec![], root: 1, focus: 0, reset: false }).unwrap();
    }
}

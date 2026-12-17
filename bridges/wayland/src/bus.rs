//! A session bus of the bridge's own, for its apps (decided 2026-12-04):
//! what apps find at `DBUS_SESSION_BUS_ADDRESS` is a dbus-daemon the bridge
//! runs beside its Wayland socket (`<runtime>/<socket>-bus`). On it:
//!
//! - **The bridge's own services**, carried to the session over AP so they
//!   follow the device the user drives: `org.freedesktop.Notifications`,
//!   each notification going to the host as its app's (the calling
//!   process's nearest ancestor with a Wayland client here), clicks and
//!   dismissals coming back as `ActionInvoked` and `NotificationClosed`.
//! - **The desktop's services, forwarded**: names apps need from the
//!   desktop the bridge runs on (its keyring, the accessibility bus's
//!   address, the settings and file portals, dconf...), each method call
//!   passed to the bridge's own session bus and its answer back, and their
//!   signals passed on. The list is [`FORWARDED`] plus `--forward NAME`.
//!   Portal requests answer at a path named for the caller, which differs
//!   between the buses: replies and `Response` signals are moved to the path
//!   the app expects.
//! - **The global-shortcuts portal**, answered by the bridge itself while it
//!   holds the portal's name (the desktop has a portal): a session's
//!   shortcuts, bound with their preferred triggers, become its app's
//!   session shortcuts, and pressing one anywhere in the session comes back
//!   as `Activated` (then `Deactivated`: the session reports presses).
//! - **The screen-cast portal**, answered by the bridge too (while it
//!   holds the portal's name and has a PipeWire of its own): `Start` opens
//!   an AP capture for the caller's app, the user picks the window in the
//!   host's prompt, and the window's pictures are a video source in the
//!   bridge's PipeWire (`cast.rs`), named in `Start`'s response;
//!   `OpenPipeWireRemote` hands the app a connection to that PipeWire.
//! - **The settings portal** (`org.freedesktop.portal.Settings`), from the
//!   session's theme (`settings.rs`) where it says something, from the
//!   desktop's portal elsewhere: `Read` and `ReadOne` of a key the theme
//!   sets, and every `ReadAll` (the desktop's answer with the theme's laid
//!   over it), are answered here; the rest is forwarded. `SettingChanged`
//!   comes for what the theme changes (back to the desktop's value for what
//!   it no longer says), and the desktop's comes on for what it doesn't say.
//! - **The notification portal**, for sandboxed apps (and GLib's
//!   `GNotification` when it uses portals): `AddNotification` goes to the
//!   session as `org.freedesktop.Notifications`' notifications do, numbered
//!   with them, and a click comes back as the portal's `ActionInvoked` with
//!   the notification's default action.
//!
//! The bus activates nothing (no service directories): an activated
//! service would be the desktop's, started again here, and an accessibility
//! bus launcher started so once replaced the desktop's own.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use futures_util::StreamExt;
use smithay::reexports::calloop::channel::Sender;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use zbus::{
    Connection, MatchRule, Message, MessageStream,
    message::Type,
    zvariant::{ObjectPath, OwnedValue, Structure, Value},
};

/// Names forwarded to the desktop's bus unless told otherwise.
pub(crate) const FORWARDED: [&str; 8] = [
    "org.freedesktop.secrets",
    "org.a11y.Bus",
    "org.freedesktop.portal.Desktop",
    "org.freedesktop.portal.Documents",
    "ca.desrt.dconf",
    "org.freedesktop.ScreenSaver",
    "org.freedesktop.FileManager1",
    "org.freedesktop.PowerManagement",
];

/// How long the bus may take to start, and a forwarded call to be answered.
const READY_WITHIN: Duration = Duration::from_secs(5);
const ANSWER_WITHIN: Duration = Duration::from_secs(120);
/// Portal requests whose answer is awaited at once; past it the oldest goes.
const PORTAL_REQUESTS: usize = 256;
const REQUESTS: &str = "/org/freedesktop/portal/desktop/request/";

/// Interfaces the bridge serves itself: the desktop's signals on them aren't passed on.
const SERVED: [&str; 4] = [
    "org.freedesktop.Notifications",
    "org.freedesktop.portal.GlobalShortcuts",
    "org.freedesktop.portal.ScreenCast",
    "org.freedesktop.portal.Notification",
];
/// Signals remembered as passed on (to pass each on once).
const PASSED: usize = 64;

/// The desktop's signals passed on lately: each its sender and serial.
#[derive(Default)]
struct Passed {
    /// Bound: PASSED (the oldest goes).
    recent: std::collections::VecDeque<(String, u32)>,
}

impl Passed {
    /// Whether this signal is new (it's remembered from now on).
    fn first(&mut self, sender: String, serial: u32) -> bool {
        if self.recent.iter().any(|(s, n)| *n == serial && *s == sender) {
            return false;
        }
        if self.recent.len() >= PASSED {
            self.recent.pop_front();
        }
        self.recent.push_back((sender, serial));
        true
    }
}

/// What the bus asks of the bridge.
pub(crate) enum FromBus {
    /// A notification from the process `pid` (numbered by the bus).
    Notify {
        pid: u32,
        id: u32,
        summary: String,
        body: String,
        urgency: u32,
    },
    Close {
        pid: u32,
        id: u32,
    },
    /// Global shortcuts the process `pid` bound in a portal session: each
    /// its id, description and trigger (as the shortcuts spec writes one).
    BindShortcuts {
        pid: u32,
        session: String,
        shortcuts: Vec<(String, String, String)>,
    },
    /// A portal session ended (closed, or its caller left the bus).
    CloseSession {
        session: String,
    },
    /// The process `pid` started screen-cast session `session`: a window
    /// to share, picked by the user.
    StartCast {
        pid: u32,
        session: String,
    },
}

/// What the bridge tells the bus.
pub(crate) enum ToBus {
    /// The user clicked (activated) or dismissed a notification, or its app closed it.
    Closed { id: u32, activated: bool, reason: u32 },
    /// A session's shortcut was pressed.
    Activated { session: String, id: String },
    /// A screen-cast session's window is shared: its source's node and the
    /// window's size (in pixels).
    CastStarted { session: String, node: u32, width: u32, height: u32 },
    /// It isn't: the user didn't share, or the app may not (`cancelled`
    /// when the user chose not to).
    CastRefused { session: String, cancelled: bool },
    /// The sharing ended (the window went, the grant was revoked): the
    /// session closes.
    CastEnded { session: String },
    /// The session's theme, after connecting and on every change.
    Theme(Box<pw_proto::common::Theme>),
}

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SHORTCUTS: &str = SERVED[1];
const SCREENCAST: &str = SERVED[2];
const NOTIFICATION: &str = SERVED[3];
const SETTINGS: &str = "org.freedesktop.portal.Settings";

/// What the session's theme says, as settings (`settings.rs`). Bound: the
/// record's settings (the protocol's 128) and eight of its own.
type Overlay = std::sync::Arc<std::sync::Mutex<Vec<crate::settings::Entry>>>;

/// A setting's value as D-Bus carries it.
fn setting_value(v: &crate::settings::Value) -> Value<'static> {
    use crate::settings::Value as V;
    match v {
        V::Text(t) => Value::from(t.clone()),
        V::Flag(b) => Value::from(*b),
        V::Int32(i) => Value::from(*i),
        V::Int64(i) => Value::from(*i),
        V::Number(n) => Value::from(*n),
        V::Unsigned(u) => Value::from(*u),
        V::Colour(r, g, b) => Value::from((*r, *g, *b)),
    }
}

/// The settings portal's SettingChanged, to everyone on the bus.
fn setting_changed(namespace: &str, key: &str, value: &Value<'_>) -> zbus::Result<Message> {
    Message::signal(PORTAL_PATH, SETTINGS, "SettingChanged")?.build(&(namespace, key, value))
}
/// Portal notifications remembered for their clicks; past it the oldest is
/// forgotten (a click on it does nothing).
const MAX_NOTICES: usize = 256;
/// What the screen-cast portal offers: windows and screens (in a session
/// either is the window the user picks), the cursor left out (pictures are
/// the window's own).
const SOURCE_TYPES: u32 = 1 | 2;
const SOURCE_WINDOW: u32 = 2;
const CURSOR_HIDDEN: u32 = 1;
/// A request's response codes: the user cancelled, or it failed otherwise.
const CANCELLED: u32 = 1;
const FAILED: u32 = 2;
const SESSIONS: &str = "/org/freedesktop/portal/desktop/session/";
/// Portal sessions at once; past it, a new one is refused.
const MAX_SESSIONS: usize = 256;

/// The portals' sessions (each its caller's unique name) and notifications.
#[derive(Default)]
struct Sessions {
    /// Bound: MAX_SESSIONS (another is refused).
    by_path: HashMap<String, Session>,
    next: u64,
    /// Bound: MAX_NOTICES (past it the oldest goes). The notification
    /// portal's notifications, by their number at the host.
    notices: HashMap<u32, Notice>,
    /// Notifications' numbers, the portal's and `org.freedesktop.Notifications`' alike.
    numbers: std::sync::Arc<std::sync::atomic::AtomicU32>,
}

/// A notification portal's notification: its caller, the caller's id for
/// it, and its default action (with its parameter) for a click.
struct Notice {
    caller: String,
    id: String,
    action: String,
    target: Option<OwnedValue>,
}

struct Session {
    caller: String,
    /// Bound: the shortcuts the caller bound (the session's limit is the host's, 32 an app).
    /// Each its id, description and trigger described.
    shortcuts: Vec<(String, String, String)>,
    /// A screen-cast session's state (None: a global-shortcuts session).
    cast: Option<Cast>,
}

/// A screen-cast session: the request its `Start` answers at, while the
/// user picks; then shared.
#[derive(Default)]
struct Cast {
    starting: Option<String>,
    started: bool,
}

type Shared = std::sync::Arc<std::sync::Mutex<Sessions>>;

/// Why a notification closed (the spec's reasons).
pub(crate) const DISMISSED: u32 = 2;
pub(crate) const CLOSED_BY_CALL: u32 = 3;

pub(crate) struct Bus {
    child: Child,
    conf: PathBuf,
    path: PathBuf,
    /// The bus's address, for the apps the bridge (or hostrun) launches.
    pub(crate) address: String,
    to_bus: mpsc::UnboundedSender<ToBus>,
}

impl Bus {
    /// Starts the bus beside the Wayland socket `socket_name` and the thread
    /// serving and forwarding on it; what apps ask goes to `out`.
    /// With `pipewire`, the bridge's PipeWire socket, it answers the screen-cast portal.
    pub(crate) fn start(
        runtime: &Path,
        socket_name: &str,
        forward: Vec<String>,
        pipewire: Option<PathBuf>,
        out: Sender<FromBus>,
    ) -> std::io::Result<Bus> {
        let path = runtime.join(format!("{socket_name}-bus"));
        let conf = runtime.join(format!("{socket_name}-bus.conf"));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&conf, config(&path))?;
        // Ends with the bridge even if the bridge is killed.
        let mut cmd = if Path::new("/usr/bin/setpriv").exists() {
            let mut c = Command::new("setpriv");
            c.args(["--pdeathsig", "TERM", "dbus-daemon"]);
            c
        } else {
            Command::new("dbus-daemon")
        };
        cmd.arg(format!("--config-file={}", conf.display())).arg("--nofork").arg("--nosyslog");
        let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::inherit()).spawn()?;
        let started = Instant::now();
        while std::os::unix::net::UnixStream::connect(&path).is_err() {
            if let Some(status) = child.try_wait()? {
                return Err(std::io::Error::other(format!("the bridge's bus exited at once ({status})")));
            }
            if started.elapsed() > READY_WITHIN {
                let _ = child.kill();
                return Err(std::io::Error::other("the bridge's bus didn't start"));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let address = format!("unix:path={}", path.display());
        info!(pid = child.id(), %address, "bus: the bridge's own session bus started");
        let (to_bus, from_bridge) = mpsc::unbounded_channel();
        let thread_address = address.clone();
        std::thread::Builder::new().name("bus".into()).spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(r) => r,
                Err(e) => return warn!(error = %e, "bus: no runtime"),
            };
            if let Err(e) = runtime.block_on(run(&thread_address, forward, pipewire, out, from_bridge)) {
                warn!(error = %e, "bus: stopped serving the bridge's bus");
            }
        })?;
        Ok(Bus { child, conf, path, address, to_bus })
    }

    pub(crate) fn tell(&self, msg: ToBus) {
        let _ = self.to_bus.send(msg);
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.conf);
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A session bus that activates nothing and lets its user do anything.
fn config(path: &Path) -> String {
    format!(
        r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
        path.display()
    )
}

async fn run(
    address: &str,
    forward: Vec<String>,
    pipewire: Option<PathBuf>,
    out: Sender<FromBus>,
    mut from_bridge: mpsc::UnboundedReceiver<ToBus>,
) -> zbus::Result<()> {
    let out_for_portal = out.clone();
    let sessions = Shared::default();
    let overlay = Overlay::default();
    let mut desktop_bus = None;
    let next = sessions.lock().unwrap().numbers.clone();
    let notifications = Notifications { out, next };
    let served = zbus::connection::Builder::address(address)?
        .name("org.freedesktop.Notifications")?
        .serve_at("/org/freedesktop/Notifications", notifications)?
        .build()
        .await?;
    // The desktop's bus: what the bridge itself was started with.
    let forwarding = zbus::connection::Builder::address(address)?.build().await?;
    match zbus::Connection::session().await {
        Ok(desktop) => {
            desktop_bus = Some(desktop.clone());
            let portals = Portals { sessions: sessions.clone(), overlay: overlay.clone(), pipewire, out: out_for_portal };
            tokio::spawn(forward_all(forwarding.clone(), desktop, forward, portals));
        }
        Err(e) => warn!(error = %e, "bus: no desktop session bus to forward to"),
    }
    while let Some(msg) = from_bridge.recv().await {
        match msg {
            ToBus::Closed { id, activated, reason } => {
                // The portal's: a click is its default action.
                let notice = sessions.lock().unwrap().notices.remove(&id);
                if let Some(n) = notice {
                    if activated {
                        tokio::spawn(clicked(forwarding.clone(), n));
                    }
                    continue;
                }
                let iface = served.object_server().interface::<_, Notifications>("/org/freedesktop/Notifications").await?;
                if activated {
                    Notifications::action_invoked(iface.signal_emitter(), id, "default").await?;
                }
                Notifications::notification_closed(iface.signal_emitter(), id, reason).await?;
            }
            ToBus::Activated { session, id } => {
                let caller = sessions.lock().unwrap().by_path.get(&session).map(|s| s.caller.clone());
                let Some(caller) = caller else { continue };
                let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
                let path = ObjectPath::try_from(session.as_str())?;
                for member in ["Activated", "Deactivated"] {
                    let body = (path.clone(), id.as_str(), at, HashMap::<String, Value>::new());
                    let signal = Message::signal(PORTAL_PATH, SHORTCUTS, member)?.destination(caller.as_str())?.build(&body)?;
                    forwarding.send(&signal).await?;
                }
            }
            ToBus::CastStarted { session, node, width, height } => {
                let Some((caller, request)) = starting(&sessions, &session, true) else { continue };
                let mut props = HashMap::new();
                props.insert("source_type".to_string(), OwnedValue::from(SOURCE_WINDOW));
                let size = (i32::try_from(width).unwrap_or(i32::MAX), i32::try_from(height).unwrap_or(i32::MAX));
                props.insert("size".to_string(), OwnedValue::try_from(Value::from(size))?);
                let streams = vec![(node, props)];
                let results = HashMap::from([("streams", Value::from(streams))]);
                let signal = Message::signal(request.as_str(), "org.freedesktop.portal.Request", "Response")?
                    .destination(caller.as_str())?
                    .build(&(0u32, results))?;
                forwarding.send(&signal).await?;
            }
            ToBus::CastRefused { session, cancelled } => {
                let Some((caller, request)) = starting(&sessions, &session, false) else { continue };
                let code = if cancelled { CANCELLED } else { FAILED };
                let signal = Message::signal(request.as_str(), "org.freedesktop.portal.Request", "Response")?
                    .destination(caller.as_str())?
                    .build(&(code, HashMap::<&str, Value>::new()))?;
                forwarding.send(&signal).await?;
            }
            ToBus::CastEnded { session } => {
                let Some(gone) = sessions.lock().unwrap().by_path.remove(&session) else { continue };
                let signal = Message::signal(session.as_str(), "org.freedesktop.portal.Session", "Closed")?
                    .destination(gone.caller.as_str())?
                    .build(&(HashMap::<&str, Value>::new(),))?;
                forwarding.send(&signal).await?;
            }
            ToBus::Theme(theme) => {
                let new = crate::settings::overlay(&theme);
                let changes = {
                    let mut o = overlay.lock().unwrap();
                    let changes = crate::settings::changes(&o, &new);
                    *o = new;
                    changes
                };
                for (namespace, key, value) in changes {
                    let value = match value {
                        Some(v) => setting_value(&v),
                        // No longer the theme's: the desktop's value again, if it has one.
                        None => {
                            let Some(desktop) = &desktop_bus else { continue };
                            let asked =
                                desktop.call_method(Some(PORTAL), PORTAL_PATH, Some(SETTINGS), "ReadOne", &(&namespace, &key)).await;
                            match asked.and_then(|m| m.body().deserialize::<OwnedValue>()) {
                                Ok(v) => Value::from(v),
                                Err(_) => continue,
                            }
                        }
                    };
                    forwarding.send(&setting_changed(&namespace, &key, &value)?).await?;
                }
            }
        }
    }
    Ok(())
}

/// A portal notification clicked: as the desktop portal does, an app
/// action (`app.NAME`, GApplication's) is activated on the app
/// (`org.freedesktop.Application`, at the name the caller owns that is its
/// app id), and the app is activated when there's no action; any other
/// action is the portal's `ActionInvoked` signal, to the caller.
async fn clicked(bus: Connection, n: Notice) {
    let parameter: Vec<OwnedValue> = n.target.into_iter().collect();
    let platform = HashMap::<&str, Value>::new();
    let app_action = n.action.strip_prefix("app.").map(str::to_string);
    let done = async {
        if app_action.is_none() && !n.action.is_empty() {
            let signal = Message::signal(PORTAL_PATH, NOTIFICATION, "ActionInvoked")?.destination(n.caller.as_str())?.build(&(
                "",
                n.id.as_str(),
                n.action.as_str(),
                &parameter,
            ))?;
            return bus.send(&signal).await;
        }
        let Some(app_id) = app_id_of(&bus, &n.caller).await else {
            debug!(caller = %n.caller, "bus: a clicked notification's app owns no app id on the bus");
            return Ok(());
        };
        let path = format!("/{}", app_id.replace('.', "/").replace('-', "_"));
        let app = Some("org.freedesktop.Application");
        match app_action {
            Some(action) => {
                bus.call_method(Some(n.caller.as_str()), path.as_str(), app, "ActivateAction", &(action, &parameter, &platform)).await
            }
            None => bus.call_method(Some(n.caller.as_str()), path.as_str(), app, "Activate", &(&platform,)).await,
        }
        .map(|_| ())
    };
    if let Err(e) = done.await {
        debug!(error = %e, "bus: a clicked notification's action failed");
    }
}

/// The app id a caller goes by on the bus: a name it owns that looks like
/// one (reverse DNS, as GApplication and Flatpak own theirs).
async fn app_id_of(bus: &Connection, caller: &str) -> Option<String> {
    let dbus = zbus::fdo::DBusProxy::new(bus).await.ok()?;
    for name in dbus.list_names().await.ok()? {
        let name = name.as_str();
        if name.starts_with(':') || name.starts_with("org.freedesktop.") || name.matches('.').count() < 2 {
            continue;
        }
        let Ok(bus_name) = zbus::names::BusName::try_from(name) else { continue };
        if dbus.get_name_owner(bus_name).await.is_ok_and(|o| o.as_str() == caller) {
            return Some(name.to_string());
        }
    }
    None
}

/// A screen-cast session's `Start` answered: its caller and the request
/// to respond at (None if it closed meanwhile); shared or not.
fn starting(sessions: &Shared, session: &str, started: bool) -> Option<(String, String)> {
    let mut s = sessions.lock().unwrap();
    let sess = s.by_path.get_mut(session)?;
    let cast = sess.cast.as_mut()?;
    let request = cast.starting.take()?;
    cast.started = started;
    Some((sess.caller.clone(), request))
}

/// org.freedesktop.Notifications, carried to the session.
struct Notifications {
    out: Sender<FromBus>,
    next: std::sync::Arc<std::sync::atomic::AtomicU32>,
}

/// The process behind a caller on the bus.
async fn pid_of(conn: &Connection, sender: Option<zbus::names::UniqueName<'_>>) -> Option<u32> {
    let sender = sender?;
    let dbus = zbus::fdo::DBusProxy::new(conn).await.ok()?;
    dbus.get_connection_unix_process_id(sender.into()).await.ok()
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Notifications {
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &Connection,
        _app_name: String,
        replaces_id: u32,
        _app_icon: String,
        summary: String,
        body: String,
        _actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        _expire_timeout: i32,
    ) -> u32 {
        let id = if replaces_id != 0 { replaces_id } else { self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1 };
        let urgency = hints.get("urgency").and_then(|u| u8::try_from(u).ok()).map_or(1, u32::from).min(2);
        match pid_of(conn, header.sender().cloned()).await {
            Some(pid) => {
                let _ = self.out.send(FromBus::Notify { pid, id, summary, body, urgency });
            }
            None => debug!("bus: a notification from a caller whose process isn't known"),
        }
        id
    }

    async fn close_notification(&self, #[zbus(header)] header: zbus::message::Header<'_>, #[zbus(connection)] conn: &Connection, id: u32) {
        if let Some(pid) = pid_of(conn, header.sender().cloned()).await {
            let _ = self.out.send(FromBus::Close { pid, id });
        }
    }

    fn get_capabilities(&self) -> Vec<String> {
        vec!["body".into(), "actions".into()]
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        ("waymore".into(), "waymore".into(), env!("CARGO_PKG_VERSION").into(), "1.2".into())
    }

    #[zbus(signal)]
    async fn action_invoked(emitter: &zbus::object_server::SignalEmitter<'_>, id: u32, action_key: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn notification_closed(emitter: &zbus::object_server::SignalEmitter<'_>, id: u32, reason: u32) -> zbus::Result<()>;
}

/// Forwards the names to the desktop's bus: method calls to them there and
/// their answers back, their signals here. A name is held here only while
/// the desktop's bus has it, so apps see the services the desktop has (one
/// held without a service behind it would answer every call with an error,
/// which apps take differently from its being absent).
/// What the portals the bridge answers keep: their sessions and
/// notifications, the theme's settings, the bridge's PipeWire, and where
/// what apps ask goes.
#[derive(Clone)]
struct Portals {
    sessions: Shared,
    overlay: Overlay,
    pipewire: Option<PathBuf>,
    out: Sender<FromBus>,
}

async fn forward_all(private: Connection, desktop: Connection, names: Vec<String>, portals: Portals) {
    let Portals { sessions, pipewire, out, .. } = portals.clone();
    // Listening before holding any name: a call that came between the two
    // would be lost, and its caller would wait for an answer forever.
    let mut incoming = MessageStream::from(&private);
    tokio::spawn(follow_callers(private.clone(), sessions.clone(), out.clone()));
    match zbus::fdo::DBusProxy::new(&desktop).await {
        Ok(dbus) => {
            for name in &names {
                let Ok(bus_name) = zbus::names::BusName::try_from(name.as_str()) else { continue };
                if dbus.name_has_owner(bus_name).await.unwrap_or(false) {
                    hold(&private, name, true).await;
                }
            }
            tokio::spawn(follow_owners(private.clone(), dbus, names.clone()));
        }
        Err(e) => warn!(error = %e, "bus: can't see the desktop's names"),
    }
    let requests = std::sync::Arc::new(std::sync::Mutex::new(PortalRequests::default()));
    let passed = std::sync::Arc::new(std::sync::Mutex::new(Passed::default()));
    for name in names.clone() {
        let (private, desktop, requests, passed) = (private.clone(), desktop.clone(), requests.clone(), passed.clone());
        let overlay = portals.overlay.clone();
        tokio::spawn(async move {
            if let Err(e) = signals(&private, &desktop, &name, &requests, &passed, &overlay).await {
                debug!(%name, error = %e, "bus: no signals forwarded");
            }
        });
    }
    while let Some(Ok(msg)) = incoming.next().await {
        let header = msg.header();
        if header.message_type() != Type::MethodCall {
            continue;
        }
        let forwarded = header.destination().is_some_and(|d| names.iter().any(|n| d.as_str() == n));
        if !forwarded {
            continue;
        }
        if header.destination().is_some_and(|d| d.as_str() == PORTAL) && portal_ours(&msg, &portals, pipewire.is_some()) {
            let (private, desktop, portals) = (private.clone(), desktop.clone(), portals.clone());
            tokio::spawn(async move {
                let Portals { sessions, overlay, pipewire, out } = &portals;
                if let Err(e) = portal(&private, &desktop, &msg, sessions, overlay, pipewire.as_deref(), out).await {
                    debug!(error = %e, "bus: a portal call failed");
                }
            });
            continue;
        }
        let (private, desktop, requests) = (private.clone(), desktop.clone(), requests.clone());
        tokio::spawn(async move {
            if let Err(e) = forward_call(&private, &desktop, &msg, &requests).await {
                debug!(error = %e, "bus: a forwarded call failed");
            }
        });
    }
}

/// Whether a call to the portal is the bridge's to answer: the
/// global-shortcuts and (with a PipeWire) screen-cast interfaces, their
/// properties, and their sessions' Close; the settings the theme says.
fn portal_ours(msg: &Message, portals: &Portals, cast: bool) -> bool {
    let header = msg.header();
    let iface = header.interface().map(|i| i.as_str().to_string()).unwrap_or_default();
    let ours = |i: &str| i == SHORTCUTS || i == NOTIFICATION || (cast && i == SCREENCAST);
    let sessions = &portals.sessions;
    match iface.as_str() {
        i if ours(i) => true,
        SETTINGS => match header.member().map(|m| m.as_str()) {
            Some("ReadAll") => true,
            Some("Read" | "ReadOne") => msg
                .body()
                .deserialize::<(String, String)>()
                .is_ok_and(|(n, k)| crate::settings::find(&portals.overlay.lock().unwrap(), &n, &k).is_some()),
            _ => false,
        },
        "org.freedesktop.DBus.Properties" => {
            msg.body().deserialize::<(String, String)>().map(|(i, _)| ours(&i)).unwrap_or(false)
                || msg.body().deserialize::<(String,)>().map(|(i,)| ours(&i)).unwrap_or(false)
        }
        "org.freedesktop.portal.Session" => header.path().is_some_and(|p| sessions.lock().unwrap().by_path.contains_key(p.as_str())),
        _ => false,
    }
}

/// A token from a portal call's options, else one made up.
fn token(options: &HashMap<String, OwnedValue>, key: &str, sessions: &Shared) -> String {
    let given = options
        .get(key)
        .and_then(|v| <&str>::try_from(v).ok())
        .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
    given.map(String::from).unwrap_or_else(|| {
        let mut s = sessions.lock().unwrap();
        s.next += 1;
        format!("waymore{}", s.next)
    })
}

/// A vardict, as portal options and shortcut properties are.
type Vardict = HashMap<String, OwnedValue>;
/// BindShortcuts' arguments: the session, each shortcut's id and
/// properties, the parent window, the options.
type BindArgs<'a> = (ObjectPath<'a>, Vec<(String, Vardict)>, String, Vardict);

/// The caller's name as portal paths have it: ":1.5" as "1_5".
fn path_name(caller: &str) -> String {
    caller.trim_start_matches(':').replace('.', "_")
}

/// An interface's properties, as the bridge answers them.
fn properties(iface: &str) -> HashMap<&'static str, Value<'static>> {
    match iface {
        SCREENCAST => HashMap::from([
            ("version", Value::from(4u32)),
            ("AvailableSourceTypes", Value::from(SOURCE_TYPES)),
            ("AvailableCursorModes", Value::from(CURSOR_HIDDEN)),
        ]),
        _ => HashMap::from([("version", Value::from(1u32))]),
    }
}

/// The portal interfaces the bridge answers: global shortcuts (version 1:
/// sessions, binding, listing) and screen casts (version 4: sessions,
/// sources, starting, the PipeWire remote).
async fn portal(
    private: &Connection,
    desktop: &Connection,
    msg: &Message,
    sessions: &Shared,
    overlay: &Overlay,
    pipewire: Option<&Path>,
    out: &Sender<FromBus>,
) -> zbus::Result<()> {
    let header = msg.header();
    let body = msg.body();
    let caller = header.sender().map(|s| s.to_string()).unwrap_or_default();
    let member = header.member().map(|m| m.as_str().to_string()).unwrap_or_default();
    let iface = header.interface().map(|i| i.as_str().to_string()).unwrap_or_default();
    let reply = |body: &dyn Fn(zbus::message::Builder<'static>) -> zbus::Result<Message>| -> zbus::Result<Message> {
        body(Message::method_return(&header)?)
    };
    // The request object's path, and its Response sent once the reply is.
    let respond = |request: &str, results: HashMap<&str, Value<'_>>| -> zbus::Result<Message> {
        Message::signal(request, "org.freedesktop.portal.Request", "Response")?.destination(caller.as_str())?.build(&(0u32, results))
    };
    let error = |name: &str, text: &str| -> zbus::Result<Message> { Message::error(&header, name)?.build(&(text,)) };
    // A session of the caller's: its cast state, changed by `f`.
    let cast_of = |session: &str, f: &mut dyn FnMut(&mut Cast) -> bool| -> bool {
        let mut s = sessions.lock().unwrap();
        s.by_path.get_mut(session).filter(|s| s.caller == caller).and_then(|s| s.cast.as_mut()).is_some_and(f)
    };
    let described = |list: &[(String, String, String)]| -> Vec<(String, HashMap<String, OwnedValue>)> {
        list.iter()
            .map(|(id, description, trigger)| {
                let mut props = HashMap::new();
                props.insert("description".to_string(), OwnedValue::try_from(Value::from(description.as_str())).expect("a string"));
                props.insert("trigger_description".to_string(), OwnedValue::try_from(Value::from(trigger.as_str())).expect("a string"));
                (id.clone(), props)
            })
            .collect()
    };
    match (iface.as_str(), member.as_str()) {
        ("org.freedesktop.DBus.Properties", "Get") => {
            let (iface, name): (String, String) = body.deserialize()?;
            match properties(&iface).remove(name.as_str()) {
                Some(value) => private.send(&reply(&|b| b.build(&(value.try_clone()?,)))?).await,
                None => private.send(&error("org.freedesktop.DBus.Error.UnknownProperty", &format!("no {name}"))?).await,
            }
        }
        ("org.freedesktop.DBus.Properties", "GetAll") => {
            let (iface,): (String,) = body.deserialize()?;
            let all = properties(&iface);
            private.send(&reply(&|b| b.build(&(&all,)))?).await
        }
        (SETTINGS, "Read" | "ReadOne") => {
            let (namespace, key): (String, String) = body.deserialize()?;
            let value = crate::settings::find(&overlay.lock().unwrap(), &namespace, &key).map(setting_value);
            match value {
                // Read (the older call) wraps the value in a variant once more.
                Some(v) if member == "Read" => private.send(&reply(&|b| b.build(&(Value::Value(Box::new(v.try_clone()?)),)))?).await,
                Some(v) => private.send(&reply(&|b| b.build(&(v.try_clone()?,)))?).await,
                None => private.send(&error("org.freedesktop.portal.Error.NotFound", "no such setting")?).await,
            }
        }
        (SETTINGS, "ReadAll") => {
            let (namespaces,): (Vec<String>,) = body.deserialize()?;
            // The desktop's, with the theme's laid over them.
            let mut all: HashMap<String, HashMap<String, OwnedValue>> = desktop
                .call_method(Some(PORTAL), PORTAL_PATH, Some(SETTINGS), "ReadAll", &(&namespaces,))
                .await
                .and_then(|m| m.body().deserialize())
                .unwrap_or_default();
            let ours: Vec<crate::settings::Entry> = overlay.lock().unwrap().clone();
            for (namespace, key, value) in ours {
                if crate::settings::wanted(&namespaces, &namespace) {
                    all.entry(namespace).or_default().insert(key, OwnedValue::try_from(setting_value(&value))?);
                }
            }
            private.send(&reply(&|b| b.build(&(&all,)))?).await
        }
        ("org.freedesktop.portal.Session", "Close") => {
            let path = header.path().map(|p| p.to_string()).unwrap_or_default();
            sessions.lock().unwrap().by_path.remove(&path);
            let _ = out.send(FromBus::CloseSession { session: path });
            private.send(&reply(&|b| b.build(&()))?).await
        }
        (SHORTCUTS | SCREENCAST, "CreateSession") => {
            let (options,): (HashMap<String, OwnedValue>,) = body.deserialize()?;
            let request = format!("{REQUESTS}{}/{}", path_name(&caller), token(&options, "handle_token", sessions));
            let session = format!("{SESSIONS}{}/{}", path_name(&caller), token(&options, "session_handle_token", sessions));
            let room = {
                let mut s = sessions.lock().unwrap();
                let room = s.by_path.len() < MAX_SESSIONS;
                if room {
                    let cast = (iface == SCREENCAST).then(Cast::default);
                    s.by_path.insert(session.clone(), Session { caller: caller.clone(), shortcuts: Vec::new(), cast });
                }
                room
            };
            if !room {
                return private
                    .send(&Message::error(&header, "org.freedesktop.portal.Error.Failed")?.build(&("too many sessions",))?)
                    .await;
            }
            private.send(&reply(&|b| b.build(&(ObjectPath::try_from(request.as_str())?,)))?).await?;
            private.send(&respond(&request, HashMap::from([("session_handle", Value::from(session.as_str()))]))?).await
        }
        (SHORTCUTS, "BindShortcuts") => {
            let (session, asked, _parent, options): BindArgs = body.deserialize()?;
            let request = format!("{REQUESTS}{}/{}", path_name(&caller), token(&options, "handle_token", sessions));
            let text = |props: &HashMap<String, OwnedValue>, key: &str| {
                props.get(key).and_then(|v| <&str>::try_from(v).ok()).unwrap_or("").to_string()
            };
            let bound: Vec<(String, String, String)> = asked
                .iter()
                .take(32)
                .map(|(id, props)| {
                    let trigger = text(props, "preferred_trigger");
                    let described = pw_keymap::trigger(&trigger).map(|(code, mods)| pw_keymap::describe(code, mods)).unwrap_or_default();
                    (id.clone(), text(props, "description"), described)
                })
                .collect();
            let triggers: Vec<(String, String, String)> = asked
                .iter()
                .take(32)
                .map(|(id, props)| (id.clone(), text(props, "description"), text(props, "preferred_trigger")))
                .collect();
            let known = {
                let mut s = sessions.lock().unwrap();
                match s.by_path.get_mut(session.as_str()).filter(|s| s.caller == caller) {
                    Some(sess) => {
                        sess.shortcuts.clone_from(&bound);
                        true
                    }
                    None => false,
                }
            };
            if !known {
                return private
                    .send(&Message::error(&header, "org.freedesktop.portal.Error.NotFound")?.build(&("no such session",))?)
                    .await;
            }
            if let Some(pid) = pid_of(private, header.sender().cloned()).await {
                let _ = out.send(FromBus::BindShortcuts { pid, session: session.to_string(), shortcuts: triggers });
            }
            private.send(&reply(&|b| b.build(&(ObjectPath::try_from(request.as_str())?,)))?).await?;
            let list = described(&bound);
            private.send(&respond(&request, HashMap::from([("shortcuts", Value::from(list))]))?).await
        }
        (SHORTCUTS, "ListShortcuts") => {
            let (session, options): (ObjectPath, HashMap<String, OwnedValue>) = body.deserialize()?;
            let request = format!("{REQUESTS}{}/{}", path_name(&caller), token(&options, "handle_token", sessions));
            let bound = sessions.lock().unwrap().by_path.get(session.as_str()).map(|s| s.shortcuts.clone()).unwrap_or_default();
            private.send(&reply(&|b| b.build(&(ObjectPath::try_from(request.as_str())?,)))?).await?;
            let list = described(&bound);
            private.send(&respond(&request, HashMap::from([("shortcuts", Value::from(list))]))?).await
        }
        (SCREENCAST, "SelectSources") => {
            let (session, options): (ObjectPath, Vardict) = body.deserialize()?;
            if !cast_of(session.as_str(), &mut |c| !c.started) {
                return private.send(&error("org.freedesktop.portal.Error.NotFound", "no such session")?).await;
            }
            let request = format!("{REQUESTS}{}/{}", path_name(&caller), token(&options, "handle_token", sessions));
            private.send(&reply(&|b| b.build(&(ObjectPath::try_from(request.as_str())?,)))?).await?;
            private.send(&respond(&request, HashMap::new())?).await
        }
        (SCREENCAST, "Start") => {
            let (session, _parent, options): (ObjectPath, String, Vardict) = body.deserialize()?;
            let request = format!("{REQUESTS}{}/{}", path_name(&caller), token(&options, "handle_token", sessions));
            let fresh = cast_of(session.as_str(), &mut |c| {
                let fresh = !c.started && c.starting.is_none();
                if fresh {
                    c.starting = Some(request.clone());
                }
                fresh
            });
            if !fresh {
                return private.send(&error("org.freedesktop.portal.Error.Failed", "the session isn't waiting to start")?).await;
            }
            private.send(&reply(&|b| b.build(&(ObjectPath::try_from(request.as_str())?,)))?).await?;
            match pid_of(private, header.sender().cloned()).await {
                Some(pid) => {
                    let _ = out.send(FromBus::StartCast { pid, session: session.to_string() });
                    Ok(())
                }
                None => {
                    cast_of(session.as_str(), &mut |c| c.starting.take().is_some());
                    let signal = Message::signal(request.as_str(), "org.freedesktop.portal.Request", "Response")?
                        .destination(caller.as_str())?
                        .build(&(FAILED, HashMap::<&str, Value>::new()))?;
                    private.send(&signal).await
                }
            }
        }
        (SCREENCAST, "OpenPipeWireRemote") => {
            let (session, _options): (ObjectPath, Vardict) = body.deserialize()?;
            let Some(path) = pipewire.filter(|_| cast_of(session.as_str(), &mut |c| c.started)) else {
                return private.send(&error("org.freedesktop.portal.Error.NotFound", "no such session sharing")?).await;
            };
            match std::os::unix::net::UnixStream::connect(path) {
                Ok(stream) => {
                    let fd = std::os::fd::OwnedFd::from(stream);
                    private.send(&reply(&|b| b.build(&(zbus::zvariant::Fd::from(&fd),)))?).await
                }
                Err(e) => private.send(&error("org.freedesktop.portal.Error.Failed", &format!("no PipeWire: {e}"))?).await,
            }
        }
        (NOTIFICATION, "AddNotification") => {
            let (id, notification): (String, Vardict) = body.deserialize()?;
            let text = |key: &str| notification.get(key).and_then(|v| <&str>::try_from(v).ok()).unwrap_or("").to_string();
            let urgency = match text("priority").as_str() {
                "low" => 0,
                "urgent" => 2,
                _ => 1,
            };
            let action = text("default-action");
            let target = notification.get("default-action-target").and_then(|v| v.try_clone().ok());
            // The caller's id again replaces its notification.
            let number = {
                let mut s = sessions.lock().unwrap();
                let known = s.notices.iter().find(|(_, n)| n.caller == caller && n.id == id).map(|(&k, _)| k);
                let number = known.unwrap_or_else(|| s.numbers.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1);
                if known.is_none()
                    && s.notices.len() >= MAX_NOTICES
                    && let Some(&oldest) = s.notices.keys().min()
                {
                    s.notices.remove(&oldest);
                }
                s.notices.insert(number, Notice { caller: caller.clone(), id, action, target });
                number
            };
            if let Some(pid) = pid_of(private, header.sender().cloned()).await {
                let _ = out.send(FromBus::Notify { pid, id: number, summary: text("title"), body: text("body"), urgency });
            }
            private.send(&reply(&|b| b.build(&()))?).await
        }
        (NOTIFICATION, "RemoveNotification") => {
            let (id,): (String,) = body.deserialize()?;
            let gone = {
                let mut s = sessions.lock().unwrap();
                let number = s.notices.iter().find(|(_, n)| n.caller == caller && n.id == id).map(|(&k, _)| k);
                number.inspect(|k| {
                    s.notices.remove(k);
                })
            };
            if let (Some(number), Some(pid)) = (gone, pid_of(private, header.sender().cloned()).await) {
                let _ = out.send(FromBus::Close { pid, id: number });
            }
            private.send(&reply(&|b| b.build(&()))?).await
        }
        _ => private.send(&Message::error(&header, "org.freedesktop.DBus.Error.UnknownMethod")?.build(&(format!("no {member}"),))?).await,
    }
}

/// A caller leaving the bus ends its portal sessions.
async fn follow_callers(private: Connection, sessions: Shared, out: Sender<FromBus>) {
    let Ok(dbus) = zbus::fdo::DBusProxy::new(&private).await else { return };
    let Ok(mut changes) = dbus.receive_name_owner_changed().await else { return };
    while let Some(change) = changes.next().await {
        let Ok(args) = change.args() else { continue };
        if args.new_owner().is_some() || !args.name().as_str().starts_with(':') {
            continue;
        }
        let gone: Vec<String> = {
            let mut s = sessions.lock().unwrap();
            let gone: Vec<String> =
                s.by_path.iter().filter(|(_, sess)| sess.caller == args.name().as_str()).map(|(p, _)| p.clone()).collect();
            for p in &gone {
                s.by_path.remove(p);
            }
            gone
        };
        for session in gone {
            let _ = out.send(FromBus::CloseSession { session });
        }
    }
}

/// Holds (or lets go of) a forwarded name here.
async fn hold(private: &Connection, name: &str, held: bool) {
    let done = if held { private.request_name(name).await.map(|_| ()) } else { private.release_name(name).await.map(|_| ()) };
    match done {
        Ok(()) => debug!(%name, held, "bus: forwarding follows the desktop"),
        Err(e) => warn!(%name, error = %e, "bus: can't forward"),
    }
}

/// Forwarded names come and go here as they do on the desktop's bus.
async fn follow_owners(private: Connection, dbus: zbus::fdo::DBusProxy<'static>, names: Vec<String>) {
    let Ok(mut changes) = dbus.receive_name_owner_changed().await else { return };
    while let Some(change) = changes.next().await {
        let Ok(args) = change.args() else { continue };
        if names.iter().any(|n| n.as_str() == args.name().as_str()) {
            let held = args.new_owner().is_some();
            if held != args.old_owner().is_some() {
                hold(&private, args.name().as_str(), held).await;
            }
        }
    }
}

/// A message's body as a dynamic structure (none: an empty body).
fn structure(body: &zbus::message::Body) -> zbus::Result<Option<Structure<'_>>> {
    if body.signature().to_string().is_empty() {
        return Ok(None);
    }
    Ok(Some(body.deserialize::<Structure>()?))
}

/// Portal request paths: the desktop's (named for the bridge) to the one
/// the app expects (named for it), and its caller.
#[derive(Default)]
struct PortalRequests {
    /// Bound: PORTAL_REQUESTS; the oldest goes past it.
    paths: Vec<(String, String, String)>,
}

impl PortalRequests {
    fn insert(&mut self, desktop: String, app: String, caller: String) {
        if self.paths.len() >= PORTAL_REQUESTS {
            self.paths.remove(0);
        }
        self.paths.push((desktop, app, caller));
    }
    fn take(&mut self, desktop: &str) -> Option<(String, String)> {
        let i = self.paths.iter().position(|p| p.0 == desktop)?;
        let (_, app, caller) = self.paths.remove(i);
        Some((app, caller))
    }
}

/// A portal request's path as the app expects it: named for its unique
/// name on this bus (":1.5" as "1_5"), with the desktop's token.
fn request_path_for(desktop_path: &str, caller: &str) -> Option<String> {
    let rest = desktop_path.strip_prefix(REQUESTS)?;
    let token = rest.split_once('/')?.1;
    Some(format!("{REQUESTS}{}/{token}", caller.trim_start_matches(':').replace('.', "_")))
}

async fn forward_call(
    private: &Connection,
    desktop: &Connection,
    msg: &Message,
    requests: &std::sync::Mutex<PortalRequests>,
) -> zbus::Result<()> {
    let header = msg.header();
    let (Some(dest), Some(path), Some(member)) = (header.destination(), header.path(), header.member()) else { return Ok(()) };
    let caller = header.sender().map(|s| s.to_string()).unwrap_or_default();
    let msg_body = msg.body();
    let body = structure(&msg_body)?;
    let call = async {
        match &body {
            Some(b) => desktop.call_method(Some(dest), path, header.interface(), member, b).await,
            None => desktop.call_method(Some(dest), path, header.interface(), member, &()).await,
        }
    };
    let answer = tokio::time::timeout(ANSWER_WITHIN, call).await.unwrap_or_else(|_| Err(zbus::Error::Failure("no answer".into())));
    let reply = match answer {
        Ok(reply) => {
            let reply_body = reply.body();
            let mut fields = structure(&reply_body)?.map(|s| s.into_fields()).unwrap_or_default();
            // A portal request: its answer comes at the path the app expects.
            if let Some(Value::ObjectPath(p)) = fields.first()
                && let Some(app_path) = request_path_for(p.as_str(), &caller)
            {
                requests.lock().unwrap().insert(p.to_string(), app_path.clone(), caller.clone());
                fields[0] = Value::ObjectPath(ObjectPath::try_from(app_path)?.into_owned());
            }
            let builder = Message::method_return(&header)?;
            if fields.is_empty() {
                builder.build(&())?
            } else {
                builder.build(&fields.into_iter().fold(zbus::zvariant::StructureBuilder::new(), |b, v| b.append_field(v)).build()?)?
            }
        }
        Err(zbus::Error::MethodError(name, description, _)) => Message::error(&header, name)?.build(&(description.unwrap_or_default(),))?,
        Err(e) => Message::error(&header, "org.freedesktop.DBus.Error.Failed")?.build(&(e.to_string(),))?,
    };
    private.send(&reply).await
}

/// The name's signals on the desktop's bus, sent on here as its owner's
/// (portal responses at the paths their apps expect).
async fn signals(
    private: &Connection,
    desktop: &Connection,
    name: &str,
    requests: &std::sync::Mutex<PortalRequests>,
    passed: &std::sync::Mutex<Passed>,
    overlay: &Overlay,
) -> zbus::Result<()> {
    let rule = MatchRule::builder().msg_type(Type::Signal).sender(name)?.build();
    let mut stream = MessageStream::for_match_rule(rule, desktop, Some(64)).await?;
    while let Some(Ok(msg)) = stream.next().await {
        let header = msg.header();
        let (Some(path), Some(iface), Some(member)) = (header.path(), header.interface(), header.member()) else { continue };
        // The bridge's own interfaces' signals are its own to send.
        if SERVED.contains(&iface.as_str()) {
            continue;
        }
        // A setting the theme says stays the theme's.
        if iface.as_str() == SETTINGS
            && member.as_str() == "SettingChanged"
            && msg
                .body()
                .deserialize::<(String, String, OwnedValue)>()
                .is_ok_and(|(n, k, _)| crate::settings::find(&overlay.lock().unwrap(), &n, &k).is_some())
        {
            continue;
        }
        // A process owning several forwarded names: its signal comes once
        // for each (each name's stream hears it); it's passed on once.
        let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
        if !passed.lock().unwrap().first(sender, header.primary().serial_num().get()) {
            continue;
        }
        let mut path = path.to_string();
        let mut to = None;
        if member.as_str() == "Response"
            && let Some((app_path, caller)) = requests.lock().unwrap().take(&path)
        {
            (path, to) = (app_path, Some(caller));
        }
        let msg_body = msg.body();
        let body = structure(&msg_body)?;
        let mut builder = Message::signal(path.as_str(), iface.as_str(), member.as_str())?;
        if let Some(to) = &to {
            builder = builder.destination(to.as_str())?;
        }
        let signal = match body {
            Some(b) => builder.build(&b)?,
            None => builder.build(&())?,
        };
        let _ = private.send(&signal).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn portal_requests_answer_at_the_path_named_for_their_app() {
        let desktop = "/org/freedesktop/portal/desktop/request/1_42/gtk123";
        assert_eq!(super::request_path_for(desktop, ":1.7").as_deref(), Some("/org/freedesktop/portal/desktop/request/1_7/gtk123"));
        assert_eq!(super::request_path_for("/org/freedesktop/portal/desktop", ":1.7"), None, "not a request");
        let mut r = super::PortalRequests::default();
        for i in 0..super::PORTAL_REQUESTS + 1 {
            r.insert(format!("d{i}"), format!("a{i}"), ":1.1".into());
        }
        assert_eq!(r.take("d0"), None, "the oldest went");
        assert_eq!(r.take("d1"), Some(("a1".into(), ":1.1".into())));
    }

    #[test]
    fn a_signal_heard_for_several_names_is_passed_on_once() {
        let mut p = super::Passed::default();
        assert!(p.first(":1.5".into(), 7));
        assert!(!p.first(":1.5".into(), 7), "the same signal, heard again for another name");
        assert!(p.first(":1.6".into(), 7), "another sender's");
        for n in 0..super::PASSED as u32 {
            p.first(":1.9".into(), 100 + n);
        }
        assert!(p.first(":1.5".into(), 7), "forgotten past the limit");
    }

    #[test]
    fn the_bus_activates_nothing() {
        let conf = super::config(std::path::Path::new("/run/user/1/x-bus"));
        assert!(!conf.contains("servicedir"), "an activated service would be the desktop's, started again");
        assert!(conf.contains("unix:path=/run/user/1/x-bus"));
    }
}

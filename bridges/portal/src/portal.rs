//! The backend's D-Bus side: `org.freedesktop.impl.portal.ScreenCast` and
//! `.Screenshot`, which the desktop's xdg-desktop-portal calls for apps
//! outside the host when portals.conf names this backend for them.
//!
//! Each Start or Screenshot asks the host's prompt, as the app that asked
//! (`capture::pick`). A host window is captured directly: a source in the
//! desktop's PipeWire for a cast, a PNG for a screenshot. Everything else
//! goes to the desktop's own backend (`--next`) with the same handles, so
//! the desktop's picker shows and its answer is the app's: when the user
//! picks "something on the desktop", when the host isn't running, when the
//! app may not capture the session, and for a session the desktop's
//! backend restored before. Colour picking always goes there.

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

use futures_util::StreamExt;
use tracing::{info, warn};
use zbus::{
    Connection, ObjectServer, interface,
    object_server::SignalEmitter,
    zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value},
};

use crate::{
    capture::{self, Picked},
    pipewire::Pw,
};

/// The backend's bus name and the portal's object path.
pub(crate) const NAME: &str = "org.freedesktop.impl.portal.desktop.waymore";
pub(crate) const PATH: &str = "/org/freedesktop/portal/desktop";
const SCREENCAST: &str = "org.freedesktop.impl.portal.ScreenCast";
const SCREENSHOT: &str = "org.freedesktop.impl.portal.Screenshot";
const SESSION: &str = "org.freedesktop.impl.portal.Session";
const REQUEST: &str = "org.freedesktop.impl.portal.Request";
/// ScreenCast's source types and cursor modes (bits): what the host offers.
const SOURCE_WINDOW: u32 = 2;
const CURSOR_HIDDEN: u32 = 1;
/// Sessions open at once (Bound: another is refused, response 2).
const SESSIONS: usize = 64;
/// Screenshots kept in the runtime directory (Bound: the oldest goes).
const SHOTS: usize = 16;
/// Portal responses: success, cancelled by the user, other.
const OK: u32 = 0;
const CANCELLED: u32 = 1;
const OTHER: u32 = 2;

type Vardict = HashMap<String, OwnedValue>;

/// What every object shares.
pub(crate) struct Shared {
    /// The desktop's own backend's bus name, if there is one.
    pub(crate) next: Option<String>,
    /// The host's socket (else libap's default).
    pub(crate) socket: Option<PathBuf>,
    pub(crate) pw: Option<Pw>,
    /// ScreenCast's source types and cursor modes: the host's and the
    /// desktop backend's.
    pub(crate) types: (u32, u32),
    /// Bound: SESSIONS. ScreenCast sessions, by their object path.
    sessions: Mutex<HashMap<String, Session>>,
    /// Numbers casts' sources and screenshots' files.
    serial: AtomicU32,
    /// Bound: SHOTS. Screenshots written, the oldest first.
    shots: Mutex<VecDeque<PathBuf>>,
}

impl Shared {
    pub(crate) fn new(next: Option<String>, socket: Option<PathBuf>, pw: Option<Pw>, types: (u32, u32)) -> Shared {
        Shared { next, socket, pw, types, sessions: Mutex::default(), serial: AtomicU32::new(0), shots: Mutex::default() }
    }
}

/// The source types and cursor modes to offer, given the desktop
/// backend's (if it answered).
pub(crate) fn offered(desktop: Option<(u32, u32)>) -> (u32, u32) {
    let (types, cursors) = desktop.unwrap_or_default();
    (types | SOURCE_WINDOW, cursors | CURSOR_HIDDEN)
}

struct Session {
    app_id: String,
    /// SelectSources' options, kept for the desktop's backend.
    select: Vardict,
    state: State,
}

enum State {
    Choosing,
    /// A host window, cast as `cast` until `stop`.
    Host {
        cast: u32,
        stop: Arc<AtomicBool>,
    },
    /// The desktop's backend has it.
    Desktop,
}

/// Whether options carry restore data another backend wrote (its vendor
/// isn't this one): that session was the desktop's, so it goes there.
fn restores_elsewhere(select: &Vardict) -> bool {
    let Some(data) = select.get("restore_data") else { return false };
    match &**data {
        Value::Structure(s) => !matches!(s.fields().first(), Some(Value::Str(vendor)) if vendor.as_str() == "waymore"),
        _ => false,
    }
}

/// A call to the desktop's backend: its response and results.
async fn call<B>(conn: &Connection, next: &str, path: &str, iface: &str, member: &str, body: &B) -> (u32, Vardict)
where
    B: zbus::export::serde::ser::Serialize + zbus::zvariant::DynamicType,
{
    let reply = conn.call_method(Some(next), path, Some(iface), member, body).await;
    match reply.and_then(|m| m.body().deserialize::<(u32, Vardict)>()) {
        Ok(answer) => answer,
        Err(e) => {
            warn!(%next, member, error = %e, "the desktop's backend didn't answer");
            (OTHER, Vardict::new())
        }
    }
}

/// A Request object while a call waits: the frontend's Close cancels it
/// (and the desktop backend's, if it has the request by then).
struct Request {
    cancel: Arc<AtomicBool>,
    next: Option<String>,
    path: String,
}

#[interface(name = "org.freedesktop.impl.portal.Request")]
impl Request {
    async fn close(&self, #[zbus(connection)] conn: &Connection) {
        self.cancel.store(true, Ordering::Release);
        if let Some(next) = &self.next {
            let _ = conn.call_method(Some(next.as_str()), self.path.as_str(), Some(REQUEST), "Close", &()).await;
        }
    }
}

/// Serves a Request at `handle` while `f` runs, cancelled by its Close.
async fn requested<T>(server: &ObjectServer, shared: &Shared, handle: &ObjectPath<'_>, f: impl AsyncFnOnce(Arc<AtomicBool>) -> T) -> T {
    let cancel = Arc::new(AtomicBool::new(false));
    let request = Request { cancel: cancel.clone(), next: shared.next.clone(), path: handle.to_string() };
    let served = server.at(handle, request).await.unwrap_or(false);
    let out = f(cancel).await;
    if served {
        let _ = server.remove::<Request, _>(handle).await;
    }
    out
}

/// Asks the host's prompt, off the async threads.
async fn pick(shared: &Arc<Shared>, app_id: &str, why: String, cancel: Arc<AtomicBool>) -> Picked {
    let (socket, app_id) = (shared.socket.clone(), app_id.to_string());
    tokio::task::spawn_blocking(move || capture::pick(socket.as_deref(), &app_id, &why, &cancel))
        .await
        .unwrap_or_else(|e| Picked::Refused(e.to_string()))
}

/// A ScreenCast session's object: its Close ends the cast, here or at the
/// desktop's backend.
struct SessionObject {
    shared: Arc<Shared>,
    path: String,
}

#[interface(name = "org.freedesktop.impl.portal.Session")]
impl SessionObject {
    async fn close(&self, #[zbus(connection)] conn: &Connection, #[zbus(object_server)] server: &ObjectServer) {
        end(&self.shared, conn, &self.path, false).await;
        let _ = server.remove::<SessionObject, _>(self.path.as_str()).await;
    }

    #[zbus(signal)]
    async fn closed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(property)]
    fn version(&self) -> u32 {
        1
    }
}

/// Ends session `path`: its cast stops, or the desktop's backend closes its
/// own; `told` if it ended by itself (the frontend hears Closed).
async fn end(shared: &Shared, conn: &Connection, path: &str, told: bool) {
    let Some(session) = shared.sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(path) else { return };
    match session.state {
        State::Host { cast, stop } => {
            stop.store(true, Ordering::Release);
            if let Some(pw) = &shared.pw {
                pw.close(cast);
            }
        }
        State::Desktop if !told => {
            if let Some(next) = &shared.next {
                let _ = conn.call_method(Some(next.as_str()), path, Some(SESSION), "Close", &()).await;
            }
        }
        _ => {}
    }
    if told {
        let _ = conn.emit_signal(None::<&str>, path, SESSION, "Closed", &()).await;
        let _ = conn.object_server().remove::<SessionObject, _>(path).await;
    }
}

pub(crate) struct ScreenCast(pub(crate) Arc<Shared>);

#[interface(name = "org.freedesktop.impl.portal.ScreenCast")]
impl ScreenCast {
    #[zbus(out_args("response", "results"))]
    async fn create_session(
        &self,
        #[zbus(object_server)] server: &ObjectServer,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: String,
        _options: Vardict,
    ) -> (u32, Vardict) {
        {
            let mut sessions = self.0.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if sessions.len() >= SESSIONS {
                return (OTHER, Vardict::new());
            }
            sessions.insert(session_handle.to_string(), Session { app_id, select: Vardict::new(), state: State::Choosing });
        }
        let object = SessionObject { shared: self.0.clone(), path: session_handle.to_string() };
        if !server.at(&session_handle, object).await.unwrap_or(false) {
            return (OTHER, Vardict::new());
        }
        (OK, Vardict::new())
    }

    #[zbus(out_args("response", "results"))]
    async fn select_sources(
        &self,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        options: Vardict,
    ) -> (u32, Vardict) {
        match self.0.sessions.lock().unwrap_or_else(|e| e.into_inner()).get_mut(session_handle.as_str()) {
            Some(session) => {
                session.select = options;
                (OK, Vardict::new())
            }
            None => (OTHER, Vardict::new()),
        }
    }

    // The interface's arguments, and the connection and server zbus passes.
    #[allow(clippy::too_many_arguments)]
    #[zbus(out_args("response", "results"))]
    async fn start(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(object_server)] server: &ObjectServer,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        options: Vardict,
    ) -> (u32, Vardict) {
        let shared = &self.0;
        let path = session_handle.to_string();
        let Some((app, select)) = shared
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&path)
            .map(|s| (if s.app_id.is_empty() { app_id.clone() } else { s.app_id.clone() }, s.select.clone()))
        else {
            return (OTHER, Vardict::new());
        };
        let picked = if restores_elsewhere(&select) {
            Picked::Desktop("the desktop's backend restores this session".into())
        } else {
            let why = "Shares a window with a call or a recording".to_string();
            requested(server, shared, &handle, async |cancel| pick(shared, &app, why, cancel).await).await
        };
        match picked {
            Picked::Window { conn: ap, stream, width, height, pixels } => {
                let Some(pw) = shared.pw.clone() else {
                    warn!("no PipeWire to share a window through");
                    return (OTHER, Vardict::new());
                };
                let cast = shared.serial.fetch_add(1, Ordering::Relaxed) + 1;
                let made = tokio::task::spawn_blocking({
                    let pw = pw.clone();
                    move || pw.make(cast, width, height, pixels)
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                let node = match made {
                    Ok(node) => node,
                    Err(e) => {
                        warn!(app, error = %e, "couldn't share the window");
                        end(shared, conn, &path, false).await;
                        return (OTHER, Vardict::new());
                    }
                };
                let stop = Arc::new(AtomicBool::new(false));
                match shared.sessions.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&path) {
                    Some(session) => session.state = State::Host { cast, stop: stop.clone() },
                    None => {
                        pw.close(cast);
                        return (CANCELLED, Vardict::new());
                    }
                }
                info!(app, node, width, height, "sharing a host window");
                // Pictures until the session closes or the capture ends; if
                // it ends by itself, the frontend hears the session closed.
                let (shared2, conn2, runtime) = (shared.clone(), conn.clone(), tokio::runtime::Handle::current());
                tokio::task::spawn_blocking(move || {
                    let why = capture::follow(ap, stream, &stop, |w, h, p| pw.frame(cast, w, h, p));
                    if !stop.load(Ordering::Acquire) {
                        info!(%why, "the shared window's capture ended");
                        runtime.block_on(end(&shared2, &conn2, &path, true));
                    }
                });
                (OK, cast_results(node, width, height))
            }
            Picked::Desktop(why) => {
                info!(app, %why, "the desktop's backend shares it");
                self.to_desktop(conn, &handle, &session_handle, &app, &parent_window, &options, select).await
            }
            Picked::Refused(why) => {
                info!(app, %why, "not shared");
                end(shared, conn, &path, false).await;
                (CANCELLED, Vardict::new())
            }
        }
    }

    #[zbus(property, name = "AvailableSourceTypes")]
    fn available_source_types(&self) -> u32 {
        self.0.types.0
    }

    #[zbus(property, name = "AvailableCursorModes")]
    fn available_cursor_modes(&self) -> u32 {
        self.0.types.1
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        5
    }
}

/// What a host window's cast answers Start with: its stream.
fn cast_results(node: u32, width: u32, height: u32) -> Vardict {
    let mut props = Vardict::new();
    props.insert("source_type".into(), OwnedValue::from(SOURCE_WINDOW));
    let size = (i32::try_from(width).unwrap_or(i32::MAX), i32::try_from(height).unwrap_or(i32::MAX));
    if let Ok(size) = OwnedValue::try_from(Value::from(size)) {
        props.insert("size".into(), size);
    }
    let mut results = Vardict::new();
    if let Ok(streams) = OwnedValue::try_from(Value::from(vec![(node, props)])) {
        results.insert("streams".into(), streams);
    }
    results.insert("persist_mode".into(), OwnedValue::from(0u32));
    results
}

impl ScreenCast {
    /// The desktop's backend takes the session: created there with the
    /// same session handle, given the sources asked for, started with the
    /// same request handle. Its answer is the app's, and its session's end
    /// is ours.
    #[allow(clippy::too_many_arguments)]
    async fn to_desktop(
        &self,
        conn: &Connection,
        handle: &ObjectPath<'_>,
        session: &ObjectPath<'_>,
        app_id: &str,
        parent_window: &str,
        options: &Vardict,
        select: Vardict,
    ) -> (u32, Vardict) {
        let shared = &self.0;
        let Some(next) = shared.next.clone() else {
            end(shared, conn, session.as_str(), false).await;
            return (OTHER, Vardict::new());
        };
        if let Some(s) = shared.sessions.lock().unwrap_or_else(|e| e.into_inner()).get_mut(session.as_str()) {
            s.state = State::Desktop;
        }
        let path = |suffix: &str| format!("{handle}_{suffix}");
        let (create, chosen) = (path("create"), path("select"));
        let none = Vardict::new();
        let (r, _) = call(conn, &next, PATH, SCREENCAST, "CreateSession", &(o(&create), session, app_id, &none)).await;
        if r != OK {
            end(shared, conn, session.as_str(), false).await;
            return (r, Vardict::new());
        }
        relay_closed(shared.clone(), conn.clone(), next.clone(), session.to_string());
        let (r, _) = call(conn, &next, PATH, SCREENCAST, "SelectSources", &(o(&chosen), session, app_id, &select)).await;
        if r != OK {
            end(shared, conn, session.as_str(), false).await;
            return (r, Vardict::new());
        }
        call(conn, &next, PATH, SCREENCAST, "Start", &(handle, session, app_id, parent_window, options)).await
    }
}

/// A path built here (a request handle with a suffix) as an object path.
fn o(path: &str) -> ObjectPath<'_> {
    ObjectPath::try_from(path).unwrap_or_else(|_| ObjectPath::from_static_str_unchecked("/"))
}

/// The desktop backend's session closing closes ours.
fn relay_closed(shared: Arc<Shared>, conn: Connection, next: String, path: String) {
    tokio::spawn(async move {
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(next.as_str())
            .and_then(|b| b.path(path.as_str()))
            .and_then(|b| b.interface(SESSION))
            .and_then(|b| b.member("Closed"))
            .map(|b| b.build());
        let Ok(rule) = rule else { return };
        let Ok(mut signals) = zbus::MessageStream::for_match_rule(rule, &conn, Some(1)).await else { return };
        if signals.next().await.is_some() {
            end(&shared, &conn, &path, true).await;
        }
    });
}

pub(crate) struct Screenshot(pub(crate) Arc<Shared>);

#[interface(name = "org.freedesktop.impl.portal.Screenshot")]
impl Screenshot {
    /// A host window's picture as a PNG in the runtime directory, or the
    /// desktop backend's screenshot.
    #[zbus(out_args("response", "results"))]
    async fn screenshot(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(object_server)] server: &ObjectServer,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        options: Vardict,
    ) -> (u32, Vardict) {
        let shared = &self.0;
        let why = "Takes a screenshot".to_string();
        let picked = requested(server, shared, &handle, async |cancel| pick(shared, &app_id, why, cancel).await).await;
        match picked {
            Picked::Window { conn: ap, stream, width, height, pixels } => {
                drop((ap, stream));
                match self.save(width, height, &pixels) {
                    Ok(uri) => {
                        info!(app_id, %uri, "a host window's screenshot");
                        (OK, HashMap::from([("uri".to_string(), OwnedValue::from(zbus::zvariant::Str::from(uri)))]))
                    }
                    Err(e) => {
                        warn!(error = %e, "couldn't save the screenshot");
                        (OTHER, Vardict::new())
                    }
                }
            }
            Picked::Desktop(why) => {
                info!(app_id, %why, "the desktop's backend takes the screenshot");
                let Some(next) = &shared.next else { return (OTHER, Vardict::new()) };
                call(conn, next, PATH, SCREENSHOT, "Screenshot", &(&handle, &app_id, &parent_window, &options)).await
            }
            Picked::Refused(why) => {
                info!(app_id, %why, "no screenshot");
                (CANCELLED, Vardict::new())
            }
        }
    }

    /// Colours are picked on the desktop: its backend's.
    #[zbus(out_args("response", "results"))]
    async fn pick_color(
        &self,
        #[zbus(connection)] conn: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        options: Vardict,
    ) -> (u32, Vardict) {
        let Some(next) = &self.0.next else { return (OTHER, Vardict::new()) };
        call(conn, next, PATH, SCREENSHOT, "PickColor", &(&handle, &app_id, &parent_window, &options)).await
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        2
    }
}

impl Screenshot {
    /// Writes a picture as `shot-N.png` in the runtime directory's
    /// `xdg-desktop-portal-waymore` (the user's alone), keeping the last
    /// SHOTS: its `file://` URI.
    fn save(&self, width: u32, height: u32, bgrx: &[u8]) -> Result<String, String> {
        use std::os::unix::fs::DirBuilderExt;
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR isn't set")?;
        let dir = PathBuf::from(runtime).join("xdg-desktop-portal-waymore");
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).map_err(|e| e.to_string())?;
        let n = self.0.serial.fetch_add(1, Ordering::Relaxed) + 1;
        let file = dir.join(format!("shot-{n}.png"));
        std::fs::write(&file, capture::png(width, height, bgrx)?).map_err(|e| e.to_string())?;
        let mut shots = self.0.shots.lock().unwrap_or_else(|e| e.into_inner());
        shots.push_back(file.clone());
        while shots.len() > SHOTS {
            if let Some(old) = shots.pop_front() {
                let _ = std::fs::remove_file(old);
            }
        }
        Ok(format!("file://{}", file.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::StructureBuilder;

    #[test]
    fn the_desktop_backends_restore_data_goes_back_to_it() {
        let restore = |vendor: &str| {
            let s = StructureBuilder::new().add_field(vendor.to_string()).add_field(1u32).append_field(Value::from(0u32)).build().unwrap();
            HashMap::from([("restore_data".to_string(), OwnedValue::try_from(Value::from(s)).unwrap())])
        };
        assert!(restores_elsewhere(&restore("hyprland")));
        assert!(!restores_elsewhere(&restore("waymore")));
        assert!(!restores_elsewhere(&Vardict::new()));
    }

    #[test]
    fn the_host_adds_windows_to_what_the_desktop_offers() {
        assert_eq!(offered(None), (SOURCE_WINDOW, CURSOR_HIDDEN));
        assert_eq!(offered(Some((1 | 4, 2))), (1 | 2 | 4, 1 | 2));
    }
}

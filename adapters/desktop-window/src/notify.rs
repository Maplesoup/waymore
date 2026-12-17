//! Apps' notifications (VP draft 23) shown by the desktop's own notification
//! service (`org.freedesktop.Notifications` on the session bus: mako, dunst,
//! GNOME Shell, KDE), so they look and read like the desktop's: its screen
//! reader announces them. Clicking one (its default action) or dismissing it
//! goes back to the session; one that merely expires stays up at the host.
//! Without a notification service they wait at the host.
//!
//! The viewer's own alerts (a window's work waiting on the user, done or
//! failed while another window has the keys; VP draft 24) go the same way,
//! one per window, each replacing the last; clicking one focuses its window,
//! with the service's activation token when it gives one.
//!
//! On Windows they're toasts (`windows_notify.rs`).

// Off Linux the service's bookkeeping goes unused.
#![cfg_attr(not(all(unix, not(target_vendor = "apple"))), allow(dead_code))]

#[cfg(all(unix, not(target_vendor = "apple")))]
use futures_util::StreamExt;
use pw_proto::vp::WindowId;
use pw_viewer_sdk::{Notification, UiEvent, status::Alert};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

/// Notifications this device tracks at once; past it the oldest's answer
/// isn't reported (it stays up at the host until its app closes it).
pub(crate) const TRACKED: usize = 256;

/// Why the service closed one (the spec's reasons).
const EXPIRED: u32 = 1;
const DISMISSED: u32 = 2;

pub(crate) enum Command {
    Show(Notification),
    Withdraw(u64),
    /// A window's status alert; `activate` focuses it (given the service's token).
    Alert {
        window: WindowId,
        app_id: String,
        alert: Alert,
        activate: Activate,
    },
    /// Take the window's alert down (it went, or needs nothing of the user now).
    AlertGone(WindowId),
}

/// Focuses an alert's window, with the notification service's activation token if any.
pub(crate) type Activate = Box<dyn Fn(Option<String>) + Send>;

/// Windows' alerts on the service, oldest first.
#[derive(Default)]
struct Alerts {
    /// Bound: TRACKED (the oldest is forgotten: its click does nothing).
    shown: Vec<(WindowId, u32, Activate)>,
}

impl Alerts {
    fn service(&self, window: WindowId) -> Option<u32> {
        self.shown.iter().find(|a| a.0 == window).map(|a| a.1)
    }
    fn insert(&mut self, window: WindowId, service: u32, activate: Activate) {
        self.shown.retain(|a| a.0 != window);
        if self.shown.len() >= TRACKED {
            drop(self.shown.remove(0));
        }
        self.shown.push((window, service, activate));
    }
    fn take_service(&mut self, service: u32) -> Option<Activate> {
        let i = self.shown.iter().position(|a| a.1 == service)?;
        Some(self.shown.remove(i).2)
    }
    fn take_window(&mut self, window: WindowId) -> Option<u32> {
        let i = self.shown.iter().position(|a| a.0 == window)?;
        Some(self.shown.remove(i).1)
    }
}

/// The handle the presenter posts to. Cheap to clone.
#[derive(Clone)]
pub struct Notifier {
    tx: UnboundedSender<Command>,
}

impl Notifier {
    /// A notifier, and the task that talks to the desktop's service: spawn
    /// it on a tokio runtime. Answers go to `ui`.
    pub fn new(ui: UnboundedSender<UiEvent>) -> (Notifier, impl Future<Output = ()> + Send) {
        let (tx, rx) = unbounded_channel();
        (Notifier { tx }, async move {
            if let Err(e) = run(rx, ui).await {
                tracing::warn!(error = %e, "no desktop notifications (org.freedesktop.Notifications)");
            }
        })
    }

    pub(crate) fn send(&self, command: Command) {
        let _ = self.tx.send(command);
    }
}

/// Host ids and the service's ids, oldest first.
#[derive(Default)]
struct Ids {
    /// Bound: TRACKED (the oldest is forgotten).
    pairs: Vec<(u64, u32)>,
}

impl Ids {
    fn service(&self, host: u64) -> Option<u32> {
        self.pairs.iter().find(|p| p.0 == host).map(|p| p.1)
    }
    fn insert(&mut self, host: u64, service: u32) {
        self.pairs.retain(|p| p.0 != host);
        if self.pairs.len() >= TRACKED {
            self.pairs.remove(0);
        }
        self.pairs.push((host, service));
    }
    /// Forgets the service's `id`, returning the host's.
    fn take_service(&mut self, service: u32) -> Option<u64> {
        let i = self.pairs.iter().position(|p| p.1 == service)?;
        Some(self.pairs.remove(i).0)
    }
    fn take_host(&mut self, host: u64) -> Option<u32> {
        let i = self.pairs.iter().position(|p| p.0 == host)?;
        Some(self.pairs.remove(i).1)
    }
}

/// A toast's XML (Windows' notifications): the summary, the body, and the
/// app's id as its attribution; critical ones stay up longer, low ones make
/// no sound. (Windows 11's `scenario="urgent"`, through do-not-disturb,
/// isn't asked for: older Windows may refuse the whole toast.)
#[cfg(any(windows, test))]
pub(crate) fn toast_xml(summary: &str, body: &str, app_id: &str, urgency: u32) -> String {
    fn escape(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                '\'' => out.push_str("&apos;"),
                // XML 1.0 has no other control characters.
                c if c.is_control() && !matches!(c, '\t' | '\n' | '\r') => {}
                c => out.push(c),
            }
        }
        out
    }
    let (duration, audio) = match urgency {
        0 => ("short", r#"<audio silent="true"/>"#),
        1 => ("short", ""),
        _ => ("long", ""),
    };
    format!(
        r#"<toast duration="{duration}"><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text><text placement="attribution">{}</text></binding></visual>{audio}</toast>"#,
        escape(summary),
        escape(body),
        escape(app_id),
    )
}

#[cfg(windows)]
async fn run(commands: UnboundedReceiver<Command>, ui: UnboundedSender<UiEvent>) -> windows::core::Result<()> {
    crate::windows_notify::run(commands, ui).await
}

/// No notification service here (yet): notifications wait at the host.
#[cfg(not(any(all(unix, not(target_vendor = "apple")), windows)))]
async fn run(_: UnboundedReceiver<Command>, _: UnboundedSender<UiEvent>) -> Result<(), &'static str> {
    Err("no notification service on this platform")
}

#[cfg(all(unix, not(target_vendor = "apple")))]
async fn run(mut commands: UnboundedReceiver<Command>, ui: UnboundedSender<UiEvent>) -> zbus::Result<()> {
    let conn = zbus::Connection::session().await?;
    let service = zbus::Proxy::new(&conn, SERVICE, PATH, SERVICE).await?;
    let mut invoked = service.receive_signal("ActionInvoked").await?;
    let mut closed = service.receive_signal("NotificationClosed").await?;
    // Spec 1.2: a token for focusing the window comes just before ActionInvoked.
    let mut tokens = service.receive_signal("ActivationToken").await?;
    let mut token: Option<(u32, String)> = None;
    let mut ids = Ids::default();
    let mut alerts = Alerts::default();
    loop {
        tokio::select! {
            command = commands.recv() => match command {
                None => return Ok(()),
                Some(Command::Show(n)) => {
                    let replaces = ids.service(n.id).unwrap_or(0);
                    let hints = std::collections::HashMap::from([("urgency", zbus::zvariant::Value::U8(n.urgency.min(2) as u8))]);
                    // Expires never: it stays until answered, as the host keeps it.
                    let args = (n.app_id.as_str(), replaces, "", n.summary.as_str(), n.body.as_str(), vec!["default", "Open"], hints, 0i32);
                    match service.call::<_, _, u32>("Notify", &args).await {
                        Ok(id) => ids.insert(n.id, id),
                        Err(e) => tracing::warn!(error = %e, "the desktop didn't show a notification"),
                    }
                }
                Some(Command::Withdraw(host)) => {
                    if let Some(id) = ids.take_host(host) {
                        let _: zbus::Result<()> = service.call("CloseNotification", &(id,)).await;
                    }
                }
                Some(Command::Alert { window, app_id, alert, activate }) => {
                    let replaces = alerts.service(window).unwrap_or(0);
                    let hints = std::collections::HashMap::from([("urgency", zbus::zvariant::Value::U8(alert.urgency.min(2) as u8))]);
                    let args = (app_id.as_str(), replaces, "", alert.summary.as_str(), alert.body.as_str(), vec!["default", "Show"], hints, -1i32);
                    match service.call::<_, _, u32>("Notify", &args).await {
                        Ok(id) => alerts.insert(window, id, activate),
                        Err(e) => tracing::warn!(error = %e, "the desktop didn't show an alert"),
                    }
                }
                Some(Command::AlertGone(window)) => {
                    if let Some(id) = alerts.take_window(window) {
                        let _: zbus::Result<()> = service.call("CloseNotification", &(id,)).await;
                    }
                }
            },
            Some(signal) = tokens.next() => {
                token = signal.body().deserialize::<(u32, String)>().ok();
            }
            Some(signal) = invoked.next() => {
                if let Ok((id, _action)) = signal.body().deserialize::<(u32, String)>() {
                    if let Some(notification) = ids.take_service(id) {
                        let _ = ui.send(UiEvent::NotificationAnswered { notification, activated: true });
                    } else if let Some(activate) = alerts.take_service(id) {
                        activate(token.take().filter(|t| t.0 == id).map(|t| t.1));
                    }
                }
            }
            Some(signal) = closed.next() => {
                if let Ok((id, reason)) = signal.body().deserialize::<(u32, u32)>() {
                    match reason {
                        // Expired: the host keeps it; it's no longer the desktop's.
                        EXPIRED => {
                            ids.take_service(id);
                            alerts.take_service(id);
                        }
                        DISMISSED => {
                            if let Some(notification) = ids.take_service(id) {
                                let _ = ui.send(UiEvent::NotificationAnswered { notification, activated: false });
                            }
                            alerts.take_service(id);
                        }
                        // Closed by us (withdrawn), or undefined: nothing to say.
                        _ => {
                            ids.take_service(id);
                            alerts.take_service(id);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_toast_says_what_the_app_said_escaped() {
        let xml = super::toast_xml("Build <done> & \"ok\"", "it's\u{7} fine", "org.example.Make", 1);
        assert!(xml.contains("<text>Build &lt;done&gt; &amp; &quot;ok&quot;</text><text>it&apos;s fine</text>"), "{xml}");
        assert!(xml.contains(r#"<text placement="attribution">org.example.Make</text>"#));
        assert!(xml.starts_with(r#"<toast duration="short">"#));
        assert!(super::toast_xml("a", "b", "c", 0).contains(r#"<audio silent="true"/>"#));
        assert!(super::toast_xml("a", "b", "c", 2).starts_with(r#"<toast duration="long">"#));
    }

    #[test]
    fn ids_pair_host_and_service_and_forget_the_oldest_past_the_limit() {
        let mut ids = super::Ids::default();
        ids.insert(1, 10);
        ids.insert(1, 11);
        assert_eq!(ids.service(1), Some(11), "replaced");
        assert_eq!(ids.take_service(11), Some(1));
        assert_eq!(ids.take_service(11), None, "answered once");
        for i in 0..=super::TRACKED as u64 {
            ids.insert(i, i as u32);
        }
        assert_eq!(ids.service(0), None, "the oldest went");
        assert_eq!(ids.pairs.len(), super::TRACKED);
    }
}

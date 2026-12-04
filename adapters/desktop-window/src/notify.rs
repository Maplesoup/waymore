//! Apps' notifications (VP draft 23) shown by the desktop's own notification
//! service (`org.freedesktop.Notifications` on the session bus: mako, dunst,
//! GNOME Shell, KDE), so they look and read like the desktop's: its screen
//! reader announces them. Clicking one (its default action) or dismissing it
//! goes back to the session; one that merely expires stays up at the host.
//! Without a notification service they wait at the host.

use futures_util::StreamExt;
use pw_viewer_sdk::{Notification, UiEvent};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

/// Notifications this device tracks at once; past it the oldest's answer
/// isn't reported (it stays up at the host until its app closes it).
const TRACKED: usize = 256;

/// Why the service closed one (the spec's reasons).
const EXPIRED: u32 = 1;
const DISMISSED: u32 = 2;

pub(crate) enum Command {
    Show(Notification),
    Withdraw(u64),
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

async fn run(mut commands: UnboundedReceiver<Command>, ui: UnboundedSender<UiEvent>) -> zbus::Result<()> {
    let conn = zbus::Connection::session().await?;
    let service = zbus::Proxy::new(&conn, SERVICE, PATH, SERVICE).await?;
    let mut invoked = service.receive_signal("ActionInvoked").await?;
    let mut closed = service.receive_signal("NotificationClosed").await?;
    let mut ids = Ids::default();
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
            },
            Some(signal) = invoked.next() => {
                if let Ok((id, _action)) = signal.body().deserialize::<(u32, String)>()
                    && let Some(notification) = ids.take_service(id)
                {
                    let _ = ui.send(UiEvent::NotificationAnswered { notification, activated: true });
                }
            }
            Some(signal) = closed.next() => {
                if let Ok((id, reason)) = signal.body().deserialize::<(u32, u32)>() {
                    match reason {
                        // Expired: the host keeps it; it's no longer the desktop's.
                        EXPIRED => {
                            ids.take_service(id);
                        }
                        DISMISSED => {
                            if let Some(notification) = ids.take_service(id) {
                                let _ = ui.send(UiEvent::NotificationAnswered { notification, activated: false });
                            }
                        }
                        // Closed by us (withdrawn), or undefined: nothing to say.
                        _ => {
                            ids.take_service(id);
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

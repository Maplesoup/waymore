//! Apps' notifications and windows' alerts as Windows' own (toasts), so
//! they look and read like the desktop's: Narrator and NVDA read them, and
//! they wait in the notification centre. Clicking one (its body) or
//! dismissing it goes back to the session, as with the freedesktop service
//! (`notify.rs`); one that times out into the notification centre stays up
//! at the host.
//!
//! An unpackaged program's toasts show only under an app id Windows knows:
//! the viewer registers its own (`HKCU\Software\Classes\AppUserModelId`,
//! with the name toasts show, as the Windows App SDK does) the first time.
//! Its clicks and dismissals come as the toasts' own events while the
//! viewer runs, from the banner or the notification centre. A toast
//! dismissed, withdrawn or replaced leaves the centre too (Windows keeps a
//! banner closed with its X there). What's left there from an earlier run
//! is cleared at start, since its clicks would reach nothing: the host
//! shows what's still up on the driving viewer again.

use pw_proto::vp::WindowId;
use pw_viewer_sdk::UiEvent;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{
    ToastDismissalReason, ToastDismissedEventArgs, ToastNotification, ToastNotificationManager, ToastNotifier,
};
use windows::core::{HSTRING, IInspectable};

use crate::notify::{Activate, Command, TRACKED, toast_xml};

/// The viewer's app id, and the name its toasts carry.
const APP_ID: &str = "Waymore.Viewer";
const DISPLAY_NAME: &str = "Waymore";
/// Every toast's group: its tag says which it is.
const GROUP: &str = "session";

/// Which toast an event is about.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Key {
    Notification(u64),
    Alert(WindowId),
}

impl Key {
    fn tag(self) -> HSTRING {
        match self {
            Key::Notification(id) => format!("n{id}").into(),
            Key::Alert(window) => format!("a{window}").into(),
        }
    }
}

/// Takes a toast off the screen and out of the notification centre.
/// (The history is fetched each time: it isn't `Send`, so it can't be
/// kept across the notifier's awaits.)
fn remove(notifier: &ToastNotifier, key: Key, toast: &ToastNotification) {
    let _ = notifier.Hide(toast);
    if let Ok(history) = ToastNotificationManager::History() {
        let _ = history.RemoveGroupedTagWithId(&key.tag(), &HSTRING::from(GROUP), &HSTRING::from(APP_ID));
    }
}

enum Answer {
    Activated(Key),
    Dismissed(Key, ToastDismissalReason),
}

/// Toasts up, oldest first.
#[derive(Default)]
struct Shown {
    /// Bound: TRACKED (the oldest is forgotten: its answer isn't reported).
    toasts: Vec<(Key, ToastNotification, Option<Activate>)>,
}

impl Shown {
    fn insert(&mut self, key: Key, toast: ToastNotification, activate: Option<Activate>) -> Option<ToastNotification> {
        let old = self.take(key).map(|(t, _)| t);
        if self.toasts.len() >= TRACKED {
            self.toasts.remove(0);
        }
        self.toasts.push((key, toast, activate));
        old
    }
    fn take(&mut self, key: Key) -> Option<(ToastNotification, Option<Activate>)> {
        let i = self.toasts.iter().position(|t| t.0 == key)?;
        let (_, toast, activate) = self.toasts.remove(i);
        Some((toast, activate))
    }
    /// Whether `toast` is still the one up for `key` (a replaced one's
    /// events are stale).
    fn current(&self, key: Key, toast: &ToastNotification) -> bool {
        self.toasts.iter().any(|t| t.0 == key && &t.1 == toast)
    }
}

/// Registers the viewer's app id, so Windows shows its toasts.
fn register() -> windows::core::Result<()> {
    let key = windows_registry::CURRENT_USER.create(format!(r"Software\Classes\AppUserModelId\{APP_ID}"))?;
    key.set_string("DisplayName", DISPLAY_NAME)
}

fn toast(xml: &str, key: Key, answers: &UnboundedSender<(Answer, ToastNotification)>) -> windows::core::Result<ToastNotification> {
    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(xml))?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    toast.SetTag(&key.tag())?;
    toast.SetGroup(&HSTRING::from(GROUP))?;
    let tx = answers.clone();
    toast.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(move |t, _| {
        if let Some(t) = t.as_ref() {
            let _ = tx.send((Answer::Activated(key), t.clone()));
        }
        Ok(())
    }))?;
    let tx = answers.clone();
    toast.Dismissed(&TypedEventHandler::<ToastNotification, ToastDismissedEventArgs>::new(move |t, args| {
        if let (Some(t), Some(args)) = (t.as_ref(), args.as_ref()) {
            let _ = tx.send((Answer::Dismissed(key, args.Reason()?), t.clone()));
        }
        Ok(())
    }))?;
    Ok(toast)
}

pub(crate) async fn run(mut commands: UnboundedReceiver<Command>, ui: UnboundedSender<UiEvent>) -> windows::core::Result<()> {
    register()?;
    let notifier: ToastNotifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?;
    if let Ok(history) = ToastNotificationManager::History() {
        let _ = history.ClearWithId(&HSTRING::from(APP_ID));
    }
    let (answers, mut answered) = unbounded_channel();
    let mut shown = Shown::default();
    let show = |shown: &mut Shown, key, xml: String, activate| -> windows::core::Result<()> {
        let toast = toast(&xml, key, &answers)?;
        // A replaced toast goes (its tag is the new one's, so the centre
        // keeps only the new); its dismissal, hidden by us, says nothing.
        if let Some(old) = shown.insert(key, toast.clone(), activate) {
            let _ = notifier.Hide(&old);
        }
        notifier.Show(&toast)
    };
    loop {
        tokio::select! {
            command = commands.recv() => match command {
                None => return Ok(()),
                Some(Command::Show(n)) => {
                    let xml = toast_xml(&n.summary, &n.body, &n.app_id, n.urgency);
                    if let Err(e) = show(&mut shown, Key::Notification(n.id), xml, None) {
                        tracing::warn!(error = %e, "Windows didn't show a notification");
                    }
                }
                Some(Command::Withdraw(host)) => {
                    if let Some((toast, _)) = shown.take(Key::Notification(host)) {
                        remove(&notifier, Key::Notification(host), &toast);
                    }
                }
                Some(Command::Alert { window, app_id, alert, activate }) => {
                    let xml = toast_xml(&alert.summary, &alert.body, &app_id, alert.urgency);
                    if let Err(e) = show(&mut shown, Key::Alert(window), xml, Some(activate)) {
                        tracing::warn!(error = %e, "Windows didn't show an alert");
                    }
                }
                Some(Command::AlertGone(window)) => {
                    if let Some((toast, _)) = shown.take(Key::Alert(window)) {
                        remove(&notifier, Key::Alert(window), &toast);
                    }
                }
            },
            Some((answer, toast)) = answered.recv() => {
                let key = match answer {
                    Answer::Activated(key) | Answer::Dismissed(key, _) => key,
                };
                if !shown.current(key, &toast) {
                    continue;
                }
                match answer {
                    Answer::Activated(_) => match shown.take(key) {
                        Some((_, Some(activate))) => activate(None),
                        Some((_, None)) => {
                            if let Key::Notification(notification) = key {
                                let _ = ui.send(UiEvent::NotificationAnswered { notification, activated: true });
                            }
                        }
                        None => {}
                    },
                    Answer::Dismissed(_, reason) if reason == ToastDismissalReason::UserCanceled => {
                        // Out of the centre, where Windows put it.
                        remove(&notifier, key, &toast);
                        shown.take(key);
                        if let Key::Notification(notification) = key {
                            let _ = ui.send(UiEvent::NotificationAnswered { notification, activated: false });
                        }
                    }
                    // Timed out into the notification centre: the host keeps
                    // it, and its click there still answers while we run.
                    Answer::Dismissed(..) => {}
                }
            }
        }
    }
}

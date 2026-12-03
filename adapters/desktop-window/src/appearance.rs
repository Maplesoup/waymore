//! The desktop's light or dark preference, for a session whose theme follows
//! the device (VP draft 16): read from the XDG desktop portal's settings
//! (`org.freedesktop.appearance` `color-scheme`: 1 dark, 2 light, 0 no
//! preference) and followed as it changes. Without a portal, nothing is said.

use futures_util::StreamExt;
use pw_viewer_sdk::UiEvent;
use tokio::sync::mpsc::UnboundedSender;
use zbus::zvariant::{OwnedValue, Value};

const NAMESPACE: &str = "org.freedesktop.appearance";
const KEY: &str = "color-scheme";

/// Tells `ui` the desktop's preference now and whenever it changes. Runs
/// until the session bus or the portal goes away.
pub async fn watch(ui: UnboundedSender<UiEvent>) {
    if let Err(e) = run(&ui).await {
        tracing::debug!(error = %e, "no desktop appearance (settings portal)");
    }
}

async fn run(ui: &UnboundedSender<UiEvent>) -> zbus::Result<()> {
    let conn = zbus::Connection::session().await?;
    let settings =
        zbus::Proxy::new(&conn, "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop", "org.freedesktop.portal.Settings")
            .await?;
    // Subscribe before reading, so a change in between isn't missed.
    let mut changes = settings.receive_signal("SettingChanged").await?;
    let now: zbus::Result<OwnedValue> = match settings.call("ReadOne", &(NAMESPACE, KEY)).await {
        Ok(v) => Ok(v),
        // Portals before version 2 have only Read (the value wrapped once more).
        Err(_) => settings.call("Read", &(NAMESPACE, KEY)).await,
    };
    if let Some(dark) = now.ok().and_then(|v| dark(&v)) {
        tracing::info!(dark, "the desktop's appearance");
        let _ = ui.send(UiEvent::Appearance { dark });
    }
    while let Some(signal) = changes.next().await {
        let Ok((namespace, key, value)) = signal.body().deserialize::<(String, String, OwnedValue)>() else { continue };
        if namespace == NAMESPACE
            && key == KEY
            && let Some(dark) = dark(&value)
        {
            tracing::info!(dark, "the desktop's appearance changed");
            if ui.send(UiEvent::Appearance { dark }).is_err() {
                break;
            }
        }
    }
    Ok(())
}

/// The preference in a portal value (variants unwrapped): Some(true) dark,
/// Some(false) light, None no preference.
fn dark(value: &Value<'_>) -> Option<bool> {
    match value {
        Value::Value(inner) => dark(inner),
        Value::U32(1) => Some(true),
        Value::U32(2) => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_values_mean_dark_light_or_nothing() {
        assert_eq!(dark(&Value::U32(1)), Some(true));
        assert_eq!(dark(&Value::U32(2)), Some(false));
        assert_eq!(dark(&Value::U32(0)), None, "no preference");
        assert_eq!(dark(&Value::Value(Box::new(Value::Value(Box::new(Value::U32(1)))))), Some(true), "Read wraps it");
        assert_eq!(dark(&Value::Bool(true)), None);
    }
}

#[cfg(test)]
mod on_this_desktop {
    /// Reads (only) this desktop's preference: run by hand with `--ignored`.
    #[test]
    #[ignore]
    fn reads_the_desktops_appearance() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let got = runtime.block_on(async {
            tokio::spawn(super::watch(tx));
            tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv()).await
        });
        eprintln!("the desktop's appearance: {got:?}");
    }
}

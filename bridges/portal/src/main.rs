//! xdg-desktop-portal-waymore: a portal backend for apps outside the host
//! (the plan's migration path, item 3). An app running directly on the
//! desktop (OBS, a browser, a call) that shares its screen or takes a
//! screenshot through the desktop's xdg-desktop-portal is offered the
//! host's windows in the host's prompt, captured directly: no guest-viewer
//! hop, and they can be shared while hidden. The prompt also offers
//! "something on the desktop", which hands the request to the desktop's own
//! backend, as does everything this backend doesn't serve. Opt in through
//! portals.conf (see `bridges/portal/README.md`); remove the lines to go
//! back.
//!
//! A legacy wrapper, so a bridge (decision 3): an AP client through libap,
//! with D-Bus and PipeWire, and nothing of it in the host.

mod capture;
mod pipewire;
mod portal;

use std::{path::PathBuf, sync::Arc, time::Duration};

use clap::Parser;
use tracing::{info, warn};

#[derive(Parser)]
#[command(name = "xdg-desktop-portal-waymore", about = "A portal backend offering the waymore session's windows to apps outside it")]
struct Args {
    /// The desktop's own backend, which gets what isn't the host's:
    /// "hyprland" for org.freedesktop.impl.portal.desktop.hyprland. By
    /// default the first of XDG_CURRENT_DESKTOP, lowercased.
    #[arg(long)]
    next: Option<String>,
    /// The host's socket (by default libap's: POST_WAYLAND_SOCKET, else the
    /// runtime directory's).
    #[arg(long)]
    socket: Option<PathBuf>,
}

/// The desktop backend's bus name: `--next`, else the current desktop's
/// (never this backend's own).
fn next_backend(next: Option<String>, current_desktop: Option<String>) -> Option<String> {
    let name = next.or_else(|| current_desktop.and_then(|d| d.split(':').next().map(str::to_lowercase)))?;
    let name = name.trim();
    (!name.is_empty() && name != "waymore").then(|| format!("org.freedesktop.impl.portal.desktop.{name}"))
}

/// The desktop backend's ScreenCast source types and cursor modes, if it
/// answers (starting it, if it's activatable).
async fn desktop_types(conn: &zbus::Connection, next: &str) -> Option<(u32, u32)> {
    let get = |property: &'static str| async move {
        let reply = conn
            .call_method(
                Some(next),
                portal::PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.freedesktop.impl.portal.ScreenCast", property),
            )
            .await
            .ok()?;
        let value: zbus::zvariant::OwnedValue = reply.body().deserialize().ok()?;
        u32::try_from(value).ok()
    };
    let both = async { Some((get("AvailableSourceTypes").await?, get("AvailableCursorModes").await?)) };
    tokio::time::timeout(Duration::from_secs(3), both).await.ok().flatten()
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();
    let args = Args::parse();
    let next = next_backend(args.next, std::env::var("XDG_CURRENT_DESKTOP").ok());
    let pw = match pipewire::Pw::start() {
        Ok(pw) => Some(pw),
        Err(e) => {
            warn!(error = %e, "no PipeWire: host windows can't be cast (screenshots still can)");
            None
        }
    };
    let conn = zbus::connection::Builder::session()?.build().await?;
    let types = portal::offered(match &next {
        Some(next) => desktop_types(&conn, next).await,
        None => None,
    });
    let shared = Arc::new(portal::Shared::new(next.clone(), args.socket, pw, types));
    conn.object_server().at(portal::PATH, portal::ScreenCast(shared.clone())).await?;
    conn.object_server().at(portal::PATH, portal::Screenshot(shared)).await?;
    conn.request_name(portal::NAME).await?;
    info!(next = next.as_deref().unwrap_or("none"), source_types = types.0, "serving");
    std::future::pending::<()>().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_backend_is_asked_for_or_the_current_desktops() {
        let name = |s: &str| Some(format!("org.freedesktop.impl.portal.desktop.{s}"));
        assert_eq!(next_backend(Some("gnome".into()), Some("Hyprland".into())), name("gnome"));
        assert_eq!(next_backend(None, Some("Hyprland".into())), name("hyprland"));
        assert_eq!(next_backend(None, Some("sway:wlroots".into())), name("sway"));
        assert_eq!(next_backend(None, None), None);
        assert_eq!(next_backend(Some("waymore".into()), None), None, "never itself");
    }
}

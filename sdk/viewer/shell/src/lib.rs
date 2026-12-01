//! The viewer SDK's shell: runs the core on tokio between a host connection
//! (any adapter that delivers [`vp::HostMessage`]s and takes
//! [`vp::ViewerMessage`]s) and a platform's [`Presenter`] and UI events.
//! No decisions here.

use pw_frame::Decompressor;
use pw_proto::vp;
use pw_viewer_sdk::{Effect, Presenter, UiEvent, Viewer, ViewerError};
use tokio::sync::mpsc;

#[derive(Debug, thiserror::Error)]
pub enum ShellError {
    #[error(transparent)]
    Protocol(#[from] ViewerError),
    #[error("the connection to the host closed")]
    Disconnected,
}

/// Runs until the host connection closes (an error) or the UI goes away (Ok).
pub async fn run<D, P>(
    mut viewer: Viewer<D>,
    name: &str,
    mut incoming: mpsc::UnboundedReceiver<vp::HostMessage>,
    outgoing: mpsc::UnboundedSender<vp::ViewerMessage>,
    mut ui: mpsc::UnboundedReceiver<UiEvent>,
    mut presenter: P,
) -> Result<(), ShellError>
where
    D: Decompressor,
    P: Presenter,
{
    let send = |msg| outgoing.send(msg).map_err(|_| ShellError::Disconnected);
    send(viewer.hello(name))?;
    loop {
        tokio::select! {
            msg = incoming.recv() => {
                let msg = msg.ok_or(ShellError::Disconnected)?;
                let effects = tokio::task::block_in_place(|| viewer.handle(msg))?;
                for effect in effects {
                    match effect {
                        Effect::Send(msg) => send(msg)?,
                        Effect::Welcomed => tracing::info!("attached"),
                        Effect::WindowAdded(id) => if let Some(w) = viewer.window(id) { presenter.window_added(w) },
                        Effect::WindowRemoved(id) => presenter.window_removed(id),
                        Effect::TitleChanged(id) => if let Some(w) = viewer.window(id) { presenter.title_changed(w) },
                        Effect::Present(id) => if let Some(w) = viewer.window(id) { presenter.present(w) },
                        Effect::A11yChanged { window, update, .. } => if let Some(w) = viewer.window(window) { presenter.accessibility_changed(w, &update) },
                    }
                }
            }
            event = ui.recv() => {
                let Some(event) = event else { return Ok(()) };
                send(match event {
                    UiEvent::Input { window, event } => viewer.input(window, event),
                    UiEvent::Resize { window, width, height } => viewer.resize(window, width, height),
                    UiEvent::Close { window } => viewer.close(window),
                    UiEvent::A11yAction { window, action } => viewer.a11y_action(window, action),
                    UiEvent::ScreenReader { active } => viewer.screen_reader(active),
                })?;
            }
        }
    }
}

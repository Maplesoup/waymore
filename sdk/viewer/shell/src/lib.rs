//! The viewer SDK's shell: runs the core on tokio between a host connection
//! (any adapter that delivers [`vp::HostMessage`]s and datagrams and takes
//! [`vp::ViewerMessage`]s) and a platform's [`Presenter`], [`Speaker`] and UI
//! events. No decisions here.

use pw_frame::{Decompressor, VideoCodec};
use pw_proto::vp;
use pw_viewer_sdk::{Effect, Presenter, Speaker, UiEvent, Viewer, ViewerError};
use tokio::sync::mpsc;

#[derive(Debug, thiserror::Error)]
pub enum ShellError {
    #[error(transparent)]
    Protocol(#[from] ViewerError),
    #[error("the connection to the host closed")]
    Disconnected,
}

/// A host connection as channels (filled by a transport adapter).
pub struct HostChannels {
    pub incoming: mpsc::UnboundedReceiver<vp::HostMessage>,
    pub datagrams: mpsc::UnboundedReceiver<vp::HostDatagram>,
    pub outgoing: mpsc::UnboundedSender<vp::ViewerMessage>,
    /// The transport's shared pictures (VP draft 32), if it carries memory
    /// (the local socket's); None over the network.
    pub shared: Option<Box<dyn pw_viewer_sdk::SharedSlots>>,
}

/// Stays attached: runs on each connection `connect` makes, and when one
/// drops, keeps the windows on screen and connects again (after
/// [`pw_viewer_sdk::reconnect_delay`]), until the UI goes away (Ok) or the
/// host breaks the protocol (an error). Input while disconnected is dropped.
pub async fn run_reconnecting<D, V, P, S, C, F, E>(
    mut viewer: Viewer<D, V>,
    name: &str,
    mut connect: C,
    mut ui: mpsc::UnboundedReceiver<UiEvent>,
    mut presenter: P,
    mut speaker: S,
) -> Result<(), ShellError>
where
    D: Decompressor,
    V: VideoCodec,
    P: Presenter,
    S: Speaker,
    C: FnMut() -> F,
    F: std::future::Future<Output = Result<HostChannels, E>>,
    E: std::fmt::Display,
{
    let mut attempt = 0;
    loop {
        match connect().await {
            Ok(host) => {
                if attempt > 0 {
                    tracing::info!(attempt, "reconnected");
                }
                attempt = 0;
                match run(&mut viewer, name, host, &mut ui, &mut presenter, &mut speaker).await {
                    Err(ShellError::Disconnected) => {
                        tracing::warn!("the connection to the host dropped; reconnecting");
                        viewer.reattaching();
                        // The next host asks for the microphone again if it wants it.
                        speaker.microphone(false, &[]);
                        presenter.microphone_in_use(&[]);
                        continue;
                    }
                    other => return other,
                }
            }
            Err(e) => {
                let delay = pw_viewer_sdk::reconnect_delay(attempt);
                tracing::warn!(error = %e, ?delay, "can't reach the host; trying again");
                attempt += 1;
                // Meanwhile the UI goes on: input is dropped, a closed UI ends it.
                let wait = tokio::time::sleep(delay);
                tokio::pin!(wait);
                loop {
                    tokio::select! {
                        () = &mut wait => break,
                        event = ui.recv() => if event.is_none() { return Ok(()) },
                    }
                }
            }
        }
    }
}

/// Runs one connection until it closes (an error) or the UI goes away (Ok).
pub async fn run<D, V, P, S>(
    viewer: &mut Viewer<D, V>,
    name: &str,
    host: HostChannels,
    ui: &mut mpsc::UnboundedReceiver<UiEvent>,
    presenter: &mut P,
    speaker: &mut S,
) -> Result<(), ShellError>
where
    D: Decompressor,
    V: VideoCodec,
    P: Presenter,
    S: Speaker,
{
    let HostChannels { mut incoming, mut datagrams, outgoing, shared } = host;
    let send = |msg| outgoing.send(msg).map_err(|_| ShellError::Disconnected);
    viewer.set_shared_slots(shared);
    for msg in viewer.greeting(name) {
        send(msg)?;
    }
    // One list of effects, drained and reused for every message, and one of
    // the input aids' messages.
    let mut effects = Vec::new();
    let mut aided = Vec::new();
    // Visual alerts' flashes, kept to three a second (draft 36).
    let mut flashes = pw_viewer_sdk::visual::Flashes::default();
    // The input aids' clock: milliseconds since this connection began.
    let epoch = tokio::time::Instant::now();
    let now_ms = || epoch.elapsed().as_millis() as u64;
    loop {
        let aids_due = viewer.aids_deadline().map(|ms| epoch + std::time::Duration::from_millis(ms));
        tokio::select! {
            () = async {
                match aids_due {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                // What the user did first (select! picks among ready branches
                // at random): a key's release already waiting must stop its
                // repeat, not lose to it after a stall.
                if !ui.is_empty() {
                    continue;
                }
                viewer.aids_tick(now_ms(), &mut aided);
                if !aided.is_empty() {
                    tracing::debug!(messages = aided.len(), "input aids' tick (repeats, slow keys' acceptance, mouse keys)");
                }
                for msg in aided.drain(..) {
                    send(msg)?;
                }
            }
            msg = incoming.recv() => {
                let msg = msg.ok_or(ShellError::Disconnected)?;
                effects.clear();
                tokio::task::block_in_place(|| viewer.handle_into(msg, &mut effects))?;
                for effect in effects.drain(..) {
                    let effect_name = std::mem::discriminant(&effect);
                    match effect {
                        Effect::Send(msg) => send(msg)?,
                        Effect::Welcomed => tracing::info!("attached"),
                        Effect::WindowAdded(id) => if let Some(w) = viewer.window(id) { presenter.window_added(w) },
                        Effect::WindowRemoved(id) => presenter.window_removed(id),
                        Effect::TitleChanged(id) => if let Some(w) = viewer.window(id) { presenter.title_changed(w) },
                        Effect::Present(id) => if let Some(w) = viewer.window(id) { presenter.present(w) },
                        Effect::GpuBuffer { window, slot } => if let Some(w) = viewer.window(window) { presenter.gpu_buffer(w, slot) },
                        Effect::GpuBufferGone { window, slot } => presenter.gpu_buffer_gone(window, slot),
                                                Effect::A11yChanged { window, update, .. } => if let Some(w) = viewer.window(window) { presenter.accessibility_changed(w, &update) },
                        Effect::AudioStarted(start) => speaker.stream_started(&start),
                        Effect::AudioEnded(stream) => speaker.stream_ended(stream),
                        Effect::AudioRouting { listening } => speaker.listening(listening),
                        Effect::AudioPacket(packet) => speaker.packet(packet),
                        Effect::Microphone { on, apps } => {
                            tracing::info!(on, ?apps, "the session asks for the microphone");
                            speaker.microphone(on, &apps);
                            presenter.microphone_in_use(if on { &apps } else { &[] });
                            for w in viewer.windows() {
                                presenter.title_changed(w);
                            }
                        }
                        Effect::Notification(n) => presenter.notification(&n),
                        Effect::NotificationWithdrawn(id) => presenter.notification_withdrawn(id),
                        Effect::AppsInControl(apps) => {
                            presenter.apps_in_control(&apps);
                            // Presenters that mark titles mark them again.
                            for w in viewer.windows() {
                                presenter.title_changed(w);
                            }
                        }
                        Effect::WindowStatus { window, record, before } => if let Some(w) = viewer.window(window) { presenter.status_changed(w, &record, before.as_ref()) },
                        Effect::WindowChanged(id) => if let Some(w) = viewer.window(id) { presenter.window_changed(w) },
                        Effect::ShowMenu { window, menu, items, anchor } => match viewer.window(window) {
                            Some(w) => presenter.show_menu(w, menu, &items, anchor),
                            None => send(viewer.menu_choice(window, menu, 0))?,
                        },
                        Effect::WarpPointer { window, x, y } => if let Some(w) = viewer.window(window) { presenter.warp_pointer(w, x, y) },
                        Effect::FocusWindow(id) => if let Some(w) = viewer.window(id) { presenter.focus(w) },
                        Effect::DemandsAttention(id) => if let Some(w) = viewer.window(id) { presenter.demand_attention(w) },
                        Effect::Bell { window, audible, visual } => {
                            if audible {
                                presenter.bell(viewer.window(window));
                            }
                            if visual && flashes.flash(now_ms()) {
                                let shown = viewer.windows().filter(|w| w.id == window || (window == 0 && w.parent == 0));
                                for w in shown {
                                    presenter.flash(w);
                                }
                            }
                        }
                        Effect::LayoutChanged => {
                            let (record, authority) = viewer.layout();
                            presenter.layout_changed(record, authority);
                        }
                        Effect::SettingsChanged => {
                            presenter.settings_changed(viewer.accessibility_settings());
                            for w in viewer.windows() {
                                presenter.present(w);
                            }
                        }
                        Effect::ThemeChanged => tracing::debug!(?effect_name, "session record changed"),
                        // The device's clipboard is the presenter's (a presenter without one has nothing).
                        Effect::ClipboardOffered { selection, types } => presenter.clipboard_offered(selection, &types),
                        Effect::ClipboardRequest { request, selection, mime } => {
                            if !presenter.clipboard_request(request, selection, &mime) {
                                send(viewer.clipboard_data(request, None))?
                            }
                        }
                        Effect::ClipboardContents { request, data } => presenter.clipboard_contents(request, data.as_deref()),
                        // A presenter without drag and drop ends the session's drag at once.
                        Effect::DragStarted { window, types, actions, icon } => {
                            let started = viewer.window(window).is_some_and(|w| presenter.drag_started(w, &types, actions, icon.as_ref()));
                            if !started {
                                send(viewer.drag_done(0))?
                            }
                        }
                        Effect::DragStatus { window, accepted, action, finished } => presenter.drag_status(window, accepted, action, finished),
                        Effect::StateRequested { window, state, on } => {
                            if let Some(w) = viewer.window(window) {
                                presenter.state_requested(w, state, on);
                            }
                        }
                        Effect::ControlReply(reply) => tracing::info!(?reply, "control reply"),
                        Effect::AppIdChanged(id) => if let Some(w) = viewer.window(id) { presenter.app_id_changed(w) },
                        Effect::Cursor { window, cursor } => if let Some(w) = viewer.window(window) { presenter.cursor(w, &cursor) },
                        Effect::Repositioned(id) => if let Some(w) = viewer.window(id) { presenter.repositioned(w) },
                        Effect::Announce { window, text, assertive, system } => if let Some(w) = viewer.window(window) {
                            tracing::debug!(window, %text, assertive, system, "announcement");
                            if system { presenter.announce(w, &format!("System: {text}"), assertive) } else { presenter.announce(w, &text, assertive) }
                        },
                    }
                }
            }
            Some(datagram) = datagrams.recv() => {
                if let Some(Effect::AudioPacket(packet)) = viewer.datagram(datagram) {
                    speaker.packet(packet);
                }
            }
            event = ui.recv() => {
                let Some(event) = event else { return Ok(()) };
                // The take-back key while apps are in control: their control revoked.
                if let UiEvent::Input { event: ref input, .. } = event
                    && let Some(revocations) = viewer.take_back(input)
                {
                    for msg in revocations {
                        send(msg)?;
                    }
                    continue;
                }
                // Input goes through the settings' input aids (none, one or a few messages).
                if let UiEvent::Input { window, event: input } = event {
                    if let pw_proto::common::InputEvent::Key(key) = &input {
                        tracing::debug!(code = key.code, pressed = key.pressed, repeat = key.repeat, "key from the desktop");
                    }
                    // Predictive echo shows at once: redraw if it changed.
                    let predicted = |v: &Viewer<D, V>| v.window(window).map(|w| (w.text_prediction.clone(), w.scroll_prediction));
                    let before = predicted(viewer);
                    viewer.input_aided(now_ms(), window, input, &mut aided);
                    for msg in aided.drain(..) {
                        send(msg)?;
                    }
                    if predicted(viewer) != before && let Some(w) = viewer.window(window) {
                        presenter.present(w);
                    }
                    continue;
                }
                if let UiEvent::KeyRepeat { delay_ms, rate } = event {
                    viewer.platform_repeat(delay_ms, rate);
                    continue;
                }
                if let UiEvent::Shown { window, seq } = event {
                    if let Some(msg) = viewer.shown(window, seq) {
                        send(msg)?;
                    }
                    continue;
                }
                if let UiEvent::Microphone(data) = event {
                    if let Some(msg) = viewer.microphone(data) {
                        send(msg)?;
                    }
                    continue;
                }
                send(match event {
                    UiEvent::Microphone(_) | UiEvent::KeyRepeat { .. } => unreachable!("handled above"),
                    UiEvent::Input { .. } | UiEvent::Shown { .. } => unreachable!("handled above"),
                    UiEvent::NotificationAnswered { notification, activated } => viewer.notification_answered(notification, activated),
                    UiEvent::Resize { window, width, height, scale, states } => viewer.resize_scaled(window, width, height, scale, states),
                    UiEvent::Close { window } => viewer.close(window),
                    UiEvent::A11yAction { window, action } => viewer.a11y_action(window, action),
                                        UiEvent::ScreenReader { active } => viewer.screen_reader(active),
                    UiEvent::AudioPreference { always } => viewer.audio_preference(always),
                    UiEvent::MenuChoice { window, menu, item } => viewer.menu_choice(window, menu, item),
                    UiEvent::PopupPlaced { window, geometry } => viewer.popup_placed(window, geometry),
                    UiEvent::ConstraintChanged { window, active } => viewer.constraint_changed(window, active),
                    UiEvent::WindowShown { window, shown } => viewer.window_shown(window, shown),
                    UiEvent::Appearance { dark } => viewer.device_appearance(dark),
                    UiEvent::SetLayout(record) => viewer.set_layout(record),
                    UiEvent::ClipboardOffer { selection, types } => viewer.clipboard_offer(selection, types),
                    UiEvent::ClipboardData { request, data } => viewer.clipboard_data(request, data),
                    UiEvent::ClipboardRead { request, selection, mime } => viewer.clipboard_read(request, selection, mime),
                    UiEvent::DragOver { window, x, y, types, actions } => viewer.drag_over(window, x, y, types, actions),
                    UiEvent::DragLeave { window } => viewer.drag_leave(window),
                    UiEvent::Drop { window, x, y, action } => viewer.drop(window, x, y, action),
                    UiEvent::DragDone { action } => viewer.drag_done(action),
                })?;
            }
        }
    }
}

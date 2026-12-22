//! The viewer SDK's shell: runs the core between a host connection (any
//! adapter that delivers [`vp::HostMessage`]s and datagrams and takes
//! [`vp::ViewerMessage`]s) and a platform's [`Presenter`], [`Speaker`] and UI
//! events. No decisions here.
//!
//! [`Dispatch`] does the work for each event; [`run_on`] and
//! [`run_reconnecting_on`] run it on any event loop that gives them a
//! [`Runtime`] (a clock and timers), using only tokio's channels and
//! `select!`, which need no tokio runtime (the browser's viewer runs them on
//! the browser's). With the `runtime` feature (the default), [`run`] and
//! [`run_reconnecting`] run them on tokio's.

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

/// Sends a message to the host (failing once the connection has gone).
pub trait ToHost: FnMut(vp::ViewerMessage) -> Result<(), ShellError> {}
impl<F: FnMut(vp::ViewerMessage) -> Result<(), ShellError>> ToHost for F {}

/// The shell's work for each event, whatever runs it: the core's effects
/// carried out through the presenter, the speaker and the host, and the
/// UI's events turned into messages. Its lists are kept and reused.
#[derive(Default)]
pub struct Dispatch {
    effects: Vec<Effect>,
    aided: Vec<vp::ViewerMessage>,
    /// Visual alerts' flashes, kept to three a second (draft 36).
    flashes: pw_viewer_sdk::visual::Flashes,
    /// What the input aids held when the presenter was last told.
    held: pw_viewer_sdk::aids::Held,
}

impl Dispatch {
    /// A connection's first messages.
    pub fn greet<D: Decompressor, V: VideoCodec>(
        &mut self,
        viewer: &mut Viewer<D, V>,
        name: &str,
        send: &mut impl ToHost,
    ) -> Result<(), ShellError> {
        for msg in viewer.greeting(name) {
            send(msg)?;
        }
        Ok(())
    }

    /// The input aids' timers, at their deadline ([`Viewer::aids_deadline`]).
    pub fn aids_tick<D: Decompressor, V: VideoCodec, P: Presenter>(
        &mut self,
        viewer: &mut Viewer<D, V>,
        presenter: &mut P,
        now_ms: u64,
        send: &mut impl ToHost,
    ) -> Result<(), ShellError> {
        viewer.aids_tick(now_ms, &mut self.aided);
        if !self.aided.is_empty() {
            tracing::debug!(messages = self.aided.len(), "input aids' tick (repeats, slow keys' acceptance, mouse keys)");
        }
        for msg in self.aided.drain(..) {
            send(msg)?;
        }
        self.tell_held(viewer, presenter);
        Ok(())
    }

    /// Tells the presenter what the input aids hold, if it changed (by
    /// input, by time with slow keys, or by the settings), and re-titles
    /// the windows for presenters that mark them.
    fn tell_held<D: Decompressor, V: VideoCodec, P: Presenter>(&mut self, viewer: &Viewer<D, V>, presenter: &mut P) {
        let held = viewer.aids_held();
        if held == self.held {
            return;
        }
        let before = std::mem::replace(&mut self.held, held);
        tracing::debug!(?held, "the input aids hold");
        presenter.aids_held(&held, &before);
        for w in viewer.windows() {
            presenter.title_changed(w);
        }
    }

    /// Handles a host message in the core; [`Dispatch::apply`] carries out
    /// what it asked for. (Apart, so a runner can do the decoding off its
    /// event loop.)
    pub fn handle<D: Decompressor, V: VideoCodec>(&mut self, viewer: &mut Viewer<D, V>, msg: vp::HostMessage) -> Result<(), ShellError> {
        self.effects.clear();
        Ok(viewer.handle_into(msg, &mut self.effects)?)
    }

    /// A picture a video decoder decoded later (`UiEvent::VideoDecoded`): the
    /// frames it held up go on in the core; [`Dispatch::apply`] carries out
    /// what they asked for.
    pub fn video_decoded<D: Decompressor, V: VideoCodec>(
        &mut self,
        viewer: &mut Viewer<D, V>,
        window: vp::WindowId,
        picture: Result<Vec<u8>, String>,
    ) -> Result<(), ShellError> {
        self.effects = viewer.video_decoded(window, picture.map_err(pw_frame::VideoError))?;
        Ok(())
    }

    /// Carries out the effects of the last [`Dispatch::handle`].
    pub fn apply<D: Decompressor, V: VideoCodec, P: Presenter, S: Speaker>(
        &mut self,
        viewer: &mut Viewer<D, V>,
        presenter: &mut P,
        speaker: &mut S,
        now_ms: u64,
        send: &mut impl ToHost,
    ) -> Result<(), ShellError> {
        for effect in self.effects.drain(..) {
            let effect_name = std::mem::discriminant(&effect);
            match effect {
                Effect::Send(msg) => send(msg)?,
                Effect::Welcomed => tracing::info!("attached"),
                Effect::WindowAdded(id) => {
                    if let Some(w) = viewer.window(id) {
                        presenter.window_added(w)
                    }
                }
                Effect::WindowRemoved(id) => presenter.window_removed(id),
                Effect::TitleChanged(id) => {
                    if let Some(w) = viewer.window(id) {
                        presenter.title_changed(w)
                    }
                }
                Effect::Present(id) => {
                    if let Some(w) = viewer.window(id) {
                        presenter.present(w)
                    }
                }
                Effect::GpuBuffer { window, slot } => {
                    if let Some(w) = viewer.window(window) {
                        presenter.gpu_buffer(w, slot)
                    }
                }
                Effect::GpuBufferGone { window, slot } => presenter.gpu_buffer_gone(window, slot),
                Effect::A11yChanged { window, update, .. } => {
                    if let Some(w) = viewer.window(window) {
                        presenter.accessibility_changed(w, &update)
                    }
                }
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
                Effect::AppActions { app_id, actions } => presenter.app_actions(&app_id, &actions),
                Effect::AppsInControl(apps) => {
                    presenter.apps_in_control(&apps);
                    // Presenters that mark titles mark them again.
                    for w in viewer.windows() {
                        presenter.title_changed(w);
                    }
                }
                Effect::WindowStatus { window, record, before } => {
                    if let Some(w) = viewer.window(window) {
                        presenter.status_changed(w, &record, before.as_ref())
                    }
                }
                Effect::WindowChanged(id) => {
                    if let Some(w) = viewer.window(id) {
                        presenter.window_changed(w)
                    }
                }
                Effect::ShowMenu { window, menu, items, anchor } => match viewer.window(window) {
                    Some(w) => presenter.show_menu(w, menu, &items, anchor),
                    None => send(viewer.menu_choice(window, menu, 0))?,
                },
                Effect::WarpPointer { window, x, y } => {
                    if let Some(w) = viewer.window(window) {
                        presenter.warp_pointer(w, x, y)
                    }
                }
                Effect::FocusWindow(id) => {
                    if let Some(w) = viewer.window(id) {
                        presenter.focus(w)
                    }
                }
                Effect::DemandsAttention(id) => {
                    if let Some(w) = viewer.window(id) {
                        presenter.demand_attention(w)
                    }
                }
                Effect::Bell { window, audible, visual } => {
                    if audible {
                        presenter.bell(viewer.window(window));
                    }
                    if visual && self.flashes.flash(now_ms) {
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
                // An app's files pulled for the device's paste (draft 48).
                Effect::FileStore(op) => presenter.file_store(&op),
                // Files the device offered (draft 47), read by the presenter.
                Effect::FileRead { read, transfer, entry, offset, length } => {
                    if !presenter.file_read(read, transfer, entry, offset, length) {
                        send(viewer.file_data(read, None))?
                    }
                }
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
                Effect::AppIdChanged(id) => {
                    if let Some(w) = viewer.window(id) {
                        presenter.app_id_changed(w)
                    }
                }
                Effect::Cursor { window, cursor } => {
                    if let Some(w) = viewer.window(window) {
                        presenter.cursor(w, &cursor)
                    }
                }
                Effect::Repositioned(id) => {
                    if let Some(w) = viewer.window(id) {
                        presenter.repositioned(w)
                    }
                }
                Effect::Announce { window, text, assertive, system } => {
                    if let Some(w) = viewer.window(window) {
                        tracing::debug!(window, %text, assertive, system, "announcement");
                        if system {
                            presenter.announce(w, &format!("System: {text}"), assertive)
                        } else {
                            presenter.announce(w, &text, assertive)
                        }
                    }
                }
            }
        }
        // New settings may have turned an aid on or off.
        self.tell_held(viewer, presenter);
        Ok(())
    }

    /// A datagram from the host (audio).
    pub fn datagram<D: Decompressor, V: VideoCodec, S: Speaker>(
        &mut self,
        viewer: &mut Viewer<D, V>,
        datagram: vp::HostDatagram,
        speaker: &mut S,
    ) {
        if let Some(Effect::AudioPacket(packet)) = viewer.datagram(datagram) {
            speaker.packet(packet);
        }
    }

    /// An event from the UI.
    pub fn ui<D: Decompressor, V: VideoCodec, P: Presenter>(
        &mut self,
        viewer: &mut Viewer<D, V>,
        event: UiEvent,
        presenter: &mut P,
        now_ms: u64,
        send: &mut impl ToHost,
    ) -> Result<(), ShellError> {
        // The take-back key while apps are in control: their control revoked.
        if let UiEvent::Input { event: ref input, .. } = event
            && let Some(revocations) = viewer.take_back(input)
        {
            for msg in revocations {
                send(msg)?;
            }
            return Ok(());
        }
        // Input goes through the settings' input aids (none, one or a few messages).
        if let UiEvent::Input { window, event: input } = event {
            if let pw_proto::common::InputEvent::Key(key) = &input {
                tracing::debug!(code = key.code, pressed = key.pressed, repeat = key.repeat, "key from the desktop");
            }
            // Predictive echo shows at once: redraw if it changed.
            let predicted = |v: &Viewer<D, V>| v.window(window).map(|w| (w.text_prediction.clone(), w.scroll_prediction));
            let before = predicted(viewer);
            viewer.input_aided(now_ms, window, input, &mut self.aided);
            for msg in self.aided.drain(..) {
                send(msg)?;
            }
            self.tell_held(viewer, presenter);
            if predicted(viewer) != before
                && let Some(w) = viewer.window(window)
            {
                presenter.present(w);
            }
            return Ok(());
        }
        if let UiEvent::KeyRepeat { delay_ms, rate } = event {
            viewer.platform_repeat(delay_ms, rate);
            return Ok(());
        }
        if let UiEvent::Shown { window, seq } = event {
            if let Some(msg) = viewer.shown(window, seq) {
                send(msg)?;
            }
            return Ok(());
        }
        if let UiEvent::Resize { window, width, height, scale, states } = event {
            send(viewer.resize_scaled(window, width, height, scale, states))?;
            // A non-visual viewer's plain picture follows the window's size (draft 42).
            if viewer.non_visual()
                && let Some(w) = viewer.window(window)
            {
                presenter.present(w);
            }
            return Ok(());
        }
        // Any size: in parts past one message (draft 46).
        if let UiEvent::ClipboardData { request, data } = event {
            for msg in viewer.clipboard_answer(request, data) {
                send(msg)?;
            }
            return Ok(());
        }
        // A paste, which may be of files the session pulls first (draft 48).
        if let UiEvent::ClipboardRead { request, selection, mime } = event {
            let mut effects = Vec::new();
            viewer.paste(request, selection, mime, &mut effects);
            for effect in effects {
                match effect {
                    Effect::Send(msg) => send(msg)?,
                    Effect::ClipboardContents { request, data } => presenter.clipboard_contents(request, data.as_deref()),
                    Effect::FileStore(op) => presenter.file_store(&op),
                    other => tracing::warn!(?other, "a paste's effect not expected: dropped"),
                }
            }
            return Ok(());
        }
        if let UiEvent::Microphone(data) = event {
            if let Some(msg) = viewer.microphone(data) {
                send(msg)?;
            }
            return Ok(());
        }
        send(match event {
            UiEvent::Microphone(_) | UiEvent::KeyRepeat { .. } => unreachable!("handled above"),
            // The runner hands it to Dispatch::video_decoded, whose effects it applies.
            UiEvent::VideoDecoded { window, .. } => {
                tracing::warn!(window, "a decoded picture passed to Dispatch::ui: dropped");
                return Ok(());
            }
            UiEvent::Input { .. }
            | UiEvent::Shown { .. }
            | UiEvent::Resize { .. }
            | UiEvent::ClipboardData { .. }
            | UiEvent::ClipboardRead { .. } => {
                unreachable!("handled above")
            }
            UiEvent::NotificationAnswered { notification, activated } => viewer.notification_answered(notification, activated),
            UiEvent::Close { window } => viewer.close(window),
            UiEvent::A11yAction { window, action } => viewer.a11y_action(window, action),
            UiEvent::ScreenReader { active } => viewer.screen_reader(active),
            UiEvent::AudioPreference { always } => viewer.audio_preference(always),
            UiEvent::MenuChoice { window, menu, item } => viewer.menu_choice(window, menu, item),
            UiEvent::MenuBarChoice { window, item } => viewer.menu_bar_choice(window, item),
            UiEvent::InvokeAction { app_id, action } => viewer.invoke_action(app_id, action),
            UiEvent::PopupPlaced { window, geometry, rules } => viewer.popup_placed(window, geometry, rules),
            UiEvent::ConstraintChanged { window, active } => viewer.constraint_changed(window, active),
            UiEvent::WindowShown { window, shown } => viewer.window_shown(window, shown),
            UiEvent::Appearance { dark } => viewer.device_appearance(dark),
            UiEvent::KeyboardLayout(layout) => viewer.keyboard_layout(layout),
            UiEvent::SetLayout(record) => viewer.set_layout(record),
            UiEvent::ClipboardOffer { selection, types } => viewer.clipboard_offer(selection, types),
            UiEvent::DragOver { window, x, y, types, actions } => viewer.drag_over(window, x, y, types, actions),
            UiEvent::DragLeave { window } => viewer.drag_leave(window),
            UiEvent::Drop { window, x, y, action } => viewer.drop(window, x, y, action),
            UiEvent::DragDone { action } => viewer.drag_done(action),
            UiEvent::FileData { read, data } => viewer.file_data(read, data),
        })?;
        Ok(())
    }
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

/// What the runner needs from the event loop it runs on.
pub trait Runtime {
    /// Milliseconds on a monotonic clock.
    fn now_ms(&self) -> u64;
    /// Resolves `ms` milliseconds from now.
    fn sleep_ms(&self, ms: u64) -> impl Future<Output = ()>;
    /// Runs heavy synchronous work (decoding a frame) so it doesn't stall
    /// the loop's other tasks, where the runtime can.
    fn blocking<T>(&self, work: impl FnOnce() -> T) -> T {
        work()
    }
}

/// Tokio's runtime (multi-threaded: decoding moves off the event loop's worker).
#[cfg(feature = "runtime")]
pub struct Tokio(tokio::time::Instant);

#[cfg(feature = "runtime")]
impl Default for Tokio {
    fn default() -> Self {
        Tokio(tokio::time::Instant::now())
    }
}

#[cfg(feature = "runtime")]
impl Runtime for Tokio {
    fn now_ms(&self) -> u64 {
        self.0.elapsed().as_millis() as u64
    }

    fn sleep_ms(&self, ms: u64) -> impl Future<Output = ()> {
        tokio::time::sleep(std::time::Duration::from_millis(ms))
    }

    fn blocking<T>(&self, work: impl FnOnce() -> T) -> T {
        tokio::task::block_in_place(work)
    }
}

/// [`run_reconnecting_on`] on tokio.
#[cfg(feature = "runtime")]
pub async fn run_reconnecting<D, V, P, S, C, F, E>(
    viewer: Viewer<D, V>,
    name: &str,
    connect: C,
    ui: mpsc::UnboundedReceiver<UiEvent>,
    presenter: P,
    speaker: S,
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
    run_reconnecting_on(&Tokio::default(), viewer, name, connect, ui, presenter, speaker).await
}

/// [`run_on`] on tokio.
#[cfg(feature = "runtime")]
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
    run_on(&Tokio::default(), viewer, name, host, ui, presenter, speaker).await
}

/// Stays attached: runs on each connection `connect` makes, and when one
/// drops, keeps the windows on screen and connects again, until the UI goes
/// away (Ok) or the host breaks the protocol (an error). A connection the
/// host welcomed is made again at once; one that couldn't be made, or that
/// the host closed before welcoming (another draft, too many viewers), is
/// tried again after [`pw_viewer_sdk::reconnect_delay`], longer each time.
/// Input while disconnected is dropped.
pub async fn run_reconnecting_on<R, D, V, P, S, C, F, E>(
    runtime: &R,
    mut viewer: Viewer<D, V>,
    name: &str,
    mut connect: C,
    mut ui: mpsc::UnboundedReceiver<UiEvent>,
    mut presenter: P,
    mut speaker: S,
) -> Result<(), ShellError>
where
    R: Runtime,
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
            Ok(host) => match run_on(runtime, &mut viewer, name, host, &mut ui, &mut presenter, &mut speaker).await {
                Err(ShellError::Disconnected) => {
                    let welcomed = viewer.welcomed();
                    viewer.reattaching();
                    // The next host asks for the microphone again if it wants it.
                    speaker.microphone(false, &[]);
                    presenter.microphone_in_use(&[]);
                    if welcomed {
                        attempt = 0;
                        tracing::warn!("the connection to the host dropped; reconnecting");
                        continue;
                    }
                    // Closed before the host welcomed it (it speaks another
                    // draft, or has all the viewers it takes): made again at
                    // once, it would only be refused again, as fast as it can.
                    tracing::warn!(?attempt, "the host closed the connection before welcoming this viewer; trying again");
                    if wait(runtime, &mut ui, &mut attempt).await {
                        return Ok(());
                    }
                }
                other => return other,
            },
            Err(e) => {
                tracing::warn!(error = %e, "can't reach the host; trying again");
                if wait(runtime, &mut ui, &mut attempt).await {
                    return Ok(());
                }
            }
        }
    }
}

/// Waits before attempt `attempt` (counted up), the UI going on meanwhile:
/// input is dropped. True if the UI went away.
async fn wait<R: Runtime>(runtime: &R, ui: &mut mpsc::UnboundedReceiver<UiEvent>, attempt: &mut u32) -> bool {
    let delay = pw_viewer_sdk::reconnect_delay(*attempt);
    tracing::debug!(?delay, "waiting to connect again");
    *attempt += 1;
    let wait = runtime.sleep_ms(delay.as_millis() as u64);
    tokio::pin!(wait);
    loop {
        tokio::select! {
            () = &mut wait => return false,
            event = ui.recv() => if event.is_none() { return true },
        }
    }
}

/// Runs one connection until it closes (an error) or the UI goes away (Ok).
pub async fn run_on<R, D, V, P, S>(
    runtime: &R,
    viewer: &mut Viewer<D, V>,
    name: &str,
    host: HostChannels,
    ui: &mut mpsc::UnboundedReceiver<UiEvent>,
    presenter: &mut P,
    speaker: &mut S,
) -> Result<(), ShellError>
where
    R: Runtime,
    D: Decompressor,
    V: VideoCodec,
    P: Presenter,
    S: Speaker,
{
    let HostChannels { mut incoming, mut datagrams, outgoing, shared } = host;
    let mut send = |msg| outgoing.send(msg).map_err(|_| ShellError::Disconnected);
    viewer.set_shared_slots(shared);
    let mut dispatch = Dispatch::default();
    dispatch.greet(viewer, name, &mut send)?;
    // The input aids' clock: milliseconds since this connection began,
    // rounded down, so a time it gives may be up to a millisecond past.
    let epoch = runtime.now_ms();
    let now_ms = || runtime.now_ms() - epoch;
    loop {
        let aids_due = viewer.aids_deadline();
        tokio::select! {
            () = async {
                match aids_due {
                    // Woken once the clock reads a millisecond past the
                    // deadline, so no aid acts before its time: a press
                    // read as 10 (at 10.99) waits until 161, a whole 150 ms
                    // for slow keys, where 160 would be 149.01.
                    Some(at) => runtime.sleep_ms((at + 1).saturating_sub(now_ms())).await,
                    None => std::future::pending().await,
                }
            } => {
                // What the user did first (select! picks among ready branches
                // at random): a key's release already waiting must stop its
                // repeat, not lose to it after a stall.
                if !ui.is_empty() {
                    continue;
                }
                dispatch.aids_tick(viewer, presenter, now_ms(), &mut send)?;
            }
            msg = incoming.recv() => {
                let msg = msg.ok_or(ShellError::Disconnected)?;
                runtime.blocking(|| dispatch.handle(viewer, msg))?;
                dispatch.apply(viewer, presenter, speaker, now_ms(), &mut send)?;
            }
            Some(datagram) = datagrams.recv() => dispatch.datagram(viewer, datagram, speaker),
            event = ui.recv() => {
                let Some(event) = event else { return Ok(()) };
                if let UiEvent::VideoDecoded { window, picture } = event {
                    dispatch.video_decoded(viewer, window, picture)?;
                    dispatch.apply(viewer, presenter, speaker, now_ms(), &mut send)?;
                    continue;
                }
                dispatch.ui(viewer, event, presenter, now_ms(), &mut send)?;
            }
        }
    }
}

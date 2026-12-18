//! The session's shell: runs the core on tokio. Adapters push events through
//! the sink from [`channel`]; [`run`] feeds them to the core one at a time
//! and carries out its effects through the ports. No decisions here.

use pw_audio::AudioCodec;
use pw_frame::{Compressor, VideoCodec};
use pw_session::{
    Effect, Event, Session, SharedMemory,
    ports::{AppPort, EventSink, HostStore, NoStore, ViewerPort},
};
use tokio::sync::mpsc;

/// The shell's end of the event channel, given to adapters.
#[derive(Clone)]
pub struct Sink(mpsc::UnboundedSender<Event>);

impl EventSink for Sink {
    fn push(&self, event: Event) {
        // Fails only once the shell has stopped, when nothing is listening.
        let _ = self.0.send(event);
    }
}

pub fn channel() -> (Sink, mpsc::UnboundedReceiver<Event>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (Sink(tx), rx)
}

/// Runs until every sink is dropped. Needs tokio's multi-threaded runtime:
/// encoding runs in place on this task's thread. Pairings aren't kept.
pub async fn run<C, S, Au, Vc, A, V>(session: Session<C, S, Au, Vc>, events: mpsc::UnboundedReceiver<Event>, apps: A, viewers: V)
where
    C: Compressor,
    S: SharedMemory,
    Au: AudioCodec,
    Vc: VideoCodec,
    A: AppPort,
    V: ViewerPort,
{
    run_with_store(session, events, apps, viewers, NoStore).await
}

/// As [`run`], keeping paired devices and capability grants in `store`.
pub async fn run_with_store<C, S, Au, Vc, A, V, D>(
    mut session: Session<C, S, Au, Vc>,
    mut events: mpsc::UnboundedReceiver<Event>,
    mut apps: A,
    mut viewers: V,
    mut store: D,
) where
    C: Compressor,
    S: SharedMemory,
    Au: AudioCodec,
    Vc: VideoCodec,
    A: AppPort,
    V: ViewerPort,
    D: HostStore,
{
    // The session's clock: microseconds since the shell started.
    let epoch = tokio::time::Instant::now();
    let now = || epoch.elapsed().as_micros() as u64;
    let mut wake: Option<u64> = None;
    // One list of effects, drained and reused for every event.
    let mut effects = Vec::new();
    // Apps' files walked and read for devices (draft 48), off the loop,
    // their answers back here.
    let server = store.file_server();
    let (served_tx, mut served) = mpsc::unbounded_channel();
    loop {
        let wake_at = epoch + std::time::Duration::from_micros(wake.unwrap_or(0));
        let event = tokio::select! {
            event = events.recv() => match event {
                Some(event) => event,
                None => return,
            },
            Some(done) = served.recv() => Event::Served(done),
            _ = tokio::time::sleep_until(wake_at), if wake.is_some() => {
                wake = None;
                Event::Wake
            }
        };
        tokio::task::block_in_place(|| session.handle_into(event, now(), &mut effects));
        for effect in effects.drain(..) {
            match effect {
                Effect::ToApp(app, msg) => apps.send(app, msg),
                Effect::CloseApp(app, reason) => {
                    tracing::warn!(app = app.0, %reason, "closing app");
                    apps.close(app, &reason);
                }
                Effect::ForgetBuffer(app, buffer) => apps.forget_buffer(app, buffer),
                Effect::ToViewer(viewer, msg) => viewers.send(viewer, msg),
                Effect::WakeAt(at) => wake = Some(at),
                Effect::DatagramToViewer(viewer, datagram) => viewers.send_datagram(viewer, datagram),
                Effect::CloseViewer(viewer, reason) => {
                    tracing::warn!(viewer = viewer.0, %reason, "closing viewer");
                    viewers.close(viewer, &reason);
                }
                Effect::StoreDevices(devices) => store.store_devices(&devices),
                Effect::StoreGrants(grants) => store.store_grants(&grants),
                Effect::StoreRecords(theme, settings) => store.store_records(&theme, &settings),
                Effect::Store(op) => store.transfer(&op),
                Effect::Serve(op) => match server {
                    Some(serve) => {
                        let tx = served_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let _ = tx.send(serve(op));
                        });
                    }
                    // Nothing to read them with: answered as nothing found.
                    None => {
                        use pw_files::serve::{Serve, Served};
                        let _ = served_tx.send(match op {
                            Serve::Walk { request, .. } => Served::Walked { request, items: Vec::new() },
                            Serve::Read { request, .. } => Served::Read { request, data: None },
                        });
                    }
                },
                Effect::SharePicture { viewer, window, slot, pixels, rows } => viewers.share_picture(viewer, window, slot, &pixels, &rows),
                Effect::PassBuffer { viewer, app, buffer, msg } => match apps.buffer_handle(app, buffer) {
                    Some(handle) => viewers.pass_buffer(viewer, msg, handle),
                    None => {
                        tracing::warn!(viewer = viewer.0, app = app.0, buffer, "no handle for a buffer to pass: closing the viewer");
                        viewers.close(viewer, "an app's buffer couldn't be passed");
                    }
                },
            }
        }
    }
}

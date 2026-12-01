//! The session's shell: runs the core on tokio. Adapters push events through
//! the sink from [`channel`]; [`run`] feeds them to the core one at a time
//! and carries out its effects through the ports. No decisions here.

use pw_audio::AudioCodec;
use pw_frame::Compressor;
use pw_session::{
    Effect, Event, Session, SharedMemory,
    ports::{AppPort, EventSink, ViewerPort},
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
/// encoding runs in place on this task's thread.
pub async fn run<C, S, Au, A, V>(mut session: Session<C, S, Au>, mut events: mpsc::UnboundedReceiver<Event>, mut apps: A, mut viewers: V)
where
    C: Compressor,
    S: SharedMemory,
    Au: AudioCodec,
    A: AppPort,
    V: ViewerPort,
{
    while let Some(event) = events.recv().await {
        let effects = tokio::task::block_in_place(|| session.handle(event));
        for effect in effects {
            match effect {
                Effect::ToApp(app, msg) => apps.send(app, msg),
                Effect::CloseApp(app, reason) => {
                    tracing::warn!(app = app.0, %reason, "closing app");
                    apps.close(app, &reason);
                }
                Effect::ForgetBuffer(app, buffer) => apps.forget_buffer(app, buffer),
                Effect::ToViewer(viewer, msg) => viewers.send(viewer, msg),
                Effect::DatagramToViewer(viewer, datagram) => viewers.send_datagram(viewer, datagram),
                Effect::CloseViewer(viewer, reason) => {
                    tracing::warn!(viewer = viewer.0, %reason, "closing viewer");
                    viewers.close(viewer, &reason);
                }
            }
        }
    }
}

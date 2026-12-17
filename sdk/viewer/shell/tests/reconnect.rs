//! Reconnecting: a connection the host closes before welcoming the viewer
//! (it speaks another draft, there are too many viewers) is a failed
//! attempt, waited after as a connection that can't be made is, rather than
//! made again at once forever; one that was welcomed and then dropped is
//! made again at once.

use std::sync::{Arc, Mutex};

use pw_proto::{
    common::A11yUpdate,
    vp::{HostMessage, WindowId},
};
use pw_viewer_sdk::{NoSpeaker, Presenter, RemoteWindow, UiEvent, Viewer};
use pw_viewer_shell::{HostChannels, Runtime};
use tokio::sync::mpsc;

struct Nothing;

impl Presenter for Nothing {
    fn window_added(&mut self, _: &RemoteWindow) {}
    fn window_removed(&mut self, _: WindowId) {}
    fn title_changed(&mut self, _: &RemoteWindow) {}
    fn present(&mut self, _: &RemoteWindow) {}
    fn accessibility_changed(&mut self, _: &RemoteWindow, _: &A11yUpdate) {}
}

/// Waits nothing, noting each wait asked for.
#[derive(Clone, Default)]
struct Counting(Arc<Mutex<Vec<u64>>>);

impl Runtime for Counting {
    fn now_ms(&self) -> u64 {
        0
    }
    fn sleep_ms(&self, ms: u64) -> impl Future<Output = ()> {
        self.0.lock().unwrap().push(ms);
        tokio::task::yield_now()
    }
}

/// Runs the reconnecting loop against a host that answers each of its
/// first `connections - 1` connections with `welcome` or not and then
/// closes it, and keeps the last open while the UI goes away; returns the
/// waits asked for between them.
async fn waits(welcome: bool, connections: usize) -> Vec<u64> {
    let runtime = Counting::default();
    let (ui_tx, ui) = mpsc::unbounded_channel::<UiEvent>();
    let ui_tx = Arc::new(Mutex::new(Some(ui_tx)));
    let made = Arc::new(Mutex::new(0));
    // The last connection's channel to the viewer, kept open, and what every
    // connection's viewer sent (kept: the host reads it).
    let kept = Arc::new(Mutex::new(None));
    let heard = Arc::new(Mutex::new(Vec::new()));
    let connect = {
        let (ui_tx, made, kept, heard) = (ui_tx.clone(), made.clone(), kept.clone(), heard.clone());
        move || {
            let (to_viewer, incoming) = mpsc::unbounded_channel();
            let (datagrams_tx, datagrams) = mpsc::unbounded_channel();
            let (outgoing, sent) = mpsc::unbounded_channel();
            heard.lock().unwrap().push(sent);
            if welcome {
                to_viewer.send(HostMessage::Welcome { version: pw_proto::VERSION }).unwrap();
            }
            let mut n = made.lock().unwrap();
            *n += 1;
            if *n == connections {
                *kept.lock().unwrap() = Some((to_viewer, datagrams_tx));
                ui_tx.lock().unwrap().take();
            }
            // Otherwise the host closes the connection: its senders go here.
            let host = HostChannels { incoming, datagrams, outgoing, shared: None };
            async move {
                tokio::task::yield_now().await;
                Ok::<_, String>(host)
            }
        }
    };
    let viewer = Viewer::new(pw_frame::Uncompressed);
    let run = pw_viewer_shell::run_reconnecting_on(&runtime, viewer, "reconnect", connect, ui, Nothing, NoSpeaker);
    tokio::time::timeout(std::time::Duration::from_secs(5), run).await.expect("the loop ends").expect("Ok");
    assert_eq!(*made.lock().unwrap(), connections);
    runtime.0.lock().unwrap().clone()
}

#[tokio::test]
async fn a_host_that_closes_before_welcoming_is_waited_for_longer_each_time() {
    assert_eq!(waits(false, 5).await, [0, 100, 200, 400]);
}

#[tokio::test]
async fn a_welcomed_connection_that_drops_is_made_again_at_once() {
    assert_eq!(waits(true, 5).await, [] as [u64; 0]);
}

//! The shell runs the settings' input aids: input goes through them, and
//! their deadlines wake the loop (slow keys: a press reaches the host only
//! once held long enough; a tap never does).

use std::time::Duration;

use pw_proto::{
    common::{A11yUpdate, AccessibilitySettings, InputEvent, Key},
    vp::{self, HostMessage, ViewerMessage, WindowId},
};
use pw_viewer_sdk::{NoSpeaker, Presenter, RemoteWindow, UiEvent, Viewer};
use pw_viewer_shell::HostChannels;
use tokio::sync::mpsc;

struct Nothing;

/// Counts settings changes and presents after them.
#[derive(Default)]
struct Watching(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl Presenter for Watching {
    fn settings_changed(&mut self, s: &AccessibilitySettings) {
        self.0.lock().unwrap().push(format!("settings {}", s.color_filter));
    }
    fn window_added(&mut self, _: &RemoteWindow) {}
    fn window_removed(&mut self, _: WindowId) {}
    fn title_changed(&mut self, _: &RemoteWindow) {}
    fn present(&mut self, w: &RemoteWindow) {
        self.0.lock().unwrap().push(format!("present {}", w.id));
    }
    fn accessibility_changed(&mut self, _: &RemoteWindow, _: &A11yUpdate) {}
}

impl Presenter for Nothing {
    fn window_added(&mut self, _: &RemoteWindow) {}
    fn window_removed(&mut self, _: WindowId) {}
    fn title_changed(&mut self, _: &RemoteWindow) {}
    fn present(&mut self, _: &RemoteWindow) {}
    fn accessibility_changed(&mut self, _: &RemoteWindow, _: &A11yUpdate) {}
}

fn key(code: &str, pressed: bool) -> UiEvent {
    UiEvent::Input { window: 1, event: InputEvent::Key(Key { code: code.into(), key: "a".into(), pressed, ..Default::default() }) }
}

/// The next key the host is sent within `within`, skipping other messages.
async fn next_key(out: &mut mpsc::UnboundedReceiver<ViewerMessage>, within: Duration) -> Option<(String, bool)> {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        match tokio::time::timeout_at(deadline, out.recv()).await {
            Ok(Some(ViewerMessage::Input(vp::Input { event: InputEvent::Key(k), .. }))) => return Some((k.code, k.pressed)),
            Ok(Some(_)) => continue,
            _ => return None,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_keys_hold_a_press_until_its_time_and_drop_a_tap() {
    let (to_viewer, incoming) = mpsc::unbounded_channel();
    let (_datagrams_in, datagrams) = mpsc::unbounded_channel();
    let (outgoing, mut sent) = mpsc::unbounded_channel();
    let (ui_tx, mut ui) = mpsc::unbounded_channel();
    let shell = tokio::spawn(async move {
        let mut viewer = Viewer::new(pw_frame::Uncompressed);
        let host = HostChannels { incoming, datagrams, outgoing, shared: None };
        pw_viewer_shell::run(&mut viewer, "aids", host, &mut ui, &mut Nothing, &mut NoSpeaker).await
    });
    to_viewer.send(HostMessage::Welcome { version: pw_proto::VERSION }).unwrap();
    let settings = AccessibilitySettings { slow_keys_ms: 150, ..Default::default() };
    to_viewer.send(HostMessage::AccessibilitySettings(settings)).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // A tap shorter than 150 ms: nothing reaches the host.
    ui_tx.send(key("KeyQ", true)).unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    ui_tx.send(key("KeyQ", false)).unwrap();
    assert_eq!(next_key(&mut sent, Duration::from_millis(300)).await, None, "a tap is dropped");

    // Held: the press goes once 150 ms have passed (the shell's deadline), then the release.
    let pressed = tokio::time::Instant::now();
    ui_tx.send(key("KeyW", true)).unwrap();
    assert_eq!(next_key(&mut sent, Duration::from_secs(2)).await, Some(("KeyW".into(), true)));
    assert!(pressed.elapsed() >= Duration::from_millis(150), "not before it counted: {:?}", pressed.elapsed());
    ui_tx.send(key("KeyW", false)).unwrap();
    assert_eq!(next_key(&mut sent, Duration::from_secs(2)).await, Some(("KeyW".into(), false)));
    drop(ui_tx);
    assert!(shell.await.unwrap().is_ok());
}

/// The presenter hears new settings (its visual aids) and presents every
/// window again after them.
#[tokio::test(flavor = "multi_thread")]
async fn new_settings_reach_the_presenter_and_windows_are_presented_again() {
    let (to_viewer, incoming) = mpsc::unbounded_channel();
    let (_datagrams_in, datagrams) = mpsc::unbounded_channel();
    let (outgoing, _sent) = mpsc::unbounded_channel();
    let (ui_tx, mut ui) = mpsc::unbounded_channel::<UiEvent>();
    let seen = Watching::default();
    let log = seen.0.clone();
    let shell = tokio::spawn(async move {
        let mut viewer = Viewer::new(pw_frame::Uncompressed);
        let host = HostChannels { incoming, datagrams, outgoing, shared: None };
        let mut presenter = seen;
        pw_viewer_shell::run(&mut viewer, "visual", host, &mut ui, &mut presenter, &mut NoSpeaker).await
    });
    to_viewer.send(HostMessage::Welcome { version: pw_proto::VERSION }).unwrap();
    let window = vp::AddedWindow { window: 4, title: "w".into(), width: 8, height: 8, ..Default::default() };
    to_viewer.send(HostMessage::WindowAdded(window)).unwrap();
    let settings = AccessibilitySettings { color_filter: pw_proto::common::ColorFilter::Grayscale as i32, ..Default::default() };
    to_viewer.send(HostMessage::AccessibilitySettings(settings)).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && !log.lock().unwrap().iter().any(|l| l == "present 4") {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let log = log.lock().unwrap().clone();
    let at = log.iter().position(|l| l == "settings 1").expect("the settings heard");
    assert!(log[at..].iter().any(|l| l == "present 4"), "window 4 presented after: {log:?}");
    drop(ui_tx);
    assert!(shell.await.unwrap().is_ok());
}

/// Logs what the presenter is told the aids hold, and titles given again.
#[derive(Default)]
struct Held(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl Presenter for Held {
    fn window_added(&mut self, _: &RemoteWindow) {}
    fn window_removed(&mut self, _: WindowId) {}
    fn title_changed(&mut self, w: &RemoteWindow) {
        self.0.lock().unwrap().push(format!("title {}", w.id));
    }
    fn present(&mut self, _: &RemoteWindow) {}
    fn accessibility_changed(&mut self, _: &RemoteWindow, _: &A11yUpdate) {}
    fn aids_held(&mut self, held: &pw_viewer_sdk::aids::Held, before: &pw_viewer_sdk::aids::Held) {
        let mut log = self.0.lock().unwrap();
        log.push(format!("shown {}", held.shown().unwrap_or_default()));
        if let Some(told) = held.told(before) {
            log.push(format!("told {told}"));
        }
    }
}

/// Sticky keys' latches and locks reach the presenter as they happen, by
/// input and by new settings, with the windows titled again after each.
#[tokio::test(flavor = "multi_thread")]
async fn the_presenter_hears_what_sticky_keys_holds() {
    let (to_viewer, incoming) = mpsc::unbounded_channel();
    let (_datagrams_in, datagrams) = mpsc::unbounded_channel();
    let (outgoing, _sent) = mpsc::unbounded_channel();
    let (ui_tx, mut ui) = mpsc::unbounded_channel::<UiEvent>();
    let seen = Held::default();
    let log = seen.0.clone();
    let shell = tokio::spawn(async move {
        let mut viewer = Viewer::new(pw_frame::Uncompressed);
        let host = HostChannels { incoming, datagrams, outgoing, shared: None };
        let mut presenter = seen;
        pw_viewer_shell::run(&mut viewer, "held", host, &mut ui, &mut presenter, &mut NoSpeaker).await
    });
    to_viewer.send(HostMessage::Welcome { version: pw_proto::VERSION }).unwrap();
    let window = vp::AddedWindow { window: 4, title: "w".into(), width: 8, height: 8, ..Default::default() };
    to_viewer.send(HostMessage::WindowAdded(window)).unwrap();
    to_viewer.send(HostMessage::AccessibilitySettings(AccessibilitySettings { sticky_keys: true, ..Default::default() })).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let wait_for = |line: &'static str| {
        let log = log.clone();
        async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while tokio::time::Instant::now() < deadline && !log.lock().unwrap().iter().any(|l| l == line) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let log = log.lock().unwrap().clone();
            let at = log.iter().position(|l| l == line).unwrap_or_else(|| panic!("{line:?} not in {log:?}"));
            assert_eq!(log.get(at + 1).map(String::as_str), Some("title 4"), "titled again after {line:?}: {log:?}");
        }
    };
    // Shift tapped: latched, shown and said.
    for (code, pressed) in [("ShiftLeft", true), ("ShiftLeft", false)] {
        ui_tx.send(key(code, pressed)).unwrap();
    }
    wait_for("told Shift latched").await;
    assert!(log.lock().unwrap().iter().any(|l| l == "shown Shift latched"));
    // The key it latched for: let go, shown, not said.
    for (code, pressed) in [("KeyA", true), ("KeyA", false), ("AltLeft", true), ("AltLeft", false), ("AltLeft", true), ("AltLeft", false)] {
        ui_tx.send(key(code, pressed)).unwrap();
    }
    wait_for("told Alt locked").await;
    {
        let log = log.lock().unwrap();
        let unlatched = log.iter().position(|l| l == "shown ").expect("Shift's latch let go");
        assert_ne!(log.get(unlatched + 1).map(String::as_str), Some("told Shift off"), "{log:?}");
    }
    // Sticky keys turned off by the settings: the lock let go, said.
    to_viewer.send(HostMessage::AccessibilitySettings(AccessibilitySettings::default())).unwrap();
    wait_for("told Alt off").await;
    drop(ui_tx);
    assert!(shell.await.unwrap().is_ok());
}

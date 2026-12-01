use bytes::Bytes;
use pw_frame::Uncompressed;
use pw_proto::{
    ap::{AppMessage, Commit, Region, Source},
    common::{InputEvent, PixelFormat},
    vp::{HostMessage as V, Update, ViewerMessage},
};

use super::*;

const APP: AppId = AppId(1);
const VIEWER: ViewerId = ViewerId(1);

fn session() -> Session<Uncompressed> {
    Session::new(Uncompressed)
}

fn full_commit(value: u8, input_serial: u64) -> AppMessage {
    AppMessage::Commit(Commit {
        window: 1,
        width: 4,
        height: 4,
        scale: 1.0,
        format: PixelFormat::Bgrx8888,
        regions: vec![Region { x: 0, y: 0, width: 4, height: 4, source: Source::Inline(Bytes::from(vec![value; 64])) }],
        input_serial,
        pts_us: 0,
    })
}

fn app_with_window<A: AudioCodec>(s: &mut Session<Uncompressed, NoSharedMemory, A>) {
    s.handle(Event::AppConnected(APP));
    assert_eq!(
        s.handle(Event::FromApp(APP, AppMessage::Hello { version: VERSION, app_id: "test".into() })),
        [Effect::ToApp(APP, ap::HostMessage::Welcome { version: VERSION })]
    );
    s.handle(Event::FromApp(APP, AppMessage::CreateWindow { window: 1, title: "T".into(), width: 4, height: 4 }));
}

fn attach<A: AudioCodec>(s: &mut Session<Uncompressed, NoSharedMemory, A>, viewer: ViewerId) -> Vec<Effect> {
    s.handle(Event::ViewerConnected(viewer));
    s.handle(Event::FromViewer(viewer, ViewerMessage::Hello { version: VERSION, name: "v".into() }))
}

fn frames(effects: &[Effect]) -> Vec<&vp::Frame> {
    effects.iter().filter_map(|e| if let Effect::ToViewer(_, V::Frame(f)) = e { Some(f) } else { None }).collect()
}

fn frame_dones(effects: &[Effect]) -> usize {
    effects.iter().filter(|e| matches!(e, Effect::ToApp(_, ap::HostMessage::FrameDone { .. }))).count()
}

#[test]
fn a_viewer_attaching_gets_the_windows_then_a_keyframe() {
    let mut s = session();
    app_with_window(&mut s);
    // No viewer: the commit is kept, and the app isn't told it was taken.
    assert!(s.handle(Event::FromApp(APP, full_commit(5, 0))).is_empty());
    let out = attach(&mut s, VIEWER);
    assert_eq!(out[0], Effect::ToViewer(VIEWER, V::Welcome { version: VERSION }));
    assert_eq!(out[1], Effect::ToViewer(VIEWER, V::WindowAdded { window: 1, title: "T".into(), width: 4, height: 4 }));
    let f = frames(&out);
    assert_eq!(f.len(), 1);
    assert_eq!((f[0].seq, f[0].width, f[0].height), (1, 4, 4));
    assert!(matches!(&f[0].update, Update::Keyframe { pixels, .. } if pixels[..] == [5; 64]));
    assert_eq!(frame_dones(&out), 1);
}

#[test]
fn frames_wait_for_acks_and_the_newest_picture_goes_next() {
    let mut s = session();
    app_with_window(&mut s);
    attach(&mut s, VIEWER);
    let mut sent = 0;
    for v in 1..=MAX_UNACKED as u8 + 3 {
        let out = s.handle(Event::FromApp(APP, full_commit(v, 0)));
        sent += frames(&out).len();
        assert_eq!(frame_dones(&out), frames(&out).len(), "the app hears FrameDone only for commits taken");
    }
    assert_eq!(sent as u64, MAX_UNACKED);
    // An ack makes room: the newest commit (6) goes, skipping 4 and 5.
    let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::FrameAck { window: 1, seq: 1 }));
    let f = frames(&out);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].seq, MAX_UNACKED + 1);
    let Update::Delta(d) = &f[0].update else { panic!("expected a delta") };
    assert_eq!(d.rows.len(), 1, "every row changed from 16 to 19");
}

#[test]
fn a_closed_flow_holds_frames_and_the_newest_goes_when_it_opens() {
    let mut s = session();
    app_with_window(&mut s);
    attach(&mut s, VIEWER);
    s.handle(Event::FromApp(APP, full_commit(1, 0)));
    assert!(s.handle(Event::ViewerFlow { viewer: VIEWER, open: false }).is_empty());
    for v in 2..=4 {
        let out = s.handle(Event::FromApp(APP, full_commit(v, 0)));
        assert!(frames(&out).is_empty(), "held at the source");
    }
    let out = s.handle(Event::ViewerFlow { viewer: VIEWER, open: true });
    let f = frames(&out);
    assert_eq!(f.len(), 1, "only the newest picture");
    assert_eq!(f[0].seq, 2);
}

#[test]
fn input_is_applied_once_in_order_and_pictures_say_which_they_reflect() {
    let mut s = session();
    app_with_window(&mut s);
    attach(&mut s, VIEWER);
    let input = |seq, x| {
        Event::FromViewer(VIEWER, ViewerMessage::Input(vp::Input { seq, window: 1, event: InputEvent::PointerMotion { x, y: 0.0 } }))
    };
    assert!(s.handle(input(2, 2.0)).is_empty(), "2 waits for 1");
    let out = s.handle(input(1, 1.0));
    let delivered: Vec<(u64, f64)> = out
        .iter()
        .map(|e| match e {
            Effect::ToApp(APP, ap::HostMessage::Input { window: 1, serial, event: InputEvent::PointerMotion { x, .. } }) => (*serial, *x),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(delivered, [(1, 1.0), (2, 2.0)]);
    assert!(s.handle(input(1, 1.0)).is_empty(), "a duplicate is dropped");
    // The app drew after applying serial 2, the viewer's input 2.
    let out = s.handle(Event::FromApp(APP, full_commit(1, 2)));
    assert_eq!(frames(&out)[0].input_seq, 2);
}

#[test]
fn a_new_viewer_starts_from_a_keyframe_and_windows_outlive_viewers() {
    let mut s = session();
    app_with_window(&mut s);
    attach(&mut s, VIEWER);
    s.handle(Event::FromApp(APP, full_commit(1, 0)));
    s.handle(Event::ViewerGone(VIEWER));
    s.handle(Event::FromApp(APP, full_commit(2, 0)));
    let out = attach(&mut s, ViewerId(2));
    let f = frames(&out);
    assert!(matches!(&f[0].update, Update::Keyframe { pixels, .. } if pixels[..] == [2; 64]));
}

#[test]
fn resize_and_close_go_to_the_app() {
    let mut s = session();
    app_with_window(&mut s);
    attach(&mut s, VIEWER);
    let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::ResizeWindow { window: 1, width: 300, height: 200 }));
    assert_eq!(out, [Effect::ToApp(APP, ap::HostMessage::Configure { window: 1, width: 300, height: 200, scale: 1.0 })]);
    let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::CloseWindow { window: 1 }));
    assert_eq!(out, [Effect::ToApp(APP, ap::HostMessage::CloseRequested { window: 1 })]);
}

#[test]
fn an_app_leaving_removes_its_windows() {
    let mut s = session();
    app_with_window(&mut s);
    attach(&mut s, VIEWER);
    assert_eq!(s.handle(Event::AppGone(APP)), [Effect::ToViewer(VIEWER, V::WindowRemoved { window: 1 })]);
    assert_eq!(s.windows().iter().count(), 0);
}

#[test]
fn protocol_errors_close_the_offender() {
    let mut s = session();
    s.handle(Event::AppConnected(APP));
    let out = s.handle(Event::FromApp(APP, AppMessage::CreateWindow { window: 1, title: String::new(), width: 4, height: 4 }));
    assert!(matches!(&out[..], [Effect::CloseApp(APP, _)]));

    let mut s = session();
    s.handle(Event::AppConnected(APP));
    let out = s.handle(Event::FromApp(APP, AppMessage::Hello { version: VERSION + 1, app_id: String::new() }));
    assert!(matches!(&out[..], [Effect::CloseApp(APP, _)]));

    let mut s = session();
    app_with_window(&mut s);
    attach(&mut s, VIEWER);
    let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::FrameAck { window: 1, seq: 1 }));
    assert!(matches!(&out[..], [Effect::CloseViewer(VIEWER, _)]), "no frame was sent yet");
    // A commit that breaks the rules closes the app and removes its windows.
    let mut s = session();
    app_with_window(&mut s);
    attach(&mut s, VIEWER);
    let bad = AppMessage::Commit(Commit {
        window: 1,
        width: 4,
        height: 4,
        scale: 1.0,
        format: PixelFormat::Bgrx8888,
        regions: vec![],
        input_serial: 0,
        pts_us: 0,
    });
    let out = s.handle(Event::FromApp(APP, bad));
    assert!(matches!(&out[..], [Effect::CloseApp(APP, _), Effect::ToViewer(VIEWER, V::WindowRemoved { window: 1 })]));
}

#[test]
fn shared_commits_are_acknowledged_and_removed_buffers_forgotten() {
    struct Ones;
    impl SharedMemory for Ones {
        fn read(&mut self, _: AppId, _: ap::BufferId, _: u64, dst: &mut [u8]) -> Result<(), String> {
            dst.fill(1);
            Ok(())
        }
    }
    let mut s = Session::with_shared_memory(Uncompressed, Ones);
    s.handle(Event::AppConnected(APP));
    s.handle(Event::FromApp(APP, AppMessage::Hello { version: VERSION, app_id: "test".into() }));
    s.handle(Event::FromApp(APP, AppMessage::CreateWindow { window: 1, title: "T".into(), width: 4, height: 4 }));
    assert!(s.handle(Event::FromApp(APP, AppMessage::AddBuffer { buffer: 5 })).is_empty());
    let region = Region { x: 0, y: 0, width: 4, height: 4, source: Source::Shared { buffer: 5, offset: 0, stride: 16 } };
    let commit = AppMessage::Commit(Commit {
        window: 1,
        width: 4,
        height: 4,
        scale: 1.0,
        format: PixelFormat::Bgrx8888,
        regions: vec![region],
        input_serial: 0,
        pts_us: 0,
    });
    assert_eq!(s.handle(Event::FromApp(APP, commit)), [Effect::ToApp(APP, ap::HostMessage::CommitCopied { window: 1 })]);
    assert_eq!(s.windows().get(1).unwrap().picture.as_ref().unwrap().pixels.row(0), &[1; 16]);
    assert_eq!(s.handle(Event::FromApp(APP, AppMessage::RemoveBuffer { buffer: 5 })), [Effect::ForgetBuffer(APP, 5)]);
}

#[test]
fn accessibility_trees_reach_screen_readers_and_actions_go_back() {
    use pw_proto::common::{A11yAction, A11yNodeChange, A11yProperty as P, A11yUpdate};
    let node =
        |id, role: &str, children: Vec<u64>| A11yNodeChange { id, set: vec![P::Role(role.into()), P::Children(children)], cleared: vec![] };
    let mut s = session();
    app_with_window(&mut s);
    attach(&mut s, VIEWER);
    let update =
        A11yUpdate { nodes: vec![node(1, "Window", vec![2]), node(2, "Button", vec![])], removed: vec![], root: 1, focus: 2, reset: true };
    // No screen reader on the viewer: no tree goes to it.
    assert!(s.handle(Event::FromApp(APP, AppMessage::A11yUpdate { window: 1, update: update.clone(), input_serial: 0 })).is_empty());
    // Its screen reader starts: whole trees, then changes.
    let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::ScreenReader { active: true }));
    assert!(
        matches!(&out[..], [Effect::ToViewer(VIEWER, V::A11yUpdate { window: 1, update, .. })] if update.reset && update.nodes.len() == 2)
    );
    let change = A11yUpdate {
        nodes: vec![A11yNodeChange { id: 2, set: vec![P::Label("Open".into())], cleared: vec![] }],
        removed: vec![],
        root: 1,
        focus: 2,
        reset: false,
    };
    let out = s.handle(Event::FromApp(APP, AppMessage::A11yUpdate { window: 1, update: change.clone(), input_serial: 0 }));
    assert_eq!(out, [Effect::ToViewer(VIEWER, V::A11yUpdate { window: 1, update: change, input_seq: 0 })]);
    // Actions on known nodes go to the app; on unknown ones, nowhere.
    let click = |node| Event::FromViewer(VIEWER, ViewerMessage::A11yAction { window: 1, action: A11yAction::Click { node } });
    assert_eq!(s.handle(click(2)), [Effect::ToApp(APP, ap::HostMessage::A11yAction { window: 1, action: A11yAction::Click { node: 2 } })]);
    assert!(s.handle(click(99)).is_empty());
    // A broken tree is dropped and asked for again; the app stays connected.
    let broken = A11yUpdate { nodes: vec![node(1, "Window", vec![42])], removed: vec![], root: 1, focus: 0, reset: false };
    let out = s.handle(Event::FromApp(APP, AppMessage::A11yUpdate { window: 1, update: broken, input_serial: 0 }));
    assert_eq!(out[0], Effect::ToApp(APP, ap::HostMessage::A11yResync { window: 1 }));
    assert!(matches!(&out[1], Effect::ToViewer(VIEWER, V::A11yUpdate { update, .. }) if update.reset && update.nodes.is_empty()));
    assert!(s.handle(click(2)).is_empty(), "the dropped tree has no nodes to act on");
    // The screen reader stops: no more trees.
    s.handle(Event::FromViewer(VIEWER, ViewerMessage::ScreenReader { active: false }));
    assert!(s.handle(Event::FromApp(APP, AppMessage::A11yUpdate { window: 1, update, input_serial: 0 })).is_empty());
}

fn audio_session() -> Session<Uncompressed, NoSharedMemory, pw_audio::Raw> {
    Session::new(Uncompressed).with_audio(pw_audio::Raw)
}

/// 48 kHz mono f32 samples, as an app sends them.
fn samples(ms: usize, value: f32) -> Bytes {
    Bytes::from(std::iter::repeat_n(value.to_le_bytes(), 48 * ms).flatten().collect::<Vec<u8>>())
}

fn open_audio() -> AppMessage {
    AppMessage::AudioOpen(ap::AudioOpen { stream: 7, window: 1, rate: 48_000, channels: 1, name: "Beep".into() })
}

fn packets(effects: &[Effect]) -> Vec<(ViewerId, u64, u64)> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::DatagramToViewer(v, vp::HostDatagram::Audio(p)) => Some((*v, p.seq, p.pts_us)),
            _ => None,
        })
        .collect()
}

fn routing(effects: &[Effect]) -> Vec<(ViewerId, bool)> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::ToViewer(v, V::AudioRouting { listening }) => Some((*v, *listening)),
            _ => None,
        })
        .collect()
}

#[test]
fn audio_plays_on_the_viewer_in_use_and_on_those_that_ask() {
    let (v1, v2) = (ViewerId(1), ViewerId(2));
    let mut s = audio_session();
    app_with_window(&mut s);
    let out = s.handle(Event::FromApp(APP, open_audio()));
    assert!(out.is_empty(), "no viewers yet: {out:?}");
    assert_eq!(routing(&attach(&mut s, v1)), [(v1, true)]);
    // The second viewer to attach drives, so it plays; the first stops.
    let out = attach(&mut s, v2);
    assert!(out.contains(&Effect::ToViewer(
        v2,
        V::AudioStart(vp::AudioStart { stream: 1, window: 1, rate: 48_000, channels: 1, codec: vp::AudioCodec::Opus, name: "Beep".into() })
    )));
    assert_eq!(routing(&out), [(v1, false), (v2, true)]);
    // 25 ms: two packets, 10 ms apart, to the driving viewer only; 5 ms waits.
    let data = |pts_us, ms| Event::FromApp(APP, AppMessage::AudioData { stream: 7, pts_us, samples: samples(ms, 0.25) });
    assert_eq!(packets(&s.handle(data(1_000_000, 25))), [(v2, 1, 1_000_000), (v2, 2, 1_010_000)]);
    // Using the first viewer moves the audio to it.
    let input = vp::Input { seq: 1, window: 1, event: InputEvent::PointerMotion { x: 1.0, y: 1.0 } };
    let out = s.handle(Event::FromViewer(v1, ViewerMessage::Input(input)));
    assert_eq!(routing(&out), [(v1, true), (v2, false)]);
    assert_eq!(packets(&s.handle(data(1_025_000, 5))), [(v1, 3, 1_020_000)]);
    // A viewer that asks to always play gets the same packets too.
    assert_eq!(routing(&s.handle(Event::FromViewer(v2, ViewerMessage::AudioPreference { always: true }))), [(v2, true)]);
    assert_eq!(packets(&s.handle(data(1_030_000, 10))), [(v1, 4, 1_030_000), (v2, 4, 1_030_000)]);
    // When the driving viewer goes, the other one used most recently drives.
    s.handle(Event::FromViewer(v2, ViewerMessage::AudioPreference { always: false }));
    assert_eq!(routing(&s.handle(Event::ViewerGone(v1))), [(v2, true)]);
}

#[test]
fn with_no_one_listening_nothing_is_encoded_and_numbers_go_on() {
    let mut s = audio_session();
    app_with_window(&mut s);
    s.handle(Event::FromApp(APP, open_audio()));
    let data = |pts_us| Event::FromApp(APP, AppMessage::AudioData { stream: 7, pts_us, samples: samples(10, 0.1) });
    assert!(packets(&s.handle(data(0))).is_empty());
    attach(&mut s, VIEWER);
    assert_eq!(packets(&s.handle(data(10_000))), [(VIEWER, 2, 10_000)], "the viewer sees packet 1 as lost");
}

#[test]
fn streams_are_announced_ended_and_checked() {
    let mut s = audio_session();
    app_with_window(&mut s);
    attach(&mut s, VIEWER);
    s.handle(Event::FromApp(APP, open_audio()));
    assert_eq!(s.handle(Event::FromApp(APP, AppMessage::AudioClose { stream: 7 })), [Effect::ToViewer(VIEWER, V::AudioEnd { stream: 1 })]);
    s.handle(Event::FromApp(APP, open_audio()));
    let out = s.handle(Event::AppGone(APP));
    assert!(out.contains(&Effect::ToViewer(VIEWER, V::AudioEnd { stream: 2 })), "{out:?}");
    // Half a sample frame of stereo, and an unknown stream, close the app.
    let mut s = audio_session();
    app_with_window(&mut s);
    s.handle(Event::FromApp(
        APP,
        AppMessage::AudioOpen(ap::AudioOpen { stream: 1, window: 0, rate: 48_000, channels: 2, name: String::new() }),
    ));
    let odd = AppMessage::AudioData { stream: 1, pts_us: 0, samples: Bytes::from_static(&[0; 4]) };
    assert!(matches!(&s.handle(Event::FromApp(APP, odd))[..], [Effect::CloseApp(APP, _)]));
    let mut s = audio_session();
    app_with_window(&mut s);
    let unknown = AppMessage::AudioData { stream: 9, pts_us: 0, samples: samples(10, 0.0) };
    assert!(matches!(&s.handle(Event::FromApp(APP, unknown))[..], [Effect::CloseApp(APP, _)]));
    // A host without a codec refuses streams.
    let mut s = session();
    app_with_window(&mut s);
    assert!(matches!(&s.handle(Event::FromApp(APP, open_audio()))[..], [Effect::CloseApp(APP, _)]));
}

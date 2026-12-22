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
        whole: None,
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

fn app_with_window<S: SharedMemory, A: AudioCodec>(s: &mut Session<Uncompressed, S, A>) {
    s.handle(Event::AppConnected(APP));
    let out = s.handle(Event::FromApp(APP, AppMessage::Hello { version: VERSION, app_id: "test".into() }));
    assert_eq!(out[0], Effect::ToApp(APP, ap::HostMessage::Welcome { version: VERSION, gpu_formats: vec![] }));
    assert!(matches!(out[1], Effect::ToApp(APP, ap::HostMessage::Theme(_))), "the session's records follow");
    s.handle(Event::FromApp(
        APP,
        AppMessage::CreateWindow(ap::NewWindow { window: 1, title: "T".into(), width: 4, height: 4, ..Default::default() }),
    ));
}

fn attach<S: SharedMemory, A: AudioCodec>(s: &mut Session<Uncompressed, S, A>, viewer: ViewerId) -> Vec<Effect> {
    s.handle(Event::ViewerConnected(viewer));
    s.handle(Event::FromViewer(
        viewer,
        ViewerMessage::Hello {
            version: VERSION,
            name: "v".into(),
            tiles: None,
            control: false,
            proof: Vec::new(),
            code: String::new(),
            own_seat: false,
            shared_pictures: false,
            passed_buffers: None,
            lossy_frames: false,
            non_visual: false,
        },
    ))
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
    assert_eq!(
        out[1],
        Effect::ToViewer(
            VIEWER,
            V::WindowAdded(pw_proto::vp::AddedWindow {
                window: 1,
                title: "T".into(),
                width: 4,
                height: 4,
                app_id: "test".into(),
                ..Default::default()
            })
        )
    );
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
            Effect::ToApp(APP, ap::HostMessage::Input { window: 1, serial, event: InputEvent::PointerMotion { x, .. }, .. }) => {
                (*serial, *x)
            }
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
    let out = s.handle(Event::FromViewer(
        VIEWER,
        ViewerMessage::ResizeWindow { window: 1, width: 300, height: 200, states: Default::default(), scale: 1.0 },
    ));
    assert_eq!(
        out,
        [Effect::ToApp(APP, ap::HostMessage::Configure { window: 1, width: 300, height: 200, scale: 1.0, states: Default::default() })]
    );
    let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::CloseWindow { window: 1 }));
    assert_eq!(out, [Effect::ToApp(APP, ap::HostMessage::CloseRequested { window: 1 })]);
}

#[test]
fn an_app_past_its_window_limit_is_closed() {
    let limits = Limits { windows: WindowLimits { per_app: 1, total: 10 }, ..Limits::default() };
    let mut s = session().with_limits(limits);
    app_with_window(&mut s);
    let second = AppMessage::CreateWindow(ap::NewWindow { window: 2, width: 4, height: 4, ..Default::default() });
    assert!(matches!(&s.handle(Event::FromApp(APP, second))[..], [Effect::CloseApp(APP, why)] if why.contains("1 windows")));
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
    let out = s.handle(Event::FromApp(
        APP,
        AppMessage::CreateWindow(ap::NewWindow { window: 1, title: String::new(), width: 4, height: 4, ..Default::default() }),
    ));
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
        whole: None,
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
    s.handle(Event::FromApp(
        APP,
        AppMessage::CreateWindow(ap::NewWindow { window: 1, title: "T".into(), width: 4, height: 4, ..Default::default() }),
    ));
    assert!(s.handle(Event::FromApp(APP, AppMessage::AddBuffer { buffer: 5, gpu: None })).is_empty());
    let region = Region { x: 0, y: 0, width: 4, height: 4, source: Source::Shared { buffer: 5, offset: 0, stride: 16 } };
    let commit = AppMessage::Commit(Commit {
        whole: None,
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

/// Shared memory, and GPU buffers, whose every byte is the buffer's number.
#[derive(Default)]
struct Numbered {
    staged: ap::BufferId,
}

impl SharedMemory for Numbered {
    fn read(&mut self, _: AppId, buffer: ap::BufferId, _: u64, dst: &mut [u8]) -> Result<(), String> {
        dst.fill(buffer as u8);
        Ok(())
    }

    fn stage_gpu(&mut self, _: AppId, buffer: ap::BufferId, _: PixelFormat, _: [u32; 4], _: usize) -> Result<(), String> {
        self.staged = buffer;
        Ok(())
    }

    fn read_staged(&mut self, _: usize, _: u64, dst: &mut [u8]) -> Result<(), String> {
        dst.fill(self.staged as u8);
        Ok(())
    }

    /// Every buffer is also an 8x4 GPU buffer in layout 7.
    fn gpu_layout(&self, _: AppId, _: ap::BufferId) -> Option<(PixelFormat, u64)> {
        Some((PixelFormat::Bgrx8888, 7))
    }

    fn gpu_buffer(&self, _: AppId, _: ap::BufferId) -> Option<ap::GpuBuffer> {
        let planes = vec![ap::GpuPlane { offset: 0, stride: 32 }];
        Some(ap::GpuBuffer { width: 8, height: 4, format: PixelFormat::Bgrx8888, layout: 7, planes })
    }
}

/// A 4x4 whole-buffer commit (draft 38) to window 1 from `buffer`, `damage` its rectangles.
fn whole(buffer: ap::BufferId, damage: Vec<Region>) -> AppMessage {
    AppMessage::Commit(Commit {
        whole: Some(Source::Shared { buffer, offset: 0, stride: 16 }),
        regions: damage,
        window: 1,
        width: 4,
        height: 4,
        scale: 1.0,
        format: PixelFormat::Bgrx8888,
        input_serial: 0,
        pts_us: 0,
    })
}

/// How many commits to window 1 were released.
fn copied(out: &[Effect]) -> usize {
    out.iter().filter(|e| matches!(e, Effect::ToApp(APP, ap::HostMessage::CommitCopied { window: 1 }))).count()
}

/// Draft 38: a whole-buffer commit stays in the app's buffer until
/// something reads the picture (a viewer about to be sent it, a colour
/// pick, the buffer's removal); one replaced first is released uncopied,
/// and the window's going releases what it held. A `CommitCopied` each.
#[test]
fn whole_buffer_commits_are_held_until_something_reads_them() {
    let mut s = Session::with_shared_memory(Uncompressed, Numbered::default());
    app_with_window(&mut s);
    // No viewer: held, nothing copied; the next replaces it, released uncopied.
    assert_eq!(copied(&s.handle(Event::FromApp(APP, whole(5, vec![])))), 0);
    assert_eq!(copied(&s.handle(Event::FromApp(APP, whole(6, vec![])))), 1);
    assert_eq!(s.windows().copied_bytes(), 0);
    // A viewer attaching takes the newest in: its frame, and the release.
    let out = attach(&mut s, VIEWER);
    assert_eq!((frames(&out).len(), copied(&out)), (1, 1));
    assert_eq!(s.windows().get(1).unwrap().picture.as_ref().unwrap().pixels.row(0), &[6; 16]);
    assert_eq!(s.windows().copied_bytes(), 64);
    // With a viewer that has room, each commit's taken in at once.
    let row = Region { x: 0, y: 1, width: 4, height: 1, source: Source::Inline(Bytes::new()) };
    let out = s.handle(Event::FromApp(APP, whole(7, vec![row.clone()])));
    assert_eq!((frames(&out).len(), copied(&out)), (1, 1));
    assert_eq!(s.windows().copied_bytes(), 64 + 16, "only the damage");
    // Gone: a colour pick takes the held picture in.
    s.handle(Event::ViewerGone(VIEWER));
    s.handle(Event::FromApp(APP, whole(8, vec![row.clone()])));
    let control = ViewerId(9);
    s.handle(Event::ViewerConnected(control));
    s.handle(Event::FromViewer(
        control,
        ViewerMessage::Hello {
            version: VERSION,
            name: "hostctl".into(),
            tiles: None,
            control: true,
            proof: Vec::new(),
            code: String::new(),
            own_seat: false,
            shared_pictures: false,
            passed_buffers: None,
            lossy_frames: false,
            non_visual: false,
        },
    ));
    let pick =
        vp::ControlRequest { id: 1, command: Some(vp::control_request::Command::PickColor(vp::PickColor { window: 1, x: 0, y: 1 })) };
    let out = s.handle(Event::FromViewer(control, ViewerMessage::Control(pick)));
    assert_eq!(copied(&out), 1);
    assert!(
        out.iter().any(
            |e| matches!(e, Effect::ToViewer(_, V::ControlReply(r)) if r.result == Some(vp::control_reply::Result::Color(0x080808ff)))
        )
    );
    // Its buffer removed: taken in, then released, before the buffer's forgotten.
    s.handle(Event::FromApp(APP, whole(9, vec![row.clone()])));
    let out = s.handle(Event::FromApp(APP, AppMessage::RemoveBuffer { buffer: 9 }));
    assert_eq!(out, [Effect::ToApp(APP, ap::HostMessage::CommitCopied { window: 1 }), Effect::ForgetBuffer(APP, 9)]);
    assert_eq!(s.windows().get(1).unwrap().picture.as_ref().unwrap().pixels.row(1), &[9; 16]);
    // Another buffer's removal leaves a held picture alone.
    s.handle(Event::FromApp(APP, whole(10, vec![row])));
    assert_eq!(s.handle(Event::FromApp(APP, AppMessage::RemoveBuffer { buffer: 11 })), [Effect::ForgetBuffer(APP, 11)]);
    // The window destroyed: released uncopied.
    let before = s.windows().copied_bytes();
    let out = s.handle(Event::FromApp(APP, AppMessage::DestroyWindow { window: 1 }));
    assert_eq!(copied(&out), 1);
    assert_eq!(s.windows().copied_bytes(), before);
}

/// A held picture waits while its viewer has MAX_UNACKED frames unacknowledged.
#[test]
fn a_held_picture_waits_for_room_in_flight() {
    let mut s = Session::with_shared_memory(Uncompressed, Numbered::default());
    app_with_window(&mut s);
    attach(&mut s, VIEWER);
    for buffer in 1..=MAX_UNACKED as u32 {
        let out = s.handle(Event::FromApp(APP, whole(buffer, vec![])));
        assert_eq!((frames(&out).len(), copied(&out)), (1, 1));
    }
    let out = s.handle(Event::FromApp(APP, whole(99, vec![])));
    assert_eq!((frames(&out).len(), copied(&out)), (0, 0), "no room: held");
    let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::FrameAck { window: 1, seq: 1 }));
    assert_eq!((frames(&out).len(), copied(&out)), (1, 1), "room: taken in");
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
    assert_eq!(out, [Effect::ToViewer(VIEWER, V::A11yUpdate { window: 1, update: change, input_seq: 0, seq: 2 })]);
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

/// Attaches `viewer` as a non-visual viewer (draft 42).
fn attach_non_visual<S: SharedMemory, A: AudioCodec>(s: &mut Session<Uncompressed, S, A>, viewer: ViewerId) -> Vec<Effect> {
    s.handle(Event::ViewerConnected(viewer));
    s.handle(Event::FromViewer(
        viewer,
        ViewerMessage::Hello {
            version: VERSION,
            name: "braille".into(),
            tiles: None,
            control: false,
            proof: Vec::new(),
            code: String::new(),
            own_seat: false,
            shared_pictures: true,
            passed_buffers: Some(vp::PassedBuffers { memory: true, gpu: vec![] }),
            lossy_frames: true,
            non_visual: true,
        },
    ))
}

/// Draft 42: a non-visual viewer is sent trees from the start, without
/// saying its screen reader runs, and goes on getting them if it says it
/// stopped; it's never sent a picture, though it offered to take every kind.
#[test]
fn a_non_visual_viewer_gets_trees_and_never_a_picture() {
    use pw_proto::common::{A11yNodeChange, A11yProperty as P, A11yUpdate};
    let node =
        |id, role: &str, children: Vec<u64>| A11yNodeChange { id, set: vec![P::Role(role.into()), P::Children(children)], cleared: vec![] };
    let mut s = Session::with_shared_memory(Uncompressed, Numbered::default());
    s.handle(Event::ViewerShares(VIEWER));
    app_with_window(&mut s);
    let update =
        A11yUpdate { nodes: vec![node(1, "Window", vec![2]), node(2, "Entry", vec![])], removed: vec![], root: 1, focus: 2, reset: true };
    s.handle(Event::FromApp(APP, AppMessage::A11yUpdate { window: 1, update, input_serial: 0 }));
    s.handle(Event::FromApp(APP, full_commit(5, 0)));
    let out = attach_non_visual(&mut s, VIEWER);
    assert!(out.iter().any(|e| matches!(e, Effect::ToViewer(VIEWER, V::WindowAdded(_)))));
    assert!(
        out.iter().any(
            |e| matches!(e, Effect::ToViewer(VIEWER, V::A11yUpdate { window: 1, update, .. }) if update.reset && update.nodes.len() == 2)
        ),
        "the whole tree at once"
    );
    assert!(frames(&out).is_empty(), "no picture");
    assert_eq!(frame_dones(&out), 1, "the commit taken for it");
    let to_viewer = |out: &[Effect]| {
        out.iter()
            .filter(|e| matches!(e, Effect::ToViewer(..) | Effect::SharePicture { .. } | Effect::PassBuffer { .. }))
            .cloned()
            .collect::<Vec<_>>()
    };
    // Commits of every kind, at a display's pace: nothing reaches it, nothing's read.
    let before = s.windows().copied_bytes();
    let mut now = 0;
    for buffer in 3..=6 {
        now += NON_VISUAL_PACE_US;
        let out = s.handle_at(Event::FromApp(APP, whole(buffer, vec![])), now);
        assert_eq!(to_viewer(&out), [], "commit from buffer {buffer}");
        assert_eq!(frame_dones(&out), 1, "commit from buffer {buffer} taken for it");
        assert_eq!(copied(&out), usize::from(buffer > 3), "the one before released uncopied");
    }
    assert_eq!(s.windows().copied_bytes(), before, "no picture read for it");
    // Its screen reader "stops": trees still flow.
    s.handle(Event::FromViewer(VIEWER, ViewerMessage::ScreenReader { active: false }));
    let change = A11yUpdate {
        nodes: vec![A11yNodeChange { id: 2, set: vec![P::Value("a".into())], cleared: vec![] }],
        removed: vec![],
        root: 1,
        focus: 2,
        reset: false,
    };
    let out = s.handle(Event::FromApp(APP, AppMessage::A11yUpdate { window: 1, update: change, input_serial: 0 }));
    assert!(matches!(&out[..], [Effect::ToViewer(VIEWER, V::A11yUpdate { window: 1, .. })]));
}

/// Draft 42: apps a non-visual viewer is attached to keep drawing, as if it
/// showed their windows, at most once a display's frame: a commit sooner
/// than that waits for a wake-up. Windows it can't show go idle as ever.
#[test]
fn a_non_visual_viewer_takes_commits_at_a_displays_pace() {
    let mut s = session();
    app_with_window(&mut s);
    attach_non_visual(&mut s, VIEWER);
    let out = s.handle_at(Event::FromApp(APP, full_commit(1, 0)), 1_000);
    assert_eq!(frame_dones(&out), 1, "taken at once");
    let out = s.handle_at(Event::FromApp(APP, full_commit(2, 0)), 2_000);
    assert_eq!(frame_dones(&out), 0, "too soon");
    assert!(out.contains(&Effect::WakeAt(1_000 + NON_VISUAL_PACE_US)), "{out:?}");
    // A newer commit meanwhile replaces it; the wake-up takes the newest.
    assert_eq!(frame_dones(&s.handle_at(Event::FromApp(APP, full_commit(3, 0)), 3_000)), 0);
    let out = s.handle_at(Event::Wake, 1_000 + NON_VISUAL_PACE_US);
    assert_eq!(frame_dones(&out), 1);
    assert_eq!(s.taken.get(&1), Some(&3));
    assert!(
        !s.handle_at(Event::Wake, 1_000 + 2 * NON_VISUAL_PACE_US).iter().any(|e| matches!(e, Effect::WakeAt(_))),
        "nothing waits: no wake-up"
    );
    // Hidden: idle.
    s.handle(Event::FromViewer(VIEWER, ViewerMessage::WindowShown { window: 0, shown: false }));
    assert_eq!(frame_dones(&s.handle_at(Event::FromApp(APP, full_commit(4, 0)), 100_000)), 0);
    assert_eq!(frame_dones(&s.handle_at(Event::Wake, 200_000)), 0);
    let out = s.handle_at(Event::FromViewer(VIEWER, ViewerMessage::WindowShown { window: 0, shown: true }), 300_000);
    assert_eq!(frame_dones(&out), 1, "shown again: taken");
}

/// Draft 42: a non-visual viewer changes nothing for the viewers that show
/// windows: they get frames, and apps' buffers pass to one that takes them
/// as if it were alone.
#[test]
fn a_non_visual_viewer_beside_a_visual_one_leaves_its_frames_alone() {
    let mut s = Session::with_shared_memory(Uncompressed, Numbered::default());
    app_with_window(&mut s);
    attach_non_visual(&mut s, ViewerId(2));
    let out = attach(&mut s, VIEWER);
    assert_eq!(frames(&out).len(), 0, "nothing committed yet");
    let out = s.handle_at(Event::FromApp(APP, whole(1, vec![])), 1_000);
    let f = frames(&out);
    assert_eq!(f.len(), 1);
    assert!(out.iter().all(|e| !matches!(e, Effect::ToViewer(ViewerId(2), V::Frame(_)))));
    assert_eq!(frame_dones(&out), 1, "one FrameDone, whoever took it first");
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
    // Streams past the app's limit close it (the protocol's floor is 64).
    let mut s = audio_session().with_limits(Limits { streams_per_app: 1, ..Limits::default() });
    app_with_window(&mut s);
    assert!(!matches!(&s.handle(Event::FromApp(APP, open_audio()))[..], [Effect::CloseApp(..)]));
    let second = AppMessage::AudioOpen(ap::AudioOpen { stream: 8, window: 1, rate: 48_000, channels: 1, name: String::new() });
    assert!(matches!(&s.handle(Event::FromApp(APP, second))[..], [Effect::CloseApp(APP, why)] if why.contains("1 audio streams")));
    // A host without a codec refuses streams.
    let mut s = session();
    app_with_window(&mut s);
    assert!(matches!(&s.handle(Event::FromApp(APP, open_audio()))[..], [Effect::CloseApp(APP, _)]));
}

mod v0 {
    use super::*;
    use pw_proto::common::{Capability, Menu, MenuItem, Rect, Selection, TextField, Theme, WindowRole};

    const V1: ViewerId = ViewerId(1);
    const V2: ViewerId = ViewerId(2);

    fn to_viewer(out: &[Effect], viewer: ViewerId) -> Vec<&V> {
        out.iter()
            .filter_map(|e| {
                if let Effect::ToViewer(v, m) = e
                    && *v == viewer
                {
                    Some(m)
                } else {
                    None
                }
            })
            .collect()
    }

    fn to_app(out: &[Effect]) -> Vec<&ap::HostMessage> {
        out.iter().filter_map(|e| if let Effect::ToApp(_, m) = e { Some(m) } else { None }).collect()
    }

    fn input(s: &mut Session<Uncompressed>, viewer: ViewerId, seq: u64, now: u64) -> Vec<Effect> {
        let i = vp::Input { seq, window: 1, event: InputEvent::PointerMotion { x: 1.0, y: 1.0 } };
        s.handle_at(Event::FromViewer(viewer, ViewerMessage::Input(i)), now)
    }

    #[test]
    fn dialogs_announce_their_parent_and_go_with_it() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, V1);
        let dialog = ap::NewWindow {
            window: 2,
            width: 4,
            height: 4,
            role: WindowRole::Dialog,
            parent: 1,
            offset: Some((8.0, 9.0)),
            ..Default::default()
        };
        let out = s.handle(Event::FromApp(APP, AppMessage::CreateWindow(dialog)));
        assert!(
            matches!(&out[..], [Effect::ToViewer(V1, V::WindowAdded(a))] if a.parent == 1 && a.offset == Some((8.0, 9.0)) && a.role == WindowRole::Dialog)
        );
        let out = s.handle(Event::FromApp(APP, AppMessage::DestroyWindow { window: 1 }));
        let removed: Vec<_> = to_viewer(&out, V1)
            .into_iter()
            .filter_map(|m| if let V::WindowRemoved { window } = m { Some(*window) } else { None })
            .collect();
        assert_eq!(removed, [2, 1], "the dialog first, then its parent");
    }

    #[test]
    fn menus_go_to_the_driving_viewer_and_only_it_answers() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, V1);
        attach(&mut s, V2); // V2 drives
        let menu = Menu { items: vec![MenuItem { id: 4, label: "Copy".into(), ..Default::default() }] };
        let anchor = Rect { x: 1.0, y: 1.0, width: 1.0, height: 1.0 };
        let out = s.handle(Event::FromApp(APP, AppMessage::ShowMenu { window: 1, menu: 7, items: menu, anchor, input_serial: 0 }));
        assert!(to_viewer(&out, V1).is_empty());
        assert!(matches!(to_viewer(&out, V2)[..], [V::ShowMenu { menu: 7, .. }]));
        assert!(s.handle(Event::FromViewer(V1, ViewerMessage::MenuChoice { window: 1, menu: 7, item: 4 })).is_empty(), "not shown there");
        let out = s.handle(Event::FromViewer(V2, ViewerMessage::MenuChoice { window: 1, menu: 7, item: 4 }));
        assert_eq!(to_app(&out), [&ap::HostMessage::MenuChosen { window: 1, menu: 7, item: 4 }]);
        // A menu open on a viewer that leaves is closed.
        let menu = Menu { items: vec![MenuItem { id: 1, ..Default::default() }] };
        s.handle(Event::FromApp(APP, AppMessage::ShowMenu { window: 1, menu: 8, items: menu, anchor, input_serial: 0 }));
        let out = s.handle(Event::ViewerGone(V2));
        assert!(to_app(&out).contains(&&ap::HostMessage::MenuClosed { window: 1, menu: 8 }));
    }

    #[test]
    fn apps_actions_reach_viewers_by_app_id_and_invoking_one_reaches_its_app() {
        use pw_proto::common::AppAction;
        const APP2: AppId = AppId(2);
        let action = |id: &str| AppAction { id: id.into(), label: format!("Do {id}") };
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, V1);
        let out = s.handle(Event::FromApp(APP, AppMessage::SetActions { actions: vec![action("new")] }));
        let told = V::AppActions { app_id: "test".into(), actions: vec![action("new")] };
        assert_eq!(to_viewer(&out, V1), [&told]);
        let out = attach(&mut s, V2);
        assert!(to_viewer(&out, V2).contains(&&told), "told after attaching");
        // V2 attached last, so drives; V1 invoking takes the session over,
        // and the app gets a token for the window it opens.
        let out = s.handle(Event::FromViewer(V1, ViewerMessage::InvokeAction { app_id: "test".into(), action: "new".into() }));
        let [ap::HostMessage::ActionInvoked { action: invoked, token }] = &to_app(&out)[..] else { panic!("{out:?}") };
        assert_eq!(invoked, "new");
        assert_eq!(token.len(), 32, "a token was minted");
        let out = s.handle(Event::FromApp(APP, AppMessage::Activate { window: 1, token: token.clone() }));
        assert!(to_viewer(&out, V1).contains(&&V::FocusWindow { window: 1 }), "the token is V1's");
        for (app_id, action) in [("test", "nope"), ("other", "new")] {
            let out = s.handle(Event::FromViewer(V1, ViewerMessage::InvokeAction { app_id: app_id.into(), action: action.into() }));
            assert!(to_app(&out).is_empty(), "{app_id} {action}: no such action");
        }
        // A second connection of the same app id: its actions are shown,
        // invokes go to it, and when it goes the first's are shown again.
        s.handle(Event::AppConnected(APP2));
        s.handle(Event::FromApp(APP2, AppMessage::Hello { version: VERSION, app_id: "test".into() }));
        let out = s.handle(Event::FromApp(APP2, AppMessage::SetActions { actions: vec![action("other")] }));
        assert_eq!(to_viewer(&out, V2), [&V::AppActions { app_id: "test".into(), actions: vec![action("other")] }]);
        let out = s.handle(Event::FromViewer(V1, ViewerMessage::InvokeAction { app_id: "test".into(), action: "other".into() }));
        assert!(out.iter().any(|e| matches!(e, Effect::ToApp(APP2, ap::HostMessage::ActionInvoked { .. }))), "{out:?}");
        let out = s.handle(Event::AppGone(APP2));
        assert_eq!(to_viewer(&out, V2), [&told], "the first's again");
        let out = s.handle(Event::FromApp(APP, AppMessage::SetActions { actions: Vec::new() }));
        assert_eq!(to_viewer(&out, V2), [&V::AppActions { app_id: "test".into(), actions: Vec::new() }], "none now");
        let out = attach(&mut s, ViewerId(3));
        assert!(!to_viewer(&out, ViewerId(3)).iter().any(|m| matches!(m, V::AppActions { .. })), "none to tell");
    }

    #[test]
    fn a_windows_icon_reaches_its_viewers_and_those_attaching_later() {
        use pw_proto::common::{Icon, IconImage};
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, V1);
        let icon = Icon { images: vec![IconImage { width: 1, height: 1, pixels: vec![1, 2, 3, 4].into() }] };
        let out = s.handle(Event::FromApp(APP, AppMessage::SetWindowIcon { window: 1, icon: icon.clone() }));
        assert_eq!(to_viewer(&out, V1), [&V::WindowIcon { window: 1, icon: icon.clone() }]);
        let out = attach(&mut s, V2);
        assert!(to_viewer(&out, V2).contains(&&V::WindowIcon { window: 1, icon }), "told after attaching");
        let out = s.handle(Event::FromApp(APP, AppMessage::SetWindowIcon { window: 1, icon: Icon::default() }));
        assert_eq!(to_viewer(&out, V2), [&V::WindowIcon { window: 1, icon: Icon::default() }], "taken away");
        let out = attach(&mut s, ViewerId(3));
        assert!(!to_viewer(&out, ViewerId(3)).iter().any(|m| matches!(m, V::WindowIcon { .. })), "none to tell");
        let out = s.handle(Event::FromApp(APP, AppMessage::SetWindowIcon { window: 9, icon: Icon::default() }));
        assert!(!out.iter().any(|e| matches!(e, Effect::ToViewer(_, V::WindowIcon { .. }))), "no such window");
    }

    #[test]
    fn a_menu_bars_choices_come_from_the_driving_viewer_and_only_its_items() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, V1);
        attach(&mut s, V2); // V2 drives
        use pw_proto::common::MenuItemKind;
        let item = |id, kind: MenuItemKind, disabled| MenuItem { id, label: "x".into(), kind: kind as i32, disabled, ..Default::default() };
        let edit = Menu {
            items: vec![
                item(4, MenuItemKind::Normal, false),
                item(5, MenuItemKind::Normal, true),
                item(6, MenuItemKind::Separator, false),
                MenuItem {
                    submenu: Some(Menu { items: vec![item(9, MenuItemKind::Normal, false)] }),
                    ..item(8, MenuItemKind::Submenu, true)
                },
            ],
        };
        let bar = Menu { items: vec![MenuItem { submenu: Some(edit), ..item(1, MenuItemKind::Submenu, false) }] };
        let out = s.handle(Event::FromApp(APP, AppMessage::SetMenuBar { window: 1, menu: bar }));
        assert_eq!(to_viewer(&out, V1).len(), 1, "every viewer shows the bar");
        let choose = |s: &mut Session<Uncompressed>, viewer, item| {
            s.handle(Event::FromViewer(viewer, ViewerMessage::MenuBarChoice { window: 1, item }))
        };
        assert!(choose(&mut s, V1, 4).is_empty(), "not driving");
        assert_eq!(to_app(&choose(&mut s, V2, 4)), [&ap::HostMessage::MenuBarChosen { window: 1, item: 4 }]);
        assert!(to_app(&choose(&mut s, V2, 4)).len() == 1, "chosen again: a bar stays");
        for (id, why) in [
            (5, "disabled"),
            (6, "a separator"),
            (8, "a submenu"),
            (9, "in a disabled submenu"),
            (1, "the bar's own"),
            (77, "not there"),
            (0, "none"),
        ] {
            assert!(to_app(&choose(&mut s, V2, id)).is_empty(), "{why}");
        }
    }

    #[test]
    fn a_menu_bars_choices_reach_only_apps_that_can_tell_them() {
        let mut s = session();
        s.handle(Event::AppConnected(APP));
        s.handle(Event::FromApp(APP, AppMessage::Hello { version: 43, app_id: "old".into() }));
        s.handle(Event::FromApp(
            APP,
            AppMessage::CreateWindow(ap::NewWindow { window: 1, title: "T".into(), width: 4, height: 4, ..Default::default() }),
        ));
        attach(&mut s, V1);
        let bar = Menu { items: vec![MenuItem { id: 4, label: "Quit".into(), ..Default::default() }] };
        s.handle(Event::FromApp(APP, AppMessage::SetMenuBar { window: 1, menu: bar }));
        let out = s.handle(Event::FromViewer(V1, ViewerMessage::MenuBarChoice { window: 1, item: 4 }));
        assert!(to_app(&out).is_empty(), "draft 43 has no MenuBarChosen: {out:?}");
    }

    #[test]
    fn the_text_field_follows_the_driving_viewer() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, V1);
        attach(&mut s, V2); // V2 drives
        let field = TextField { enabled: true, before: "abc".into(), revision: 3, ..Default::default() };
        let out = s.handle(Event::FromApp(APP, AppMessage::SetTextField { window: 1, field: field.clone(), input_serial: 0 }));
        assert!(to_viewer(&out, V1).is_empty());
        assert!(matches!(to_viewer(&out, V2)[..], [V::TextField { .. }]));
        // V1 is used: it drives now, and gets the field.
        let out = input(&mut s, V1, 1, 10);
        assert!(to_viewer(&out, V1).iter().any(|m| matches!(m, V::TextField { field: f, .. } if *f == field)));
    }

    #[test]
    fn records_reach_apps_and_viewers_and_the_layout_has_one_authority() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, V1);
        attach(&mut s, V2);
        let theme = Theme { color_scheme: pw_proto::common::ColorScheme::Dark as i32, ..Default::default() };
        let out = s.handle(Event::FromViewer(V1, ViewerMessage::SetTheme(Box::new(theme.clone()))));
        assert!(to_app(&out).contains(&&ap::HostMessage::Theme(Box::new(theme.clone()))));
        assert!(to_viewer(&out, V2).contains(&&V::Theme(Box::new(theme))));
        // V1 claims the layout; V2's write is ignored, V1's goes to both.
        let out = s.handle(Event::FromViewer(V1, ViewerMessage::ClaimLayout));
        assert!(matches!(to_viewer(&out, V1)[..], [V::Layout { authority: true, .. }]));
        let record = vp::LayoutRecord {
            workspaces: vec![vp::Workspace {
                id: 1,
                tiles: Some(vp::LayoutNode { node: Some(vp::layout_node::Node::Window(1)) }),
                ..Default::default()
            }],
            active_workspace: 1,
            focus: 1,
            ..Default::default()
        };
        assert!(s.handle(Event::FromViewer(V2, ViewerMessage::SetLayout(record.clone()))).is_empty());
        let out = s.handle(Event::FromViewer(V1, ViewerMessage::SetLayout(record.clone())));
        assert!(to_viewer(&out, V2).contains(&&V::Layout { record, authority: false }));
        // The window goes: so does it from the layout.
        let out = s.handle(Event::FromApp(APP, AppMessage::DestroyWindow { window: 1 }));
        assert!(
            to_viewer(&out, V2)
                .iter()
                .any(|m| matches!(m, V::Layout { record, .. } if record.focus == 0 && record.workspaces[0].tiles.is_none()))
        );
    }

    #[test]
    fn activation_tokens_come_from_recent_input_on_the_driving_viewer_and_work_once() {
        let mut s = session().with_token_key([42; 32]);
        app_with_window(&mut s);
        attach(&mut s, V1);
        input(&mut s, V1, 1, 1_000_000);
        let out = s.handle_at(Event::FromApp(APP, AppMessage::RequestActivationToken { request: 1, input_serial: 1 }), 1_100_000);
        let [ap::HostMessage::ActivationToken { request: 1, token: Some(token) }] = to_app(&out)[..] else { panic!("{out:?}") };
        let token = token.clone();
        let out = s.handle(Event::FromApp(APP, AppMessage::Activate { window: 1, token: token.clone() }));
        assert_eq!(to_viewer(&out, V1), [&V::FocusWindow { window: 1 }]);
        let out = s.handle(Event::FromApp(APP, AppMessage::Activate { window: 1, token }));
        assert_eq!(to_viewer(&out, V1), [&V::DemandsAttention { window: 1 }], "spent");
        // Input too old for a token.
        let out = s.handle_at(Event::FromApp(APP, AppMessage::RequestActivationToken { request: 2, input_serial: 1 }), 20_000_000);
        assert_eq!(to_app(&out), [&ap::HostMessage::ActivationToken { request: 2, token: None }]);
    }

    /// hostctl token (draft 31): a token for a launch, from any recent input
    /// on the driving viewer; the launched app spends it like its own.
    #[test]
    fn the_control_channel_mints_tokens_for_launches_from_recent_input() {
        use vp::{control_reply::Result as R, control_request::Command};
        const CTL: ViewerId = ViewerId(7);
        let mut s = session().with_token_key([9; 32]);
        app_with_window(&mut s);
        attach(&mut s, V1);
        s.handle(Event::ViewerConnected(CTL));
        let hello = ViewerMessage::Hello {
            version: VERSION,
            name: "hostctl".into(),
            tiles: None,
            control: true,
            proof: Vec::new(),
            code: String::new(),
            own_seat: false,
            shared_pictures: false,
            passed_buffers: None,
            lossy_frames: false,
            non_visual: false,
        };
        s.handle(Event::FromViewer(CTL, hello));
        let mint = |s: &mut Session<Uncompressed>, id, at| {
            let request = vp::ControlRequest { id, command: Some(Command::MintActivationToken(vp::MintActivationToken {})) };
            let out = s.handle_at(Event::FromViewer(CTL, ViewerMessage::Control(request)), at);
            match &to_viewer(&out, CTL)[..] {
                [V::ControlReply(vp::ControlReply { result: Some(r), .. })] => r.clone(),
                other => panic!("{other:?}"),
            }
        };
        assert!(matches!(mint(&mut s, 1, 1_000_000), R::Error(_)), "no input yet: nothing to mint from");
        input(&mut s, V1, 1, 2_000_000);
        let R::ActivationToken(token) = mint(&mut s, 2, 3_000_000) else { panic!("a token") };
        let out = s.handle(Event::FromApp(APP, AppMessage::Activate { window: 1, token }));
        assert_eq!(to_viewer(&out, V1), [&V::FocusWindow { window: 1 }], "the launched app takes focus with it");
        assert!(matches!(mint(&mut s, 3, 2_000_000 + crate::v0::TOKEN_INPUT_AGE_US + 1), R::Error(_)), "input too old");
        // Apps ask with RequestActivationToken instead.
        let request = vp::ControlRequest { id: 4, command: Some(Command::MintActivationToken(vp::MintActivationToken {})) };
        let out = s.handle(Event::FromApp(APP, AppMessage::HostControl(request)));
        assert!(
            matches!(&to_app(&out)[..], [ap::HostMessage::HostControlReply(vp::ControlReply { result: Some(R::Error(_)), .. })]),
            "{out:?}"
        );
    }

    #[test]
    fn recent_input_keeps_its_last_entries() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, V1);
        for seq in 1..=(crate::v0::RECENT_INPUTS as u64 + 50) {
            input(&mut s, V1, seq, seq * 1_000);
        }
        assert_eq!(s.recent_input.len(), crate::v0::RECENT_INPUTS);
        assert_eq!(s.recent_input.back().map(|r| r.0), Some(crate::v0::RECENT_INPUTS as u64 + 50), "the newest kept");
    }

    #[test]
    fn menus_and_tokens_have_limits_per_window_and_per_app() {
        let limits = Limits { menus_per_window: 2, tokens_per_app: 2, ..Limits::default() };
        let mut s = session().with_token_key([7; 32]).with_limits(limits);
        app_with_window(&mut s);
        attach(&mut s, V1);
        let anchor = Rect { x: 1.0, y: 1.0, width: 1.0, height: 1.0 };
        let show = |menu| AppMessage::ShowMenu { window: 1, menu, items: Menu::default(), anchor, input_serial: 0 };
        assert!(matches!(to_viewer(&s.handle(Event::FromApp(APP, show(1))), V1)[..], [V::ShowMenu { menu: 1, .. }]));
        assert!(matches!(to_viewer(&s.handle(Event::FromApp(APP, show(2))), V1)[..], [V::ShowMenu { menu: 2, .. }]));
        let out = s.handle(Event::FromApp(APP, show(3)));
        assert_eq!(to_app(&out), [&ap::HostMessage::MenuClosed { window: 1, menu: 3 }], "past the limit: answered closed");
        assert!(to_viewer(&out, V1).is_empty());
        assert!(!to_viewer(&s.handle(Event::FromApp(APP, show(2))), V1).is_empty(), "showing one again is fine");

        // Tokens: the app's oldest goes when it mints past its limit.
        input(&mut s, V1, 1, 1_000_000);
        let mut tokens = Vec::new();
        for request in 1..=3 {
            let out = s.handle_at(
                Event::FromApp(APP, AppMessage::RequestActivationToken { request, input_serial: 1 }),
                1_000_000 + u64::from(request),
            );
            let [ap::HostMessage::ActivationToken { token: Some(t), .. }] = to_app(&out)[..] else { panic!("{out:?}") };
            tokens.push(t.clone());
        }
        let activate = |s: &mut Session<Uncompressed>, token: &str| {
            let out = s.handle(Event::FromApp(APP, AppMessage::Activate { window: 1, token: token.into() }));
            to_viewer(&out, V1) == [&V::FocusWindow { window: 1 }]
        };
        assert!(!activate(&mut s, &tokens[0]), "the oldest was dropped");
        assert!(activate(&mut s, &tokens[1]) && activate(&mut s, &tokens[2]));
    }

    #[test]
    fn the_clipboard_is_copied_from_the_app_and_served_to_others() {
        const APP2: AppId = AppId(2);
        let mut s = session();
        app_with_window(&mut s);
        s.handle(Event::AppConnected(APP2));
        s.handle(Event::FromApp(APP2, AppMessage::Hello { version: VERSION, app_id: "other".into() }));
        attach(&mut s, V1);
        let out = s.handle(Event::FromApp(
            APP,
            AppMessage::ClipboardOffer { selection: Selection::Clipboard, types: vec!["text/plain".into()], sensitive: false },
        ));
        let request = out
            .iter()
            .find_map(|e| if let Effect::ToApp(APP, ap::HostMessage::ClipboardRequest { request, .. }) = e { Some(*request) } else { None })
            .expect("fetched from the app at once");
        assert!(out.contains(&Effect::ToApp(
            APP2,
            ap::HostMessage::ClipboardOffered { selection: Selection::Clipboard, types: vec!["text/plain".into()] }
        )));
        assert!(to_viewer(&out, V1).iter().any(|m| matches!(m, V::ClipboardOffered { .. })), "synced to the driving viewer's device");
        s.handle(Event::FromApp(APP, AppMessage::ClipboardData { request, data: Some(Bytes::from_static(b"copied")) }));
        s.handle(Event::AppGone(APP));
        let out = s.handle(Event::FromApp(
            APP2,
            AppMessage::ClipboardRead { request: 9, selection: Selection::Clipboard, mime: "text/plain".into() },
        ));
        assert_eq!(
            to_app(&out),
            [&ap::HostMessage::ClipboardContents { request: 9, data: Some(Bytes::from_static(b"copied")) }],
            "it outlived its app"
        );
    }

    #[test]
    fn the_control_channel_lists_windows_reads_pixels_and_grants_capabilities() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, V1);
        s.handle(Event::FromApp(APP, full_commit(0x40, 0)));
        let list = vp::ControlRequest { id: 1, command: Some(vp::control_request::Command::ListWindows(vp::ListWindows {})) };
        let out = s.handle(Event::FromViewer(V1, ViewerMessage::Control(list)));
        let [V::ControlReply(reply)] = to_viewer(&out, V1)[..] else { panic!("{out:?}") };
        assert!(
            matches!(&reply.result, Some(vp::control_reply::Result::Windows(l)) if l.windows.len() == 1 && l.windows[0].app_id == "test")
        );
        let pick =
            vp::ControlRequest { id: 2, command: Some(vp::control_request::Command::PickColor(vp::PickColor { window: 1, x: 0, y: 0 })) };
        let out = s.handle(Event::FromViewer(V1, ViewerMessage::Control(pick)));
        let [V::ControlReply(reply)] = to_viewer(&out, V1)[..] else { panic!("{out:?}") };
        assert_eq!(reply.result, Some(vp::control_reply::Result::Color(0x404040ff)));
        let out = s.handle(Event::FromApp(
            APP,
            AppMessage::RequestCapability { scope: Default::default(), capability: Capability::ScreenCapture, reason: String::new() },
        ));
        assert!(to_app(&out).is_empty(), "nobody has decided: no answer yet");
        let set = vp::ControlRequest {
            id: 3,
            command: Some(vp::control_request::Command::SetPermission(vp::SetPermission {
                scope: None,
                app_id: "test".into(),
                capability: Capability::ScreenCapture as i32,
                granted: true,
            })),
        };
        let out = s.handle(Event::FromViewer(V1, ViewerMessage::Control(set)));
        assert_eq!(to_app(&out), [&ap::HostMessage::CapabilityResult { capability: Capability::ScreenCapture, granted: true }]);
        assert!(out.iter().any(|e| matches!(e, Effect::StoreGrants(g) if g.len() == 1)), "kept");
    }
}

mod a11y_tiers {
    use super::*;
    use pw_proto::common::{A11yNode, A11yUpdate};

    const V1: ViewerId = ViewerId(1);

    fn tree(focus: u64) -> AppMessage {
        let a11y = |id, role: &str, children: Vec<u64>| pw_a11y::whole(&A11yNode { id, role: role.into(), children, ..Default::default() });
        let mut run = A11yNode { id: 3, role: "TextRun".into(), value: "ab".into(), character_lengths: vec![1, 1], ..Default::default() };
        run.word_starts = vec![0];
        let nodes = vec![a11y(1, "Window", vec![2, 4]), a11y(2, "TextInput", vec![3]), pw_a11y::whole(&run), a11y(4, "Button", vec![])];
        AppMessage::A11yUpdate { window: 1, update: A11yUpdate { nodes, root: 1, focus, ..Default::default() }, input_serial: 0 }
    }

    fn reading(s: &mut Session<Uncompressed>) {
        attach(s, V1);
        s.handle(Event::FromViewer(V1, ViewerMessage::ScreenReader { active: true }));
    }

    #[test]
    fn focus_moves_go_as_datagrams_too_numbered_like_their_update() {
        let mut s = session();
        app_with_window(&mut s);
        reading(&mut s);
        let out = s.handle(Event::FromApp(APP, tree(2)));
        assert!(out.iter().any(|e| matches!(e, Effect::ToViewer(V1, V::A11yUpdate { seq: 1, .. }))));
        let focus = vp::A11yFocusChanged { window: 1, node: 2, seq: 1 };
        assert!(out.contains(&Effect::DatagramToViewer(V1, vp::HostDatagram::A11yFocus(focus))));
        // Same focus again: no datagram.
        let out = s.handle(Event::FromApp(APP, tree(2)));
        assert!(!out.iter().any(|e| matches!(e, Effect::DatagramToViewer(..))));
    }

    #[test]
    fn geometry_is_asked_of_the_app_only_for_text_runs_it_has() {
        let mut s = session();
        app_with_window(&mut s);
        reading(&mut s);
        s.handle(Event::FromApp(APP, tree(0)));
        let out = s.handle(Event::FromViewer(V1, ViewerMessage::A11yGeometry { window: 1, nodes: vec![3, 4, 99] }));
        assert_eq!(out, [Effect::ToApp(APP, ap::HostMessage::A11yGeometryRequest { window: 1, nodes: vec![3] })]);
        assert!(s.handle(Event::FromViewer(V1, ViewerMessage::A11yGeometry { window: 1, nodes: vec![4] })).is_empty());
    }

    #[test]
    fn system_windows_and_their_announcements_are_marked_and_apps_cant_claim_it() {
        const PROMPT: AppId = AppId(9);
        let mut s = session();
        app_with_window(&mut s);
        reading(&mut s);
        s.handle(Event::SystemAppConnected(PROMPT));
        s.handle(Event::FromApp(PROMPT, AppMessage::Hello { version: VERSION, app_id: "host.permissions".into() }));
        let new = ap::NewWindow { window: 1, title: "Allow screen capture?".into(), width: 300, height: 100, ..Default::default() };
        let out = s.handle(Event::FromApp(PROMPT, AppMessage::CreateWindow(new)));
        let Some(Effect::ToViewer(V1, V::WindowAdded(added))) = out.first() else { panic!("{out:?}") };
        assert!(added.system);
        let prompt = added.window;
        let out = s.handle(Event::FromApp(PROMPT, AppMessage::A11yAnnounce { window: 1, text: "Allow?".into(), assertive: true }));
        assert_eq!(
            out,
            [Effect::ToViewer(V1, V::A11yAnnouncement { window: prompt, text: "Allow?".into(), assertive: true, system: true })]
        );
        let out = s.handle(Event::FromApp(APP, AppMessage::A11yAnnounce { window: 1, text: "Allow?".into(), assertive: true }));
        assert!(matches!(&out[..], [Effect::ToViewer(V1, V::A11yAnnouncement { system: false, .. })]));
        // Viewers without a screen reader hear nothing.
        attach(&mut s, ViewerId(2));
        let out = s.handle(Event::FromApp(APP, AppMessage::A11yAnnounce { window: 1, text: "x".into(), assertive: false }));
        assert!(out.iter().all(|e| !matches!(e, Effect::ToViewer(ViewerId(2), _))));
    }
}

#[test]
fn a_viewer_past_the_limit_is_closed_as_it_connects() {
    let mut s = session().with_limits(Limits { viewers: 1, ..Limits::default() });
    attach(&mut s, VIEWER);
    let out = s.handle(Event::ViewerConnected(ViewerId(2)));
    assert_eq!(out, [Effect::CloseViewer(ViewerId(2), "more than 1 viewers".into())]);
    // Room again once the first has gone.
    s.handle(Event::ViewerGone(VIEWER));
    assert!(attach(&mut s, ViewerId(2)).iter().any(|e| matches!(e, Effect::ToViewer(_, V::Welcome { .. }))));
}

/// A tree of one node labelled with `label_len` bytes, whole.
fn labelled_tree(label_len: usize) -> pw_proto::common::A11yUpdate {
    let node = pw_proto::common::A11yNode { id: 1, role: "Window".into(), label: "x".repeat(label_len), ..Default::default() };
    pw_proto::common::A11yUpdate { nodes: vec![pw_a11y::whole(&node)], root: 1, reset: true, ..Default::default() }
}

#[test]
fn accessibility_trees_share_an_apps_budget_and_the_sessions() {
    use pw_proto::common::{A11yNodeChange, A11yProperty, A11yUpdate};
    // A one-node tree with an n-byte label is 70 + n bytes; an app may have 300, the session 500.
    let mut s = session().with_limits(Limits { a11y_bytes_per_app: 300, a11y_bytes: 500, ..Limits::default() });
    app_with_window(&mut s);
    s.handle(Event::FromApp(APP, AppMessage::CreateWindow(ap::NewWindow { window: 2, width: 4, height: 4, ..Default::default() })));
    attach(&mut s, VIEWER);
    s.handle(Event::FromViewer(VIEWER, ViewerMessage::ScreenReader { active: true }));
    let tree = |s: &mut Session<Uncompressed>, window, update, now| {
        s.handle_at(Event::FromApp(APP, AppMessage::A11yUpdate { window, update, input_serial: 0 }), now)
    };
    let resync = |window| Effect::ToApp(APP, ap::HostMessage::A11yResync { window });
    assert!(!tree(&mut s, 1, labelled_tree(100), 0).contains(&resync(1)));
    // The second window's tree would take the app past its share: dropped, asked for once.
    let out = tree(&mut s, 2, labelled_tree(100), 0);
    assert_eq!(out[0], resync(2));
    assert!(matches!(&out[1], Effect::ToViewer(VIEWER, V::A11yUpdate { update, .. }) if update.reset && update.nodes.is_empty()));
    // Its changes meanwhile describe a tree the host dropped: ignored, and not asked again at once...
    let label = A11yNodeChange { id: 1, set: vec![A11yProperty::Label("y".into())], cleared: vec![] };
    let change = A11yUpdate { nodes: vec![label], root: 1, ..Default::default() };
    assert!(tree(&mut s, 2, change.clone(), 1_000_000).is_empty());
    // ...but again once A11Y_RESYNC_US has passed.
    assert_eq!(tree(&mut s, 2, change.clone(), A11Y_RESYNC_US), [resync(2)]);
    // A whole tree that fits is taken.
    let out = tree(&mut s, 2, labelled_tree(10), A11Y_RESYNC_US + 1);
    assert!(matches!(&out[..], [Effect::ToViewer(VIEWER, V::A11yUpdate { update, .. })] if update.nodes.len() == 1));
    // Another app: within its share, but past the session's.
    const OTHER: AppId = AppId(2);
    s.handle(Event::AppConnected(OTHER));
    s.handle(Event::FromApp(OTHER, AppMessage::Hello { version: VERSION, app_id: "other".into() }));
    for window in [1, 2] {
        s.handle(Event::FromApp(OTHER, AppMessage::CreateWindow(ap::NewWindow { window, width: 4, height: 4, ..Default::default() })));
    }
    let other = |s: &mut Session<Uncompressed>, window| {
        s.handle(Event::FromApp(OTHER, AppMessage::A11yUpdate { window, update: labelled_tree(70), input_serial: 0 }))
    };
    let other_resync = |window| Effect::ToApp(OTHER, ap::HostMessage::A11yResync { window });
    assert!(!other(&mut s, 1).contains(&other_resync(1)), "250 + 140 bytes fit in 500");
    assert!(other(&mut s, 2).contains(&other_resync(2)), "another 140 don't");
    // A window closing gives its bytes back.
    s.handle(Event::FromApp(APP, AppMessage::DestroyWindow { window: 1 }));
    assert!(!other(&mut s, 2).contains(&other_resync(2)));
}

/// A session coding windows by `Auto` with the stand-in video codec, on a
/// path so slow (and late) that no lossless frame fits: windows go lossy.
fn lossy_session(limits: Limits) -> (Session<Uncompressed, NoSharedMemory, pw_audio::NoAudio, pw_frame::FakeVideo>, Vec<WindowId>) {
    session_for(limits, CodecMode::Auto, true)
}

/// As [`lossy_session`], in `mode`, the viewer saying whether it decodes
/// lossy frames (draft 40).
fn session_for(
    limits: Limits,
    mode: CodecMode,
    lossy_frames: bool,
) -> (Session<Uncompressed, NoSharedMemory, pw_audio::NoAudio, pw_frame::FakeVideo>, Vec<WindowId>) {
    let mut s = Session::new(Uncompressed).with_video(pw_frame::FakeVideo, mode).with_limits(limits);
    s.handle(Event::AppConnected(APP));
    s.handle(Event::FromApp(APP, AppMessage::Hello { version: VERSION, app_id: "test".into() }));
    let mut ids = Vec::new();
    for window in [1, 2] {
        let out =
            s.handle(Event::FromApp(APP, AppMessage::CreateWindow(ap::NewWindow { window, width: 4, height: 4, ..Default::default() })));
        ids.extend(s.windows().iter().filter(|w| w.local == window).map(|w| w.id));
        drop(out);
    }
    s.handle(Event::ViewerConnected(VIEWER));
    s.handle(Event::FromViewer(
        VIEWER,
        ViewerMessage::Hello {
            version: VERSION,
            name: "v".into(),
            tiles: None,
            control: false,
            proof: Vec::new(),
            code: String::new(),
            own_seat: false,
            shared_pictures: false,
            passed_buffers: None,
            lossy_frames,
            non_visual: false,
        },
    ));
    let slow = PathNow { rate: Some(10), queued: 0, late: true };
    s.handle(Event::ViewerPath { viewer: VIEWER, path: slow });
    (s, ids)
}

/// Handles `event` at `now`, acknowledging every frame sent; returns the frames' (window, update).
fn handle_acked<Vc: VideoCodec>(
    s: &mut Session<Uncompressed, NoSharedMemory, pw_audio::NoAudio, Vc>,
    event: Event,
    now: u64,
) -> Vec<(WindowId, Update)> {
    let out = s.handle_at(event, now);
    let sent: Vec<(WindowId, u64, Update)> = out
        .into_iter()
        .filter_map(|e| if let Effect::ToViewer(_, V::Frame(f)) = e { Some((f.window, f.seq, f.update)) } else { None })
        .collect();
    for (window, seq, _) in &sent {
        s.handle_at(Event::FromViewer(VIEWER, ViewerMessage::FrameAck { window: *window, seq: *seq }), now);
    }
    sent.into_iter().map(|(w, _, u)| (w, u)).collect()
}

fn commit_to(window: u32, value: u8) -> AppMessage {
    let AppMessage::Commit(mut c) = full_commit(value, 0) else { unreachable!() };
    c.window = window;
    AppMessage::Commit(c)
}

/// Draft 40: a viewer that doesn't decode lossy frames gets lossless ones,
/// however slow its path and even when the host is told always lossy.
#[test]
fn a_viewer_that_cant_decode_video_is_sent_lossless_frames() {
    let lossy = |f: &[(WindowId, Update)]| f.iter().any(|(_, u)| matches!(u, Update::Lossy { .. }));
    for mode in [CodecMode::Auto, CodecMode::Lossy] {
        let (mut s, ids) = session_for(Limits::default(), mode, false);
        let f = handle_acked(&mut s, Event::FromApp(APP, commit_to(1, 1)), 1_000);
        assert!(f.iter().any(|(w, u)| *w == ids[0] && matches!(u, Update::Keyframe { .. })), "{mode:?}: {f:?}");
        let f = handle_acked(&mut s, Event::FromApp(APP, commit_to(1, 2)), 2_000);
        assert!(!lossy(&f) && !f.is_empty(), "{mode:?}: {f:?}");
        // The same viewer saying it decodes them gets them.
        let (mut s, _) = session_for(Limits::default(), mode, true);
        let f = handle_acked(&mut s, Event::FromApp(APP, commit_to(1, 1)), 1_000);
        assert!(lossy(&f), "{mode:?}, decoding: {f:?}");
    }
}

/// A picture with transparent parts (premultiplied BGRA) is never sent
/// lossy, which has no alpha, however slow the path or set the host: its
/// window stays lossless while an opaque one goes lossy, and the frames
/// say its format.
#[test]
fn pictures_with_transparent_parts_stay_lossless() {
    use pw_proto::common::PixelFormat;
    let translucent = |window, value| {
        let AppMessage::Commit(mut c) = commit_to(window, value) else { unreachable!() };
        c.format = PixelFormat::Bgra8888Premultiplied;
        AppMessage::Commit(c)
    };
    for mode in [CodecMode::Auto, CodecMode::Lossy] {
        let (mut s, ids) = session_for(Limits::default(), mode, true);
        for (n, now) in [(1, 1_000), (2, 2_000), (3, 3_000)] {
            let out = s.handle_at(Event::FromApp(APP, translucent(1, n)), now);
            let frames: Vec<&vp::Frame> =
                out.iter().filter_map(|e| if let Effect::ToViewer(_, V::Frame(f)) = e { Some(f) } else { None }).collect();
            assert!(!frames.is_empty(), "{mode:?}: frame {n}");
            for f in frames {
                assert!(f.window == ids[0] && f.format == PixelFormat::Bgra8888Premultiplied, "{mode:?}: {f:?}");
                assert!(!matches!(f.update, Update::Lossy { .. }), "{mode:?}: frame {n} went lossy");
                s.handle_at(Event::FromViewer(VIEWER, ViewerMessage::FrameAck { window: f.window, seq: f.seq }), now);
            }
        }
        // The other window, opaque, on the same path goes lossy.
        let f = handle_acked(&mut s, Event::FromApp(APP, commit_to(2, 1)), 4_000);
        assert!(f.iter().any(|(w, u)| *w == ids[1] && matches!(u, Update::Lossy { .. })), "{mode:?}: {f:?}");
    }
}

#[test]
fn video_encoders_are_limited_and_let_go_once_a_window_is_lossless() {
    let (mut s, ids) = lossy_session(Limits { video_encoders: 1, ..Limits::default() });
    let lossy = |frames: &[(WindowId, Update)], window| frames.iter().any(|(w, u)| *w == window && matches!(u, Update::Lossy { .. }));
    let lossless = |frames: &[(WindowId, Update)], window| {
        frames.iter().any(|(w, u)| *w == window && matches!(u, Update::Keyframe { .. } | Update::Delta(_)))
    };
    let f = handle_acked(&mut s, Event::FromApp(APP, commit_to(1, 1)), 1_000);
    assert!(lossy(&f, ids[0]), "{f:?}");
    // The one video encoder is taken: the second window stays lossless.
    let f = handle_acked(&mut s, Event::FromApp(APP, commit_to(2, 1)), 2_000);
    assert!(lossless(&f, ids[1]), "{f:?}");
    // The first window, still, is refreshed losslessly, band by band.
    let mut now = 1_000 + pw_encode::REFRESH_DELAY_US;
    let mut bands = 0;
    while bands < 100 {
        let f = handle_acked(&mut s, Event::Wake, now);
        if f.is_empty() {
            break;
        }
        bands += f.len();
        now += pw_encode::REFRESH_DRAIN_US;
    }
    assert!(bands > 0 && bands < 100);
    // Lossless long enough: its encoder is let go, and the second window may go lossy.
    now += pw_encode::REFRESH_SPARES_US;
    let f = handle_acked(&mut s, Event::FromApp(APP, commit_to(2, 2)), now);
    assert!(lossy(&f, ids[1]), "{f:?}");
}

#[test]
fn refresh_bands_wait_for_acks_past_max_bands_ahead() {
    let (mut s, ids) = lossy_session(Limits::default());
    // A 4 x 16 picture, each row its own value plus `v`.
    let tall = |v: u8| {
        let pixels: Vec<u8> = (0..16u8).flat_map(|y| [y.wrapping_mul(7).wrapping_add(v); 16]).collect();
        AppMessage::Commit(Commit {
            whole: None,
            window: 1,
            width: 4,
            height: 16,
            scale: 1.0,
            format: PixelFormat::Bgrx8888,
            regions: vec![Region { x: 0, y: 0, width: 4, height: 16, source: Source::Inline(Bytes::from(pixels)) }],
            input_serial: 0,
            pts_us: 0,
        })
    };
    // The viewer gets it losslessly on a fast path, then the path slows
    // (each band then carries one row) and a change goes lossy.
    s.handle(Event::ViewerPath { viewer: VIEWER, path: PathNow::default() });
    let f = handle_acked(&mut s, Event::FromApp(APP, tall(0)), 0);
    assert!(matches!(&f[..], [(_, Update::Keyframe { .. })]), "{f:?}");
    s.handle(Event::ViewerPath { viewer: VIEWER, path: PathNow { rate: Some(10), queued: 0, late: true } });
    let f = handle_acked(&mut s, Event::FromApp(APP, tall(100)), 1);
    assert!(matches!(&f[..], [(w, Update::Lossy { .. })] if *w == ids[0]), "{f:?}");
    // Bands go while fewer than MAX_BANDS_AHEAD are unacknowledged...
    let mut now = 1 + pw_encode::REFRESH_DELAY_US;
    let mut seqs = Vec::new();
    for _ in 0..10 {
        let out = s.handle_at(Event::Wake, now);
        seqs.extend(frames(&out).iter().map(|f| f.seq));
        now += pw_encode::REFRESH_DRAIN_US;
    }
    assert_eq!(seqs.len() as u64, MAX_BANDS_AHEAD, "{seqs:?}");
    // ...and more once they're acknowledged.
    let out = s.handle_at(Event::FromViewer(VIEWER, ViewerMessage::FrameAck { window: ids[0], seq: *seqs.last().expect("bands") }), now);
    assert_eq!(frames(&out).len(), 1, "the ack makes room for the next band");
}

#[test]
fn a_stalled_viewers_old_pictures_are_let_go_past_the_limit() {
    // A 4 x 4 picture is one 64-byte band; viewers may pin 50 bytes in all.
    let mut s = session().with_limits(Limits { lagging_bytes: 50, ..Limits::default() });
    app_with_window(&mut s);
    attach(&mut s, VIEWER);
    const STALLED: ViewerId = ViewerId(2);
    attach(&mut s, STALLED);
    let mut stalled_frames = Vec::new();
    for v in 1..=MAX_UNACKED as u8 + 4 {
        let out = s.handle(Event::FromApp(APP, full_commit(v, 0)));
        for e in &out {
            if let Effect::ToViewer(viewer, V::Frame(f)) = e {
                if *viewer == VIEWER {
                    // The viewer keeping up acknowledges everything, and never needs a keyframe again.
                    assert!(f.seq == 1 || matches!(f.update, Update::Delta(_)), "{f:?}");
                    s.handle(Event::FromViewer(VIEWER, ViewerMessage::FrameAck { window: f.window, seq: f.seq }));
                } else {
                    stalled_frames.push(f.seq);
                }
            }
        }
    }
    // The stalled viewer took MAX_UNACKED frames, then fell behind: what it
    // has (64 bytes) went past the limit and its encoder let it go.
    assert_eq!(stalled_frames.len() as u64, MAX_UNACKED);
    // When it catches up, the window comes whole.
    let out = s.handle(Event::FromViewer(STALLED, ViewerMessage::FrameAck { window: 1, seq: MAX_UNACKED }));
    let f = frames(&out);
    assert_eq!(f.len(), 1);
    assert!(matches!(f[0].update, Update::Keyframe { .. }), "{:?}", f[0]);
    assert!(matches!(&f[0].update, Update::Keyframe { pixels, .. } if pixels[..] == [MAX_UNACKED as u8 + 4; 64]));
}

#[test]
fn within_the_limit_a_stalled_viewer_resumes_with_a_delta() {
    let mut s = session();
    app_with_window(&mut s);
    attach(&mut s, VIEWER);
    for v in 1..=MAX_UNACKED as u8 + 4 {
        s.handle(Event::FromApp(APP, full_commit(v, 0)));
    }
    let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::FrameAck { window: 1, seq: MAX_UNACKED }));
    assert!(matches!(frames(&out)[0].update, Update::Delta(_)));
}

#[test]
fn an_app_past_the_limit_is_closed_as_it_connects() {
    let mut s = session().with_limits(Limits { apps: 1, ..Limits::default() });
    app_with_window(&mut s);
    const OTHER: AppId = AppId(2);
    assert_eq!(s.handle(Event::AppConnected(OTHER)), [Effect::CloseApp(OTHER, "more than 1 apps".into())]);
    // Room again once the first has gone.
    s.handle(Event::AppGone(APP));
    s.handle(Event::AppConnected(OTHER));
    let out = s.handle(Event::FromApp(OTHER, AppMessage::Hello { version: VERSION, app_id: "other".into() }));
    assert_eq!(out[0], Effect::ToApp(OTHER, ap::HostMessage::Welcome { version: VERSION, gpu_formats: vec![] }));
}

fn to_viewer(out: &[Effect], viewer: ViewerId) -> Vec<&V> {
    out.iter().filter_map(|e| if let Effect::ToViewer(v, m) = e { (*v == viewer).then_some(m) } else { None }).collect()
}

#[test]
fn windows_carry_their_own_app_id_or_their_apps() {
    use pw_proto::vp::AddedWindow;
    let mut s = session();
    app_with_window(&mut s);
    attach(&mut s, VIEWER);
    let out = s.handle(Event::FromApp(
        APP,
        AppMessage::CreateWindow(ap::NewWindow {
            window: 2,
            width: 4,
            height: 4,
            app_id: "chrome-xyz-Default".into(),
            ..Default::default()
        }),
    ));
    assert!(
        matches!(to_viewer(&out, VIEWER)[..], [V::WindowAdded(AddedWindow { window: 2, app_id, .. })] if app_id == "chrome-xyz-Default")
    );
    let out = s.handle(Event::FromApp(APP, AppMessage::SetAppId { window: 1, app_id: "foot".into() }));
    assert_eq!(to_viewer(&out, VIEWER), [&V::WindowAppId { window: 1, app_id: "foot".into() }]);
    // Empty: back to the app's.
    let out = s.handle(Event::FromApp(APP, AppMessage::SetAppId { window: 2, app_id: String::new() }));
    assert_eq!(to_viewer(&out, VIEWER), [&V::WindowAppId { window: 2, app_id: "test".into() }]);
    // A viewer attaching later gets each window's.
    let out = attach(&mut s, ViewerId(2));
    let ids: Vec<_> = to_viewer(&out, ViewerId(2))
        .into_iter()
        .filter_map(|m| if let V::WindowAdded(a) = m { Some((a.window, a.app_id.as_str())) } else { None })
        .collect();
    assert_eq!(ids, [(1, "foot"), (2, "test")]);
    // An unknown window is the app's error.
    let out = s.handle(Event::FromApp(APP, AppMessage::SetAppId { window: 9, app_id: "x".into() }));
    assert!(out.iter().any(|e| matches!(e, Effect::CloseApp(APP, _))), "{out:?}");
}

#[test]
fn cursors_reach_viewers_and_are_kept_within_the_limit() {
    use pw_proto::common::{Cursor, CursorImage, CursorKind, CursorShape};
    let picture = |fill: u8| Cursor {
        cursor: Some(CursorKind::Image(CursorImage {
            width: 4,
            height: 4,
            scale: 1.0,
            hotspot_x: 0,
            hotspot_y: 0,
            pixels: Bytes::from(vec![fill; 64]),
        })),
    };
    let text = Cursor { cursor: Some(CursorKind::Shape(CursorShape::Text as i32)) };
    // Room for one picture.
    let mut s = session().with_limits(Limits { cursor_bytes: 100, ..Limits::default() });
    app_with_window(&mut s);
    for window in 2..=3 {
        s.handle(Event::FromApp(APP, AppMessage::CreateWindow(ap::NewWindow { window, width: 4, height: 4, ..Default::default() })));
    }
    attach(&mut s, VIEWER);
    let set = |s: &mut Session<Uncompressed>, window, cursor: &Cursor| {
        s.handle(Event::FromApp(APP, AppMessage::SetCursor { window, cursor: cursor.clone() }))
    };
    let out = set(&mut s, 1, &picture(1));
    assert_eq!(to_viewer(&out, VIEWER), [&V::WindowCursor { window: 1, cursor: picture(1) }]);
    assert!(set(&mut s, 1, &picture(1)).is_empty(), "the same cursor again goes nowhere");
    assert!(set(&mut s, 3, &Cursor::default()).is_empty(), "nor does the default to a window that has it");
    // Past the limit: still sent, but not kept.
    let out = set(&mut s, 2, &picture(2));
    assert_eq!(to_viewer(&out, VIEWER), [&V::WindowCursor { window: 2, cursor: picture(2) }]);
    set(&mut s, 3, &text);
    let kept = |s: &mut Session<Uncompressed>, viewer| {
        let out = attach(s, viewer);
        to_viewer(&out, viewer)
            .into_iter()
            .filter_map(|m| if let V::WindowCursor { window, cursor } = m { Some((*window, cursor.clone())) } else { None })
            .collect::<Vec<_>>()
    };
    assert_eq!(kept(&mut s, ViewerId(2)), [(1, picture(1)), (3, text.clone())], "shapes are always kept");
    // Window 1 back to the arrow frees its picture's room; window 2's next one is kept.
    set(&mut s, 1, &Cursor::default());
    set(&mut s, 2, &picture(3));
    assert_eq!(kept(&mut s, ViewerId(3)), [(2, picture(3)), (3, text.clone())]);
    // Destroying a window frees its room too.
    s.handle(Event::FromApp(APP, AppMessage::DestroyWindow { window: 2 }));
    set(&mut s, 1, &picture(4));
    assert_eq!(kept(&mut s, ViewerId(4)), [(1, picture(4)), (3, text)]);
}

/// A viewer's placement by rules the app has since replaced (it crossed
/// them on the way) is dropped: told to the app, it would move the popup
/// back (and GTK closes a popup told so). The placement by the new rules,
/// and one that doesn't say (0), reach the app.
#[test]
fn a_placement_by_replaced_rules_is_dropped() {
    use pw_proto::common::{Positioner, Rect, WindowRole};
    let rules = |w: f64| Positioner {
        anchor: Some(Rect { x: 1.0, y: 0.0, width: 10.0, height: 10.0 }),
        width: w,
        height: 30.0,
        ..Default::default()
    };
    let mut s = session();
    app_with_window(&mut s);
    attach(&mut s, VIEWER);
    let popup = ap::NewWindow {
        window: 2,
        width: 20,
        height: 30,
        role: WindowRole::Popup,
        parent: 1,
        positioner: Some(rules(20.0)),
        ..Default::default()
    };
    let out = s.handle(Event::FromApp(APP, AppMessage::CreateWindow(popup)));
    let added = to_viewer(&out, VIEWER).into_iter().find_map(|m| if let V::WindowAdded(a) = m { Some(a.rules) } else { None });
    assert_eq!(added, Some(1), "its first rules");
    s.handle(Event::FromApp(APP, AppMessage::SetPositioner { window: 2, positioner: rules(50.0) }));
    let mut placed = |width: f64, rules: u32| {
        let geometry = Rect { x: 1.0, y: 10.0, width, height: 30.0 };
        let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::PopupPlaced { window: 2, geometry, rules }));
        out.contains(&Effect::ToApp(APP, ap::HostMessage::PopupConfigured { window: 2, geometry }))
    };
    assert!(!placed(20.0, 1), "by the replaced rules: dropped");
    assert!(placed(50.0, 2), "by the new ones");
    assert!(placed(50.0, 0), "not said: taken");
    assert!(!placed(50.0, 3), "by rules not given yet: dropped");
}

#[test]
fn popups_get_new_rules_and_late_viewers_the_latest() {
    use pw_proto::common::{Positioner, Rect, WindowRole};
    let rules = |x: f64| Positioner {
        anchor: Some(Rect { x, y: 0.0, width: 10.0, height: 10.0 }),
        width: 20.0,
        height: 30.0,
        ..Default::default()
    };
    let mut s = session();
    app_with_window(&mut s);
    let popup = ap::NewWindow {
        window: 2,
        width: 20,
        height: 30,
        role: WindowRole::Popup,
        parent: 1,
        positioner: Some(rules(1.0)),
        ..Default::default()
    };
    s.handle(Event::FromApp(APP, AppMessage::CreateWindow(popup)));
    attach(&mut s, VIEWER);
    let out = s.handle(Event::FromApp(APP, AppMessage::SetPositioner { window: 2, positioner: rules(5.0) }));
    assert_eq!(to_viewer(&out, VIEWER), [&V::WindowPositioner { window: 2, positioner: rules(5.0), rules: 2 }]);
    let out = attach(&mut s, ViewerId(2));
    let announced = to_viewer(&out, ViewerId(2)).into_iter().find_map(|m| match m {
        V::WindowAdded(a) if a.window == 2 => Some((a.positioner, a.rules)),
        _ => None,
    });
    assert_eq!(announced, Some((Some(rules(5.0)), 2)), "a late viewer gets the latest rules");
    // A window made without rules can't be given some: the app's error.
    let out = s.handle(Event::FromApp(APP, AppMessage::SetPositioner { window: 1, positioner: rules(1.0) }));
    assert!(out.iter().any(|e| matches!(e, Effect::CloseApp(APP, _))), "{out:?}");
}

#[test]
fn apps_are_offered_the_gpu_buffers_the_host_reads_and_share_only_those() {
    use ap::{GpuBuffer, GpuFormat, GpuPlane};
    let formats = vec![
        GpuFormat { format: PixelFormat::Bgrx8888, layouts: vec![0, 7] },
        GpuFormat { format: PixelFormat::Bgrx8888, layouts: vec![9] },
    ];
    let mut s = Session::new(Uncompressed).with_gpu_formats(formats);
    s.handle(Event::AppConnected(APP));
    let out = s.handle(Event::FromApp(APP, AppMessage::Hello { version: VERSION, app_id: "test".into() }));
    let offered = vec![GpuFormat { format: PixelFormat::Bgrx8888, layouts: vec![0, 7] }];
    assert_eq!(out[0], Effect::ToApp(APP, ap::HostMessage::Welcome { version: VERSION, gpu_formats: offered }), "each format once");
    let add = |buffer, format, layout| AppMessage::AddBuffer {
        buffer,
        gpu: Some(GpuBuffer { width: 4, height: 4, format, layout, planes: vec![GpuPlane { offset: 0, stride: 16 }] }),
    };
    assert!(s.handle(Event::FromApp(APP, add(1, PixelFormat::Bgrx8888, 7))).is_empty());
    let out = s.handle(Event::FromApp(APP, add(2, PixelFormat::Bgrx8888, 9)));
    assert!(matches!(out[..], [Effect::CloseApp(APP, _)]), "a layout not offered: {out:?}");
}

#[test]
fn control_clients_get_only_their_replies_and_never_drive() {
    let mut s = session();
    app_with_window(&mut s);
    attach(&mut s, VIEWER);
    s.handle(Event::FromApp(APP, full_commit(0x40, 0)));
    let control = ViewerId(9);
    s.handle(Event::ViewerConnected(control));
    let out = s.handle(Event::FromViewer(
        control,
        ViewerMessage::Hello {
            version: VERSION,
            name: "hostctl".into(),
            tiles: None,
            control: true,
            proof: Vec::new(),
            code: String::new(),
            own_seat: false,
            shared_pictures: false,
            passed_buffers: None,
            lossy_frames: false,
            non_visual: false,
        },
    ));
    assert_eq!(to_viewer(&out, control), [&V::Welcome { version: VERSION }], "no windows, records or audio");
    // A new picture goes to the viewer, not the control client.
    let out = s.handle(Event::FromApp(APP, full_commit(0x50, 0)));
    assert!(to_viewer(&out, control).is_empty(), "{out:?}");
    let list = vp::ControlRequest { id: 7, command: Some(vp::control_request::Command::ListWindows(vp::ListWindows {})) };
    let out = s.handle(Event::FromViewer(control, ViewerMessage::Control(list)));
    assert!(matches!(to_viewer(&out, control)[..], [V::ControlReply(vp::ControlReply { id: 7, .. })]), "{out:?}");
    // Focus goes to the viewer the user drives, not to the control client.
    let focus = vp::ControlRequest { id: 8, command: Some(vp::control_request::Command::Focus(vp::WindowCommand { window: 1 })) };
    let out = s.handle(Event::FromViewer(control, ViewerMessage::Control(focus)));
    assert!(to_viewer(&out, VIEWER).iter().any(|m| matches!(m, V::FocusWindow { window: 1 })), "{out:?}");
    let out = s.handle(Event::FromViewer(control, ViewerMessage::ScreenReader { active: true }));
    assert!(out.iter().any(|e| matches!(e, Effect::CloseViewer(v, _) if *v == control)), "anything else closes it: {out:?}");
}

mod several_viewers {
    use super::*;
    use pw_proto::common::Key;

    fn to_app(out: &[Effect]) -> Vec<&ap::HostMessage> {
        out.iter().filter_map(|e| if let Effect::ToApp(_, m) = e { Some(m) } else { None }).collect()
    }

    const V1: ViewerId = ViewerId(1);
    const V2: ViewerId = ViewerId(2);

    fn key(code: &str, pressed: bool) -> InputEvent {
        InputEvent::Key(Key { code: code.into(), key: code.to_lowercase(), pressed, ..Default::default() })
    }

    fn send(s: &mut Session<Uncompressed>, viewer: ViewerId, seq: u64, event: InputEvent) -> Vec<Effect> {
        s.handle(Event::FromViewer(viewer, ViewerMessage::Input(vp::Input { seq, window: 1, event })))
    }

    fn resize(s: &mut Session<Uncompressed>, viewer: ViewerId, width: u32, height: u32) -> Vec<Effect> {
        s.handle(Event::FromViewer(
            viewer,
            ViewerMessage::ResizeWindow { window: 1, width, height, states: Default::default(), scale: 1.0 },
        ))
    }

    fn configures(out: &[Effect]) -> Vec<(u32, u32)> {
        to_app(out)
            .into_iter()
            .filter_map(|m| match *m {
                ap::HostMessage::Configure { width, height, .. } => Some((width, height)),
                _ => None,
            })
            .collect()
    }

    fn app_inputs(out: &[Effect]) -> Vec<InputEvent> {
        to_app(out)
            .iter()
            .filter_map(|m| match m {
                ap::HostMessage::Input { event, .. } => Some(event.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_driving_viewer_sizes_windows_and_the_others_scale_until_they_drive() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, V1);
        assert_eq!(configures(&resize(&mut s, V1, 800, 600)), [(800, 600)], "the only viewer drives");
        attach(&mut s, V2);
        assert_eq!(configures(&resize(&mut s, V2, 400, 300)), [(400, 300)], "attaching counts as using");
        assert!(configures(&resize(&mut s, V1, 1000, 700)).is_empty(), "a viewer not driving scales instead");
        let out = send(&mut s, V1, 1, InputEvent::PointerMotion { x: 1.0, y: 1.0 });
        assert_eq!(configures(&out), [(1000, 700)], "using it applies its size");
        let out = send(&mut s, V2, 1, InputEvent::PointerMotion { x: 1.0, y: 1.0 });
        assert_eq!(configures(&out), [(400, 300)], "and back");
        let out = s.handle(Event::ViewerGone(V2));
        assert_eq!(configures(&out), [(1000, 700)], "the driver left: the next one's size");
    }

    #[test]
    fn what_a_viewer_holds_is_released_when_another_takes_over_or_it_leaves() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, V1);
        attach(&mut s, V2);
        send(&mut s, V1, 1, key("ShiftLeft", true));
        send(&mut s, V1, 2, InputEvent::PointerButton { button: 0, pressed: true });
        send(&mut s, V1, 3, key("KeyA", true));
        send(&mut s, V1, 4, key("KeyA", false));
        // V2 types: V1's Shift and button come up first, so nothing sticks.
        let out = send(&mut s, V2, 1, key("KeyB", true));
        assert_eq!(app_inputs(&out), [key("ShiftLeft", false), InputEvent::PointerButton { button: 0, pressed: false }, key("KeyB", true)]);
        // V2 leaves holding B: released.
        let out = s.handle(Event::ViewerGone(V2));
        assert_eq!(app_inputs(&out), [key("KeyB", false)]);
        let serials: Vec<u64> =
            to_app(&out).iter().filter_map(|m| if let ap::HostMessage::Input { serial, .. } = m { Some(*serial) } else { None }).collect();
        assert_eq!(serials, [8], "released input is numbered like the rest (4 typed, 2 released, B, then this)");
    }

    #[test]
    fn two_viewers_typing_into_one_window_are_applied_in_arrival_order_once_each() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, V1);
        attach(&mut s, V2);
        let mut typed = Vec::new();
        let (mut seq1, mut seq2) = (0, 0);
        // Interleaved typing: each key pressed and released by one viewer at a time.
        for (i, viewer) in [V1, V2, V2, V1, V2, V1, V1].into_iter().enumerate() {
            let code = format!("Key{}", (b'A' + i as u8) as char);
            let seq = if viewer == V1 { &mut seq1 } else { &mut seq2 };
            for pressed in [true, false] {
                *seq += 1;
                let out = send(&mut s, viewer, *seq, key(&code, pressed));
                typed.extend(app_inputs(&out));
            }
        }
        let expected: Vec<InputEvent> =
            (0..7).flat_map(|i| [true, false].map(|p| key(&format!("Key{}", (b'A' + i as u8) as char), p))).collect();
        assert_eq!(typed, expected, "every key once, in order, none stuck");
    }

    #[test]
    fn held_input_is_bounded() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, V1);
        attach(&mut s, V2);
        for i in 0..(MAX_HELD as u64 + 5) {
            send(&mut s, V1, i + 1, key(&format!("Key{i}"), true));
        }
        let out = send(&mut s, V2, 1, InputEvent::PointerMotion { x: 0.0, y: 0.0 });
        assert_eq!(app_inputs(&out).len(), MAX_HELD + 1, "at most MAX_HELD released, then the motion");
    }

    // --- Seats (draft 29) ---

    fn attach_own_seat(s: &mut Session<Uncompressed>, viewer: ViewerId, name: &str) -> Vec<Effect> {
        s.handle(Event::ViewerConnected(viewer));
        s.handle(Event::FromViewer(
            viewer,
            ViewerMessage::Hello {
                version: VERSION,
                name: name.into(),
                tiles: None,
                control: false,
                proof: Vec::new(),
                code: String::new(),
                own_seat: true,
                shared_pictures: false,
                passed_buffers: None,
                lossy_frames: false,
                non_visual: false,
            },
        ))
    }

    fn seats_told(out: &[Effect]) -> Vec<Vec<ap::Seat>> {
        to_app(out).into_iter().filter_map(|m| if let ap::HostMessage::SeatsChanged(s) = m { Some(s.clone()) } else { None }).collect()
    }

    fn seated(out: &[Effect]) -> Vec<(u32, InputEvent)> {
        to_app(out)
            .iter()
            .filter_map(|m| if let ap::HostMessage::Input { event, seat, .. } = m { Some((*seat, event.clone())) } else { None })
            .collect()
    }

    #[test]
    fn another_person_types_on_a_seat_of_their_own_and_takes_nothing_over() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, V1);
        resize(&mut s, V1, 800, 600);
        let out = attach_own_seat(&mut s, V2, "guest");
        assert_eq!(seats_told(&out), [vec![ap::Seat { id: 1, name: "guest".into() }]], "apps hear of the seat");
        assert!(configures(&resize(&mut s, V2, 400, 300)).is_empty(), "attaching with a seat of its own doesn't drive");
        // V1 holds Shift; the guest types: nothing of V1's is let go.
        send(&mut s, V1, 1, key("ShiftLeft", true));
        let out = send(&mut s, V2, 1, key("KeyB", true));
        assert_eq!(seated(&out), [(1, key("KeyB", true))], "the guest's key, on its seat; V1's Shift stays held");
        let out = send(&mut s, V1, 2, key("KeyA", true));
        assert_eq!(seated(&out), [(0, key("KeyA", true))], "V1 still drives, on seat 0, with no release of the guest's B");
        assert!(configures(&out).is_empty(), "V1's size stood throughout");
        // The guest leaves holding B: released on its seat, then the seat goes.
        let out = s.handle(Event::ViewerGone(V2));
        assert_eq!(seated(&out), [(1, key("KeyB", false))]);
        assert_eq!(seats_told(&out), [vec![]]);
        let order: Vec<bool> = to_app(&out)
            .iter()
            .filter_map(|m| match m {
                ap::HostMessage::Input { .. } => Some(true),
                ap::HostMessage::SeatsChanged(_) => Some(false),
                _ => None,
            })
            .collect();
        assert_eq!(order, [true, false], "held keys let go before the seat goes");
    }

    /// Each seat of another person's has its own keyboard layout (draft
    /// 50), told to apps that speak it with the seat's id, and to apps
    /// greeted later; the driving viewer's stays seat 0's.
    #[test]
    fn a_seat_of_its_own_has_its_own_keyboard_layout() {
        use pw_proto::common::{KeyLevels, KeyboardLayout};
        let layout = |c: &str| KeyboardLayout { keys: vec![KeyLevels { code: c.into(), levels: vec!["z".into()], dead: vec![] }] };
        let layouts = |out: &[Effect]| {
            to_app(out)
                .into_iter()
                .filter_map(|m| match m {
                    ap::HostMessage::KeyboardLayout(k) => Some((0, k.keys[0].code.clone())),
                    ap::HostMessage::SeatKeyboardLayout { seat, layout } => Some((*seat, layout.keys[0].code.clone())),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, V1);
        let out = s.handle(Event::FromViewer(V1, ViewerMessage::KeyboardLayout(layout("KeyA"))));
        assert_eq!(layouts(&out), [(0, "KeyA".to_string())]);
        attach_own_seat(&mut s, V2, "guest");
        let out = s.handle(Event::FromViewer(V2, ViewerMessage::KeyboardLayout(layout("KeyY"))));
        assert_eq!(layouts(&out), [(1, "KeyY".to_string())], "the guest's, on its seat; seat 0's stays V1's");
        // An app greeted later hears both.
        s.handle(Event::AppConnected(AppId(2)));
        let out = s.handle(Event::FromApp(AppId(2), AppMessage::Hello { version: VERSION, app_id: "b".into() }));
        assert_eq!(layouts(&out), [(0, "KeyA".to_string()), (1, "KeyY".to_string())]);
        // An app on draft 49 hears seat 0's only.
        s.handle(Event::AppConnected(AppId(3)));
        let out = s.handle(Event::FromApp(AppId(3), AppMessage::Hello { version: 49, app_id: "c".into() }));
        assert_eq!(layouts(&out), [(0, "KeyA".to_string())]);
        let out = s.handle(Event::FromViewer(V2, ViewerMessage::KeyboardLayout(layout("KeyZ"))));
        let to = |app: AppId| {
            out.iter().filter(|e| matches!(e, Effect::ToApp(a, ap::HostMessage::SeatKeyboardLayout { .. }) if *a == app)).count()
        };
        assert_eq!((to(AppId(1)), to(AppId(2)), to(AppId(3))), (1, 1, 0), "{out:?}");
    }

    /// A takeover's first key is typed by the new driver's layout: its
    /// table reaches apps before the key; a driver with none tells apps the
    /// layout's unknown, never leaving them the last driver's.
    #[test]
    fn a_new_drivers_layout_reaches_apps_before_its_first_key() {
        use pw_proto::common::{KeyLevels, KeyboardLayout};
        let layout = |c: &str| KeyboardLayout { keys: vec![KeyLevels { code: c.into(), levels: vec!["z".into()], dead: vec![] }] };
        let order = |out: &[Effect]| {
            to_app(out)
                .into_iter()
                .filter_map(|m| match m {
                    ap::HostMessage::KeyboardLayout(k) => Some(format!("layout {}", k.keys.first().map_or("none", |k| k.code.as_str()))),
                    ap::HostMessage::Input { event: InputEvent::Key(k), .. } => Some(format!("key {}", k.code)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, V1);
        resize(&mut s, V1, 800, 600);
        s.handle(Event::FromViewer(V1, ViewerMessage::KeyboardLayout(layout("KeyA"))));
        attach(&mut s, V2);
        resize(&mut s, V2, 800, 600);
        let out = s.handle(Event::FromViewer(V2, ViewerMessage::KeyboardLayout(layout("KeyB"))));
        assert_eq!(order(&out), ["layout KeyB"], "V2 attached last, so drives");
        let out = send(&mut s, V1, 1, key("KeyQ", true));
        assert_eq!(order(&out), ["layout KeyA", "key KeyQ"], "V1's table first, then its key");
        send(&mut s, V1, 2, key("KeyQ", false));
        let out = attach(&mut s, ViewerId(3));
        assert_eq!(order(&out), ["layout none"], "ViewerId(3) sent none: unknown, not V1's");
        let out = send(&mut s, ViewerId(3), 1, key("KeyW", true));
        assert_eq!(order(&out), ["key KeyW"], "still ViewerId(3)'s: nothing more to tell");
    }

    #[test]
    fn alone_a_viewer_with_its_own_seat_drives() {
        let mut s = session();
        app_with_window(&mut s);
        attach_own_seat(&mut s, V2, "guest");
        assert_eq!(configures(&resize(&mut s, V2, 400, 300)), [(400, 300)], "no one shares seat 0: it drives");
        let out = attach(&mut s, V1);
        assert!(seats_told(&out).is_empty());
        assert_eq!(configures(&resize(&mut s, V1, 800, 600)), [(800, 600)], "a viewer on seat 0 takes over");
        send(&mut s, V2, 1, key("KeyB", true));
        let out = send(&mut s, V1, 1, key("KeyA", true));
        assert_eq!(seated(&out), [(0, key("KeyA", true))], "the guest's held key is its seat's, not let go on handoff");
    }

    #[test]
    fn apps_greeted_later_hear_the_seats_and_seats_are_bounded() {
        let mut s = session();
        app_with_window(&mut s);
        for i in 0..ap::MAX_SEATS as u64 + 2 {
            attach_own_seat(&mut s, ViewerId(10 + i), &format!("p{i}"));
        }
        s.handle(Event::AppConnected(AppId(2)));
        let out = s.handle(Event::FromApp(AppId(2), AppMessage::Hello { version: VERSION, app_id: "late".into() }));
        let told = seats_told(&out);
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].len(), ap::MAX_SEATS, "past the limit, viewers share seat 0");
        assert_eq!(told[0].iter().map(|s| s.id).collect::<Vec<_>>(), (1..=ap::MAX_SEATS as u32).collect::<Vec<_>>());
        // A seat let go is given to the next.
        s.handle(Event::ViewerGone(ViewerId(13)));
        let out = attach_own_seat(&mut s, ViewerId(40), "next");
        assert!(seats_told(&out)[0].contains(&ap::Seat { id: 4, name: "next".into() }));
    }
}

mod attachment_states {
    use super::*;

    fn shown(s: &mut Session<Uncompressed>, window: u64, shown: bool) -> Vec<Effect> {
        s.handle(Event::FromViewer(VIEWER, ViewerMessage::WindowShown { window, shown }))
    }

    #[test]
    fn a_detached_session_encodes_nothing_and_its_apps_go_idle() {
        let mut s = session();
        app_with_window(&mut s);
        for value in 1..=5 {
            let out = s.handle(Event::FromApp(APP, full_commit(value, 0)));
            assert!(frames(&out).is_empty() && frame_dones(&out) == 0, "no viewer: nothing encoded, no frame callback: {out:?}");
        }
        // A viewer attaching gets the latest picture, and the app its frame callback.
        let out = attach(&mut s, VIEWER);
        assert_eq!(frames(&out).len(), 1);
        assert_eq!(frame_dones(&out), 1);
    }

    #[test]
    fn a_window_the_viewer_cant_show_gets_no_frames_until_it_can() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, VIEWER);
        s.handle(Event::FromApp(APP, full_commit(1, 0)));
        shown(&mut s, 1, false);
        for value in 2..=4 {
            let out = s.handle(Event::FromApp(APP, full_commit(value, 0)));
            assert!(frames(&out).is_empty() && frame_dones(&out) == 0, "hidden: no frames, and the app idles: {out:?}");
        }
        let out = shown(&mut s, 1, true);
        assert_eq!(frames(&out).len(), 1, "shown again: the latest picture at once");
        assert_eq!(frame_dones(&out), 1);
    }

    #[test]
    fn a_throttled_viewer_gets_nothing_even_for_new_windows() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, VIEWER);
        shown(&mut s, 0, false);
        let out = s.handle(Event::FromApp(APP, full_commit(2, 0)));
        assert!(frames(&out).is_empty(), "{out:?}");
        s.handle(Event::FromApp(
            APP,
            AppMessage::CreateWindow(ap::NewWindow { window: 2, title: "Later".into(), width: 4, height: 4, ..Default::default() }),
        ));
        let mut commit = full_commit(3, 0);
        if let AppMessage::Commit(c) = &mut commit {
            c.window = 2;
        }
        let out = s.handle(Event::FromApp(APP, commit));
        assert!(frames(&out).is_empty(), "a window added while throttled: {out:?}");
        let out = shown(&mut s, 0, true);
        assert_eq!(frames(&out).len(), 2, "both windows' latest pictures");
    }
}

mod devices {
    use super::*;

    fn to_app(out: &[Effect]) -> Vec<&ap::HostMessage> {
        out.iter().filter_map(|e| if let Effect::ToApp(_, m) = e { Some(m) } else { None }).collect()
    }

    const PROOF: [u8; 32] = [7; 32];
    const LAPTOP: ViewerId = ViewerId(1);
    const PHONE: ViewerId = ViewerId(2);
    const STRANGER: ViewerId = ViewerId(3);

    fn secured() -> Session<Uncompressed> {
        session().with_identity(Identity::new(Vec::new(), [1; 32], PROOF))
    }

    fn hello(
        s: &mut Session<Uncompressed>,
        viewer: ViewerId,
        key: Option<DeviceKey>,
        proof: &[u8],
        code: &str,
        control: bool,
    ) -> Vec<Effect> {
        s.handle(Event::ViewerConnected(viewer));
        s.handle(Event::ViewerDevice { viewer, key });
        let hello = ViewerMessage::Hello {
            version: VERSION,
            name: format!("device {}", viewer.0),
            tiles: None,
            control,
            proof: proof.to_vec(),
            code: code.into(),
            own_seat: false,
            shared_pictures: false,
            passed_buffers: None,
            lossy_frames: false,
            non_visual: false,
        };
        s.handle(Event::FromViewer(viewer, hello))
    }

    fn closed(out: &[Effect], viewer: ViewerId) -> Option<&str> {
        out.iter().find_map(|e| match e {
            Effect::CloseViewer(v, reason) if *v == viewer => Some(reason.as_str()),
            _ => None,
        })
    }

    fn control(
        s: &mut Session<Uncompressed>,
        viewer: ViewerId,
        command: vp::control_request::Command,
    ) -> Option<vp::control_reply::Result> {
        let out = s.handle(Event::FromViewer(viewer, ViewerMessage::Control(vp::ControlRequest { id: 1, command: Some(command) })));
        out.into_iter().find_map(|e| match e {
            Effect::ToViewer(v, V::ControlReply(r)) if v == viewer => r.result,
            _ => None,
        })
    }

    #[test]
    fn only_known_devices_get_in_and_local_ones_pair_themselves() {
        let mut s = secured();
        app_with_window(&mut s);
        let out = hello(&mut s, STRANGER, Some([3; 32]), b"", "", false);
        assert!(closed(&out, STRANGER).is_some_and(|r| r.contains("isn't paired")), "{out:?}");
        let out = hello(&mut s, ViewerId(4), None, &PROOF, "", false);
        assert!(closed(&out, ViewerId(4)).is_some_and(|r| r.contains("no certificate")), "{out:?}");
        let out = hello(&mut s, LAPTOP, Some([1; 32]), &PROOF, "", false);
        assert!(closed(&out, LAPTOP).is_none());
        assert!(
            out.iter().any(|e| matches!(e, Effect::StoreDevices(d) if d.len() == 1 && d[0].role == Role::Control)),
            "paired and stored: {out:?}"
        );
        assert!(to_viewer(&out, LAPTOP).iter().any(|m| matches!(m, V::WindowAdded(_))), "it sees the session");
    }

    #[test]
    fn a_device_paired_to_watch_sees_but_cannot_act_and_revoking_it_ends_its_connection() {
        let mut s = secured();
        app_with_window(&mut s);
        s.handle(Event::FromApp(APP, full_commit(0x40, 0)));
        hello(&mut s, LAPTOP, Some([1; 32]), &PROOF, "", false);
        // hostctl on the laptop (the same device) makes a code to watch.
        let Some(vp::control_reply::Result::PairingCode(code)) =
            control(&mut s, LAPTOP, vp::control_request::Command::PairDevice(vp::PairDevice { view_only: true, name: "phone".into() }))
        else {
            panic!("a code")
        };
        let out = hello(&mut s, PHONE, Some([2; 32]), b"", &code.code, false);
        assert!(closed(&out, PHONE).is_none(), "{out:?}");
        assert!(!frames(&out).is_empty(), "it sees the windows");
        // Its input, sizes, closes and control requests do nothing.
        let input = vp::Input { seq: 1, window: 1, event: InputEvent::PointerButton { button: 0, pressed: true } };
        for msg in [
            ViewerMessage::Input(input),
            ViewerMessage::ResizeWindow { window: 1, width: 10, height: 10, states: Default::default(), scale: 1.0 },
            ViewerMessage::CloseWindow { window: 1 },
        ] {
            let out = s.handle(Event::FromViewer(PHONE, msg));
            assert!(to_app(&out).is_empty(), "a watching device reached the app: {out:?}");
        }
        assert!(matches!(
            control(&mut s, PHONE, vp::control_request::Command::ListWindows(vp::ListWindows {})),
            Some(vp::control_reply::Result::Error(_))
        ));
        // The laptop lists the devices and unpairs the phone, whose connection ends.
        let Some(vp::control_reply::Result::Devices(list)) =
            control(&mut s, LAPTOP, vp::control_request::Command::ListDevices(vp::ListDevices {}))
        else {
            panic!()
        };
        assert_eq!(list.devices.len(), 2);
        let phone = list.devices.iter().find(|d| d.view_only).unwrap();
        assert!(list.devices.iter().any(|d| d.this_device && !d.view_only));
        let out = s.handle(Event::FromViewer(
            LAPTOP,
            ViewerMessage::Control(vp::ControlRequest {
                id: 2,
                command: Some(vp::control_request::Command::RevokeDevice(phone.id.clone())),
            }),
        ));
        assert!(closed(&out, PHONE).is_some_and(|r| r.contains("unpaired")), "{out:?}");
        assert!(out.iter().any(|e| matches!(e, Effect::StoreDevices(d) if d.len() == 1)));
        let out = hello(&mut s, ViewerId(5), Some([2; 32]), b"", "", false);
        assert!(closed(&out, ViewerId(5)).is_some(), "it can't come back without pairing again");
    }

    #[test]
    fn control_clients_need_a_device_too() {
        let mut s = secured();
        let out = hello(&mut s, STRANGER, Some([9; 32]), b"", "", true);
        assert!(closed(&out, STRANGER).is_some(), "an unpaired hostctl: {out:?}");
        let out = hello(&mut s, LAPTOP, Some([1; 32]), &PROOF, "", true);
        assert_eq!(to_viewer(&out, LAPTOP), [&V::Welcome { version: VERSION }]);
    }

    #[test]
    fn without_an_identity_everyone_controls() {
        let mut s = session();
        let out = hello(&mut s, STRANGER, None, b"", "", false);
        assert!(closed(&out, STRANGER).is_none());
        assert!(matches!(
            control(&mut s, STRANGER, vp::control_request::Command::PairDevice(vp::PairDevice::default())),
            Some(vp::control_reply::Result::Error(e)) if e.contains("doesn't pair")
        ));
    }

    /// The permission prompt goes only to whoever answers it: the viewer
    /// the user drives among those that may act. It moves when another
    /// takes over or the answerer leaves; a view-only device and a guest
    /// with its own seat never get it; nobody else acts on it.
    #[test]
    fn system_windows_go_only_to_the_viewer_that_answers_them() {
        use pw_proto::common::{A11yNodeChange, A11yProperty, A11yUpdate};
        const PROMPT: AppId = AppId(9);
        let watcher = Device { key: [5; 32], name: "phone".into(), role: Role::View, paired_at: 0 };
        let mut s = session().with_identity(Identity::new(vec![watcher], [1; 32], PROOF));
        app_with_window(&mut s);
        hello(&mut s, LAPTOP, Some([2; 32]), &PROOF, "", false);
        // The prompt opens, with a tree; the laptop alone is shown it.
        s.handle(Event::SystemAppConnected(PROMPT));
        s.handle(Event::FromApp(PROMPT, AppMessage::Hello { version: VERSION, app_id: "host.permissions".into() }));
        let new = ap::NewWindow { window: 1, title: "Allow?".into(), width: 4, height: 4, ..Default::default() };
        let out = s.handle(Event::FromApp(PROMPT, AppMessage::CreateWindow(new)));
        let added = |out: &[Effect], viewer: ViewerId| {
            out.iter().find_map(|e| match e {
                Effect::ToViewer(v, V::WindowAdded(w)) if *v == viewer && w.system => Some(w.window),
                _ => None,
            })
        };
        let removed = |out: &[Effect], viewer: ViewerId, window: u64| {
            out.iter().any(|e| matches!(e, Effect::ToViewer(v, V::WindowRemoved { window: w }) if *v == viewer && *w == window))
        };
        let prompt = added(&out, LAPTOP).expect("the laptop is shown the prompt");
        let node = A11yNodeChange { id: 1, set: vec![A11yProperty::Role("AlertDialog".into())], cleared: vec![] };
        let tree = A11yUpdate { nodes: vec![node], root: 1, focus: 1, reset: true, ..Default::default() };
        s.handle(Event::FromApp(PROMPT, AppMessage::A11yUpdate { window: 1, update: tree, input_serial: 0 }));
        // A view-only phone attaches: it sees the app's window, not the prompt.
        let out = hello(&mut s, PHONE, Some([5; 32]), &[], "", false);
        assert!(out.iter().any(|e| matches!(e, Effect::ToViewer(PHONE, V::Welcome { .. }))), "{out:?}");
        assert_eq!(added(&out, PHONE), None, "a view-only device can't answer, so isn't shown it");
        assert!(!removed(&out, LAPTOP, prompt), "the laptop keeps it: the phone can't act");
        // Another controlling device attaches (it drives now): the prompt moves
        // to it, and its tree reaches its screen reader.
        const DESK: ViewerId = ViewerId(4);
        s.handle(Event::ViewerConnected(DESK));
        s.handle(Event::ViewerDevice { viewer: DESK, key: Some([3; 32]) });
        let hello_msg = ViewerMessage::Hello {
            version: VERSION,
            name: "desk".into(),
            tiles: None,
            control: false,
            proof: PROOF.to_vec(),
            code: String::new(),
            own_seat: false,
            shared_pictures: false,
            passed_buffers: None,
            lossy_frames: false,
            non_visual: false,
        };
        let out = s.handle(Event::FromViewer(DESK, hello_msg));
        assert_eq!(added(&out, DESK), Some(prompt), "the new driver is shown it");
        assert!(removed(&out, LAPTOP, prompt), "and the laptop's goes");
        let out = s.handle(Event::FromViewer(DESK, ViewerMessage::ScreenReader { active: true }));
        assert!(out.iter().any(|e| matches!(e, Effect::ToViewer(DESK, V::A11yUpdate { window, .. }) if *window == prompt)), "its tree");
        // The laptop can't act on it now; the desk can.
        let click = |viewer| {
            Event::FromViewer(
                viewer,
                ViewerMessage::Input(vp::Input { seq: 1, window: prompt, event: InputEvent::PointerButton { button: 0, pressed: true } }),
            )
        };
        let out = s.handle(click(LAPTOP));
        assert!(!out.iter().any(|e| matches!(e, Effect::ToApp(PROMPT, _))), "input from a viewer not shown it is dropped: {out:?}");
        assert_eq!(added(&out, LAPTOP), None, "nor does it take the prompt over by clicking it");
        let out = s.handle(click(DESK));
        assert!(out.iter().any(|e| matches!(e, Effect::ToApp(PROMPT, ap::HostMessage::Input { .. }))), "{out:?}");
        // The laptop is used again: the prompt comes back to it, whole.
        let out = s.handle(Event::FromViewer(
            LAPTOP,
            ViewerMessage::Input(vp::Input { seq: 2, window: 1, event: InputEvent::PointerMotion { x: 1.0, y: 1.0 } }),
        ));
        assert_eq!(added(&out, LAPTOP), Some(prompt));
        assert!(removed(&out, DESK, prompt));
        // The laptop leaves: the desk answers again; the phone never.
        let out = s.handle(Event::ViewerGone(LAPTOP));
        assert_eq!(added(&out, DESK), Some(prompt));
        assert_eq!(added(&out, PHONE), None);
        // And the tree came with it, for the desk's screen reader.
        assert!(out.iter().any(|e| matches!(e, Effect::ToViewer(DESK, V::A11yUpdate { window, .. }) if *window == prompt)), "{out:?}");
    }
}

mod records {
    use super::*;
    use pw_proto::common::{AccessibilitySettings, Capability, ColorScheme, Setting, SettingValue, Theme};

    const V1: ViewerId = ViewerId(1);
    const V2: ViewerId = ViewerId(2);

    fn dark() -> i32 {
        ColorScheme::Dark as i32
    }

    fn theme_sent(out: &[Effect], viewer: ViewerId) -> Option<bool> {
        out.iter().find_map(|e| match e {
            Effect::ToViewer(v, V::Theme(t)) if *v == viewer => Some(t.color_scheme() == ColorScheme::Dark),
            _ => None,
        })
    }

    #[test]
    fn the_theme_and_settings_are_kept_and_come_back() {
        let mut s = session();
        attach(&mut s, V1);
        let theme = Theme { color_scheme: dark(), text_scale: 1.25, ..Default::default() };
        let out = s.handle(Event::FromViewer(V1, ViewerMessage::SetTheme(Box::new(theme.clone()))));
        assert!(out.iter().any(|e| matches!(e, Effect::StoreRecords(t, _) if **t == theme)), "kept: {out:?}");
        let settings = AccessibilitySettings { sticky_keys: true, ..Default::default() };
        let out = s.handle(Event::FromViewer(V1, ViewerMessage::SetAccessibilitySettings(settings)));
        assert!(out.iter().any(|e| matches!(e, Effect::StoreRecords(_, a) if *a == settings)));
        // A restarted host with them: a viewer attaching gets them.
        let mut again = session().with_records(theme.clone(), settings);
        let out = attach(&mut again, V2);
        assert_eq!(theme_sent(&out, V2), Some(true));
        assert!(out.iter().any(|e| matches!(e, Effect::ToViewer(_, V::AccessibilitySettings(a)) if *a == settings)));
    }

    #[test]
    fn a_theme_that_follows_the_device_takes_the_driving_viewers_light_or_dark() {
        let mut s = session();
        attach(&mut s, V1);
        s.handle(Event::FromViewer(V1, ViewerMessage::DeviceAppearance { dark: true }));
        assert_eq!(s.theme.color_scheme(), ColorScheme::NoPreference, "not following yet");
        let out = s.handle(Event::FromViewer(V1, ViewerMessage::SetTheme(Box::new(Theme { follow_device: true, ..Default::default() }))));
        assert_eq!(theme_sent(&out, V1), Some(true), "following: the driving device is dark");
        attach(&mut s, V2);
        let out = s.handle(Event::FromViewer(V2, ViewerMessage::DeviceAppearance { dark: false }));
        assert_eq!(theme_sent(&out, V1), Some(false), "the new driver is light");
        assert!(out.iter().any(|e| matches!(e, Effect::StoreRecords(t, _) if t.color_scheme() == ColorScheme::Light)));
        let out = s.handle(Event::FromViewer(
            V1,
            ViewerMessage::Input(vp::Input { seq: 1, window: 1, event: InputEvent::PointerMotion { x: 0.0, y: 0.0 } }),
        ));
        assert_eq!(theme_sent(&out, V2), Some(true), "V1 drives again: dark");
        // A device that isn't driving doesn't change it.
        let out = s.handle(Event::FromViewer(V2, ViewerMessage::DeviceAppearance { dark: false }));
        assert_eq!(theme_sent(&out, V1), None);
    }

    fn setting(namespace: &str, key: &str, value: SettingValue) -> Setting {
        Setting { namespace: namespace.into(), key: key.into(), value: Some(value) }
    }

    const SWITCHER: AppId = AppId(2);

    /// A session with a window's app, the desktop's theme switcher (granted
    /// the theme capability, or not) and V1 attached.
    fn with_switcher(granted: bool) -> Session<Uncompressed> {
        let grants = if granted { vec![("theme-switcher".to_string(), Capability::Theme)] } else { Vec::new() };
        let mut s = session().with_permissions(Permissions::new(grants));
        app_with_window(&mut s);
        s.handle(Event::AppConnected(SWITCHER));
        s.handle(Event::FromApp(SWITCHER, AppMessage::Hello { version: VERSION, app_id: "theme-switcher".into() }));
        attach(&mut s, V1);
        s
    }

    #[test]
    fn an_app_granted_the_theme_sets_it_for_everyone() {
        let mut s = with_switcher(true);
        let icons = setting("org.gnome.desktop.interface", "icon-theme", SettingValue::Text("Yaru-blue".into()));
        let theme = Theme { color_scheme: dark(), settings: vec![icons], ..Default::default() };
        let out = s.handle(Event::FromApp(SWITCHER, AppMessage::SetTheme(Box::new(theme.clone()))));
        let told = ap::HostMessage::Theme(Box::new(theme.clone()));
        assert!(out.iter().any(|e| matches!(e, Effect::ToApp(APP, m) if *m == told)), "the other app is told: {out:?}");
        assert!(out.iter().any(|e| matches!(e, Effect::ToApp(SWITCHER, m) if *m == told)), "and the switcher");
        assert!(to_viewer(&out, V1).contains(&&V::Theme(Box::new(theme.clone()))), "and the viewer");
        assert!(out.iter().any(|e| matches!(e, Effect::StoreRecords(t, _) if **t == theme)), "kept");
    }

    #[test]
    fn an_app_without_the_grant_changes_nothing() {
        let mut s = with_switcher(false);
        let out = s.handle(Event::FromApp(SWITCHER, AppMessage::SetTheme(Box::new(Theme { color_scheme: dark(), ..Default::default() }))));
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(s.theme, Theme::default());
    }

    #[test]
    fn a_controlling_device_reads_and_sets_the_theme_on_the_control_channel() {
        use vp::{control_reply::Result as R, control_request::Command};
        let mut s = with_switcher(false);
        let ask = |s: &mut Session<Uncompressed>, command| {
            let out = s.handle(Event::FromViewer(V1, ViewerMessage::Control(vp::ControlRequest { id: 3, command: Some(command) })));
            let reply = out.iter().find_map(|e| match e {
                Effect::ToViewer(V1, V::ControlReply(r)) => r.result.clone(),
                _ => None,
            });
            (reply, out)
        };
        let theme = Theme { color_scheme: dark(), text_scale: 1.5, ..Default::default() };
        let (reply, out) = ask(&mut s, Command::SetTheme(Box::new(theme.clone())));
        assert_eq!(reply, Some(R::Ok(true)));
        assert!(out.iter().any(|e| matches!(e, Effect::ToApp(APP, ap::HostMessage::Theme(t)) if **t == theme)), "{out:?}");
        assert_eq!(ask(&mut s, Command::GetTheme(vp::GetTheme {})).0, Some(R::Theme(Box::new(theme))));
    }

    #[test]
    fn settings_are_one_per_key_the_last_given_and_never_the_typed_fields() {
        let mut s = with_switcher(true);
        let gaps = |n| setting("org.omarchy.theme", "gaps", SettingValue::Integer(n));
        let radius = setting("org.omarchy.theme", "corner-radius", SettingValue::Number(8.0));
        let appearance = setting("org.freedesktop.appearance", "color-scheme", SettingValue::Integer(1));
        let theme = Theme { settings: vec![gaps(5), radius.clone(), appearance, gaps(10)], ..Default::default() };
        s.handle(Event::FromApp(SWITCHER, AppMessage::SetTheme(Box::new(theme))));
        assert_eq!(s.theme.settings, [radius, gaps(10)]);
    }
}

mod desktops {
    use super::*;

    const DESK: ViewerId = ViewerId(1);
    const LAPTOP: ViewerId = ViewerId(2);

    fn authority(out: &[Effect], viewer: ViewerId) -> Option<bool> {
        out.iter().find_map(|e| match e {
            Effect::ToViewer(v, V::Layout { authority, .. }) if *v == viewer => Some(*authority),
            _ => None,
        })
    }

    #[test]
    fn the_layout_authority_is_the_desktop_the_user_is_driving() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, DESK);
        let out = s.handle(Event::FromViewer(DESK, ViewerMessage::ClaimLayout));
        assert_eq!(authority(&out, DESK), Some(true));
        attach(&mut s, LAPTOP);
        let out = s.handle(Event::FromViewer(LAPTOP, ViewerMessage::ClaimLayout));
        assert_eq!(authority(&out, LAPTOP), Some(true), "the laptop drives (it attached last): it takes the layout");
        let motion = |seq| ViewerMessage::Input(vp::Input { seq, window: 1, event: InputEvent::PointerMotion { x: 0.0, y: 0.0 } });
        let out = s.handle(Event::FromViewer(DESK, motion(1)));
        assert_eq!(authority(&out, DESK), Some(true), "the desk is used again: authority goes back");
        assert_eq!(authority(&out, LAPTOP), Some(false));
        let out = s.handle(Event::FromViewer(DESK, motion(2)));
        assert_eq!(authority(&out, DESK), None, "no change, no broadcast");
    }
}

mod microphone {
    use super::*;
    use pw_audio::{AudioCodec, AudioEncoder};
    use pw_proto::common::Capability;

    const OTHER: ViewerId = ViewerId(2);

    /// A session whose app ("test") is granted the microphone (or not), a
    /// window open, and a viewer attached.
    fn session(granted: bool) -> Session<Uncompressed, NoSharedMemory, pw_audio::Raw> {
        let grants = if granted { vec![("test".to_string(), Capability::Microphone)] } else { Vec::new() };
        let mut s = audio_session().with_permissions(Permissions::new(grants));
        app_with_window(&mut s);
        attach(&mut s, VIEWER);
        s
    }

    fn wanted(effects: &[Effect]) -> Vec<(ViewerId, bool, Vec<String>)> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::ToViewer(v, V::MicrophoneWanted { on, apps }) => Some((*v, *on, apps.clone())),
                _ => None,
            })
            .collect()
    }

    fn heard(effects: &[Effect]) -> Vec<(u32, Vec<f32>)> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::ToApp(APP, ap::HostMessage::MicrophoneData { stream, samples, .. }) => {
                    Some((*stream, samples.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect()))
                }
                _ => None,
            })
            .collect()
    }

    /// 10 ms of `value` from a viewer's microphone (Raw stands in for Opus).
    fn packet(seq: u64, value: f32) -> ViewerMessage {
        let mut data = Vec::new();
        pw_audio::Raw.encoder(48_000, 1).unwrap().encode(&[value; 480], &mut data).unwrap();
        ViewerMessage::Microphone(vp::MicrophonePacket { seq, data: Bytes::from(data) })
    }

    #[test]
    fn an_app_without_the_grant_is_refused_and_no_viewer_is_asked() {
        let mut s = session(false);
        let out = s.handle(Event::FromApp(APP, AppMessage::MicrophoneOpen { stream: 1 }));
        assert!(matches!(&out[..], [Effect::ToApp(APP, ap::HostMessage::MicrophoneEnded { stream: 1, .. })]), "{out:?}");
        assert!(heard(&s.handle(Event::FromViewer(VIEWER, packet(1, 0.5)))).is_empty());
    }

    #[test]
    fn the_driving_viewer_is_asked_and_heard_by_every_open_stream() {
        let mut s = session(true);
        let out = s.handle(Event::FromApp(APP, AppMessage::MicrophoneOpen { stream: 1 }));
        assert_eq!(wanted(&out), [(VIEWER, true, vec!["test".to_string()])]);
        assert!(s.handle(Event::FromApp(APP, AppMessage::MicrophoneOpen { stream: 2 })).is_empty(), "already asked, same apps");
        let got = heard(&s.handle(Event::FromViewer(VIEWER, packet(1, 0.5))));
        assert_eq!(got.iter().map(|(stream, _)| *stream).collect::<Vec<_>>(), [1, 2]);
        assert!(got.iter().all(|(_, samples)| samples.len() == 480 && samples.iter().all(|x| (x - 0.5).abs() < 1e-3)));
        // A repeat is dropped; two lost packets are concealed.
        assert!(heard(&s.handle(Event::FromViewer(VIEWER, packet(1, 0.5)))).is_empty());
        assert_eq!(heard(&s.handle(Event::FromViewer(VIEWER, packet(4, 0.5)))).len(), 2 * 3);
        // One stream closes; with the last, the viewer is told to stop.
        s.handle(Event::FromApp(APP, AppMessage::MicrophoneClose { stream: 1 }));
        assert_eq!(heard(&s.handle(Event::FromViewer(VIEWER, packet(5, 0.5)))).len(), 1);
        let out = s.handle(Event::FromApp(APP, AppMessage::MicrophoneClose { stream: 2 }));
        assert_eq!(wanted(&out), [(VIEWER, false, vec![])]);
    }

    #[test]
    fn the_ask_follows_the_driver_and_others_arent_heard() {
        let mut s = session(true);
        s.handle(Event::FromApp(APP, AppMessage::MicrophoneOpen { stream: 1 }));
        // Another viewer attaches: it drives now, so it's asked instead.
        let out = attach(&mut s, OTHER);
        assert_eq!(wanted(&out), [(VIEWER, false, vec![]), (OTHER, true, vec!["test".to_string()])]);
        assert!(heard(&s.handle(Event::FromViewer(VIEWER, packet(1, 0.5)))).is_empty(), "the old driver isn't heard");
        assert_eq!(heard(&s.handle(Event::FromViewer(OTHER, packet(1, 0.25)))).len(), 1);
        // It leaves: the first is asked again, from its own packet 1.
        let out = s.handle(Event::ViewerGone(OTHER));
        assert_eq!(wanted(&out), [(VIEWER, true, vec!["test".to_string()])]);
        assert_eq!(heard(&s.handle(Event::FromViewer(VIEWER, packet(1, 0.5)))).len(), 1);
    }

    #[test]
    fn revoking_the_grant_ends_the_streams_and_the_ask() {
        let mut s = session(true);
        s.handle(Event::FromApp(APP, AppMessage::MicrophoneOpen { stream: 1 }));
        let revoke = vp::ControlRequest {
            id: 1,
            command: Some(vp::control_request::Command::SetPermission(vp::SetPermission {
                scope: None,
                app_id: "test".into(),
                capability: Capability::Microphone as i32,
                granted: false,
            })),
        };
        let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::Control(revoke)));
        assert!(out.iter().any(|e| matches!(e, Effect::ToApp(APP, ap::HostMessage::MicrophoneEnded { stream: 1, .. }))), "{out:?}");
        assert_eq!(wanted(&out), [(VIEWER, false, vec![])]);
    }

    #[test]
    fn streams_are_bounded_per_app_and_go_with_their_app() {
        let mut s = session(true);
        for stream in 0..MIC_STREAMS_PER_APP as u32 {
            s.handle(Event::FromApp(APP, AppMessage::MicrophoneOpen { stream }));
        }
        let out = s.handle(Event::FromApp(APP, AppMessage::MicrophoneOpen { stream: 99 }));
        assert!(out.iter().any(|e| matches!(e, Effect::CloseApp(APP, _))), "one past the floor is a protocol error");
        assert_eq!(wanted(&out), [(VIEWER, false, vec![])], "the app went, and its streams");
    }
}

mod prompt {
    use super::*;
    use pw_proto::common::Capability;

    const PROMPT: AppId = AppId(9);

    fn pending(effects: &[Effect], to: AppId) -> Option<Vec<(String, Capability)>> {
        effects.iter().find_map(|e| match e {
            Effect::ToApp(app, ap::HostMessage::CapabilitiesPending(list)) if *app == to => {
                Some(list.iter().map(|p| (p.app_id.clone(), p.capability)).collect())
            }
            _ => None,
        })
    }

    #[test]
    fn the_prompt_hears_requests_and_its_decision_answers_the_app() {
        let mut s = session();
        app_with_window(&mut s);
        s.handle(Event::SystemAppConnected(PROMPT));
        let out = s.handle(Event::FromApp(PROMPT, AppMessage::Hello { version: VERSION, app_id: "host.prompt".into() }));
        assert_eq!(pending(&out, PROMPT), Some(vec![]), "told on hello, even of nothing");
        let out = s.handle(Event::FromApp(
            APP,
            AppMessage::RequestCapability { scope: Default::default(), capability: Capability::Microphone, reason: "calls".into() },
        ));
        assert_eq!(pending(&out, PROMPT), Some(vec![("test".into(), Capability::Microphone)]));
        assert_eq!(pending(&out, APP), None, "apps don't hear others' requests");
        // Asking again changes nothing, so nothing's sent.
        let out = s.handle(Event::FromApp(
            APP,
            AppMessage::RequestCapability { scope: Default::default(), capability: Capability::Microphone, reason: "calls".into() },
        ));
        assert_eq!(pending(&out, PROMPT), None);
        let decide = AppMessage::DecideCapability {
            scope: Default::default(),
            app_id: "test".into(),
            capability: Capability::Microphone,
            granted: true,
        };
        let out = s.handle(Event::FromApp(PROMPT, decide));
        assert!(out.contains(&Effect::ToApp(APP, ap::HostMessage::CapabilityResult { capability: Capability::Microphone, granted: true })));
        assert!(out.iter().any(|e| matches!(e, Effect::StoreGrants(g) if g.len() == 1)), "remembered: {out:?}");
        assert_eq!(pending(&out, PROMPT), Some(vec![]), "nothing waits now");
    }

    #[test]
    fn an_app_that_isnt_the_hosts_own_cant_decide() {
        let mut s = session();
        app_with_window(&mut s);
        let decide = AppMessage::DecideCapability {
            scope: Default::default(),
            app_id: "test".into(),
            capability: Capability::ScreenCapture,
            granted: true,
        };
        let out = s.handle(Event::FromApp(APP, decide));
        assert!(out.iter().any(|e| matches!(e, Effect::CloseApp(APP, _))), "{out:?}");
        assert!(!out.iter().any(|e| matches!(e, Effect::StoreGrants(_))));
    }
}

mod shortcuts {
    use super::*;
    use pw_proto::common::{Capability, Key, Modifiers};

    const OTHER: AppId = AppId(2);

    fn key(seq: u64, code: &str, modifiers: u32, pressed: bool) -> ViewerMessage {
        let event = InputEvent::Key(Key { code: code.into(), pressed, modifiers: Modifiers(modifiers), ..Default::default() });
        ViewerMessage::Input(vp::Input { seq, window: 1, event })
    }

    /// "test" (APP, with the window) and "caller" (OTHER, granted global
    /// shortcuts), and a viewer.
    fn session() -> Session<Uncompressed> {
        let mut s = super::session().with_permissions(Permissions::new([("caller".to_string(), Capability::GlobalShortcut)]));
        app_with_window(&mut s);
        s.handle(Event::AppConnected(OTHER));
        s.handle(Event::FromApp(OTHER, AppMessage::Hello { version: VERSION, app_id: "caller".into() }));
        attach(&mut s, VIEWER);
        s
    }

    fn register(id: u32) -> AppMessage {
        AppMessage::RegisterShortcut {
            id,
            code: "KeyK".into(),
            modifiers: Modifiers::CONTROL | Modifiers::ALT,
            description: "Push to talk".into(),
        }
    }

    #[test]
    fn a_registered_shortcut_reaches_its_app_instead_of_the_window() {
        let mut s = session();
        assert!(s.handle(Event::FromApp(OTHER, register(4))).is_empty(), "registered");
        let ctrl_alt = Modifiers::CONTROL | Modifiers::ALT;
        let out = s.handle(Event::FromViewer(VIEWER, key(1, "KeyK", ctrl_alt, true)));
        assert_eq!(out, [Effect::ToApp(OTHER, ap::HostMessage::ShortcutActivated { id: 4 })]);
        assert!(s.handle(Event::FromViewer(VIEWER, key(2, "KeyK", ctrl_alt, false))).is_empty(), "its release is taken too");
        // Without the modifiers it's an ordinary key for the window.
        let out = s.handle(Event::FromViewer(VIEWER, key(3, "KeyK", 0, true)));
        assert!(matches!(&out[..], [Effect::ToApp(APP, ap::HostMessage::Input { .. })]), "{out:?}");
        // Unregistered: the window gets it.
        s.handle(Event::FromApp(OTHER, AppMessage::UnregisterShortcut { id: 4 }));
        let out = s.handle(Event::FromViewer(VIEWER, key(4, "KeyK", ctrl_alt, true)));
        assert!(matches!(&out[..], [Effect::ToApp(APP, ap::HostMessage::Input { .. })]), "{out:?}");
    }

    #[test]
    fn shortcuts_are_refused_without_the_grant_or_when_taken_and_go_when_revoked() {
        let mut s = session();
        let refused =
            |out: &[Effect], app| out.iter().any(|e| matches!(e, Effect::ToApp(a, ap::HostMessage::ShortcutRefused { .. }) if *a == app));
        assert!(refused(&s.handle(Event::FromApp(APP, register(1))), APP), "not granted");
        s.handle(Event::FromApp(OTHER, register(4)));
        let mut s2 = s;
        s2.handle(Event::FromViewer(
            VIEWER,
            ViewerMessage::Control(vp::ControlRequest {
                id: 1,
                command: Some(vp::control_request::Command::SetPermission(vp::SetPermission {
                    scope: None,
                    app_id: "test".into(),
                    capability: Capability::GlobalShortcut as i32,
                    granted: true,
                })),
            }),
        ));
        assert!(refused(&s2.handle(Event::FromApp(APP, register(1))), APP), "another app holds the combination");
        let revoke = vp::ControlRequest {
            id: 2,
            command: Some(vp::control_request::Command::SetPermission(vp::SetPermission {
                scope: None,
                app_id: "caller".into(),
                capability: Capability::GlobalShortcut as i32,
                granted: false,
            })),
        };
        let out = s2.handle(Event::FromViewer(VIEWER, ViewerMessage::Control(revoke)));
        assert!(refused(&out, OTHER), "revoked: {out:?}");
        let out = s2.handle(Event::FromViewer(VIEWER, key(1, "KeyK", Modifiers::CONTROL | Modifiers::ALT, true)));
        assert!(matches!(&out[..], [Effect::ToApp(APP, ap::HostMessage::Input { .. })]), "the window gets it now: {out:?}");
    }

    #[test]
    fn shortcuts_are_bounded_per_app() {
        let mut s = session();
        for id in 0..SHORTCUTS_PER_APP as u32 {
            let r = AppMessage::RegisterShortcut { id, code: format!("F{id}"), modifiers: 0, description: String::new() };
            assert!(s.handle(Event::FromApp(OTHER, r)).is_empty());
        }
        let out = s.handle(Event::FromApp(OTHER, register(99)));
        assert!(out.iter().any(|e| matches!(e, Effect::ToApp(OTHER, ap::HostMessage::ShortcutRefused { id: 99, .. }))), "{out:?}");
    }
}

mod capture {
    use super::*;
    use pw_proto::common::Capability;

    const CALLER: AppId = AppId(2);
    const PROMPT: AppId = AppId(9);

    /// "test" (APP) with a drawn window, "caller" granted screen capture, and the prompt.
    fn session() -> Session<Uncompressed> {
        let mut s = super::session().with_permissions(Permissions::new([("caller".to_string(), Capability::ScreenCapture)]));
        app_with_window(&mut s);
        s.handle(Event::FromApp(APP, full_commit(7, 0)));
        s.handle(Event::AppConnected(CALLER));
        s.handle(Event::FromApp(CALLER, AppMessage::Hello { version: VERSION, app_id: "caller".into() }));
        s.handle(Event::SystemAppConnected(PROMPT));
        s.handle(Event::FromApp(PROMPT, AppMessage::Hello { version: VERSION, app_id: "host.prompt".into() }));
        s
    }

    fn pick(out: &[Effect]) -> Option<(u32, Vec<u64>)> {
        out.iter().find_map(|e| match e {
            Effect::ToApp(PROMPT, ap::HostMessage::CapturePick { request, windows, .. }) => {
                Some((*request, windows.iter().map(|w| w.window).collect()))
            }
            _ => None,
        })
    }

    fn frames(out: &[Effect]) -> Vec<(u32, u32, u8)> {
        out.iter()
            .filter_map(|e| match e {
                Effect::ToApp(CALLER, ap::HostMessage::CaptureFrame { width, height, pixels, .. }) => Some((*width, *height, pixels[0])),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_user_picks_a_window_and_its_pictures_reach_the_app_at_most_15_a_second() {
        let mut s = session();
        let out = s.handle_at(Event::FromApp(CALLER, AppMessage::CaptureOpen { stream: 1, desktop: false }), 1_000_000);
        let (request, windows) = pick(&out).expect("the prompt asked to pick");
        assert_eq!(windows, [1], "the session's window (not the prompt's)");
        let out = s.handle_at(Event::FromApp(PROMPT, AppMessage::CapturePicked { request, window: 1, desktop: false }), 1_010_000);
        assert!(out.contains(&Effect::ToApp(CALLER, ap::HostMessage::CaptureStarted { stream: 1, title: "T".into() })));
        assert_eq!(frames(&out), [(4, 4, 7)], "the first frame at once");
        // A new picture 10 ms later waits; the wake sends it when due.
        let out = s.handle_at(Event::FromApp(APP, full_commit(9, 0)), 1_020_000);
        assert!(frames(&out).is_empty(), "too soon");
        assert!(out.iter().any(|e| matches!(e, Effect::WakeAt(at) if *at == 1_010_000 + 66_666)), "{out:?}");
        let out = s.handle_at(Event::Wake, 1_080_000);
        assert_eq!(frames(&out), [(4, 4, 9)]);
        // The window goes: so does the capture.
        let out = s.handle_at(Event::FromApp(APP, AppMessage::DestroyWindow { window: 1 }), 1_200_000);
        assert!(out.iter().any(|e| matches!(e, Effect::ToApp(CALLER, ap::HostMessage::CaptureEnded { stream: 1, .. }))), "{out:?}");
    }

    #[test]
    fn refusals_not_granted_and_only_the_prompt_picks() {
        let mut s = session();
        // Not granted: ended at once, no pick.
        let out = s.handle(Event::FromApp(APP, AppMessage::CaptureOpen { stream: 1, desktop: false }));
        assert!(matches!(&out[..], [Effect::ToApp(APP, ap::HostMessage::CaptureEnded { stream: 1, .. })]), "{out:?}");
        // The user doesn't share.
        let out = s.handle(Event::FromApp(CALLER, AppMessage::CaptureOpen { stream: 2, desktop: false }));
        let (request, _) = pick(&out).unwrap();
        let out = s.handle(Event::FromApp(PROMPT, AppMessage::CapturePicked { request, window: 0, desktop: false }));
        assert!(out.iter().any(|e| matches!(e, Effect::ToApp(CALLER, ap::HostMessage::CaptureEnded { stream: 2, .. }))), "{out:?}");
        // An app that isn't the host's own can't pick.
        let out = s.handle(Event::FromApp(CALLER, AppMessage::CaptureOpen { stream: 3, desktop: false }));
        let (request, _) = pick(&out).unwrap();
        let out = s.handle(Event::FromApp(CALLER, AppMessage::CapturePicked { request, window: 1, desktop: false }));
        assert!(out.iter().any(|e| matches!(e, Effect::CloseApp(CALLER, _))), "{out:?}");
    }

    #[test]
    fn revoking_ends_the_capture_and_a_late_prompt_hears_waiting_picks() {
        let mut s = super::session().with_permissions(Permissions::new([("caller".to_string(), Capability::ScreenCapture)]));
        app_with_window(&mut s);
        s.handle(Event::AppConnected(CALLER));
        s.handle(Event::FromApp(CALLER, AppMessage::Hello { version: VERSION, app_id: "caller".into() }));
        s.handle(Event::FromApp(CALLER, AppMessage::CaptureOpen { stream: 1, desktop: false }));
        // The prompt comes later: it hears the pick waiting.
        s.handle(Event::SystemAppConnected(PROMPT));
        let out = s.handle(Event::FromApp(PROMPT, AppMessage::Hello { version: VERSION, app_id: "host.prompt".into() }));
        let (request, _) = pick(&out).expect("the waiting pick");
        s.handle(Event::FromApp(PROMPT, AppMessage::CapturePicked { request, window: 1, desktop: false }));
        attach(&mut s, VIEWER);
        let revoke = vp::ControlRequest {
            id: 1,
            command: Some(vp::control_request::Command::SetPermission(vp::SetPermission {
                scope: None,
                app_id: "caller".into(),
                capability: Capability::ScreenCapture as i32,
                granted: false,
            })),
        };
        let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::Control(revoke)));
        assert!(out.iter().any(|e| matches!(e, Effect::ToApp(CALLER, ap::HostMessage::CaptureEnded { stream: 1, .. }))), "{out:?}");
    }
    /// Draft 39: an app that can capture from the desktop (a portal backend)
    /// has the prompt offer it; picking it ends the capture with `desktop`.
    /// A pick that didn't offer it, answered with it, is not sharing.
    #[test]
    fn a_pick_may_end_on_the_desktop_only_when_it_offered_it() {
        let offered = |out: &[Effect]| {
            out.iter().find_map(|e| match e {
                Effect::ToApp(PROMPT, ap::HostMessage::CapturePick { desktop, .. }) => Some(*desktop),
                _ => None,
            })
        };
        let ended = |out: &[Effect], stream: u32| {
            out.iter().find_map(|e| match e {
                Effect::ToApp(CALLER, ap::HostMessage::CaptureEnded { stream: s, desktop, .. }) if *s == stream => Some(*desktop),
                _ => None,
            })
        };
        let mut s = session();
        let out = s.handle(Event::FromApp(CALLER, AppMessage::CaptureOpen { stream: 1, desktop: true }));
        assert_eq!(offered(&out), Some(true));
        let (request, _) = pick(&out).unwrap();
        let out = s.handle(Event::FromApp(PROMPT, AppMessage::CapturePicked { request, window: 0, desktop: true }));
        assert_eq!(ended(&out, 1), Some(true), "{out:?}");
        assert!(!out.iter().any(|e| matches!(e, Effect::ToApp(CALLER, ap::HostMessage::CaptureStarted { .. }))));
        // Not offered: the desktop is no answer, even with a window named.
        let out = s.handle(Event::FromApp(CALLER, AppMessage::CaptureOpen { stream: 2, desktop: false }));
        assert_eq!(offered(&out), Some(false));
        let (request, _) = pick(&out).unwrap();
        let out = s.handle(Event::FromApp(PROMPT, AppMessage::CapturePicked { request, window: 1, desktop: true }));
        assert_eq!(ended(&out, 2), Some(false), "{out:?}");
        // Offered, and a window picked after all: it's captured.
        let out = s.handle(Event::FromApp(CALLER, AppMessage::CaptureOpen { stream: 3, desktop: true }));
        let (request, _) = pick(&out).unwrap();
        let out = s.handle(Event::FromApp(PROMPT, AppMessage::CapturePicked { request, window: 1, desktop: false }));
        assert!(out.iter().any(|e| matches!(e, Effect::ToApp(CALLER, ap::HostMessage::CaptureStarted { stream: 3, .. }))), "{out:?}");
        // A prompt that comes later hears the offer with the waiting pick.
        s.handle(Event::FromApp(CALLER, AppMessage::CaptureOpen { stream: 4, desktop: true }));
        s.handle(Event::SystemAppConnected(AppId(9)));
        let out = s.handle(Event::FromApp(AppId(9), AppMessage::Hello { version: VERSION, app_id: "host.prompt".into() }));
        assert!(out.iter().any(|e| matches!(e, Effect::ToApp(AppId(9), ap::HostMessage::CapturePick { desktop: true, .. }))), "{out:?}");
    }
}

mod app_drafts {
    use super::*;

    /// Since libap froze at draft 38, the host takes apps speaking any draft
    /// from then to its own, and welcomes each with the draft it spoke.
    #[test]
    fn apps_from_the_frozen_draft_to_the_hosts_are_welcomed_with_their_own() {
        let mut s = session();
        for (i, version) in [pw_proto::OLDEST_APP_VERSION, VERSION].into_iter().enumerate() {
            let app = AppId(10 + i as u64);
            s.handle(Event::AppConnected(app));
            let out = s.handle(Event::FromApp(app, AppMessage::Hello { version, app_id: "org.example.App".into() }));
            assert!(
                out.iter()
                    .any(|e| matches!(e, Effect::ToApp(a, ap::HostMessage::Welcome { version: v, .. }) if *a == app && *v == version)),
                "{out:?}"
            );
        }
        for (i, version) in [pw_proto::OLDEST_APP_VERSION - 1, VERSION + 1].into_iter().enumerate() {
            let app = AppId(20 + i as u64);
            s.handle(Event::AppConnected(app));
            let out = s.handle(Event::FromApp(app, AppMessage::Hello { version, app_id: "org.example.App".into() }));
            assert!(out.iter().any(|e| matches!(e, Effect::CloseApp(a, _) if *a == app)), "draft {version}: {out:?}");
        }
    }
}

mod app_control {
    use super::*;
    use pw_proto::common::Capability;
    use vp::{control_reply::Result as R, control_request::Command};

    const TOOL: AppId = AppId(2);

    fn session(grants: &[Capability]) -> Session<Uncompressed> {
        let grants: Vec<(String, Capability)> = grants.iter().map(|&c| ("tool".to_string(), c)).collect();
        let mut s = super::session().with_permissions(Permissions::new(grants));
        app_with_window(&mut s);
        s.handle(Event::AppConnected(TOOL));
        s.handle(Event::FromApp(TOOL, AppMessage::Hello { version: VERSION, app_id: "tool".into() }));
        s
    }

    fn ask(s: &mut Session<Uncompressed>, command: Command) -> (Option<R>, Vec<Effect>) {
        let out = s.handle(Event::FromApp(TOOL, AppMessage::HostControl(vp::ControlRequest { id: 7, command: Some(command) })));
        let reply = out.iter().find_map(|e| match e {
            Effect::ToApp(TOOL, ap::HostMessage::HostControlReply(r)) if r.id == 7 => r.result.clone(),
            _ => None,
        });
        (reply, out)
    }

    #[test]
    fn each_command_needs_its_capability_and_devices_commands_arent_for_apps() {
        let mut s = session(&[]);
        let (reply, _) = ask(&mut s, Command::ListWindows(vp::ListWindows {}));
        assert!(matches!(&reply, Some(R::Error(e)) if e.contains("window-control")), "{reply:?}");
        let (reply, _) = ask(&mut s, Command::PairDevice(vp::PairDevice { view_only: false, name: String::new() }));
        assert!(matches!(&reply, Some(R::Error(e)) if e.contains("only devices")), "{reply:?}");
        let (reply, _) = ask(&mut s, Command::ListPermissions(vp::ListPermissions {}));
        assert!(matches!(&reply, Some(R::Error(_))), "an app can't read the grants: {reply:?}");
    }

    #[test]
    fn granted_window_control_and_input_injection_act_on_other_apps_windows() {
        let mut s = session(&[Capability::WindowControl, Capability::InputInjection]);
        let (reply, _) = ask(&mut s, Command::ListWindows(vp::ListWindows {}));
        let Some(R::Windows(list)) = reply else { panic!("{reply:?}") };
        assert_eq!(list.windows.iter().map(|w| (w.window, w.app_id.as_str())).collect::<Vec<_>>(), [(1, "test")]);
        let (reply, out) = ask(&mut s, Command::Close(vp::WindowCommand { window: 1 }));
        assert_eq!(reply, Some(R::Ok(true)));
        assert!(out.contains(&Effect::ToApp(APP, ap::HostMessage::CloseRequested { window: 1 })));
        let event = InputEvent::PointerButton { button: 0, pressed: true };
        let (reply, out) = ask(&mut s, Command::Input(vp::ScriptedInput { window: 1, event: Some(event.to_wire()) }));
        assert_eq!(reply, Some(R::Ok(true)));
        assert!(
            out.iter().any(|e| matches!(e, Effect::ToApp(APP, ap::HostMessage::Input { event: InputEvent::PointerButton { .. }, .. })))
        );
        // Screen capture wasn't granted: no screenshot.
        let (reply, _) = ask(&mut s, Command::Screenshot(vp::WindowCommand { window: 1 }));
        assert!(matches!(&reply, Some(R::Error(e)) if e.contains("screen-capture")), "{reply:?}");
    }
    #[test]
    fn any_app_reads_the_theme_and_one_granted_it_sets_it() {
        use pw_proto::common::{ColorScheme, Theme};
        let dark = Theme { color_scheme: ColorScheme::Dark as i32, ..Default::default() };
        let mut s = session(&[]);
        let (reply, _) = ask(&mut s, Command::GetTheme(vp::GetTheme {}));
        assert_eq!(reply, Some(R::Theme(Box::default())));
        let (reply, out) = ask(&mut s, Command::SetTheme(Box::new(dark.clone())));
        assert!(matches!(&reply, Some(R::Error(e)) if e.contains("theme")), "{reply:?}");
        assert!(!out.iter().any(|e| matches!(e, Effect::StoreRecords(..))), "not set: {out:?}");
        let mut s = session(&[Capability::Theme]);
        let (reply, out) = ask(&mut s, Command::SetTheme(Box::new(dark.clone())));
        assert_eq!(reply, Some(R::Ok(true)));
        assert!(out.contains(&Effect::ToApp(APP, ap::HostMessage::Theme(Box::new(dark.clone())))), "told: {out:?}");
        assert_eq!(ask(&mut s, Command::GetTheme(vp::GetTheme {})).0, Some(R::Theme(Box::new(dark))));
    }
}

mod watch {
    use super::*;
    use pw_proto::common::{A11yAction, A11yNode, A11yUpdate, Capability};

    const READER: AppId = AppId(2);

    fn button_tree() -> A11yUpdate {
        let button = A11yNode { id: 2, role: "Button".into(), label: "Save".into(), actions: A11yNode::CAN_CLICK, ..Default::default() };
        let root = A11yNode { id: 1, role: "Window".into(), children: vec![2], ..Default::default() };
        A11yUpdate { nodes: [root, button].iter().map(pw_a11y::whole).collect(), removed: vec![], root: 1, focus: 2, reset: true }
    }

    fn session(granted: bool) -> Session<Uncompressed> {
        let grants = if granted { vec![("reader".to_string(), Capability::AssistiveTechnology)] } else { Vec::new() };
        let mut s = super::session().with_permissions(Permissions::new(grants));
        app_with_window(&mut s);
        s.handle(Event::FromApp(APP, AppMessage::A11yUpdate { window: 1, update: button_tree(), input_serial: 0 }));
        s.handle(Event::AppConnected(READER));
        s.handle(Event::FromApp(READER, AppMessage::Hello { version: VERSION, app_id: "reader".into() }));
        s
    }

    fn trees(out: &[Effect]) -> Vec<(u64, String, usize)> {
        out.iter()
            .filter_map(|e| match e {
                Effect::ToApp(READER, ap::HostMessage::A11yTreeOf { window, app_id, update }) => {
                    Some((*window, app_id.clone(), update.nodes.len()))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_watcher_gets_every_tree_and_its_changes_and_acts_on_nodes() {
        let mut s = session(true);
        let out = s.handle(Event::FromApp(READER, AppMessage::A11yWatch { on: true }));
        assert_eq!(trees(&out), [(1, "test".to_string(), 2)], "the window's tree, whole");
        // A change reaches it.
        let relabel = A11yUpdate {
            nodes: vec![pw_a11y::whole(&A11yNode { id: 2, role: "Button".into(), label: "Saved".into(), ..Default::default() })],
            root: 1,
            focus: 2,
            ..Default::default()
        };
        let out = s.handle(Event::FromApp(APP, AppMessage::A11yUpdate { window: 1, update: relabel, input_serial: 0 }));
        assert_eq!(trees(&out), [(1, "test".to_string(), 1)]);
        // It presses the button: the window's app hears.
        let out = s.handle(Event::FromApp(READER, AppMessage::A11yActOn { window: 1, action: A11yAction::Click { node: 2 } }));
        assert_eq!(out[0], Effect::ToApp(APP, ap::HostMessage::A11yAction { window: 1, action: A11yAction::Click { node: 2 } }));
        assert!(out.contains(&Effect::WakeAt(crate::in_control::ACTIVE_FOR)), "acting puts it in control, for a while: {out:?}");
        // The window goes: an empty tree.
        let out = s.handle(Event::FromApp(APP, AppMessage::DestroyWindow { window: 1 }));
        assert_eq!(trees(&out), [(1, "test".to_string(), 0)]);
    }

    #[test]
    fn without_the_grant_theres_no_watching_and_revoking_ends_it() {
        let mut s = session(false);
        let out = s.handle(Event::FromApp(READER, AppMessage::A11yWatch { on: true }));
        assert!(matches!(&out[..], [Effect::ToApp(READER, ap::HostMessage::A11yWatchEnded { .. })]), "{out:?}");
        let out = s.handle(Event::FromApp(READER, AppMessage::A11yActOn { window: 1, action: A11yAction::Click { node: 2 } }));
        assert!(!out.iter().any(|e| matches!(e, Effect::ToApp(APP, _))), "acted without watching: {out:?}");
        let mut s = session(true);
        s.handle(Event::FromApp(READER, AppMessage::A11yWatch { on: true }));
        attach(&mut s, VIEWER);
        let revoke = vp::ControlRequest {
            id: 1,
            command: Some(vp::control_request::Command::SetPermission(vp::SetPermission {
                scope: None,
                app_id: "reader".into(),
                capability: Capability::AssistiveTechnology as i32,
                granted: false,
            })),
        };
        let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::Control(revoke)));
        assert!(out.iter().any(|e| matches!(e, Effect::ToApp(READER, ap::HostMessage::A11yWatchEnded { .. }))), "{out:?}");
    }
}

mod notify {
    use super::*;
    use pw_proto::common::Capability;

    const NOTIFIER: AppId = AppId(2);
    const V2: ViewerId = ViewerId(2);

    fn session(granted: bool) -> Session<Uncompressed> {
        let grants = if granted { vec![("notifier".to_string(), Capability::Notify)] } else { Vec::new() };
        let mut s = super::session().with_permissions(Permissions::new(grants));
        app_with_window(&mut s);
        s.handle(Event::AppConnected(NOTIFIER));
        s.handle(Event::FromApp(NOTIFIER, AppMessage::Hello { version: VERSION, app_id: "notifier".into() }));
        s
    }

    fn notify(s: &mut Session<Uncompressed>, id: u32, summary: &str) -> Vec<Effect> {
        s.handle(Event::FromApp(NOTIFIER, AppMessage::Notify { id, summary: summary.into(), body: "body".into(), urgency: 1 }))
    }

    /// (viewer, host id, summary) shown; (viewer, host id) withdrawn.
    fn shown(out: &[Effect]) -> Vec<(ViewerId, u64, String)> {
        out.iter()
            .filter_map(|e| match e {
                Effect::ToViewer(v, V::Notification { notification, summary, .. }) => Some((*v, *notification, summary.clone())),
                _ => None,
            })
            .collect()
    }

    fn withdrawn(out: &[Effect]) -> Vec<(ViewerId, u64)> {
        out.iter()
            .filter_map(|e| match e {
                Effect::ToViewer(v, V::NotificationWithdrawn { notification }) => Some((*v, *notification)),
                _ => None,
            })
            .collect()
    }

    fn closed(out: &[Effect]) -> Vec<(u32, bool)> {
        out.iter()
            .filter_map(|e| match e {
                Effect::ToApp(NOTIFIER, ap::HostMessage::NotificationClosed { id, activated, .. }) => Some((*id, *activated)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn notifications_show_on_the_driver_follow_it_and_answers_reach_the_app() {
        let mut s = session(true);
        // Kept while no device is attached, shown on the first to drive.
        assert!(shown(&notify(&mut s, 5, "Build done")).is_empty());
        let out = attach(&mut s, VIEWER);
        assert_eq!(shown(&out), [(VIEWER, 1, "Build done".to_string())]);
        // The same number again replaces it, under the same host id.
        assert_eq!(shown(&notify(&mut s, 5, "Build failed")), [(VIEWER, 1, "Build failed".to_string())]);
        // Another device drives: withdrawn from the first, shown on it.
        let out = attach(&mut s, V2);
        assert_eq!(withdrawn(&out), [(VIEWER, 1)]);
        assert_eq!(shown(&out), [(V2, 1, "Build failed".to_string())]);
        // Clicked: the app hears it was activated, and it's taken down.
        let out = s.handle(Event::FromViewer(V2, ViewerMessage::NotificationAnswered { notification: 1, activated: true }));
        assert_eq!(closed(&out), [(5, true)]);
        assert_eq!(withdrawn(&out), [(V2, 1)]);
        // The app closes one itself.
        notify(&mut s, 6, "Downloading");
        let out = s.handle(Event::FromApp(NOTIFIER, AppMessage::CloseNotification { id: 6 }));
        assert_eq!((closed(&out), withdrawn(&out)), (vec![(6, false)], vec![(V2, 2)]));
    }

    #[test]
    fn without_the_grant_none_shows_an_apps_oldest_goes_at_its_limit_and_revoking_takes_them_down() {
        let mut s = session(false);
        attach(&mut s, VIEWER);
        let out = notify(&mut s, 1, "hi");
        assert!(shown(&out).is_empty());
        assert_eq!(closed(&out), [(1, false)]);
        let mut s = session(true);
        attach(&mut s, VIEWER);
        for i in 0..crate::notify::PER_APP as u32 {
            notify(&mut s, i, "n");
        }
        let out = notify(&mut s, 100, "one more");
        assert_eq!(closed(&out), [(0, false)], "the oldest went");
        assert_eq!(withdrawn(&out), [(VIEWER, 1)]);
        let revoke = vp::ControlRequest {
            id: 1,
            command: Some(vp::control_request::Command::SetPermission(vp::SetPermission {
                scope: None,
                app_id: "notifier".into(),
                capability: Capability::Notify as i32,
                granted: false,
            })),
        };
        let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::Control(revoke)));
        assert_eq!(withdrawn(&out).len(), crate::notify::PER_APP);
        // The app going takes its notifications down too (none left here).
        assert!(withdrawn(&s.handle(Event::AppGone(NOTIFIER))).is_empty());
    }
}

mod status {
    use super::*;
    use pw_proto::common::{StatusRecord, WorkState};

    fn record(id: &str, state: WorkState, message: &str) -> StatusRecord {
        StatusRecord { id: id.into(), state: state as i32, message: message.into(), ..Default::default() }
    }

    fn set(s: &mut Session<Uncompressed>, window: u32, record: &StatusRecord) -> Vec<Effect> {
        s.handle(Event::FromApp(APP, AppMessage::SetWindowStatus { window, record: record.clone() }))
    }

    fn sent(out: &[Effect]) -> Vec<(ViewerId, u64, StatusRecord)> {
        out.iter()
            .filter_map(|e| match e {
                Effect::ToViewer(v, V::WindowStatus { window, record }) => Some((*v, *window, record.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn records_reach_viewers_once_per_change_and_late_ones_get_those_kept() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, VIEWER);
        let working = record("build", WorkState::Working, "Compiling");
        assert_eq!(sent(&set(&mut s, 1, &working)), [(VIEWER, 1, working.clone())]);
        assert!(sent(&set(&mut s, 1, &working)).is_empty(), "the same again goes nowhere");
        let blocked = record("agent", WorkState::Blocked, "Allow running the tests?");
        assert_eq!(sent(&set(&mut s, 1, &blocked)), [(VIEWER, 1, blocked.clone())]);
        // A viewer attaching later gets each record kept, after the window.
        let out = attach(&mut s, ViewerId(2));
        let added = out.iter().position(|e| matches!(e, Effect::ToViewer(ViewerId(2), V::WindowAdded(_)))).expect("the window");
        let told = out.iter().position(|e| matches!(e, Effect::ToViewer(ViewerId(2), V::WindowStatus { .. }))).expect("its records");
        assert!(added < told);
        assert_eq!(sent(&out), [(ViewerId(2), 1, working), (ViewerId(2), 1, blocked)]);
        // The root's clear takes them all: told so, and later viewers hear nothing.
        assert_eq!(sent(&set(&mut s, 1, &StatusRecord::default())).len(), 2);
        assert!(sent(&attach(&mut s, ViewerId(3))).is_empty());
        assert!(sent(&set(&mut s, 1, &StatusRecord::default())).is_empty(), "a clear of nothing goes nowhere");
    }

    #[test]
    fn past_the_records_limit_viewers_are_told_which_went() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, VIEWER);
        for i in 0..pw_status::MAX_STATUS_RECORDS {
            set(&mut s, 1, &record(&format!("r{i}"), WorkState::Idle, ""));
        }
        let out = sent(&set(&mut s, 1, &record("new", WorkState::Working, "")));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].2, StatusRecord { id: "r0".into(), ..Default::default() }, "the least recently set goes first, as a clear");
        assert_eq!(out[1].2.id, "new");
    }

    #[test]
    fn past_the_byte_budget_records_are_sent_but_not_kept_and_windows_going_free_theirs() {
        let mut s = super::session().with_limits(Limits { status_bytes: 300, ..Limits::default() });
        app_with_window(&mut s);
        attach(&mut s, VIEWER);
        let big = record("big", WorkState::Working, &"x".repeat(200));
        set(&mut s, 1, &big);
        let bigger = record("bigger", WorkState::Working, &"y".repeat(200));
        assert_eq!(sent(&set(&mut s, 1, &bigger)).len(), 1, "sent on");
        assert_eq!(sent(&attach(&mut s, ViewerId(2))), [(ViewerId(2), 1, big)], "only what fit is kept");
        s.handle(Event::FromApp(APP, AppMessage::DestroyWindow { window: 1 }));
        assert_eq!(s.status_bytes, 0, "a window going frees its records' bytes");
    }

    #[test]
    fn only_the_apps_own_windows_take_records() {
        let mut s = session();
        app_with_window(&mut s);
        attach(&mut s, VIEWER);
        let out = set(&mut s, 9, &record("", WorkState::Done, ""));
        assert!(matches!(&out[..], [Effect::CloseApp(APP, _), ..]), "an unknown window is a protocol error: {out:?}");
    }
}

/// The host's own windows answer only the user: an app granted every
/// capability can't click, type into, act on, close or move the permission
/// prompt, which would let it grant itself anything.
mod system_windows {
    use super::*;
    use pw_proto::common::{A11yAction, Capability, InputEvent};

    const AGENT: AppId = AppId(2);
    const PROMPT: AppId = AppId(9);

    #[test]
    fn apps_cant_control_the_hosts_own_windows() {
        let all = [Capability::InputInjection, Capability::WindowControl, Capability::ScreenCapture, Capability::AssistiveTechnology];
        let mut s = super::session().with_permissions(Permissions::new(all.iter().map(|&c| ("agent".to_string(), c)).collect::<Vec<_>>()));
        attach(&mut s, VIEWER);
        s.handle(Event::SystemAppConnected(PROMPT));
        s.handle(Event::FromApp(PROMPT, AppMessage::Hello { version: VERSION, app_id: "host.permissions".into() }));
        let new = ap::NewWindow { window: 1, title: "Allow?".into(), width: 300, height: 100, ..Default::default() };
        let out = s.handle(Event::FromApp(PROMPT, AppMessage::CreateWindow(new)));
        let prompt = out.iter().find_map(|e| if let Effect::ToViewer(_, V::WindowAdded(a)) = e { Some(a.window) } else { None }).unwrap();
        s.handle(Event::AppConnected(AGENT));
        s.handle(Event::FromApp(AGENT, AppMessage::Hello { version: VERSION, app_id: "agent".into() }));
        use vp::control_request::Command;
        let commands = [
            Command::Input(vp::ScriptedInput {
                window: prompt,
                event: Some(InputEvent::PointerButton { button: 0, pressed: true }.to_wire()),
            }),
            Command::Focus(vp::WindowCommand { window: prompt }),
            Command::Close(vp::WindowCommand { window: prompt }),
            Command::ForceQuit(vp::WindowCommand { window: prompt }),
            Command::Move(vp::MoveWindow { window: prompt, ..Default::default() }),
            Command::Screenshot(vp::WindowCommand { window: prompt }),
        ];
        for (id, command) in commands.into_iter().enumerate() {
            let request = vp::ControlRequest { id: id as u64, command: Some(command.clone()) };
            let out = s.handle(Event::FromApp(AGENT, AppMessage::HostControl(request)));
            assert!(
                out.iter().any(|e| matches!(
                    e,
                    Effect::ToApp(
                        AGENT,
                        ap::HostMessage::HostControlReply(vp::ControlReply { result: Some(vp::control_reply::Result::Error(_)), .. })
                    )
                )),
                "{command:?} refused: {out:?}"
            );
            assert!(
                !out.iter().any(|e| matches!(e, Effect::ToApp(PROMPT, _) | Effect::CloseApp(PROMPT, _))),
                "{command:?} never reached the prompt: {out:?}"
            );
        }
        // Watching may read it, never act on it.
        s.handle(Event::FromApp(AGENT, AppMessage::A11yWatch { on: true }));
        let out = s.handle(Event::FromApp(AGENT, AppMessage::A11yActOn { window: prompt, action: A11yAction::Click { node: 1 } }));
        assert!(!out.iter().any(|e| matches!(e, Effect::ToApp(PROMPT, _))), "the press never reached the prompt: {out:?}");
    }
}

/// Grants with a scope (draft 25): an agent granted input injection for one
/// app can't touch another's windows, sees only its windows listed and its
/// trees, and a grant for a while ends on time, as a revocation does.
mod scoped_grants {
    use super::*;
    use pw_proto::common::{A11yAction, A11yNode, A11yUpdate, Capability, GrantScope, InputEvent};

    const AGENT: AppId = AppId(2);
    const OTHER: AppId = AppId(3);

    fn granted(s: &mut Session<Uncompressed>, capability: Capability, scope: GrantScope) {
        let set = vp::SetPermission { app_id: "agent".into(), capability: capability as i32, granted: true, scope: Some(scope) };
        let out = s.handle(Event::FromViewer(
            VIEWER,
            ViewerMessage::Control(vp::ControlRequest { id: 1, command: Some(vp::control_request::Command::SetPermission(set)) }),
        ));
        assert!(
            out.iter().any(|e| matches!(
                e,
                Effect::ToViewer(VIEWER, V::ControlReply(vp::ControlReply { result: Some(vp::control_reply::Result::Ok(true)), .. }))
            )),
            "{out:?}"
        );
    }

    /// The test app ("test", window 1) and another ("other", window 2); the
    /// agent connected.
    fn session() -> (Session<Uncompressed>, u64, u64) {
        let mut s = super::session();
        app_with_window(&mut s);
        attach(&mut s, VIEWER);
        s.handle(Event::AppConnected(OTHER));
        s.handle(Event::FromApp(OTHER, AppMessage::Hello { version: VERSION, app_id: "other".into() }));
        s.handle(Event::FromApp(
            OTHER,
            AppMessage::CreateWindow(ap::NewWindow { window: 1, title: "O".into(), width: 4, height: 4, ..Default::default() }),
        ));
        s.handle(Event::AppConnected(AGENT));
        s.handle(Event::FromApp(AGENT, AppMessage::Hello { version: VERSION, app_id: "agent".into() }));
        (s, 1, 2)
    }

    fn reply(out: &[Effect]) -> Option<vp::control_reply::Result> {
        out.iter().find_map(|e| match e {
            Effect::ToApp(AGENT, ap::HostMessage::HostControlReply(r)) => r.result.clone(),
            _ => None,
        })
    }

    fn click(s: &mut Session<Uncompressed>, window: u64) -> Option<vp::control_reply::Result> {
        let event = Some(InputEvent::PointerButton { button: 0, pressed: true }.to_wire());
        let command = vp::control_request::Command::Input(vp::ScriptedInput { window, event });
        reply(&s.handle(Event::FromApp(AGENT, AppMessage::HostControl(vp::ControlRequest { id: 7, command: Some(command) }))))
    }

    #[test]
    fn a_grant_for_one_app_reaches_only_its_windows() {
        let (mut s, test_window, other_window) = session();
        let only_test = GrantScope { apps: vec!["test".into()], for_seconds: 0 };
        granted(&mut s, Capability::InputInjection, only_test.clone());
        granted(&mut s, Capability::WindowControl, only_test.clone());
        assert_eq!(click(&mut s, test_window), Some(vp::control_reply::Result::Ok(true)));
        assert!(
            matches!(click(&mut s, other_window), Some(vp::control_reply::Result::Error(e)) if e.contains("other")),
            "another app's window"
        );
        let list = vp::control_request::Command::ListWindows(vp::ListWindows {});
        let Some(vp::control_reply::Result::Windows(list)) =
            reply(&s.handle(Event::FromApp(AGENT, AppMessage::HostControl(vp::ControlRequest { id: 8, command: Some(list) }))))
        else {
            panic!()
        };
        assert_eq!(list.windows.iter().map(|w| w.window).collect::<Vec<_>>(), [test_window], "only its windows are listed");
        // Asking again for what's covered is answered at once; for more, it waits.
        let ask = |scope| AppMessage::RequestCapability { capability: Capability::InputInjection, reason: String::new(), scope };
        let out = s.handle(Event::FromApp(AGENT, ask(only_test)));
        assert!(
            out.contains(&Effect::ToApp(
                AGENT,
                ap::HostMessage::CapabilityResult { capability: Capability::InputInjection, granted: true }
            ))
        );
        let out = s.handle(Event::FromApp(AGENT, ask(GrantScope::default())));
        assert!(
            !out.iter().any(|e| matches!(e, Effect::ToApp(AGENT, ap::HostMessage::CapabilityResult { .. }))),
            "any app needs more: it waits"
        );
    }

    #[test]
    fn a_scoped_watcher_reads_and_acts_on_only_its_apps_trees() {
        let (mut s, _, other_window) = session();
        let tree = |label: &str| {
            let root = A11yNode { id: 1, role: "Window".into(), label: label.into(), ..Default::default() };
            A11yUpdate { nodes: vec![pw_a11y::whole(&root)], root: 1, focus: 1, reset: true, ..Default::default() }
        };
        s.handle(Event::FromApp(APP, AppMessage::A11yUpdate { window: 1, update: tree("T"), input_serial: 0 }));
        s.handle(Event::FromApp(OTHER, AppMessage::A11yUpdate { window: 1, update: tree("O"), input_serial: 0 }));
        granted(&mut s, Capability::AssistiveTechnology, GrantScope { apps: vec!["test".into()], for_seconds: 0 });
        let out = s.handle(Event::FromApp(AGENT, AppMessage::A11yWatch { on: true }));
        let apps: Vec<String> = out
            .iter()
            .filter_map(
                |e| if let Effect::ToApp(AGENT, ap::HostMessage::A11yTreeOf { app_id, .. }) = e { Some(app_id.clone()) } else { None },
            )
            .collect();
        assert_eq!(apps, ["test"], "only the trees it reaches");
        let out = s.handle(Event::FromApp(OTHER, AppMessage::A11yUpdate { window: 1, update: tree("O2"), input_serial: 0 }));
        assert!(!out.iter().any(|e| matches!(e, Effect::ToApp(AGENT, _))), "nor their changes");
        let out = s.handle(Event::FromApp(AGENT, AppMessage::A11yActOn { window: other_window, action: A11yAction::Click { node: 1 } }));
        assert!(!out.iter().any(|e| matches!(e, Effect::ToApp(OTHER, _))), "nor acts on them");
    }

    #[test]
    fn viewers_are_told_which_apps_are_in_control_until_they_stop() {
        let (mut s, test_window, _) = session();
        granted(&mut s, Capability::InputInjection, GrantScope::default());
        let in_control = |out: &[Effect]| {
            out.iter().find_map(|e| if let Effect::ToViewer(VIEWER, V::AppsInControl { apps }) = e { Some(apps.clone()) } else { None })
        };
        let out = s.handle_at(click_message(test_window), 10_000_000);
        assert_eq!(in_control(&out), Some(vec!["agent".to_string()]), "acting puts it in control: {out:?}");
        assert!(out.contains(&Effect::WakeAt(10_000_000 + crate::in_control::ACTIVE_FOR)), "and the session wakes to end it: {out:?}");
        assert_eq!(in_control(&s.handle_at(click_message(test_window), 12_000_000)), None, "still in control: nothing new");
        // A viewer attaching meanwhile is told.
        let late = attach(&mut s, ViewerId(5));
        assert!(
            late.iter().any(|e| matches!(e, Effect::ToViewer(ViewerId(5), V::AppsInControl { apps }) if apps == &["agent".to_string()]))
        );
        // Five seconds after its last action: no longer.
        let out = s.handle_at(Event::Wake, 17_000_000);
        assert_eq!(in_control(&out), Some(vec![]), "{out:?}");
        // Listing windows isn't acting.
        granted(&mut s, Capability::WindowControl, GrantScope::default());
        let list = vp::control_request::Command::ListWindows(vp::ListWindows {});
        let out =
            s.handle_at(Event::FromApp(AGENT, AppMessage::HostControl(vp::ControlRequest { id: 9, command: Some(list) })), 18_000_000);
        assert_eq!(in_control(&out), None);
    }

    fn click_message(window: u64) -> Event {
        let event = Some(InputEvent::PointerButton { button: 0, pressed: true }.to_wire());
        Event::FromApp(
            AGENT,
            AppMessage::HostControl(vp::ControlRequest {
                id: 7,
                command: Some(vp::control_request::Command::Input(vp::ScriptedInput { window, event })),
            }),
        )
    }

    #[test]
    fn a_grant_for_a_while_ends_on_time_and_the_app_hears() {
        let (mut s, test_window, _) = session();
        granted(&mut s, Capability::InputInjection, GrantScope { apps: vec![], for_seconds: 60 });
        assert_eq!(click(&mut s, test_window), Some(vp::control_reply::Result::Ok(true)));
        // A minute on (the session's clock comes in with each event): gone.
        let out = s.handle_at(Event::ViewerGone(ViewerId(77)), 61_000_000);
        assert!(
            out.contains(&Effect::ToApp(
                AGENT,
                ap::HostMessage::CapabilityResult { capability: Capability::InputInjection, granted: false }
            )),
            "{out:?}"
        );
        assert!(matches!(click(&mut s, test_window), Some(vp::control_reply::Result::Error(_))));
    }
}

/// Grants are for the program that asked (draft 26): another program
/// claiming the same app id isn't granted, and asking, the prompt hears
/// who it is and whom the app id was allowed for.
mod programs {
    use super::*;
    use pw_proto::common::Capability;

    const PROMPT: AppId = AppId(9);
    const REAL: AppId = AppId(2);
    const FAKE: AppId = AppId(3);

    fn connect(s: &mut Session<Uncompressed>, app: AppId, program: &str) {
        s.handle(Event::AppConnected(app));
        s.handle(Event::AppProgram(app, program.into()));
        s.handle(Event::FromApp(app, AppMessage::Hello { version: VERSION, app_id: "org.waymore.claude".into() }));
    }

    fn ask(s: &mut Session<Uncompressed>, app: AppId) -> Vec<Effect> {
        s.handle(Event::FromApp(
            app,
            AppMessage::RequestCapability { capability: Capability::Notify, reason: String::new(), scope: Default::default() },
        ))
    }

    fn told(out: &[Effect], app: AppId) -> Option<bool> {
        out.iter().find_map(|e| match e {
            Effect::ToApp(a, ap::HostMessage::CapabilityResult { granted, .. }) if *a == app => Some(*granted),
            _ => None,
        })
    }

    #[test]
    fn a_grant_is_for_the_program_that_asked() {
        let mut s = session();
        s.handle(Event::SystemAppConnected(PROMPT));
        s.handle(Event::FromApp(PROMPT, AppMessage::Hello { version: VERSION, app_id: "host.permissions".into() }));
        connect(&mut s, REAL, "/usr/bin/pw-mcp for claude");
        let out = ask(&mut s, REAL);
        let pending = out.iter().find_map(|e| match e {
            Effect::ToApp(PROMPT, ap::HostMessage::CapabilitiesPending(p)) => p.first().cloned(),
            _ => None,
        });
        assert_eq!(pending.map(|p| p.program), Some("/usr/bin/pw-mcp for claude".to_string()), "the prompt hears who asks");
        let decide = AppMessage::DecideCapability {
            app_id: "org.waymore.claude".into(),
            capability: Capability::Notify,
            granted: true,
            scope: Default::default(),
        };
        // Another program connects claiming the same app id meanwhile: the grant isn't its.
        connect(&mut s, FAKE, "/tmp/not-claude.sh");
        let out = s.handle(Event::FromApp(PROMPT, decide));
        assert_eq!(told(&out, REAL), Some(true));
        assert_eq!(told(&out, FAKE), None, "the grant reaches only the program it's for");
        let out = ask(&mut s, FAKE);
        assert_eq!(told(&out, FAKE), None, "asked again");
        let pending = out.iter().find_map(|e| match e {
            Effect::ToApp(PROMPT, ap::HostMessage::CapabilitiesPending(p)) => p.first().cloned(),
            _ => None,
        });
        let pending = pending.expect("the prompt hears of it");
        assert_eq!((pending.program.as_str(), pending.allowed_for.as_str()), ("/tmp/not-claude.sh", "/usr/bin/pw-mcp for claude"));
        // A program can't be named after Hello.
        s.handle(Event::AppProgram(FAKE, "/usr/bin/pw-mcp for claude".into()));
        assert_eq!(told(&ask(&mut s, FAKE), FAKE), None);
    }
}

mod shared_pictures {
    use super::*;

    fn commit(width: u32, height: u32, y: u32, rows: u32, value: u8) -> AppMessage {
        AppMessage::Commit(Commit {
            whole: None,
            window: 1,
            width,
            height,
            scale: 1.0,
            format: PixelFormat::Bgrx8888,
            regions: vec![Region {
                x: 0,
                y,
                width,
                height: rows,
                source: Source::Inline(Bytes::from(vec![value; (width * rows * 4) as usize])),
            }],
            input_serial: 0,
            pts_us: 0,
        })
    }

    fn attach_local<S: SharedMemory>(s: &mut Session<Uncompressed, S>, shares: bool) {
        s.handle(Event::ViewerConnected(VIEWER));
        if shares {
            s.handle(Event::ViewerShares(VIEWER));
        }
        s.handle(Event::FromViewer(
            VIEWER,
            ViewerMessage::Hello {
                version: VERSION,
                name: "local".into(),
                tiles: None,
                control: false,
                proof: Vec::new(),
                code: String::new(),
                own_seat: false,
                shared_pictures: true,
                passed_buffers: None,
                lossy_frames: false,
                non_visual: false,
            },
        ));
    }

    /// (slot, rows written into it, the frame's rows) of each picture shared.
    fn shared(out: &[Effect]) -> Vec<(u32, Vec<vp::RowRun>, Vec<vp::RowRun>)> {
        let writes =
            out.iter().filter_map(|e| if let Effect::SharePicture { slot, rows, .. } = e { Some((*slot, rows.clone())) } else { None });
        let frames = frames(out).into_iter().map(|f| match &f.update {
            Update::Shared { slot, rows } => (*slot, rows.clone()),
            other => panic!("not shared: {other:?}"),
        });
        writes
            .zip(frames)
            .map(|((ws, w), (fs, r))| {
                assert_eq!(ws, fs, "the frame names the slot written");
                (ws, w, r)
            })
            .collect()
    }

    fn slots_sent(out: &[Effect]) -> Vec<(u32, u64)> {
        out.iter()
            .filter_map(|e| if let Effect::ToViewer(_, V::SharedSlot { slot, size, .. }) = e { Some((*slot, *size)) } else { None })
            .collect()
    }

    const fn run(first: u32, last: u32) -> vp::RowRun {
        vp::RowRun { first, last }
    }

    #[test]
    fn pictures_go_in_slots_reused_only_once_acknowledged_with_the_rows_that_changed() {
        let mut s = session();
        app_with_window(&mut s);
        attach_local(&mut s, true);
        let all = vec![run(0, 39)];
        // Three slots, each given memory with its first picture; then none free.
        let out = s.handle(Event::FromApp(APP, commit(4, 40, 0, 40, 1)));
        assert_eq!(slots_sent(&out), [(0, SLOT_STEP)]);
        assert_eq!(shared(&out), [(0, all.clone(), all.clone())]);
        assert_eq!(frame_dones(&out), 1);
        // Rows 20 and 21 change: band 1 (rows 16 to 31) for the viewer, all of the new slot.
        let out = s.handle(Event::FromApp(APP, commit(4, 40, 20, 2, 2)));
        assert_eq!(shared(&out), [(1, all.clone(), vec![run(16, 31)])]);
        let out = s.handle(Event::FromApp(APP, commit(4, 40, 0, 1, 3)));
        assert_eq!(shared(&out), [(2, all.clone(), vec![run(0, 15)])]);
        assert_eq!(slots_sent(&out), [(2, SLOT_STEP)]);
        let out = s.handle(Event::FromApp(APP, commit(4, 40, 0, 1, 4)));
        assert!(frames(&out).is_empty(), "every slot is the viewer's still");
        assert_eq!(frame_dones(&out), 0, "and the commit isn't taken");
        // Frame 1 acknowledged: slot 0 again, its memory kept; written where it
        // differs from its own picture (bands 0 and 1), the viewer told band 0.
        let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::FrameAck { window: 1, seq: 1 }));
        assert_eq!(slots_sent(&out), []);
        assert_eq!(shared(&out), [(0, vec![run(0, 31)], vec![run(0, 15)])]);
        assert_eq!(frames(&out)[0].seq, 4);
    }

    #[test]
    fn a_slot_too_small_for_a_bigger_picture_gets_new_memory() {
        let mut s = session();
        app_with_window(&mut s);
        attach_local(&mut s, true);
        s.handle(Event::FromApp(APP, commit(4, 40, 0, 40, 1)));
        s.handle(Event::FromViewer(VIEWER, ViewerMessage::FrameAck { window: 1, seq: 1 }));
        let out = s.handle(Event::FromApp(APP, commit(600, 600, 0, 600, 2)));
        assert_eq!(slots_sent(&out), [(0, 2 * SLOT_STEP)], "600 x 600 x 4 bytes, in steps");
        assert_eq!(shared(&out), [(0, vec![run(0, 599)], vec![run(0, 599)])]);
    }

    /// The host's counters (draft 38): frame bytes copied into the window's
    /// picture from commits, and into the viewer's slots.
    #[test]
    fn the_host_counts_the_frame_bytes_it_copies() {
        let mut s = session();
        app_with_window(&mut s);
        attach_local(&mut s, true);
        let stats = |s: &mut Session<Uncompressed>| {
            let ask = vp::ControlRequest { id: 9, command: Some(vp::control_request::Command::GetStats(vp::GetStats {})) };
            let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::Control(ask)));
            out.iter()
                .find_map(|e| match e {
                    Effect::ToViewer(VIEWER, V::ControlReply(r)) if r.id == 9 => match &r.result {
                        Some(vp::control_reply::Result::Stats(stats)) => Some((stats.copied_into_windows, stats.copied_into_slots)),
                        other => panic!("{other:?}"),
                    },
                    _ => None,
                })
                .expect("a reply")
        };
        assert_eq!(stats(&mut s), (0, 0));
        // 4 x 40 at 4 bytes a pixel: all of it into the picture, and the slot.
        s.handle(Event::FromApp(APP, commit(4, 40, 0, 40, 1)));
        assert_eq!(stats(&mut s), (640, 640));
        // Rows 20 and 21: 32 bytes into the picture; a fresh slot gets all 40 rows.
        s.handle(Event::FromApp(APP, commit(4, 40, 20, 2, 2)));
        assert_eq!(stats(&mut s), (672, 1280));
    }

    /// A held picture (draft 38) is taken in for a local viewer only once
    /// one of its slots is free.
    #[test]
    fn a_held_picture_waits_for_a_free_slot() {
        let mut s = Session::with_shared_memory(Uncompressed, Numbered::default());
        app_with_window(&mut s);
        attach_local(&mut s, true);
        for buffer in 1..=vp::SHARED_SLOTS {
            let out = s.handle(Event::FromApp(APP, whole(buffer, vec![])));
            assert_eq!((frames(&out).len(), copied(&out)), (1, 1));
        }
        let out = s.handle(Event::FromApp(APP, whole(9, vec![])));
        assert_eq!((frames(&out).len(), copied(&out)), (0, 0), "every slot in use: held");
        assert_eq!(s.windows().copied_bytes(), u64::from(vp::SHARED_SLOTS) * 64);
        let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::FrameAck { window: 1, seq: 1 }));
        assert_eq!((frames(&out).len(), copied(&out)), (1, 1), "a slot free: taken in");
    }

    #[test]
    fn a_viewer_whose_transport_cant_carry_memory_gets_encoded_frames() {
        let mut s = session();
        app_with_window(&mut s);
        attach_local(&mut s, false);
        let out = s.handle(Event::FromApp(APP, commit(4, 40, 0, 40, 1)));
        assert!(slots_sent(&out).is_empty());
        assert!(!out.iter().any(|e| matches!(e, Effect::SharePicture { .. })));
        assert!(matches!(frames(&out)[0].update, Update::Keyframe { .. }));
    }
}

/// Draft 38: apps' buffers passed through to local viewers.
mod passed_buffers {
    use super::*;

    fn attach_passing(s: &mut Session<Uncompressed, Numbered>, viewer: ViewerId) -> Vec<Effect> {
        attach_importing(s, viewer, vec![])
    }

    /// A local viewer that takes memory buffers, and GPU buffers in these layouts.
    fn attach_importing(s: &mut Session<Uncompressed, Numbered>, viewer: ViewerId, layouts: Vec<u64>) -> Vec<Effect> {
        let gpu = if layouts.is_empty() { vec![] } else { vec![ap::GpuFormat { format: PixelFormat::Bgrx8888, layouts }] };
        s.handle(Event::ViewerConnected(viewer));
        s.handle(Event::ViewerShares(viewer));
        s.handle(Event::FromViewer(
            viewer,
            ViewerMessage::Hello {
                version: VERSION,
                name: "local".into(),
                tiles: None,
                control: false,
                proof: Vec::new(),
                code: String::new(),
                own_seat: false,
                shared_pictures: true,
                passed_buffers: Some(vp::PassedBuffers { memory: true, gpu }),
                lossy_frames: false,
                non_visual: false,
            },
        ))
    }

    fn row(y: u32) -> Region {
        Region { x: 0, y, width: 4, height: 1, source: Source::Inline(Bytes::new()) }
    }

    /// The buffers passed (viewer, slot, buffer), then each frame's (slot, rows) if passed.
    /// Buffers passed (viewer, slot, buffer), and each frame's (slot, rows) if passed.
    type Passed = (Vec<(ViewerId, u32, ap::BufferId)>, Vec<Option<(u32, Vec<(u32, u32)>)>>);

    fn passed(out: &[Effect]) -> Passed {
        let buffers = out
            .iter()
            .filter_map(|e| match e {
                Effect::PassBuffer { viewer, app: APP, buffer, msg: V::PassedBuffer { window: 1, slot, kind: vp::PassedKind::Memory } } => {
                    Some((*viewer, *slot, *buffer))
                }
                Effect::PassBuffer { .. } => panic!("{e:?}"),
                _ => None,
            })
            .collect();
        let frames = frames(out)
            .into_iter()
            .map(|f| match &f.update {
                Update::Passed { slot, at: vp::PassedAt::Memory { offset: 0, stride: 16 }, rows } => {
                    Some((*slot, rows.iter().map(|r| (r.first, r.last)).collect()))
                }
                Update::Passed { .. } => panic!("{f:?}"),
                _ => None,
            })
            .collect();
        (buffers, frames)
    }

    fn ack(s: &mut Session<Uncompressed, Numbered>, seq: u64) -> Vec<Effect> {
        s.handle(Event::FromViewer(VIEWER, ViewerMessage::FrameAck { window: 1, seq }))
    }

    #[test]
    fn buffers_go_to_local_viewers_uncopied_and_are_released_once_they_move_on() {
        let mut s = Session::with_shared_memory(Uncompressed, Numbered::default());
        app_with_window(&mut s);
        attach_passing(&mut s, VIEWER);
        // The first picture: buffer 5, passed as slot 0, every row.
        let out = s.handle(Event::FromApp(APP, whole(5, vec![])));
        assert_eq!(passed(&out), (vec![(VIEWER, 0, 5)], vec![Some((0, vec![(0, 3)]))]));
        assert_eq!((copied(&out), frame_dones(&out)), (0, 1), "held while shown; the app may draw the next");
        // The next, in buffer 6 as slot 1: only its damaged row. 5 is still being read.
        let out = s.handle(Event::FromApp(APP, whole(6, vec![row(1)])));
        assert_eq!(passed(&out), (vec![(VIEWER, 1, 6)], vec![Some((1, vec![(1, 1)]))]));
        assert_eq!(copied(&out), 0);
        assert_eq!(copied(&ack(&mut s, 1)), 1, "frame 1 acknowledged: the viewer has read 5");
        assert_eq!(copied(&ack(&mut s, 2)), 0, "6 is the window's picture still");
        // 5 again: its slot kept, no handle sent; 6 released now, read and replaced.
        let out = s.handle(Event::FromApp(APP, whole(5, vec![row(2)])));
        assert_eq!(passed(&out), (vec![], vec![Some((0, vec![(2, 2)]))]));
        assert_eq!(copied(&out), 1);
        assert_eq!(s.windows().copied_bytes(), 0, "nothing copied into the window");
        // A viewer that doesn't take buffers attaches: the picture is copied in for
        // it, and the local viewer gets the copy too; 5 is released once read.
        let out = attach(&mut s, ViewerId(2));
        assert_eq!((frames(&out).len(), copied(&out)), (1, 0));
        assert_eq!(s.windows().copied_bytes(), 64);
        let out = s.handle(Event::FromApp(APP, whole(7, vec![row(3)])));
        assert!(passed(&out).1.iter().all(Option::is_none), "copied now: {out:?}");
        assert_eq!((copied(&out), s.windows().copied_bytes()), (0, 64 + 16), "7 copied at once, released after 5");
        assert_eq!(copied(&ack(&mut s, 3)), 2, "the local viewer has read 5: 5, then 7");
    }

    #[test]
    fn removed_buffers_are_withdrawn_and_held_buffers_bounded() {
        let mut s = Session::with_shared_memory(Uncompressed, Numbered::default());
        app_with_window(&mut s);
        attach_passing(&mut s, VIEWER);
        // An app that doesn't wait for FrameDone: passed while the viewer has room, then held.
        let in_flight = crate::passed::PASSED_IN_FLIGHT as u32;
        for buffer in 1..=HELD_BUFFERS as u32 {
            let out = s.handle(Event::FromApp(APP, whole(buffer, vec![])));
            assert_eq!((passed(&out).1.len(), copied(&out)), (usize::from(buffer <= in_flight), 0));
        }
        // One more while all are unreleased: copied at once, and released after them.
        let out = s.handle(Event::FromApp(APP, whole(9, vec![])));
        assert_eq!((copied(&out), s.windows().copied_bytes()), (0, 64));
        assert!(passed(&out).1.iter().all(Option::is_none), "the copy, as a shared picture");
        assert_eq!(copied(&ack(&mut s, u64::from(in_flight) + 1)), HELD_BUFFERS + 1, "all of them, in order");
        // A buffer removed while passed: the viewer lets it go.
        s.handle(Event::FromApp(APP, whole(3, vec![])));
        let out = s.handle(Event::FromApp(APP, AppMessage::RemoveBuffer { buffer: 3 }));
        assert!(out.contains(&Effect::ToViewer(VIEWER, V::PassedBufferGone { window: 1, slot: 2 })), "{out:?}");
        assert_eq!(out.last(), Some(&Effect::ForgetBuffer(APP, 3)));
        // The window destroyed: what it owes is released (3's commit, still
        // perhaps shown, then 4 and 5).
        s.handle(Event::FromApp(APP, whole(4, vec![])));
        s.handle(Event::FromApp(APP, whole(5, vec![])));
        let out = s.handle(Event::FromApp(APP, AppMessage::DestroyWindow { window: 1 }));
        assert_eq!(copied(&out), 3);
    }

    #[test]
    fn a_buffer_removed_and_added_again_is_passed_again() {
        let mut s = Session::with_shared_memory(Uncompressed, Numbered::default());
        app_with_window(&mut s);
        attach_passing(&mut s, VIEWER);
        s.handle(Event::FromApp(APP, whole(3, vec![])));
        s.handle(Event::FromApp(APP, whole(4, vec![])));
        ack(&mut s, 2);
        s.handle(Event::FromApp(APP, AppMessage::RemoveBuffer { buffer: 3 }));
        s.handle(Event::FromApp(APP, AppMessage::AddBuffer { buffer: 3, gpu: None }));
        let out = s.handle(Event::FromApp(APP, whole(3, vec![])));
        assert_eq!(passed(&out).0, [(VIEWER, 0, 3)], "its new memory, passed again");
    }

    /// A 4x4 whole-buffer commit to window 1 from GPU buffer `buffer` at (`x`, 0).
    fn whole_gpu(buffer: ap::BufferId, x: u32, damage: Vec<Region>) -> AppMessage {
        let AppMessage::Commit(mut c) = whole(buffer, damage) else { unreachable!() };
        c.whole = Some(Source::Gpu { buffer, x, y: 0 });
        AppMessage::Commit(c)
    }

    /// GPU buffers passed (slot, buffer), and each frame's (slot, x, rows) if passed from one.
    type PassedGpu = (Vec<(u32, ap::BufferId)>, Vec<Option<(u32, u32, Vec<(u32, u32)>)>>);

    fn passed_gpu(out: &[Effect]) -> PassedGpu {
        let buffers = out
            .iter()
            .filter_map(|e| match e {
                Effect::PassBuffer {
                    viewer: VIEWER,
                    app: APP,
                    buffer,
                    msg: V::PassedBuffer { window: 1, slot, kind: vp::PassedKind::Gpu(g) },
                } => {
                    assert_eq!((g.width, g.height, g.layout), (8, 4, 7), "the app's description");
                    Some((*slot, *buffer))
                }
                Effect::PassBuffer { .. } => panic!("{e:?}"),
                _ => None,
            })
            .collect();
        let frames = frames(out)
            .into_iter()
            .map(|f| match &f.update {
                Update::Passed { slot, at: vp::PassedAt::Gpu { x, y: 0 }, rows } => {
                    Some((*slot, *x, rows.iter().map(|r| (r.first, r.last)).collect()))
                }
                Update::Passed { .. } => panic!("{f:?}"),
                _ => None,
            })
            .collect();
        (buffers, frames)
    }

    #[test]
    fn gpu_buffers_are_copied_for_viewers_that_dont_import_them() {
        for layouts in [vec![], vec![9]] {
            let mut s = Session::with_shared_memory(Uncompressed, Numbered::default());
            app_with_window(&mut s);
            attach_importing(&mut s, VIEWER, layouts);
            let out = s.handle(Event::FromApp(APP, whole_gpu(6, 0, vec![])));
            assert_eq!(passed(&out), (vec![], vec![None]), "a shared picture");
            assert_eq!((copied(&out), s.windows().copied_bytes()), (1, 64));
        }
    }

    /// Passed frames are followed by shared pictures, whole; a viewer
    /// taking encoded frames would get deltas over a picture it never had.
    #[test]
    fn buffers_are_passed_only_to_viewers_taking_shared_pictures() {
        let mut s = Session::with_shared_memory(Uncompressed, Numbered::default());
        app_with_window(&mut s);
        s.handle(Event::ViewerConnected(VIEWER));
        s.handle(Event::ViewerShares(VIEWER));
        let passed_buffers =
            Some(vp::PassedBuffers { memory: true, gpu: vec![ap::GpuFormat { format: PixelFormat::Bgrx8888, layouts: vec![7] }] });
        s.handle(Event::FromViewer(
            VIEWER,
            ViewerMessage::Hello {
                version: VERSION,
                name: "local".into(),
                tiles: None,
                control: false,
                proof: Vec::new(),
                code: String::new(),
                own_seat: false,
                shared_pictures: false,
                passed_buffers,
                lossy_frames: false,
                non_visual: false,
            },
        ));
        for commit in [whole(1, vec![]), whole_gpu(2, 0, vec![])] {
            let out = s.handle(Event::FromApp(APP, commit));
            assert_eq!(passed(&out).0, []);
            assert!(frames(&out).iter().all(|f| !matches!(f.update, Update::Passed { .. } | Update::Shared { .. })), "{out:?}");
        }
    }

    /// A viewer shows a GPU buffer as it is, so the app gets it back only
    /// once the viewer has read a later frame: one picture shown, one in flight.
    #[test]
    fn gpu_pictures_are_shown_as_they_are_until_a_later_frame_is_read() {
        let mut s = Session::with_shared_memory(Uncompressed, Numbered::default());
        app_with_window(&mut s);
        attach_importing(&mut s, VIEWER, vec![3, 7]);
        // Buffer 1, passed with the app's description as slot 0: every row.
        let out = s.handle(Event::FromApp(APP, whole_gpu(1, 4, vec![])));
        assert_eq!(passed_gpu(&out), (vec![(0, 1)], vec![Some((0, 4, vec![(0, 3)]))]));
        assert_eq!((copied(&out), frame_dones(&out)), (0, 1));
        assert_eq!(copied(&ack(&mut s, 1)), 0, "shown until a later frame is read");
        // Buffer 2 goes too; 3 waits while 1 is shown and 2 in flight, and its FrameDone with it.
        let out = s.handle(Event::FromApp(APP, whole_gpu(2, 0, vec![row(1)])));
        assert_eq!(passed_gpu(&out), (vec![(1, 2)], vec![Some((1, 0, vec![(1, 1)]))]));
        let out = s.handle(Event::FromApp(APP, whole_gpu(3, 0, vec![row(2)])));
        assert_eq!((frames(&out).len(), frame_dones(&out), copied(&out)), (0, 0, 0), "{out:?}");
        // The viewer shows 2: 1 is the app's again, and 3 goes.
        let out = ack(&mut s, 2);
        assert_eq!(copied(&out), 1);
        assert_eq!(passed_gpu(&out), (vec![(2, 3)], vec![Some((2, 0, vec![(2, 2)]))]));
        assert_eq!(frame_dones(&out), 1);
        assert_eq!(s.windows().copied_bytes(), 0, "nothing copied");
        // More buffers than slots: a slot is taken only from a buffer no longer shown.
        assert_eq!(copied(&ack(&mut s, 3)), 1, "2 is the app's again");
        let out = s.handle(Event::FromApp(APP, whole_gpu(4, 0, vec![])));
        assert_eq!(passed_gpu(&out).0, [(3, 4)]);
        assert_eq!(copied(&ack(&mut s, 4)), 1);
        let out = s.handle(Event::FromApp(APP, whole_gpu(1, 0, vec![])));
        assert_eq!(passed_gpu(&out), (vec![], vec![Some((0, 0, vec![(0, 3)]))]), "1 again, in its slot");
        assert_eq!(copied(&ack(&mut s, 5)), 1, "4");
        let out = s.handle(Event::FromApp(APP, whole_gpu(5, 0, vec![])));
        assert_eq!(passed_gpu(&out).0, [(1, 5)], "not slot 0: 1 is shown");
        // A viewer that doesn't import them attaches: pictures are copied in from
        // then on, and the local viewer's next is whole; 5 is the app's again
        // once it shows that, and 6, copied at once, with it.
        assert_eq!(copied(&attach(&mut s, ViewerId(2))), 0);
        let out = s.handle(Event::FromApp(APP, whole_gpu(6, 0, vec![row(0)])));
        let shared: Vec<_> = out
            .iter()
            .filter_map(|e| match e {
                Effect::ToViewer(VIEWER, V::Frame(vp::Frame { seq, update: Update::Shared { rows, .. }, .. })) => {
                    Some((*seq, rows.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(shared, [(7, vec![vp::RowRun { first: 0, last: 3 }])], "every row");
        assert_eq!(copied(&out), 0);
        assert_eq!(copied(&ack(&mut s, 6)), 1, "1, but 5 is shown until frame 7 is");
        assert_eq!(copied(&ack(&mut s, 7)), 2);
    }

    #[test]
    fn copied_commits_ride_on_the_held_one_before_them() {
        let mut s = Session::with_shared_memory(Uncompressed, Numbered::default());
        app_with_window(&mut s);
        attach_passing(&mut s, VIEWER);
        s.handle(Event::FromApp(APP, whole(1, vec![])));
        // Commits with regions from shared memory while 1 is still shown: copied, owed behind it.
        let part = Region { x: 0, y: 0, width: 4, height: 1, source: Source::Shared { buffer: 8, offset: 0, stride: 16 } };
        for _ in 0..10 {
            let AppMessage::Commit(mut c) = whole(8, vec![part.clone()]) else { unreachable!() };
            c.whole = None;
            assert_eq!(copied(&s.handle(Event::FromApp(APP, AppMessage::Commit(c)))), 0);
        }
        assert_eq!(s.owed[&1].len(), 1, "bounded: counted on the held one");
        let out = s.handle(Event::FromApp(APP, AppMessage::DestroyWindow { window: 1 }));
        assert_eq!(copied(&out), 11, "every one released with the window");
    }

    proptest::proptest! {
        /// Whatever an app commits (whole pictures from ten in five memory
        /// or GPU buffers, each reused only once released, or regions),
        /// whenever a local viewer taking buffers acknowledges and another
        /// viewer comes and goes: every release names a picture the local
        /// viewer no longer uses, in the order committed, a slot changes
        /// buffer only once the viewer is done with the one it held, and the
        /// frames' rows are within the picture.
        #[test]
        fn pictures_are_never_released_while_a_viewer_shows_them(gpu: bool, ops in proptest::collection::vec((0u8..6, 1u32..=10), 1..80)) {
            let mut s = Session::with_shared_memory(Uncompressed, Numbered::default());
            app_with_window(&mut s);
            attach_importing(&mut s, VIEWER, if gpu { vec![7] } else { vec![] });
            // Ten pictures: buffers 1 to 5 (more than a viewer's slots), each a
            // pool of two, at offsets 0 and 64 (or GPU buffers, at x 0 and 4).
            let picture = |p: u32| (p.div_ceil(2), if p.is_multiple_of(2) { 64 } else { 0 });
            // The app's commits naming pictures, oldest first (None: regions).
            let mut in_flight: std::collections::VecDeque<Option<(ap::BufferId, u64)>> = Default::default();
            // The local viewer: its slots' buffers, the last frame naming each picture, frames sent and acknowledged.
            let mut slots = [None; vp::PASSED_SLOTS as usize];
            let mut named: BTreeMap<(ap::BufferId, u64), u64> = BTreeMap::new();
            let (mut sent, mut acked) = (0u64, 0u64);
            let mut other = false;
            for (op, choice) in ops {
                let out = match op {
                    // A whole picture that's free: the one chosen, else one the
                    // viewer hasn't been sent, else any.
                    0 | 1 => {
                        let free = |p: &u32| !in_flight.contains(&Some(picture(*p)));
                        let Some(p) = Some(choice).filter(|p| op == 0 && free(p)).or_else(|| (1..=10).rev().find(|p| free(p) && !named.contains_key(&picture(*p)))).or_else(|| (1..=10).find(free)) else { continue };
                        let (b, offset) = picture(p);
                        in_flight.push_back(Some((b, offset)));
                        let AppMessage::Commit(mut c) = whole(b, vec![row(op as u32)]) else { unreachable!() };
                        c.whole = Some(if gpu { Source::Gpu { buffer: b, x: offset as u32 / 16, y: 0 } } else { Source::Shared { buffer: b, offset, stride: 16 } });
                        s.handle(Event::FromApp(APP, AppMessage::Commit(c)))
                    }
                    // Regions from shared memory.
                    2 => {
                        let part = Region { x: 0, y: 1, width: 4, height: 1, source: Source::Shared { buffer: 8, offset: 0, stride: 16 } };
                        let AppMessage::Commit(mut c) = whole(8, vec![part]) else { unreachable!() };
                        c.whole = None;
                        in_flight.push_back(None);
                        s.handle(Event::FromApp(APP, AppMessage::Commit(c)))
                    }
                    // The local viewer acknowledges up to what's sent.
                    3 | 4 if acked < sent => {
                        acked = if op == 3 { acked + 1 } else { sent };
                        ack(&mut s, acked)
                    }
                    // Another viewer, which doesn't take buffers, comes or goes.
                    5 => {
                        other = !other;
                        if other { attach(&mut s, ViewerId(2)) } else { s.handle(Event::ViewerGone(ViewerId(2))) }
                    }
                    _ => continue,
                };
                // Memory is read with its frame; a GPU buffer is shown until a later frame is read.
                let shown = |named: &BTreeMap<(ap::BufferId, u64), u64>, p| named.get(&p).is_some_and(|&n| n > acked || (gpu && n == acked));
                for e in &out {
                    match e {
                        Effect::PassBuffer { viewer: VIEWER, buffer, msg: V::PassedBuffer { slot, .. }, .. } => {
                            // A slot replaced only once the viewer is done with every picture in its buffer.
                            if let Some(old) = slots[*slot as usize].replace(*buffer) {
                                proptest::prop_assert!(!shown(&named, (old, 0)) && !shown(&named, (old, 64)), "slot {} taken from buffer {} still shown", slot, old);
                            }
                        }
                        Effect::ToViewer(VIEWER, V::Frame(f)) => {
                            sent = f.seq;
                            if let Update::Passed { slot, at, rows } = &f.update {
                                proptest::prop_assert!(rows.iter().all(|r| r.last < f.height));
                                let offset = match *at {
                                    vp::PassedAt::Memory { offset, .. } => { proptest::prop_assert!(!gpu); offset }
                                    vp::PassedAt::Gpu { x, .. } => { proptest::prop_assert!(gpu); u64::from(x) * 16 }
                                };
                                named.insert((slots[*slot as usize].expect("a slot passed before its frame"), offset), f.seq);
                            }
                        }
                        Effect::ToApp(APP, ap::HostMessage::CommitCopied { window: 1 }) => {
                            let released = in_flight.pop_front();
                            proptest::prop_assert!(released.is_some(), "a release for no commit");
                            if let Some(Some(p)) = released {
                                proptest::prop_assert!(!shown(&named, p), "picture {:?} released while frame {:?} showing it is shown (acked {})", p, named.get(&p), acked);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// A viewer behind holds back passed frames, and FrameDone with them:
    /// an app that waits for FrameDone slows to it and is never copied.
    #[test]
    fn a_viewer_behind_paces_the_app_instead_of_copying() {
        let mut s = Session::with_shared_memory(Uncompressed, Numbered::default());
        app_with_window(&mut s);
        attach_passing(&mut s, VIEWER);
        for buffer in 1..=crate::passed::PASSED_IN_FLIGHT as u32 {
            let out = s.handle(Event::FromApp(APP, whole(buffer, vec![])));
            assert_eq!((passed(&out).1.len(), frame_dones(&out)), (1, 1));
        }
        // The viewer hasn't read them: the next waits, held, and so does its FrameDone.
        let out = s.handle(Event::FromApp(APP, whole(5, vec![row(1)])));
        assert_eq!((frames(&out).len(), frame_dones(&out), copied(&out)), (0, 0, 0), "{out:?}");
        // Once it reads the first, it's passed, with its FrameDone; nothing copied.
        let out = ack(&mut s, 1);
        assert_eq!((copied(&out), frame_dones(&out)), (1, 1));
        assert_eq!(passed(&out).1, [Some((2, vec![(1, 1)]))], "the rows changed since the last it was sent");
        assert_eq!((s.windows().copied_bytes(), s.copied_into_slots), (0, 0));
    }

    /// An app's buffer may be a pool: pictures at different offsets in it
    /// are released by commit, each once the viewer has read it.
    #[test]
    fn pictures_in_one_pool_are_released_one_by_one() {
        let mut s = Session::with_shared_memory(Uncompressed, Numbered::default());
        app_with_window(&mut s);
        attach_passing(&mut s, VIEWER);
        let at = |offset| {
            let AppMessage::Commit(mut c) = whole(5, vec![]) else { unreachable!() };
            c.whole = Some(Source::Shared { buffer: 5, offset, stride: 16 });
            AppMessage::Commit(c)
        };
        let out = s.handle(Event::FromApp(APP, at(0)));
        assert_eq!(passed(&out).0, [(VIEWER, 0, 5)]);
        let out = s.handle(Event::FromApp(APP, at(64)));
        assert!(!out.iter().any(|e| matches!(e, Effect::PassBuffer { .. })), "the pool's slot kept");
        assert!(frames(&out).iter().any(|f| matches!(f.update, Update::Passed { at: vp::PassedAt::Memory { offset: 64, .. }, .. })));
        assert_eq!(copied(&ack(&mut s, 1)), 1, "the first picture released, though the pool is still being read");
        s.handle(Event::FromApp(APP, at(0)));
        assert_eq!(copied(&ack(&mut s, 2)), 1, "then the second");
    }

    #[test]
    fn a_viewer_going_releases_what_it_was_passed() {
        let mut s = Session::with_shared_memory(Uncompressed, Numbered::default());
        app_with_window(&mut s);
        attach_passing(&mut s, VIEWER);
        s.handle(Event::FromApp(APP, whole(1, vec![])));
        s.handle(Event::FromApp(APP, whole(2, vec![])));
        assert_eq!(copied(&s.handle(Event::ViewerGone(VIEWER))), 1, "1 released; 2 still held");
    }
}

mod drag {
    use super::*;
    use pw_proto::common::Selection;

    const SOURCE: AppId = AppId(1);
    const TARGET: AppId = AppId(2);

    fn types() -> Vec<String> {
        vec!["text/plain".into()]
    }

    /// Two apps with a window each, and a viewer: the windows' session ids.
    fn two_apps(s: &mut Session<Uncompressed>) -> (WindowId, WindowId) {
        app_with_window(s);
        s.handle(Event::AppConnected(TARGET));
        s.handle(Event::FromApp(TARGET, AppMessage::Hello { version: VERSION, app_id: "target".into() }));
        s.handle(Event::FromApp(
            TARGET,
            AppMessage::CreateWindow(ap::NewWindow { window: 1, title: "T2".into(), width: 4, height: 4, ..Default::default() }),
        ));
        let out = attach(s, VIEWER);
        let ids: Vec<WindowId> =
            out.iter().filter_map(|e| if let Effect::ToViewer(_, V::WindowAdded(a)) = e { Some(a.window) } else { None }).collect();
        (ids[0], ids[1])
    }

    fn press(s: &mut Session<Uncompressed>, window: WindowId, seq: u64, pressed: bool) -> Vec<Effect> {
        let event = InputEvent::PointerButton { button: 0, pressed };
        s.handle(Event::FromViewer(VIEWER, ViewerMessage::Input(vp::Input { seq, window, event })))
    }

    fn start(s: &mut Session<Uncompressed>) -> Vec<Effect> {
        s.handle(Event::FromApp(SOURCE, AppMessage::StartDrag { window: 1, types: types(), actions: 3, icon: None }))
    }

    fn to(out: &[Effect], app: AppId) -> Vec<&ap::HostMessage> {
        out.iter().filter_map(|e| if let Effect::ToApp(a, m) = e { (*a == app).then_some(m) } else { None }).collect()
    }

    fn to_viewer(out: &[Effect]) -> Vec<&V> {
        out.iter().filter_map(|e| if let Effect::ToViewer(_, m) = e { Some(m) } else { None }).collect()
    }

    fn over(s: &mut Session<Uncompressed>, window: WindowId, types: Vec<String>) -> Vec<Effect> {
        s.handle(Event::FromViewer(VIEWER, ViewerMessage::DragOver { window, x: 1.0, y: 2.0, types, actions: 1 }))
    }

    #[test]
    fn an_apps_drag_from_a_held_button_is_dropped_on_another_app_and_read_from_the_source() {
        let mut s = session();
        let (w1, w2) = two_apps(&mut s);
        // Not pressed: ended at once, and the device isn't asked.
        let out = start(&mut s);
        assert_eq!(to(&out, SOURCE), [&ap::HostMessage::DragEnded { action: 0 }]);
        assert!(to_viewer(&out).is_empty());
        press(&mut s, w1, 1, true);
        let out = start(&mut s);
        assert_eq!(to_viewer(&out), [&V::DragStarted { window: w1, types: types(), actions: 3, icon: None }]);
        // Over the other app's window: entered once, then motion; its answer reaches the device.
        let out = over(&mut s, w2, vec![]);
        assert_eq!(to(&out, TARGET), [&ap::HostMessage::DragEntered { window: 1, x: 1.0, y: 2.0, types: types(), actions: 3 }]);
        let out = over(&mut s, w2, vec![]);
        assert_eq!(to(&out, TARGET), [&ap::HostMessage::DragMotion { window: 1, x: 1.0, y: 2.0 }]);
        let out = s.handle(Event::FromApp(TARGET, AppMessage::DragFeedback { window: 1, accepted_type: "text/plain".into(), action: 2 }));
        assert_eq!(to_viewer(&out), [&V::DragStatus { window: w2, accepted: true, action: 2, finished: false }]);
        let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::Drop { window: w2, x: 3.0, y: 3.0, action: 2 }));
        assert_eq!(to(&out, TARGET), [&ap::HostMessage::Dropped { window: 1, x: 3.0, y: 3.0, action: 2 }]);
        // The target reads it: fetched from the source.
        let out = s.handle(Event::FromApp(
            TARGET,
            AppMessage::ClipboardRead { request: 4, selection: Selection::Drag, mime: "text/plain".into() },
        ));
        let [ap::HostMessage::ClipboardRequest { request, selection: Selection::Drag, .. }] = to(&out, SOURCE)[..] else {
            panic!("{out:?}")
        };
        let request = *request;
        let out = s.handle(Event::FromApp(SOURCE, AppMessage::ClipboardData { request, data: Some(Bytes::from_static(b"moved")) }));
        assert_eq!(to(&out, TARGET), [&ap::HostMessage::ClipboardContents { request: 4, data: Some(Bytes::from_static(b"moved")) }]);
        // Done: the source hears the move, and the button the device's drag took is let go.
        let out = s.handle(Event::FromApp(TARGET, AppMessage::FinishDrop { window: 1, action: 2 }));
        let to_source = to(&out, SOURCE);
        assert_eq!(to_source[0], &ap::HostMessage::DragEnded { action: 2 });
        assert!(matches!(to_source[1], ap::HostMessage::Input { event: InputEvent::PointerButton { pressed: false, .. }, .. }));
        // Over: the drag's data can't be read any more.
        let out = s.handle(Event::FromApp(
            TARGET,
            AppMessage::ClipboardRead { request: 5, selection: Selection::Drag, mime: "text/plain".into() },
        ));
        assert_eq!(to(&out, TARGET), [&ap::HostMessage::ClipboardContents { request: 5, data: None }]);
    }

    /// Draft 48: an app's dragged files are offered to the device as their
    /// contents too when the session serves files, and the device's read of
    /// the list is the session's: the source asked for its paths.
    #[test]
    fn an_apps_dragged_files_are_offered_to_the_device_as_a_file_list() {
        let list = pw_proto::records::FILE_LIST;
        for serving in [false, true] {
            let mut s = if serving { session().with_file_serving() } else { session() };
            let (w1, _) = two_apps(&mut s);
            press(&mut s, w1, 1, true);
            let uris = vec!["text/uri-list".to_string()];
            let out = s.handle(Event::FromApp(SOURCE, AppMessage::StartDrag { window: 1, types: uris.clone(), actions: 1, icon: None }));
            let offered = if serving { vec![list.to_string(), uris[0].clone()] } else { uris.clone() };
            assert_eq!(to_viewer(&out), [&V::DragStarted { window: w1, types: offered, actions: 1, icon: None }]);
            if serving {
                let read = ViewerMessage::ClipboardRead { request: 9, selection: Selection::Drag, mime: list.into() };
                let out = s.handle(Event::FromViewer(VIEWER, read));
                let asked = to(&out, SOURCE);
                assert!(
                    matches!(asked[..], [ap::HostMessage::ClipboardRequest { selection: Selection::Drag, mime, .. }] if mime == "text/uri-list"),
                    "{out:?}"
                );
            }
        }
    }

    #[test]
    fn a_device_drag_into_the_session_is_read_from_the_device_and_its_outcome_reported() {
        let mut s = session();
        let (_, w2) = two_apps(&mut s);
        assert!(over(&mut s, w2, vec![]).is_empty(), "no drag, no types: nothing");
        let out = over(&mut s, w2, types());
        assert_eq!(to(&out, TARGET), [&ap::HostMessage::DragEntered { window: 1, x: 1.0, y: 2.0, types: types(), actions: 1 }]);
        s.handle(Event::FromViewer(VIEWER, ViewerMessage::Drop { window: w2, x: 1.0, y: 2.0, action: 1 }));
        let out = s.handle(Event::FromApp(
            TARGET,
            AppMessage::ClipboardRead { request: 1, selection: Selection::Drag, mime: "text/plain".into() },
        ));
        let [V::ClipboardRequest { request, selection: Selection::Drag, .. }] = to_viewer(&out)[..] else { panic!("{out:?}") };
        let request = *request;
        let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::ClipboardData { request, data: Some(Bytes::from_static(b"file")) }));
        assert_eq!(to(&out, TARGET), [&ap::HostMessage::ClipboardContents { request: 1, data: Some(Bytes::from_static(b"file")) }]);
        let out = s.handle(Event::FromApp(TARGET, AppMessage::FinishDrop { window: 1, action: 1 }));
        assert_eq!(to_viewer(&out), [&V::DragStatus { window: w2, accepted: true, action: 1, finished: true }]);
    }

    #[test]
    fn a_drag_leaving_the_session_ends_with_what_the_device_did() {
        let mut s = session();
        let (w1, w2) = two_apps(&mut s);
        press(&mut s, w1, 1, true);
        start(&mut s);
        over(&mut s, w2, vec![]);
        let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::DragLeave { window: w2 }));
        assert_eq!(to(&out, TARGET), [&ap::HostMessage::DragLeft { window: 1 }]);
        let out = s.handle(Event::FromViewer(VIEWER, ViewerMessage::DragDone { action: 1 }));
        assert_eq!(to(&out, SOURCE)[0], &ap::HostMessage::DragEnded { action: 1 });
    }

    #[test]
    fn a_drag_is_cancelled_when_its_source_goes_or_it_idles_and_other_viewers_are_ignored() {
        let mut s = session();
        let (w1, w2) = two_apps(&mut s);
        press(&mut s, w1, 1, true);
        start(&mut s);
        // Another viewer attaching drives now: the drag was the first device's, so it ends.
        let other = ViewerId(2);
        let out = attach(&mut s, other);
        assert!(to(&out, SOURCE).contains(&&ap::HostMessage::DragEnded { action: 0 }), "{out:?}");
        // The first drives again (its input); the other, not driving, can't start or steer one.
        press(&mut s, w1, 2, true);
        let out = s.handle(Event::FromViewer(other, ViewerMessage::DragOver { window: w2, x: 0.0, y: 0.0, types: types(), actions: 1 }));
        assert!(to(&out, TARGET).is_empty(), "{out:?}");

        // The source app going cancels it: the target hears it left.
        let mut s = session();
        let (w1, w2) = two_apps(&mut s);
        press(&mut s, w1, 1, true);
        start(&mut s);
        over(&mut s, w2, vec![]);
        let out = s.handle(Event::AppGone(SOURCE));
        assert_eq!(to(&out, TARGET), [&ap::HostMessage::DragLeft { window: 1 }]);

        // Idle for a minute: cancelled at the next event.
        let mut s = session();
        let (w1, w2) = two_apps(&mut s);
        press(&mut s, w1, 1, true);
        s.handle_at(Event::FromApp(SOURCE, AppMessage::StartDrag { window: 1, types: types(), actions: 1, icon: None }), 1);
        let out = s.handle_at(Event::Wake, 2 + drag_idle());
        assert_eq!(to(&out, SOURCE)[0], &ap::HostMessage::DragEnded { action: 0 });
        assert!(over(&mut s, w2, vec![]).is_empty());
    }

    fn drag_idle() -> u64 {
        crate::drag::IDLE_US
    }
}

/// Connections must say Hello within HELLO_WITHIN_US, or they're closed:
/// a few that never do can't hold every viewer slot (crypto review W7).
/// The session asks to be woken at the deadline; viewers and control
/// clients that said Hello stay.
#[test]
fn connections_that_never_say_hello_are_closed_in_time() {
    let (silent, viewer, control) = (ViewerId(1), ViewerId(2), ViewerId(3));
    let mut s = session();
    app_with_window(&mut s);
    let out = s.handle_at(Event::ViewerConnected(silent), 1_000_000);
    assert!(out.contains(&Effect::WakeAt(1_000_000 + HELLO_WITHIN_US)), "woken at the deadline: {out:?}");
    s.handle_at(Event::ViewerConnected(viewer), 1_000_000);
    attach(&mut s, viewer);
    s.handle_at(Event::ViewerConnected(control), 1_000_000);
    let hello = ViewerMessage::Hello {
        version: VERSION,
        name: "hostctl".into(),
        tiles: None,
        control: true,
        proof: Vec::new(),
        code: String::new(),
        own_seat: false,
        shared_pictures: false,
        passed_buffers: None,
        lossy_frames: false,
        non_visual: false,
    };
    s.handle_at(Event::FromViewer(control, hello), 1_000_000);
    let closed = |out: &[Effect]| -> Vec<ViewerId> {
        out.iter().filter_map(|e| if let Effect::CloseViewer(v, _) = e { Some(*v) } else { None }).collect()
    };
    assert!(closed(&s.handle_at(Event::Wake, 1_000_000 + HELLO_WITHIN_US - 1)).is_empty(), "not yet");
    assert_eq!(closed(&s.handle_at(Event::Wake, 1_000_000 + HELLO_WITHIN_US)), [silent]);
    assert!(closed(&s.handle_at(Event::Wake, 100_000_000)).is_empty(), "the others stay, and it's closed once");
}

/// Activation tokens are HMAC-SHA256 of a count under the session's secret
/// key (crypto review W1): 128 bits, different under another key, and not
/// repeating.
#[test]
fn activation_tokens_depend_on_the_secret_key() {
    let tokens = |key: [u8; 32]| -> Vec<String> {
        let mut s = session().with_token_key(key);
        app_with_window(&mut s);
        attach(&mut s, VIEWER);
        let input = vp::Input { seq: 1, window: 1, event: InputEvent::PointerMotion { x: 1.0, y: 1.0 } };
        s.handle_at(Event::FromViewer(VIEWER, ViewerMessage::Input(input)), 1_000_000);
        (0..3)
            .map(|request| {
                let out = s.handle_at(Event::FromApp(APP, AppMessage::RequestActivationToken { request, input_serial: 1 }), 1_100_000);
                out.iter()
                    .find_map(|e| match e {
                        Effect::ToApp(APP, ap::HostMessage::ActivationToken { token: Some(t), .. }) => Some(t.clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("no token: {out:?}"))
            })
            .collect()
    };
    let (a, b) = (tokens([1; 32]), tokens([2; 32]));
    assert!(a.iter().all(|t| t.len() == 32 && t.chars().all(|c| c.is_ascii_hexdigit())), "{a:?}");
    assert!(a[0] != a[1] && a[1] != a[2], "{a:?}");
    assert!(a.iter().all(|t| !b.contains(t)), "another key gives other tokens");
    assert_eq!(a, tokens([1; 32]), "the same key and count give the same token");
}

/// The driving viewer's keyboard layout table (decision 23) reaches apps,
/// and an app greeted later gets it too; another viewer's waits until it
/// drives.
#[test]
fn the_driving_viewers_layout_reaches_apps() {
    use pw_proto::common::{KeyLevels, KeyboardLayout};
    let layout = |c: &str| KeyboardLayout { keys: vec![KeyLevels { code: c.into(), levels: vec!["z".into()], dead: vec![] }] };
    let sent = |out: &[Effect]| {
        out.iter()
            .filter_map(|e| match e {
                Effect::ToApp(_, ap::HostMessage::KeyboardLayout(k)) => Some(k.keys[0].code.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let mut s = session();
    app_with_window(&mut s);
    attach(&mut s, ViewerId(1));
    let out = s.handle(Event::FromViewer(ViewerId(1), ViewerMessage::KeyboardLayout(layout("KeyY"))));
    assert_eq!(sent(&out), ["KeyY"], "{out:?}");
    attach(&mut s, ViewerId(2));
    let out = s.handle(Event::FromViewer(ViewerId(2), ViewerMessage::KeyboardLayout(layout("KeyZ"))));
    assert_eq!(sent(&out), ["KeyZ"], "the newest attached drives: {out:?}");
}

//! Steady-state allocations on the hot paths, counted per operation with a
//! counting allocator (per thread, so parallel tests don't mix). Each path
//! is warmed up first, then measured over many operations, with frames and
//! packets kept in flight as over a real path. A regression gate: the
//! numbers here are the ones reached, not a budget to grow into.
//!
//! What remains is by design: a frame message's lists (zones, rows, and
//! tiles referred to: it owns them, each made once at its size). The rest
//! (pictures, payloads, datagrams, frames rebuilt, tree updates, effect
//! lists) reuses memory: pools, arenas, rings and scratch kept between
//! events.
//!
//!     cargo test --release -p pw-testkit --test allocations -- --nocapture
//!
//! With `PW_ALLOC_TRACE=1`, one more operation per path prints where each
//! of its allocations comes from.

// A counting allocator needs `unsafe impl GlobalAlloc`; it only forwards to the system allocator.
#![allow(unsafe_code)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

struct Counting;

#[derive(Clone, Copy, Debug, Default)]
struct Counts {
    allocs: usize,
    bytes: usize,
    largest: usize,
}

thread_local! {
    static TRACE: Cell<bool> = const { Cell::new(false) };
    static COUNTS: Cell<Counts> = const { Cell::new(Counts { allocs: 0, bytes: 0, largest: 0 }) };
}

fn count(size: usize) {
    let _ = COUNTS.try_with(|c| {
        let mut n = c.get();
        n.allocs += 1;
        n.bytes += size;
        n.largest = n.largest.max(size);
        c.set(n);
        if TRACE.try_with(|t| t.replace(false)).unwrap_or(false) {
            let bt = std::backtrace::Backtrace::force_capture().to_string();
            let frames: Vec<&str> = bt.lines().filter(|l| l.contains("pw_") && !l.contains("allocations::")).take(4).collect();
            eprintln!("ALLOC {size}: {}", frames.join(" | "));
            TRACE.with(|t| t.set(true));
        }
    });
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Runs `f` without counting what it allocates.
fn uncounted<T>(f: impl FnOnce() -> T) -> T {
    let before = COUNTS.with(Cell::get);
    let out = f();
    COUNTS.with(|c| c.set(before));
    out
}

/// Per operation, over `ops` operations of `f` (after `warm` unmeasured ones).
#[derive(Debug)]
struct PerOp {
    allocs: f64,
    bytes: f64,
    largest: usize,
}

fn measure(name: &str, warm: usize, ops: usize, mut f: impl FnMut(usize)) -> PerOp {
    for i in 0..warm {
        f(i);
    }
    COUNTS.with(|c| c.set(Counts::default()));
    if std::env::var_os("PW_ALLOC_TRACE").is_some() {
        eprintln!("--- {name}");
        TRACE.with(|t| t.set(true));
        f(warm + ops);
        TRACE.with(|t| t.set(false));
        COUNTS.with(|c| c.set(Counts::default()));
    }
    for i in warm..warm + ops {
        f(i);
    }
    let n = COUNTS.with(Cell::get);
    let per = PerOp { allocs: n.allocs as f64 / ops as f64, bytes: n.bytes as f64 / ops as f64, largest: n.largest };
    println!("{name:<40} {:>8.1} allocs/op {:>10.0} B/op  largest {:>9} B", per.allocs, per.bytes, per.largest);
    per
}

use bytes::Bytes;
use pw_frame::Pixels;
use pw_proto::{
    Message, VERSION,
    ap::{self, AppMessage, Commit, Region, Source},
    common::{A11yNode, A11yNodeChange, A11yProperty, A11yUpdate, PixelFormat},
    vp::{self, HostMessage, ViewerMessage},
};
use pw_session::{AppId, Effect, Event, Session, ViewerId};

const APP: AppId = AppId(1);
const VIEWER: ViewerId = ViewerId(1);
const KB: usize = 1024;

fn session_with_window<A: pw_audio::AudioCodec>(s: &mut Session<pw_codec_zstd::Zstd, pw_session::NoSharedMemory, A>, w: u32, h: u32) {
    s.handle(Event::AppConnected(APP));
    s.handle(Event::FromApp(APP, AppMessage::Hello { version: VERSION, app_id: "alloc".into() }));
    s.handle(Event::FromApp(
        APP,
        AppMessage::CreateWindow(ap::NewWindow { window: 1, title: "T".into(), width: w, height: h, ..Default::default() }),
    ));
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
            lossy_frames: false,
            non_visual: false,
        },
    ));
}

fn commit(w: u32, h: u32, region: (u32, u32, u32, u32), data: Bytes) -> AppMessage {
    let (x, y, rw, rh) = region;
    AppMessage::Commit(Commit {
        whole: None,
        window: 1,
        width: w,
        height: h,
        scale: 1.0,
        format: PixelFormat::Bgrx8888,
        regions: vec![Region { x, y, width: rw, height: rh, source: Source::Inline(data) }],
        input_serial: 0,
        pts_us: 0,
    })
}

fn sent_frames(out: &[Effect]) -> impl Iterator<Item = u64> + '_ {
    out.iter().filter_map(|e| if let Effect::ToViewer(_, HostMessage::Frame(f)) = e { Some(f.seq) } else { None })
}

/// An app types into a 4K window: each commit is one glyph, encoded and sent
/// to the viewer, which acknowledges it.
#[test]
fn a_keystroke_through_the_session() {
    let (w, h) = (3840, 2160);
    let mut s = Session::new(pw_codec_zstd::Zstd::new(1).expect("zstd"));
    session_with_window(&mut s, w, h);
    let full = Bytes::from(vec![0x20u8; (w * h * 4) as usize]);
    s.handle(Event::FromApp(APP, commit(w, h, (0, 0, w, h), full)));
    // Each glyph's message is made beforehand: what's counted is the host's work.
    let glyphs: Vec<AppMessage> = (0..310u32)
        .map(|i| commit(w, h, (100 + (i % 200) * 12, 500, 12, 24), Bytes::from(vec![(i % 250) as u8 + 1; 12 * 24 * 4])))
        .collect();
    let mut glyphs = glyphs.into_iter();
    // Frames stay in flight: each is acknowledged 8 frames later, as over a real path.
    let (mut out, mut in_flight) = (Vec::new(), std::collections::VecDeque::new());
    let per = measure("session: keystroke, 4K", 100, 200, |i| {
        out.clear();
        s.handle_into(Event::FromApp(APP, glyphs.next().expect("enough glyphs")), i as u64 * 10_000, &mut out);
        in_flight.extend(sent_frames(&out));
        while in_flight.len() > 8 {
            let seq = in_flight.pop_front().expect("in flight");
            out.clear();
            s.handle_into(Event::FromViewer(VIEWER, ViewerMessage::FrameAck { window: 1, seq }), i as u64 * 10_000, &mut out);
        }
    });
    assert!(per.allocs <= 2.0 && per.largest < KB, "the frame's zone and row lists only: {per:?}");
}

/// A terminal scrolls a 1080p window a line at a time.
#[test]
fn a_scroll_through_the_encoder() {
    let (w, h) = (1920u32, 1080u32);
    let text = |top: u32| {
        Pixels::update(
            None,
            w,
            h,
            |_, _| true,
            |y, row| {
                let line = (y as u32 + top) / 20;
                for (i, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let ink = (y as u32 + top) % 20 > 4 && !(line * 31 + i as u32 / 10 * 7).is_multiple_of(5) && i % 10 < 7;
                    px.copy_from_slice(if ink { &[0xe0, 0xe0, 0xe0, 0] } else { &[0x20, 0x1e, 0x1e, 0] });
                }
            },
        )
    };
    let pictures: Vec<Pixels> = (0..40).map(|i| text(i * 20)).collect();
    let mut enc = pw_encode::WindowEncoder::default();
    let mut zstd = pw_codec_zstd::Zstd::new(1).expect("zstd");
    let per = measure("encoder: scroll, 1080p", 10, 29, |i| {
        let update = enc.encode(&pictures[i + 1], &mut zstd);
        drop(update);
    });
    assert!(per.allocs <= 2.0 && per.largest < 4 * KB, "the frame's zone and row lists only: {per:?}");
}

/// A lossy 1080p window, still again, refreshed losslessly in bands: per
/// lossy episode, every band of its refresh. (The lossy frame that starts
/// each episode isn't counted: the stand-in codec's frames are picture-sized,
/// unlike H.264's, so they outgrow the payload arena.)
#[test]
fn a_lossless_refresh_in_bands() {
    use pw_encode::{CodecMode, PathNow, REFRESH_DELAY_US, REFRESH_DRAIN_US};
    let (w, h) = (1920u32, 1080u32);
    // Noise: nothing compresses, so lossless can't cross the path.
    let picture = |seed: u64| {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) + 1;
        Pixels::update(
            None,
            w,
            h,
            |_, _| true,
            |_, row| {
                for b in row.iter_mut() {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    *b = x as u8;
                }
            },
        )
    };
    let pictures: Vec<Pixels> = (0..8).map(picture).collect();
    let mut enc = pw_encode::WindowEncoder::default();
    let mut zstd = pw_codec_zstd::Zstd::new(1).expect("zstd");
    let video = pw_frame::FakeVideo;
    let slow = PathNow { rate: Some(20_000_000), queued: 0, late: true };
    let mut now = 0;
    enc.encode_for(&pictures[0], &mut zstd, &video, CodecMode::Auto, &PathNow::default(), now, None);
    let mut bands = 0;
    let per = measure("encoder: refresh bands, per episode", 3, 10, |i| {
        now += 1_000;
        let update = uncounted(|| enc.encode_for(&pictures[i % 7 + 1], &mut zstd, &video, CodecMode::Auto, &slow, now, None));
        assert!(matches!(update, pw_proto::vp::Update::Lossy { .. }), "{update:?}");
        now += REFRESH_DELAY_US;
        while let Some(band) = enc.refresh(&mut zstd, &slow, now) {
            drop(band);
            // Bands of measured episodes (after 3 warming up).
            bands += usize::from(i >= 3);
            now += REFRESH_DRAIN_US;
        }
    });
    let bands = bands as f64 / 10.0;
    println!("  ({bands:.0} bands per episode)");
    assert!(per.allocs <= 2.0 * bands && per.largest < 4 * KB, "each band's zone and row lists only: {per:?}");
}

/// Two 1080p screens flipping, with the viewer's tile cache.
#[test]
fn flipping_screens_with_the_tile_cache() {
    let (w, h) = (1920u32, 1080u32);
    let text = |top: u32| {
        Pixels::update(
            None,
            w,
            h,
            |_, _| true,
            |y, row| {
                let line = (y as u32 + top) / 20;
                for (i, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let ink = (y as u32 + top) % 20 > 4 && !(line * 31 + i as u32 / 10 * 7).is_multiple_of(5) && i % 10 < 7;
                    px.copy_from_slice(if ink { &[0xe0, 0xe0, 0xe0, 0] } else { &[0x20, 0x1e, 0x1e, 0] });
                }
            },
        )
    };
    let (a, b) = (text(0), text(7));
    let mut enc = pw_encode::WindowEncoder::default();
    let mut zstd = pw_codec_zstd::Zstd::new(1).expect("zstd");
    let mut index = pw_frame::tiles::TileIndex::new(2048);
    let (path, video) = (pw_encode::PathNow::default(), pw_frame::NoVideo);
    let per = measure("encoder: flipping screens, tiles, 1080p", 10, 30, |i| {
        let p = if i % 2 == 0 { &a } else { &b };
        let update = enc.encode_for(p, &mut zstd, &video, pw_encode::CodecMode::Lossless, &path, 0, Some(&mut index));
        drop(update);
    });
    // The message's lists, each made once at its size: zones, rows, and the
    // tiles it refers to (12 bytes a tile, at most the picture's).
    let tiles = (w as usize / 64) * (h as usize / 64);
    assert!(per.allocs <= 4.0 && per.largest <= 12 * tiles, "the frame's lists only: {per:?}");
}

/// Decoding what arrives on the hot paths: a frame symbol datagram and a
/// rebuilt frame (viewer), an input datagram and a frame ack (host).
#[test]
fn decoding_hot_path_messages() {
    use pw_proto::common::InputEvent;
    let symbol = vp::HostDatagram::Symbol(vp::FrameSymbol {
        window: 1,
        seq: 2,
        len: 1000,
        k: 1,
        r: 1,
        index: 0,
        prev_r: None,
        data: Bytes::from(vec![3u8; 1000]),
    });
    let symbol = Bytes::from(symbol.encode());
    let per = measure("decode: frame symbol datagram", 10, 1000, |_| {
        let decoded = vp::HostDatagram::decode(symbol.clone()).expect("valid");
        drop(decoded);
    });
    assert_eq!(per.allocs, 0.0, "{per:?}");

    let delta = vp::Delta {
        zones: vec![vp::Zone { first: 0, last: 1079, shift: 20 }],
        rows: (0..12).map(|i| vp::RowRun { first: i * 90, last: i * 90 + 19 }).collect(),
        compression: vp::Compression::Zstd,
        data: Bytes::from(vec![5u8; 40_000]),
        ..Default::default()
    };
    let frame = HostMessage::Frame(vp::Frame {
        window: 1,
        seq: 9,
        width: 1920,
        height: 1080,
        scale: 1.0,
        format: PixelFormat::Bgrx8888,
        input_seq: 3,
        pts_us: 4,
        update: vp::Update::Delta(delta),
    });
    let frame = Bytes::from(frame.encode());
    let per = measure("decode: scroll frame", 10, 1000, |_| {
        let decoded = HostMessage::decode(frame.clone()).expect("valid");
        drop(decoded);
    });
    // The frame's zone and row lists, which it owns (the conversion from
    // prost's types reuses prost's buffers); prost grows a repeated field by
    // doubling, so 12 row runs take 3 growths. Nothing else.
    assert!(per.allocs <= 4.0 && per.largest <= 16 * 12, "{per:?}");

    let input = vp::ViewerDatagram::Input(vp::Input { window: 1, seq: 7, event: InputEvent::PointerMotion { x: 10.5, y: 20.25 } });
    let input = Bytes::from(input.encode());
    let per = measure("decode: input datagram", 10, 1000, |_| {
        let decoded = vp::ViewerDatagram::decode(input.clone()).expect("valid");
        drop(decoded);
    });
    assert_eq!(per.allocs, 0.0, "{per:?}");

    let ack = Bytes::from(ViewerMessage::FrameAck { window: 1, seq: 9 }.encode());
    let per = measure("decode: frame ack", 10, 1000, |_| {
        let decoded = ViewerMessage::decode(ack.clone()).expect("valid");
        drop(decoded);
    });
    assert_eq!(per.allocs, 0.0, "{per:?}");
}

/// 10 ms of stereo audio to one listening viewer.
#[test]
fn an_audio_packet_through_the_session() {
    let mut s = Session::new(pw_codec_zstd::Zstd::new(1).expect("zstd")).with_audio(pw_codec_opus::Opus);
    session_with_window(&mut s, 64, 64);
    s.handle(Event::FromApp(
        APP,
        AppMessage::AudioOpen(ap::AudioOpen { stream: 1, window: 1, rate: 48_000, channels: 2, name: "a".into() }),
    ));
    let samples: Vec<Bytes> = (0..610)
        .map(|i| Bytes::from((0..480 * 2).flat_map(|j| (((i * 960 + j) as f32 * 0.01).sin() * 0.3).to_le_bytes()).collect::<Vec<u8>>()))
        .collect();
    let mut samples = samples.into_iter();
    // Packets stay alive a while (until the transport sends them).
    let (mut out, mut in_flight) = (Vec::new(), std::collections::VecDeque::new());
    let per = measure("session: 10 ms audio packet", 300, 300, |i| {
        out.clear();
        let data = AppMessage::AudioData { stream: 1, pts_us: i as u64 * 10_000, samples: samples.next().expect("enough") };
        s.handle_into(Event::FromApp(APP, data), i as u64 * 10_000, &mut out);
        in_flight.extend(out.drain(..).filter(|e| matches!(e, Effect::DatagramToViewer(..))));
        while in_flight.len() > 20 {
            in_flight.pop_front();
        }
    });
    assert_eq!(per.allocs, 0.0, "{per:?}");
}

fn path() -> pw_transport::PathStats {
    pw_transport::PathStats { rtt_us: 20_000, cwnd: 1 << 20, sent_packets: 1000, lost_packets: 0, max_datagram: Some(1200) }
}

/// Frames cut into FEC datagrams, sent, rebuilt, acknowledged.
#[test]
fn frames_through_the_transport() {
    let mut tx = pw_transport::FrameSender::new(pw_fec_rs::ReedSolomon::default(), pw_transport::SenderConfig::default());
    let mut rx: pw_transport::FrameReceiver<_, ()> = pw_transport::FrameReceiver::new(pw_fec_rs::ReedSolomon::default());
    let objects: Vec<Bytes> =
        [600usize, 6_000, 60_000].iter().map(|&n| Bytes::from((0..n).map(|i| i as u8).collect::<Vec<u8>>())).collect();
    let (mut feedback, mut ready, mut seq) = (Vec::new(), Vec::new(), 0);
    for object in &objects {
        let name = format!("transport: {} B frame", object.len());
        let per = measure(&name, 100, 200, |_| {
            seq += 1;
            let now = seq * 20_000;
            tx.send_frame(1, seq, false, object.clone(), now, &path()).expect("sent");
            let mut rebuilt = None;
            while let Some(out) = tx.poll(now + 10_000) {
                let pw_transport::Outbound::Datagram(d) = out else { panic!("datagrams") };
                let len = d.len();
                let Ok(vp::HostDatagram::Symbol(symbol)) = vp::HostDatagram::decode(d) else { panic!("a symbol") };
                if let Some(o) = rx.on_symbol(&symbol, len, now, &mut feedback).expect("valid") {
                    rx.on_frame(1, seq, (), &mut ready, &mut feedback);
                    rebuilt = Some(o);
                }
            }
            assert_eq!(rebuilt.as_ref(), Some(object));
            // Acknowledged 8 frames later.
            if seq > 8 {
                tx.on_ack(1, seq - 8, now);
            }
            feedback.clear();
            ready.clear();
        });
        assert_eq!(per.allocs, 0.0, "{per:?}");
    }
}

/// The viewer applies a terminal's scrolling frames.
#[test]
fn frames_through_the_viewer() {
    let (w, h) = (1920u32, 1080u32);
    let text = |top: u32| {
        Pixels::update(
            None,
            w,
            h,
            |_, _| true,
            |y, row| {
                let line = (y as u32 + top) / 20;
                for (i, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let ink = (y as u32 + top) % 20 > 4 && !(line * 31 + i as u32 / 10 * 7).is_multiple_of(5) && i % 10 < 7;
                    px.copy_from_slice(if ink { &[0xe0, 0xe0, 0xe0, 0] } else { &[0x20, 0x1e, 0x1e, 0] });
                }
            },
        )
    };
    let mut enc = pw_encode::WindowEncoder::default();
    let mut zstd = pw_codec_zstd::Zstd::new(1).expect("zstd");
    let frames: Vec<HostMessage> = (0..61u32)
        .map(|i| {
            HostMessage::Frame(vp::Frame {
                window: 1,
                seq: u64::from(i) + 1,
                width: w,
                height: h,
                scale: 1.0,
                format: PixelFormat::Bgrx8888,
                input_seq: 0,
                pts_us: 0,
                update: enc.encode(&text(i * 20), &mut zstd),
            })
        })
        .collect();
    let mut viewer = pw_viewer_sdk::Viewer::new(pw_codec_zstd::Zstd::new(1).expect("zstd"));
    viewer.handle(HostMessage::Welcome { version: VERSION }).expect("welcome");
    viewer.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 1, width: w, height: h, ..Default::default() })).expect("added");
    let (mut frames, mut out) = (frames.into_iter(), Vec::new());
    let per = measure("viewer: scroll frame, 1080p", 20, 39, |_| {
        out.clear();
        viewer.handle_into(frames.next().expect("enough"), &mut out).expect("applies");
    });
    assert_eq!(per.allocs, 0.0, "{per:?}");
}

fn tree(nodes: u64) -> A11yUpdate {
    let mut all = vec![A11yNode { id: 1, role: "Window".into(), children: (2..nodes).collect(), ..Default::default() }];
    all.extend((2..nodes).map(|id| A11yNode {
        id,
        role: "Label".into(),
        label: format!("item {id}"),
        value: "x".repeat(200),
        ..Default::default()
    }));
    A11yUpdate { nodes: all.iter().map(pw_a11y::whole).collect(), root: 1, reset: true, ..Default::default() }
}

fn keystroke(k: usize) -> A11yUpdate {
    let splice = A11yProperty::ValueSplice { start: (k % 200) as u32, delete: 0, insert: "y".into() };
    A11yUpdate { nodes: vec![A11yNodeChange { id: 7, set: vec![splice], cleared: vec![] }], root: 1, ..Default::default() }
}

/// A keystroke's tree change, on the host (to a viewer whose screen reader
/// runs) and in the viewer's mirror.
#[test]
fn an_accessibility_update() {
    let mut s = Session::new(pw_codec_zstd::Zstd::new(1).expect("zstd"));
    session_with_window(&mut s, 64, 64);
    s.handle(Event::FromViewer(VIEWER, ViewerMessage::ScreenReader { active: true }));
    s.handle(Event::FromApp(APP, AppMessage::A11yUpdate { window: 1, update: tree(400), input_serial: 0 }));
    let updates: Vec<AppMessage> = (0..310).map(|k| AppMessage::A11yUpdate { window: 1, update: keystroke(k), input_serial: 0 }).collect();
    let mut updates = updates.into_iter();
    let mut out = Vec::new();
    let host = measure("session: a11y keystroke, 400 nodes", 100, 200, |_| {
        out.clear();
        s.handle_into(Event::FromApp(APP, updates.next().expect("enough")), 0, &mut out);
    });
    // Only the node's text growing (a String doubling now and then).
    assert!(host.allocs <= 0.05 && host.largest < 4 * KB, "{host:?}");

    let mut viewer = pw_viewer_sdk::Viewer::new(pw_codec_zstd::Zstd::new(1).expect("zstd"));
    viewer.handle(HostMessage::Welcome { version: VERSION }).expect("welcome");
    viewer.handle(HostMessage::WindowAdded(vp::AddedWindow { window: 1, width: 64, height: 64, ..Default::default() })).expect("added");
    viewer.screen_reader(true);
    viewer.handle(HostMessage::A11yUpdate { window: 1, seq: 1, update: tree(400), input_seq: 0 }).expect("tree");
    let updates: Vec<HostMessage> =
        (0..310).map(|k| HostMessage::A11yUpdate { window: 1, seq: k as u64 + 2, update: keystroke(k), input_seq: 0 }).collect();
    let (mut updates, mut out) = (updates.into_iter(), Vec::new());
    let mirror = measure("viewer: a11y keystroke, 400 nodes", 100, 200, |_| {
        out.clear();
        viewer.handle_into(updates.next().expect("enough"), &mut out).expect("applies");
    });
    assert!(mirror.allocs <= 0.05 && mirror.largest < 4 * KB, "{mirror:?}");
}

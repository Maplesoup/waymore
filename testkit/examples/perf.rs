//! The perf harness's in-process benchmarks (Stage 1: "Perf CI on dedicated
//! bare-metal runners; any p95 regression over 5% fails the build").
//! Prints one line per metric: `name p50_us p95_us`; `scripts/perf.sh`
//! compares the p95s with a baseline. Numbers only count from a quiet,
//! dedicated machine.
//!
//!     cargo run --release -p pw-testkit --example perf

use std::time::Instant;

use pw_encode::{CodecMode, PathNow, WindowEncoder};
use pw_frame::{Pixels, tiles::TileIndex};
use pw_proto::{
    VERSION,
    common::{A11yNode, A11yProperty, A11yUpdate, PixelFormat},
    vp,
};

fn stats(name: &str, mut us: Vec<f64>) {
    us.sort_by(f64::total_cmp);
    let at = |p: f64| us[((us.len() as f64 * p) as usize).min(us.len() - 1)];
    println!("{name} {:.2} {:.2}", at(0.5), at(0.95));
}

/// Text-like content: rows of glyph-ish blocks, shifted `top` rows.
fn text(width: u32, height: u32, top: u32) -> Pixels {
    Pixels::update(
        None,
        width,
        height,
        |_, _| true,
        |y, row| {
            let line = (y as u32 + top) / 20;
            for (i, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let col = i as u32 / 10;
                let ink = (y as u32 + top) % 20 > 4 && !(line * 31 + col * 7).is_multiple_of(5) && (i as u32 % 10) < 7;
                px.copy_from_slice(if ink { &[0xe0, 0xe0, 0xe0, 0] } else { &[0x20, 0x1e, 0x1e, 0] });
            }
        },
    )
}

fn timed<T>(f: impl FnOnce() -> T) -> (T, f64) {
    let t = Instant::now();
    let out = f();
    (out, t.elapsed().as_secs_f64() * 1e6)
}

fn frame(window: u64, seq: u64, width: u32, height: u32, update: vp::Update) -> vp::HostMessage {
    vp::HostMessage::Frame(vp::Frame {
        window,
        seq,
        width,
        height,
        scale: 1.0,
        format: PixelFormat::Bgrx8888,
        input_seq: 0,
        pts_us: 0,
        update,
    })
}

fn main() {
    let mut zstd = pw_codec_zstd::Zstd::new(1).expect("zstd");
    let path = PathNow::default();
    let video = pw_frame::NoVideo;

    // A 1080p terminal scrolling 20 rows a frame: encode, then apply.
    let (w, h) = (1920, 1080);
    let pictures: Vec<Pixels> = (0..61).map(|i| text(w, h, i * 20)).collect();
    let mut enc = WindowEncoder::default();
    let mut viewer = pw_viewer_sdk::Viewer::new(pw_codec_zstd::Zstd::new(1).expect("zstd"));
    viewer.handle(vp::HostMessage::Welcome { version: VERSION }).expect("welcome");
    viewer.handle(vp::HostMessage::WindowAdded(vp::AddedWindow { window: 1, width: w, height: h, ..Default::default() })).expect("added");
    let (mut encode, mut apply) = (Vec::new(), Vec::new());
    for (i, p) in pictures.iter().enumerate() {
        let (update, us) = timed(|| enc.encode_for(p, &mut zstd, &video, CodecMode::Lossless, &path, 0, None));
        let (_, applied) = timed(|| viewer.handle(frame(1, i as u64 + 1, w, h, update)).expect("applies"));
        if i > 0 {
            encode.push(us);
            apply.push(applied);
        }
    }
    stats("encode_scroll_1080p", encode);
    stats("apply_scroll_1080p", apply);

    // A keystroke in a 4K window: one glyph changes.
    let (w4, h4) = (3840, 2160);
    let base = text(w4, h4, 0);
    let mut enc = WindowEncoder::default();
    enc.encode_for(&base, &mut zstd, &video, CodecMode::Lossless, &path, 0, None);
    let mut typing = Vec::new();
    let mut current = base;
    for k in 0..60u32 {
        let x0 = (k % 100) as usize * 10 * 4;
        // One glyph's rows change: only the band holding them is rewritten.
        let next = Pixels::update(
            Some(&current),
            w4,
            h4,
            |first, last| first <= 520 && last >= 500,
            |y, row| {
                if (500..520).contains(&y) {
                    row[x0..x0 + 28].fill(0xff);
                }
            },
        );
        let (_, us) = timed(|| enc.encode_for(&next, &mut zstd, &video, CodecMode::Lossless, &path, 0, None));
        typing.push(us);
        current = next;
    }
    stats("encode_keystroke_4k", typing);

    // Two screens flipping, with the tile cache.
    let (a, b) = (text(w, h, 0), text(w, h, 7));
    let mut enc = WindowEncoder::default();
    let mut index = TileIndex::new(2048);
    let mut flip = Vec::new();
    for i in 0..40 {
        let p = if i % 2 == 0 { &a } else { &b };
        let (_, us) = timed(|| enc.encode_for(p, &mut zstd, &video, CodecMode::Lossless, &path, 0, Some(&mut index)));
        if i > 2 {
            flip.push(us);
        }
    }
    stats("encode_flip_tiles_1080p", flip);

    // A mirror applying a keystroke's tree change (a 400-node tree, a splice).
    let mut tree = pw_a11y::Tree::default();
    let mut nodes = vec![A11yNode { id: 1, role: "Window".into(), children: (2..400).collect(), ..Default::default() }];
    nodes.extend((2..400).map(|id| A11yNode {
        id,
        role: "Label".into(),
        label: format!("item {id}"),
        value: "x".repeat(200),
        ..Default::default()
    }));
    tree.apply(&A11yUpdate { nodes: nodes.iter().map(pw_a11y::whole).collect(), root: 1, reset: true, ..Default::default() })
        .expect("tree");
    let mut a11y = Vec::new();
    for k in 0..200u32 {
        let splice = A11yProperty::ValueSplice { start: k % 200, delete: 0, insert: "y".into() };
        let change = A11yUpdate {
            nodes: vec![pw_proto::common::A11yNodeChange { id: 7, set: vec![splice], cleared: vec![] }],
            root: 1,
            ..Default::default()
        };
        // A batch of 100 per sample: one takes well under a microsecond.
        let (_, us) = timed(|| (0..100).for_each(|_| tree.apply(&change).expect("applies")));
        a11y.push(us / 100.0);
    }
    stats("a11y_apply_keystroke_400_nodes", a11y);

    // The same on a browser-sized tree (20,000 nodes).
    let mut big = pw_a11y::Tree::default();
    let mut nodes = vec![A11yNode { id: 1, role: "RootWebArea".into(), children: (2..20_000).collect(), ..Default::default() }];
    nodes.extend((2..20_000).map(|id| A11yNode { id, role: "Paragraph".into(), value: "text ".repeat(8), ..Default::default() }));
    big.apply(&A11yUpdate { nodes: nodes.iter().map(pw_a11y::whole).collect(), root: 1, reset: true, ..Default::default() }).expect("tree");
    let mut a11y = Vec::new();
    for k in 0..50u32 {
        let splice = A11yProperty::ValueSplice { start: k % 40, delete: 0, insert: "y".into() };
        let change = A11yUpdate {
            nodes: vec![pw_proto::common::A11yNodeChange { id: 7, set: vec![splice], cleared: vec![] }],
            root: 1,
            ..Default::default()
        };
        let (_, us) = timed(|| (0..100).for_each(|_| big.apply(&change).expect("applies")));
        a11y.push(us / 100.0);
    }
    stats("a11y_apply_keystroke_20k_nodes", a11y);
}

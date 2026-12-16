//! The fuzz targets (`pw_testkit::fuzz`) on stable: seeded random bytes, and
//! valid encodings mutated (bytes flipped, cut, repeated). cargo-fuzz runs
//! them far longer from `fuzz/`; this keeps them exercised in every CI run.

use pw_proto::{Message, VERSION, ap, common, vp};
use pw_testkit::{Rng, fuzz};

/// Valid messages of every kind, as seeds to mutate.
fn seeds() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let new = ap::NewWindow { window: 1, title: "t".into(), width: 4, height: 4, ..Default::default() };
    out.push(ap::AppMessage::CreateWindow(new).encode());
    out.push(ap::AppMessage::Hello { version: VERSION, app_id: "a".into() }.encode());
    let node = common::A11yNode { id: 1, role: "Window".into(), children: vec![2], ..Default::default() };
    let child = common::A11yNode {
        id: 2,
        role: "TextRun".into(),
        value: "ab".into(),
        character_lengths: vec![1, 1],
        character_widths: vec![8, 8],
        ..Default::default()
    };
    let update = common::A11yUpdate {
        nodes: vec![pw_a11y::whole(&node), pw_a11y::whole(&child)],
        root: 1,
        focus: 2,
        reset: true,
        ..Default::default()
    };
    out.push(ap::AppMessage::A11yUpdate { window: 1, update, input_serial: 1 }.encode());
    out.push(
        vp::ViewerMessage::Hello {
            version: VERSION,
            name: "v".into(),
            tiles: Some(vp::TileCacheOffer { slots: 4, held: vec![(1, 9)] }),
            control: false,
            proof: Vec::new(),
            code: String::new(),
            own_seat: false,
            shared_pictures: false,
            passed_buffers: None,
            lossy_frames: false,
            non_visual: false,
        }
        .encode(),
    );
    let delta = vp::Delta {
        zones: vec![vp::Zone { first: 0, last: 63, shift: 3 }],
        rows: vec![vp::RowRun { first: 0, last: 1 }],
        compression: vp::Compression::None,
        data: vec![1u8; 2 * 64 * 4].into(),
        tiles: vec![vp::TileRef { x: 0, y: 0, slot: 1 }],
        store: vec![vp::TileRef { x: 0, y: 0, slot: 2 }],
        blank: false,
    };
    let frame = vp::Frame {
        window: 1,
        seq: 1,
        width: 64,
        height: 64,
        scale: 1.0,
        format: common::PixelFormat::Bgrx8888,
        input_seq: 0,
        pts_us: 0,
        update: vp::Update::Delta(delta),
    };
    out.push(vp::HostMessage::Frame(frame).encode());
    out.push(vp::HostMessage::Layout { record: vp::LayoutRecord::default(), authority: true }.encode());
    // Handshakes: a device key flag and key, then Hellos with credentials.
    for (proof, code) in [(vec![0x42; 32], ""), (vec![], "AAAA-BBBB-CCCC-DDDD"), (vec![1; 31], "")] {
        let hello = vp::ViewerMessage::Hello {
            version: VERSION,
            name: "d".into(),
            tiles: None,
            control: false,
            proof,
            code: code.into(),
            own_seat: false,
            shared_pictures: false,
            passed_buffers: None,
            lossy_frames: false,
            non_visual: false,
        };
        let mut seed = vec![1u8];
        seed.extend([7u8; 32]);
        seed.extend(hello.encode());
        out.push(seed);
    }
    out
}

#[test]
fn no_input_makes_a_parser_panic() {
    let mut rng = Rng::new(0x5eed);
    let seeds = seeds();
    for (name, target) in fuzz::TARGETS {
        for i in 0..25_000 {
            let data: Vec<u8> = if i % 2 == 0 {
                (0..rng.below(300)).map(|_| rng.next_u64() as u8).collect()
            } else {
                let mut d = seeds[rng.below(seeds.len())].clone();
                for _ in 0..1 + rng.below(4) {
                    match rng.below(4) {
                        0 if !d.is_empty() => {
                            let at = rng.below(d.len());
                            d[at] ^= 1 << rng.below(8);
                        }
                        1 if !d.is_empty() => d.truncate(rng.below(d.len())),
                        2 => {
                            let more: Vec<u8> = d.iter().take(rng.below(16)).copied().collect();
                            d.extend(more);
                        }
                        _ => d.push(rng.next_u64() as u8),
                    }
                }
                d
            };
            let result = std::panic::catch_unwind(|| target(&data));
            assert!(result.is_ok(), "{name} panicked on {data:02x?}");
        }
    }
}

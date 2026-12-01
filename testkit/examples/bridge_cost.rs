//! What the bridge's process boundary costs per commit: packing the damaged
//! rectangle, encoding the AP message, crossing a Unix socket, decoding it,
//! and applying it to the host's window model. The spike captured straight
//! into its window model, so this is what the out-of-process bridge adds
//! (the plan allows 1 ms at p99).
//!
//!     cargo run --release -p pw-testkit --example bridge_cost

use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    sync::mpsc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use pw_frame::Pixels;
use pw_proto::{
    Deframer, Message,
    ap::{AppMessage, Commit, Region},
    common::PixelFormat,
};
use pw_windows::{AppId, Windows};

struct Case {
    name: &'static str,
    width: u32,
    height: u32,
    /// The damaged rectangle: x, y, w, h.
    damage: (u32, u32, u32, u32),
    runs: usize,
}

fn main() {
    let cases = [
        Case { name: "keystroke, 1280x800", width: 1280, height: 800, damage: (400, 300, 24, 48), runs: 500 },
        Case { name: "keystroke, 4K", width: 3804, height: 2085, damage: (1200, 900, 36, 72), runs: 500 },
        Case { name: "a quarter of the rows, 4K", width: 3804, height: 2085, damage: (0, 600, 3804, 520), runs: 100 },
        Case { name: "whole window, 1280x800", width: 1280, height: 800, damage: (0, 0, 1280, 800), runs: 100 },
        Case { name: "whole window, 4K", width: 3804, height: 2085, damage: (0, 0, 3804, 2085), runs: 50 },
    ];
    // The host's end: deframes and decodes, and hands each message back.
    let (mut app, host) = UnixStream::pair().expect("a socket pair");
    let (decoded_tx, decoded) = mpsc::channel();
    std::thread::spawn(move || {
        let mut host = host;
        let mut deframer = Deframer::for_message::<AppMessage>();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = host.read(&mut buf).expect("reading");
            if n == 0 {
                return;
            }
            deframer.push(&buf[..n]);
            while let Some(m) = deframer.next_message().expect("well framed") {
                decoded_tx.send((AppMessage::decode(m).expect("valid"), Instant::now())).expect("main thread alive");
            }
        }
    });
    println!(
        "{:<28} {:>10} {:>16} {:>16} {:>16} {:>16} {:>16}",
        "commit", "bytes", "pack", "encode", "socket+decode", "apply", "total (p50/p99)"
    );
    for case in &cases {
        let picture = Pixels::update(
            None,
            case.width,
            case.height,
            |_, _| true,
            |y, row| {
                for (i, b) in row.iter_mut().enumerate() {
                    *b = (i ^ (y * 7)) as u8;
                }
            },
        );
        let mut windows = Windows::default();
        windows.create(AppId(1), 1, String::new(), case.width, case.height).unwrap();
        let AppMessage::Commit(full) = commit(case, &picture, (0, 0, case.width, case.height)) else { unreachable!() };
        windows.commit(AppId(1), &full).unwrap();
        let mut stages: [Vec<Duration>; 5] = Default::default();
        for _ in 0..case.runs {
            let t0 = Instant::now();
            let msg = commit(case, &picture, case.damage);
            let t1 = Instant::now();
            let bytes = msg.encode_delimited();
            let t2 = Instant::now();
            app.write_all(&bytes).expect("writing");
            let (AppMessage::Commit(c), t3) = decoded.recv().expect("decoded") else { panic!("not a commit") };
            windows.commit(AppId(1), &c).unwrap();
            let t4 = Instant::now();
            for (s, d) in stages.iter_mut().zip([t1 - t0, t2 - t1, t3 - t2, t4 - t3, t4 - t0]) {
                s.push(d);
            }
        }
        let (_, _, w, h) = case.damage;
        let cell = |s: &mut Vec<Duration>| {
            s.sort();
            let ms = |d: Duration| d.as_secs_f64() * 1000.0;
            format!("{:.3}/{:.3} ms", ms(s[s.len() / 2]), ms(s[(s.len() * 99 / 100).min(s.len() - 1)]))
        };
        let [a, b, c, d, e] = &mut stages;
        println!("{:<28} {:>10} {:>16} {:>16} {:>16} {:>16} {:>16}", case.name, w * h * 4, cell(a), cell(b), cell(c), cell(d), cell(e));
    }
}

/// A commit of one rectangle of `picture`, packed as the bridge packs it.
fn commit(case: &Case, picture: &Pixels, (x, y, w, h): (u32, u32, u32, u32)) -> AppMessage {
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for row in y..y + h {
        pixels.extend_from_slice(&picture.row(row as usize)[(x * 4) as usize..((x + w) * 4) as usize]);
    }
    AppMessage::Commit(Commit {
        window: 1,
        width: case.width,
        height: case.height,
        scale: 1.0,
        format: PixelFormat::Bgrx8888,
        regions: vec![Region { x, y, width: w, height: h, pixels: Bytes::from(pixels) }],
        input_serial: 0,
    })
}

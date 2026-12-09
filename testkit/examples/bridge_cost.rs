//! What crossing the AP socket costs per commit, inline against shared
//! memory, with the allocations each makes.
//!
//! Inline: the app packs the damaged rectangle into the message, which is
//! encoded, crosses the socket, is decoded, and applied to the host's window
//! model. Shared: the app's pixels already sit in a shared buffer (as a
//! Wayland client's do); the message names the rectangle, and the host copies
//! it straight into its band buffers, with `pread` if the buffer can shrink
//! ("pread") or from a mapping if it's sealed ("mapped"), as the AP socket
//! adapter does. The spike captured into
//! its window model directly, so this is what the out-of-process bridge adds
//! (the plan allows 1 ms at p99).
//!
//!     cargo run --release -p pw-testkit --example bridge_cost

// A counting allocator needs `unsafe impl GlobalAlloc`; it only forwards to the system allocator.
#![allow(unsafe_code)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    fs::File,
    io::{Read, Write},
    os::unix::{fs::FileExt, net::UnixStream},
    sync::{
        atomic::{AtomicUsize, Ordering::Relaxed},
        mpsc,
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use pw_frame::Pixels;
use pw_proto::{
    Deframer, Message,
    ap::{AppMessage, BufferId, Commit, Region, Source},
    common::PixelFormat,
};
use pw_windows::{AppId, SharedMemory, Windows};

struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        ALLOC_BYTES.fetch_add(layout.size(), Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        ALLOC_BYTES.fetch_add(new_size, Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

struct Case {
    name: &'static str,
    width: u32,
    height: u32,
    /// The damaged rectangle: x, y, w, h.
    damage: (u32, u32, u32, u32),
    runs: usize,
}

/// The host's reads of the app's buffer, through the AP socket adapter's reader.
struct Reader(pw_ap_socket::SharedFile);

impl SharedMemory for Reader {
    fn read(&mut self, _: AppId, _: BufferId, offset: u64, dst: &mut [u8]) -> Result<(), String> {
        self.0.read_at(offset, dst).map_err(|e| e.to_string())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Path {
    Inline,
    Pread,
    Mapped,
}

fn main() {
    let cases = [
        Case { name: "keystroke, 1280x800", width: 1280, height: 800, damage: (400, 300, 24, 48), runs: 500 },
        Case { name: "keystroke, 4K", width: 3804, height: 2085, damage: (1200, 900, 36, 72), runs: 500 },
        Case { name: "quarter of the rows, 4K", width: 3804, height: 2085, damage: (0, 600, 3804, 520), runs: 100 },
        Case { name: "whole window, 1280x800", width: 1280, height: 800, damage: (0, 0, 1280, 800), runs: 100 },
        Case { name: "whole window, 4K", width: 3804, height: 2085, damage: (0, 0, 3804, 2085), runs: 50 },
    ];
    // The host's end: deframes and decodes, and hands each message back.
    let (mut app, host) = UnixStream::pair().expect("a socket pair");
    let (decoded_tx, decoded) = mpsc::channel();
    std::thread::spawn(move || {
        let mut host = host;
        let mut deframer = Deframer::for_message::<AppMessage>();
        let mut buf = vec![0u8; 1 << 16];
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
        "{:<26} {:>6} {:>18} {:>18} {:>18} {:>18}  {:>14}",
        "commit", "path", "make message", "socket+decode", "apply", "total p50/p99", "allocs/commit"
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
        let packed = picture.to_packed();
        for path in [Path::Inline, Path::Pread, Path::Mapped] {
            // The app's shared buffer, holding the picture as a client's shm buffer would.
            let flags = rustix::fs::MemfdFlags::CLOEXEC | rustix::fs::MemfdFlags::ALLOW_SEALING;
            let memfd = File::from(rustix::fs::memfd_create("bridge-cost", flags).expect("memfd"));
            memfd.write_all_at(&packed, 0).expect("writing the buffer");
            if path == Path::Mapped {
                rustix::fs::fcntl_add_seals(&memfd, rustix::fs::SealFlags::SHRINK).expect("sealing");
            }
            let mut pread = Reader(pw_ap_socket::SharedFile::new(memfd.into()));
            let shared = path != Path::Inline;
            let mut windows = Windows::default();
            windows
                .create(AppId(1), pw_proto::ap::NewWindow { window: 1, width: case.width, height: case.height, ..Default::default() })
                .unwrap();
            let full = commit(case, &picture, (0, 0, case.width, case.height), shared);
            windows.commit(AppId(1), &mut pread, &full).unwrap();
            let mut out = Vec::new();
            let mut stages: [Vec<Duration>; 4] = Default::default();
            let (mut allocs, mut alloc_bytes) = (0, 0);
            for run in 0..case.runs + 5 {
                let (a0, b0) = (ALLOCS.load(Relaxed), ALLOC_BYTES.load(Relaxed));
                let t0 = Instant::now();
                let msg = AppMessage::Commit(commit(case, &picture, case.damage, shared));
                out.clear();
                msg.encode_delimited_into(&mut out);
                drop(msg);
                let t1 = Instant::now();
                app.write_all(&out).expect("writing");
                let (AppMessage::Commit(c), t2) = decoded.recv().expect("decoded") else { panic!("not a commit") };
                windows.commit(AppId(1), &mut pread, &c).unwrap();
                drop(c);
                let t3 = Instant::now();
                // The first few warm the pools and buffers.
                if run >= 5 {
                    for (s, d) in stages.iter_mut().zip([t1 - t0, t2 - t1, t3 - t2, t3 - t0]) {
                        s.push(d);
                    }
                    allocs += ALLOCS.load(Relaxed) - a0;
                    alloc_bytes += ALLOC_BYTES.load(Relaxed) - b0;
                }
            }
            let cell = |s: &mut Vec<Duration>| {
                s.sort();
                let ms = |d: Duration| d.as_secs_f64() * 1000.0;
                format!("{:.3}/{:.3} ms", ms(s[s.len() / 2]), ms(s[(s.len() * 99 / 100).min(s.len() - 1)]))
            };
            let [a, b, c, d] = &mut stages;
            println!(
                "{:<26} {:>6} {:>18} {:>18} {:>18} {:>18}  {:>5} ({} KB)",
                case.name,
                match path {
                    Path::Inline => "inline",
                    Path::Pread => "pread",
                    Path::Mapped => "mapped",
                },
                cell(a),
                cell(b),
                cell(c),
                cell(d),
                allocs / case.runs,
                alloc_bytes / case.runs / 1024
            );
        }
    }
}

/// A commit of one rectangle of `picture`: packed into the message as a
/// bridge used to, or named in the shared buffer.
fn commit(case: &Case, picture: &Pixels, (x, y, w, h): (u32, u32, u32, u32), shared: bool) -> Commit {
    let source = if shared {
        Source::Shared { buffer: 1, offset: (u64::from(y) * u64::from(case.width) + u64::from(x)) * 4, stride: case.width * 4 }
    } else {
        let mut pixels = Vec::with_capacity((w * h * 4) as usize);
        for row in y..y + h {
            pixels.extend_from_slice(&picture.row(row as usize)[(x * 4) as usize..((x + w) * 4) as usize]);
        }
        Source::Inline(Bytes::from(pixels))
    };
    Commit {
        whole: None,
        window: 1,
        width: case.width,
        height: case.height,
        scale: 1.0,
        format: PixelFormat::Bgrx8888,
        regions: vec![Region { x, y, width: w, height: h, source }],
        input_serial: 0,
        pts_us: 0,
    }
}

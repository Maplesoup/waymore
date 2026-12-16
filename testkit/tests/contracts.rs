//! Contract tests: what every implementation of a session port must do, run
//! against each adapter and against the testkit's fake.
//!
//! AppPort: messages reach the app in the order sent; `close` ends the
//! connection, and the adapter reports the app gone.
//! ViewerPort: control messages reach the viewer in order and frames arrive;
//! datagrams arrive (on a path that loses nothing); `close` ends the
//! connection, and the adapter reports the viewer gone.
//! AudioCodec: 10 ms frames at every allowed rate and channel count encode,
//! decode to 48 kHz stereo carrying the signal, and losses conceal.
//! ErasureCoder: any `recoverable` lost source symbols (r for a real code) are
//! restored exactly from the rest and the repairs; more fail.
//! VideoCodec: pictures of even and odd sizes come back close to the
//! original (PSNR), IDR pictures when asked, predicted pictures after; a real
//! codec makes an unchanged picture tiny and a raised QP smaller.

use std::{
    io::Read,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Duration,
};

use bytes::Bytes;
use pw_audio::{AudioCodec, AudioDecoder, AudioEncoder, FRAME_SAMPLES};
use pw_proto::{
    Deframer, Message, VERSION, ap,
    common::PixelFormat,
    vp::{self, Compression, Update},
};
use pw_session::{
    AppId, Event, ViewerId,
    ports::{AppPort, ViewerPort},
};
use pw_testkit::fakes::{RecordingAppPort, RecordingViewerPort, VecSink};
use pw_transport::ErasureCoder;

const WAIT: Duration = Duration::from_secs(10);

fn server_options() -> pw_quic::server::ServerOptions<pw_fec_rs::ReedSolomon> {
    pw_quic::server::ServerOptions { new_coder: pw_fec_rs::ReedSolomon::default, sender: Default::default() }
}

/// One app connection seen through an AppPort implementation.
trait AppPortHarness {
    fn port(&mut self) -> &mut dyn AppPort;
    fn app(&self) -> AppId;
    /// The next `n` messages the app receives.
    fn received(&mut self, n: usize) -> Vec<ap::HostMessage>;
    /// The connection ended and the adapter said so.
    fn closed(&mut self) -> bool;
}

fn app_port_contract(h: &mut dyn AppPortHarness) {
    let app = h.app();
    let msgs = vec![
        ap::HostMessage::Welcome { version: VERSION, gpu_formats: vec![] },
        ap::HostMessage::Configure { window: 1, width: 640, height: 480, scale: 1.0, states: Default::default() },
        ap::HostMessage::FrameDone { window: 1 },
    ];
    for m in &msgs {
        h.port().send(app, m.clone());
    }
    assert_eq!(h.received(msgs.len()), msgs);
    h.port().close(app, "contract test");
    assert!(h.closed());
}

fn viewer_port_contract(h: &mut dyn ViewerPortHarness) {
    let viewer = h.viewer();
    let control = vec![
        vp::HostMessage::Welcome { version: VERSION },
        vp::HostMessage::WindowAdded(pw_proto::vp::AddedWindow { window: 1, title: "T".into(), width: 2, height: 1, ..Default::default() }),
        vp::HostMessage::WindowTitle { window: 1, title: "U".into() },
    ];
    let frame = vp::HostMessage::Frame(vp::Frame {
        window: 1,
        seq: 1,
        width: 2,
        height: 1,
        scale: 1.0,
        format: PixelFormat::Bgrx8888,
        input_seq: 0,
        pts_us: 0,
        update: Update::Keyframe { compression: Compression::None, pixels: Bytes::from_static(&[1; 8]) },
    });
    for m in control.iter().chain([&frame]) {
        h.port().send(viewer, m.clone());
    }
    let got = h.received(control.len() + 1);
    let (frames, others): (Vec<_>, Vec<_>) = got.into_iter().partition(|m| matches!(m, vp::HostMessage::Frame(_)));
    assert_eq!(others, control, "control messages in order");
    assert_eq!(frames, [frame]);
    let datagrams: Vec<_> = (1..=3)
        .map(|seq| vp::HostDatagram::Audio(vp::AudioPacket { stream: 1, seq, pts_us: seq * 10_000, data: Bytes::from_static(b"opus") }))
        .collect();
    for d in &datagrams {
        h.port().send_datagram(viewer, d.clone());
    }
    let mut got = h.received_datagrams(datagrams.len());
    got.sort_by_key(|d| if let vp::HostDatagram::Audio(p) = d { p.seq } else { 0 });
    assert_eq!(got, datagrams);
    h.port().close(viewer, "contract test");
    assert!(h.closed());
}

trait ViewerPortHarness {
    fn port(&mut self) -> &mut dyn ViewerPort;
    fn viewer(&self) -> ViewerId;
    fn received(&mut self, n: usize) -> Vec<vp::HostMessage>;
    fn received_datagrams(&mut self, n: usize) -> Vec<vp::HostDatagram>;
    fn closed(&mut self) -> bool;
}

/// `max_packet`: the largest packet allowed (a real codec's must fit a datagram).
fn audio_codec_contract<C: AudioCodec>(codec: &C, max_packet: usize) {
    for rate in ap::AUDIO_RATES {
        for channels in [1, 2] {
            let mut encoder = codec.encoder(rate, channels).unwrap();
            let mut decoder = codec.decoder(rate, channels).unwrap();
            let per_channel = rate as usize / 100;
            let (mut packet, mut out) = (Vec::new(), [0.0; FRAME_SAMPLES]);
            let (mut energy_in, mut energy_out) = (0.0, 0.0);
            // 200 ms of a 440 Hz tone at half scale.
            for n in 0..20 {
                let frame: Vec<f32> = (0..per_channel * channels as usize)
                    .map(|i| {
                        let t = (n * per_channel + i / channels as usize) as f32 / rate as f32;
                        0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
                    })
                    .collect();
                encoder.encode(&frame, &mut packet).unwrap();
                assert!(!packet.is_empty() && packet.len() <= max_packet, "a packet of {} bytes", packet.len());
                decoder.decode(Some(&packet), &mut out).unwrap();
                if n >= 5 {
                    energy_in += frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32;
                    energy_out += out.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32;
                }
            }
            let ratio = energy_out / energy_in;
            assert!((0.7..1.4).contains(&ratio), "{rate} Hz x{channels}: the tone's energy came back x{ratio}");
            decoder.decode(None, &mut out).unwrap();
            assert!(out.iter().all(|s| s.is_finite() && s.abs() <= 1.0), "concealment stays in range");
        }
    }
}

// --- The fakes -----------------------------------------------------------

struct FakeApps(RecordingAppPort);

impl AppPortHarness for FakeApps {
    fn port(&mut self) -> &mut dyn AppPort {
        &mut self.0
    }
    fn app(&self) -> AppId {
        AppId(1)
    }
    fn received(&mut self, n: usize) -> Vec<ap::HostMessage> {
        self.0.sent.drain(..n).map(|(_, m)| m).collect()
    }
    fn closed(&mut self) -> bool {
        self.0.closed.iter().any(|(a, _)| *a == AppId(1))
    }
}

struct FakeViewers(RecordingViewerPort);

impl ViewerPortHarness for FakeViewers {
    fn port(&mut self) -> &mut dyn ViewerPort {
        &mut self.0
    }
    fn viewer(&self) -> ViewerId {
        ViewerId(1)
    }
    fn received(&mut self, n: usize) -> Vec<vp::HostMessage> {
        self.0.sent.drain(..n).map(|(_, m)| m).collect()
    }
    fn received_datagrams(&mut self, n: usize) -> Vec<vp::HostDatagram> {
        self.0.datagrams.drain(..n).map(|(_, d)| d).collect()
    }
    fn closed(&mut self) -> bool {
        self.0.closed.iter().any(|(v, _)| *v == ViewerId(1))
    }
}

#[test]
fn the_fake_app_port_meets_the_contract() {
    app_port_contract(&mut FakeApps(RecordingAppPort::default()));
}

#[test]
fn the_fake_viewer_port_meets_the_contract() {
    viewer_port_contract(&mut FakeViewers(RecordingViewerPort::default()));
}

fn erasure_coder_contract<E: ErasureCoder>(coder: &mut E, recoverable: impl Fn(usize) -> usize) {
    for (k, r, size) in [(1, 1, 2), (3, 2, 100), (20, 4, 1144), (60, 6, 1144)] {
        let sources: Vec<u8> = (0..k * size).map(|i| (i * 31 % 251) as u8).collect();
        let mut repairs = vec![0; r * size];
        coder.encode(k, r, size, &sources, &mut repairs).unwrap();
        let lost = recoverable(r).min(k);
        // Lose `lost` sources spread through the frame; keep every repair.
        let mut damaged = sources.clone();
        let mut present = vec![true; k];
        for j in 0..lost {
            let i = j * k / lost.max(1);
            present[i] = false;
            damaged[i * size..(i + 1) * size].fill(0xAA);
        }
        let given: Vec<(usize, &[u8])> = repairs.chunks_exact(size).enumerate().collect();
        coder.decode(k, r, size, &mut damaged, &present, &given).unwrap();
        assert_eq!(damaged, sources, "k={k} r={r}: {lost} lost symbols restored");
        // One more loss than repairs given can't be restored.
        if k > r {
            let mut present = vec![true; k];
            (0..=r).for_each(|i| present[i] = false);
            let mut damaged = sources.clone();
            assert!(coder.decode(k, r, size, &mut damaged, &present, &given[..r]).is_err(), "k={k} r={r}: too many lost");
        }
    }
}

/// PSNR (dB) over B, G and R of two packed BGRX pictures.
fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let (mut sum, mut n) = (0u64, 0u64);
    for (pa, pb) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0) {
        for c in 0..3 {
            let d = i64::from(pa[c]) - i64::from(pb[c]);
            sum += (d * d) as u64;
            n += 1;
        }
    }
    if sum == 0 { f64::INFINITY } else { 10.0 * (255.0f64 * 255.0 / (sum as f64 / n as f64)).log10() }
}

/// Text-like content: dark background, light glyph-ish strokes, a coloured band.
fn text_picture(width: u32, height: u32, shift: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let line = (y + shift) / 16;
            let glyph = !(x / 8 + line * 7).is_multiple_of(5) && (y + shift) % 16 < 12 && (x + y + shift).is_multiple_of(3);
            let v: u8 = if glyph { 220 } else { 24 };
            let band = if line.is_multiple_of(4) { 80 } else { 0 };
            p.extend_from_slice(&[v, v.saturating_add(band), v, 0]);
        }
    }
    p
}

fn video_codec_contract<V: pw_frame::VideoCodec>(codec: &V, real: bool) {
    use pw_frame::{VideoDecoder, VideoEncoder};
    for (w, h) in [(320, 200), (321, 201)] {
        let mut enc = match codec.encoder(w, h) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("skipping {w}x{h}: {e}");
                return;
            }
        };
        let mut dec = codec.decoder(w, h).unwrap();
        let (mut au, mut out) = (Vec::new(), Vec::new());
        let first = text_picture(w, h, 0);
        assert!(enc.encode(&first, true, 0, &mut au).unwrap(), "an IDR picture when asked");
        let key_bytes = au.len();
        dec.decode(&au, &mut out).unwrap();
        assert_eq!(out.len(), first.len());
        let q = psnr(&first, &out);
        assert!(q > 28.0, "{w}x{h}: PSNR {q:.1} dB");
        // A picture predicted from it.
        let second = text_picture(w, h, 3);
        assert!(!enc.encode(&second, false, 0, &mut au).unwrap(), "a predicted picture");
        dec.decode(&au, &mut out).unwrap();
        assert!(psnr(&second, &out) > 28.0);
        if real {
            enc.encode(&second, false, 0, &mut au).unwrap();
            assert!(au.len() < key_bytes / 10, "an unchanged picture is tiny: {} of {key_bytes}", au.len());
            dec.decode(&au, &mut out).unwrap();
            enc.encode(&first, true, 20, &mut au).unwrap();
            assert!(au.len() < key_bytes, "a raised QP makes a smaller IDR picture: {} against {key_bytes}", au.len());
            dec.decode(&au, &mut out).unwrap();
        }
    }
}

#[test]
fn the_fake_video_codec_meets_the_video_codec_contract() {
    video_codec_contract(&pw_frame::FakeVideo, false);
}

/// Needs a VA-API device (skipped, with a note, without one).
#[test]
fn the_ffmpeg_adapter_meets_the_video_codec_contract() {
    video_codec_contract(&pw_codec_ffmpeg::FfmpegH264::default(), true);
}

#[test]
fn the_xor_parity_coder_meets_the_erasure_coder_contract() {
    erasure_coder_contract(&mut pw_transport::XorParity, |_| 1);
}

#[test]
fn the_reed_solomon_adapter_meets_the_erasure_coder_contract() {
    erasure_coder_contract(&mut pw_fec_rs::ReedSolomon::default(), |r| r);
}

#[test]
fn the_raw_codec_meets_the_audio_codec_contract() {
    audio_codec_contract(&pw_audio::Raw, 1920);
}

#[test]
fn the_opus_adapter_meets_the_audio_codec_contract() {
    // Well under a QUIC datagram on any path (1200 bytes).
    audio_codec_contract(&pw_codec_opus::Opus, 1000);
}

// --- The adapters --------------------------------------------------------

/// A test's directory, removed when it's dropped.
struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(name: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!("pw-testkit-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

/// Waits for an event matching `f` from an adapter.
fn wait_for<T>(sink: &VecSink, mut f: impl FnMut(&Event) -> Option<T>) -> T {
    let deadline = std::time::Instant::now() + WAIT;
    let mut seen = Vec::new();
    while std::time::Instant::now() < deadline {
        for e in sink.take() {
            if let Some(t) = f(&e) {
                return t;
            }
            seen.push(e);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("no matching event; saw {seen:?}");
}

struct SocketApps {
    port: pw_ap_socket::ApServer,
    app: AppId,
    client: UnixStream,
    sink: VecSink,
    _runtime: tokio::runtime::Runtime,
}

impl AppPortHarness for SocketApps {
    fn port(&mut self) -> &mut dyn AppPort {
        &mut self.port
    }
    fn app(&self) -> AppId {
        self.app
    }
    fn received(&mut self, n: usize) -> Vec<ap::HostMessage> {
        let mut deframer = Deframer::for_message::<ap::HostMessage>();
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        while out.len() < n {
            if let Some(m) = deframer.next_message().unwrap() {
                out.push(ap::HostMessage::decode(m).unwrap());
                continue;
            }
            let k = self.client.read(&mut buf).unwrap();
            assert!(k > 0, "the connection ended early");
            deframer.push(&buf[..k]);
        }
        out
    }
    fn closed(&mut self) -> bool {
        let mut buf = [0u8; 16];
        let eof = matches!(self.client.read(&mut buf), Ok(0));
        let app = self.app;
        eof && wait_for(&self.sink, |e| matches!(e, Event::AppGone(a) if *a == app).then_some(true))
    }
}

#[test]
fn the_socket_adapter_meets_the_app_port_contract() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _ap_dir = temp_dir("ap");
    let path = _ap_dir.join("host.sock");
    let sink = VecSink::default();
    let (port, accept) = {
        let _guard = runtime.enter();
        pw_ap_socket::bind(&path, sink.clone()).unwrap()
    };
    runtime.spawn(accept);
    let client = UnixStream::connect(&path).unwrap();
    client.set_read_timeout(Some(WAIT)).unwrap();
    let app = wait_for(&sink, |e| if let Event::AppConnected(a) = e { Some(*a) } else { None });
    app_port_contract(&mut SocketApps { port, app, client, sink, _runtime: runtime });
}

struct QuicViewers {
    port: pw_quic::server::VpServer,
    viewer: ViewerId,
    host: pw_quic::client::HostConnection,
    sink: VecSink,
    runtime: tokio::runtime::Runtime,
}

impl ViewerPortHarness for QuicViewers {
    fn port(&mut self) -> &mut dyn ViewerPort {
        &mut self.port
    }
    fn viewer(&self) -> ViewerId {
        self.viewer
    }
    fn received(&mut self, n: usize) -> Vec<vp::HostMessage> {
        let incoming = &mut self.host.incoming;
        self.runtime.block_on(async {
            let mut out = Vec::new();
            while out.len() < n {
                out.push(tokio::time::timeout(WAIT, incoming.recv()).await.unwrap().expect("connection open"));
            }
            out
        })
    }
    fn received_datagrams(&mut self, n: usize) -> Vec<vp::HostDatagram> {
        let datagrams = &mut self.host.datagrams;
        self.runtime.block_on(async {
            let mut out = Vec::new();
            while out.len() < n {
                out.push(tokio::time::timeout(WAIT, datagrams.recv()).await.unwrap().expect("connection open"));
            }
            out
        })
    }
    fn closed(&mut self) -> bool {
        let incoming = &mut self.host.incoming;
        let ended = self.runtime.block_on(async { tokio::time::timeout(WAIT, incoming.recv()).await.unwrap().is_none() });
        let viewer = self.viewer;
        ended && wait_for(&self.sink, |e| matches!(e, Event::ViewerGone(v) if *v == viewer).then_some(true))
    }
}

#[test]
fn the_quic_adapter_meets_the_viewer_port_contract() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _vp_dir = temp_dir("vp");
    let cert = _vp_dir.join("cert.der");
    let sink = VecSink::default();
    let listening = {
        let _guard = runtime.enter();
        pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink.clone(), server_options()).unwrap()
    };
    runtime.spawn(listening.accept);
    let host = runtime
        .block_on(pw_quic::client::connect(listening.local_addr, &std::fs::read(&cert).unwrap(), pw_fec_rs::ReedSolomon::default))
        .unwrap();
    // The host sees a viewer once it speaks.
    host.outgoing
        .send(vp::ViewerMessage::Hello {
            version: VERSION,
            name: "contract".into(),
            tiles: None,
            control: false,
            proof: Vec::new(),
            code: String::new(),
            own_seat: false,
            shared_pictures: false,
            passed_buffers: None,
            lossy_frames: false,
            non_visual: false,
        })
        .unwrap();
    let viewer = wait_for(&sink, |e| if let Event::ViewerConnected(v) = e { Some(*v) } else { None });
    viewer_port_contract(&mut QuicViewers { port: listening.server, viewer, host, sink, runtime });
}

/// 0-RTT early data can be replayed by anyone on the path, so the host acts
/// on nothing after the Hello until the handshake has completed (crypto
/// review W5). A device resumes its TLS session through a proxy that, once
/// the host has answered, holds the device's packets, so the handshake can't
/// complete: the Hello still arrives (it came as early data), but the input
/// sent with it doesn't until the proxy lets the handshake through.
#[test]
fn early_data_beyond_the_hello_waits_for_the_handshake() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = temp_dir("early");
    let cert = dir.join("cert.der");
    let sink = VecSink::default();
    let listening = {
        let _guard = runtime.enter();
        pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink.clone(), server_options()).unwrap()
    };
    runtime.spawn(listening.accept);
    let device = pw_quic::device::DeviceCert::load_or_create(&dir.join("device")).unwrap();
    let client =
        pw_quic::client::Client::with_device(&std::fs::read(&cert).unwrap(), Some(&device), pw_fec_rs::ReedSolomon::default).unwrap();
    let hello = || vp::ViewerMessage::Hello {
        version: VERSION,
        name: "early".into(),
        tiles: None,
        control: false,
        proof: Vec::new(),
        code: String::new(),
        own_seat: false,
        shared_pictures: false,
        passed_buffers: None,
        lossy_frames: false,
        non_visual: false,
    };
    // Events so far, kept (wait_for drops what it passes over).
    let mut events = Vec::new();
    let until = |events: &mut Vec<Event>, what: &str, f: &dyn Fn(&Event) -> bool| {
        let deadline = std::time::Instant::now() + WAIT;
        while !events.iter().any(f) {
            assert!(std::time::Instant::now() < deadline, "{what} never came: {events:?}");
            events.extend(sink.take());
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    // A first connection, for a session ticket to resume with.
    let first = runtime.block_on(client.connect(listening.local_addr)).unwrap();
    first.outgoing.send(hello()).unwrap();
    until(&mut events, "the first Hello", &|e| matches!(e, Event::FromViewer(_, vp::ViewerMessage::Hello { .. })));
    // Session tickets arrive after the handshake, on the host's time: until
    // a direct connection resumes, the client may have none (on a loaded
    // machine 200 ms wasn't always enough), and the proxied one below would
    // be a full handshake, held by the proxy for good.
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let probe = runtime.block_on(client.connect(listening.local_addr)).unwrap();
        let resumed = probe.early;
        if resumed {
            // Its own tickets too, for the connection through the proxy.
            probe.outgoing.send(hello()).unwrap();
            std::thread::sleep(Duration::from_millis(200));
        }
        probe.close();
        if resumed {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "no connection resumed: no session tickets");
    }
    first.close();
    events.clear();

    // The proxy: the device's packets pass until the host's first answer
    // has, then wait until released.
    let release = Arc::new(AtomicBool::new(false));
    let proxy = runtime.block_on(async {
        let device_side = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr = device_side.local_addr().unwrap();
        let (host, release) = (listening.local_addr, release.clone());
        tokio::spawn(async move {
            let host_side = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let (mut from_device, mut from_host) = (vec![0u8; 65536], vec![0u8; 65536]);
            let (mut device, mut answered, mut held) = (None, false, Vec::<Vec<u8>>::new());
            let mut tick = tokio::time::interval(Duration::from_millis(5));
            loop {
                tokio::select! {
                    got = device_side.recv_from(&mut from_device) => {
                        let Ok((n, from)) = got else { return };
                        device = Some(from);
                        if answered && !release.load(Ordering::Relaxed) {
                            held.push(from_device[..n].to_vec());
                        } else {
                            let _ = host_side.send_to(&from_device[..n], host).await;
                        }
                    }
                    got = host_side.recv_from(&mut from_host) => {
                        let Ok((n, _)) = got else { return };
                        if let Some(d) = device {
                            let _ = device_side.send_to(&from_host[..n], d).await;
                            answered = true;
                        }
                    }
                    _ = tick.tick() => {
                        if release.load(Ordering::Relaxed) {
                            for packet in held.drain(..) {
                                let _ = host_side.send_to(&packet, host).await;
                            }
                        }
                    }
                }
            }
        });
        addr
    });
    let second = runtime.block_on(client.connect(proxy)).unwrap();
    assert!(second.early, "the connection through the proxy didn't resume its TLS session");
    second.outgoing.send(hello()).unwrap();
    let input = vp::Input { seq: 1, window: 1, event: pw_proto::common::InputEvent::PointerMotion { x: 1.0, y: 1.0 } };
    second.outgoing.send(vp::ViewerMessage::Input(input)).unwrap();
    until(&mut events, "the resumed Hello, as early data", &|e| matches!(e, Event::FromViewer(_, vp::ViewerMessage::Hello { .. })));
    std::thread::sleep(Duration::from_millis(300));
    events.extend(sink.take());
    let is_input = |e: &Event| matches!(e, Event::FromViewer(_, vp::ViewerMessage::Input(_)));
    assert!(!events.iter().any(is_input), "early input acted on before the handshake completed: {events:?}");
    release.store(true, Ordering::Relaxed);
    until(&mut events, "the input, once the handshake completed", &is_input);
    second.close();
}

struct LocalViewers {
    port: pw_vp_local::LocalServer,
    viewer: ViewerId,
    host: pw_vp_local::LocalConnection,
    sink: VecSink,
    runtime: tokio::runtime::Runtime,
}

impl ViewerPortHarness for LocalViewers {
    fn port(&mut self) -> &mut dyn ViewerPort {
        &mut self.port
    }
    fn viewer(&self) -> ViewerId {
        self.viewer
    }
    fn received(&mut self, n: usize) -> Vec<vp::HostMessage> {
        let incoming = &mut self.host.incoming;
        self.runtime.block_on(async {
            let mut out = Vec::new();
            while out.len() < n {
                out.push(tokio::time::timeout(WAIT, incoming.recv()).await.unwrap().expect("connection open"));
            }
            out
        })
    }
    fn received_datagrams(&mut self, n: usize) -> Vec<vp::HostDatagram> {
        let datagrams = &mut self.host.datagrams;
        self.runtime.block_on(async {
            let mut out = Vec::new();
            while out.len() < n {
                out.push(tokio::time::timeout(WAIT, datagrams.recv()).await.unwrap().expect("connection open"));
            }
            out
        })
    }
    fn closed(&mut self) -> bool {
        let incoming = &mut self.host.incoming;
        let ended = self.runtime.block_on(async { tokio::time::timeout(WAIT, incoming.recv()).await.unwrap().is_none() });
        let viewer = self.viewer;
        ended && wait_for(&self.sink, |e| matches!(e, Event::ViewerGone(v) if *v == viewer).then_some(true))
    }
}

/// The local socket: the same contract, and its connections carry the
/// user's device key and numbers [`pw_vp_local::LOCAL_VIEWERS`] marks.
#[test]
fn the_local_adapter_meets_the_viewer_port_contract() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = temp_dir("vp-local");
    let path = dir.join("viewer.sock");
    let sink = VecSink::default();
    let (port, accept) = {
        let _guard = runtime.enter();
        pw_vp_local::listen(&path, sink.clone()).unwrap()
    };
    runtime.spawn(accept);
    let host = runtime.block_on(pw_vp_local::connect(&path)).unwrap();
    // Reported after ViewerConnected, naming the viewer too.
    let (viewer, key) = wait_for(&sink, |e| if let Event::ViewerDevice { viewer, key } = e { Some((*viewer, *key)) } else { None });
    assert_ne!(viewer.0 & pw_vp_local::LOCAL_VIEWERS, 0);
    assert_eq!(key, Some(pw_vp_local::device_key(rustix::process::getuid().as_raw())));
    viewer_port_contract(&mut LocalViewers { port, viewer, host, sink, runtime });
}

/// The local socket carries memory (VP draft 32): it says so, a
/// `SharedSlot` brings the slot's memory beside it, and the rows the session
/// shares are there for the viewer to read, the rest untouched.
#[test]
fn the_local_adapter_shares_pictures_as_memory() {
    use pw_viewer_sdk::SharedSlots;
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = temp_dir("vp-local-shared");
    let path = dir.join("viewer.sock");
    let sink = VecSink::default();
    let (mut port, accept) = {
        let _guard = runtime.enter();
        pw_vp_local::listen(&path, sink.clone()).unwrap()
    };
    runtime.spawn(accept);
    let mut host = runtime.block_on(pw_vp_local::connect(&path)).unwrap();
    let viewer = wait_for(&sink, |e| if let Event::ViewerShares(v) = e { Some(*v) } else { None });
    // A 2 x 40 picture whose rows hold their number; rows 16 to 31 shared.
    let (width, height, stride) = (2u32, 40u32, 8usize);
    let packed: Vec<u8> = (0..height).flat_map(|y| [y as u8; 8]).collect();
    let pixels = pw_frame::Pixels::from_packed(width, height, &packed);
    port.send(viewer, vp::HostMessage::SharedSlot { window: 5, slot: 1, size: 4096 });
    port.share_picture(viewer, 5, 1, &pixels, &[vp::RowRun { first: 16, last: 31 }]);
    port.send(viewer, vp::HostMessage::WindowTitle { window: 5, title: "after".into() });
    let got = runtime.block_on(async {
        let mut got = Vec::new();
        while got.len() < 2 {
            got.push(tokio::time::timeout(WAIT, host.incoming.recv()).await.unwrap().expect("open"));
        }
        got
    });
    assert_eq!(got[0], vp::HostMessage::SharedSlot { window: 5, slot: 1, size: 4096 });
    let mut rows = vec![0xffu8; 40 * stride];
    assert!(host.shared.read(5, 1, 0, &mut rows), "the slot's memory came with it");
    assert_eq!(rows[16 * stride..32 * stride], packed[16 * stride..32 * stride], "the rows shared");
    assert!(rows[..16 * stride].iter().chain(&rows[32 * stride..]).all(|&b| b == 0), "the rest untouched");
    assert!(!host.shared.read(5, 1, 4090, &mut [0; 8]), "nothing past the slot");
    assert!(!host.shared.read(5, 0, 0, &mut [0; 8]), "nor in a slot never sent");
    host.shared.forget(5);
    assert!(!host.shared.read(5, 1, 0, &mut [0; 8]), "a window forgotten has no slots");
}

/// The local socket passes apps' buffers (VP draft 38): the handle the app
/// adapter gives comes beside the `PassedBuffer` message, the viewer reads
/// the app's memory through it (even after the app's own descriptor is
/// gone), and `PassedBufferGone` lets it go.
#[test]
fn the_local_adapter_passes_apps_buffers() {
    use pw_session::ports::{AppPort, Handle, ViewerPort};
    use pw_viewer_sdk::SharedSlots;
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = temp_dir("vp-local-passed");
    let sink = VecSink::default();
    let (mut port, accept) = {
        let _guard = runtime.enter();
        pw_vp_local::listen(&dir.join("viewer.sock"), sink.clone()).unwrap()
    };
    runtime.spawn(accept);
    let mut host = runtime.block_on(pw_vp_local::connect(&dir.join("viewer.sock"))).unwrap();
    let viewer = wait_for(&sink, |e| if let Event::ViewerShares(v) = e { Some(*v) } else { None });
    // An app shares a buffer with the app adapter, which hands out its handle.
    let app_sink = VecSink::default();
    let (mut apps, accept_apps) = {
        let _guard = runtime.enter();
        pw_ap_socket::bind(&dir.join("host.sock"), app_sink.clone()).unwrap()
    };
    runtime.spawn(accept_apps);
    let client = UnixStream::connect(dir.join("host.sock")).unwrap();
    let app = wait_for(&app_sink, |e| if let Event::AppConnected(a) = e { Some(*a) } else { None });
    let buffer = pw_libap::SharedBuffer::new(32).unwrap();
    buffer.write_at(0, &(0..32).collect::<Vec<u8>>()).unwrap();
    let mut out = Vec::new();
    ap::AppMessage::AddBuffer { buffer: 4, gpu: None }.encode_delimited_into(&mut out);
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = rustix::net::SendAncillaryBuffer::new(&mut space);
    let fds = [buffer.fd()];
    control.push(rustix::net::SendAncillaryMessage::ScmRights(&fds));
    rustix::net::sendmsg(&client, &[std::io::IoSlice::new(&out)], &mut control, rustix::net::SendFlags::empty()).unwrap();
    wait_for(&app_sink, |e| matches!(e, Event::FromApp(a, ap::AppMessage::AddBuffer { buffer: 4, .. }) if *a == app).then_some(()));
    assert!(apps.buffer_handle(app, 9).is_none(), "no such buffer");
    let handle = apps.buffer_handle(app, 4).expect("a memory buffer's handle");
    apps.forget_buffer(app, 4);
    drop(buffer);
    // Passed to the viewer, which reads the app's memory.
    port.pass_buffer(viewer, vp::HostMessage::PassedBuffer { window: 5, slot: 2, kind: vp::PassedKind::Memory }, handle);
    port.send(viewer, vp::HostMessage::WindowTitle { window: 5, title: "after".into() });
    let recv = |host: &mut pw_vp_local::LocalConnection, runtime: &tokio::runtime::Runtime| {
        runtime.block_on(async { tokio::time::timeout(WAIT, host.incoming.recv()).await.unwrap().expect("open") })
    };
    assert_eq!(recv(&mut host, &runtime), vp::HostMessage::PassedBuffer { window: 5, slot: 2, kind: vp::PassedKind::Memory });
    assert!(host.shared.takes_passed());
    let mut got = [0u8; 8];
    assert!(host.shared.read_passed(5, 2, 20, &mut got), "the app's memory, through the handle that came");
    assert_eq!(got, [20, 21, 22, 23, 24, 25, 26, 27]);
    assert!(!host.shared.read_passed(5, 2, 28, &mut got), "nothing past its end");
    assert!(!host.shared.read_passed(5, 1, 0, &mut got), "nor in a slot never passed");
    assert!(matches!(recv(&mut host, &runtime), vp::HostMessage::WindowTitle { .. }));
    port.send(viewer, vp::HostMessage::PassedBufferGone { window: 5, slot: 2 });
    assert_eq!(recv(&mut host, &runtime), vp::HostMessage::PassedBufferGone { window: 5, slot: 2 });
    assert!(!host.shared.read_passed(5, 2, 0, &mut got), "gone");
    // A handle that isn't a descriptor closes the viewer rather than sending a frame it can't read.
    port.pass_buffer(viewer, vp::HostMessage::PassedBuffer { window: 5, slot: 0, kind: vp::PassedKind::Memory }, Handle(Box::new(7u32)));
    wait_for(&sink, |e| matches!(e, Event::ViewerGone(v) if *v == viewer).then_some(()));
}

/// GPU buffers pass the same way (VP draft 38): the app adapter knows the
/// buffer's format, layout and description, and hands out a descriptor per
/// plane; the local socket sends them beside the `PassedBuffer`, in order,
/// and the viewer's presenter takes them in the order buffers came.
#[test]
fn the_local_adapter_passes_apps_gpu_buffers() {
    use pw_session::{
        SharedMemory,
        ports::{AppPort, ViewerPort},
    };
    use pw_viewer_sdk::SharedSlots;
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = temp_dir("vp-local-gpu");
    let sink = VecSink::default();
    let (mut port, accept) = {
        let _guard = runtime.enter();
        pw_vp_local::listen(&dir.join("viewer.sock"), sink.clone()).unwrap()
    };
    runtime.spawn(accept);
    let mut host = runtime.block_on(pw_vp_local::connect(&dir.join("viewer.sock"))).unwrap();
    let formats = vec![ap::GpuFormat { format: pw_proto::common::PixelFormat::Bgrx8888, layouts: vec![7] }];
    host.shared.import_gpu(formats.clone());
    assert_eq!(host.shared.imports_gpu(), formats, "asked for in its Hello");
    let viewer = wait_for(&sink, |e| if let Event::ViewerShares(v) = e { Some(*v) } else { None });
    let app_sink = VecSink::default();
    let (mut apps, accept_apps) = {
        let _guard = runtime.enter();
        pw_ap_socket::bind(&dir.join("host.sock"), app_sink.clone()).unwrap()
    };
    runtime.spawn(accept_apps);
    let client = UnixStream::connect(dir.join("host.sock")).unwrap();
    let app = wait_for(&app_sink, |e| if let Event::AppConnected(a) = e { Some(*a) } else { None });
    // A two-plane GPU buffer, each plane's memory telling which it is (the
    // adapter reads nothing off the GPU until a picture's needed).
    let planes: Vec<pw_libap::SharedBuffer> = (0..2u8)
        .map(|p| {
            let b = pw_libap::SharedBuffer::new(16).unwrap();
            b.write_at(0, &[p + 1; 16]).unwrap();
            b
        })
        .collect();
    let desc = ap::GpuBuffer {
        width: 4,
        height: 4,
        format: pw_proto::common::PixelFormat::Bgrx8888,
        layout: 7,
        planes: vec![ap::GpuPlane { offset: 0, stride: 16 }, ap::GpuPlane { offset: 0, stride: 4 }],
    };
    let mut out = Vec::new();
    ap::AppMessage::AddBuffer { buffer: 4, gpu: Some(desc.clone()) }.encode_delimited_into(&mut out);
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut control = rustix::net::SendAncillaryBuffer::new(&mut space);
    let fds = [planes[0].fd(), planes[1].fd()];
    control.push(rustix::net::SendAncillaryMessage::ScmRights(&fds));
    rustix::net::sendmsg(&client, &[std::io::IoSlice::new(&out)], &mut control, rustix::net::SendFlags::empty()).unwrap();
    wait_for(&app_sink, |e| matches!(e, Event::FromApp(a, ap::AppMessage::AddBuffer { buffer: 4, .. }) if *a == app).then_some(()));
    let memory = apps.shared_memory();
    assert_eq!(memory.gpu_layout(app, 4), Some((pw_proto::common::PixelFormat::Bgrx8888, 7)));
    assert_eq!(memory.gpu_buffer(app, 4), Some(desc.clone()));
    assert_eq!((memory.gpu_layout(app, 9), memory.gpu_buffer(app, 9)), (None, None), "no such buffer");
    // And a memory buffer, first passed as the slot the GPU buffer replaces.
    let memory_buffer = pw_libap::SharedBuffer::new(16).unwrap();
    out.clear();
    ap::AppMessage::AddBuffer { buffer: 6, gpu: None }.encode_delimited_into(&mut out);
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = rustix::net::SendAncillaryBuffer::new(&mut space);
    let fds = [memory_buffer.fd()];
    control.push(rustix::net::SendAncillaryMessage::ScmRights(&fds));
    rustix::net::sendmsg(&client, &[std::io::IoSlice::new(&out)], &mut control, rustix::net::SendFlags::empty()).unwrap();
    wait_for(&app_sink, |e| matches!(e, Event::FromApp(a, ap::AppMessage::AddBuffer { buffer: 6, .. }) if *a == app).then_some(()));
    let in_memory = vp::HostMessage::PassedBuffer { window: 5, slot: 1, kind: vp::PassedKind::Memory };
    port.pass_buffer(viewer, in_memory.clone(), apps.buffer_handle(app, 6).expect("a memory buffer's handle"));
    assert_eq!(runtime.block_on(async { tokio::time::timeout(WAIT, host.incoming.recv()).await.unwrap().expect("open") }), in_memory);
    assert!(host.shared.read_passed(5, 1, 0, &mut [0; 4]));
    let mut handles: Vec<_> = (0..4).map(|_| apps.buffer_handle(app, 4).expect("a GPU buffer's handles")).collect();
    apps.forget_buffer(app, 4);
    drop(planes);
    let msg = |slot| vp::HostMessage::PassedBuffer { window: 5, slot, kind: vp::PassedKind::Gpu(desc.clone()) };
    let recv = |host: &mut pw_vp_local::LocalConnection| {
        runtime.block_on(async { tokio::time::timeout(WAIT, host.incoming.recv()).await.unwrap().expect("open") })
    };
    let plane = |fd: &std::os::fd::OwnedFd| {
        let mut b = [0u8; 4];
        rustix::io::pread(fd, &mut b, 0).unwrap();
        b
    };
    // Passed: the planes' descriptors come in order, for the presenter, after the
    // app's own are gone; not memory to read.
    port.pass_buffer(viewer, msg(1), handles.remove(0));
    assert_eq!(recv(&mut host), msg(1));
    assert!(!host.shared.read_passed(5, 1, 0, &mut [0; 4]), "not memory to read, nor the memory it replaced");
    let fds = host.gpu.take(5, 1).expect("its descriptors");
    assert_eq!(fds.iter().map(plane).collect::<Vec<_>>(), [[1; 4], [2; 4]]);
    assert!(host.gpu.take(5, 1).is_none(), "taken once");
    // Taken in the order they came: one the presenter skipped is dropped.
    port.pass_buffer(viewer, msg(2), handles.remove(0));
    port.pass_buffer(viewer, msg(3), handles.remove(0));
    assert_eq!((recv(&mut host), recv(&mut host)), (msg(2), msg(3)));
    assert_eq!(host.gpu.take(5, 3).map(|f| f.len()), Some(2));
    assert!(host.gpu.take(5, 2).is_none(), "dropped");
    // Fewer descriptors than planes close the viewer rather than send a buffer it can't import.
    let mut short = handles.remove(0).0.downcast::<Vec<std::os::fd::OwnedFd>>().expect("a GPU buffer's are a list");
    short.truncate(1);
    port.pass_buffer(viewer, msg(0), pw_session::ports::Handle(short));
    wait_for(&sink, |e| matches!(e, Event::ViewerGone(v) if *v == viewer).then_some(()));
}

/// AppPort: a buffer the app shared can be read until the session tells the
/// adapter to forget it, and not after.
#[test]
fn the_socket_adapter_forgets_buffers_when_told() {
    use pw_session::SharedMemory;

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _ap_buffers_dir = temp_dir("ap-buffers");
    let path = _ap_buffers_dir.join("host.sock");
    let sink = VecSink::default();
    let (mut port, accept) = {
        let _guard = runtime.enter();
        pw_ap_socket::bind(&path, sink.clone()).unwrap()
    };
    runtime.spawn(accept);
    let mut shared = port.shared_memory();
    // The adapter doesn't answer Hello (the session does), so speak AP by hand.
    let client = UnixStream::connect(&path).unwrap();
    let app = wait_for(&sink, |e| if let Event::AppConnected(a) = e { Some(*a) } else { None });
    let buffer = pw_libap::SharedBuffer::new(16).unwrap();
    buffer.write_at(0, &[5; 16]).unwrap();
    let mut out = Vec::new();
    ap::AppMessage::AddBuffer { buffer: 1, gpu: None }.encode_delimited_into(&mut out);
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = rustix::net::SendAncillaryBuffer::new(&mut space);
    let fds = [buffer.fd()];
    control.push(rustix::net::SendAncillaryMessage::ScmRights(&fds));
    rustix::net::sendmsg(&client, &[std::io::IoSlice::new(&out)], &mut control, rustix::net::SendFlags::empty()).unwrap();
    wait_for(&sink, |e| matches!(e, Event::FromApp(a, ap::AppMessage::AddBuffer { buffer: 1, gpu: None }) if *a == app).then_some(()));
    let mut dst = [0u8; 8];
    shared.read(app, 1, 4, &mut dst).unwrap();
    assert_eq!(dst, [5; 8]);
    // A whole buffer (draft 38) is checked to hold the picture.
    let bgrx = pw_proto::common::PixelFormat::Bgrx8888;
    let whole = |offset, stride| ap::Source::Shared { buffer: 1, offset, stride };
    shared.check(app, &whole(0, 8), bgrx, 2, 2).expect("2x2 in 16 bytes");
    shared.check(app, &whole(4, 8), bgrx, 1, 2).expect("1x2 from 4 bytes in");
    assert!(shared.check(app, &whole(1, 8), bgrx, 2, 2).is_err(), "a byte past the end");
    assert!(shared.check(app, &whole(0, 4), bgrx, 2, 2).is_err(), "rows overlapping");
    port.forget_buffer(app, 1);
    assert!(shared.read(app, 1, 0, &mut dst).is_err());
    assert!(shared.check(app, &whole(0, 8), bgrx, 2, 2).is_err(), "forgotten");
}

/// AppPort: a GPU buffer takes one descriptor per plane, so the buffers after
/// it get theirs; a host that reads no GPU buffers refuses to stage one.
#[test]
fn the_socket_adapter_takes_a_descriptor_per_gpu_plane() {
    use pw_session::SharedMemory;

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _ap_gpu_dir = temp_dir("ap-gpu");
    let path = _ap_gpu_dir.join("host.sock");
    let sink = VecSink::default();
    let (port, accept) = {
        let _guard = runtime.enter();
        pw_ap_socket::bind(&path, sink.clone()).unwrap()
    };
    runtime.spawn(accept);
    let mut shared = port.shared_memory();
    let client = UnixStream::connect(&path).unwrap();
    let app = wait_for(&sink, |e| if let Event::AppConnected(a) = e { Some(*a) } else { None });
    // Two planes (memory stands in for dmabufs: nothing reads them here), then a memory buffer.
    let planes = [pw_libap::SharedBuffer::new(16).unwrap(), pw_libap::SharedBuffer::new(16).unwrap()];
    let memory = pw_libap::SharedBuffer::new(16).unwrap();
    memory.write_at(0, &[3; 16]).unwrap();
    let gpu = ap::GpuBuffer {
        width: 2,
        height: 2,
        format: pw_proto::common::PixelFormat::Bgrx8888,
        layout: 0,
        planes: vec![ap::GpuPlane { offset: 0, stride: 8 }, ap::GpuPlane { offset: 0, stride: 8 }],
    };
    let mut out = Vec::new();
    ap::AppMessage::AddBuffer { buffer: 1, gpu: Some(gpu) }.encode_delimited_into(&mut out);
    ap::AppMessage::AddBuffer { buffer: 2, gpu: None }.encode_delimited_into(&mut out);
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(3))];
    let mut control = rustix::net::SendAncillaryBuffer::new(&mut space);
    let fds = [planes[0].fd(), planes[1].fd(), memory.fd()];
    control.push(rustix::net::SendAncillaryMessage::ScmRights(&fds));
    rustix::net::sendmsg(&client, &[std::io::IoSlice::new(&out)], &mut control, rustix::net::SendFlags::empty()).unwrap();
    wait_for(&sink, |e| matches!(e, Event::FromApp(a, ap::AppMessage::AddBuffer { buffer: 2, .. }) if *a == app).then_some(()));
    let mut dst = [0u8; 8];
    shared.read(app, 2, 0, &mut dst).unwrap();
    assert_eq!(dst, [3; 8], "the memory buffer got its own descriptor");
    assert!(shared.read(app, 1, 0, &mut dst).is_err(), "a GPU buffer isn't read as memory");
    let staged = shared.stage_gpu(app, 1, pw_proto::common::PixelFormat::Bgrx8888, [0, 0, 1, 1], 0);
    assert!(staged.is_err(), "this host reads no GPU buffers");
    // A whole GPU buffer (draft 38) is checked by its description, nothing read off the GPU.
    let bgrx = pw_proto::common::PixelFormat::Bgrx8888;
    let at = |buffer, x, y| ap::Source::Gpu { buffer, x, y };
    shared.check(app, &at(1, 0, 0), bgrx, 2, 2).expect("its whole image");
    shared.check(app, &at(1, 1, 1), bgrx, 1, 1).expect("a corner of it");
    assert!(shared.check(app, &at(1, 1, 0), bgrx, 2, 2).is_err(), "past its right edge");
    assert!(shared.check(app, &at(1, 0, 1), bgrx, 2, 2).is_err(), "past its foot");
    assert!(shared.check(app, &at(1, 0, 0), pw_proto::common::PixelFormat::Bgra8888Premultiplied, 2, 2).is_err(), "another format");
    assert!(shared.check(app, &at(2, 0, 0), bgrx, 2, 2).is_err(), "a memory buffer");
}

/// HostStore: what's stored is what the host finds at its next start,
/// replaced whole each time (the fake, and the file adapter).
fn host_store_contract(store: &mut dyn pw_session::ports::HostStore, read: &dyn Fn() -> (Vec<pw_session::Device>, Vec<pw_session::Grant>)) {
    use pw_session::{Capability, Device, Role};
    let laptop = Device { key: [1; 32], name: "laptop".into(), role: Role::Control, paired_at: 1 };
    let phone = Device { key: [2; 32], name: "phone".into(), role: Role::View, paired_at: 2 };
    store.store_devices(&[laptop.clone(), phone.clone()]);
    assert_eq!(read().0, [laptop.clone(), phone]);
    store.store_devices(std::slice::from_ref(&laptop));
    assert_eq!(read().0, [laptop], "replaced whole: a revoked device is gone");
    store.store_devices(&[]);
    assert!(read().0.is_empty());
    let mut scoped = pw_session::Grant::lasting("org.example.B", Capability::InputInjection);
    scoped.scope.apps = vec!["org.mozilla.firefox".into(), "org.gnome.TextEditor".into()];
    scoped.scope.program = "/usr/bin/pw-mcp for claude".into();
    let grants = vec![pw_session::Grant::lasting("org.example.A", Capability::ScreenCapture), scoped];
    store.store_grants(&grants);
    assert_eq!(read().1, grants);
    store.store_grants(&grants[1..]);
    assert_eq!(read().1, &grants[1..], "replaced whole: a revoked grant is gone");
}

/// HostStore's records: the theme and settings stored come back whole.
fn records_contract(
    store: &mut dyn pw_session::ports::HostStore,
    read: &dyn Fn() -> Option<(pw_proto::common::Theme, pw_proto::common::AccessibilitySettings)>,
) {
    let theme = pw_proto::common::Theme {
        color_scheme: pw_proto::common::ColorScheme::Dark as i32,
        follow_device: true,
        text_scale: 1.5,
        settings: vec![pw_proto::common::Setting {
            namespace: "org.gnome.desktop.interface".into(),
            key: "icon-theme".into(),
            value: Some(pw_proto::common::SettingValue::Text("Adwaita".into())),
        }],
        ..Default::default()
    };
    let settings = pw_proto::common::AccessibilitySettings { sticky_keys: true, magnifier: 2.0, ..Default::default() };
    store.store_records(&theme, &settings);
    assert_eq!(read(), Some((theme.clone(), settings)));
    let lighter = pw_proto::common::Theme { color_scheme: pw_proto::common::ColorScheme::Light as i32, ..theme };
    store.store_records(&lighter, &settings);
    assert_eq!(read().map(|r| r.0.color_scheme()), Some(pw_proto::common::ColorScheme::Light), "replaced");
}

#[test]
fn host_stores_keep_the_records() {
    let memory = pw_testkit::fakes::MemoryStore::default();
    let kept = memory.clone();
    records_contract(&mut memory.clone(), &move || kept.records.lock().unwrap().clone());
    let dir = temp_dir("host-records");
    let read_dir = dir.to_path_buf();
    records_contract(&mut pw_device_file::StateFiles::new(dir.to_path_buf()), &move || {
        pw_device_file::load_records(&read_dir.join("records"))
    });
}

#[test]
fn host_stores_meet_the_contract() {
    let memory = pw_testkit::fakes::MemoryStore::default();
    let kept = memory.clone();
    host_store_contract(&mut memory.clone(), &move || (kept.devices.lock().unwrap().clone(), kept.grants.lock().unwrap().clone()));
    let dir = temp_dir("host-state");
    let read_dir = dir.to_path_buf();
    host_store_contract(&mut pw_device_file::StateFiles::new(dir.to_path_buf()), &move || {
        (pw_device_file::load(&read_dir.join("devices")), pw_device_file::load_grants(&read_dir.join("grants")))
    });
}

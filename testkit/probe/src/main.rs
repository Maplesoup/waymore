//! A headless viewer that types into the session's first window (a, then
//! Backspace, alternately, like the spike's probe) and reports how long each
//! keypress took to show up in a decoded picture, and in the window's
//! accessibility tree (when the app has one), with the bytes each cost.
//!
//! With `--audio` it also plays the session's audio through the real playout
//! (jitter buffer, concealment, Opus) into a simulated device, finds each
//! click's onset in the output, and reports keypress to sound, the sound's
//! lateness against its own timestamp (the host, network and viewer's share,
//! the plan's audio budget), and its sync with the picture stamped the same
//! (the `click` example app). Timestamps compare only when the probe runs on
//! the host's machine (one monotonic clock).
//!
//!     pw-probe --count 200 --interval-ms 150
//!     pw-probe --audio --count 50   # with lib/ap/examples/click

use std::{net::SocketAddr, path::PathBuf, time::Duration};

use anyhow::Context;
use clap::Parser;
use pw_audio::{PLAY_RATE, Playout};
use pw_libap::now_us;
use pw_proto::{
    Message,
    common::{InputEvent, Key, Modifiers},
    vp,
};
use pw_testkit::latency::Latency;
use pw_viewer_sdk::{Effect, Viewer};
use tokio::time::Instant;

#[derive(Parser)]
struct Args {
    #[arg(long, default_value_t = SocketAddr::from(([127, 0, 0, 1], pw_quic::DEFAULT_PORT)))]
    connect: SocketAddr,
    /// Attach over the host's local socket instead of QUIC (local VP), by
    /// default $XDG_RUNTIME_DIR/post-wayland/viewer.sock.
    #[arg(long)]
    local: bool,
    /// The local socket, with --local.
    #[arg(long, value_name = "SOCKET", requires = "local")]
    local_socket: Option<PathBuf>,
    /// The host's certificate [default: $XDG_RUNTIME_DIR/post-wayland/host-cert.der].
    #[arg(long)]
    cert: Option<PathBuf>,
    /// Keypresses to time.
    #[arg(long, default_value_t = 200)]
    count: u32,
    #[arg(long, default_value_t = 150)]
    interval_ms: u64,
    /// Seconds to wait after the first picture (the app settling).
    #[arg(long, default_value_t = 2.0)]
    warmup_secs: f64,
    /// Type this text (lower-case letters, digits and spaces, repeated) instead
    /// of alternating a and Backspace.
    #[arg(long)]
    text: Option<String>,
    /// Play the session's audio and time clicks (see above).
    #[arg(long)]
    audio: bool,
    /// The simulated output device's latency.
    #[arg(long, default_value_t = 10)]
    device_latency_ms: u64,
    /// Instead of typing: attach this many times, each until the first
    /// picture, staying a second, and report the time to it.
    #[arg(long)]
    reattach: Option<u32>,
    /// With --reattach: a new client each time (no TLS session to resume, so
    /// no 0-RTT).
    #[arg(long)]
    cold: bool,
    /// Press Tab instead of typing, and time focus moves in the viewer's
    /// mirror: by the first focus datagram or the stream update, whichever
    /// comes first, against the stream update alone.
    #[arg(long)]
    focus: bool,
    /// Scroll the wheel instead of typing: `count` notches, the first half
    /// up and the rest down, and report scroll predictions.
    #[arg(long)]
    wheel: bool,
    /// Tile cache slots to keep (16 KB each; 0: none).
    #[arg(long, default_value_t = pw_viewer_sdk::DEFAULT_TILE_SLOTS)]
    tile_slots: u32,
}

/// This device's certificate and the host's local proof, so the probe gets
/// in where the host checks devices (draft 14) as the reference viewer does.
fn device() -> anyhow::Result<(pw_quic::device::DeviceCert, Vec<u8>)> {
    let dir = pw_quic::device::default_device_dir().context("no place for this device's certificate: set HOME")?;
    let proof = pw_quic::device::default_local_proof_path().map(|p| pw_quic::device::read_local_proof(&p)).unwrap_or_default();
    Ok((pw_quic::device::DeviceCert::load_or_create(&dir)?, proof))
}

/// Attaches `n` times; reports connect-to-first-picture (from the second
/// attach on, so warm runs all resume a session).
async fn reattach(args: &Args, cert: &[u8], n: u32) -> anyhow::Result<()> {
    let (device, proof) = device()?;
    let mut client = pw_quic::client::Client::with_device(cert, Some(&device), pw_fec_rs::ReedSolomon::default)?;
    let (mut samples, mut early, mut first_bytes) = (Vec::new(), 0, Vec::new());
    // One viewer throughout, as a real one that reconnects: its tile cache
    // carries over (a cold run starts each attach afresh).
    let mut viewer = Viewer::with_video(pw_codec_zstd::Zstd::new(1)?, pw_codec_ffmpeg::FfmpegH264::default());
    viewer.set_tile_slots(args.tile_slots);
    viewer.set_credentials(proof.clone(), String::new());
    for i in 0..n {
        if args.cold {
            client = pw_quic::client::Client::with_device(cert, Some(&device), pw_fec_rs::ReedSolomon::default)?;
            viewer = Viewer::with_video(pw_codec_zstd::Zstd::new(1)?, pw_codec_ffmpeg::FfmpegH264::default());
            viewer.set_tile_slots(args.tile_slots);
            viewer.set_credentials(proof.clone(), String::new());
        } else if i > 0 {
            viewer.reattaching();
        }
        let started = Instant::now();
        let mut host = client.connect(args.connect).await?;
        for msg in viewer.greeting("pw-probe") {
            host.outgoing.send(msg)?;
        }
        let mut bytes = 0;
        'attach: loop {
            let msg =
                tokio::time::timeout(Duration::from_secs(10), host.incoming.recv()).await?.context("the host closed the connection")?;
            if let vp::HostMessage::Frame(_) = &msg {
                bytes += msg.encode().len();
            }
            for effect in viewer.handle(msg)? {
                match effect {
                    Effect::Send(m) => host.outgoing.send(m)?,
                    Effect::Present(_) => break 'attach,
                    _ => {}
                }
            }
        }
        let took = started.elapsed();
        if i > 0 {
            samples.push(took.as_micros() as i64);
            early += usize::from(host.early);
            first_bytes.push(bytes as i64);
        }
        tracing::info!(attach = i, ?took, early = host.early, "first picture");
        // Stay a second (the host's session tickets come after two round
        // trips), answering frames, then detach: ending the control stream
        // ends the host's side.
        let until = Instant::now() + Duration::from_secs(1);
        while let Ok(Some(msg)) = tokio::time::timeout_at(until, host.incoming.recv()).await {
            for effect in viewer.handle(msg)? {
                if let Effect::Send(m) = effect {
                    host.outgoing.send(m)?;
                }
            }
        }
        // Close, and let the close settle: spike-netsim serves one client and
        // sends the host's packets to whoever sent last, so a straggler from
        // this connection would steal the next one's handshake.
        host.close();
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let max = samples.iter().max().copied().unwrap_or_default() as f64 / 1000.0;
    println!(
        "reattach ({}) {} attaches, {early} with 0-RTT | first picture {} | max {max:.1} ms",
        if args.cold { "cold" } else { "warm" },
        samples.len(),
        percentiles(&mut samples)
    );
    first_bytes.sort_unstable();
    println!(
        "reattach first picture's frames: {} bytes at the median (tile cache {} slots)",
        first_bytes.get(first_bytes.len() / 2).copied().unwrap_or(0),
        args.tile_slots
    );
    Ok(())
}

/// The simulated device's buffer: 2 ms.
const RENDER_SAMPLES: usize = (PLAY_RATE as usize / 500) * 2;

/// Finds sounds starting after at least 30 ms of quiet.
struct Onsets {
    quiet_since: Option<u64>,
    heard: Vec<u64>,
}

impl Onsets {
    fn scan(&mut self, buf: &[f32], play_at: u64) {
        for (i, pair) in buf.as_chunks::<2>().0.iter().enumerate() {
            let t = play_at + i as u64 * 1_000_000 / u64::from(PLAY_RATE);
            let level = pair[0].abs();
            if level > 0.1 {
                if self.quiet_since.is_some_and(|q| t - q >= 30_000) {
                    self.heard.push(t);
                }
                self.quiet_since = None;
            } else if level < 0.01 {
                self.quiet_since.get_or_insert(t);
            }
        }
    }
}

/// "p50 … | p95 … | p99 …" of microsecond samples, in ms.
fn percentiles(samples: &mut [i64]) -> String {
    samples.sort();
    let pct = |p: f64| samples.get(((samples.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or_default() as f64 / 1000.0;
    format!("p50 {:.1} ms | p95 {:.1} ms | p99 {:.1} ms", pct(0.5), pct(0.95), pct(0.99))
}

/// The W3C code and key for one typed character.
fn key_for(c: char) -> Option<(String, String)> {
    match c {
        'a'..='z' => Some((format!("Key{}", c.to_ascii_uppercase()), c.to_string())),
        '0'..='9' => Some((format!("Digit{c}"), c.to_string())),
        ' ' => Some(("Space".into(), " ".into())),
        _ => None,
    }
}

/// The connection, by either transport.
struct Host {
    incoming: tokio::sync::mpsc::UnboundedReceiver<vp::HostMessage>,
    datagrams: tokio::sync::mpsc::UnboundedReceiver<vp::HostDatagram>,
    outgoing: tokio::sync::mpsc::UnboundedSender<vp::ViewerMessage>,
}

/// How long to wait after the last keypress for late pictures.
const DRAIN: Duration = Duration::from_secs(3);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    let (device, proof) = device()?;
    let local = match (args.local, args.local_socket.clone()) {
        (false, _) => None,
        (true, Some(path)) => Some(path),
        (true, None) => Some(pw_vp_local::default_path().context("no XDG_RUNTIME_DIR")?),
    };
    let mut host = match local {
        Some(path) => {
            let local = pw_vp_local::connect(&path).await.with_context(|| format!("connecting to {}", path.display()))?;
            Host { incoming: local.incoming, datagrams: local.datagrams, outgoing: local.outgoing }
        }
        None => {
            let cert_path = args.cert.clone().or_else(pw_quic::default_cert_path).context("no certificate: pass --cert")?;
            let cert = std::fs::read(&cert_path).with_context(|| format!("reading {}", cert_path.display()))?;
            if let Some(n) = args.reattach {
                return reattach(&args, &cert, n).await;
            }
            let quic = pw_quic::client::connect_as(args.connect, &cert, &device, pw_fec_rs::ReedSolomon::default).await?;
            Host { incoming: quic.incoming, datagrams: quic.datagrams, outgoing: quic.outgoing }
        }
    };
    let mut viewer = Viewer::with_video(pw_codec_zstd::Zstd::new(1)?, pw_codec_ffmpeg::FfmpegH264::default());
    viewer.set_tile_slots(args.tile_slots);
    viewer.set_credentials(proof, String::new());
    for msg in viewer.greeting("pw-probe") {
        host.outgoing.send(msg)?;
    }
    // Measure accessibility too: act as a viewer whose screen reader runs.
    host.outgoing.send(viewer.screen_reader(true))?;

    let start = Instant::now();
    let mut latency = Latency::default();
    let mut a11y_latency = Latency::default();
    let (mut frame_bytes, mut a11y_bytes, mut a11y_updates, mut a11y_reset_bytes) = (0usize, 0usize, 0usize, 0usize);
    let (mut frame_count, mut last_frame, mut gaps) = (0usize, None::<Instant>, Vec::new());
    let (mut lossy_frames, mut refresh_bands) = (0usize, 0usize);
    let mut window = None;
    let mut typed = 0u32;
    let mut next_key: Option<Instant> = None;
    let mut done_at: Option<Instant> = None;
    // Audio: keypresses (seq, when, host clock), flash pictures (input seq,
    // pts, arrival), what played.
    let mut playout = Playout::new(pw_codec_opus::Opus);
    let mut onsets = Onsets { quiet_since: Some(0), heard: Vec::new() };
    let (mut presses, mut flashes) = (Vec::new(), Vec::new());
    let mut render = [0f32; RENDER_SAMPLES];
    let mut tick = tokio::time::interval(Duration::from_micros((RENDER_SAMPLES / 2) as u64 * 1_000_000 / u64::from(PLAY_RATE)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
    let device_us = args.device_latency_ms * 1000;
    let (mut audio_bytes, mut audio_packets) = (0usize, 0usize);
    let mut packet_delays = Vec::new();
    // --focus: the keypress waiting for focus to move (sent at, focus before),
    // and per keypress the delay to the mirror moving and to the stream update.
    let mut focus_wait: Option<(Instant, u64, Option<Duration>)> = None;
    let (mut focus_first, mut focus_stream, mut by_datagram) = (Vec::new(), Vec::new(), 0usize);
    // Keystrokes whose prediction showed at once (predictive echo).
    let mut shown_at_once = 0u32;
    let focus_of = |viewer: &Viewer<_, _>, window: Option<u64>| window.and_then(|w| viewer.window(w)).map_or(0, |w| w.a11y.focus());
    loop {
        let wake = next_key.or(done_at).unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
        tokio::select! {
            msg = host.incoming.recv() => {
                let msg = msg.context("the host closed the connection")?;
                match &msg {
                                                            vp::HostMessage::Frame(f) => {
                        if let vp::Update::Delta(d) = &f.update && std::env::var_os("PROBE_ZONES").is_some() {
                            eprintln!("zones {:?} (input {})", d.zones, f.input_seq);
                        }
                        match f.update {
                            vp::Update::Lossy { .. } => lossy_frames += 1,
                            vp::Update::Refresh { .. } => refresh_bands += 1,
                            _ => {}
                        }
                        frame_bytes += msg.encode().len();
                        frame_count += 1;
                        if let Some(at) = last_frame {
                            gaps.push(at.elapsed().as_micros() as i64);
                        }
                        last_frame = Some(Instant::now());
                    }
                    vp::HostMessage::A11yUpdate { update, .. } if update.reset => a11y_reset_bytes += msg.encode().len(),
                    vp::HostMessage::A11yUpdate { .. } => {
                        a11y_bytes += msg.encode().len();
                        a11y_updates += 1;
                    }
                    _ => {}
                }
                                if let vp::HostMessage::Frame(f) = &msg && f.pts_us != 0 {
                    flashes.push((f.input_seq, f.pts_us, now_us()));
                }
                // The stream update that moves focus: the mirror moves now, if
                // no datagram moved it first.
                if let (vp::HostMessage::A11yUpdate { update, .. }, Some((sent, before, first))) = (&msg, focus_wait)
                    && update.focus != before
                    && update.focus != 0
                {
                    let now = sent.elapsed();
                    focus_first.push(first.unwrap_or(now).as_micros() as i64);
                    focus_stream.push(now.as_micros() as i64);
                    focus_wait = None;
                }
                for effect in viewer.handle(msg)? {
                    match effect {
                        Effect::Send(m) => host.outgoing.send(m)?,
                        Effect::AudioStarted(s) => playout.start(s.stream, s.rate, s.channels)?,
                        Effect::AudioEnded(s) => playout.end(s),
                        Effect::AudioRouting { listening: false } => playout.clear(),
                        Effect::A11yChanged { input_seq, update, .. } => {
                            if !update.reset {
                                a11y_latency.picture(input_seq, start.elapsed());
                            }
                        }
                        Effect::Present(id) => {
                            let picture = viewer.window(id).and_then(|w| w.picture.as_ref()).expect("presented");
                            latency.picture(picture.input_seq, start.elapsed());
                            if window.is_none() {
                                window = Some(id);
                                next_key = Some(Instant::now() + Duration::from_secs_f64(args.warmup_secs));
                                tracing::info!(window = id, "first picture; typing after the warmup");
                            }
                        }
                        _ => {}
                    }
                }
            }
                                    Some(datagram) = host.datagrams.recv() => {
                audio_bytes += datagram.encode().len();
                audio_packets += 1;
                match viewer.datagram(datagram) {
                    Some(Effect::AudioPacket(p)) => {
                        packet_delays.push(now_us() as i64 - p.pts_us as i64);
                        playout.packet(p.stream, p.seq, p.pts_us, p.data, now_us());
                    }
                    // A focus datagram moved the mirror ahead of the stream.
                    Some(Effect::A11yChanged { .. }) => {
                        if let Some((sent, before, first @ None)) = &mut focus_wait
                            && focus_of(&viewer, window) != *before
                        {
                            *first = Some(sent.elapsed());
                            by_datagram += 1;
                        }
                    }
                    _ => {}
                }
            }
            _ = tick.tick(), if args.audio => {
                // The device asks for the next buffer, heard `device_us` from now.
                let now = now_us();
                playout.render(now, now + device_us, &mut render);
                onsets.scan(&render, now + device_us);
            }
            _ = tokio::time::sleep_until(wake) => {
                if next_key.is_some() {
                    let id = window.expect("typing starts after the first picture");
                                        let code = match &args.text {
                        _ if args.focus => ("Tab".into(), "Tab".into()),
                        Some(text) => text.chars().filter_map(key_for).nth(typed as usize % text.chars().filter_map(key_for).count().max(1)).unwrap_or(("Space".into(), " ".into())),
                        None if typed.is_multiple_of(2) => ("KeyA".into(), "a".into()),
                        None => ("Backspace".into(), "Backspace".into()),
                    };
                    if args.wheel {
                        // A wheel notch (40 logical px, as the reference viewer sends).
                        if typed == 0 {
                            host.outgoing.send(viewer.input(id, InputEvent::PointerMotion { x: 100.0, y: 100.0 }))?;
                        }
                        let dy = if typed < args.count / 2 { -40.0 } else { 40.0 };
                        let notch = viewer.input(id, InputEvent::Scroll { dx: 0.0, dy });
                        if let pw_proto::vp::ViewerMessage::Input(i) = &notch {
                            latency.sent(i.seq, start.elapsed());
                        }
                        host.outgoing.send(notch)?;
                        if viewer.window(id).is_some_and(|w| w.scroll_prediction.is_some()) {
                            shown_at_once += 1;
                        }
                        typed += 1;
                        if typed == args.count {
                            next_key = None;
                            done_at = Some(Instant::now() + DRAIN);
                        } else {
                            next_key = Some(Instant::now() + Duration::from_millis(args.interval_ms));
                        }
                        continue;
                    }
                    let key = |pressed| InputEvent::Key(Key { code: code.0.clone(), key: code.1.clone(), pressed, modifiers: Modifiers::default(), ..Default::default() });
                    let press = viewer.input(id, key(true));
                                        if let pw_proto::vp::ViewerMessage::Input(i) = &press {
                        latency.sent(i.seq, start.elapsed());
                        a11y_latency.sent(i.seq, start.elapsed());
                        presses.push((i.seq, now_us()));
                    }
                    if args.focus {
                        focus_wait = Some((Instant::now(), focus_of(&viewer, window), None));
                    }
                    host.outgoing.send(press)?;
                    host.outgoing.send(viewer.input(id, key(false)))?;
                    // The text the key types, as the viewer's input method commits it.
                    if code.1.chars().count() == 1 {
                        host.outgoing.send(viewer.input(id, InputEvent::Text(pw_proto::common::TextEdit::commit(0, code.1.clone()))))?;
                    }
                    if viewer.window(id).is_some_and(|w| w.text_prediction.is_some()) {
                        shown_at_once += 1;
                    }
                    typed += 1;
                    if typed == args.count {
                        next_key = None;
                        done_at = Some(Instant::now() + DRAIN);
                    } else {
                        next_key = Some(Instant::now() + Duration::from_millis(args.interval_ms));
                    }
                } else {
                                                            println!("latency {}", latency.summary());
                    let secs = start.elapsed().as_secs_f64();
                    let max_gap = gaps.iter().max().copied().unwrap_or_default() as f64 / 1000.0;
                    println!(
                                                "frames {frame_count} ({lossy_frames} lossy, {refresh_bands} refresh bands): {:.1} fps, {:.0} kbit/s (payload) | gap between frames {} | max {max_gap:.0} ms",
                        frame_count as f64 / secs,
                        frame_bytes as f64 * 8.0 / secs / 1000.0,
                        percentiles(&mut gaps)
                    );
                    if args.audio {
                                                                        report_audio(&presses, &flashes, &onsets.heard, playout.stats());
                        let max = packet_delays.iter().max().copied().unwrap_or_default() as f64 / 1000.0;
                        println!("audio packets arrive after their timestamp {} | max {max:.1} ms", percentiles(&mut packet_delays));
                        // Datagram payloads; QUIC and UDP/IP add about 30 + 28 bytes each.
                        println!(
                            "audio {audio_packets} packets, {:.0} bytes each, {:.1} kbit/s of payload",
                            audio_bytes as f64 / audio_packets.max(1) as f64,
                            audio_bytes as f64 * 8.0 / (audio_packets.max(1) as f64 * 10.0)
                        );
                    }
                    if args.focus {
                        println!(
                            "focus {} moves ({by_datagram} by datagram first) | mirror moved {} | stream update {}",
                            focus_stream.len(),
                            percentiles(&mut focus_first),
                            percentiles(&mut focus_stream)
                        );
                    }
                    if let (true, Some(w)) = (args.wheel, window.and_then(|id| viewer.window(id))) {
                        let (_, (confirmed, missed)) = w.prediction_stats();
                        let (matched, mismatched) = w.remembered_rows();
                        println!(
                            "scroll {shown_at_once} of {} notches shown at once | confirmed {confirmed}, mispredicted {missed} | remembered rows back in view: {matched} matched, {mismatched} didn't",
                            args.count
                        );
                    } else if let Some(w) = window.and_then(|id| viewer.window(id)) {
                        let ((confirmed, missed), _) = w.prediction_stats();
                        println!(
                            "predict {shown_at_once} of {} keystrokes shown at once | confirmed {confirmed}, mispredicted {missed} (last: {:?})",
                            args.count,
                            w.last_text_miss()
                        );
                    }
                    let tree = window.and_then(|id| viewer.window(id)).map_or(0, |w| w.a11y.len());
                    if tree > 0 {
                        println!("a11y latency {}", a11y_latency.summary());
                        println!(
                            "a11y tree {tree} nodes, first tree {} bytes; {a11y_updates} updates, {} bytes ({:.0} bytes a keypress); frames {} bytes ({:.0} a keypress)",
                            a11y_reset_bytes,
                            a11y_bytes,
                            a11y_bytes as f64 / f64::from(args.count),
                            frame_bytes,
                            frame_bytes as f64 / f64::from(args.count)
                        );
                    }
                    return Ok(());
                }
            }
        }
    }
}

/// Pairs each keypress with its flash picture, and through the picture's
/// timestamp (the click's too) with the first click heard from then on, so
/// pairing holds whatever the latency; prints the timings.
fn report_audio(presses: &[(u64, u64)], flashes: &[(u64, u64, u64)], heard: &[u64], stats: pw_audio::PlayoutStats) {
    let (mut key_to_heard, mut pts_to_heard, mut pts_to_picture, mut heard_after_picture) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut missed = 0;
    for &(seq, sent) in presses {
        // Opus may smear an onset a little early.
        let found = flashes
            .iter()
            .find(|f| f.0 == seq)
            .and_then(|&(_, pts, arrived)| heard.iter().find(|&&t| t + 5_000 >= pts).map(|&at| (pts, arrived, at)));
        let Some((pts, arrived, at)) = found else {
            missed += 1;
            continue;
        };
        key_to_heard.push(at as i64 - sent as i64);
        pts_to_heard.push(at as i64 - pts as i64);
        pts_to_picture.push(arrived as i64 - pts as i64);
        heard_after_picture.push(at as i64 - arrived as i64);
    }
    println!("audio {} clicks heard, {missed} missed | keypress to sound {}", key_to_heard.len(), percentiles(&mut key_to_heard));
    println!("audio sound after its timestamp (host + network + viewer) {}", percentiles(&mut pts_to_heard));
    println!("audio picture after the same timestamp {}", percentiles(&mut pts_to_picture));
    println!("audio sync: sound after picture {}", percentiles(&mut heard_after_picture));
    println!("audio playout {stats:?}");
}

//! A headless viewer that types into the session's first window (a, then
//! Backspace, alternately, like the spike's probe) and reports how long each
//! keypress took to show up in a decoded picture, and in the window's
//! accessibility tree (when the app has one), with the bytes each cost.
//!
//!     pw-probe --count 200 --interval-ms 150

use std::{net::SocketAddr, path::PathBuf, time::Duration};

use anyhow::Context;
use clap::Parser;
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

/// How long to wait after the last keypress for late pictures.
const DRAIN: Duration = Duration::from_secs(3);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    let cert_path = args.cert.or_else(pw_quic::default_cert_path).context("no certificate: pass --cert")?;
    let cert = std::fs::read(&cert_path).with_context(|| format!("reading {}", cert_path.display()))?;
    let mut host = pw_quic::client::connect(args.connect, &cert).await?;
    let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1)?);
    host.outgoing.send(viewer.hello("pw-probe"))?;
    // Measure accessibility too: act as a viewer whose screen reader runs.
    host.outgoing.send(viewer.screen_reader(true))?;

    let start = Instant::now();
    let mut latency = Latency::default();
    let mut a11y_latency = Latency::default();
    let (mut frame_bytes, mut a11y_bytes, mut a11y_updates, mut a11y_reset_bytes) = (0usize, 0usize, 0usize, 0usize);
    let mut window = None;
    let mut typed = 0u32;
    let mut next_key: Option<Instant> = None;
    let mut done_at: Option<Instant> = None;
    loop {
        let wake = next_key.or(done_at).unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
        tokio::select! {
            msg = host.incoming.recv() => {
                let msg = msg.context("the host closed the connection")?;
                match &msg {
                    vp::HostMessage::Frame(_) => frame_bytes += msg.encode().len(),
                    vp::HostMessage::A11yUpdate { update, .. } if update.reset => a11y_reset_bytes += msg.encode().len(),
                    vp::HostMessage::A11yUpdate { .. } => {
                        a11y_bytes += msg.encode().len();
                        a11y_updates += 1;
                    }
                    _ => {}
                }
                for effect in viewer.handle(msg)? {
                    match effect {
                        Effect::Send(m) => host.outgoing.send(m)?,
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
            _ = tokio::time::sleep_until(wake) => {
                if next_key.is_some() {
                    let id = window.expect("typing starts after the first picture");
                                        let code = match &args.text {
                        Some(text) => text.chars().filter_map(key_for).nth(typed as usize % text.chars().filter_map(key_for).count().max(1)).unwrap_or(("Space".into(), " ".into())),
                        None if typed.is_multiple_of(2) => ("KeyA".into(), "a".into()),
                        None => ("Backspace".into(), "Backspace".into()),
                    };
                    let key = |pressed| InputEvent::Key(Key { code: code.0.clone(), key: code.1.clone(), pressed, repeat: false, modifiers: Modifiers::default() });
                    let press = viewer.input(id, key(true));
                    if let pw_proto::vp::ViewerMessage::Input(i) = &press {
                        latency.sent(i.seq, start.elapsed());
                        a11y_latency.sent(i.seq, start.elapsed());
                    }
                    host.outgoing.send(press)?;
                    host.outgoing.send(viewer.input(id, key(false)))?;
                    typed += 1;
                    if typed == args.count {
                        next_key = None;
                        done_at = Some(Instant::now() + DRAIN);
                    } else {
                        next_key = Some(Instant::now() + Duration::from_millis(args.interval_ms));
                    }
                } else {
                    println!("latency {}", latency.summary());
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

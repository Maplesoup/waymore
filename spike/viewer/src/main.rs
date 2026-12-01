//! Stage 0 spike viewer. THROWAWAY.
//!
//!     spike-viewer                          # windowed, localhost
//!     spike-viewer --headless --probe 100   # measure typing latency, no windows
//!     spike-viewer --reattach 20            # measure reattach to first full frame

mod echo;
mod latest;
mod net;
mod predict;
mod ui;

use std::{net::SocketAddr, path::PathBuf, time::Duration};

use anyhow::Result;
use clap::Parser;
use winit::event_loop::EventLoop;

#[derive(Parser)]
struct Args {
    /// Host QUIC address.
    #[arg(long, default_value_t = SocketAddr::from(([127, 0, 0, 1], spike_proto::DEFAULT_PORT)))]
    connect: SocketAddr,
    /// Host certificate to pin (written by spike-host at startup).
    #[arg(long)]
    cert: Option<PathBuf>,
    /// No windows: decode and measure only.
    #[arg(long)]
    headless: bool,
    /// Send N scripted keypresses to the first window and report input-to-frame latency.
    #[arg(long)]
    probe: Option<u32>,
    /// Milliseconds between probe keypresses.
    #[arg(long, default_value_t = 150)]
    probe_interval_ms: u64,
    /// Seconds to wait after the first window appears before probing (skips session startup;
    /// for --probe-scroll, a quiet spell before the first scroll).
    #[arg(long, default_value_t = 0.0)]
    probe_warmup_secs: f64,
    /// Headless: size every window to WIDTHxHEIGHT physical pixels (e.g. 3840x2160).
    #[arg(long, value_parser = parse_size)]
    resize: Option<(u32, u32)>,
    /// Headless: press these evdev key codes, comma-separated, after the first window appears.
    #[arg(long, value_delimiter = ',')]
    send_keys: Vec<u32>,
    /// Switch to a new UDP socket this many seconds in (tests connection migration).
    #[arg(long)]
    migrate_after_secs: Option<f64>,
    /// With --probe: drag a text selection instead of typing (times pointer drags).
    #[arg(long)]
    probe_drag: bool,
    /// With --probe: send wheel notches instead of keypresses (checks scroll prediction).
    #[arg(long)]
    probe_scroll: bool,
    /// With --probe-scroll: pause this many milliseconds after each PageDown,
    /// so the next scroll comes while a lossy window's refresh is going out.
    #[arg(long, default_value_t = 0)]
    probe_scroll_pause_ms: u64,
    /// Write the latest frame of each window as PPM into this directory (at most 1/s).
    #[arg(long)]
    dump: Option<PathBuf>,
    /// Don't send input as duplicated datagrams (reliable stream only).
    #[arg(long)]
    no_fast_path: bool,
    /// QUIC congestion controller for viewer -> host traffic.
    #[arg(long, value_enum, default_value = "bbr")]
    congestion: spike_proto::Congestion,
    /// Attach N times in a row (headless), each until every window has a
    /// decoded frame, and report reattach-to-first-full-frame times.
    #[arg(long)]
    reattach: Option<u32>,
    /// Milliseconds to stay detached between reattaches.
    #[arg(long, default_value_t = 1000)]
    reattach_pause_ms: u64,
    /// Milliseconds to stay attached after each full frame (measuring frame gaps meanwhile).
    #[arg(long, default_value_t = 1000)]
    reattach_linger_ms: u64,
    /// Reattach as a newly started viewer would: no TLS session resumption (0-RTT) or address token.
    #[arg(long)]
    cold: bool,
    /// Blind A/B mode: give windows this Wayland app id (the local app's, so the
    /// desktop treats them alike), plain titles and a text cursor.
    #[arg(long)]
    blind_app_id: Option<String>,
    /// Pointer over windows in blind mode: "text" (terminals) or "default" (arrow).
    #[arg(long, default_value = "text")]
    blind_cursor: String,
    /// Windowed: close after this many seconds (still reporting input latency).
    #[arg(long)]
    exit_after_secs: Option<f64>,
    /// Predictive local echo: draw typed characters at the app's text caret
    /// at once (mosh-style), confirmed or corrected by the real frame.
    #[arg(long)]
    predict: bool,
    /// Scroll prediction for one app: `<app id>=<none|remember|beyond>`, repeatable.
    #[arg(long, value_name = "APP=MODE")]
    scroll_mode: Vec<String>,
    /// Scroll prediction for apps without a --scroll-mode.
    #[arg(long, value_enum, default_value = "remember")]
    scroll_default: predict::ScrollMode,
    /// fontconfig pattern for the font predictions are drawn in (foot's default).
    #[arg(long, default_value = "monospace")]
    predict_font: String,
    /// Seconds between stats lines.
    #[arg(long, default_value_t = 5)]
    stats_secs: u64,
}

/// When the viewer started (window appearance is timed from here).
pub static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn main() -> Result<()> {
    STARTED.get_or_init(std::time::Instant::now);
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    // One input queue: the UI and the probe both send through it.
    let (input, queued) = net::InputSender::new();
    // Decoded frames waiting for the UI (or the headless row check), newest only.
    let frames = std::sync::Arc::new(latest::LatestFrames::default());
    let mut opts = net::Options {
        connect: args.connect,
        cert: args.cert.unwrap_or_else(spike_proto::default_cert_path),
        probe: args.probe,
        probe_interval: Duration::from_millis(args.probe_interval_ms),
        probe_warmup: Duration::from_secs_f64(args.probe_warmup_secs),
        probe_scroll: args.probe_scroll,
        probe_scroll_pause: Duration::from_millis(args.probe_scroll_pause_ms),
        probe_drag: args.probe_drag,
        resize: args.resize,
        send_keys: args.send_keys,
        migrate_after: args.migrate_after_secs.map(Duration::from_secs_f64),
        dump: args.dump,
        stats_interval: Duration::from_secs(args.stats_secs),
        fast_path: !args.no_fast_path,
        congestion: args.congestion,
        ui: None,
        frames: frames.clone(),
    };

    if let Some(count) = args.reattach {
        let pause = Duration::from_millis(args.reattach_pause_ms);
        let linger = Duration::from_millis(args.reattach_linger_ms);
        return rt.block_on(net::measure_reattach(opts, count, pause, linger, args.cold));
    }
    if args.headless {
        return rt.block_on(net::run(opts, input, queued));
    }

    let event_loop = EventLoop::<net::UiEvent>::with_user_event().build()?;
    opts.ui = Some(event_loop.create_proxy());
    if let Some(secs) = args.exit_after_secs {
        let proxy = event_loop.create_proxy();
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64(secs)).await;
            let _ = proxy.send_event(net::UiEvent::Quit);
        });
    }
    // Connect first: finding and parsing the font takes ~200 ms, which would
    // otherwise delay the window.
    let net = rt.spawn(net::run(opts, input.clone(), queued));
    let glyphs = if args.predict { Some(echo::Glyphs::load(&args.predict_font)?) } else { None };
    let cursor = if args.blind_cursor == "text" { ui::CursorIcon::Text } else { ui::CursorIcon::Default };
    let mut scroll_modes = std::collections::HashMap::new();
    for spec in &args.scroll_mode {
        let (app, mode) = spec.split_once('=').ok_or_else(|| anyhow::anyhow!("--scroll-mode wants APP=MODE, got {spec}"))?;
        let mode = <predict::ScrollMode as clap::ValueEnum>::from_str(mode, true).map_err(anyhow::Error::msg)?;
        scroll_modes.insert(app.to_owned(), mode);
    }
    let mut ui = ui::Ui::new(input.clone(), args.blind_app_id, cursor, glyphs, scroll_modes, args.scroll_default, frames);
    event_loop.run_app(&mut ui)?;
    net.abort();
    if let Some(summary) = ui.prediction_summary() {
        tracing::info!("prediction: {summary}");
    }
    // Key presses, and scrolls that scrolled, from sending to the frame that showed them.
    tracing::info!("input latency: {}", input.latency_summary());
    tracing::info!("scroll latency: {}", input.scroll_latency_summary());
    Ok(())
}

fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let (w, h) = s.split_once('x').ok_or("expected WIDTHxHEIGHT")?;
    Ok((w.parse().map_err(|e| format!("{e}"))?, h.parse().map_err(|e| format!("{e}"))?))
}

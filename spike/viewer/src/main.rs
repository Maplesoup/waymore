//! Stage 0 spike viewer. THROWAWAY.
//!
//!     spike-viewer                          # windowed, localhost
//!     spike-viewer --headless --probe 100   # measure typing latency, no windows
//!     spike-viewer --reattach 20            # measure reattach to first full frame

mod net;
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
    /// Seconds to wait after the first window appears before probing (skips session startup).
    #[arg(long, default_value_t = 0.0)]
    probe_warmup_secs: f64,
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
    /// Seconds between stats lines.
    #[arg(long, default_value_t = 5)]
    stats_secs: u64,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    // One input queue: the UI and the probe both send through it.
    let (input, queued) = net::InputSender::new();
    let mut opts = net::Options {
        connect: args.connect,
        cert: args.cert.unwrap_or_else(spike_proto::default_cert_path),
        probe: args.probe,
        probe_interval: Duration::from_millis(args.probe_interval_ms),
        probe_warmup: Duration::from_secs_f64(args.probe_warmup_secs),
        dump: args.dump,
        stats_interval: Duration::from_secs(args.stats_secs),
        fast_path: !args.no_fast_path,
        congestion: args.congestion,
        ui: None,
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
    let net = rt.spawn(net::run(opts, input.clone(), queued));
    event_loop.run_app(&mut ui::Ui::new(input))?;
    net.abort();
    Ok(())
}

//! Unprivileged UDP delay/loss proxy for spike testing (no root, no netem).
//!
//!     spike-netsim --listen 127.0.0.1:4434 --upstream 127.0.0.1:4433 --rtt-ms 150 --loss-pct 1
//!
//! Point the viewer at --listen. Delay is split evenly between directions; loss
//! is random (not bursty), independent and configurable per direction. Each direction is a FIFO queue, so the
//! proxy never reorders packets. One client at a time. THROWAWAY.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use clap::Parser;
use tokio::{net::UdpSocket, sync::mpsc, time::Instant};

#[derive(Parser)]
struct Args {
    #[arg(long, default_value = "127.0.0.1:4434")]
    listen: SocketAddr,
    #[arg(long, default_value = "127.0.0.1:4433")]
    upstream: SocketAddr,
    /// Round-trip delay added, in milliseconds.
    #[arg(long, default_value_t = 0)]
    rtt_ms: u64,
    /// Extra random one-way delay of up to this many milliseconds (packets stay in order).
    #[arg(long, default_value_t = 0)]
    jitter_ms: u64,
    /// Packet loss per direction, in percent.
    #[arg(long, default_value_t = 0.0)]
    loss_pct: f64,
    /// Override loss for viewer -> host (input) only, in percent.
    #[arg(long)]
    loss_up_pct: Option<f64>,
    /// Override loss for host -> viewer (frames) only, in percent.
    #[arg(long)]
    loss_down_pct: Option<f64>,
}

/// Small xorshift RNG: good enough for loss and jitter, no dependency.
struct Rng(u64);
impl Rng {
    fn next_f64(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

struct Link {
    one_way: Duration,
    jitter_ms: u64,
    loss: f64,
    rng: Mutex<Rng>,
}

impl Link {
    /// Returns when a packet received now should be delivered, or None if it is dropped.
    fn deadline(&self) -> Option<Instant> {
        let mut rng = self.rng.lock().unwrap();
        if rng.next_f64() < self.loss {
            return None;
        }
        let jitter = Duration::from_secs_f64(rng.next_f64() * self.jitter_ms as f64 / 1000.0);
        Some(Instant::now() + self.one_way + jitter)
    }
}

/// A packet waiting in one direction's queue; `to` is None for the connected upstream socket.
type Queued = (Instant, Vec<u8>, Option<SocketAddr>);

/// Delivers queued packets in arrival order once each one's deadline passes.
fn spawn_queue(sock: Arc<UdpSocket>) -> mpsc::UnboundedSender<Queued> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Queued>();
    tokio::spawn(async move {
        while let Some((deadline, packet, to)) = rx.recv().await {
            tokio::time::sleep_until(deadline).await;
            let _ = match to {
                Some(to) => sock.send_to(&packet, to).await,
                None => sock.send(&packet).await,
            };
        }
    });
    tx
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let client_side = Arc::new(UdpSocket::bind(args.listen).await?);
    let upstream_side = Arc::new(UdpSocket::bind(if args.upstream.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" }).await?);
    upstream_side.connect(args.upstream).await?;
    let (loss_up, loss_down) = (args.loss_up_pct.unwrap_or(args.loss_pct), args.loss_down_pct.unwrap_or(args.loss_pct));
    let link = |loss_pct: f64, seed: u64| {
        Arc::new(Link {
            one_way: Duration::from_millis(args.rtt_ms) / 2,
            jitter_ms: args.jitter_ms,
            loss: loss_pct / 100.0,
            rng: Mutex::new(Rng(seed)),
        })
    };
    let (up, down) = (link(loss_up, 0x9e37_79b9_7f4a_7c15), link(loss_down, 0xd1b5_4a32_d192_ed03));
    let client: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
    eprintln!(
        "netsim: {} -> {} | rtt +{} ms | jitter <= {} ms | loss up {}% down {}%",
        args.listen, args.upstream, args.rtt_ms, args.jitter_ms, loss_up, loss_down
    );

    let to_client = spawn_queue(client_side.clone());
    let to_upstream = spawn_queue(upstream_side.clone());

    // Host -> viewer.
    {
        let client = client.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            while let Ok(n) = upstream_side.recv(&mut buf).await {
                let to = *client.lock().unwrap();
                if let (Some(deadline), Some(to)) = (down.deadline(), to) {
                    let _ = to_client.send((deadline, buf[..n].to_vec(), Some(to)));
                }
            }
        });
    }

    // Viewer -> host.
    let mut buf = vec![0u8; 65536];
    loop {
        let (n, from) = client_side.recv_from(&mut buf).await?;
        *client.lock().unwrap() = Some(from);
        if let Some(deadline) = up.deadline() {
            let _ = to_upstream.send((deadline, buf[..n].to_vec(), None));
        }
    }
}

//! Unprivileged UDP delay/loss proxy for spike testing (no root, no netem).
//!
//!     spike-netsim --listen 127.0.0.1:4434 --upstream 127.0.0.1:4433 --rtt-ms 150 --loss-pct 1
//!
//! Point the viewer at --listen. Delay is split evenly between directions; loss
//! is configurable per direction, independent by default or in bursts
//! (Gilbert-Elliott, `--burst-len`). An
//! optional rate limit models a bottleneck link with a drop-tail buffer. Each
//! direction is a FIFO queue, so the proxy never reorders packets. One client
//! at a time. THROWAWAY.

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
    /// Mean length of a loss burst, in packets. 1 means independent losses;
    /// above 1, a two-state (Gilbert-Elliott) model with the same mean loss rate.
    #[arg(long, default_value_t = 1.0)]
    burst_len: f64,
    /// Bottleneck bandwidth per direction in kbit/s (0 = unlimited).
    #[arg(long, default_value_t = 0)]
    rate_kbps: u64,
    /// Bottleneck buffer, as queueing delay in milliseconds; packets beyond it are dropped.
    #[arg(long, default_value_t = 50)]
    queue_ms: u64,
    /// After this many seconds, switch to a new upstream socket (new source
    /// port): to the host, the viewer's address changes mid-session, as with
    /// NAT rebinding or moving from Wi-Fi to mobile. Packets the host still
    /// sends to the old address are lost.
    #[arg(long)]
    rebind_after_secs: Option<f64>,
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
    burst_len: f64,
    rate_kbps: u64,
    queue: Duration,
    state: Mutex<LinkState>,
}

struct LinkState {
    rng: Rng,
    /// When the bottleneck finishes sending what is already queued.
    busy_until: Instant,
    /// Gilbert-Elliott: in the bad state every packet is lost.
    bad: bool,
}

impl Link {
    /// Returns when a packet of `len` bytes received now should be delivered,
    /// or None if it is dropped (random loss, or the bottleneck buffer is full).
    fn deadline(&self, len: usize) -> Option<Instant> {
        let mut state = self.state.lock().unwrap();
        let LinkState { rng, busy_until, bad } = &mut *state;
        if self.burst_len <= 1.0 {
            if rng.next_f64() < self.loss {
                return None;
            }
        } else {
            // Leave the bad state with probability 1/burst_len, so bursts average
            // burst_len packets; enter it at the rate that gives the mean loss.
            let leave = 1.0 / self.burst_len;
            let enter = self.loss * leave / (1.0 - self.loss).max(f64::EPSILON);
            *bad = if *bad { rng.next_f64() >= leave } else { rng.next_f64() < enter };
            if *bad {
                return None;
            }
        }
        let now = Instant::now();
        let mut departs = now;
        if self.rate_kbps > 0 {
            let start = (*busy_until).max(now);
            if start - now > self.queue {
                return None;
            }
            *busy_until = start + Duration::from_secs_f64(len as f64 * 8.0 / (self.rate_kbps as f64 * 1000.0));
            departs = *busy_until;
        }
        let jitter = Duration::from_secs_f64(rng.next_f64() * self.jitter_ms as f64 / 1000.0);
        Some(departs + self.one_way + jitter)
    }
}

/// A packet waiting in one direction's queue; `to` is None for the connected upstream socket.
type Queued = (Instant, Vec<u8>, Option<SocketAddr>);

/// Delivers queued packets in arrival order once each one's deadline passes.
fn spawn_queue(sock: Arc<UdpSocket>) -> mpsc::UnboundedSender<Queued> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Queued>();
    tokio::spawn(async move {
        // NETSIM_LAG=1: report once a second how late packets leave against their
        // deadline, to check the proxy itself isn't adding delay at high packet rates.
        let lag_debug = std::env::var_os("NETSIM_LAG").is_some();
        let (mut worst, mut count, mut since) = (Duration::ZERO, 0u64, Instant::now());
        while let Some((deadline, packet, to)) = rx.recv().await {
            tokio::time::sleep_until(deadline).await;
            let _ = match to {
                Some(to) => sock.send_to(&packet, to).await,
                None => sock.send(&packet).await,
            };
            if lag_debug {
                worst = worst.max(Instant::now() - deadline);
                count += 1;
                if since.elapsed() >= Duration::from_secs(1) {
                    eprintln!("netsim lag: {count} packets, worst {worst:?}, queued {}", rx.len());
                    (worst, count, since) = (Duration::ZERO, 0, Instant::now());
                }
            }
        }
    });
    tx
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    // Big kernel buffers, so the proxy itself doesn't drop bursts.
    let client_side = Arc::new(UdpSocket::from_std(spike_proto::udp_socket(args.listen)?)?);
    let upstream_bind = if args.upstream.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let upstream_side = Arc::new(UdpSocket::from_std(spike_proto::udp_socket(upstream_bind.parse()?)?)?);
    upstream_side.connect(args.upstream).await?;
    let (loss_up, loss_down) = (args.loss_up_pct.unwrap_or(args.loss_pct), args.loss_down_pct.unwrap_or(args.loss_pct));
    let link = |loss_pct: f64, seed: u64| {
        Arc::new(Link {
            one_way: Duration::from_millis(args.rtt_ms) / 2,
            jitter_ms: args.jitter_ms,
            loss: loss_pct / 100.0,
            rate_kbps: args.rate_kbps,
            queue: Duration::from_millis(args.queue_ms),
            burst_len: args.burst_len,
            state: Mutex::new(LinkState { rng: Rng(seed), busy_until: Instant::now(), bad: false }),
        })
    };
    let (up, down) = (link(loss_up, 0x9e37_79b9_7f4a_7c15), link(loss_down, 0xd1b5_4a32_d192_ed03));
    let client: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
    eprintln!(
        "netsim: {} -> {} | rtt +{} ms | jitter <= {} ms | loss up {}% down {}% (bursts of {} packets) | rate {} kbit/s, queue {} ms",
        args.listen, args.upstream, args.rtt_ms, args.jitter_ms, loss_up, loss_down, args.burst_len, args.rate_kbps, args.queue_ms
    );

    let to_client = spawn_queue(client_side.clone());

    // Host -> viewer, from whichever upstream socket is current (and, after a
    // rebind, still from the old one: the host keeps using it until it notices).
    let spawn_downstream = {
        let (client, down, to_client) = (client.clone(), down.clone(), to_client.clone());
        move |sock: Arc<UdpSocket>| {
        let (client, down, to_client) = (client.clone(), down.clone(), to_client.clone());
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            while let Ok(n) = sock.recv(&mut buf).await {
                let to = *client.lock().unwrap();
                if let (Some(deadline), Some(to)) = (down.deadline(n), to) {
                    let _ = to_client.send((deadline, buf[..n].to_vec(), Some(to)));
                }
            }
        });
        }
    };
    spawn_downstream(upstream_side.clone());
    let to_upstream = Arc::new(Mutex::new(spawn_queue(upstream_side)));
    if let Some(after) = args.rebind_after_secs {
        let (to_upstream, upstream, spawn_downstream) = (to_upstream.clone(), args.upstream, spawn_downstream.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64(after)).await;
            let bind = if upstream.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
            let sock = Arc::new(UdpSocket::from_std(spike_proto::udp_socket(bind.parse().unwrap()).unwrap()).unwrap());
            sock.connect(upstream).await.unwrap();
            eprintln!("netsim: rebound upstream to {:?}", sock.local_addr());
            spawn_downstream(sock.clone());
            *to_upstream.lock().unwrap() = spawn_queue(sock);
        });
    }

    // Viewer -> host.
    let mut buf = vec![0u8; 65536];
    loop {
        let (n, from) = client_side.recv_from(&mut buf).await?;
        *client.lock().unwrap() = Some(from);
        if let Some(deadline) = up.deadline(n) {
            let _ = to_upstream.lock().unwrap().send((deadline, buf[..n].to_vec(), None));
        }
    }
}

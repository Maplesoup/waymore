//! Can a viewer reach a host? A check run before attaching (`pw-viewer
//! --check`, and `hostrun --ssh` before it starts the viewer), saying what
//! stands in the way when it can't. Two probes at once:
//!
//! - **A version probe:** one 1,200-byte QUIC packet of a version no one
//!   speaks, from a connected UDP socket. A QUIC endpoint answers it with
//!   the versions it does speak (RFC 9000 §6), whoever it is: so the path
//!   carries UDP both ways and something speaks QUIC there. A connected
//!   socket also hears the machine's "port unreachable", which quinn's
//!   unconnected socket doesn't: the machine is there and nothing listens.
//! - **The handshake** a viewer makes, pinning the host's certificate,
//!   presenting no device (so nothing is paired or admitted), closed as soon
//!   as it completes: the host is the one meant, and its round trip.
//!
//! The handshake's own packets are padded to 1,200 bytes (QUIC's minimum
//! path size), and its flights from the host are bigger than the probe's
//! answer, so a probe answered and a handshake that never finishes means
//! big packets from the host are lost on the way (a VPN or tunnel with a
//! small MTU).

use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use crate::{SERVER_NAME, trust::Trust};

/// What a check found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reach {
    /// The host answered with the certificate expected.
    Reached { rtt: Duration },
    /// Nothing came back: UDP doesn't get there (a firewall, a router that
    /// forwards only some ports, a network that blocks UDP), or the machine
    /// is off or elsewhere.
    Silent,
    /// The machine said nothing listens on that port.
    NothingListening,
    /// QUIC answers there, but the handshake didn't finish: big packets
    /// from the host are lost on the way.
    Stalled,
    /// Something answered with another certificate: not the host meant.
    NotTheHost(String),
    /// The host answered and refused, or the handshake failed otherwise.
    Refused(String),
    /// The check couldn't start (no route, no socket).
    Failed(String),
}

impl Reach {
    pub fn reached(&self) -> bool {
        matches!(self, Reach::Reached { .. })
    }

    /// What it means and what to try, in a sentence or two.
    pub fn explain(&self, addr: SocketAddr) -> String {
        let (ip, port) = (addr.ip(), addr.port());
        match self {
            Reach::Reached { rtt } => format!("reached the host at {addr} over QUIC (round trip {:.1} ms)", rtt.as_secs_f64() * 1e3),
            Reach::Silent => format!(
                "nothing came back from {addr} over UDP: a firewall, a router forwarding only some ports (SSH's TCP but not UDP {port}), \
                 or a network blocking UDP is in the way, or {ip} isn't on. A private network such as Tailscale or WireGuard carries UDP"
            ),
            Reach::NothingListening => {
                format!("{ip} answered, but nothing listens on UDP port {port}: is the host running there, and on that port?")
            }
            Reach::Stalled => format!(
                "QUIC answers at {addr}, but the handshake didn't finish: big packets from there are lost on the way \
                 (a VPN or tunnel with a small MTU)"
            ),
            Reach::NotTheHost(why) => format!("something at {addr} answered, but it isn't the host meant ({why})"),
            Reach::Refused(why) => format!("the host at {addr} answered but the handshake failed: {why}"),
            Reach::Failed(why) => format!("couldn't check {addr}: {why}"),
        }
    }
}

/// What the version probe heard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Probe {
    Answered,
    NothingListening,
    Silent,
}

/// Checks `addr` within `wait`, trusting the host `trust` names.
pub async fn check(addr: SocketAddr, trust: &Trust, wait: Duration) -> Reach {
    let config = match crate::client::config(trust, None) {
        Ok(config) => config,
        Err(e) => return Reach::Failed(e.to_string()),
    };
    let bind: SocketAddr = if addr.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" }.parse().expect("a valid address");
    let endpoint = match crate::endpoint(bind, None) {
        Ok(endpoint) => endpoint,
        Err(e) => return Reach::Failed(e.to_string()),
    };
    let handshake = async {
        let start = Instant::now();
        let connecting = endpoint.connect_with(config, addr, SERVER_NAME).map_err(|e| Reach::Failed(e.to_string()))?;
        let conn = connecting.await.map_err(handshake_failed)?;
        let rtt = conn.rtt().min(start.elapsed());
        conn.close(0u32.into(), b"check");
        Ok::<_, Reach>(rtt)
    };
    let (handshake, probe) = (tokio::time::timeout(wait, handshake), probe(addr, wait));
    tokio::pin!(handshake, probe);
    // Done when the handshake is, or when the machine says nothing listens
    // (which quinn doesn't hear, so its handshake would wait it out).
    let mut heard = None;
    let found = loop {
        tokio::select! {
            done = &mut handshake => break match (done, heard) {
                (Ok(Ok(rtt)), _) => Reach::Reached { rtt },
                (Ok(Err(found)), _) => found,
                (Err(_), Some(Probe::Answered)) => Reach::Stalled,
                (Err(_), _) => Reach::Silent,
            },
            said = &mut probe, if heard.is_none() => match said {
                Ok(Probe::NothingListening) => break Reach::NothingListening,
                Ok(said) => heard = Some(said),
                Err(e) => break Reach::Failed(e.to_string()),
            },
        }
    };
    // Long enough for a close to leave.
    let _ = tokio::time::timeout(Duration::from_millis(200), endpoint.wait_idle()).await;
    found
}

/// A finished handshake's failure, as a finding.
fn handshake_failed(e: quinn::ConnectionError) -> Reach {
    match &e {
        quinn::ConnectionError::TransportError(t)
            if t.code == quinn::TransportErrorCode::crypto(0x2a) || t.reason.contains("certificate") =>
        {
            Reach::NotTheHost(e.to_string())
        }
        quinn::ConnectionError::TimedOut => Reach::Silent,
        _ => Reach::Refused(e.to_string()),
    }
}

/// A version no one speaks: RFC 9000 §15 reserves 0x?a?a?a?a for forcing
/// version negotiation.
const PROBE_VERSION: u32 = 0x1a2a_3a4a;

/// The probe: a long-header packet of [`PROBE_VERSION`] padded to 1,200
/// bytes (the least a server answers, RFC 9000 §14.1), with connection ids
/// of 8 bytes (the least an Initial carries).
fn probe_packet() -> [u8; 1200] {
    let mut packet = [0u8; 1200];
    packet[0] = 0xc0; // long header, fixed bit
    packet[1..5].copy_from_slice(&PROBE_VERSION.to_be_bytes());
    packet[5] = 8;
    packet[6..14].copy_from_slice(b"waymore?");
    packet[14] = 8;
    packet[15..23].copy_from_slice(b"checking");
    packet
}

/// Whether a connected UDP socket's error says the machine refused the
/// probe: ICMP port unreachable, which Linux reports as refused and
/// Windows as reset (WSAECONNRESET).
fn refused(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::ConnectionReset)
}

/// A version negotiation packet answering ours: long header, version 0,
/// our source id as its destination.
fn answers_probe(reply: &[u8]) -> bool {
    reply.len() >= 23
        && reply[0] & 0x80 != 0
        && reply[1..5] == [0, 0, 0, 0]
        && reply[5] == 8
        && &reply[6..14] == b"checking"
        && reply[14] == 8
        && &reply[15..23] == b"waymore?"
}

/// Sends the probe now and again (UDP loses packets) until `wait` passes or
/// something comes back.
async fn probe(addr: SocketAddr, wait: Duration) -> std::io::Result<Probe> {
    let bind: SocketAddr = if addr.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" }.parse().expect("a valid address");
    let socket = tokio::net::UdpSocket::bind(bind).await?;
    socket.connect(addr).await?;
    let packet = probe_packet();
    let deadline = tokio::time::Instant::now() + wait;
    let mut reply = [0u8; 1500];
    let mut every = tokio::time::interval(Duration::from_millis(250));
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return Ok(Probe::Silent),
            _ = every.tick() => match socket.send(&packet).await {
                Ok(_) => {}
                Err(e) if refused(&e) => return Ok(Probe::NothingListening),
                Err(e) => return Err(e),
            },
            got = socket.recv(&mut reply) => match got {
                Ok(n) if answers_probe(&reply[..n]) => return Ok(Probe::Answered),
                Ok(_) => {}
                Err(e) if refused(&e) => return Ok(Probe::NothingListening),
                Err(e) => return Err(e),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap()
    }

    /// A host's endpoint on loopback, accepting handshakes.
    fn host(key: &crate::trust::HostKey) -> quinn::Endpoint {
        let endpoint = crate::endpoint("127.0.0.1:0".parse().unwrap(), Some(crate::server::config(key).unwrap())).unwrap();
        let accepting = endpoint.clone();
        tokio::spawn(async move {
            while let Some(incoming) = accepting.accept().await {
                tokio::spawn(async move {
                    if let Ok(conn) = incoming.await {
                        conn.closed().await;
                    }
                });
            }
        });
        endpoint
    }

    #[test]
    fn the_host_meant_is_reached() {
        runtime().block_on(async {
            let key = crate::trust::HostKey::ephemeral().unwrap();
            let host = host(&key);
            let addr = host.local_addr().unwrap();
            let found = check(addr, &Trust::Cert(key.cert.to_vec()), Duration::from_secs(5)).await;
            assert!(found.reached(), "{found:?}");
            assert!(found.explain(addr).contains("reached the host"));
            let pinned = check(addr, &Trust::Fingerprint(key.fingerprint()), Duration::from_secs(5)).await;
            assert!(pinned.reached(), "by its fingerprint too: {pinned:?}");
        });
    }

    #[test]
    fn another_certificate_is_not_the_host() {
        runtime().block_on(async {
            let (key, other) = (crate::trust::HostKey::ephemeral().unwrap(), crate::trust::HostKey::ephemeral().unwrap());
            let host = host(&key);
            let found = check(host.local_addr().unwrap(), &Trust::Cert(other.cert.to_vec()), Duration::from_secs(5)).await;
            assert!(matches!(found, Reach::NotTheHost(_)), "{found:?}");
        });
    }

    #[test]
    fn a_closed_port_has_nothing_listening() {
        runtime().block_on(async {
            // A port just freed: the machine says nothing listens there.
            let addr = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
            let key = crate::trust::HostKey::ephemeral().unwrap();
            let found = check(addr, &Trust::Cert(key.cert.to_vec()), Duration::from_secs(5)).await;
            assert_eq!(found, Reach::NothingListening);
        });
    }

    #[test]
    fn a_port_that_never_answers_is_silent() {
        runtime().block_on(async {
            // Bound, so no "port unreachable", but never answering: as a
            // firewall dropping UDP looks.
            let sink = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let key = crate::trust::HostKey::ephemeral().unwrap();
            let found = check(sink.local_addr().unwrap(), &Trust::Cert(key.cert.to_vec()), Duration::from_millis(600)).await;
            assert_eq!(found, Reach::Silent);
        });
    }

    #[test]
    fn quic_answering_without_a_handshake_is_stalled() {
        runtime().block_on(async {
            // Answers the version probe, drops everything else: as a path
            // that loses the host's big handshake packets looks.
            let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let addr = socket.local_addr().unwrap();
            tokio::spawn(async move {
                let mut buf = [0u8; 1500];
                while let Ok((n, from)) = socket.recv_from(&mut buf).await {
                    if n >= 23 && buf[1..5] == PROBE_VERSION.to_be_bytes() {
                        let mut reply = Vec::from(&[0x80, 0, 0, 0, 0, 8][..]);
                        reply.extend_from_slice(&buf[15..23]);
                        reply.push(8);
                        reply.extend_from_slice(&buf[6..14]);
                        reply.extend_from_slice(&1u32.to_be_bytes());
                        let _ = socket.send_to(&reply, from).await;
                    }
                }
            });
            let key = crate::trust::HostKey::ephemeral().unwrap();
            let found = check(addr, &Trust::Cert(key.cert.to_vec()), Duration::from_millis(800)).await;
            assert_eq!(found, Reach::Stalled);
        });
    }

    #[test]
    fn quinn_answers_the_version_probe() {
        runtime().block_on(async {
            let key = crate::trust::HostKey::ephemeral().unwrap();
            let host = host(&key);
            assert_eq!(probe(host.local_addr().unwrap(), Duration::from_secs(5)).await.unwrap(), Probe::Answered);
        });
    }

    #[test]
    fn every_finding_says_what_it_means() {
        let addr: SocketAddr = "192.0.2.5:4433".parse().unwrap();
        for (found, says) in [
            (Reach::Silent, "Tailscale"),
            (Reach::NothingListening, "nothing listens on UDP port 4433"),
            (Reach::Stalled, "MTU"),
            (Reach::NotTheHost("x".into()), "isn't the host meant"),
            (Reach::Refused("x".into()), "handshake failed"),
            (Reach::Failed("x".into()), "couldn't check"),
        ] {
            assert!(!found.reached());
            assert!(found.explain(addr).contains(says), "{found:?}: {}", found.explain(addr));
        }
    }
}

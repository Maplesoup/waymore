//! The TLS handshake under attack, for fuzzing (Stage 2: "fuzz the auth
//! handshake"). A real device and the real host's handshake run in process
//! on quinn-proto's endpoints, through the configurations `client::config`
//! and `server::config` build, with every datagram between them passed,
//! dropped, corrupted, cut, repeated or replaced as the fuzzer's bytes say.
//!
//! What must hold, whatever the bytes: nothing panics, and if the host ends
//! up with a connection, the device key it reads from it is the one the
//! device presented (or none, if it presented none). The session decides
//! from that key (`pw_session`'s own fuzz target covers its side), so
//! tampering must never change it.
//!
//! cargo-fuzz runs [`tls_handshake`] from `fuzz/`; `tests/handshake_fuzz.rs`
//! runs it on stable over seeded scripts.

use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use bytes::BytesMut;
use quinn_proto::{Connection, ConnectionHandle, DatagramEvent, Endpoint, EndpointConfig, Event};

use crate::{device::DeviceCert, trust::HostKey};

/// The keys every run uses: the host's, and two devices (made once).
struct Keys {
    host: HostKey,
    device: DeviceCert,
    other: DeviceCert,
}

fn keys() -> &'static Keys {
    static KEYS: OnceLock<Keys> = OnceLock::new();
    KEYS.get_or_init(|| Keys {
        host: HostKey::ephemeral().expect("a host key"),
        device: DeviceCert::ephemeral().expect("a device certificate"),
        other: DeviceCert::ephemeral().expect("another device certificate"),
    })
}

/// How a run ended, from the host's side.
#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    /// The host's connection completed its handshake.
    pub connected: bool,
    /// The device key the host read from it, if any.
    pub key: Option<[u8; 32]>,
    /// The key the device presented, if any.
    pub presented: Option<[u8; 32]>,
    /// Datagrams dropped, corrupted, cut, repeated, replaced or misdirected.
    pub tampered: usize,
}

/// Steps (datagrams handled or timers fired) before a run gives up.
const MAX_STEPS: usize = 400;
/// Simulated time before a run gives up.
const MAX_TIME: Duration = Duration::from_secs(20);

/// The fuzz target: runs the handshake as `data` says and checks it.
pub fn tls_handshake(data: &[u8]) {
    let outcome = run(data);
    if outcome.connected {
        assert_eq!(outcome.key, outcome.presented, "the host read a device key other than the one presented");
    }
}

/// Runs a handshake: the first byte picks the device (its certificate, none,
/// or another's), each later byte what happens to the next datagram.
pub fn run(data: &[u8]) -> Outcome {
    let keys = keys();
    let (choice, mut script) = data.split_first().map_or((0, &[][..]), |(&c, rest)| (c, rest));
    let device = match choice % 3 {
        0 => Some(&keys.device),
        1 => None,
        _ => Some(&keys.other),
    };
    let presented = device.map(DeviceCert::key);
    let mut outcome = Outcome { connected: false, key: None, presented, tampered: 0 };
    let trust = crate::trust::Trust::Cert(keys.host.cert.to_vec());
    let (Ok(client_config), Ok(server_config)) = (crate::client::config(&trust, device), crate::server::config(&keys.host)) else {
        return outcome;
    };
    let (device_addr, host_addr): (SocketAddr, SocketAddr) = ("127.0.0.1:40000".parse().unwrap(), "127.0.0.1:4433".parse().unwrap());
    let start = Instant::now();
    let mut now = start;
    let mut device_end = Endpoint::new(Arc::new(EndpointConfig::default()), None, false, Some([1; 32]));
    let mut host_end = Endpoint::new(Arc::new(EndpointConfig::default()), Some(Arc::new(server_config)), false, Some([2; 32]));
    let Ok((device_handle, device_conn)) = device_end.connect(now, client_config, host_addr, crate::SERVER_NAME) else {
        return outcome;
    };
    let mut device_side = Some((device_handle, device_conn));
    let mut host_side: Option<(ConnectionHandle, Connection)> = None;
    // Datagrams in flight: to the host (true) or the device, and their bytes.
    let mut flight: VecDeque<(bool, Vec<u8>)> = VecDeque::new();
    let mut buf = Vec::new();
    let next = |script: &mut &[u8]| -> Option<u8> {
        let (&b, rest) = script.split_first()?;
        *script = rest;
        Some(b)
    };
    for _ in 0..MAX_STEPS {
        // Each side's datagrams, endpoint events and connection events.
        for (to_host, side, end) in [(true, &mut device_side, &mut device_end), (false, &mut host_side, &mut host_end)] {
            let Some((handle, conn)) = side.as_mut() else { continue };
            while let Some(t) = conn.poll_transmit(now, 1, &mut buf) {
                flight.push_back((to_host, buf[..t.size].to_vec()));
                buf.clear();
            }
            while let Some(e) = conn.poll_endpoint_events() {
                if let Some(back) = end.handle_event(*handle, e) {
                    conn.handle_event(back);
                }
            }
            while let Some(event) = conn.poll() {
                if !to_host && matches!(event, Event::Connected) {
                    outcome.connected = true;
                    outcome.key = crate::device::peer_key_of(conn.crypto_session());
                }
            }
            if conn.is_drained() {
                *side = None;
            }
        }
        if outcome.connected || (device_side.is_none() && host_side.is_none()) {
            break;
        }
        let Some((to_host, mut datagram)) = flight.pop_front() else {
            // Nothing in flight: the next timer.
            let due = [&mut device_side, &mut host_side].into_iter().flatten().filter_map(|(_, c)| c.poll_timeout()).min();
            match due {
                Some(t) if t.duration_since(start) < MAX_TIME => {
                    now = now.max(t);
                    for (_, c) in [&mut device_side, &mut host_side].into_iter().flatten() {
                        c.handle_timeout(now);
                    }
                    continue;
                }
                _ => break,
            }
        };
        // What happens to this datagram.
        let op = next(&mut script).map(|b| (b % 8, b / 8));
        if matches!(op, Some((1..=6, _))) {
            outcome.tampered += 1;
        }
        match op {
            Some((1, _)) => continue,
            Some((2, at)) if !datagram.is_empty() => {
                let i = (usize::from(at) * 7 + usize::from(next(&mut script).unwrap_or(0))) % datagram.len();
                datagram[i] ^= 1 << (at % 8);
            }
            Some((3, _)) => flight.push_back((to_host, datagram.clone())),
            Some((4, at)) => datagram.truncate(usize::from(at) * datagram.len() / 32),
            Some((5, n)) => {
                datagram = (0..usize::from(n) * 8).map(|_| next(&mut script).unwrap_or(0)).collect();
            }
            Some((6, _)) => flight.push_front((!to_host, datagram.clone())),
            _ => {}
        }
        let (end, from) = if to_host { (&mut host_end, device_addr) } else { (&mut device_end, host_addr) };
        let Some(event) = end.handle(now, from, None, None, BytesMut::from(&datagram[..]), &mut buf) else { continue };
        let side = if to_host { &mut host_side } else { &mut device_side };
        match event {
            DatagramEvent::NewConnection(incoming) if to_host && side.is_none() => match end.accept(incoming, now, &mut buf, None) {
                Ok(accepted) => *side = Some(accepted),
                Err(refused) => {
                    if let Some(t) = refused.response {
                        flight.push_back((!to_host, buf[..t.size].to_vec()));
                    }
                }
            },
            DatagramEvent::NewConnection(incoming) => end.ignore(incoming),
            DatagramEvent::ConnectionEvent(handle, event) => {
                if let Some((h, conn)) = side.as_mut()
                    && *h == handle
                {
                    conn.handle_event(event);
                }
            }
            DatagramEvent::Response(t) => flight.push_back((!to_host, buf[..t.size].to_vec())),
        }
        buf.clear();
    }
    outcome
}

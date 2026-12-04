//! Connection attempts per address: a token bucket each, so someone on the
//! network can't make the host do handshakes (and try pairing codes, which
//! the identity core voids after a few wrong ones anyway) as fast as they
//! can send packets. Loopback isn't limited: it's this machine. IPv6
//! addresses count by their /64, which one host can hand out freely.

use std::{
    collections::HashMap,
    net::IpAddr,
    time::{Duration, Instant},
};

/// Attempts an address may make at once, and how often it gets another.
pub const BURST: f64 = 20.0;
pub const REFILL: Duration = Duration::from_secs(1);
/// Addresses tracked at most (Bound: past it, the one heard from longest ago
/// is forgotten; a forgotten address starts again with a full bucket).
pub const ADDRESSES: usize = 4096;

#[derive(Default)]
pub struct Attempts {
    /// Bound: ADDRESSES.
    buckets: HashMap<IpAddr, (f64, Instant)>,
}

impl Attempts {
    /// Whether an attempt from `ip` at `now` may go ahead (and counts it).
    pub fn allow(&mut self, ip: IpAddr, now: Instant) -> bool {
        if ip.is_loopback() {
            return true;
        }
        let key = match ip {
            IpAddr::V6(v6) => {
                let s = v6.segments();
                IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
            v4 => v4,
        };
        if !self.buckets.contains_key(&key)
            && self.buckets.len() >= ADDRESSES
            && let Some(oldest) = self.buckets.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| *k)
        {
            self.buckets.remove(&oldest);
        }
        let (tokens, last) = self.buckets.entry(key).or_insert((BURST, now));
        let earned = now.saturating_duration_since(*last).as_secs_f64() / REFILL.as_secs_f64();
        *tokens = (*tokens + earned).min(BURST);
        *last = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_then_one_a_second() {
        let (mut a, t0) = (Attempts::default(), Instant::now());
        let ip: IpAddr = "192.0.2.7".parse().unwrap();
        assert_eq!((0..30).filter(|_| a.allow(ip, t0)).count(), BURST as usize);
        assert!(!a.allow(ip, t0 + Duration::from_millis(500)));
        assert!(a.allow(ip, t0 + Duration::from_millis(1500)));
        assert!(!a.allow(ip, t0 + Duration::from_millis(1600)));
        // Others aren't held back by it; after a quiet while it's full again.
        assert!(a.allow("192.0.2.8".parse().unwrap(), t0));
        assert_eq!((0..30).filter(|_| a.allow(ip, t0 + Duration::from_secs(60))).count(), BURST as usize);
    }

    #[test]
    fn loopback_is_never_held_back_and_ipv6_counts_by_its_64() {
        let (mut a, t0) = (Attempts::default(), Instant::now());
        assert!((0..1000).all(|_| a.allow("127.0.0.1".parse().unwrap(), t0) && a.allow("::1".parse().unwrap(), t0)));
        let allowed = (0..30u16).filter(|i| a.allow(IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 1, 0, 0, 0, *i)), t0)).count();
        assert_eq!(allowed, BURST as usize, "one /64's addresses share a bucket");
    }

    #[test]
    fn addresses_are_bounded() {
        let (mut a, t0) = (Attempts::default(), Instant::now());
        for i in 0..(ADDRESSES as u32 + 100) {
            let ip = IpAddr::V4(std::net::Ipv4Addr::from(0x0a00_0000 + i));
            assert!(a.allow(ip, t0 + Duration::from_micros(u64::from(i))));
        }
        assert_eq!(a.buckets.len(), ADDRESSES);
    }
}

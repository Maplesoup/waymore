//! What browsers need to speak VP over WebTransport
//! (docs/design/web-viewer.md): a short-lived certificate they can pin by its
//! hash, and a proof of the browser's device key in the CONNECT request,
//! since a browser can't present a client certificate.

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use quinn::rustls::{
    self,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};
use sha2::{Digest, Sha256};

use crate::{QuicError, trust::HostKey};

/// The CONNECT request's path for VP (the proof follows as a query).
pub const PATH: &str = "/vp";

/// What a browser signs, before the certificate hash and the time.
pub const CONTEXT: &[u8] = b"waymore web device v1\0";

/// How far a proof's time may be from the host's clock.
pub const MAX_SKEW: Duration = Duration::from_secs(120);

/// Signatures remembered against replay. At the limit the oldest is
/// forgotten: by then it's outside [`MAX_SKEW`] unless more than this many
/// proofs arrived within twice the skew, which the handshakes allowed per
/// address (`limit`) rule out from one address.
pub const REPLAY_MEMORY: usize = 1024;

/// Browsers pin only certificates valid at most 14 days.
const VALID_FOR: Duration = Duration::from_secs(13 * 24 * 3600);
/// Backdated a little, for clocks behind the host's.
const BACKDATE: Duration = Duration::from_secs(3600);
/// Issued again when fewer than this are left.
const REISSUE_WITHIN: Duration = Duration::from_secs(4 * 24 * 3600);

/// The certificate browsers are given now.
struct Issued {
    hash: [u8; 32],
    not_after: SystemTime,
    certified: Arc<CertifiedKey>,
}

/// The host's certificates by ALPN, the certificate for browsers kept
/// current, and the proofs browsers present.
pub struct Web {
    key: PrivatePkcs8KeyDer<'static>,
    host: Arc<CertifiedKey>,
    /// Where the current certificate's hash is written (hex), if anywhere.
    hash_path: Option<PathBuf>,
    state: Mutex<State>,
}

struct State {
    issued: Issued,
    /// The hash before the last reissue, still accepted in proofs.
    previous: Option<[u8; 32]>,
    /// Bound: [`REPLAY_MEMORY`] signatures, allocated up front; the oldest is
    /// forgotten at the limit.
    seen: VecDeque<[u8; 64]>,
}

impl std::fmt::Debug for Web {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Web").field("hash", &hex(&self.hash())).finish()
    }
}

fn certified(
    provider: &rustls::crypto::CryptoProvider,
    cert: CertificateDer<'static>,
    key: &PrivatePkcs8KeyDer<'static>,
) -> Result<Arc<CertifiedKey>, QuicError> {
    let key = provider.key_provider.load_private_key(key.clone_key().into())?;
    Ok(Arc::new(CertifiedKey::new(vec![cert], key)))
}

fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// A certificate for browsers from `key`, valid from a little before `now`
/// for [`VALID_FOR`] (ECDSA P-256, as the host's key is).
fn issue(key: &PrivatePkcs8KeyDer<'static>, now: SystemTime) -> Result<Issued, QuicError> {
    let bad = |e: rcgen::Error| QuicError::Certificate(e.to_string());
    let pair = rcgen::KeyPair::try_from(key).map_err(bad)?;
    let mut params = rcgen::CertificateParams::new(vec![crate::SERVER_NAME.to_string()]).map_err(bad)?;
    let at = |t: SystemTime| {
        let secs = t.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
        time::OffsetDateTime::from_unix_timestamp(secs).map_err(|e| QuicError::Certificate(e.to_string()))
    };
    let not_after = now + VALID_FOR;
    params.not_before = at(now - BACKDATE)?;
    params.not_after = at(not_after)?;
    let cert = params.self_signed(&pair).map_err(bad)?;
    let der = CertificateDer::from(cert.der().to_vec());
    let hash = Sha256::digest(&der).into();
    Ok(Issued { hash, not_after, certified: certified(&provider(), der, key)? })
}

impl Web {
    /// For `host`, writing the browsers' certificate's hash to `hash_path`.
    pub fn new(host: &HostKey, hash_path: Option<PathBuf>) -> Result<Arc<Web>, QuicError> {
        let key = host.key.clone_key();
        let issued = issue(&key, SystemTime::now())?;
        let host = certified(&provider(), host.cert.clone(), &key)?;
        let web =
            Web { key, host, hash_path, state: Mutex::new(State { issued, previous: None, seen: VecDeque::with_capacity(REPLAY_MEMORY) }) };
        web.write_hash();
        Ok(Arc::new(web))
    }

    /// The SHA-256 of the certificate browsers are given now.
    /// The hash browsers pin at `now` (reissuing the certificate first if
    /// it's due).
    pub fn hash_at(&self, now: SystemTime) -> [u8; 32] {
        self.current(now);
        self.hash()
    }

    pub fn hash(&self) -> [u8; 32] {
        self.state.lock().unwrap().issued.hash
    }

    fn write_hash(&self) {
        if let Some(path) = &self.hash_path
            && let Err(e) = std::fs::write(path, hex(&self.hash()))
        {
            tracing::warn!(error = %e, path = %path.display(), "can't write the browsers' certificate hash");
        }
    }

    /// The certificate for browsers, issued again first if it's near its end.
    fn current(&self, now: SystemTime) -> Arc<CertifiedKey> {
        let mut state = self.state.lock().unwrap();
        if state.issued.not_after.duration_since(now).unwrap_or_default() < REISSUE_WITHIN {
            match issue(&self.key, now) {
                Ok(issued) => {
                    state.previous = Some(state.issued.hash);
                    state.issued = issued;
                    drop(state);
                    self.write_hash();
                    tracing::info!("issued a new certificate for browsers");
                    return self.state.lock().unwrap().issued.certified.clone();
                }
                Err(e) => tracing::warn!(error = %e, "can't issue a new certificate for browsers"),
            }
        }
        state.issued.certified.clone()
    }

    /// The device key a CONNECT request's `path` proves, checked against the
    /// hashes served, the clock and the signatures already seen.
    pub fn admit(&self, path: &str, now: SystemTime) -> Result<[u8; 32], Refused> {
        let proof = Proof::parse(path)?;
        let now_ms = now.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        let mut state = self.state.lock().unwrap();
        let served = [Some(state.issued.hash), state.previous];
        let key = proof.verify(&served, now_ms)?;
        if state.seen.contains(&proof.signature) {
            return Err(Refused::Replayed);
        }
        if state.seen.len() == REPLAY_MEMORY {
            state.seen.pop_front();
        }
        state.seen.push_back(proof.signature);
        Ok(key)
    }
}

impl ResolvesServerCert for Web {
    /// Browsers (ALPN `h3`) get the short-lived certificate, native viewers
    /// the host's own.
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let browser = hello.alpn().is_some_and(|mut offered| offered.any(|p| p == crate::ALPN_H3));
        Some(if browser { self.current(SystemTime::now()) } else { self.host.clone() })
    }
}

/// Why a browser's proof was refused.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("not VP's path")]
    Path,
    #[error("no proof, or a malformed one")]
    Malformed,
    #[error("signed for a certificate this host doesn't serve")]
    Certificate,
    #[error("signed too far from the host's clock")]
    Time,
    #[error("the signature doesn't verify")]
    Signature,
    #[error("a proof already used")]
    Replayed,
}

/// A browser's proof, as its CONNECT request carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proof {
    /// An uncompressed P-256 point.
    pub public_key: [u8; 65],
    /// Milliseconds since the Unix epoch.
    pub time_ms: u64,
    /// ECDSA over SHA-256, r‖s.
    pub signature: [u8; 64],
}

impl Proof {
    /// From `/vp?k=…&t=…&s=…` (any order; nothing else in the query).
    pub fn parse(path: &str) -> Result<Proof, Refused> {
        let (route, query) = path.split_once('?').unwrap_or((path, ""));
        if route != PATH {
            return Err(Refused::Path);
        }
        let (mut key, mut time, mut sig) = (None, None, None);
        for pair in query.split('&') {
            match pair.split_once('=') {
                Some(("k", v)) => key = unhex::<65>(v),
                Some(("t", v)) => time = v.parse::<u64>().ok(),
                Some(("s", v)) => sig = unhex::<64>(v),
                _ => return Err(Refused::Malformed),
            }
        }
        match (key, time, sig) {
            (Some(public_key), Some(time_ms), Some(signature)) => Ok(Proof { public_key, time_ms, signature }),
            _ => Err(Refused::Malformed),
        }
    }

    /// What's signed, for the certificate hash `cert`.
    pub fn message(cert: &[u8; 32], time_ms: u64) -> Vec<u8> {
        [CONTEXT, cert, &time_ms.to_be_bytes()].concat()
    }

    /// The device key, if this proof is good for one of the hashes `served`
    /// at `now_ms` (replays aside).
    pub fn verify(&self, served: &[Option<[u8; 32]>], now_ms: u64) -> Result<[u8; 32], Refused> {
        if now_ms.abs_diff(self.time_ms) > MAX_SKEW.as_millis() as u64 {
            return Err(Refused::Time);
        }
        let key = ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_FIXED, &self.public_key);
        let mut signed_for_served = false;
        for cert in served.iter().flatten() {
            if key.verify(&Self::message(cert, self.time_ms), &self.signature).is_ok() {
                return Ok(device_key(&self.public_key));
            }
            signed_for_served = true;
        }
        // Nothing served verifies: a bad signature, or (indistinguishably)
        // one made for another certificate.
        Err(if signed_for_served { Refused::Signature } else { Refused::Certificate })
    }

    /// `/vp?k=…&t=…&s=…` for this proof.
    pub fn path(&self) -> String {
        format!("{PATH}?k={}&t={}&s={}", hex(&self.public_key), self.time_ms, hex(&self.signature))
    }
}

/// A browser device's key as the session knows it: the SHA-256 of its
/// public key (as [`crate::device::key_of`] is of a certificate).
pub fn device_key(public_key: &[u8; 65]) -> [u8; 32] {
    Sha256::digest(public_key).into()
}

/// A browser-style device for tests and native tools: a P-256 key that
/// signs proofs as the page does.
pub struct BrowserKey {
    pair: ring::signature::EcdsaKeyPair,
    public_key: [u8; 65],
}

impl BrowserKey {
    pub fn generate() -> Result<BrowserKey, QuicError> {
        let rng = ring::rand::SystemRandom::new();
        let alg = &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING;
        let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(alg, &rng).map_err(|e| QuicError::Certificate(e.to_string()))?;
        let pair =
            ring::signature::EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng).map_err(|e| QuicError::Certificate(e.to_string()))?;
        let public_key = ring::signature::KeyPair::public_key(&pair)
            .as_ref()
            .try_into()
            .map_err(|_| QuicError::Certificate("not a P-256 point".into()))?;
        Ok(BrowserKey { pair, public_key })
    }

    /// The device key the host will know it by.
    pub fn key(&self) -> [u8; 32] {
        device_key(&self.public_key)
    }

    /// A proof for the host certificate hash `cert` at `time_ms`.
    pub fn prove(&self, cert: &[u8; 32], time_ms: u64) -> Proof {
        let rng = ring::rand::SystemRandom::new();
        let sig = self.pair.sign(&rng, &Proof::message(cert, time_ms)).expect("P-256 signing doesn't fail");
        Proof { public_key: self.public_key, time_ms, signature: sig.as_ref().try_into().expect("fixed-size signatures are 64 bytes") }
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N || !text.is_ascii() {
        return None;
    }
    let mut out = [0; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000_000;

    #[test]
    fn a_proof_admits_its_key_once_and_only_for_a_served_certificate_at_the_right_time() {
        let host = HostKey::ephemeral().unwrap();
        let web = Web::new(&host, None).unwrap();
        let browser = BrowserKey::generate().unwrap();
        let now = SystemTime::UNIX_EPOCH + Duration::from_millis(NOW);
        let good = browser.prove(&web.hash(), NOW - 5_000).path();
        assert_eq!(web.admit(&good, now), Ok(browser.key()));
        assert_eq!(web.admit(&good, now), Err(Refused::Replayed));
        assert_eq!(web.admit(&browser.prove(&[7; 32], NOW).path(), now), Err(Refused::Signature), "another host's certificate");
        assert_eq!(web.admit(&browser.prove(&web.hash(), NOW - 121_000).path(), now), Err(Refused::Time));
        assert_eq!(web.admit(&browser.prove(&web.hash(), NOW + 121_000).path(), now), Err(Refused::Time));
        let mut forged = browser.prove(&web.hash(), NOW);
        forged.public_key = BrowserKey::generate().unwrap().public_key;
        assert_eq!(web.admit(&forged.path(), now), Err(Refused::Signature), "someone else's key on this signature");
        assert_eq!(web.admit("/other", now), Err(Refused::Path));
        assert_eq!(web.admit("/vp", now), Err(Refused::Malformed));
        assert_eq!(web.admit("/vp?k=00&t=1&s=00", now), Err(Refused::Malformed));
        assert_eq!(web.admit(&format!("{good}&x=1"), now), Err(Refused::Malformed));
    }

    #[test]
    fn the_replay_memory_is_bounded_and_forgets_the_oldest() {
        let host = HostKey::ephemeral().unwrap();
        let web = Web::new(&host, None).unwrap();
        let browser = BrowserKey::generate().unwrap();
        let now = SystemTime::UNIX_EPOCH + Duration::from_millis(NOW);
        let first = browser.prove(&web.hash(), NOW).path();
        web.admit(&first, now).unwrap();
        for i in 0..REPLAY_MEMORY as u64 {
            web.admit(&browser.prove(&web.hash(), NOW - i).path(), now).unwrap();
        }
        assert_eq!(web.state.lock().unwrap().seen.len(), REPLAY_MEMORY);
        assert_eq!(web.admit(&first, now), Ok(browser.key()), "forgotten at the limit (the clock bounds it then)");
    }

    #[test]
    fn browsers_certificate_is_short_lived_and_reissued_near_its_end_keeping_the_last_hash_good() {
        let host = HostKey::ephemeral().unwrap();
        let web = Web::new(&host, None).unwrap();
        let first = web.hash();
        let issued = web.current(SystemTime::now());
        let (_, cert) = x509_validity(issued.cert[0].as_ref());
        assert!(cert <= 14 * 24 * 3600, "valid {cert} s, more than browsers pin");
        assert_eq!(web.hash(), first, "not reissued while far from its end");
        web.current(SystemTime::now() + Duration::from_secs(10 * 24 * 3600));
        assert_ne!(web.hash(), first, "reissued within four days of its end");
        let browser = BrowserKey::generate().unwrap();
        let later = SystemTime::now() + Duration::from_secs(10 * 24 * 3600);
        let ms = later.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64;
        assert_eq!(web.admit(&browser.prove(&first, ms).path(), later), Ok(browser.key()), "the hash before the reissue still proves");
    }

    /// (not before, seconds valid) of a DER certificate: the two UTCTimes
    /// rcgen writes, found by their tag.
    fn x509_validity(der: &[u8]) -> (u64, u64) {
        let times: Vec<u64> = der
            .windows(15)
            .filter(|w| w[0] == 0x17 && w[1] == 13 && w[14] == b'Z')
            .map(|w| {
                let d = |i: usize| (w[2 + i] - b'0') as u64 * 10 + (w[3 + i] - b'0') as u64;
                let days = |y: u64, m: u64, day: u64| {
                    let (y, m) = if m <= 2 { (y - 1, m + 12) } else { (y, m) };
                    365 * y + y / 4 - y / 100 + y / 400 + (153 * (m - 3) + 2) / 5 + day
                };
                (days(2000 + d(0), d(2), d(4)) * 86400) + d(6) * 3600 + d(8) * 60 + d(10)
            })
            .collect();
        (times[0], times[1] - times[0])
    }
}

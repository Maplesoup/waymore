//! The host's own identity and how devices trust it. The host keeps one key
//! pair and certificate across restarts (in its state directory), so a
//! device that trusts it keeps trusting it. A device trusts a host either by
//! its certificate (the file the host writes for this machine's viewers) or
//! by the certificate's SHA-256 fingerprint, which `hostctl pair` shows for
//! typing on another machine, as SSH shows host keys. Viewers remember the
//! fingerprints they were given, by address (`known_hosts`).

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use quinn::rustls::{
    self, DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::WebPkiSupportedAlgorithms,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
};

use crate::{QuicError, SERVER_NAME, device::key_of};

/// The host's certificate and key.
pub struct HostKey {
    pub cert: CertificateDer<'static>,
    pub(crate) key: PrivatePkcs8KeyDer<'static>,
}

impl HostKey {
    /// The host's key in `dir` (`host.der`, `host.key`), made there if there
    /// is none yet (the directory private, the key readable only by the user).
    pub fn load_or_create(dir: &Path) -> Result<HostKey, QuicError> {
        let (cert_path, key_path) = (dir.join("host.der"), dir.join("host.key"));
        if let (Ok(cert), Ok(key)) = (std::fs::read(&cert_path), std::fs::read(&key_path)) {
            return Ok(HostKey { cert: CertificateDer::from(cert), key: PrivatePkcs8KeyDer::from(key) });
        }
        let made = Self::ephemeral()?;
        crate::device::private_dir(dir)?;
        crate::device::write_private(&key_path, made.key.secret_pkcs8_der())?;
        crate::device::write_private(&cert_path, &made.cert)?;
        Ok(made)
    }

    /// A key for this run only (in-process test hosts).
    pub fn ephemeral() -> Result<HostKey, QuicError> {
        let made = rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_string()]).map_err(|e| QuicError::Certificate(e.to_string()))?;
        Ok(HostKey {
            cert: CertificateDer::from(made.cert.der().to_vec()),
            key: PrivatePkcs8KeyDer::from(made.signing_key.serialize_der()),
        })
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        key_of(&self.cert)
    }
}

/// How a device knows the host it connects to is the one it means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trust {
    /// Exactly this certificate (DER).
    Cert(Vec<u8>),
    /// A certificate with this SHA-256.
    Fingerprint([u8; 32]),
}

/// A fingerprint as people read it: hex, in groups of four.
pub fn fingerprint_text(fingerprint: &[u8; 32]) -> String {
    let hex: String = fingerprint.iter().map(|b| format!("{b:02x}")).collect();
    hex.as_bytes().chunks(4).map(|c| std::str::from_utf8(c).expect("hex")).collect::<Vec<_>>().join("-")
}

/// A fingerprint as typed: 64 hex digits, with any dashes, colons or spaces.
pub fn parse_fingerprint(text: &str) -> Option<[u8; 32]> {
    let digits: Vec<u8> = text.bytes().filter(|b| !matches!(b, b'-' | b':' | b' ')).collect();
    if digits.len() != 64 {
        return None;
    }
    let mut out = [0; 32];
    for (i, pair) in digits.chunks(2).enumerate() {
        out[i] = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}

/// Accepts the host whose certificate has the fingerprint, once the
/// handshake proves it holds the certificate's key.
#[derive(Debug)]
pub(crate) struct Pinned {
    fingerprint: [u8; 32],
    algorithms: WebPkiSupportedAlgorithms,
}

impl Pinned {
    pub(crate) fn new(fingerprint: [u8; 32], provider: &rustls::crypto::CryptoProvider) -> Arc<Pinned> {
        Arc::new(Pinned { fingerprint, algorithms: provider.signature_verification_algorithms })
    }
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if key_of(end_entity) == self.fingerprint {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure))
        }
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        // QUIC is TLS 1.3 only.
        Err(rustls::Error::PeerIncompatible(rustls::PeerIncompatible::Tls12NotOffered))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// Hosts remembered at most (the oldest is forgotten past it).
pub const KNOWN_HOSTS: usize = 256;

/// Where a device remembers hosts' fingerprints: `hosts` in its directory
/// (`device::default_device_dir`), a line per host: address, fingerprint.
pub fn known_hosts_path(device_dir: &Path) -> PathBuf {
    device_dir.join("hosts")
}

/// The fingerprint remembered for the host at `addr`.
pub fn recall(path: &Path, addr: SocketAddr) -> Option<[u8; 32]> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().filter_map(|l| l.split_once(' ')).find(|(a, _)| a.parse() == Ok(addr)).and_then(|(_, f)| parse_fingerprint(f))
}

/// Remembers the host at `addr` by its fingerprint (replacing what was
/// remembered for that address).
pub fn remember(path: &Path, addr: SocketAddr, fingerprint: &[u8; 32]) -> Result<(), QuicError> {
    let old = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> =
        old.lines().filter(|l| l.split_once(' ').is_some_and(|(a, _)| a.parse() != Ok(addr))).map(str::to_string).collect();
    lines.push(format!("{addr} {}", fingerprint_text(fingerprint)));
    let skip = lines.len().saturating_sub(KNOWN_HOSTS);
    let text: String = lines[skip..].iter().map(|l| format!("{l}\n")).collect();
    if let Some(dir) = path.parent() {
        crate::device::private_dir(dir)?;
    }
    crate::device::write_private(path, text.as_bytes())
}

/// What a device trusts for the host at `addr`, in order: the certificate
/// file it was given; the fingerprint it was given (remembered in
/// `known_hosts` for next time); one remembered for `addr`; the certificate
/// this machine's host wrote (`default_cert_path`).
pub fn resolve(addr: SocketAddr, cert: Option<&Path>, fingerprint: Option<&str>, known_hosts: Option<&Path>) -> Result<Trust, QuicError> {
    let bad = |e: String| QuicError::Certificate(e);
    if let Some(path) = cert {
        return std::fs::read(path).map(Trust::Cert).map_err(|e| bad(format!("reading {}: {e}", path.display())));
    }
    if let Some(text) = fingerprint {
        let fingerprint = parse_fingerprint(text).ok_or_else(|| bad("a fingerprint is 64 hex digits".into()))?;
        if let Some(path) = known_hosts {
            remember(path, addr, &fingerprint)?;
        }
        return Ok(Trust::Fingerprint(fingerprint));
    }
    if let Some(fingerprint) = known_hosts.and_then(|p| recall(p, addr)) {
        return Ok(Trust::Fingerprint(fingerprint));
    }
    let path = crate::default_cert_path().ok_or_else(|| bad("no host certificate: pass --cert or --fingerprint".into()))?;
    std::fs::read(&path).map(Trust::Cert).map_err(|e| {
        bad(format!("reading {} ({e}); for a host on another machine, pass --fingerprint (hostctl pair shows it there)", path.display()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_read_back_however_they_are_typed() {
        let fp: [u8; 32] = std::array::from_fn(|i| (i * 7) as u8);
        let text = fingerprint_text(&fp);
        assert_eq!(text.len(), 64 + 15);
        assert_eq!(parse_fingerprint(&text), Some(fp));
        assert_eq!(parse_fingerprint(&text.replace('-', ":")), Some(fp));
        assert_eq!(parse_fingerprint(&text.replace('-', "")), Some(fp));
        assert_eq!(parse_fingerprint(&text[..60]), None);
        assert_eq!(parse_fingerprint(&text.replace('0', "g")), None);
    }

    #[test]
    fn the_host_key_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("pw-host-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = HostKey::load_or_create(&dir).unwrap();
        let again = HostKey::load_or_create(&dir).unwrap();
        assert_eq!(first.cert, again.cert);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir.join("host.key")).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_hosts_are_remembered_by_address_and_bounded() {
        let dir = std::env::temp_dir().join(format!("pw-known-hosts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = known_hosts_path(&dir);
        let (a, b): (SocketAddr, SocketAddr) = ("192.0.2.1:4433".parse().unwrap(), "[2001:db8::1]:4433".parse().unwrap());
        assert_eq!(recall(&path, a), None);
        remember(&path, a, &[1; 32]).unwrap();
        remember(&path, b, &[2; 32]).unwrap();
        remember(&path, a, &[3; 32]).unwrap();
        assert_eq!((recall(&path, a), recall(&path, b)), (Some([3; 32]), Some([2; 32])));
        for port in 0..KNOWN_HOSTS as u16 {
            remember(&path, SocketAddr::from(([198, 51, 100, 1], port)), &[4; 32]).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), KNOWN_HOSTS);
        assert_eq!(recall(&path, b), None, "the oldest is forgotten");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

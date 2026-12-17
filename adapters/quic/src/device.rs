//! Device identity on the wire (draft 14). Each viewer device has a key pair
//! and a self-signed certificate of its own, made on first use and kept in
//! its configuration directory. It presents the certificate in the TLS
//! handshake (client authentication), which proves it holds the key. The
//! host accepts any certificate a handshake proves, and the session decides
//! by its key (the certificate's SHA-256) whether the device is paired and
//! what it may do (`pw_identity`).
//!
//! The local proof: a random secret the host writes into the user's private
//! runtime directory. A device that reads it runs as the same user on this
//! machine.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use quinn::rustls::{
    self, DigitallySignedStruct, DistinguishedName, SignatureScheme,
    client::danger::HandshakeSignatureValid,
    crypto::WebPkiSupportedAlgorithms,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, UnixTime},
    server::danger::{ClientCertVerified, ClientCertVerifier},
};
use sha2::{Digest, Sha256};

use crate::QuicError;

/// A device's certificate and key.
pub struct DeviceCert {
    pub cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
}

impl DeviceCert {
    /// The device's key as the host knows it.
    pub fn key(&self) -> [u8; 32] {
        key_of(&self.cert)
    }

    pub(crate) fn chain_and_key(&self) -> (Vec<CertificateDer<'static>>, rustls::pki_types::PrivateKeyDer<'static>) {
        (vec![self.cert.clone()], self.key.clone_key().into())
    }

    /// The device's certificate in `dir` (`device.der`, `device.key`), made
    /// there if there is none yet (the directory private, the key readable
    /// only by the user).
    pub fn load_or_create(dir: &Path) -> Result<DeviceCert, QuicError> {
        let (cert_path, key_path) = (dir.join("device.der"), dir.join("device.key"));
        if let (Ok(cert), Ok(key)) = (std::fs::read(&cert_path), std::fs::read(&key_path)) {
            return Ok(DeviceCert { cert: CertificateDer::from(cert), key: PrivatePkcs8KeyDer::from(key) });
        }
        let made = Self::ephemeral()?;
        private_dir(dir)?;
        write_private(&key_path, made.key.secret_pkcs8_der())?;
        write_private(&cert_path, &made.cert)?;
        Ok(made)
    }

    /// A certificate for this run only (in-process tests and fuzzing).
    pub fn ephemeral() -> Result<DeviceCert, QuicError> {
        let made = rcgen::generate_simple_self_signed(vec!["device.post-wayland.invalid".to_string()])
            .map_err(|e| QuicError::Certificate(e.to_string()))?;
        let (cert, key) = (made.cert.der().to_vec(), made.signing_key.serialize_der());
        Ok(DeviceCert { cert: CertificateDer::from(cert), key: PrivatePkcs8KeyDer::from(key) })
    }
}

/// Where a device keeps its certificate: `$XDG_CONFIG_HOME/post-wayland`,
/// else `~/.config/post-wayland`; on Windows `%APPDATA%\post-wayland`.
pub fn default_device_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return Some(Path::new(&appdata).join("post-wayland"));
    }
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))
        .map(|d| d.join("post-wayland"))
}

/// Where the host writes the local proof: `$XDG_RUNTIME_DIR/post-wayland/local-proof`.
pub fn default_local_proof_path() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(|d| Path::new(&d).join("post-wayland").join("local-proof"))
}

/// Writes the local proof where same-user devices can read it (and nobody else).
pub fn write_local_proof(path: &Path, proof: &[u8]) -> Result<(), QuicError> {
    if let Some(dir) = path.parent() {
        private_dir(dir)?;
    }
    write_private(path, proof)
}

/// The local proof, if this user's host left one.
pub fn read_local_proof(path: &Path) -> Vec<u8> {
    std::fs::read(path).ok().filter(|p| p.len() <= 64).unwrap_or_default()
}

/// This user's host's local proof, to present to the host at `addr` only if
/// that's on this machine (a loopback address): another machine's host must
/// never learn it, or it could pair itself with this one's (crypto review
/// W2). Empty otherwise, or if there's none.
pub fn local_proof_for(addr: std::net::SocketAddr) -> Vec<u8> {
    proof_for(addr, default_local_proof_path().as_deref())
}

/// As [`local_proof_for`], the proof at `path`.
fn proof_for(addr: std::net::SocketAddr, path: Option<&Path>) -> Vec<u8> {
    match path {
        Some(path) if addr.ip().is_loopback() => read_local_proof(path),
        _ => Vec::new(),
    }
}

/// A certificate's key: its SHA-256.
pub fn key_of(cert: &[u8]) -> [u8; 32] {
    Sha256::digest(cert).into()
}

/// Makes `dir`, readable only by this user (on Windows, a directory in the
/// user's profile already is, by its inherited ACL).
pub(crate) fn private_dir(dir: &Path) -> Result<(), QuicError> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Writes `path`, readable only by this user (as [`private_dir`]).
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<(), QuicError> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(bytes)?;
    Ok(())
}

/// Accepts any client certificate the handshake proves the client holds the
/// key of (self-signed device certificates; nothing to chain to), and
/// clients without one: the session decides by the key.
#[derive(Debug)]
pub(crate) struct AnyDevice {
    algorithms: WebPkiSupportedAlgorithms,
}

impl AnyDevice {
    pub(crate) fn new(provider: &rustls::crypto::CryptoProvider) -> Arc<AnyDevice> {
        Arc::new(AnyDevice { algorithms: provider.signature_verification_algorithms })
    }
}

impl ClientCertVerifier for AnyDevice {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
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

/// The key of the certificate a connection's client presented, if any.
pub(crate) fn peer_key(conn: &quinn::Connection) -> Option<[u8; 32]> {
    key_in(conn.peer_identity()?)
}

/// The same, from a handshake's TLS session (in-process handshakes).
pub(crate) fn peer_key_of(session: &dyn quinn_proto::crypto::Session) -> Option<[u8; 32]> {
    key_in(session.peer_identity()?)
}

fn key_in(identity: Box<dyn std::any::Any>) -> Option<[u8; 32]> {
    let chain = identity.downcast::<Vec<CertificateDer<'static>>>().ok()?;
    chain.first().map(|leaf| key_of(leaf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_keeps_its_certificate() {
        let dir = std::env::temp_dir().join(format!("pw-device-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = DeviceCert::load_or_create(&dir).unwrap();
        let again = DeviceCert::load_or_create(&dir).unwrap();
        assert_eq!(first.key(), again.key(), "made once, then read back");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir.join("device.key")).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_local_proof_goes_only_to_hosts_on_this_machine() {
        let dir = std::env::temp_dir().join(format!("pw-proof-{}", std::process::id()));
        let path = dir.join("local-proof");
        write_local_proof(&path, &[7; 32]).unwrap();
        for here in ["127.0.0.1:4433", "[::1]:4433"] {
            assert_eq!(proof_for(here.parse().unwrap(), Some(&path)), [7; 32], "{here}");
        }
        for elsewhere in ["192.168.1.20:4433", "10.0.0.1:4433", "[2001:db8::1]:4433"] {
            assert!(proof_for(elsewhere.parse().unwrap(), Some(&path)).is_empty(), "{elsewhere} learnt it");
        }
        assert!(proof_for("127.0.0.1:4433".parse().unwrap(), None).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

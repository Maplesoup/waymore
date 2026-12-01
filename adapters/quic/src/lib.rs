//! VP over QUIC (quinn).
//!
//! The viewer opens one bidirectional stream and sends Hello on it; every
//! message except frames travels there. The host sends each window's frames
//! on a unidirectional stream of their own, so a big frame of one window never
//! holds up another window or the control messages.
//!
//! Security is a stand-in until Stage 2's device pairing: the host makes a
//! self-signed certificate per run and writes it where the viewer can pin it.

pub mod client;
pub mod server;

use std::{sync::Arc, time::Duration};

/// The name in the host's certificate, which the viewer checks.
pub const SERVER_NAME: &str = "host.post-wayland.invalid";

/// The default VP port.
pub const DEFAULT_PORT: u16 = 4433;

/// Where the host writes its certificate by default, and where a viewer on
/// the same machine looks for it: `$XDG_RUNTIME_DIR/post-wayland/host-cert.der`.
pub fn default_cert_path() -> Option<std::path::PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(|d| std::path::Path::new(&d).join("post-wayland").join("host-cert.der"))
}

#[derive(Debug, thiserror::Error)]
pub enum QuicError {
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("certificate: {0}")]
    Certificate(String),
    #[error("TLS: {0}")]
    Tls(#[from] quinn::rustls::Error),
    #[error("connecting: {0}")]
    Connect(#[from] quinn::ConnectError),
    #[error("connection: {0}")]
    Connection(#[from] quinn::ConnectionError),
}

/// Transport settings for both ends. Slice 1 keeps quinn's default congestion
/// control; the spike's BBR fix and frame-train pacing come in a later slice.
fn transport_config() -> quinn::TransportConfig {
    let mut t = quinn::TransportConfig::default();
    t.max_concurrent_uni_streams(4096u32.into())
        .keep_alive_interval(Some(Duration::from_secs(2)))
        .max_idle_timeout(Some(Duration::from_secs(10).try_into().expect("a valid idle timeout")))
        .stream_receive_window((32u32 << 20).into())
        .receive_window((128u32 << 20).into())
        .send_window(128 << 20);
    t
}

fn transport() -> Arc<quinn::TransportConfig> {
    Arc::new(transport_config())
}

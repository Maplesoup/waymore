//! The viewer's end: connects to a host and turns the connection into a pair
//! of channels for the viewer shell.

use std::{net::SocketAddr, sync::Arc};

use pw_proto::{Deframer, Message, vp};
use quinn::rustls::{RootCertStore, pki_types::CertificateDer};
use tokio::{io::AsyncReadExt, sync::mpsc};

use crate::{QuicError, SERVER_NAME};

/// A connected host: send viewer messages, receive host messages. The
/// receiver closes when the connection does.
pub struct HostConnection {
    pub outgoing: mpsc::UnboundedSender<vp::ViewerMessage>,
    pub incoming: mpsc::UnboundedReceiver<vp::HostMessage>,
    /// Unreliable datagrams (audio), as they arrive.
    pub datagrams: mpsc::UnboundedReceiver<vp::HostDatagram>,
}

/// Connects to the host at `addr`, trusting only the certificate `cert_der`
/// (the one the host wrote at startup).
pub async fn connect(addr: SocketAddr, cert_der: &[u8]) -> Result<HostConnection, QuicError> {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(cert_der.to_vec()))?;
    let mut config = quinn::ClientConfig::with_root_certificates(Arc::new(roots)).map_err(|e| QuicError::Certificate(e.to_string()))?;
    config.transport_config(crate::transport());
    let bind: SocketAddr = if addr.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" }.parse().expect("a valid address");
    let endpoint = quinn::Endpoint::client(bind)?;
    let conn = endpoint.connect_with(config, addr, SERVER_NAME)?.await?;
    let (mut control, recv) = conn.open_bi().await?;
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<vp::ViewerMessage>();
    let (in_tx, in_rx) = mpsc::unbounded_channel();

    // Writes; holds the endpoint so it lives as long as the connection.
    tokio::spawn(async move {
        let _endpoint = endpoint;
        let mut out = Vec::new();
        while let Some(msg) = out_rx.recv().await {
            out.clear();
            msg.encode_delimited_into(&mut out);
            if control.write_all(&out).await.is_err() {
                break;
            }
        }
        let _ = control.finish();
    });
    tokio::spawn(read_stream(recv, in_tx.clone()));
    let (dgram_tx, dgram_rx) = mpsc::unbounded_channel();
    let datagrams = conn.clone();
    tokio::spawn(async move {
        while let Ok(bytes) = datagrams.read_datagram().await {
            match vp::HostDatagram::decode(bytes) {
                Ok(d) => {
                    if dgram_tx.send(d).is_err() {
                        return;
                    }
                }
                Err(e) => tracing::debug!(error = %e, "host sent a bad datagram"),
            }
        }
    });
    // Each window's frames arrive on a stream the host opens.
    tokio::spawn(async move {
        while let Ok(stream) = conn.accept_uni().await {
            tokio::spawn(read_stream(stream, in_tx.clone()));
        }
    });
    Ok(HostConnection { outgoing: out_tx, incoming: in_rx, datagrams: dgram_rx })
}

async fn read_stream(mut recv: quinn::RecvStream, tx: mpsc::UnboundedSender<vp::HostMessage>) {
    let mut deframer = Deframer::for_message::<vp::HostMessage>();
    loop {
        match recv.read_buf(deframer.buffer(64 << 10)).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        loop {
            match deframer.next_message() {
                Ok(Some(bytes)) => match vp::HostMessage::decode(bytes) {
                    Ok(msg) => {
                        if tx.send(msg).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "host sent a bad message");
                        return;
                    }
                },
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(error = %e, "host sent a bad message");
                    return;
                }
            }
        }
    }
}

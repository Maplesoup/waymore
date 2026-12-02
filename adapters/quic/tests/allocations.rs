//! What quinn allocates per datagram, sent and received: two endpoints on
//! loopback in one current-thread runtime, so a per-thread counting
//! allocator sees all of it (quinn, quinn-proto, tokio).
//!
//!     cargo test --release -p pw-quic --test allocations -- --nocapture

// A counting allocator needs `unsafe impl GlobalAlloc`; it only forwards to the system allocator.
#![allow(unsafe_code)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    sync::Arc,
};

struct Counting;

thread_local! {
    static COUNTS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    static TRACE: Cell<bool> = const { Cell::new(false) };
}

fn count(size: usize) {
    let _ = COUNTS.try_with(|c| {
        let (n, b) = c.get();
        c.set((n + 1, b + size));
    });
    if TRACE.try_with(|t| t.replace(false)).unwrap_or(false) {
        let bt = std::backtrace::Backtrace::force_capture().to_string();
        let frames: Vec<&str> =
            bt.lines().filter(|l| !l.trim_start().starts_with("at ") && (l.contains("quinn") || l.contains("tokio"))).take(5).collect();
        eprintln!("ALLOC {size}: {}", frames.join(" | "));
        TRACE.with(|t| t.set(true));
    }
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn endpoints() -> (quinn::Endpoint, quinn::Endpoint, std::net::SocketAddr) {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert = quinn::rustls::pki_types::CertificateDer::from(certified.cert.der().to_vec());
    let key = quinn::rustls::pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
    let mut server_config = quinn::ServerConfig::with_single_cert(vec![cert.clone()], key.into()).unwrap();
    let mut transport = quinn::TransportConfig::default();
    transport.datagram_receive_buffer_size(Some(8 << 20));
    let transport = Arc::new(transport);
    server_config.transport_config(transport.clone());
    let server = quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr().unwrap();
    let mut roots = quinn::rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    let mut client_config = quinn::ClientConfig::with_root_certificates(Arc::new(roots)).unwrap();
    client_config.transport_config(transport);
    let mut client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    client.set_default_client_config(client_config);
    (server, client, addr)
}

#[test]
fn datagrams_through_quinn() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let (server, client, addr) = endpoints();
        let accept = tokio::spawn(async move { server.accept().await.unwrap().await.unwrap() });
        let conn = client.connect(addr, "localhost").unwrap().await.unwrap();
        let peer = accept.await.unwrap();
        let payload = bytes::Bytes::from(vec![7u8; 1100]);
        // Batches of 32 datagrams, sent then read; the first batches warm up.
        let batch = |n: usize| {
            let (conn, peer, payload) = (conn.clone(), peer.clone(), payload.clone());
            async move {
                for _ in 0..n {
                    conn.send_datagram(payload.clone()).unwrap();
                }
                for _ in 0..n {
                    let got = peer.read_datagram().await.unwrap();
                    assert_eq!(got.len(), 1100);
                }
            }
        };
        for _ in 0..20 {
            batch(32).await;
        }
        if std::env::var_os("PW_ALLOC_TRACE").is_some() {
            TRACE.with(|t| t.set(true));
            batch(32).await;
            TRACE.with(|t| t.set(false));
        }
        COUNTS.with(|c| c.set((0, 0)));
        let batches = 50;
        for _ in 0..batches {
            batch(32).await;
        }
        let (n, b) = COUNTS.with(Cell::get);
        let per = n as f64 / (batches * 32) as f64;
        println!("quinn: {per:.2} allocations, {:.0} bytes per datagram sent and received", b as f64 / (batches * 32) as f64);
        // Received datagrams are copied into reused chunks, and sent packets
        // tracked in a ring (patches/quinn, patches/quinn-proto): was 0.45.
        assert!(per < 0.02, "{per} allocations per datagram");
    });
}

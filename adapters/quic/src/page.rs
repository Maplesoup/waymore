//! The web viewer's page, served by the host itself over HTTPS on its
//! viewer port (TCP, beside QUIC on UDP), so a pairing link is just
//! `https://<host>:<port>/#code=…` (decided 2026-12-12,
//! `docs/design/web-viewer.md`, "Where the page comes from"). Nothing is
//! public and no third party serves the code that holds a session.
//!
//! - **Its certificate** is the host's own (long-lived, self-signed): a
//!   browser asks once whether to trust it. WebTransport still pins the
//!   short-lived certificate for browsers by its hash, which the page asks
//!   its own origin for (`/web-cert-hash`), so links outlive reissues.
//! - **What it serves**: the files of the page's directory as they were at
//!   start (at most [`MAX_FILES`], [`MAX_BYTES`] in all), by exact path, and
//!   the hash; to `GET` and `HEAD` only. Everything else is 404 or 405.
//! - **Headers**: a content security policy allowing only the page's own
//!   scripts and WebAssembly, its own origin to connect to (WebTransport
//!   included) and blob workers (its audio worklets); no referrer, no
//!   sniffing, no framing, revalidated on every load.
//! - **Limits**: [`MAX_CONNECTIONS`] at once (past them a new connection is
//!   closed), handshakes per address as QUIC's, [`HEADER_LIMIT`] bytes of
//!   request head, [`TIMEOUT`] to send one, [`MAX_REQUESTS`] per connection.

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use quinn::rustls;
use rustls::pki_types::{PrivateKeyDer, ServerName};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
};

use crate::{QuicError, trust::HostKey, web::Web};

/// The most files the page may have.
pub const MAX_FILES: usize = 64;
/// The most bytes the page's files may hold in all.
pub const MAX_BYTES: u64 = 64 << 20;
/// Connections served at once; past it a new one is closed.
pub const MAX_CONNECTIONS: usize = 64;
/// The most a request's head may be (request line and headers).
pub const HEADER_LIMIT: usize = 8 * 1024;
/// How long a client has to finish its handshake, or send a request's head.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// Requests on one connection before it's closed.
pub const MAX_REQUESTS: usize = 100;

/// What every response says about the page's content.
const POLICY: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval' blob:; worker-src 'self' blob:; \
                      connect-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; \
                      media-src 'self' blob:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// The page's files, read at start.
#[derive(Debug, Default)]
pub struct Page {
    /// Bound: MAX_FILES (loading more fails). By path below the page's
    /// directory, `/`-separated.
    files: BTreeMap<String, Vec<u8>>,
}

impl Page {
    /// The files under `dir` (hidden ones and links aside).
    pub fn load(dir: &Path) -> Result<Page, QuicError> {
        let mut page = Page::default();
        let mut total = 0;
        page.add(dir, "", &mut total)?;
        if !page.files.contains_key("index.html") {
            return Err(QuicError::Page(format!("{} has no index.html", dir.display())));
        }
        Ok(page)
    }

    fn add(&mut self, dir: &Path, prefix: &str, total: &mut u64) -> Result<(), QuicError> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
            if name.starts_with('.') {
                continue;
            }
            let kind = entry.file_type()?;
            let path = format!("{prefix}{name}");
            if kind.is_dir() {
                self.add(&entry.path(), &format!("{path}/"), total)?;
            } else if kind.is_file() {
                let body = std::fs::read(entry.path())?;
                *total += body.len() as u64;
                if self.files.len() >= MAX_FILES || *total > MAX_BYTES {
                    return Err(QuicError::Page(format!("the page is over {MAX_FILES} files or {MAX_BYTES} bytes")));
                }
                self.files.insert(path, body);
            }
        }
        Ok(())
    }

    /// The page's files' paths.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }
}

/// A request's method and path, from its head (up to the blank line).
/// None if it isn't HTTP/1.x.
fn parse(head: &[u8]) -> Option<(&str, &str)> {
    let line = head.split(|&b| b == b'\n').next()?;
    let line = std::str::from_utf8(line).ok()?.trim_end_matches('\r');
    let mut parts = line.split(' ');
    let (method, target, version) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return None;
    }
    // The query and fragment aren't the file's.
    let path = target.split(['?', '#']).next().unwrap_or(target);
    Some((method, path))
}

/// A response: its status, content type and body.
#[derive(Debug, PartialEq)]
struct Response<'a> {
    status: &'static str,
    kind: &'static str,
    body: std::borrow::Cow<'a, [u8]>,
    head_only: bool,
}

/// The answer to `method` on `path`, with the hash browsers pin now.
fn respond<'a>(page: &'a Page, hash: &[u8; 32], method: &str, path: &str) -> Response<'a> {
    let head_only = method == "HEAD";
    let text = |status, body: &'static str| Response { status, kind: "text/plain; charset=utf-8", body: body.as_bytes().into(), head_only };
    if method != "GET" && !head_only {
        return text("405 Method Not Allowed", "only GET\n");
    }
    if path == "/web-cert-hash" {
        let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        return Response { status: "200 OK", kind: "text/plain; charset=utf-8", body: hex.into_bytes().into(), head_only };
    }
    let name = if path == "/" { "index.html" } else { &path[1..] };
    match page.files.get(name) {
        Some(body) => Response { status: "200 OK", kind: content_type(name), body: body.as_slice().into(), head_only },
        None => text("404 Not Found", "not found\n"),
    }
}

fn content_type(name: &str) -> &'static str {
    match name.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        _ => "application/octet-stream",
    }
}

/// The response's bytes before its body.
fn head(r: &Response, keep_alive: bool) -> String {
    format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\n\
         Content-Security-Policy: {POLICY}\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
         Cross-Origin-Opener-Policy: same-origin\r\nX-Frame-Options: DENY\r\nConnection: {}\r\n\r\n",
        r.status,
        r.kind,
        r.body.len(),
        if keep_alive { "keep-alive" } else { "close" }
    )
}

/// Serving the page on `addr` (TCP) with `host`'s certificate.
pub struct Serving<F> {
    pub local_addr: SocketAddr,
    /// The accept loop, to spawn.
    pub accept: F,
}

/// Serves `page` on `addr` over HTTPS with `host`'s certificate, and the
/// hash `web` has browsers pin.
pub async fn serve(
    addr: SocketAddr,
    host: &HostKey,
    web: Arc<Web>,
    page: Page,
) -> Result<Serving<impl Future<Output = ()> + use<>>, QuicError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![host.cert.clone()], PrivateKeyDer::Pkcs8(host.key.clone_key()))?;
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = TcpListener::bind(addr).await?;
    let local_addr = listener.local_addr()?;
    let page = Arc::new(page);
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let attempts = Arc::new(Mutex::new(crate::limit::Attempts::default()));
    let accept = async move {
        loop {
            let Ok((stream, from)) = listener.accept().await else { continue };
            let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
            if !attempts.lock().unwrap().allow(from.ip(), Instant::now()) {
                continue;
            }
            let (acceptor, page, web) = (acceptor.clone(), page.clone(), web.clone());
            tokio::spawn(async move {
                let _slot = slot;
                if let Err(e) = connection(acceptor, stream, &page, &web).await {
                    tracing::debug!(%from, error = %e, "the page's connection ended");
                }
            });
        }
    };
    Ok(Serving { local_addr, accept })
}

async fn connection(acceptor: tokio_rustls::TlsAcceptor, stream: TcpStream, page: &Page, web: &Web) -> std::io::Result<()> {
    let _ = stream.set_nodelay(true);
    let mut tls = tokio::time::timeout(TIMEOUT, acceptor.accept(stream)).await??;
    let mut buf = vec![0; HEADER_LIMIT];
    let mut filled = 0;
    for served in 1..=MAX_REQUESTS {
        // A request's head, within the limit and the time.
        let end = loop {
            if let Some(i) = buf[..filled].windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            if filled == buf.len() {
                return Ok(());
            }
            match tokio::time::timeout(TIMEOUT, tls.read(&mut buf[filled..])).await?? {
                0 => return Ok(()),
                n => filled += n,
            }
        };
        let response = match parse(&buf[..end]) {
            Some((method, path)) => respond(page, &web.hash_at(SystemTime::now()), method, path),
            None => return Ok(()),
        };
        let keep_alive = served < MAX_REQUESTS && keeps_alive(&buf[..end]);
        tls.write_all(head(&response, keep_alive).as_bytes()).await?;
        if !response.head_only {
            tls.write_all(&response.body).await?;
        }
        tls.flush().await?;
        // A request's body isn't wanted (GET and HEAD have none): what's
        // after its head is the next request's.
        if !keep_alive {
            break;
        }
        buf.copy_within(end..filled, 0);
        filled -= end;
    }
    tls.shutdown().await
}

/// Whether the client keeps the connection for another request: HTTP/1.1
/// unless it says `Connection: close`, HTTP/1.0 only if it says keep-alive.
fn keeps_alive(head: &[u8]) -> bool {
    let head = String::from_utf8_lossy(head).to_ascii_lowercase();
    let says =
        |token: &str| head.split("\r\n").filter_map(|l| l.strip_prefix("connection:")).any(|v| v.split(',').any(|t| t.trim() == token));
    if head.split("\r\n").next().is_some_and(|l| l.ends_with("http/1.0")) { says("keep-alive") } else { !says("close") }
}

/// What [`get`] got: the status line's code, the headers (lowercased
/// names) and the body.
#[derive(Debug)]
pub struct Got {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Got {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

/// `GET path` from the page at `addr`, trusting only the host whose
/// certificate has `fingerprint` (as native viewers pin it); one request,
/// then the connection closed. For checks and tests.
pub async fn get(addr: SocketAddr, fingerprint: [u8; 32], path: &str) -> Result<Got, QuicError> {
    let provider = rustls::crypto::ring::default_provider();
    let verifier = crate::trust::Pinned::new(fingerprint, &provider);
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(tls));
    let stream = TcpStream::connect(addr).await?;
    let name = ServerName::try_from(crate::SERVER_NAME).map_err(|e| QuicError::Page(e.to_string()))?;
    let mut tls = connector.connect(name, stream).await?;
    tls.write_all(format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes()).await?;
    let mut response = Vec::new();
    // The server may close without TLS's close_notify after Connection: close.
    let _ = tls.read_to_end(&mut response).await;
    let end = response.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| QuicError::Page("no response head".into()))?;
    let head = String::from_utf8_lossy(&response[..end]);
    let mut lines = head.split("\r\n");
    let status = lines.next().and_then(|l| l.split(' ').nth(1)).and_then(|c| c.parse().ok()).unwrap_or(0);
    let headers = lines.filter_map(|l| l.split_once(':')).map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    Ok(Got { status, headers, body: response[end + 4..].to_vec() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> Page {
        let mut page = Page::default();
        page.files.insert("index.html".into(), b"<!doctype html>".to_vec());
        page.files.insert("snippets/x/speaker.js".into(), b"//".to_vec());
        page.files.insert("viewer_bg.wasm".into(), vec![0, 0x61, 0x73, 0x6d]);
        page
    }

    #[test]
    fn requests_are_parsed_from_their_line() {
        assert_eq!(parse(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"), Some(("GET", "/")));
        assert_eq!(parse(b"HEAD /main.js?v=2 HTTP/1.0\r\n\r\n"), Some(("HEAD", "/main.js")));
        assert_eq!(parse(b"GET /#code=x HTTP/1.1\r\n\r\n"), Some(("GET", "/")));
        for bad in [&b"GET / HTTP/2\r\n\r\n"[..], b"GET http://evil/ HTTP/1.1\r\n\r\n", b"GET  / HTTP/1.1\r\n\r\n", b"\xff\r\n\r\n", b""] {
            assert_eq!(parse(bad), None, "{:?}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn only_the_pages_own_files_are_served_by_exact_path() {
        let (page, hash) = (page(), [0xab; 32]);
        let got = |path| respond(&page, &hash, "GET", path);
        assert_eq!(got("/").body.as_ref(), b"<!doctype html>");
        assert_eq!(got("/").kind, "text/html; charset=utf-8");
        assert_eq!(got("/viewer_bg.wasm").kind, "application/wasm", "WebAssembly compiles streaming only with its type");
        assert_eq!(got("/snippets/x/speaker.js").kind, "text/javascript; charset=utf-8");
        assert_eq!(got("/web-cert-hash").body.as_ref(), "ab".repeat(32).as_bytes());
        for missing in ["/index.htm", "/../index.html", "//index.html", "/snippets/x/../x/speaker.js", "/snippets", "/%2e%2e/etc/passwd"] {
            assert_eq!(got(missing).status, "404 Not Found", "{missing}");
        }
        assert_eq!(respond(&page, &hash, "POST", "/").status, "405 Method Not Allowed");
        let head = respond(&page, &hash, "HEAD", "/");
        assert!(head.head_only && head.body.len() == 15, "HEAD: the length, not the body");
    }

    #[test]
    fn connections_close_when_the_client_says_so() {
        assert!(keeps_alive(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"));
        assert!(!keeps_alive(b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n"));
        assert!(!keeps_alive(b"GET / HTTP/1.1\r\nconnection: Upgrade, Close\r\n\r\n"));
        assert!(!keeps_alive(b"GET / HTTP/1.0\r\n\r\n"));
        assert!(keeps_alive(b"GET / HTTP/1.0\r\nConnection: keep-alive\r\n\r\n"));
    }

    #[test]
    fn every_response_carries_the_policy() {
        let page = page();
        let r = respond(&page, &[0; 32], "GET", "/nothing");
        let head = head(&r, true);
        assert!(head.starts_with("HTTP/1.1 404 Not Found\r\n"));
        for header in ["Content-Security-Policy: default-src 'none'; ", "X-Content-Type-Options: nosniff", "Referrer-Policy: no-referrer"] {
            assert!(head.contains(header), "{header}: {head}");
        }
        assert!(head.contains("Content-Length: 10\r\n") && head.ends_with("Connection: keep-alive\r\n\r\n"));
    }

    #[test]
    fn a_page_has_an_index_and_stays_within_its_limits() {
        let dir = std::env::temp_dir().join(format!("pwpage{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("snippets/a")).unwrap();
        std::fs::write(dir.join("main.js"), "//").unwrap();
        assert!(Page::load(&dir).is_err(), "no index.html");
        std::fs::write(dir.join("index.html"), "<!doctype html>").unwrap();
        std::fs::write(dir.join("snippets/a/b.js"), "//").unwrap();
        std::fs::write(dir.join(".hidden"), "secret").unwrap();
        let page = Page::load(&dir).unwrap();
        assert_eq!(page.paths().collect::<Vec<_>>(), ["index.html", "main.js", "snippets/a/b.js"]);
        for i in 0..MAX_FILES {
            std::fs::write(dir.join(format!("f{i}.js")), "//").unwrap();
        }
        assert!(Page::load(&dir).is_err(), "too many files");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

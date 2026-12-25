//! An in-process mock HTTP server for the SDK's wire clients (test-only).
//!
//! Replays the real wire — statuses, headers, `ApiError` JSON with the stable `error.*` codes
//! straight from the server's upload handlers — over a real TCP socket, because the SDK's
//! clients are genuine `reqwest` clients rather than an injectable transport. Shared by the
//! [`upload`](crate::upload) client's recovery-matrix tests and the [`push`](crate::push)
//! bundle tests so there is one mock, not one per module.

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::upload::{StaticToken, UploadClient, UploadTransport};

/// 2100-01-01, in Unix seconds: when a session no test may refresh expires.
pub(crate) const FAR_FUTURE_UNIX: i64 = 4_102_444_800;

/// 2020-01-01, in Unix seconds: when a session every test must refresh expired.
pub(crate) const LONG_PAST_UNIX: i64 = 1_577_836_800;

#[derive(Debug, Clone)]
pub(crate) struct MockRequest {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) query: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl MockRequest {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MockResponse {
    pub(crate) status: u16,
    pub(crate) reason: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
    /// How long the server waits, having read the request, before it answers.
    pub(crate) delay: std::time::Duration,
    /// The server reads the request and then never answers, holding the connection open.
    pub(crate) hold: bool,
    /// Send only this much of the declared body, then close the connection.
    pub(crate) cut: Option<usize>,
}

impl MockResponse {
    pub(crate) fn new(status: u16, reason: &str) -> Self {
        Self {
            status,
            reason: reason.to_string(),
            headers: Vec::new(),
            body: Vec::new(),
            delay: std::time::Duration::ZERO,
            hold: false,
            cut: None,
        }
    }
    /// Declare the whole body and close the connection after its first `bytes`: a transfer that
    /// dies in the middle.
    #[cfg(feature = "ffi")]
    pub(crate) fn cut_after(mut self, bytes: usize) -> Self {
        self.cut = Some(bytes);
        self
    }
    /// Answer only after `delay` — a server slow to write and `fsync`, not a link that stalled.
    pub(crate) fn after(mut self, delay: std::time::Duration) -> Self {
        self.delay = delay;
        self
    }
    /// Read the request, then say nothing and keep the connection open: a black-holed request
    /// only the client's own bounds can end.
    pub(crate) fn hold_open() -> Self {
        let mut response = MockResponse::new(0, "");
        response.hold = true;
        response
    }
    pub(crate) fn header(mut self, k: &str, v: impl Into<String>) -> Self {
        self.headers.push((k.to_string(), v.into()));
        self
    }
    /// `bytes` as they are, for a body that is not text.
    pub(crate) fn raw_body(mut self, bytes: Vec<u8>) -> Self {
        self.body = bytes;
        self
    }
    pub(crate) fn json_body(mut self, body: impl Into<String>) -> Self {
        self.headers
            .push(("Content-Type".into(), "application/json".into()));
        self.body = body.into().into_bytes();
        self
    }
    /// No answer at all: the server reads the request, then closes the connection, which the
    /// client sees as a transport failure (a mid-transfer reset).
    pub(crate) fn drop_connection() -> Self {
        MockResponse::new(0, "")
    }
    /// An `ApiError` rejection carrying the stable `error.*` code — the exact wire
    /// the server's `UploadError::write` produces.
    pub(crate) fn api_error(status: u16, reason: &str, code: &str, message: &str) -> Self {
        MockResponse::new(status, reason)
            .json_body(format!(r#"{{"error":{message:?},"code":{code:?}}}"#))
    }
}

/// A dropped mock server aborts its accept loop **and every connection it spawned**.
///
/// The second half is the part that is easy to get wrong and was. Aborting only
/// the accept loop leaves detached per-connection tasks running with their sockets open, which
/// `nextest` reports as a leaked test — but only under a loaded parallel run, so it does not
/// reproduce when anyone investigates it directly. Connections therefore live in a `JoinSet` owned
/// by the accept task: aborting that task drops the set, and dropping a `JoinSet` aborts everything
/// in it.
pub(crate) struct MockServer {
    addr: SocketAddr,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockServer {
    pub(crate) async fn start<F>(handler: F) -> Self
    where
        F: Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
    {
        // Tests build bare `reqwest::Client`s against the mock, which need the process crypto
        // provider the SDK's own builders install (`net::ensure_crypto_provider`).
        crate::net::ensure_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        crate::net::negotiation::forget_addr(listener.local_addr().unwrap());
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                // Reap finished connections so a long test does not accumulate handles. This is
                // bookkeeping only — the abort-on-drop above is what bounds their lifetime.
                while connections.try_join_next().is_some() {}
                let handler = handler.clone();
                connections.spawn(async move {
                    handle_conn(stream, handler).await;
                });
            }
        });
        MockServer { addr, handle }
    }

    pub(crate) fn base_url(&self) -> String {
        let addr = self.addr;
        format!("http://{addr}")
    }

    pub(crate) fn client(&self) -> UploadClient {
        let transport = UploadTransport::with_static_token(
            reqwest::Client::new(),
            self.base_url(),
            StaticToken("test-token".into()),
        );
        UploadClient::new(transport)
    }
}

/// `der` as a PEM certificate.
pub(crate) fn pem(der: &[u8]) -> Vec<u8> {
    use base64::Engine as _;

    let body = base64::engine::general_purpose::STANDARD.encode(der);
    format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n").into_bytes()
}

/// TLS for `https://localhost` under a certificate no public root vouches for, and that
/// certificate as the PEM a user adds ([`crate::net::trust::trust_ca`]).
pub(crate) fn tls_acceptor() -> (tokio_rustls::TlsAcceptor, Vec<u8>) {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        // The library's own defaults, as a proxy in front of a Capsule server runs them.
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![certified.cert.der().clone()],
        rustls::pki_types::PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into()),
    )
    .unwrap();
    (
        tokio_rustls::TlsAcceptor::from(Arc::new(config)),
        pem(certified.cert.der()),
    )
}

/// A TLS proxy in front of a [`MockServer`], at an `https` origin whose private CA the process
/// trusts for it alone.
pub(crate) struct TlsFront {
    pub(crate) origin: String,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for TlsFront {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl TlsFront {
    /// Stand in front of `server`. A connection `answers` says no to is accepted and never spoken
    /// to, so its handshake cannot finish and no byte of its request ever leaves the client.
    pub(crate) async fn start(
        server: &MockServer,
        answers: impl Fn() -> bool + Send + 'static,
    ) -> Self {
        let (acceptor, ca) = tls_acceptor();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("https://localhost:{port}");
        crate::net::trust::trust_ca(&origin, &ca).unwrap();
        let upstream = server.addr;
        let handle = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                if !answers() {
                    connections.spawn(async move {
                        // Held until the client gives up on it.
                        let _ = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
                    });
                    continue;
                }
                let acceptor = acceptor.clone();
                connections.spawn(async move {
                    let Ok(mut tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let mut server = tokio::net::TcpStream::connect(upstream).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut tls, &mut server).await;
                });
            }
        });
        Self { origin, handle }
    }
}

/// One row of `GET /v1/assets/{id}/receipts` holding `cbor`: the signed bytes a client reads, and
/// the contract's other required members, which it does not trust.
pub(crate) fn receipt_row(seq: impl std::fmt::Display, cbor: &[u8]) -> String {
    use base64::Engine as _;
    let receipt = base64::engine::general_purpose::STANDARD.encode(cbor);
    format!(
        r#"{{"receipt_seq":{seq},"server_id":"s","server_key_id":"k","upload_id":"u","blob_role":"original","ciphertext_hash":"h","size":1,"received_at":"2026-07-10T00:00:00Z","receipt_cbor":"{receipt}"}}"#
    )
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn handle_conn<F>(mut stream: tokio::net::TcpStream, handler: Arc<F>)
where
    F: Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
{
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];

    // Read until the end of the header block.
    let header_end = loop {
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos;
        }
        match stream.read(&mut tmp).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let raw_path = parts.next().unwrap_or_default();
    let (path, query) = raw_path.split_once('?').unwrap_or((raw_path, ""));
    let (path, query) = (path.to_string(), query.to_string());

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().to_string();
            let v = v.trim().to_string();
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.parse().unwrap_or(0);
            }
            headers.push((k, v));
        }
    }

    // Read the declared body.
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut tmp).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&tmp[..n]),
        }
    }
    body.truncate(content_length);

    let is_head = method.eq_ignore_ascii_case("HEAD");
    let req = MockRequest {
        method,
        path,
        query,
        headers,
        body,
    };
    let resp = handler(&req);
    if resp.hold {
        // Ended only by the client closing it, or the server's drop aborting this task.
        let _ = stream.read(&mut tmp).await;
        return;
    }
    if !resp.delay.is_zero() {
        tokio::time::sleep(resp.delay).await;
    }
    if resp.status == 0 {
        // [`MockResponse::drop_connection`]: close without a byte of response.
        return;
    }

    let mut out = format!("HTTP/1.1 {} {}\r\n", resp.status, resp.reason).into_bytes();
    for (k, v) in &resp.headers {
        out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
    }
    let body_len = if is_head { 0 } else { resp.body.len() };
    out.extend_from_slice(
        format!("Content-Length: {body_len}\r\nConnection: close\r\n\r\n").as_bytes(),
    );
    if !is_head {
        out.extend_from_slice(&resp.body[..resp.cut.unwrap_or(body_len).min(body_len)]);
    }
    let _ = stream.write_all(&out).await;
    let _ = stream.flush().await;
}

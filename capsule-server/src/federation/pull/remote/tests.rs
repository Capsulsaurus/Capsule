use std::sync::Mutex;

use super::*;
use crate::federation::pull::signer::Ed25519RequestSigner;
use crate::federation::scheme::{REQUEST_SIGNATURE_HEADER, RequestClaim, RequestSignature};
use crate::store::SystemClock;

/// What the scripted peer answers: a status, headers and a body.
#[derive(Debug, Clone)]
struct Canned {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    /// A `Content-Length` to declare, which need not match `body`: none is sent when `None`.
    declared_length: Option<u64>,
}

impl Canned {
    fn json(status: u16, body: &serde_json::Value) -> Self {
        Self {
            status,
            content_type: if status < 300 {
                "application/json"
            } else {
                "application/problem+json"
            },
            body: body.to_string().into_bytes(),
            declared_length: None,
        }
    }
}

/// A peer that answers every request with one canned response and records what it was asked.
#[derive(Debug)]
struct Scripted {
    answer: Canned,
    /// Each request's head; no canned answer depends on a request body.
    seen: Mutex<Vec<http::request::Parts>>,
}

impl Scripted {
    fn new(answer: Canned) -> Arc<Self> {
        Arc::new(Self {
            answer,
            seen: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<(String, String, Option<String>, Option<String>)> {
        self.seen
            .lock()
            .expect("unpoisoned")
            .iter()
            .map(|request| {
                let header = |name: &str| {
                    request
                        .headers
                        .get(name)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned)
                };
                (
                    request.method.to_string(),
                    request.uri.to_string(),
                    header("authorization"),
                    header(REQUEST_SIGNATURE_HEADER),
                )
            })
            .collect()
    }
}

impl rest::HttpBackend for Scripted {
    fn execute(&self, request: http::Request<rest::HttpBody>) -> rest::ExecuteFuture<'_> {
        let (head, _body) = request.into_parts();
        self.seen.lock().expect("unpoisoned").push(head);
        let answer = self.answer.clone();
        Box::pin(async move {
            let mut response = http::Response::new(rest::HttpBody::from(answer.body));
            *response.status_mut() =
                reqwest::StatusCode::from_u16(answer.status).expect("a status");
            response.headers_mut().insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static(answer.content_type),
            );
            if let Some(length) = answer.declared_length {
                response.headers_mut().insert(
                    reqwest::header::CONTENT_LENGTH,
                    reqwest::header::HeaderValue::from(length),
                );
            }
            Ok(response)
        })
    }
}

fn signer() -> Arc<Ed25519RequestSigner> {
    let random = ring::rand::SystemRandom::new();
    let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&random).expect("a key");
    Arc::new(Ed25519RequestSigner::from_pkcs8(pkcs8.as_ref()).expect("it reads"))
}

fn client_over(peer: &Arc<Scripted>, signer: Arc<Ed25519RequestSigner>) -> PeerClient {
    let origin = origin_of(&PeerId::new("home.test")).expect("an origin");
    PeerClient::new(peer.clone(), origin, signer, Arc::new(SystemClock))
}

const TOKEN: &str = "a.capability.token";

fn album() -> AlbumId {
    AlbumId::new("0190a5b0-0000-7000-8000-000000000001")
}

fn page() -> serde_json::Value {
    serde_json::json!({ "entries": [], "next_cursor": "c1", "has_more": false })
}

fn problem(status: u16, code: &str) -> serde_json::Value {
    serde_json::json!({ "type": "about:blank", "title": "refused", "status": status, "code": code })
}

#[test]
fn the_origin_is_https_on_the_peer() {
    assert_eq!(
        origin_of(&PeerId::new("Home.Test."))
            .expect("an origin")
            .as_str(),
        "https://home.test/"
    );
}

#[tokio::test]
async fn a_page_is_fetched_signed_and_presented() {
    let peer = Scripted::new(Canned::json(200, &page()));
    let signer = signer();
    let client = client_over(&peer, signer.clone());

    let fetched = client
        .sync_page(TOKEN, &album(), Some("c0"), 50, 1024)
        .await
        .expect("a page");
    assert_eq!(fetched.next_cursor, "c1");

    let requests = peer.requests();
    assert_eq!(requests.len(), 1);
    let (method, url, authorization, signature) = &requests[0];
    assert_eq!(method, "GET");
    let url = Url::parse(url).expect("a URL");
    assert_eq!(url.host_str(), Some("home.test"));
    assert_eq!(url.path(), "/v1/sync");
    let query: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(
        query.get("album_id").map(String::as_str),
        Some(album().as_str())
    );
    assert_eq!(query.get("cursor").map(String::as_str), Some("c0"));
    assert_eq!(query.get("page_size").map(String::as_str), Some("50"));
    assert_eq!(authorization.as_deref(), Some("Bearer a.capability.token"));

    let parsed = RequestSignature::parse(signature.as_deref().expect("signed")).expect("parses");
    let claim = RequestClaim::new("GET", "/v1/sync", TOKEN, parsed.signed_at, &parsed.nonce);
    parsed
        .verify(&claim, &signer.public_key())
        .expect("the issuer's verifier admits it");
}

#[tokio::test]
async fn an_empty_cursor_is_sent_as_none() {
    let peer = Scripted::new(Canned::json(200, &page()));
    let client = client_over(&peer, signer());
    client
        .sync_page(TOKEN, &album(), Some(""), 10, 1024)
        .await
        .expect("a page");
    let url = Url::parse(&peer.requests()[0].1).expect("a URL");
    assert!(!url.query_pairs().any(|(key, _)| key == "cursor"));
}

#[tokio::test]
async fn a_body_past_the_bound_is_malformed() {
    let peer = Scripted::new(Canned::json(200, &page()));
    let client = client_over(&peer, signer());
    let error = client
        .sync_page(TOKEN, &album(), None, 10, 8)
        .await
        .expect_err("over the bound");
    assert!(
        matches!(&error, RemoteError::Malformed(detail) if detail.contains("larger than the 8 bytes")),
        "{error:?}"
    );
}

/// A body whose declared length is past the bound is refused before a byte of it is read: the
/// two bytes that follow would pass the streamed bound, so only the declaration can refuse it.
#[tokio::test]
async fn a_declared_length_past_the_bound_is_malformed_unread() {
    let peer = Scripted::new(Canned {
        status: 200,
        content_type: "application/json",
        body: b"{}".to_vec(),
        declared_length: Some(4096),
    });
    let client = client_over(&peer, signer());
    let error = client
        .sync_page(TOKEN, &album(), None, 10, 8)
        .await
        .expect_err("declared over the bound");
    assert!(
        matches!(&error, RemoteError::Malformed(detail) if detail.contains("larger than the 8 bytes")),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_body_that_does_not_decode_is_malformed() {
    let peer = Scripted::new(Canned::json(200, &serde_json::json!({ "entries": "no" })));
    let client = client_over(&peer, signer());
    let error = client
        .sync_page(TOKEN, &album(), None, 10, 1024)
        .await
        .expect_err("undecodable");
    assert!(matches!(error, RemoteError::Malformed(_)), "{error:?}");
}

#[tokio::test]
async fn a_redirect_is_malformed_and_never_followed() {
    let peer = Scripted::new(Canned {
        status: 302,
        content_type: "text/plain",
        body: Vec::new(),
        declared_length: None,
    });
    let client = client_over(&peer, signer());
    let error = client
        .sync_page(TOKEN, &album(), None, 10, 1024)
        .await
        .expect_err("a redirect");
    assert!(matches!(error, RemoteError::Malformed(_)), "{error:?}");
    assert_eq!(peer.requests().len(), 1, "one request, nothing followed");
}

#[tokio::test]
async fn a_declared_refusal_carries_its_code() {
    let peer = Scripted::new(Canned::json(
        403,
        &problem(403, "error.federation.capability_revoked"),
    ));
    let client = client_over(&peer, signer());
    let error = client
        .sync_page(TOKEN, &album(), None, 10, 4096)
        .await
        .expect_err("refused");
    assert_eq!(
        error,
        RemoteError::Refused {
            status: 403,
            code: Some("error.federation.capability_revoked".into()),
        }
    );
}

#[tokio::test]
async fn a_server_failure_is_unreachable() {
    for status in [500, 503] {
        let peer = Scripted::new(Canned::json(status, &problem(status, "error.internal")));
        let client = client_over(&peer, signer());
        let error = client
            .sync_page(TOKEN, &album(), None, 10, 4096)
            .await
            .expect_err("failed");
        assert!(
            matches!(error, RemoteError::Unreachable(_)),
            "{status}: {error:?}"
        );
    }
}

#[tokio::test]
async fn a_blob_is_fetched_by_its_signed_path() {
    let hash = "ab".repeat(32);
    let peer = Scripted::new(Canned {
        status: 200,
        content_type: "application/octet-stream",
        body: b"ciphertext".to_vec(),
        declared_length: None,
    });
    let signer = signer();
    let client = client_over(&peer, signer.clone());
    let bytes = client.blob(TOKEN, &hash, 64).await.expect("bytes");
    assert_eq!(bytes, b"ciphertext");

    // A bounded range, one byte past the bound so that an oversized blob is still refused.
    let range = peer.seen.lock().expect("unpoisoned")[0].headers["range"].clone();
    assert_eq!(range, "bytes=0-64");

    let (method, url, _, signature) = &peer.requests()[0];
    assert_eq!(method, "GET");
    assert_eq!(
        Url::parse(url).expect("a URL").path(),
        format!("/v1/blob/{hash}")
    );
    let parsed = RequestSignature::parse(signature.as_deref().expect("signed")).expect("parses");
    let claim = RequestClaim::new(
        "GET",
        &format!("/v1/blob/{hash}"),
        TOKEN,
        parsed.signed_at,
        &parsed.nonce,
    );
    parsed
        .verify(&claim, &signer.public_key())
        .expect("verifies");
}

#[tokio::test]
async fn a_blob_address_that_is_not_hex_never_reaches_the_wire() {
    let peer = Scripted::new(Canned::json(200, &page()));
    let client = client_over(&peer, signer());
    for hash in [
        "../../etc/passwd",
        &"AB".repeat(32),
        "ab",
        &format!("{}?x=1", "a".repeat(60)),
    ] {
        let error = client.blob(TOKEN, hash, 64).await.expect_err("refused");
        assert!(
            matches!(error, RemoteError::Malformed(_)),
            "{hash}: {error:?}"
        );
    }
    assert!(peer.requests().is_empty(), "nothing was sent");
}

#[tokio::test]
async fn a_blob_past_the_bound_is_malformed() {
    let peer = Scripted::new(Canned {
        status: 200,
        content_type: "application/octet-stream",
        body: vec![0; 65],
        declared_length: None,
    });
    let client = client_over(&peer, signer());
    let error = client
        .blob(TOKEN, &"ab".repeat(32), 64)
        .await
        .expect_err("over");
    assert!(matches!(error, RemoteError::Malformed(_)), "{error:?}");
}

#[tokio::test]
async fn a_refresh_is_signed_over_its_own_path() {
    let peer = Scripted::new(Canned::json(
        200,
        &serde_json::json!({
            "token": "successor",
            "jti": "j2",
            "expires_at": "2026-11-03T00:00:00Z",
            "not_after": "2026-12-01T00:00:00Z",
            "replayed": false,
        }),
    ));
    let signer = signer();
    let client = client_over(&peer, signer.clone());
    let refreshed = client.refresh(TOKEN, 4096).await.expect("refreshed");
    assert_eq!(refreshed.token, "successor");

    let (method, url, authorization, signature) = &peer.requests()[0];
    assert_eq!(method, "POST");
    assert_eq!(
        Url::parse(url).expect("a URL").path(),
        "/v1/federation/capabilities/refresh"
    );
    assert_eq!(authorization.as_deref(), Some("Bearer a.capability.token"));
    let parsed = RequestSignature::parse(signature.as_deref().expect("signed")).expect("parses");
    let claim = RequestClaim::new(
        "POST",
        "/v1/federation/capabilities/refresh",
        TOKEN,
        parsed.signed_at,
        &parsed.nonce,
    );
    parsed
        .verify(&claim, &signer.public_key())
        .expect("verifies");
}

#[tokio::test]
async fn a_refresh_refused_as_early_data_is_a_refusal_not_malformed() {
    let code = capsule_i18n::error_codes::REQUEST_TOO_EARLY;
    let peer = Scripted::new(Canned::json(425, &problem(425, code)));
    let client = client_over(&peer, signer());
    let error = client.refresh(TOKEN, 4096).await.expect_err("refused");
    assert_eq!(
        error,
        RemoteError::Refused {
            status: 425,
            code: Some(code.into()),
        }
    );
}

#[tokio::test]
async fn a_request_off_the_origin_is_never_executed() {
    let peer = Scripted::new(Canned::json(200, &page()));
    let transport = PeerTransport::new(
        peer.clone(),
        origin_of(&PeerId::new("home.test")).expect("an origin"),
    );
    transport.arm(1024);
    for url in [
        "https://elsewhere.test/v1/sync",
        "http://home.test/v1/sync",
        "https://home.test:8443/v1/sync",
    ] {
        let request = http::Request::get(url)
            .body(rest::HttpBody::empty())
            .expect("a request");
        let response = rest::HttpBackend::execute(&transport, request)
            .await
            .expect("answered locally");
        assert_eq!(response.status().as_u16(), VIOLATION_STATUS);
        assert_eq!(
            transport.take_violation(),
            Some(Violation::OffOrigin {
                url: url.to_owned()
            })
        );
    }
    assert!(peer.requests().is_empty());
}

/// A client over the production egress stack, pinned to `https://127.0.0.1:{port}/`.
fn egress_client_to(port: u16) -> PeerClient {
    let origin = Url::parse(&format!("https://127.0.0.1:{port}/")).expect("an origin");
    let http = egress_client(&[]).expect("a rustls client");
    PeerClient::new(
        Arc::new(rest::ReqwestBackend::new(http)),
        origin,
        signer(),
        Arc::new(SystemClock),
    )
}

#[tokio::test]
async fn a_refused_connection_is_unreachable() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback binds");
    let port = listener.local_addr().expect("a bound address").port();
    drop(listener);
    let error = egress_client_to(port)
        .sync_page(TOKEN, &album(), None, 10, 4096)
        .await
        .expect_err("nothing listens");
    assert!(matches!(error, RemoteError::Unreachable(_)), "{error:?}");
}

/// A TLS front on loopback presenting a self-signed leaf for `127.0.0.1` that no root trusts.
///
/// It serves one connection, and its task answers the handshake's outcome on the front's side:
/// `None` when a handshake completed.
async fn untrusted_front() -> (u16, tokio::task::JoinHandle<Option<String>>) {
    let (acceptor, _) = self_signed_acceptor();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback binds");
    let port = listener.local_addr().expect("a bound address").port();
    let front = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.ok()?;
        acceptor
            .accept(stream)
            .await
            .err()
            .map(|error| error.to_string())
    });
    (port, front)
}

/// A TLS acceptor presenting a fresh self-signed leaf for `127.0.0.1`, and that leaf's DER.
fn self_signed_acceptor() -> (tokio_rustls::TlsAcceptor, Vec<u8>) {
    let key = rcgen::KeyPair::generate().expect("a key");
    let leaf = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()])
        .expect("params")
        .self_signed(&key)
        .expect("a self-signed leaf");
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("protocol versions")
    .with_no_client_auth()
    .with_single_cert(
        vec![leaf.der().clone()],
        rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
    )
    .expect("a server config");
    (
        tokio_rustls::TlsAcceptor::from(Arc::new(config)),
        leaf.der().to_vec(),
    )
}

#[tokio::test]
async fn an_untrusted_certificate_is_unreachable_and_never_accepted() {
    let (port, front) = untrusted_front().await;
    let error = egress_client_to(port)
        .sync_page(TOKEN, &album(), None, 10, 4096)
        .await
        .expect_err("the certificate does not verify");
    let RemoteError::Unreachable(reason) = &error else {
        panic!("not unreachable: {error:?}");
    };
    // The verifier's own reason survives into what is logged and kept.
    assert!(
        reason.to_lowercase().contains("certificate"),
        "no TLS reason in {reason}"
    );
    // The front's side of the handshake failed too: no request was carried over it.
    let refused = front.await.expect("the front ran");
    assert!(refused.is_some(), "the front completed a handshake");
}

/// A reqwest failure that is not a connect failure is the peer's malformed answer, not an
/// unreachable peer: a front the client trusts completes the handshake and then speaks
/// something that is not HTTP. Reading every request-class failure as unreachable would turn
/// this into `Unreachable`, and the peer's error budget would never be charged for it.
#[tokio::test]
async fn an_unparseable_answer_over_a_trusted_handshake_is_malformed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (acceptor, der) = self_signed_acceptor();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback binds");
    let port = listener.local_addr().expect("a bound address").port();
    let front = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("a connection");
        let mut tls = acceptor.accept(stream).await.expect("a trusted handshake");
        let mut request = [0_u8; 1024];
        let _ = tls.read(&mut request).await;
        tls.write_all(b"this is not http\r\n\r\n")
            .await
            .expect("the garbage is written");
        let _ = tls.shutdown().await;
    });
    // Trusted as production's egress client trusts a peer: only the roots it is handed, here
    // the front's own certificate, and never the host's store.
    let http = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .tls_certs_only([reqwest::Certificate::from_der(&der).expect("a certificate")])
        .build()
        .expect("a rustls client");
    let origin = Url::parse(&format!("https://127.0.0.1:{port}/")).expect("an origin");
    let client = PeerClient::new(
        Arc::new(rest::ReqwestBackend::new(http)),
        origin,
        signer(),
        Arc::new(SystemClock),
    );
    let error = client
        .sync_page(TOKEN, &album(), None, 10, 4096)
        .await
        .expect_err("the answer is not HTTP");
    assert!(matches!(error, RemoteError::Malformed(_)), "{error:?}");
    front.await.expect("the front ran");
}

/// **A CA attached to one peer is trusted for that peer and no other.** The same front, behind
/// the same private certificate, completes the handshake for the peer it was attached to and is
/// unreachable for every other.
#[tokio::test]
async fn a_private_ca_vouches_for_its_own_peer_alone() {
    let named = PeerId::new("alice.test");
    let mut outcomes = Vec::new();
    for peer in [named.clone(), PeerId::new("bob.test")] {
        let (acceptor, der) = self_signed_acceptor();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback binds");
        let port = listener.local_addr().expect("a bound address").port();
        let front = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("a connection");
            acceptor.accept(stream).await.is_ok()
        });
        let anchors = [(
            named.clone(),
            vec![reqwest::Certificate::from_der(&der).expect("a certificate")],
        )]
        .into();
        let client = PeerClient::new(
            PeerBackends::egress(&anchors)
                .expect("the backends")
                .of(&peer),
            Url::parse(&format!("https://127.0.0.1:{port}/")).expect("an origin"),
            signer(),
            Arc::new(SystemClock),
        );
        client
            .sync_page(TOKEN, &album(), None, 10, 4096)
            .await
            .expect_err("the front speaks no HTTP");
        outcomes.push(front.await.expect("the front ran"));
    }
    assert_eq!(outcomes, [true, false]);
}

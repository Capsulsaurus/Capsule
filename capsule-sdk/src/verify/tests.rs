//! Tests for the verify-before-destroy client.
//!
//! The gate is driven against an in-process mock HTTP server that replays the real wire of `POST
//! /storage/verify` and `GET /upload/{id}/receipt` (the same shape the server's upload and receipt
//! handlers produce). Custody receipts are signed with a real `capsule-core` hybrid attestation key
//! so the client verifies the true signature under the pinned key — no crypto is faked.
//!
//! The receipt route serves raw `application/cbor` (the signed bytes, verbatim); the
//! asset-receipts chain serves JSON with each receipt base64-embedded. The mocks serve each in
//! its own media type, so a client that decodes one shape where the server serves the other
//! fails here rather than only against a real server.
//!
//! These mock-level smokes are deterministic and hermetic. The cross-module case — this client
//! fetching a receipt and the attestation keys from the REAL router over a socket and
//! verifying the one under the other — is `capsule-server/tests/sdk_client.rs`.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::{HybridSigningKey, HybridVerifyingKey};
use capsule_library::library::{
    BlobRole, CustodyReceipt, CustodyReceiptCore, ReceiptExpectations, ReleaseDecision,
    RetainReason,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

use super::*;

// ─── In-process mock HTTP server (JSON and raw CBOR) ─────────────────────────

#[derive(Debug, Clone)]
struct MockRequest {
    method: String,
    path: String,
    /// The request body, so a mock can answer what the client actually sent.
    body: Vec<u8>,
}

#[derive(Debug, Clone)]
struct MockResponse {
    status: u16,
    reason: String,
    content_type: &'static str,
    body: Vec<u8>,
    /// The `Content-Length` to declare when it must differ from `body.len()` — a body cut short
    /// of its declared length, so the client's body read fails mid-stream.
    declared_len: Option<usize>,
    /// The `Retry-After` it carries, in seconds.
    retry_after: Option<u64>,
}

impl MockResponse {
    fn json(status: u16, reason: &str, body: impl Into<String>) -> Self {
        Self {
            status,
            reason: reason.to_string(),
            content_type: "application/json",
            body: body.into().into_bytes(),
            declared_len: None,
            retry_after: None,
        }
    }

    /// This answer, asking the client to wait `seconds`.
    fn after(self, seconds: u64) -> Self {
        Self {
            retry_after: Some(seconds),
            ..self
        }
    }

    /// A raw `application/cbor` `200` that declares `declared_len` bytes but closes the
    /// connection after `body` — a transfer that dies after the status line arrived.
    fn truncated_cbor(body: Vec<u8>, declared_len: usize) -> Self {
        Self {
            declared_len: Some(declared_len),
            ..Self::cbor(body)
        }
    }

    /// A `200` carrying raw `application/cbor` — the shape `GET /v1/upload/{id}/receipt`
    /// serves (`capsule-server/src/routes/receipts.rs`: `Binary<Cbor>`).
    fn cbor(body: Vec<u8>) -> Self {
        Self {
            status: 200,
            reason: "OK".to_string(),
            content_type: "application/cbor",
            body,
            declared_len: None,
            retry_after: None,
        }
    }
}

struct MockServer {
    addr: SocketAddr,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockServer {
    async fn start<F>(handler: F) -> Self
    where
        F: Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
    {
        crate::net::ensure_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        crate::net::negotiation::forget_addr(listener.local_addr().unwrap());
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            // Connections live in a `JoinSet` owned by this task, so aborting it on drop aborts
            // them too. Detached `tokio::spawn` tasks would outlive the abort holding their
            // sockets — a leak `nextest` only reports under a loaded parallel run.
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                while connections.try_join_next().is_some() {}
                let handler = handler.clone();
                connections.spawn(async move { handle_conn(stream, handler).await });
            }
        });
        MockServer { addr, handle }
    }

    fn base_url(&self) -> String {
        let addr = self.addr;
        format!("http://{addr}")
    }

    fn client(&self) -> StorageVerifyClient {
        StorageVerifyClient::new(VerifyTransport::with_static_token(
            reqwest::Client::new(),
            self.base_url(),
            StaticToken("test-token".into()),
        ))
        .pausing(|_| {})
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn handle_conn<F>(mut stream: tokio::net::TcpStream, handler: Arc<F>)
where
    F: Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
{
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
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
    let path = raw_path.split('?').next().unwrap_or(raw_path).to_string();

    // Drain the declared body so the client's write completes cleanly.
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut tmp).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&tmp[..n]),
        }
    }

    let resp = handler(&MockRequest { method, path, body });
    let mut out = format!("HTTP/1.1 {} {}\r\n", resp.status, resp.reason).into_bytes();
    if let Some(seconds) = resp.retry_after {
        out.extend_from_slice(format!("Retry-After: {seconds}\r\n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "Content-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            resp.content_type,
            resp.declared_len.unwrap_or(resp.body.len())
        )
        .as_bytes(),
    );
    out.extend_from_slice(&resp.body);
    let _ = stream.write_all(&out).await;
    let _ = stream.flush().await;
}

// ─── Fixtures ────────────────────────────────────────────────────────────────

const RECEIVED_AT: &str = "2026-07-10T00:00:00Z";

fn now_base() -> i64 {
    RECEIVED_AT.parse::<jiff::Timestamp>().unwrap().as_second()
}

/// A test clock the smokes advance to drive the 60 s re-verify window.
struct TestClock(AtomicI64);

impl TestClock {
    fn at(base: i64) -> Self {
        Self(AtomicI64::new(base))
    }
    fn advance(&self, secs: i64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
}

impl ReleaseClock for TestClock {
    fn now_unix(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

fn ct_hash() -> Hash32 {
    Hash32::from_bytes([0xAB; 32])
}

fn asset_id() -> Uuid {
    Uuid::from_u128(0x0192_f000_0000_7000_8000_0000_0000_0042)
}

fn upload_id() -> Uuid {
    Uuid::from_u128(0x0192_f000_0000_7000_8000_0000_0000_0099)
}

fn expectations() -> ReceiptExpectations {
    ReceiptExpectations {
        ciphertext_hash: ct_hash(),
        size: 4096,
        role: BlobRole::Original,
        envelope_hash: None,
    }
}

/// A durable verdict JSON for `asset_id()` over the one required blob.
fn durable_verdict_json(durable: bool) -> String {
    format!(
        r#"{{"verdicts":[{{"asset_id":{aid:?},"durable":{durable},"blobs":[{{"hash":{hash:?},"role":"original","stored":{durable},"indexed":{durable},"retrievable":{durable},"deep":"intact"}}],"checked_at":{ts:?}}}]}}"#,
        aid = asset_id().to_string(),
        durable = durable,
        hash = ct_hash().to_hex(),
        ts = RECEIVED_AT,
    )
}

/// Sign a valid custody receipt for the write and return `(attestation_key, receipt_cbor)` —
/// the signed canonical CBOR, exactly the body `GET /v1/upload/{id}/receipt` serves.
fn signed_receipt() -> (HybridVerifyingKey, Vec<u8>) {
    let key = HybridSigningKey::from_seed64(&[9u8; 64]);
    let core = CustodyReceiptCore {
        version: "custody-receipt/v1".into(),
        owner_id: None,
        crypto_suite_id: 1,
        protocol_version: "2026-07-10".into(),
        server_id: "capsule.example".into(),
        server_key_id: Hash32::from_bytes([0x11; 32]),
        receipt_seq: 1,
        prior_receipt_hash: None,
        upload_id: upload_id().to_string(),
        asset_id: asset_id().to_string(),
        blob_role: "original".into(),
        ciphertext_hash: ct_hash(),
        size: 4096,
        envelope_hash: None,
        uploaded_by_user: Uuid::from_u128(7).to_string(),
        uploaded_by_device: None,
        received_at: RECEIVED_AT.into(),
        unknown: Default::default(),
    };
    let server_sig = key.sign(SignedKind::CustodyReceipt, &core.signing_bytes());
    let receipt = CustodyReceipt { core, server_sig };
    (key.verifying_key(), receipt.to_canonical_cbor())
}

/// Wire mapping: a `/storage/verify` response decodes into the core `StorageVerdict` (hex →
/// `Hash32`, role string → closed enum) so `release_is_safe` can re-check it.
#[tokio::test]
async fn verify_response_maps_into_core_verdict() {
    let server = MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v1/storage/verify") => MockResponse::json(200, "OK", durable_verdict_json(true)),
        other => panic!("unexpected {other:?}"),
    })
    .await;
    let client = server.client();
    let verdicts = client
        .verify(
            &[AssetQuery {
                asset_id: asset_id(),
                blob_hashes: vec![ct_hash()],
            }],
            false,
        )
        .await
        .unwrap();
    assert_eq!(verdicts.len(), 1);
    let v = &verdicts[0];
    assert_eq!(v.asset_id, asset_id());
    assert!(v.durable);
    assert_eq!(v.blobs.len(), 1);
    assert_eq!(v.blobs[0].hash, ct_hash());
    assert_eq!(v.blobs[0].role, BlobRole::Original);
    assert!(v.holds(&[ct_hash()]));
    assert_eq!(v.blobs[0].deep, Some(DeepResult::Intact));
}

/// `fetch_receipt` decodes the raw `application/cbor` body: the receipt it returns re-encodes to
/// the exact bytes served, so the signature the verifier checks is over what the server signed.
#[tokio::test]
async fn fetch_receipt_decodes_the_raw_cbor_body() {
    let (att_key, receipt_cbor) = signed_receipt();
    let served = receipt_cbor.clone();
    let server = MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", p) if p == format!("/v1/upload/{}/receipt", upload_id()) => {
            MockResponse::cbor(served.clone())
        }
        other => panic!("unexpected {other:?}"),
    })
    .await;

    let receipt = server.client().fetch_receipt(upload_id()).await.unwrap();
    assert_eq!(receipt.to_canonical_cbor(), receipt_cbor);
    assert_eq!(
        verify_receipt(&receipt, &[att_key], &expectations(), now_base()),
        Ok(())
    );
}

/// The base64-in-JSON shape `fetch_receipt` used to expect is not what the route serves, and a
/// body in that shape is refused as malformed rather than silently accepted.
#[tokio::test]
async fn fetch_receipt_refuses_a_json_wrapped_body() {
    let (_key, receipt_cbor) = signed_receipt();
    let b64 = base64::engine::general_purpose::STANDARD.encode(&receipt_cbor);
    let server = MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", p) if p.ends_with("/receipt") => {
            MockResponse::json(200, "OK", format!(r#"{{"receipt_cbor":{b64:?}}}"#))
        }
        other => panic!("unexpected {other:?}"),
    })
    .await;

    let err = server
        .client()
        .fetch_receipt(upload_id())
        .await
        .expect_err("a JSON body is not a receipt");
    assert!(matches!(err, VerifyError::Malformed(_)), "got {err:?}");
}

/// A body that dies short of its declared `Content-Length` never arrived, so it is a
/// `Transport` failure — `Malformed` is reserved for bytes that arrived and do not decode.
#[tokio::test]
async fn fetch_receipt_maps_a_truncated_body_to_transport() {
    let (_key, receipt_cbor) = signed_receipt();
    let declared = receipt_cbor.len();
    let partial = receipt_cbor[..declared / 2].to_vec();
    let server = MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", p) if p.ends_with("/receipt") => {
            MockResponse::truncated_cbor(partial.clone(), declared)
        }
        other => panic!("unexpected {other:?}"),
    })
    .await;

    let err = server
        .client()
        .fetch_receipt(upload_id())
        .await
        .expect_err("a truncated body is not a receipt");
    assert!(matches!(err, VerifyError::Transport(_)), "got {err:?}");
}

/// The asset chain is still JSON with each receipt base64-embedded (`GET /v1/assets/{id}/receipts`
/// serves `AssetReceiptsResponse`), and decodes to the same signed receipt.
#[tokio::test]
async fn fetch_asset_receipts_decodes_the_base64_chain() {
    let (att_key, receipt_cbor) = signed_receipt();
    let row = crate::testmock::receipt_row(1, &receipt_cbor);
    let server = MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", p) if p == format!("/v1/assets/{}/receipts", asset_id()) => MockResponse::json(
            200,
            "OK",
            format!(
                r#"{{"asset_id":{aid:?},"receipts":[{row}]}}"#,
                aid = asset_id().to_string()
            ),
        ),
        other => panic!("unexpected {other:?}"),
    })
    .await;

    let receipts = server
        .client()
        .fetch_asset_receipts(asset_id())
        .await
        .unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].to_canonical_cbor(), receipt_cbor);
    assert_eq!(
        verify_receipt(&receipts[0], &[att_key], &expectations(), now_base()),
        Ok(())
    );
}

/// The attestation-key record is served at the origin, while the transport's base is the API
/// root (`{origin}/v1`): the fetch must drop the API path, or it asks for
/// `/v1/.well-known/...`, which the server does not route (issue #547). The keys it returns
/// pin the receipt the same client fetches under the API root.
#[tokio::test]
async fn fetch_attestation_keys_resolves_against_the_origin_not_the_api_root() {
    let (att_key, receipt_cbor) = signed_receipt();
    let public = base64::engine::general_purpose::STANDARD.encode(att_key.to_bytes());
    let served = receipt_cbor.clone();
    let server = MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/.well-known/capsule/attestation-keys") => MockResponse::json(
            200,
            "OK",
            format!(
                r#"{{"server_id":"capsule.example","keys":[{{"key_id":"11","public":{public:?},"algorithm":"hybrid-ed25519-mldsa65","active_from":"2026-07-10T00:00:00Z","active_to":null}}]}}"#
            ),
        ),
        ("GET", p) if p == format!("/v1/upload/{}/receipt", upload_id()) => {
            MockResponse::cbor(served.clone())
        }
        other => panic!("unexpected {other:?}"),
    })
    .await;
    let client = StorageVerifyClient::new(VerifyTransport::with_static_token(
        reqwest::Client::new(),
        format!("{}/v1/", server.base_url()),
        StaticToken("test-token".into()),
    ));

    let history = client.fetch_attestation_keys().await.unwrap();
    assert_eq!(history.server_id, "capsule.example");
    assert_eq!(history.keys.len(), 1);
    assert_eq!(history.keys[0].key, att_key);
    assert_eq!(history.keys[0].succession, None);
    let keys = [history.keys[0].key.clone()];
    assert_eq!(
        published_attestation_keys(&format!("{}/v1/", server.base_url()))
            .await
            .unwrap(),
        history,
        "the record is public"
    );

    let receipt = client.fetch_receipt(upload_id()).await.unwrap();
    assert_eq!(
        verify_receipt(&receipt, &keys, &expectations(), now_base()),
        Ok(())
    );
}

// ─── Signed storage attestation ─────────────────────────────────────────────

use capsule_core::crypto::signed_kind::SignedKind;
use capsule_core::crypto::storage_attestation::{
    AttestedAsset, AttestedBlob, STORAGE_ATTESTATION_VERSION, StorageAttestationCore,
};

fn attestation_key() -> HybridSigningKey {
    HybridSigningKey::from_seed64(&[5u8; 64])
}

fn query() -> AssetQuery {
    AssetQuery {
        asset_id: asset_id(),
        blob_hashes: vec![ct_hash()],
    }
}

/// The attestation the server would sign for `query()` under `nonce`.
fn signed_attestation(key: &HybridSigningKey, nonce: AttestationNonce, durable: bool) -> Vec<u8> {
    let core = StorageAttestationCore {
        version: STORAGE_ATTESTATION_VERSION.to_owned(),
        server_id: "capsule.example".to_owned(),
        server_key_id: Hash32::from_bytes([0x11; 32]),
        account: Uuid::from_u128(7).to_string(),
        nonce,
        checked_at: RECEIVED_AT.to_owned(),
        verdicts: vec![AttestedAsset {
            asset_id: asset_id().to_string(),
            durable,
            blobs: vec![AttestedBlob {
                hash: ct_hash(),
                role: "original".to_owned(),
                stored: durable,
                indexed: true,
                retrievable: durable,
                deep: None,
                unknown: Default::default(),
            }],
            unknown: Default::default(),
        }],
        unknown: Default::default(),
    };
    StorageAttestation {
        server_sig: key.sign(SignedKind::StorageAttestation, &core.signing_bytes()),
        core,
    }
    .to_canonical_cbor()
}

/// A verify response carrying `attestation` (and, for realism, the unsigned projection).
fn signed_response(cbor: &[u8]) -> MockResponse {
    let mut body: serde_json::Value =
        serde_json::from_str(&durable_verdict_json(true)).expect("json");
    body["attestation"] = base64::engine::general_purpose::STANDARD
        .encode(cbor)
        .into();
    MockResponse::json(200, "OK", body.to_string())
}

/// The nonce a request body carried, if any.
fn sent_nonce(body: &[u8]) -> Option<AttestationNonce> {
    let value: serde_json::Value = serde_json::from_slice(body).expect("a JSON body");
    value
        .get("attestation_nonce")
        .and_then(serde_json::Value::as_str)
        .map(|hex| Hash32::from_hex(hex).expect("a 32-byte hex nonce").0)
}

/// A mock `POST /storage/verify` that signs over whatever nonce the client sent — the honest
/// server — and records each body.
async fn honest_server(
    key: HybridSigningKey,
    durable: bool,
) -> (MockServer, Arc<std::sync::Mutex<Vec<Vec<u8>>>>) {
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = bodies.clone();
    let server = MockServer::start(move |req| {
        assert_eq!(
            (req.method.as_str(), req.path.as_str()),
            ("POST", "/v1/storage/verify")
        );
        seen.lock().unwrap().push(req.body.clone());
        match sent_nonce(&req.body) {
            Some(nonce) => signed_response(&signed_attestation(&key, nonce, durable)),
            None => MockResponse::json(200, "OK", durable_verdict_json(durable)),
        }
    })
    .await;
    (server, bodies)
}

#[tokio::test]
async fn a_signed_verdict_verifies_under_the_pinned_key_and_binds_the_nonce() {
    let key = attestation_key();
    let (server, bodies) = honest_server(attestation_key(), false).await;
    let nonce = [0x42; ATTESTATION_NONCE_LEN];

    let verified = server
        .client()
        .verify_signed(&[query()], false, &nonce, &[key.verifying_key()])
        .await
        .expect("an honest attestation verifies");

    assert_eq!(verified.attestation.core.nonce, nonce);
    assert_eq!(
        StorageAttestation::from_canonical_cbor(&verified.cbor).unwrap(),
        verified.attestation,
        "the kept bytes are the attestation that verified"
    );
    // The verdict comes out of the signature: a self-reported loss, as evidence.
    assert_eq!(verified.verdicts.len(), 1);
    assert_eq!(verified.verdicts[0].asset_id, asset_id());
    assert!(!verified.verdicts[0].durable);
    assert!(!verified.verdicts[0].blobs[0].stored);
    // And the request carried the nonce, as lowercase hex.
    assert_eq!(
        sent_nonce(&bodies.lock().unwrap()[0]),
        Some(nonce),
        "the nonce rides the request"
    );
}

#[tokio::test]
async fn an_unsigned_verify_sends_no_nonce() {
    let (server, bodies) = honest_server(attestation_key(), true).await;
    server.client().verify(&[query()], false).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bodies.lock().unwrap()[0]).unwrap();
    assert!(body.get("attestation_nonce").is_none());
}

#[tokio::test]
async fn a_replayed_attestation_is_rejected() {
    // A validly signed answer to an earlier request, served again.
    let key = attestation_key();
    let earlier = signed_attestation(&key, [0x01; ATTESTATION_NONCE_LEN], true);
    let server = MockServer::start(move |_| signed_response(&earlier)).await;

    let err = server
        .client()
        .verify_signed(
            &[query()],
            false,
            &[0x02; ATTESTATION_NONCE_LEN],
            &[key.verifying_key()],
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, VerifyError::Attestation(AttestationRejection::Nonce)),
        "got {err:?}"
    );
}

#[tokio::test]
async fn a_tampered_or_foreign_attestation_is_rejected() {
    let key = attestation_key();
    let nonce = [0x03; ATTESTATION_NONCE_LEN];

    // Signed as not durable, then rewritten to durable in transit.
    let mut tampered =
        StorageAttestation::from_canonical_cbor(&signed_attestation(&key, nonce, false)).unwrap();
    tampered.core.verdicts[0].durable = true;
    tampered.core.verdicts[0].blobs[0].stored = true;
    tampered.core.verdicts[0].blobs[0].retrievable = true;
    let bytes = tampered.to_canonical_cbor();
    let server = MockServer::start(move |_| signed_response(&bytes)).await;
    let err = server
        .client()
        .verify_signed(&[query()], false, &nonce, &[key.verifying_key()])
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            VerifyError::Attestation(AttestationRejection::Signature)
        ),
        "got {err:?}"
    );

    // Honestly signed, under a key this client never pinned.
    let foreign = signed_attestation(&HybridSigningKey::from_seed64(&[6u8; 64]), nonce, true);
    let server = MockServer::start(move |_| signed_response(&foreign)).await;
    let err = server
        .client()
        .verify_signed(&[query()], false, &nonce, &[key.verifying_key()])
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            VerifyError::Attestation(AttestationRejection::Signature)
        ),
        "got {err:?}"
    );
}

#[tokio::test]
async fn an_attestation_for_other_assets_is_rejected() {
    let key = attestation_key();
    let nonce = [0x04; ATTESTATION_NONCE_LEN];
    let served = signed_attestation(&key, nonce, true);
    let server = MockServer::start(move |_| signed_response(&served)).await;
    let other = AssetQuery {
        asset_id: Uuid::from_u128(1),
        blob_hashes: vec![ct_hash()],
    };
    let err = server
        .client()
        .verify_signed(&[other], false, &nonce, &[key.verifying_key()])
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            VerifyError::Attestation(AttestationRejection::Mismatch("asset_id"))
        ),
        "got {err:?}"
    );
}

#[tokio::test]
async fn a_signed_request_answered_without_a_signature_is_malformed() {
    let server =
        MockServer::start(|_| MockResponse::json(200, "OK", durable_verdict_json(true))).await;
    let err = server
        .client()
        .verify_signed(
            &[query()],
            false,
            &[0x05; ATTESTATION_NONCE_LEN],
            &[attestation_key().verifying_key()],
        )
        .await
        .unwrap_err();
    assert!(matches!(err, VerifyError::Malformed(_)), "got {err:?}");
}

#[tokio::test]
async fn a_throttled_signed_request_surfaces_the_429_and_its_code() {
    let server = MockServer::start(|_| {
        MockResponse::json(
            429,
            "Too Many Requests",
            r#"{"type":"about:blank","status":429,"code":"error.storage.deep_rate_limited","retry_after":1}"#,
        )
    })
    .await;
    let err = server
        .client()
        .verify_signed(
            &[query()],
            false,
            &[0x06; ATTESTATION_NONCE_LEN],
            &[attestation_key().verifying_key()],
        )
        .await
        .unwrap_err();
    match err {
        VerifyError::Status { status, code } => {
            assert_eq!(status, 429);
            assert_eq!(code.as_deref(), Some("error.storage.deep_rate_limited"));
        }
        other => panic!("got {other:?}"),
    }
}

#[tokio::test]
async fn the_coordinator_draws_a_fresh_nonce_per_attestation() {
    let key = attestation_key();
    let (server, bodies) = honest_server(attestation_key(), true).await;
    let coord = ReleaseCoordinator::with_clock(
        server.client(),
        vec![key.verifying_key()],
        DEFAULT_REVERIFY_WINDOW_SECS,
        TestClock::at(now_base()),
    );

    let first = coord
        .fetch_verified_attestation(&[query()], false)
        .await
        .expect("verifies");
    let second = coord
        .fetch_verified_attestation(&[query()], false)
        .await
        .expect("verifies");
    assert!(first.verdicts[0].durable);
    assert_ne!(
        first.attestation.core.nonce, second.attestation.core.nonce,
        "a reused nonce would let an old answer pass for a new one"
    );
    let bodies = bodies.lock().unwrap();
    assert_eq!(sent_nonce(&bodies[0]), Some(first.attestation.core.nonce));
    assert_eq!(sent_nonce(&bodies[1]), Some(second.attestation.core.nonce));
}

// ─── The production release-gate verifier (#671) ─────────────────────────────

/// The release `HeldRelease::for_original` would build for the fixture asset: its one original.
fn held_release() -> HeldRelease {
    HeldRelease {
        asset_id: asset_id(),
        blobs: vec![expectations()],
    }
}

/// The asset receipt log JSON (`GET /assets/{id}/receipts`) holding `receipts`.
fn receipt_log_json(receipts: &[Vec<u8>]) -> String {
    let entries: Vec<String> = receipts
        .iter()
        .enumerate()
        .map(|(seq, cbor)| crate::testmock::receipt_row(seq + 1, cbor))
        .collect();
    format!(
        r#"{{"asset_id":{:?},"receipts":[{}]}}"#,
        asset_id().to_string(),
        entries.join(",")
    )
}

/// A mock server answering the verdict with `durable` and the receipt log with `log`, counting
/// receipt-log fetches.
async fn custody_server(
    durable: bool,
    log: Option<Vec<Vec<u8>>>,
    log_hits: Arc<AtomicUsize>,
) -> MockServer {
    MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v1/storage/verify") => {
            MockResponse::json(200, "OK", durable_verdict_json(durable))
        }
        ("GET", p) if p == format!("/v1/assets/{}/receipts", asset_id()) => {
            log_hits.fetch_add(1, Ordering::SeqCst);
            match &log {
                Some(receipts) => MockResponse::json(200, "OK", receipt_log_json(receipts)),
                None => MockResponse::json(503, "Service Unavailable", "{}"),
            }
        }
        other => panic!("unexpected {other:?}"),
    })
    .await
}

fn coordinator(server: &MockServer, key: HybridVerifyingKey) -> ReleaseCoordinator<TestClock> {
    ReleaseCoordinator::with_clock(
        server.client(),
        vec![key],
        DEFAULT_REVERIFY_WINDOW_SECS,
        TestClock::at(now_base()),
    )
}

/// The gate decision the resolved verifier yields for the fixture asset's declared blobs.
fn gate(verifier: &CustodyVerifier) -> ReleaseDecision {
    capsule_library::library::ReleaseGate::new(verifier).may_release(asset_id(), &[ct_hash()], true)
}

/// A durable verdict and a verifying receipt in the asset log release.
#[tokio::test]
async fn resolved_custody_releases_on_a_durable_verdict_and_a_logged_receipt() {
    let (key, receipt) = signed_receipt();
    let server = custody_server(true, Some(vec![receipt]), Arc::default()).await;

    let verifier = coordinator(&server, key)
        .resolve_custody(&[held_release()])
        .await;

    assert_eq!(gate(&verifier), ReleaseDecision::Release);
}

/// The issue's case through the production verifier: a non-durable verdict keeps the bytes.
#[tokio::test]
async fn resolved_custody_retains_on_a_non_durable_verdict() {
    let (key, receipt) = signed_receipt();
    let server = custody_server(false, Some(vec![receipt]), Arc::default()).await;

    let verifier = coordinator(&server, key)
        .resolve_custody(&[held_release()])
        .await;

    assert_eq!(
        gate(&verifier),
        ReleaseDecision::Retain(RetainReason::NotDurable)
    );
}

/// The verdict that releases is a deep one, asked for only once the receipts are in hand; an
/// asset without its receipts is asked about structurally and spends no budget.
#[tokio::test]
async fn the_deep_check_is_asked_for_after_the_receipts_and_only_with_them() {
    for (log, deep) in [
        (Some(vec![signed_receipt().1]), true),
        (Some(vec![]), false),
    ] {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let server = MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/v1/storage/verify") => {
                let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                seen.lock()
                    .unwrap()
                    .push(format!("verify deep={}", body["deep"]));
                MockResponse::json(200, "OK", durable_verdict_json(true))
            }
            ("GET", _) => {
                seen.lock().unwrap().push("receipts".to_owned());
                MockResponse::json(200, "OK", receipt_log_json(log.as_ref().unwrap()))
            }
            other => panic!("unexpected {other:?}"),
        })
        .await;

        coordinator(&server, signed_receipt().0)
            .resolve_custody(&[held_release()])
            .await;

        assert_eq!(
            *asked.lock().unwrap(),
            vec!["receipts".to_owned(), format!("verify deep={deep}")]
        );
    }
}

/// A server that answers `durable` without having re-read the bytes, whether it says nothing of
/// it or that the budget is spent, or that found them damaged, never releases.
#[tokio::test]
async fn resolved_custody_retains_without_an_intact_reread() {
    for (deep, reason) in [
        ("", RetainReason::NotReread),
        (r#","deep":"rate_limited""#, RetainReason::NotReread),
        (r#","deep":"corrupt""#, RetainReason::ServerCopyCorrupt),
    ] {
        let (key, receipt) = signed_receipt();
        let verdict = durable_verdict_json(true).replace(r#","deep":"intact""#, deep);
        let log = receipt_log_json(&[receipt]);
        let server = MockServer::start(move |req| match req.method.as_str() {
            "POST" => MockResponse::json(200, "OK", verdict.clone()),
            _ => MockResponse::json(200, "OK", log.clone()),
        })
        .await;

        let verifier = coordinator(&server, key)
            .resolve_custody(&[held_release()])
            .await;

        assert_eq!(gate(&verifier), ReleaseDecision::Retain(reason), "{deep}");
    }
}

/// The 60 s re-verify window holds however the caller drives the gate: resolved facts stop
/// answering once it passes, and a clock that went back is not a fresh verdict.
#[tokio::test]
async fn resolved_custody_expires_with_the_reverify_window() {
    let (key, receipt) = signed_receipt();
    let server = custody_server(true, Some(vec![receipt]), Arc::default()).await;
    let coord = coordinator(&server, key);
    let verifier = coord.resolve_custody(&[held_release()]).await;

    coord.clock.advance(DEFAULT_REVERIFY_WINDOW_SECS - 1);
    assert_eq!(gate(&verifier), ReleaseDecision::Release);
    coord.clock.advance(1);
    assert_eq!(
        gate(&verifier),
        ReleaseDecision::Retain(RetainReason::VerdictExpired)
    );
    coord.clock.advance(-2 * DEFAULT_REVERIFY_WINDOW_SECS);
    assert_eq!(
        gate(&verifier),
        ReleaseDecision::Retain(RetainReason::VerdictExpired)
    );
    // Asked again, it answers again.
    let again = coord.resolve_custody(&[held_release()]).await;
    assert_eq!(gate(&again), ReleaseDecision::Release);
}

/// A release that declares the manifest is refused by a server that answers for the other two.
#[tokio::test]
async fn a_verdict_that_leaves_out_the_manifest_retains() {
    let (key, receipt) = signed_receipt();
    let server = custody_server(true, Some(vec![receipt]), Arc::default()).await;
    let mut release = held_release();
    release.blobs.push(ReceiptExpectations {
        ciphertext_hash: Hash32::from_bytes([0xCD; 32]),
        size: 512,
        role: BlobRole::Provenance,
        envelope_hash: Some(Hash32::from_bytes([0xCD; 32])),
    });
    let declared = release.blob_hashes();

    let verifier = coordinator(&server, key).resolve_custody(&[release]).await;

    assert_eq!(
        capsule_library::library::ReleaseGate::new(&verifier).may_release(
            asset_id(),
            &declared,
            true
        ),
        ReleaseDecision::Retain(RetainReason::NotDurable)
    );
}

#[test]
fn custody_batches_are_bounded_by_assets_and_by_bytes() {
    let sizes = |batches: Vec<Vec<u64>>| batches.iter().map(Vec::len).collect::<Vec<_>>();
    assert!(custody_batches(Vec::<u64>::new(), |b| *b).is_empty());
    assert_eq!(sizes(custody_batches(vec![1; 250], |b| *b)), [100, 100, 50]);
    // An original past the byte bound is asked about alone, never left out.
    let big = MAX_DEEP_BATCH_BYTES + 1;
    assert_eq!(
        sizes(custody_batches(vec![1, big, 1, 1], |b| *b)),
        [1, 1, 2]
    );
    let half = MAX_DEEP_BATCH_BYTES / 2;
    assert_eq!(sizes(custody_batches(vec![half; 4], |b| *b)), [2, 2]);
}

/// A log whose receipt names a different size than the client sent covers nothing.
#[tokio::test]
async fn resolved_custody_retains_when_no_logged_receipt_matches() {
    let (key, receipt) = signed_receipt();
    let server = custody_server(true, Some(vec![receipt]), Arc::default()).await;
    let mut release = held_release();
    release.blobs[0].size += 1;

    let verifier = coordinator(&server, key).resolve_custody(&[release]).await;

    assert_eq!(
        gate(&verifier),
        ReleaseDecision::Retain(RetainReason::ReceiptMissing)
    );
}

/// A receipt signed by a key the client did not pin covers nothing.
#[tokio::test]
async fn resolved_custody_retains_on_an_unpinned_receipt_key() {
    let (_key, receipt) = signed_receipt();
    let server = custody_server(true, Some(vec![receipt]), Arc::default()).await;
    let wrong = HybridSigningKey::from_seed64(&[3u8; 64]).verifying_key();

    let verifier = coordinator(&server, wrong)
        .resolve_custody(&[held_release()])
        .await;

    assert_eq!(
        gate(&verifier),
        ReleaseDecision::Retain(RetainReason::ReceiptMissing)
    );
}

#[tokio::test]
async fn resolved_custody_retains_when_the_receipt_log_is_unavailable() {
    let (key, _receipt) = signed_receipt();
    let server = custody_server(true, None, Arc::default()).await;

    let verifier = coordinator(&server, key)
        .resolve_custody(&[held_release()])
        .await;

    assert_eq!(
        gate(&verifier),
        ReleaseDecision::Retain(RetainReason::ReceiptUnavailable)
    );
}

#[tokio::test]
async fn resolved_custody_retains_when_the_verdict_fetch_fails() {
    let (key, _receipt) = signed_receipt();
    let server = MockServer::start(|req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v1/storage/verify") => MockResponse::json(500, "Internal Server Error", "{}"),
        other => panic!("unexpected {other:?}"),
    })
    .await;

    let verifier = coordinator(&server, key)
        .resolve_custody(&[held_release()])
        .await;

    assert_eq!(
        gate(&verifier),
        ReleaseDecision::Retain(RetainReason::VerifyUnavailable)
    );
}

/// A server for [`resolved`]: each custody question gets the answers of `first` in turn, then the
/// honest one. Counts what it was asked.
async fn faltering_server(
    first: Vec<MockResponse>,
    receipt: Vec<u8>,
) -> (MockServer, Arc<Mutex<HashMap<String, usize>>>) {
    let asked: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
    let seen = asked.clone();
    let server = MockServer::start(move |req| {
        let nth = {
            let mut seen = seen.lock().unwrap();
            let count = seen.entry(req.path.clone()).or_default();
            *count += 1;
            *count
        };
        if let Some(answer) = first.get(nth - 1) {
            return answer.clone();
        }
        if req.path == "/v1/storage/verify" {
            MockResponse::json(200, "OK", durable_verdict_json(true))
        } else {
            MockResponse::json(200, "OK", receipt_log_json(std::slice::from_ref(&receipt)))
        }
    })
    .await;
    (server, asked)
}

/// The gate decision for each of `releases` copies of the fixture asset asked about in one call,
/// and the waits it took.
async fn resolved(
    server: &MockServer,
    key: HybridVerifyingKey,
    releases: usize,
) -> (ReleaseDecision, Vec<Duration>) {
    resolved_by(server.client(), key, releases).await
}

/// [`resolved`], asked through `client`.
async fn resolved_by(
    client: StorageVerifyClient,
    key: HybridVerifyingKey,
    releases: usize,
) -> (ReleaseDecision, Vec<Duration>) {
    let waits: Arc<Mutex<Vec<Duration>>> = Arc::default();
    let waited = waits.clone();
    let client = client.pausing(move |wait| waited.lock().unwrap().push(wait));
    let coordinator = ReleaseCoordinator::with_clock(
        client,
        vec![key],
        DEFAULT_REVERIFY_WINDOW_SECS,
        TestClock::at(now_base()),
    );
    let verifier = coordinator
        .resolve_custody(&vec![held_release(); releases])
        .await;
    let waits = waits.lock().unwrap().clone();
    (gate(&verifier), waits)
}

/// V9: a check whose failure may pass is asked again, whatever cut it short, and then releases in
/// the same run. It waits at least what the server asked for, and five minutes at most.
#[tokio::test]
async fn a_custody_check_the_server_could_not_answer_is_asked_again() {
    let page = |status| MockResponse::json(status, "answer", "<html>busy</html>");
    let broken = MockResponse {
        declared_len: Some(4096),
        ..MockResponse::json(200, "OK", "{")
    };
    for (first, at_least) in [
        (page(503).after(45), 45),
        (page(503).after(86_400), 300),
        (page(429).after(2), 2),
        (page(500), 0),
        (page(502), 0),
        (page(408), 0),
        (broken, 0),
    ] {
        let (key, receipt) = signed_receipt();
        let status = first.status;
        let (server, asked) = faltering_server(vec![first], receipt).await;
        let (decision, waits) = resolved(&server, key, 1).await;
        assert_eq!(decision, ReleaseDecision::Release, "{status}");
        assert!(asked.lock().unwrap().values().all(|asked| *asked == 2));
        assert_eq!(waits.len(), 2, "{status}: the receipts, then the verdict");
        let first_ceiling = RetryClass::BulkTransfer.policy().base_delay;
        let at_least = Duration::from_secs(at_least);
        assert!(
            waits
                .iter()
                .all(|wait| (at_least..=at_least.max(first_ceiling)).contains(wait)),
            "{status}: {waits:?}"
        );
    }
}

/// V9: a refusal that a later request cannot change is asked once and keeps the bytes.
#[tokio::test]
async fn a_custody_check_refused_for_good_is_asked_once() {
    for (status, reason) in [(403, "Forbidden"), (501, "Not Implemented")] {
        let (key, receipt) = signed_receipt();
        let refused = MockResponse::json(status, reason, "{}");
        let (server, asked) = faltering_server(vec![refused; 9], receipt).await;
        let (decision, waits) = resolved(&server, key, 1).await;
        assert_eq!(
            decision,
            ReleaseDecision::Retain(RetainReason::VerifyUnavailable)
        );
        assert!(waits.is_empty(), "{status}: {waits:?}");
        assert!(asked.lock().unwrap().values().all(|asked| *asked == 1));
    }
}

/// V9: a check waits for the session's token to be refreshed first, and a refresh the server could
/// not answer is asked again and told of like the check itself. One refused for good is not.
#[tokio::test]
async fn a_token_refresh_the_server_could_not_answer_is_asked_again() {
    let page = |status| MockResponse::json(status, "answer", "<html>busy</html>");
    for (first, at_least, passes) in [
        (page(503), 0, true),
        (page(429).after(45), 45, true),
        (page(501), 0, false),
    ] {
        let status = first.status;
        let (key, receipt) = signed_receipt();
        let refreshes = AtomicUsize::new(0);
        let server = MockServer::start(move |req| match req.path.as_str() {
            "/v1/auth/refresh" => {
                if refreshes.fetch_add(1, Ordering::SeqCst) == 0 || !passes {
                    return first.clone();
                }
                let pair = r#"{"access_token":"access-2","refresh_token":"refresh-2","token_type":"Bearer","expires_in":3600}"#;
                MockResponse::json(200, "OK", pair)
            }
            "/v1/storage/verify" => MockResponse::json(200, "OK", durable_verdict_json(true)),
            _ => MockResponse::json(200, "OK", receipt_log_json(std::slice::from_ref(&receipt))),
        })
        .await;
        let session = crate::auth::AuthClient::new(&server.base_url())
            .unwrap()
            .resume(crate::auth::PersistedSession {
                access_token: "access-1".into(),
                refresh_token: "refresh-1".into(),
                access_expires_at_unix: 0,
            })
            .unwrap();
        let events = TransferEvents::channel(16);
        let mut subscriber = events.subscribe().unwrap();
        let client =
            StorageVerifyClient::new(VerifyTransport::with_session(session, server.base_url()))
                .with_events(events);

        let (decision, waits) = resolved_by(client, key, 1).await;
        let told: Vec<u16> = std::iter::from_fn(|| subscriber.try_recv().ok())
            .filter_map(|event| match event {
                TransferEvent::ServerWaiting { status, .. } => Some(status),
                _ => None,
            })
            .collect();
        if passes {
            assert_eq!(decision, ReleaseDecision::Release, "{status}");
            assert_eq!(waits.len(), 1, "{status}: the first question alone");
            assert!(waits[0] >= Duration::from_secs(at_least), "{waits:?}");
            assert_eq!(told, [status]);
        } else {
            assert_eq!(
                decision,
                ReleaseDecision::Retain(RetainReason::VerifyUnavailable)
            );
            assert!(waits.is_empty(), "{status}: {waits:?}");
            assert!(told.is_empty(), "{status}: {told:?}");
        }
    }
}

/// V9 and V6: a server that stays down keeps the bytes, and costs a run of many assets one bounded
/// set of retries rather than one for each.
#[tokio::test]
async fn a_server_that_stays_down_is_given_up_on_and_keeps_the_bytes() {
    let (key, receipt) = signed_receipt();
    let down = MockResponse::json(503, "Service Unavailable", "{}");
    let (server, _) = faltering_server(vec![down; 500], receipt).await;
    let (decision, waits) = resolved(&server, key, 50).await;
    assert_eq!(
        decision,
        ReleaseDecision::Retain(RetainReason::VerifyUnavailable)
    );
    assert_eq!(waits.len(), CUSTODY_RETRIES as usize);
}

/// The verifier answers only the question it resolved: another asset, or the same asset over
/// another blob set, is unavailable rather than borrowed from a different verdict.
#[tokio::test]
async fn resolved_custody_answers_only_what_it_resolved() {
    let (key, receipt) = signed_receipt();
    let server = custody_server(true, Some(vec![receipt]), Arc::default()).await;
    let verifier = coordinator(&server, key)
        .resolve_custody(&[held_release()])
        .await;

    let gate = capsule_library::library::ReleaseGate::new(&verifier);
    assert_eq!(
        gate.may_release(Uuid::now_v7(), &[ct_hash()], true),
        ReleaseDecision::Retain(RetainReason::VerifyUnavailable)
    );
    assert_eq!(
        gate.may_release(asset_id(), &[ct_hash(), Hash32::from_bytes([1; 32])], true),
        ReleaseDecision::Retain(RetainReason::VerifyUnavailable)
    );
}

/// A receipt for `asset` signed by `key` over exactly what `expected` says the client sent.
fn receipt_for(key: &HybridSigningKey, asset: Uuid, expected: &ReceiptExpectations) -> Vec<u8> {
    let core = CustodyReceiptCore {
        version: "custody-receipt/v1".into(),
        owner_id: None,
        crypto_suite_id: 1,
        protocol_version: "2026-07-10".into(),
        server_id: "capsule.example".into(),
        server_key_id: Hash32::from_bytes([0x11; 32]),
        receipt_seq: 1,
        prior_receipt_hash: None,
        upload_id: Uuid::now_v7().to_string(),
        asset_id: asset.to_string(),
        blob_role: match expected.role {
            BlobRole::Metadata => "metadata",
            BlobRole::Provenance => "provenance",
            _ => "original",
        }
        .into(),
        ciphertext_hash: expected.ciphertext_hash,
        size: expected.size,
        envelope_hash: expected.envelope_hash,
        uploaded_by_user: Uuid::from_u128(7).to_string(),
        uploaded_by_device: None,
        received_at: RECEIVED_AT.into(),
        unknown: Default::default(),
    };
    let server_sig = key.sign(SignedKind::CustodyReceipt, &core.signing_bytes());
    CustodyReceipt { core, server_sig }.to_canonical_cbor()
}

/// End to end over a real library: a Move-imported asset's `HeldRelease::for_original` asks the
/// server about exactly the blobs `Workspace::release_move_source` declares, so a server holding
/// them — durable, with a verified receipt for each — releases the source, and the library copy
/// stays.
#[tokio::test]
async fn a_real_move_import_releases_its_source_through_the_resolved_verifier() {
    use capsule_core::crypto::primitives::Argon2Params;
    use capsule_library::lifecycle::{SignedImportOptions, Workspace};

    let dir = tempfile::TempDir::new().unwrap();
    let lib = dir.path().join("library");
    std::fs::create_dir_all(&lib).unwrap();
    let src = dir.path().join("photo.jpg");
    let bytes = b"\xFF\xD8\xFF moved bytes held by the server".to_vec();
    std::fs::write(&src, &bytes).unwrap();
    let mut ws = Workspace::create_with_params(
        &lib,
        b"passphrase",
        Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .unwrap();
    let album = ws.default_album_id();
    ws.ensure_album(album, "Imports").unwrap();
    let opts = SignedImportOptions {
        move_source: true,
        defer_source_release: true,
        stack: None,
        enrichment: None,
    };
    let asset = ws.import_asset_with(album, &src, &opts).unwrap().asset_id;
    let release = HeldRelease::for_original(&ws.upload_bundle(&asset).unwrap());
    assert_eq!(
        release,
        HeldRelease::for_head(ws.asset(&asset).unwrap()),
        "the bundle and the chain head declare one set"
    );
    assert_eq!(
        release.blobs.len(),
        3,
        "the original, its metadata blob and its manifest"
    );
    assert_eq!(release.blobs[1].role, BlobRole::Metadata);

    let signer = HybridSigningKey::from_seed64(&[9u8; 64]);
    let receipts: Vec<Vec<u8>> = release
        .blobs
        .iter()
        .map(|expected| receipt_for(&signer, asset, expected))
        .collect();
    let blobs: Vec<String> = release
        .blobs
        .iter()
        .map(|b| {
            format!(
                r#"{{"hash":{:?},"role":"original","stored":true,"indexed":true,"retrievable":true,"deep":"intact"}}"#,
                b.ciphertext_hash.to_hex()
            )
        })
        .collect();
    let verdict = format!(
        r#"{{"verdicts":[{{"asset_id":{:?},"durable":true,"blobs":[{}],"checked_at":{RECEIVED_AT:?}}}]}}"#,
        asset.to_string(),
        blobs.join(",")
    );
    let log = {
        let entries: Vec<String> = receipts
            .iter()
            .map(|cbor| crate::testmock::receipt_row(1, cbor))
            .collect();
        format!(
            r#"{{"asset_id":"{asset}","receipts":[{}]}}"#,
            entries.join(",")
        )
    };
    let log_path = format!("/v1/assets/{asset}/receipts");
    let server = MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v1/storage/verify") => MockResponse::json(200, "OK", verdict.clone()),
        ("GET", p) if p == log_path => MockResponse::json(200, "OK", log.clone()),
        other => panic!("unexpected {other:?}"),
    })
    .await;

    let verifier = coordinator(&server, signer.verifying_key())
        .resolve_custody(&[release])
        .await;
    let decision = ws.release_move_source(&verifier, asset, &src).unwrap();

    assert_eq!(decision, ReleaseDecision::Release);
    assert!(!src.exists(), "the source is released on custody");
    assert_eq!(ws.read_plaintext(&asset).unwrap(), bytes);
}

/// **The protocol window (issue #674).** The storage-verify `POST` is a write on the gate's
/// method split, so once the origin latched a build floor above this build it is refused before
/// it leaves, as the typed upgrade refusal with its code.
#[tokio::test]
async fn a_verify_under_a_latched_floor_never_leaves() {
    let seen = Arc::new(AtomicUsize::new(0));
    let count = seen.clone();
    let server = crate::testmock::MockServer::start(move |_req| {
        count.fetch_add(1, Ordering::SeqCst);
        crate::testmock::MockResponse::new(404, "Not Found")
            .header("X-Capsule-Protocol-Min", "2026-01-01")
            .header("X-Capsule-Protocol-Max", "2099-12-31")
            .header("X-Capsule-Min-Client-Build", "999.0.0")
    })
    .await;
    let read = reqwest::Client::new()
        .get(format!("{}/v1/anything", server.base_url()))
        .send()
        .await
        .expect("the read is answered");
    crate::net::negotiation::observe(read.url(), read.headers());

    let client = StorageVerifyClient::new(VerifyTransport::with_static_token(
        reqwest::Client::new(),
        format!("{}/v1", server.base_url()),
        StaticToken("test-token".into()),
    ));
    let error = client.verify(&[], false).await.expect_err("refused");
    assert!(
        matches!(error, VerifyError::UpgradeRequired(_)),
        "{error:?}"
    );
    assert_eq!(
        error.error_code(),
        Some(capsule_i18n::error_codes::PROTOCOL_VERSION_UNSUPPORTED)
    );
    assert_eq!(
        seen.load(Ordering::SeqCst),
        1,
        "only the read reached the server"
    );
}

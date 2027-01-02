//! What an FFI push does around its transfers: the album keys escrowed first, the server's keys
//! pinned, what the server holds skipped, and the verified receipts kept.

use std::collections::HashMap;
use std::sync::Mutex;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::attestation_keys::{AttestationKeyEntry, AttestationKeyHistory};
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::HybridSigningKey;
use capsule_core::crypto::receipts::{CustodyReceipt, CustodyReceiptCore};
use capsule_core::crypto::signed_kind::SignedKind;

use super::*;

/// One blob an upload session names: its asset, address, size and role.
#[derive(Debug, Clone)]
struct Blob {
    asset: String,
    hash: String,
    size: u64,
    role: String,
    /// When its session opened. A push checks its receipt against the real clock, so a fixed date
    /// would expire.
    received_at: String,
}

/// The custody half of a server: it watches an upload mock's sessions, holds each blob whose
/// bytes all arrived, and answers the escrow, verdict, key and receipt routes for them.
#[derive(Debug, Default)]
pub(super) struct Custody {
    /// Every `METHOD path` asked, in arrival order.
    log: Mutex<Vec<String>>,
    sessions: Mutex<HashMap<String, (Blob, u64)>>,
    held: Mutex<Vec<Blob>>,
    /// Refuse every album key store as a full account does.
    escrows_full: bool,
}

/// `uploads` with the custody routes of a server beside it.
pub(super) fn with_custody<F>(
    custody: Arc<Custody>,
    uploads: F,
) -> impl Fn(&MockRequest) -> MockResponse + Send + Sync + 'static
where
    F: Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
{
    move |req| {
        custody
            .log
            .lock()
            .unwrap()
            .push(format!("{} {}", req.method, req.path));
        custody.answer(req).unwrap_or_else(|| {
            let response = uploads(req);
            custody.watch(req, &response);
            response
        })
    }
}

fn attestation_key() -> HybridSigningKey {
    HybridSigningKey::from_seed64(&[9u8; 64])
}

impl Custody {
    fn watch(&self, req: &MockRequest, response: &MockResponse) {
        if !(200..300).contains(&response.status) {
            return;
        }
        let mut sessions = self.sessions.lock().unwrap();
        if req.method == "POST" && req.path == "/v1/upload" {
            let create: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            let opened: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
            let text = |value: &serde_json::Value| value.as_str().unwrap().to_owned();
            let blob = Blob {
                asset: text(&create["manifest_envelope"]["file_id"]),
                hash: text(&create["hash"]),
                size: create["size"].as_u64().unwrap(),
                role: text(&create["blob_role"]),
                received_at: jiff::Timestamp::now().to_string(),
            };
            sessions.insert(text(&opened["id"]), (blob, 0));
        } else if req.method == "PATCH"
            && let Some((blob, received)) =
                sessions.get_mut(req.path.trim_start_matches("/v1/upload/"))
        {
            *received += req.body.len() as u64;
            if *received >= blob.size {
                self.held.lock().unwrap().push(blob.clone());
            }
        }
    }

    fn answer(&self, req: &MockRequest) -> Option<MockResponse> {
        let json = |value: serde_json::Value| {
            Some(MockResponse::new(200, "OK").json_body(value.to_string()))
        };
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/auth/escrow/albums") => json(serde_json::json!({"albums": []})),
            ("PUT", path) if path.starts_with("/v1/auth/escrow/albums/") => {
                if self.escrows_full {
                    return Some(
                        MockResponse::new(409, "Conflict")
                            .header("Content-Type", "application/problem+json")
                            .json_body(
                                serde_json::json!({
                                    "type": "about:blank",
                                    "title": "Conflict",
                                    "status": 409,
                                    "detail": "the account's album key escrows are full",
                                    "code": "error.escrow.album_keys_full",
                                })
                                .to_string(),
                            ),
                    );
                }
                json(serde_json::json!({
                    "album_id": path.rsplit('/').next(),
                    "stored_at": "2026-10-22T00:00:00Z",
                    "replaced": false,
                }))
            }
            ("GET", "/.well-known/capsule/attestation-keys") => json(serde_json::json!({
                "server_id": "s",
                "keys": [{
                    "key_id": "k",
                    "public": BASE64.encode(attestation_key().verifying_key().to_bytes()),
                    "algorithm": "hybrid",
                    "active_from": "2026-01-01T00:00:00Z",
                }],
            })),
            ("POST", "/v1/storage/verify") => {
                let asked: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                let held = self.held.lock().unwrap();
                let verdicts: Vec<_> = asked["assets"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|asset| {
                        let blobs: Vec<_> = asset["blob_hashes"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|hash| {
                                let blob = held.iter().find(|blob| {
                                    hash == &blob.hash && asset["asset_id"] == blob.asset.as_str()
                                });
                                serde_json::json!({
                                    "hash": hash,
                                    "role": blob.map_or("unknown", |blob| blob.role.as_str()),
                                    "stored": blob.is_some(),
                                    "indexed": blob.is_some(),
                                    "retrievable": blob.is_some(),
                                })
                            })
                            .collect();
                        serde_json::json!({
                            "asset_id": asset["asset_id"],
                            "durable": blobs.iter().all(|blob| blob["stored"] == true),
                            "blobs": blobs,
                            "checked_at": "2026-10-22T00:00:00Z",
                        })
                    })
                    .collect();
                json(serde_json::json!({"verdicts": verdicts}))
            }
            ("GET", path) if path.starts_with("/v1/assets/") => {
                let asset = path.split('/').nth(3).unwrap();
                json(serde_json::json!({"asset_id": asset, "receipts": self.receipts(asset)}))
            }
            _ => None,
        }
    }

    fn receipts(&self, asset: &str) -> Vec<serde_json::Value> {
        self.held
            .lock()
            .unwrap()
            .iter()
            .enumerate()
            .filter(|(_, blob)| blob.asset == asset)
            .map(|(seq, blob)| {
                let hash = Hash32::from_hex(&blob.hash).unwrap();
                let core = CustodyReceiptCore {
                    version: "custody-receipt/v1".into(),
                    crypto_suite_id: capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
                    protocol_version: PROTOCOL.into(),
                    server_id: "capsule.example".into(),
                    server_key_id: Hash32::from_bytes([0x11; 32]),
                    owner_id: None,
                    receipt_seq: seq as u64 + 1,
                    prior_receipt_hash: None,
                    upload_id: format!("sess-{seq}"),
                    asset_id: blob.asset.clone(),
                    blob_role: blob.role.clone(),
                    ciphertext_hash: hash,
                    size: blob.size,
                    envelope_hash: (blob.role == "provenance").then_some(hash),
                    uploaded_by_user: "someone".into(),
                    uploaded_by_device: None,
                    received_at: blob.received_at.clone(),
                    unknown: std::collections::BTreeMap::default(),
                };
                let receipt = CustodyReceipt {
                    server_sig: attestation_key()
                        .sign(SignedKind::CustodyReceipt, &core.signing_bytes()),
                    core,
                };
                serde_json::from_str::<serde_json::Value>(&crate::testmock::receipt_row(
                    receipt.core.receipt_seq,
                    &receipt.to_canonical_cbor(),
                ))
                .unwrap()
            })
            .collect()
    }

    /// The requests asked since the last call.
    fn take_log(&self) -> Vec<String> {
        std::mem::take(&mut self.log.lock().unwrap())
    }
}

/// An upload server that takes everything, with `custody` beside it.
async fn server(custody: Arc<Custody>) -> MockServer {
    MockServer::start(with_custody(
        custody,
        recording_uploads(Arc::new(Mutex::new(Vec::new()))),
    ))
    .await
}

/// The album keys reach the server before the first upload session opens, the server's keys are
/// pinned for the library, and every blob's verified receipt is kept in it.
#[tokio::test]
async fn an_ffi_push_escrows_the_album_keys_first_and_keeps_the_receipts() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let asset = seal_assets(&workspace, 1).remove(0);
    let custody = Arc::new(Custody::default());
    let server = server(custody.clone()).await;
    let session = login(&server).await;

    let report = session
        .push_asset(workspace.clone(), asset.clone())
        .await
        .unwrap();
    let log = custody.take_log();
    let first = |prefix: &str| log.iter().position(|line| line.starts_with(prefix));
    let escrowed = first("PUT /v1/auth/escrow/albums/").expect("the album's keys are escrowed");
    assert!(
        escrowed < first("POST /v1/upload").expect("the asset is sent"),
        "{log:#?}"
    );

    let asset_id = uuid::Uuid::parse_str(&asset).unwrap();
    let kept = workspace
        .with(|ws| {
            let capture = ws.asset(&asset_id).map(|asset| asset.capture_utc);
            Ok(capsule_library::library::load_receipts(ws.root(), &asset_id, capture).unwrap())
        })
        .unwrap();
    assert_eq!(kept.len(), report.pushed.len());
    let pinned = capsule_library::library::load_pinned_attestation_keys(
        lib.path(),
        &crate::push::custody::server_origin(&server.base_url()).unwrap(),
    )
    .unwrap();
    assert_eq!(pinned.expect("a pin").len(), 1);
}

/// A push of an asset the server already holds asks the server, and opens no session.
#[tokio::test]
async fn an_ffi_push_sends_nothing_the_server_holds() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let asset = seal_assets(&workspace, 1).remove(0);
    let custody = Arc::new(Custody::default());
    let server = server(custody.clone()).await;
    let session = login(&server).await;
    session
        .push_asset(workspace.clone(), asset.clone())
        .await
        .unwrap();
    custody.take_log();

    let again = session.push_asset(workspace, asset).await.unwrap();
    assert!(again.pushed.is_empty());
    let log = custody.take_log();
    assert!(
        !log.iter().any(|line| line == "POST /v1/upload"),
        "{log:#?}"
    );
}

/// An asset whose album's keys the server does not hold stays on the device, under a code an app
/// can show as not yet recoverable.
#[tokio::test]
async fn an_ffi_push_holds_back_an_asset_whose_album_keys_are_not_escrowed() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let asset = seal_assets(&workspace, 1).remove(0);
    let custody = Arc::new(Custody {
        escrows_full: true,
        ..Custody::default()
    });
    let server = server(custody.clone()).await;
    let session = login(&server).await;

    let Err(FfiError::Escrow { code, .. }) = session.push_asset(workspace, asset).await else {
        panic!("the asset is held back");
    };
    assert_eq!(code.as_deref(), Some("album_keys_not_escrowed"));
    let log = custody.take_log();
    assert!(
        !log.iter().any(|line| line == "POST /v1/upload"),
        "{log:#?}"
    );
}

/// A server that no longer publishes a key this library pinned is trusted with nothing: the push
/// ends before any asset is sent.
#[tokio::test]
async fn an_ffi_push_stops_at_a_rewritten_key_history() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let asset = seal_assets(&workspace, 1).remove(0);
    let custody = Arc::new(Custody::default());
    let server = server(custody.clone()).await;
    let session = login(&server).await;
    capsule_library::library::pin_attestation_keys(
        lib.path(),
        &crate::push::custody::server_origin(&server.base_url()).unwrap(),
        &AttestationKeyHistory {
            server_id: "capsule.example".into(),
            keys: vec![AttestationKeyEntry {
                key: HybridSigningKey::from_seed64(&[3u8; 64]).verifying_key(),
                active_from: "2026-01-01T00:00:00Z".into(),
                succession: None,
            }],
        },
    )
    .unwrap();

    assert!(matches!(
        session.push_asset(workspace, asset).await,
        Err(FfiError::Workspace { .. })
    ));
    let log = custody.take_log();
    assert!(
        !log.iter().any(|line| line == "POST /v1/upload"),
        "{log:#?}"
    );
}

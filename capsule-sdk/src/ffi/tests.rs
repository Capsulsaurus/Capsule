//! Host-verifiable smoke for the FFI surface and its workspace verbs.
//!
//! The native (Swift + Kotlin) harnesses drive the same flows against a dev server
//! *through the generated bindings* — that is the platform CI's half and needs native
//! toolchains. This is the Rust-side half of both Done-whens: it exercises the
//! FFI-exposed functions directly (the exact `fn`s and `async fn`s uniffi wraps)
//! against the crate's shared in-process mock server ([`crate::testmock`], the same
//! one the upload, push, album, and directory client tests drive), so the surface is
//! proven wired end to end without a native toolchain.
//!
//! The networked half: login → upload → status, plus the `duplicate_blob`
//! merge and the typed-error paths.
//!
//! The workspace half: the whole critical-path loop —
//! **enroll → album → seal+import → upload → sync-apply** — driven through
//! [`FfiWorkspace`] and [`FfiSession`], plus escrow put/get and device-directory
//! publish. Every verb reaches `capsule-core` for its crypto; what is under test here
//! is the wiring, the shapes, and the verdicts.
//!
//! `sync_pull` rides the generated `GET /v1/sync` operation. The real router is exercised in
//! `capsule-server/tests/sdk_client.rs`; the state it hands back is driven in [`sync`]. The
//! sync-apply test below feeds `apply_sync_entry` the exact three byte strings a feed entry
//! carries, which is the half the workspace verbs own.

use std::sync::Arc;

use capsule_core::crypto::keys::HardwareSignerError;

use super::admission::{
    FfiAdmissionRule, FfiApprovalAnswer, FfiCostClass, FfiOriginalFetch, FfiRequestClass,
};
use super::info::{
    FfiInfoContent, FfiInfoField, FfiInfoSectionId, FfiInfoValue, FfiLengthUnit, length_in_region,
};
use super::workspace::FfiReplacedEscrow;
use super::*;
// One mock server for the whole crate, not one per module: `testmock` replays the real
// wire — statuses, headers, and the `ApiError` JSON with its stable `error.*` codes — and is
// shared with the upload, push, album, and directory client tests.
use crate::net::ConnectionClass;
use crate::testmock::{MockRequest, MockResponse, MockServer};

mod custody;
mod sync;

/// The session handle from a login that finished.
///
/// Panics rather than returning a `Result`: a fixture that answers a second-factor challenge
/// when it meant to answer a token pair has nothing left for the case to assert.
fn finished(outcome: FfiLoginOutcome) -> Arc<FfiSession> {
    match outcome {
        FfiLoginOutcome::Session { session } => session,
        FfiLoginOutcome::SecondFactorRequired { .. } => {
            panic!("the fixture answered a second-factor challenge")
        }
    }
}

const PROTOCOL: &str = capsule_core::crypto::primitives::PROTOCOL_VERSION;

// ─── Fixtures ────────────────────────────────────────────────────────────────

fn token_json() -> String {
    serde_json::json!({
        "access_token": "access-1",
        "refresh_token": "refresh-1",
        "token_type": "Bearer",
        "expires_in": 3600,
    })
    .to_string()
}

fn ffi_request(size: u64) -> FfiUploadRequest {
    FfiUploadRequest {
        size,
        hash: "0".repeat(64),
        content_type: "image/jpeg".into(),
        crypto_suite_id: 1,
        protocol_version: PROTOCOL.into(),
        blob_role: FfiBlobRole::Original,
        manifest_envelope: FfiManifestEnvelope {
            crypto_suite_id: 1,
            protocol_version: PROTOCOL.into(),
            album_id: Some("album-1".into()),
            file_id: "0192f000-0000-7000-8000-000000000001".into(),
            amk_version: 1,
            ciphertext_hash: "0".repeat(64),
            plaintext_size: size,
            chunk_size: 65536,
            key_mode: "derived".into(),
            metadata_blob_hash: None,
            derivative_role: None,
            derivative_format: None,
            created_by_user: "user-1".into(),
            created_by_device: "device-1".into(),
            client_version: "capsule-test/0".into(),
            timestamp: "2026-07-10T00:00:00Z".into(),
            action: "create".into(),
            prior_provenance_hash: None,
            retention_until: None,
        },
        album_id: Some("album-1".into()),
        owner_id: None,
        intent_id: None,
    }
}

// ─── The FFI-exposed flow: login → upload → status ───────────────────────────

/// An app states no protocol date: it reads the one its core speaks, and every request a session
/// makes carries that one.
#[tokio::test]
async fn the_app_reads_the_date_every_request_carries() {
    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&sent);
    let server = MockServer::start(move |req: &MockRequest| {
        seen.lock().unwrap().push((
            req.path.clone(),
            req.header("X-Capsule-Protocol").map(str::to_owned),
        ));
        match req.path.as_str() {
            "/v1/auth/login" => MockResponse::new(200, "OK").json_body(token_json()),
            _ => MockResponse::new(404, "Not Found").json_body(r#"{"error":"no route"}"#),
        }
    })
    .await;
    let client = FfiCapsuleClient::new(
        format!("{}/v1/auth", server.base_url()),
        format!("{}/v1/upload", server.base_url()),
        None,
        None,
    )
    .unwrap();
    let session = finished(
        client
            .login("a@example.com".into(), "pw".into())
            .await
            .unwrap(),
    );
    // An upload waits until the app has said that the path costs nothing.
    session.set_path(FfiPathSnapshot {
        cost: FfiPathCost::Unmetered,
        reachable: true,
        interface: FfiPathInterface::Other,
        power: FfiPowerState::External,
        thermal: FfiThermalState::Nominal,
        background_deadline_ms: None,
    });
    assert!(session.upload(ffi_request(1), vec![7]).await.is_err());
    assert!(
        session
            .sync_pull(server.base_url(), Vec::new(), 1)
            .await
            .is_err()
    );

    assert_eq!(
        core_protocol_version(),
        capsule_core::crypto::primitives::PROTOCOL_VERSION
    );
    let sent = sent.lock().unwrap();
    for path in ["/v1/auth/login", "/v1/upload", "/v1/sync"] {
        assert!(sent.iter().any(|(at, _)| at.starts_with(path)), "{sent:?}");
    }
    for (path, date) in sent.iter() {
        assert_eq!(date.as_deref(), Some(PROTOCOL), "{path}");
    }
}

/// The whole Done-when host-verifiable half: build the FFI client, `login` through
/// the exported entry point to get a session **handle**, `upload` a blob through the
/// handle, then `upload_status` (HEAD) — all against one mock server replaying the
/// real wire. No token ever leaves the handle.
#[tokio::test]
async fn ffi_login_upload_status_round_trip() {
    const SIZE: u64 = 4096;
    let server =
        MockServer::start(
            |req: &MockRequest| match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/v1/auth/login") => MockResponse::new(200, "OK").json_body(token_json()),
                // Fresh upload session (offset 0).
                ("POST", "/v1/upload") => MockResponse::new(201, "Created")
                    .header("X-Capsule-Offset", "0")
                    .json_body(
                        serde_json::json!({
                            "id": "sess-1",
                            "upload_url": "/upload/sess-1",
                            "suggested_chunk_size": 4096,
                        })
                        .to_string(),
                    ),
                // Chunk accepted; no offset header → the client advances by chunk length.
                ("PATCH", "/v1/upload/sess-1") | ("POST", "/v1/auth/logout") => {
                    MockResponse::new(204, "No Content")
                }
                // Status (HEAD): fully received, finalizing.
                ("HEAD", "/v1/upload/sess-1") => MockResponse::new(200, "OK")
                    .header("X-Capsule-Offset", SIZE.to_string())
                    .header("X-Capsule-Content-Length", SIZE.to_string())
                    .header("X-Capsule-Upload-Status", "finalizing"),
                _ => MockResponse::new(404, "Not Found").json_body(r#"{"error":"no route"}"#),
            },
        )
        .await;

    let client = FfiCapsuleClient::new(
        format!("{}/v1/auth", server.base_url()),
        format!("{}/v1/upload", server.base_url()),
        None,
        None,
    )
    .unwrap();

    // login → session handle (tokens stay inside the handle).
    let session = finished(
        client
            .login("a@example.com".into(), "pw".into())
            .await
            .unwrap(),
    );
    let session = on_desktop(session);
    assert!(session.is_authenticated().await);
    let progress = session.transfer_events();

    // upload file through the handle.
    let outcome = session
        .upload(ffi_request(SIZE), vec![7u8; SIZE as usize])
        .await
        .unwrap();
    let session_id = match outcome {
        FfiUploadOutcome::Completed { session_id } => session_id,
        FfiUploadOutcome::AlreadyStored { asset_ref } => panic!("unexpected merge: {asset_ref}"),
    };
    assert_eq!(session_id, "sess-1");

    // The subscription saw the upload step by step, stamped on a clock that never runs back.
    let steps = drain_until_finalize(&progress).await;
    assert!(matches!(
        steps.first(),
        Some(FfiTransferEvent::SessionCreated { session_id, size: SIZE, resume_offset: 0, .. })
            if session_id == "sess-1"
    ));
    assert!(steps.iter().any(|step| matches!(
        step,
        FfiTransferEvent::ChunkAcked {
            acked_offset: SIZE,
            ..
        }
    )));

    // upload status (HEAD) through the handle.
    let status = session
        .upload_status(session_id)
        .await
        .unwrap()
        .expect("session present");
    assert_eq!(status.offset, SIZE);
    assert_eq!(status.total_size, Some(SIZE));
    assert_eq!(status.status, "finalizing");

    // logout clears the handle.
    session.logout().await.unwrap();
    assert!(!session.is_authenticated().await);
}

/// Every event a session's subscription yields up to and including `Finalize`, asserting the
/// stamps never run backwards. Bounded, so a missing `Finalize` fails rather than hangs.
async fn drain_until_finalize(progress: &FfiTransferSubscription) -> Vec<FfiTransferEvent> {
    let mut steps = Vec::new();
    let mut last_stamp = 0;
    loop {
        let item = tokio::time::timeout(std::time::Duration::from_secs(5), progress.next())
            .await
            .expect("the upload published its finalize step");
        let Some(FfiTransferFeedItem::Event { stamped }) = item else {
            panic!("expected an event, got {item:?}");
        };
        assert!(stamped.at_ms >= last_stamp, "stamps run forwards");
        last_stamp = stamped.at_ms;
        let done = matches!(stamped.event, FfiTransferEvent::Finalize { .. });
        steps.push(stamped.event);
        if done {
            return steps;
        }
    }
}

/// A `duplicate_blob` on create resolves through the FFI as the merge outcome, not a
/// transfer — the exact `error.*`-code-switched path the upload client owns.
#[tokio::test]
async fn ffi_upload_surfaces_duplicate_blob_merge() {
    let server = MockServer::start(|req: &MockRequest| match (req.method.as_str(), req.path.as_str())
    {
        ("POST", "/v1/auth/login") => MockResponse::new(200, "OK").json_body(token_json()),
        ("POST", "/v1/upload") => MockResponse::new(409, "Conflict").json_body(
            r#"{"error":"This content is already stored as asset asset-xyz","code":"error.upload.duplicate_blob"}"#,
        ),
        _ => MockResponse::new(404, "Not Found").json_body(r#"{"error":"no route"}"#),
    })
    .await;

    let client = FfiCapsuleClient::new(
        format!("{}/v1/auth", server.base_url()),
        format!("{}/v1/upload", server.base_url()),
        None,
        None,
    )
    .unwrap();
    let session = finished(
        client
            .login("a@example.com".into(), "pw".into())
            .await
            .unwrap(),
    );
    let session = on_desktop(session);
    let progress = session.transfer_events();

    let outcome = session
        .upload(ffi_request(4096), vec![7u8; 4096])
        .await
        .unwrap();
    match outcome {
        FfiUploadOutcome::AlreadyStored { asset_ref } => assert_eq!(asset_ref, "asset-xyz"),
        FfiUploadOutcome::Completed { .. } => panic!("expected a merge, not a transfer"),
    }
    // The merge is the one step the subscription saw.
    let item = progress.next().await;
    assert!(matches!(
        item,
        Some(FfiTransferFeedItem::Event {
            stamped: FfiStampedTransferEvent {
                event: FfiTransferEvent::Merged { ref asset_ref, .. },
                ..
            },
        }) if asset_ref == "asset-xyz"
    ));
}

/// Login failure maps to a typed `FfiError::Auth` carrying the stable catalog code
/// (which clients localize) — never a bare status.
#[tokio::test]
async fn ffi_login_invalid_credentials_carries_catalog_code() {
    let server =
        MockServer::start(
            |req: &MockRequest| match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/v1/auth/login") => MockResponse::new(401, "Unauthorized")
                    .json_body(r#"{"error":"Invalid credentials"}"#),
                _ => MockResponse::new(404, "Not Found").json_body(r#"{"error":"no route"}"#),
            },
        )
        .await;

    let client = FfiCapsuleClient::new(
        format!("{}/v1/auth", server.base_url()),
        format!("{}/v1/upload", server.base_url()),
        None,
        None,
    )
    .unwrap();

    // The Ok type (`Arc<FfiSession>`) is not Debug, so match rather than `unwrap_err`.
    match client.login("a@example.com".into(), "bad".into()).await {
        Err(FfiError::Auth { code, .. }) => assert_eq!(
            code.as_deref(),
            Some(capsule_i18n::error_codes::AUTH_INVALID_CREDENTIALS)
        ),
        Err(other) => panic!("expected FfiError::Auth, got {other:?}"),
        Ok(_) => panic!("expected invalid-credentials to fail"),
    }
}

/// A bad base URL is rejected at construction as `InvalidArgument`, before any call.
#[test]
fn ffi_client_rejects_invalid_base_url() {
    // `Arc<FfiCapsuleClient>` (the Ok type) is not Debug, so match rather than
    // `unwrap_err`.
    match FfiCapsuleClient::new("not a url".into(), "also bad".into(), None, None) {
        Err(FfiError::InvalidArgument { .. }) => {}
        Err(other) => panic!("expected InvalidArgument, got {other:?}"),
        Ok(_) => panic!("expected an invalid-base-url rejection"),
    }
}

/// A derivative's role/format pair survives both `FfiManifestEnvelope` conversions, so a
/// derivative upload that crosses the FFI still declares what the server's gate requires.
#[test]
fn ffi_manifest_envelope_carries_the_derivative_pair_both_ways() {
    let mut ffi = ffi_request(4096).manifest_envelope;
    ffi.derivative_role = Some("thumbnail".into());
    ffi.derivative_format = Some("image/jxl".into());

    let sdk = ManifestEnvelope::from(ffi);
    assert_eq!(
        sdk.derivative_role.as_option().map(String::as_str),
        Some("thumbnail")
    );
    assert_eq!(
        sdk.derivative_format.as_option().map(String::as_str),
        Some("image/jxl")
    );

    let back = FfiManifestEnvelope::from(sdk);
    assert_eq!(back.derivative_role.as_deref(), Some("thumbnail"));
    assert_eq!(back.derivative_format.as_deref(), Some("image/jxl"));
}

/// A sidecar with an as-imported capture time and, when `corrected` is given, a user correction
/// in `capture_timestamp_user`.
fn sidecar_with_capture(corrected: Option<&str>) -> capsule_core::sidecar::SidecarV1 {
    use capsule_core::metadata::crdt::{Lww, LwwLatest, OrSet, Stamp};
    use capsule_core::sidecar::{Regions, SIDECAR_SCHEMA_V1, SidecarV1};

    let mut capture_timestamp_user = Lww::new();
    if let Some(corrected) = corrected {
        capture_timestamp_user.set(
            corrected.to_string(),
            Stamp::new(1, "2026-06-01T00:00:00Z", uuid::Uuid::from_u128(0xD1)),
        );
    }
    SidecarV1 {
        sidecar_schema: SIDECAR_SCHEMA_V1,
        crypto_suite_id: capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
        uuid: uuid::Uuid::from_u128(0x7777),
        hash: capsule_core::crypto::hash::Hash32([0xAB; 32]),
        capture_timestamp: "2021-06-01T12:00:00Z".into(),
        capture_timestamp_user,
        import_timestamp: "2026-05-31T11:00:00Z".into(),
        content_type: "image/jpeg".into(),
        dimensions: None,
        lqip: None,
        tags_user: OrSet::new(),
        tags_ai: OrSet::new(),
        caption: Lww::new(),
        rating: LwwLatest::new(),
        stack_membership: Lww::new(),
        attached_to: Lww::new(),
        regions: Regions::new(),
        cull: Lww::new(),
        hidden: Lww::new(),
        copied_from: None,
        copied_files: Default::default(),
        capture_tz: None,
        capture_source: None,
        camera_id: None,
        capture_settings: None,
        media_subtype: None,
        video: None,
        original_filename: None,
        source_times: None,
        device_id: uuid::Uuid::from_u128(0xD1),
        session_id: uuid::Uuid::from_u128(0x5E),
        gps: None,
        gps_capture: None,
        gps_user: Lww::new(),
        provenance_chain_hash: None,
        signed_by_user: None,
        signed_by_device: None,
        unknown: std::collections::BTreeMap::new(),
        signature: None,
    }
}

/// The record an app upserts dates the asset by the user's correction when the sidecar carries
/// one, and by the as-imported capture time otherwise.
#[test]
fn ffi_asset_metadata_reports_the_effective_capture_time() {
    let corrected = FfiAssetMetadata::from(sidecar_with_capture(Some("2001-09-09T01:46:40Z")));
    assert_eq!(corrected.capture_timestamp, "2001-09-09T01:46:40Z");

    let imported = FfiAssetMetadata::from(sidecar_with_capture(None));
    assert_eq!(imported.capture_timestamp, "2021-06-01T12:00:00Z");
}

// ─── the workspace verbs ───────────────────────────────────────────────

/// The app's build identity every manifest this workspace authors reports.
fn client_build() -> FfiClientBuild {
    FfiClientBuild {
        client_id: "capsule-ffi-test".into(),
        semver: "0.0.1".into(),
    }
}

/// A workspace enrolled at a fresh temp root. `LowRam` is the cheapest sanctioned
/// Argon2id tier; the FFI constructors deliberately expose only real tiers, so the test
/// pays one real password hash rather than reaching behind the surface.
fn enroll(root: &std::path::Path) -> Arc<FfiWorkspace> {
    FfiWorkspace::create(
        root.to_string_lossy().into_owned(),
        b"test-passphrase".to_vec(),
        FfiDeviceTier::LowRam,
        client_build(),
    )
    .expect("enrollment succeeds")
}

/// The mock the flow tests drive: login, an upload session per blob (the ladder opens
/// one `POST /upload` for the metadata blob and one for the original), plus the escrow
/// and device-directory endpoints.
///
/// The escrow endpoints are **stateful** — a `PUT` stores the bytes verbatim and a `GET`
/// serves them back, exactly as the single-active-escrow contract says — so `escrow_put`
/// and `escrow_get` can be asserted as a real round trip rather than two isolated calls.
///
/// They are served on `/v1/auth/escrow` under the API root, which is the path the committed
/// document declares and the generated client therefore requests. The `PUT` answers a JSON
/// `StoreEscrowResponse` and the empty-escrow `GET` answers an RFC 9457 problem, because a
/// generated operation decodes both — a bare `204` or a body-less `404` would arrive as a
/// decode failure rather than as the typed outcome this test is asserting.
async fn flow_server() -> MockServer {
    let escrow: Arc<std::sync::Mutex<Vec<u8>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    MockServer::start(
        move |req: &MockRequest| match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/v1/auth/login") => MockResponse::new(200, "OK").json_body(token_json()),
            ("POST", "/v1/upload") => MockResponse::new(201, "Created")
                .header("X-Capsule-Offset", "0")
                .json_body(
                    serde_json::json!({
                        "id": "sess-1",
                        "upload_url": "/upload/sess-1",
                        "suggested_chunk_size": 262_144,
                    })
                    .to_string(),
                ),
            ("PATCH", "/v1/upload/sess-1") => MockResponse::new(204, "No Content"),
            ("PUT", "/api/v1/auth/escrow") => {
                let replaced = if let Ok(mut stored) = escrow.lock() {
                    let replaced = !stored.is_empty();
                    stored.clone_from(&req.body);
                    replaced
                } else {
                    false
                };
                MockResponse::new(200, "OK").json_body(
                    serde_json::json!({
                        "stored_at": "2026-01-01T00:00:00Z",
                        "replaced": replaced,
                        "generation": 1,
                    })
                    .to_string(),
                )
            }
            ("GET", "/api/v1/auth/escrow") => {
                let stored = escrow.lock().map_or_default(|s| s.clone());
                if stored.is_empty() {
                    // Nothing enrolled yet — the typed `NotEnrolled` path.
                    MockResponse::new(404, "Not Found").json_body(
                        serde_json::json!({
                            "type": "about:blank",
                            "title": "Not found",
                            "status": 404,
                            "detail": "no escrow has been stored for this account",
                            "code": "error.escrow.not_stored",
                        })
                        .to_string(),
                    )
                } else {
                    let mut response = MockResponse::new(200, "OK")
                        .header("Content-Type", "application/octet-stream");
                    response.body = stored;
                    response
                }
            }
            // As the real server does, a publish without the identity key is a `400`: the
            // document carries the key's signature but not the key.
            ("POST", "/api/v1/auth/devices/directory") => {
                if req.header("X-Capsule-Identity-Key").is_some() {
                    MockResponse::new(200, "OK").json_body(r#"{"directory_version":1}"#)
                } else {
                    MockResponse::new(400, "Bad Request")
                }
            }
            _ => MockResponse::new(404, "Not Found").json_body(r#"{"error":"no route"}"#),
        },
    )
    .await
}

/// **The workspace half's end-to-end flow.** One flow, through the FFI types only:
///
/// 1. **enroll** — `FfiWorkspace::create` mints the account, device key, signed device
///    directory, and durable album keystore at a fresh root;
/// 2. **album** — `ensure_album` mints AMK_v1, its write-tier and admin keys, and an
///    attested authority;
/// 3. **seal + import** — `seal_asset` takes bytes (as PhotoKit would hand them over),
///    STREAM-encrypts, signs the create manifest, seals the signed sidecar into its
///    metadata blob, and self-verifies through the `verify_asset` chokepoint;
/// 4. **upload** — `upload_blobs` projects that asset into `POST /upload` bodies in
///    ladder order and `FfiSession::upload` drives each against the mock server;
/// 5. **sync-apply** — the very bytes a feed entry carries for this asset are fed back
///    through `apply_sync_entry`, which re-runs the chokepoint and returns the
///    decrypted, signature-checked facts a catalog upserts.
///
/// Step 5 passes `local_chain_head: None` because it models the *receiving* catalog — a
/// device that has never seen this asset. Feeding the head back makes the same entry a
/// replay, which the last assertion pins.
#[tokio::test]
async fn ffi_enroll_album_seal_upload_sync_apply_round_trip() {
    const PLAINTEXT: &[u8] = b"\xFF\xD8\xFF\xE0 photo bytes handed over by the platform";

    let lib = tempfile::TempDir::new().unwrap();
    let server = flow_server().await;

    // 1. Enroll.
    let workspace = enroll(lib.path());
    assert!(!workspace.user_id().unwrap().is_empty());
    assert!(!workspace.device_id().unwrap().is_empty());
    // The signed device directory exists from enrollment — it is what makes this
    // device's signatures resolvable to anyone else.
    assert!(!workspace.signed_device_directory().unwrap().is_empty());

    // 2. Album. `ensure_album` over the derived default id is the first-run verb, and it
    //    is idempotent across relaunches where `create_album` would refuse.
    let album = workspace
        .ensure_album(workspace.default_album_id().unwrap(), "Camera Roll".into())
        .unwrap();
    assert_eq!(workspace.albums().unwrap().len(), 1);

    // 3. Seal + import.
    let asset = workspace
        .seal_asset(album.clone(), "IMG_0042.JPG".into(), PLAINTEXT.to_vec())
        .unwrap();
    assert!(matches!(
        workspace.verify_asset(asset.clone()).unwrap(),
        FfiVerifyOutcome::Accept
    ));
    assert_eq!(workspace.read_plaintext(asset.clone()).unwrap(), PLAINTEXT);

    // 4. Upload, in ladder order, through the session handle.
    let session = FfiCapsuleClient::new(
        format!("{}/v1/auth", server.base_url()),
        format!("{}/v1/upload", server.base_url()),
        None,
        None,
    )
    .unwrap()
    .login("a@example.com".into(), "pw".into())
    .await
    .map(finished)
    .unwrap();
    let session = on_desktop(session);

    let blobs = workspace.upload_blobs(asset.clone()).unwrap();
    assert_eq!(
        blobs.iter().map(|b| b.tier.as_str()).collect::<Vec<_>>(),
        vec!["index", "index", "original"],
        "T0 is two blobs — provenance then metadata, the pair the server needs before it may \
         publish the asset — and precedes T2; no derivatives without a codec"
    );
    assert!(
        matches!(
            (
                &blobs[0].request.blob_role,
                &blobs[1].request.blob_role,
                &blobs[2].request.blob_role,
            ),
            (
                FfiBlobRole::Provenance,
                FfiBlobRole::Metadata,
                FfiBlobRole::Original
            )
        ),
        "the index tier is provenance then metadata; the original is T2"
    );
    // Keep the wire bytes the feed would carry for this asset before consuming the blobs.
    let metadata_blob = blobs[1].bytes.clone();
    let ciphertext = blobs[2].bytes.clone();
    for blob in blobs {
        // Every envelope names *this* blob's content address (the server's invariant-15
        // consistency rule) while carrying the head manifest's fields verbatim.
        assert_eq!(blob.request.manifest_envelope.ciphertext_hash, blob.hash);
        assert_eq!(blob.request.manifest_envelope.file_id, asset);
        assert_eq!(blob.request.album_id.as_deref(), Some(album.as_str()));
        match session.upload(blob.request, blob.bytes).await.unwrap() {
            FfiUploadOutcome::Completed { session_id } => assert_eq!(session_id, "sess-1"),
            FfiUploadOutcome::AlreadyStored { asset_ref } => {
                panic!("unexpected merge: {asset_ref}")
            }
        }
    }

    // 5. Sync-apply: exactly the three byte strings a feed entry carries.
    let album_bytes = uuid::Uuid::parse_str(&album).unwrap().as_bytes().to_vec();
    // The feed carries the provenance record, not the bare manifest — the record is what the
    // server's chain head hashes and what `apply_sync_entry` decodes.
    let manifest_cbor = workspace.provenance_head(asset.clone()).unwrap();
    let entry = || FfiSyncEntry {
        album_id: album_bytes.clone(),
        manifest_cbor: manifest_cbor.clone(),
        metadata_blob: metadata_blob.clone(),
        original_ciphertext: ciphertext.clone(),
        local_chain_head: None,
    };

    // Nothing it needs is missing, and an entry of an album that is not here waits for it.
    let waits = |album: Vec<u8>| workspace.sync_entry_waits_for(album, manifest_cbor.clone());
    assert!(waits(album_bytes.clone()).unwrap().is_none());
    match waits(vec![7; 16]).unwrap() {
        Some(FfiSyncApplyOutcome::Quarantined { reason, .. }) => assert_eq!(reason, "UnknownAlbum"),
        other => panic!("expected it to wait for its album, got {other:?}"),
    }
    assert!(waits(vec![7; 3]).is_err());

    let facts = match workspace.apply_sync_entry(entry()).unwrap() {
        FfiSyncApplyOutcome::Applied { facts } => facts,
        other => panic!("expected the entry to apply, got {other:?}"),
    };
    assert_eq!(facts.asset_id, asset);
    assert_eq!(facts.album_id, album);
    assert_eq!(facts.action, "create");
    assert_eq!(facts.amk_version, 1);
    assert_eq!(facts.plaintext_size, PLAINTEXT.len() as u64);
    // The metadata blob really was opened: these fields exist only inside it.
    let metadata = facts
        .metadata
        .as_ref()
        .expect("a create carries decrypted metadata");
    assert_eq!(metadata.content_type, "image/jpeg");
    assert_eq!(metadata.sidecar_schema, 1);
    assert!(!metadata.capture_timestamp.is_empty());
    assert_eq!(facts.provenance_head.len(), 32);

    // Replaying the same entry against a catalog that now holds it is quarantined by the
    // chokepoint — never silently re-applied.
    let replay = FfiSyncEntry {
        local_chain_head: Some(facts.provenance_head.clone()),
        ..entry()
    };
    match workspace.apply_sync_entry(replay).unwrap() {
        FfiSyncApplyOutcome::Quarantined { reason, .. } => {
            assert_eq!(reason, "Rejected.Replayed");
        }
        other => panic!("expected a replay quarantine, got {other:?}"),
    }
}

/// #998: `albums()` hands every app the one album order, so no app sorts its own: the album
/// with the most recent visible asset first, an empty album by its UUIDv7 creation time, and
/// the derived default album (whose id carries no time) last while it is empty.
#[test]
fn ffi_albums_are_listed_by_their_most_recent_asset() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let minted_at =
        |secs| uuid::Uuid::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, secs, 0)).to_string();
    let older = workspace
        .ensure_album(minted_at(1_000_000_000), "Older".into())
        .unwrap();
    let newer = workspace
        .ensure_album(minted_at(1_100_000_000), "Newer".into())
        .unwrap();
    let default = workspace
        .ensure_album(workspace.default_album_id().unwrap(), "Camera Roll".into())
        .unwrap();
    let order = |ws: &FfiWorkspace| -> Vec<String> {
        ws.albums()
            .unwrap()
            .into_iter()
            .map(|a| a.album_id)
            .collect()
    };
    assert_eq!(
        order(&workspace),
        vec![newer.clone(), older.clone(), default.clone()]
    );

    // An asset without EXIF is dated by the import clock, later than either album's creation.
    workspace
        .seal_asset(
            older.clone(),
            "shot.jpg".into(),
            b"\xFF\xD8\xFF order".to_vec(),
        )
        .unwrap();
    assert_eq!(order(&workspace), vec![older, newer, default]);
}

/// A tampered original quarantines with the chokepoint's own reason code rather than
/// erroring — one hostile feed row must not abort a sync page.
#[tokio::test]
async fn ffi_sync_apply_quarantines_a_tampered_entry() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let album = workspace.create_album("Trip".into()).unwrap();
    let asset = workspace
        .seal_asset(
            album.clone(),
            "shot.jpg".into(),
            b"\xFF\xD8\xFF bytes".to_vec(),
        )
        .unwrap();

    let blobs = workspace.upload_blobs(asset.clone()).unwrap();
    let mut ciphertext = blobs[1].bytes.clone();
    ciphertext[0] ^= 0xFF;

    let outcome = workspace
        .apply_sync_entry(FfiSyncEntry {
            album_id: uuid::Uuid::parse_str(&album).unwrap().as_bytes().to_vec(),
            manifest_cbor: workspace.provenance_head(asset).unwrap(),
            metadata_blob: blobs[0].bytes.clone(),
            original_ciphertext: ciphertext,
            local_chain_head: None,
        })
        .unwrap();
    match outcome {
        FfiSyncApplyOutcome::Quarantined { reason, .. } => {
            assert_eq!(reason, "Rejected.CiphertextHashMismatch");
        }
        other => panic!("expected a quarantine, got {other:?}"),
    }
}

/// A record from a newer writer reaches the app as the stable `NewerVersion`
/// code with both versions in the detail, never as `MalformedManifest` and never applied.
#[tokio::test]
async fn ffi_sync_apply_quarantines_a_newer_record_version() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let album = workspace.create_album("Trip".into()).unwrap();
    let asset = workspace
        .seal_asset(
            album.clone(),
            "shot.jpg".into(),
            b"\xFF\xD8\xFF bytes".to_vec(),
        )
        .unwrap();
    let blobs = workspace.upload_blobs(asset.clone()).unwrap();

    // Canonical CBOR sorts `version` first, so the record's leading key is the text
    // `version` followed by its current value; bump that one byte to the next version.
    let current = u8::try_from(capsule_core::crypto::provenance::PROVENANCE_RECORD_VERSION)
        .expect("the current record version fits a one-byte CBOR integer");
    let mut leading = vec![0x67];
    leading.extend_from_slice(b"version");
    leading.push(current);
    let mut manifest_cbor = workspace.provenance_head(asset).unwrap();
    let at = manifest_cbor
        .windows(leading.len())
        .position(|w| w == leading.as_slice())
        .expect("the record carries a leading version key");
    assert_eq!(at, 1, "version is the record's first key");
    manifest_cbor[at + leading.len() - 1] = current + 1;

    let outcome = workspace
        .apply_sync_entry(FfiSyncEntry {
            album_id: uuid::Uuid::parse_str(&album).unwrap().as_bytes().to_vec(),
            manifest_cbor,
            metadata_blob: blobs[0].bytes.clone(),
            original_ciphertext: blobs[1].bytes.clone(),
            local_chain_head: None,
        })
        .unwrap();
    match outcome {
        FfiSyncApplyOutcome::Quarantined { reason, detail } => {
            assert_eq!(reason, "NewerVersion");
            assert_eq!(
                detail.as_deref(),
                Some(
                    format!(
                        "record version {} is newer than this build reads ({current})",
                        current + 1
                    )
                    .as_str()
                )
            );
        }
        other => panic!("expected an unsupported-version quarantine, got {other:?}"),
    }
}

// ─── Bounded-memory push and fetch of originals ─────────────────────────────

/// One chunk the mock upload server received: the session it belongs to, the offset it
/// declared, and its body.
type ReceivedChunk = (String, u64, Vec<u8>);

/// An upload mock that opens a distinct session per `POST /upload` and records every chunk,
/// so a test can reassemble one blob and measure the largest window the client sent.
async fn recording_upload_server(chunks: Arc<std::sync::Mutex<Vec<ReceivedChunk>>>) -> MockServer {
    MockServer::start(custody::with_custody(
        Arc::default(),
        recording_uploads(chunks),
    ))
    .await
}

/// The upload half of [`recording_upload_server`].
fn recording_uploads(
    chunks: Arc<std::sync::Mutex<Vec<ReceivedChunk>>>,
) -> impl Fn(&MockRequest) -> MockResponse + Send + Sync + 'static {
    let sessions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    move |req: &MockRequest| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v1/auth/login") => MockResponse::new(200, "OK").json_body(token_json()),
        ("POST", "/v1/upload") => {
            let id = format!(
                "sess-{}",
                sessions.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            );
            MockResponse::new(201, "Created")
                .header("X-Capsule-Offset", "0")
                .json_body(
                    serde_json::json!({
                        "id": id,
                        "upload_url": format!("/upload/{id}"),
                        "suggested_chunk_size": 262_144,
                    })
                    .to_string(),
                )
        }
        ("PATCH", path) if path.starts_with("/v1/upload/sess-") => {
            let offset = req
                .header("X-Capsule-Offset")
                .and_then(|o| o.parse().ok())
                .unwrap_or(u64::MAX);
            let session = path.trim_start_matches("/v1/upload/").to_string();
            if let Ok(mut chunks) = chunks.lock() {
                chunks.push((session, offset, req.body.clone()));
            }
            MockResponse::new(204, "No Content")
        }
        _ => MockResponse::new(404, "Not Found").json_body(r#"{"error":"no route"}"#),
    }
}

async fn login(server: &MockServer) -> Arc<FfiSession> {
    FfiCapsuleClient::new(
        format!("{}/v1/auth", server.base_url()),
        format!("{}/v1/upload", server.base_url()),
        None,
        None,
    )
    .unwrap()
    .login("a@example.com".into(), "pw".into())
    .await
    .map(finished)
    .unwrap()
}

/// `session`, told it is on a desktop's own connection: an app that reported nothing sends no
/// original.
fn on_desktop(session: Arc<FfiSession>) -> Arc<FfiSession> {
    session.set_path(FfiPathSnapshot {
        cost: FfiPathCost::Unmetered,
        reachable: true,
        interface: FfiPathInterface::Other,
        power: FfiPowerState::External,
        thermal: FfiThermalState::Nominal,
        background_deadline_ms: None,
    });
    session
}

/// A JPEG-tagged plaintext of `len` bytes no codec decodes, so the bundle is the index tier
/// and the original alone.
fn original_plaintext(len: usize) -> Vec<u8> {
    let mut bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    bytes[..3].copy_from_slice(b"\xFF\xD8\xFF");
    bytes
}

/// **The bounded-memory push.** `push_asset` drives a sealed asset's whole ladder inside the
/// SDK, and the original reaches the wire in windows: every chunk the server receives is at
/// most the upload strategy's 1 MiB ceiling for an original of this size class, the same
/// ceiling for a 2 MiB and a 6 MiB original, and each original is several times larger than
/// the largest chunk. The reassembled chunks hash to the original's content address, so the
/// windows are the signed ciphertext, in order, with nothing missing.
#[tokio::test]
async fn ffi_push_asset_streams_the_original_in_bounded_windows() {
    const WINDOW_CEILING: usize = 1024 * 1024;

    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let album = workspace
        .ensure_album(workspace.default_album_id().unwrap(), "Camera Roll".into())
        .unwrap();
    let chunks = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = recording_upload_server(chunks.clone()).await;
    let session = on_desktop(login(&server).await);

    for len in [2 * 1024 * 1024, 6 * 1024 * 1024] {
        let asset = workspace
            .seal_asset(
                album.clone(),
                "IMG_0042.JPG".into(),
                original_plaintext(len),
            )
            .unwrap();
        chunks.lock().unwrap().clear();

        let report = session
            .push_asset(workspace.clone(), asset.clone())
            .await
            .unwrap();
        assert_eq!(report.asset_id, asset);
        assert_eq!(
            report
                .pushed
                .iter()
                .map(|b| b.tier.as_str())
                .collect::<Vec<_>>(),
            vec!["index", "index", "original"],
            "the ladder is provenance and metadata, then the original"
        );
        let original = &report.pushed[2];
        let FfiUploadOutcome::Completed { session_id } = &original.outcome else {
            panic!("the original transferred rather than merged");
        };

        let received = chunks.lock().unwrap().clone();
        let mut original_chunks: Vec<&ReceivedChunk> = received
            .iter()
            .filter(|(s, _, _)| s == session_id)
            .collect();
        // An original verifies what it re-derives, so its ranges go out several at once and
        // may arrive in any order; ordered by offset they must tile the ciphertext exactly.
        original_chunks.sort_by_key(|(_, offset, _)| *offset);
        let mut reassembled = Vec::new();
        for (_, offset, body) in &original_chunks {
            assert_eq!(
                *offset,
                reassembled.len() as u64,
                "the ranges tile the ciphertext with no gap or overlap"
            );
            reassembled.extend_from_slice(body);
        }
        let largest = original_chunks
            .iter()
            .map(|(_, _, body)| body.len())
            .max()
            .unwrap();
        assert!(
            reassembled.len() >= len,
            "the ciphertext covers the plaintext"
        );
        assert_eq!(
            capsule_core::crypto::hash::hash_bytes(&reassembled).to_hex(),
            original.hash,
            "the windows reassemble to the signed ciphertext"
        );
        assert!(
            largest <= WINDOW_CEILING,
            "a {len}-byte original went out in a {largest}-byte chunk"
        );
        assert!(
            reassembled.len() > 2 * largest,
            "the original ({} bytes) is several times its largest chunk ({largest})",
            reassembled.len()
        );
        assert!(report.bytes >= reassembled.len() as u64);
    }
}

/// **The path the app reports plans the push.** On a metered cellular path the push is staged:
/// the index tier publishes the asset and the original waits, where the hard-coded unmetered
/// class used to send it. Back on an unmetered path the next push sends the original.
#[tokio::test]
async fn ffi_push_asset_plans_from_the_reported_path() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let album = workspace
        .ensure_album(workspace.default_album_id().unwrap(), "Camera Roll".into())
        .unwrap();
    let chunks = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = recording_upload_server(chunks.clone()).await;
    let session = login(&server).await;

    let desktop = FfiPathSnapshot {
        cost: FfiPathCost::Unmetered,
        reachable: true,
        interface: FfiPathInterface::Other,
        power: FfiPowerState::External,
        thermal: FfiThermalState::Nominal,
        background_deadline_ms: None,
    };
    let unreported = workspace
        .seal_asset(
            album.clone(),
            "IMG_0042.JPG".into(),
            original_plaintext(64 * 1024),
        )
        .unwrap();
    let report = session
        .push_asset(workspace.clone(), unreported)
        .await
        .unwrap();
    assert!(
        report.pushed.iter().all(|b| b.tier == "index"),
        "an app that never reported its path spends no metered data on originals"
    );
    assert_eq!(report.deferred, 1);
    assert_eq!(
        session.set_path(desktop),
        2,
        "the first report replaces the metered assumption"
    );
    let cellular = FfiPathSnapshot {
        cost: FfiPathCost::Metered,
        interface: FfiPathInterface::Cellular,
        ..desktop
    };
    assert_eq!(
        session.set_path(cellular),
        3,
        "a new path is a new generation"
    );
    assert_eq!(
        session.set_path(FfiPathSnapshot {
            power: FfiPowerState::Battery,
            ..cellular
        }),
        3,
        "a power change is the same path"
    );

    let asset = workspace
        .seal_asset(album, "IMG_0043.JPG".into(), original_plaintext(64 * 1024))
        .unwrap();
    let report = session
        .push_asset(workspace.clone(), asset.clone())
        .await
        .unwrap();
    assert_eq!(
        report
            .pushed
            .iter()
            .map(|b| b.tier.as_str())
            .collect::<Vec<_>>(),
        vec!["index", "index"],
        "the original waits for an unmetered path"
    );
    assert_eq!(report.deferred, 1);
    assert!(
        has_upload_guard(&workspace, &asset),
        "a deferred original keeps its source guard: it is still to be sent under its nonces"
    );

    assert_eq!(session.set_path(desktop), 4);
    let report = session
        .push_asset(workspace.clone(), asset.clone())
        .await
        .unwrap();
    assert!(
        report.pushed.iter().any(|b| b.tier == "original"),
        "the original goes once the path allows it"
    );
    assert_eq!(report.deferred, 0);
    assert!(
        !has_upload_guard(&workspace, &asset),
        "a push with every blob completed and none deferred releases the source guard"
    );
}

/// **The user's rule reaches the push.** With backup allowed on a metered path the original goes,
/// and the rule taken back holds the next one.
#[tokio::test]
async fn ffi_push_asset_honours_the_users_rule_for_backup() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let album = workspace
        .ensure_album(workspace.default_album_id().unwrap(), "Camera Roll".into())
        .unwrap();
    let server = recording_upload_server(Arc::default()).await;
    let session = login(&server).await;
    // The session was never told its path, which counts as a metered one.
    for (rule, deferred) in [(FfiAdmissionRule::Allow, 0), (FfiAdmissionRule::Deny, 1)] {
        session.set_admission_rule(FfiRequestClass::Backup, FfiCostClass::Metered, rule);
        let asset = workspace
            .seal_asset(
                album.clone(),
                format!("IMG_{deferred}.JPG"),
                original_plaintext(64 * 1024 + deferred as usize),
            )
            .unwrap();
        let report = session.push_asset(workspace.clone(), asset).await.unwrap();
        assert_eq!(report.deferred, deferred, "{rule:?}");
        assert_eq!(
            report.pushed.iter().any(|blob| blob.tier == "original"),
            deferred == 0,
            "{rule:?}"
        );
    }
}

/// Whether `asset`'s original has an upload source guard recorded in `workspace`'s catalog.
fn has_upload_guard(workspace: &FfiWorkspace, asset: &str) -> bool {
    let asset_id = uuid::Uuid::parse_str(asset).unwrap();
    workspace
        .with(|ws| Ok(ws.has_upload_guard(&asset_id)?))
        .unwrap()
}

/// **`upload_blobs` leaves the guard behind.** It does not learn whether the blobs were sent, and
/// the guard is what tells the library later that they may have been.
#[tokio::test]
async fn ffi_upload_blobs_keeps_the_mark_that_the_asset_may_be_sent() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let album = workspace.create_album("Trip".into()).unwrap();
    let asset = workspace
        .seal_asset(album, "shot.jpg".into(), original_plaintext(64 * 1024))
        .unwrap();
    workspace.bundle(&asset).unwrap();
    assert!(
        has_upload_guard(&workspace, &asset),
        "building a bundle records the guard"
    );

    let blobs = workspace.upload_blobs(asset.clone()).unwrap();
    assert!(blobs.iter().any(|blob| blob.tier == "original"));
    assert!(
        has_upload_guard(&workspace, &asset),
        "nobody says what becomes of the blobs, so the asset counts as sent"
    );
}

/// **The upload client sizes chunks for the plan's class.** Once the detector promotes the
/// link to `adverse`, every upload client the session builds targets the shorter chunk
/// request duration.
#[tokio::test]
async fn ffi_upload_client_follows_the_plans_class() {
    let chunks = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = recording_upload_server(chunks).await;
    let session = on_desktop(login(&server).await);
    assert_eq!(
        session.upload_client().connection_class(),
        ConnectionClass::Unmetered
    );
    for _ in 0..3 {
        session.path.record(crate::net::TransferSignal::Reset);
    }
    assert_eq!(
        session.upload_client().connection_class(),
        ConnectionClass::Adverse,
        "a promoted link shortens the chunk requests"
    );
}

/// An unknown asset is refused before any request, and a malformed id is the caller's.
#[tokio::test]
async fn ffi_push_asset_refuses_an_unknown_asset() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let chunks = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = recording_upload_server(chunks.clone()).await;
    let session = login(&server).await;

    match session
        .push_asset(workspace.clone(), "not-a-uuid".into())
        .await
    {
        Err(FfiError::InvalidArgument { .. }) => {}
        other => panic!("expected InvalidArgument, got {:?}", other.err()),
    }
    match session
        .push_asset(workspace, uuid::Uuid::now_v7().to_string())
        .await
    {
        Err(FfiError::Workspace { .. }) => {}
        other => panic!("expected a workspace error, got {:?}", other.err()),
    }
    assert!(
        chunks.lock().unwrap().is_empty(),
        "nothing reached the wire"
    );
}

// ─── Pushing several assets through one lane ────────────────────────────────

/// One request the lane mock received: a session's create or one of its chunks, and the asset
/// (`manifest_envelope.file_id`) the session is for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LaneRequest {
    Create(String),
    Chunk(String),
}

/// An upload mock that opens a distinct session per create, acknowledges every chunk whole, and
/// records each request in arrival order. Every create answers only after `create_delay`, so
/// creates sent together all land before any of their sessions moves a byte. A blob of the
/// asset `refuse` names is refused at finalization with `error.upload.envelope_rejected` — the
/// answer a stale-epoch create meets.
async fn lane_upload_server(
    create_delay: std::time::Duration,
    refuse: Option<String>,
) -> (MockServer, Arc<std::sync::Mutex<Vec<LaneRequest>>>) {
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = log.clone();
    let sessions: std::sync::Mutex<std::collections::HashMap<String, (String, u64)>> =
        std::sync::Mutex::default();
    let server = MockServer::start(custody::with_custody(
        Arc::default(),
        move |req: &MockRequest| match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/v1/auth/login") => MockResponse::new(200, "OK").json_body(token_json()),
            ("POST", "/v1/upload") => {
                let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                let asset = body["manifest_envelope"]["file_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let size = body["size"].as_u64().unwrap();
                let mut sessions = sessions.lock().unwrap();
                let id = format!("sess-{}", sessions.len());
                sessions.insert(id.clone(), (asset.clone(), size));
                seen.lock().unwrap().push(LaneRequest::Create(asset));
                MockResponse::new(201, "Created")
                    .header("X-Capsule-Offset", "0")
                    .json_body(
                        serde_json::json!({
                            "id": id,
                            "upload_url": format!("/upload/{id}"),
                            "suggested_chunk_size": 262_144,
                        })
                        .to_string(),
                    )
                    .after(create_delay)
            }
            ("PATCH", path) if path.starts_with("/v1/upload/sess-") => {
                let id = path.trim_start_matches("/v1/upload/");
                let (asset, size) = sessions.lock().unwrap()[id].clone();
                seen.lock().unwrap().push(LaneRequest::Chunk(asset.clone()));
                let offset: u64 = req
                    .header("X-Capsule-Offset")
                    .and_then(|o| o.parse().ok())
                    .unwrap_or(0);
                let next = offset + req.body.len() as u64;
                if next == size && refuse.as_deref() == Some(asset.as_str()) {
                    return MockResponse::api_error(
                        400,
                        "Bad Request",
                        capsule_i18n::error_codes::UPLOAD_ENVELOPE_REJECTED,
                        "the manifest envelope did not survive re-validation at finalization",
                    );
                }
                MockResponse::new(204, "No Content").header("X-Capsule-Offset", next.to_string())
            }
            _ => MockResponse::new(404, "Not Found").json_body(r#"{"error":"no route"}"#),
        },
    ))
    .await;
    (server, log)
}

/// Seal `count` small assets into `workspace`'s default album, returning their ids.
fn seal_assets(workspace: &FfiWorkspace, count: usize) -> Vec<String> {
    let album = workspace
        .ensure_album(workspace.default_album_id().unwrap(), "Camera Roll".into())
        .unwrap();
    (0..count)
        .map(|at| {
            workspace
                .seal_asset(
                    album.clone(),
                    format!("IMG_{at:04}.JPG"),
                    original_plaintext(32 * 1024 + at),
                )
                .unwrap()
        })
        .collect()
}

/// **Several assets, one lane, W sessions at once** (issue #1126). `push_assets` drives every
/// asset's bundle through one run of the server's lane: the creates of different assets reach
/// the server before any session sends a byte, so more than one session is open at once, which
/// a sequence of single-asset pushes never does. Each asset's result comes back in the order
/// asked, and a malformed id fails only its own slot.
#[tokio::test]
async fn ffi_push_assets_runs_several_sessions_at_once_and_answers_in_order() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let sealed = seal_assets(&workspace, 3);
    let (server, log) = lane_upload_server(std::time::Duration::from_millis(200), None).await;
    let session = on_desktop(login(&server).await);

    let asked = vec![
        sealed[0].clone(),
        "not-a-uuid".to_owned(),
        sealed[1].clone(),
        sealed[2].clone(),
    ];
    let results = session.push_assets(workspace, asked.clone()).await;

    assert_eq!(results.len(), asked.len(), "one result per asset asked");
    for (at, (asked, result)) in asked.iter().zip(&results).enumerate() {
        match (at, result) {
            (1, FfiPushAssetResult::Failed { asset_id, error }) => {
                assert_eq!(asset_id, asked);
                assert!(
                    matches!(error, FfiError::InvalidArgument { .. }),
                    "a malformed id is the caller's: {error:?}"
                );
            }
            (_, FfiPushAssetResult::Pushed { report }) if at != 1 => {
                assert_eq!(
                    &report.asset_id, asked,
                    "results come back in the order asked"
                );
                assert_eq!(
                    report
                        .pushed
                        .iter()
                        .map(|b| b.tier.as_str())
                        .collect::<Vec<_>>(),
                    vec!["index", "index", "original"],
                    "each asset still drives its whole ladder"
                );
                assert_eq!(report.deferred, 0);
            }
            (at, FfiPushAssetResult::Failed { error, .. }) => {
                panic!("asset {at} should have pushed: {error:?}")
            }
            (at, FfiPushAssetResult::Pushed { .. }) => panic!("asset {at} should have failed"),
        }
    }

    let log = log.lock().unwrap().clone();
    let opened_before_any_chunk: HashSet<&String> = log
        .iter()
        .take_while(|request| matches!(request, LaneRequest::Create(_)))
        .map(|request| match request {
            LaneRequest::Create(asset) | LaneRequest::Chunk(asset) => asset,
        })
        .collect();
    assert!(
        opened_before_any_chunk.len() > 1,
        "more than one asset's session was open at once: {log:?}"
    );
    assert_eq!(
        log.iter()
            .filter(|request| matches!(request, LaneRequest::Create(_)))
            .count(),
        9,
        "three blobs for each of the three sealed assets, and nothing for the malformed id"
    );
}

/// **A refused create fails only its own asset** (issue #1126, keeping issue #822's
/// handling). The server refuses one asset's create at finalization; this device holds no newer
/// epoch to re-seal it at, so that asset fails with the server's code, exactly as `push_asset`
/// would fail it, and the assets around it still push.
#[tokio::test]
async fn ffi_push_assets_fails_a_refused_create_in_its_own_slot() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let sealed = seal_assets(&workspace, 3);
    let (server, log) =
        lane_upload_server(std::time::Duration::ZERO, Some(sealed[1].clone())).await;
    let session = login(&server).await;

    let results = session.push_assets(workspace, sealed.clone()).await;

    assert_eq!(results.len(), 3);
    for (at, result) in results.iter().enumerate() {
        match (at, result) {
            (1, FfiPushAssetResult::Failed { asset_id, error }) => {
                assert_eq!(asset_id, &sealed[1]);
                match error {
                    FfiError::Upload { code, detail } => {
                        assert_eq!(code.as_deref(), Some("error.upload.envelope_rejected"));
                        assert!(
                            detail.contains("no newer epoch to re-seal it at"),
                            "{detail}"
                        );
                    }
                    other => panic!("expected the upload refusal, got {other:?}"),
                }
            }
            (_, FfiPushAssetResult::Pushed { report }) if at != 1 => {
                assert_eq!(report.asset_id, sealed[at]);
            }
            (at, _) => panic!("asset {at} ended the wrong way"),
        }
    }
    let refused_creates = log
        .lock()
        .unwrap()
        .iter()
        .filter(|request| **request == LaneRequest::Create(sealed[1].clone()))
        .count();
    assert_eq!(
        refused_creates, 1,
        "the refused asset stopped at its provenance blob and was not pushed again"
    );
}

/// No ids is no request and no result.
#[tokio::test]
async fn ffi_push_assets_of_nothing_sends_nothing() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let (server, log) = lane_upload_server(std::time::Duration::ZERO, None).await;
    let session = login(&server).await;

    assert!(session.push_assets(workspace, Vec::new()).await.is_empty());
    assert!(log.lock().unwrap().is_empty(), "nothing reached the wire");
}

/// **A list longer than one batch** comes back with one result per id, in the order asked,
/// across the batch boundaries: five assets in batches of two run three lane runs, and every
/// asset's session opens in exactly one of them.
#[tokio::test]
async fn ffi_push_assets_answers_in_order_across_batches() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let sealed = seal_assets(&workspace, 5);
    let (server, log) = lane_upload_server(std::time::Duration::ZERO, None).await;
    let session = on_desktop(login(&server).await);

    let results = session.push_assets_in(&workspace, &sealed, 2).await;

    assert_eq!(results.len(), sealed.len(), "one result per asset asked");
    for (asked, result) in sealed.iter().zip(&results) {
        match result {
            FfiPushAssetResult::Pushed { report } => assert_eq!(
                &report.asset_id, asked,
                "results come back in the order asked, across batches"
            ),
            FfiPushAssetResult::Failed { error, .. } => {
                panic!("{asked} should have pushed: {error:?}")
            }
        }
    }
    let log = log.lock().unwrap().clone();
    for asset in &sealed {
        assert_eq!(
            log.iter()
                .filter(|request| **request == LaneRequest::Create(asset.clone()))
                .count(),
            3,
            "each asset's three blobs were created once, in one batch: {log:?}"
        );
    }
    // Batches run one after another: no session of a later batch opens before every create of
    // an earlier batch has been sent.
    let first_create = |asset: &String| {
        log.iter()
            .position(|request| *request == LaneRequest::Create(asset.clone()))
            .unwrap()
    };
    let last_create = |asset: &String| {
        log.iter()
            .rposition(|request| *request == LaneRequest::Create(asset.clone()))
            .unwrap()
    };
    for (earlier, later) in [(1, 2), (3, 4)] {
        assert!(
            last_create(&sealed[earlier]) < first_create(&sealed[later]),
            "batch boundary between assets {earlier} and {later}: {log:?}"
        );
    }
}

/// **A repeated id pushes once.** Its first occurrence pushes as usual; each later occurrence
/// fails its own slot with an invalid argument, so one asset never runs two sessions in one
/// lane.
#[tokio::test]
async fn ffi_push_assets_refuses_a_repeated_id_in_its_own_slot() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let sealed = seal_assets(&workspace, 2);
    let (server, log) = lane_upload_server(std::time::Duration::ZERO, None).await;
    let session = on_desktop(login(&server).await);

    let asked = vec![sealed[0].clone(), sealed[1].clone(), sealed[0].clone()];
    let results = session.push_assets(workspace, asked.clone()).await;

    assert_eq!(
        results.len(),
        3,
        "one result per id asked, repeats included"
    );
    for (at, result) in results.iter().enumerate() {
        match (at, result) {
            (2, FfiPushAssetResult::Failed { asset_id, error }) => {
                assert_eq!(asset_id, &sealed[0]);
                assert!(
                    matches!(error, FfiError::InvalidArgument { .. }),
                    "a repeated id is the caller's: {error:?}"
                );
            }
            (0 | 1, FfiPushAssetResult::Pushed { report }) => {
                assert_eq!(report.asset_id, asked[at]);
            }
            (at, _) => panic!("slot {at} ended the wrong way"),
        }
    }
    assert_eq!(
        log.lock()
            .unwrap()
            .iter()
            .filter(|request| **request == LaneRequest::Create(sealed[0].clone()))
            .count(),
        3,
        "the repeated asset's three blobs were created once"
    );
}

/// A blob mock serving `blob` at `/v1/blob/{hash}` by `Range`, recording each requested
/// window's length (`None` for an open-ended range).
async fn blob_server(
    blob: Vec<u8>,
    hash: String,
    ranges: Arc<std::sync::Mutex<Vec<Option<u64>>>>,
) -> MockServer {
    let record = move |_start: usize, len: Option<u64>| {
        if let Ok(mut ranges) = ranges.lock() {
            ranges.push(len);
        }
        None
    };
    range_server(blob, hash, record).await
}

/// A blob mock serving `blob` at `/v1/blob/{hash}` by `Range`. `cut` is told each request's
/// start and length, and names how many bytes of the answer go out before the connection dies.
async fn range_server(
    blob: Vec<u8>,
    hash: String,
    cut: impl Fn(usize, Option<u64>) -> Option<usize> + Send + Sync + 'static,
) -> MockServer {
    MockServer::start(
        move |req: &MockRequest| match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/v1/auth/login") => MockResponse::new(200, "OK").json_body(token_json()),
            ("GET", path) if path == format!("/v1/blob/{hash}") => {
                let range = req
                    .header("Range")
                    .and_then(|r| r.strip_prefix("bytes="))
                    .and_then(|r| r.split_once('-'))
                    .unwrap_or(("0", ""));
                let start: usize = range.0.parse().unwrap_or(0);
                let end: Option<usize> = range.1.parse().ok();
                let cut = cut(start, end.map(|e| (e + 1 - start) as u64));
                let end = end.map_or(blob.len(), |e| (e + 1).min(blob.len()));
                let mut response = MockResponse::new(206, "Partial Content")
                    .header("Content-Type", "application/octet-stream");
                response.body = blob[start..end].to_vec();
                match cut {
                    Some(bytes) => response.cut_after(bytes),
                    None => response,
                }
            }
            _ => MockResponse::new(404, "Not Found").json_body(r#"{"error":"no route"}"#),
        },
    )
    .await
}

/// A connection that dies in the middle of a window costs only what had not arrived: the bytes
/// that landed are kept, and the next request starts right after them.
#[tokio::test]
async fn ffi_fetch_blob_to_path_keeps_what_a_dropped_window_delivered() {
    const LANDED: usize = 300_000;
    let blob = original_plaintext(1024 * 1024);
    let hash = capsule_core::crypto::hash::hash_bytes(&blob).to_hex();
    let starts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = starts.clone();
    let server = range_server(blob.clone(), hash.clone(), move |start, _| {
        let mut seen = seen.lock().ok()?;
        seen.push(start);
        (seen.len() == 1).then_some(LANDED)
    })
    .await;
    let session = login(&server).await;
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("original.bin");

    session
        .fetch_blob_to_path(
            format!("{}/v1", server.base_url()),
            hash,
            blob.len() as u64,
            path.to_string_lossy().into_owned(),
        )
        .await
        .unwrap();

    assert_eq!(std::fs::read(&path).unwrap(), blob);
    assert_eq!(*starts.lock().unwrap(), vec![0, LANDED]);
}

/// A fetch that ends before the blob does leaves a partial the next call resumes from, and
/// never a file at the path the app asked for.
#[tokio::test]
async fn ffi_fetch_blob_to_path_resumes_on_the_next_call() {
    let blob = original_plaintext(20 * 1024 * 1024);
    let hash = capsule_core::crypto::hash::hash_bytes(&blob).to_hex();
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("original.bin");
    let held = crate::fetch::SINK_WINDOW as usize;
    // What an earlier run of the app left.
    std::fs::write(crate::fetch::partial_path(&path), &blob[..held]).unwrap();
    std::fs::write(&path, b"an older file").unwrap();

    let starts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = starts.clone();
    let server = range_server(blob.clone(), hash.clone(), move |start, _| {
        seen.lock().ok()?.push(start);
        None
    })
    .await;
    login(&server)
        .await
        .fetch_blob_to_path(
            format!("{}/v1", server.base_url()),
            hash,
            blob.len() as u64,
            path.to_string_lossy().into_owned(),
        )
        .await
        .unwrap();

    assert_eq!(*starts.lock().unwrap(), vec![held]);
    assert_eq!(std::fs::read(&path).unwrap(), blob);
    assert!(!crate::fetch::partial_path(&path).exists());
}

/// An original the user opens on a metered path waits for the answer: "not now" sends nothing,
/// "once" fetches it, and "always" is a rule the app reads back and keeps.
#[tokio::test]
async fn ffi_fetch_original_asks_before_it_spends_metered_data() {
    let blob = original_plaintext(64 * 1024);
    let hash = capsule_core::crypto::hash::hash_bytes(&blob).to_hex();
    let ranges = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = blob_server(blob.clone(), hash.clone(), ranges.clone()).await;
    let session = login(&server).await;
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("original.bin");
    // The session was never told its path, which counts as a metered one.
    let fetch = || {
        session.fetch_original_to_path(
            format!("{}/v1", server.base_url()),
            hash.clone(),
            blob.len() as u64,
            path.to_string_lossy().into_owned(),
        )
    };

    let unheard = fetch().await.unwrap();
    assert!(
        matches!(unheard, FfiOriginalFetch::Waiting { .. }),
        "with nobody to ask it waits: {unheard:?}"
    );
    assert_eq!(session.waiting_work().len(), 1);

    let questions = session.approval_requests();
    let answered = async |answer| {
        let question = questions.next().await.expect("the session lives");
        assert_eq!(question.class, FfiRequestClass::Original);
        assert_eq!(question.estimated_bytes, blob.len() as u64);
        assert!(session.answer_approval(question.id, answer));
        assert!(!session.answer_approval(question.id, answer), "only once");
    };
    let (declined, ()) = tokio::join!(fetch(), answered(FfiApprovalAnswer::NotNow));
    assert!(matches!(
        declined.unwrap(),
        FfiOriginalFetch::Waiting { .. }
    ));
    assert!(ranges.lock().unwrap().is_empty(), "nothing was sent");
    assert!(!path.exists());

    let (once, ()) = tokio::join!(fetch(), answered(FfiApprovalAnswer::Once));
    assert_eq!(once.unwrap(), FfiOriginalFetch::Fetched);
    assert_eq!(std::fs::read(&path).unwrap(), blob);
    assert!(session.waiting_work().is_empty());

    session.set_admission_rule(
        FfiRequestClass::Original,
        FfiCostClass::Metered,
        FfiAdmissionRule::Deny,
    );
    assert!(session.admission_policy().iter().any(|row| {
        row.class == FfiRequestClass::Original
            && row.cost == FfiCostClass::Metered
            && row.rule == FfiAdmissionRule::Deny
            && row.default_rule == FfiAdmissionRule::Ask
    }));
    let sent = ranges.lock().unwrap().len();
    assert_ne!(fetch().await.unwrap(), FfiOriginalFetch::Fetched);
    assert_eq!(
        ranges.lock().unwrap().len(),
        sent,
        "a refusal sends nothing"
    );
}

/// **The bounded-memory receive.** `fetch_blob_to_path` lands a blob on disk in `Range`
/// windows no larger than the streamed-fetch window, and the file holds exactly the bytes
/// whose content address was asked for.
#[tokio::test]
async fn ffi_fetch_blob_to_path_streams_a_verified_blob_to_disk() {
    let blob = original_plaintext(3 * 1024 * 1024);
    let hash = capsule_core::crypto::hash::hash_bytes(&blob).to_hex();
    let ranges = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = blob_server(blob.clone(), hash.clone(), ranges.clone()).await;
    let session = login(&server).await;
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("original.bin");

    session
        .fetch_blob_to_path(
            format!("{}/v1", server.base_url()),
            hash,
            blob.len() as u64,
            path.to_string_lossy().into_owned(),
        )
        .await
        .unwrap();

    assert_eq!(std::fs::read(&path).unwrap(), blob);
    let ranges = ranges.lock().unwrap().clone();
    assert!(!ranges.is_empty());
    assert!(
        ranges
            .iter()
            .all(|len| len.is_some_and(|l| l <= crate::fetch::SINK_WINDOW)),
        "every request is a bounded window: {ranges:?}"
    );
}

/// Bytes that do not hash to the requested address are refused and leave no file behind;
/// a missing blob likewise; a malformed hash never reaches the network.
#[tokio::test]
async fn ffi_fetch_blob_to_path_leaves_nothing_on_failure() {
    let blob = original_plaintext(64 * 1024);
    // Served under this address, but holding other bytes.
    let claimed = capsule_core::crypto::hash::hash_bytes(b"something else").to_hex();
    let ranges = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = blob_server(blob.clone(), claimed.clone(), ranges.clone()).await;
    let session = login(&server).await;
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("original.bin");
    let base = format!("{}/v1", server.base_url());
    let target = path.to_string_lossy().into_owned();

    match session
        .fetch_blob_to_path(base.clone(), claimed, blob.len() as u64, target.clone())
        .await
    {
        Err(FfiError::Fetch { detail, .. }) => assert!(detail.contains("integrity")),
        other => panic!("expected an integrity failure, got {other:?}"),
    }
    assert!(!path.exists(), "an unverified blob is not left on disk");

    let absent = capsule_core::crypto::hash::hash_bytes(b"absent").to_hex();
    match session
        .fetch_blob_to_path(base.clone(), absent, 10, target.clone())
        .await
    {
        Err(FfiError::Fetch { .. }) => {}
        other => panic!("expected a fetch failure, got {other:?}"),
    }
    assert!(!path.exists());

    let requests = ranges.lock().unwrap().len();
    match session
        .fetch_blob_to_path(base, "../../etc/passwd".into(), 10, target)
        .await
    {
        Err(FfiError::InvalidArgument { .. }) => {}
        other => panic!("expected InvalidArgument, got {other:?}"),
    }
    assert_eq!(
        ranges.lock().unwrap().len(),
        requests,
        "nothing was requested"
    );
}

/// A fetch whose session cannot refresh surfaces as `FfiError::Auth` carrying the refusal,
/// as an upload or a sync pull does — the app signs in again rather than retrying — and
/// leaves no file behind.
#[tokio::test]
async fn ffi_fetch_blob_to_path_keeps_a_refused_refresh_an_auth_error() {
    let server =
        MockServer::start(
            |req: &MockRequest| match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/v1/auth/login") => MockResponse::new(200, "OK").json_body(token_json()),
                ("POST", "/v1/auth/refresh") => MockResponse::api_error(
                    401,
                    "Unauthorized",
                    "error.auth.session_expired",
                    "refresh token revoked",
                ),
                ("GET", path) if path.starts_with("/v1/blob/") => MockResponse::api_error(
                    401,
                    "Unauthorized",
                    "error.request.unauthenticated",
                    "the token has expired",
                ),
                _ => MockResponse::new(404, "Not Found").json_body(r#"{"error":"no route"}"#),
            },
        )
        .await;
    let session = login(&server).await;
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("original.bin");

    match session
        .fetch_blob_to_path(
            format!("{}/v1", server.base_url()),
            capsule_core::crypto::hash::hash_bytes(b"blob").to_hex(),
            4,
            path.to_string_lossy().into_owned(),
        )
        .await
    {
        Err(FfiError::Auth { .. }) => {}
        other => panic!("expected an auth error, got {other:?}"),
    }
    assert!(!path.exists());
}

/// A refresh that fails for a temporary reason (here a `503`) is a transient
/// `FfiError::Fetch`, not a sign-in prompt, and leaves no file behind.
#[tokio::test]
async fn ffi_fetch_blob_to_path_keeps_a_failing_refresh_transient() {
    let server =
        MockServer::start(
            |req: &MockRequest| match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/v1/auth/login") => MockResponse::new(200, "OK").json_body(token_json()),
                ("POST", "/v1/auth/refresh") => MockResponse::api_error(
                    503,
                    "Service Unavailable",
                    "error.server.unavailable",
                    "maintenance",
                ),
                ("GET", path) if path.starts_with("/v1/blob/") => MockResponse::api_error(
                    401,
                    "Unauthorized",
                    "error.request.unauthenticated",
                    "the token has expired",
                ),
                _ => MockResponse::new(404, "Not Found").json_body(r#"{"error":"no route"}"#),
            },
        )
        .await;
    let session = login(&server).await;
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("original.bin");

    match session
        .fetch_blob_to_path(
            format!("{}/v1", server.base_url()),
            capsule_core::crypto::hash::hash_bytes(b"blob").to_hex(),
            4,
            path.to_string_lossy().into_owned(),
        )
        .await
    {
        Err(FfiError::Fetch { detail, .. }) => assert!(detail.contains("transient")),
        other => panic!("expected a transient fetch error, got {other:?}"),
    }
    assert!(!path.exists());
}

/// **A metadata blob of unlisted size.** `fetch_metadata_blob` reads the blob a feed entry
/// names by address only in bounded `Range` windows until the answer runs short, and returns
/// exactly the bytes that hash to the address.
#[tokio::test]
async fn ffi_fetch_metadata_blob_reads_a_blob_of_unlisted_size_in_bounded_windows() {
    // Two full windows and a short third: the fetch learns the end from the short answer.
    let blob = original_plaintext(2 * crate::fetch::UNSIZED_WINDOW as usize + 1000);
    let hash = capsule_core::crypto::hash::hash_bytes(&blob).to_hex();
    let ranges = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = blob_server(blob.clone(), hash.clone(), ranges.clone()).await;
    let session = login(&server).await;

    let fetched = session
        .fetch_metadata_blob(format!("{}/v1", server.base_url()), hash)
        .await
        .unwrap();

    assert_eq!(fetched, blob);
    let ranges = ranges.lock().unwrap().clone();
    assert_eq!(ranges.len(), 3, "{ranges:?}");
    assert!(
        ranges
            .iter()
            .all(|len| len.is_some_and(|l| l <= crate::fetch::UNSIZED_WINDOW)),
        "every request is a bounded window: {ranges:?}"
    );
}

/// Bytes that do not hash to the requested address are refused, a blob the server does not
/// serve is a fetch error, and a malformed address never reaches the network.
#[tokio::test]
async fn ffi_fetch_metadata_blob_refuses_what_does_not_verify() {
    let blob = original_plaintext(4096);
    let claimed = capsule_core::crypto::hash::hash_bytes(b"something else").to_hex();
    let ranges = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = blob_server(blob, claimed.clone(), ranges.clone()).await;
    let session = login(&server).await;
    let base = format!("{}/v1", server.base_url());

    match session.fetch_metadata_blob(base.clone(), claimed).await {
        Err(FfiError::Fetch { detail, .. }) => assert!(detail.contains("integrity"), "{detail}"),
        other => panic!("expected an integrity failure, got {other:?}"),
    }
    let absent = capsule_core::crypto::hash::hash_bytes(b"absent").to_hex();
    match session.fetch_metadata_blob(base.clone(), absent).await {
        Err(FfiError::Fetch { .. }) => {}
        other => panic!("expected a fetch failure, got {other:?}"),
    }

    let requests = ranges.lock().unwrap().len();
    match session
        .fetch_metadata_blob(base, "../../etc/passwd".into())
        .await
    {
        Err(FfiError::InvalidArgument { .. }) => {}
        other => panic!("expected InvalidArgument, got {other:?}"),
    }
    assert_eq!(
        ranges.lock().unwrap().len(),
        requests,
        "nothing was requested"
    );
}

// ─── Bounded-memory apply and open of a synced original ─────────────────────

/// Heap accounting for the bounded-memory tests: every allocation and free made **on the
/// calling thread** is tallied, so a test reads its own peak without interference from the
/// tests running beside it. It wraps the system allocator and changes nothing else.
mod heap {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    struct Counting;

    thread_local! {
        static LIVE: Cell<isize> = const { Cell::new(0) };
        static PEAK: Cell<isize> = const { Cell::new(0) };
    }

    fn track(delta: isize) {
        // `try_with`: an allocation during thread teardown must not panic.
        let _ = LIVE.try_with(|live| {
            let now = live.get() + delta;
            live.set(now);
            let _ = PEAK.try_with(|peak| peak.set(peak.get().max(now)));
        });
    }

    // SAFETY: every method delegates to `System` with the caller's own arguments and only adds
    // thread-local bookkeeping, so `System`'s guarantees pass through unchanged.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: forwarded verbatim; the caller upholds `alloc`'s contract.
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                track(layout.size() as isize);
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: forwarded verbatim; the caller upholds `dealloc`'s contract.
            unsafe { System.dealloc(ptr, layout) };
            track(-(layout.size() as isize));
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            // SAFETY: forwarded verbatim; the caller upholds `realloc`'s contract.
            let new = unsafe { System.realloc(ptr, layout, new_size) };
            if !new.is_null() {
                track(new_size as isize - layout.size() as isize);
            }
            new
        }
    }

    #[global_allocator]
    static COUNTING: Counting = Counting;

    /// Run `f` and return its result with the peak heap it grew this thread by, in bytes.
    pub(super) fn peak_during<T>(f: impl FnOnce() -> T) -> (T, usize) {
        let base = LIVE.with(Cell::get);
        PEAK.with(|peak| peak.set(base));
        let out = f();
        let peak = PEAK.with(Cell::get);
        (out, usize::try_from(peak - base).unwrap_or(0))
    }
}

/// A sealed asset's feed head and the path of its original ciphertext, written to `dir` as
/// `fetch_blob_to_path` would have left it. The in-memory copy is dropped before returning.
struct SyncedOriginal {
    asset: String,
    head: FfiSyncHead,
    ciphertext_path: std::path::PathBuf,
    ciphertext_len: usize,
}

fn synced_original(
    workspace: &FfiWorkspace,
    album: &str,
    plaintext: Vec<u8>,
    dir: &std::path::Path,
) -> SyncedOriginal {
    let asset = workspace
        .seal_asset(album.to_string(), "VID_0042.JPG".into(), plaintext)
        .unwrap();
    let mut blobs = workspace.upload_blobs(asset.clone()).unwrap();
    assert_eq!(
        blobs.iter().map(|b| b.tier.as_str()).collect::<Vec<_>>(),
        vec!["index", "index", "original"]
    );
    let original = blobs.pop().unwrap();
    let ciphertext_path = dir.join(format!("{}.blob", original.hash));
    std::fs::write(&ciphertext_path, &original.bytes).unwrap();
    SyncedOriginal {
        head: FfiSyncHead {
            album_id: uuid::Uuid::parse_str(album).unwrap().as_bytes().to_vec(),
            manifest_cbor: workspace.provenance_head(asset.clone()).unwrap(),
            metadata_blob: blobs[1].bytes.clone(),
            local_chain_head: None,
        },
        asset,
        ciphertext_path,
        ciphertext_len: original.bytes.len(),
    }
}

fn path_string(path: &std::path::Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The names in `dir`, sorted.
fn dir_names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// **The bounded-memory apply and open.** An original many STREAM chunks and read windows long
/// is applied and opened from its ciphertext file holding a few chunks of it: the peak heap of
/// each verb stays under a ceiling that is a fraction of the smaller original, and the larger
/// original's peak is the smaller's within one chunk, so buffering does not grow with the
/// original. The opened file is the original byte for byte, the apply's facts are
/// `apply_sync_entry`'s, and no staging file is left behind.
#[test]
fn ffi_apply_and_open_a_synced_original_from_disk_in_bounded_memory() {
    use capsule_core::crypto::encryption::CIPHERTEXT_CHUNK;
    const CEILING: usize = 512 * 1024;
    const SMALL: usize = 2 * 1024 * 1024;
    const LARGE: usize = 6 * 1024 * 1024;

    let lib = tempfile::TempDir::new().unwrap();
    let blobs = tempfile::TempDir::new().unwrap();
    let out = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let album = workspace
        .ensure_album(workspace.default_album_id().unwrap(), "Camera Roll".into())
        .unwrap();

    let mut peaks = Vec::new();
    let mut opened_names = Vec::new();
    for len in [SMALL, LARGE] {
        let synced = synced_original(&workspace, &album, original_plaintext(len), blobs.path());
        assert!(
            synced.ciphertext_len > 4 * CEILING,
            "the original dwarfs the ceiling, which is itself several STREAM chunks and read \
             windows"
        );
        const { assert!(CEILING > 4 * CIPHERTEXT_CHUNK) };
        let destination = out.path().join(format!("{}.jpg", synced.asset));
        // The control: the meter sees a whole-original buffer, so a verb's low peak is real.
        let (_, whole) = heap::peak_during(|| std::fs::read(&synced.ciphertext_path).unwrap());
        assert!(whole >= synced.ciphertext_len, "the heap meter counts");

        let (applied, apply_peak) = heap::peak_during(|| {
            workspace.apply_sync_entry_from_file(
                synced.head.clone(),
                path_string(&synced.ciphertext_path),
            )
        });
        let facts = match applied.unwrap() {
            FfiSyncApplyOutcome::Applied { facts } => facts,
            other => panic!("expected the entry to apply, got {other:?}"),
        };
        assert_eq!(facts.asset_id, synced.asset);
        assert_eq!(facts.plaintext_size, len as u64);

        let (opened, open_peak) = heap::peak_during(|| {
            workspace.open_synced_original(
                synced.head.clone(),
                path_string(&synced.ciphertext_path),
                path_string(&destination),
            )
        });
        match opened.unwrap() {
            FfiOpenedOriginal::Opened { facts: opened } => {
                assert_eq!(opened.asset_id, synced.asset);
                assert_eq!(opened.provenance_head, facts.provenance_head);
            }
            other => panic!("expected the original to open, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(&destination).unwrap(),
            workspace.read_plaintext(synced.asset.clone()).unwrap(),
            "the destination holds the original byte for byte"
        );

        for (verb, peak) in [("apply", apply_peak), ("open", open_peak)] {
            assert!(
                peak < CEILING,
                "{verb} peaked at {peak} B, over the {CEILING} B ceiling, for a {} B original",
                synced.ciphertext_len
            );
        }
        peaks.push((apply_peak, open_peak));
        opened_names.push(format!("{}.jpg", synced.asset));
    }
    let [(small_apply, small_open), (large_apply, large_open)] = peaks[..] else {
        panic!("two sizes measured");
    };
    assert!(
        large_apply <= small_apply + CIPHERTEXT_CHUNK
            && large_open <= small_open + CIPHERTEXT_CHUNK,
        "buffering grew with the original: apply {small_apply} -> {large_apply} B, open \
         {small_open} -> {large_open} B"
    );
    opened_names.sort();
    assert_eq!(
        dir_names(out.path()),
        opened_names,
        "only the opened originals are left"
    );
}

/// A tampered ciphertext file quarantines with the code `apply_sync_entry` gives the same
/// bytes, through both verbs, and the open leaves nothing at the destination — not a partial
/// original, not a staging file, and not a change to a file already there.
#[test]
fn ffi_a_tampered_ciphertext_file_quarantines_and_places_nothing() {
    let lib = tempfile::TempDir::new().unwrap();
    let blobs = tempfile::TempDir::new().unwrap();
    let out = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let album = workspace.create_album("Trip".into()).unwrap();
    let synced = synced_original(
        &workspace,
        &album,
        original_plaintext(300 * 1024),
        blobs.path(),
    );
    let mut ciphertext = std::fs::read(&synced.ciphertext_path).unwrap();
    // Past the first chunk, so the decryptor has already written plaintext when it fails.
    let at = ciphertext.len() - 10;
    ciphertext[at] ^= 0xFF;
    std::fs::write(&synced.ciphertext_path, &ciphertext).unwrap();

    let in_memory = workspace
        .apply_sync_entry(FfiSyncEntry {
            album_id: synced.head.album_id.clone(),
            manifest_cbor: synced.head.manifest_cbor.clone(),
            metadata_blob: synced.head.metadata_blob.clone(),
            original_ciphertext: ciphertext,
            local_chain_head: None,
        })
        .unwrap();
    let FfiSyncApplyOutcome::Quarantined {
        reason: expected, ..
    } = in_memory
    else {
        panic!("expected apply_sync_entry to quarantine, got {in_memory:?}");
    };
    assert_eq!(expected, "Rejected.CiphertextHashMismatch");

    match workspace
        .apply_sync_entry_from_file(synced.head.clone(), path_string(&synced.ciphertext_path))
        .unwrap()
    {
        FfiSyncApplyOutcome::Quarantined { reason, .. } => assert_eq!(reason, expected),
        other => panic!("expected a quarantine, got {other:?}"),
    }

    let fresh = out.path().join("fresh.jpg");
    let existing = out.path().join("existing.jpg");
    std::fs::write(&existing, b"what the app already had").unwrap();
    for destination in [&fresh, &existing] {
        match workspace
            .open_synced_original(
                synced.head.clone(),
                path_string(&synced.ciphertext_path),
                path_string(destination),
            )
            .unwrap()
        {
            FfiOpenedOriginal::Refused {
                outcome: FfiSyncApplyOutcome::Quarantined { reason, .. },
            } => assert_eq!(reason, expected),
            other => panic!("expected a quarantine, got {other:?}"),
        }
    }
    assert!(!fresh.exists(), "nothing is placed at the destination");
    assert_eq!(
        std::fs::read(&existing).unwrap(),
        b"what the app already had",
        "a refused original replaces nothing"
    );
    assert_eq!(
        dir_names(out.path()),
        vec!["existing.jpg".to_string()],
        "no staging file is left behind"
    );
}

/// An open that ends before the workspace even looks at the original leaves no staging file.
#[test]
fn ffi_an_open_that_cannot_lock_the_workspace_leaves_no_staging_file() {
    let lib = tempfile::TempDir::new().unwrap();
    let blobs = tempfile::TempDir::new().unwrap();
    let out = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let album = workspace.create_album("Trip".into()).unwrap();
    let synced = synced_original(&workspace, &album, original_plaintext(1024), blobs.path());
    std::thread::scope(|scope| {
        let poisoned = scope.spawn(|| workspace.with::<()>(|_| panic!("poisons the lock")));
        assert!(poisoned.join().is_err());
    });

    let opened = workspace.open_synced_original(
        synced.head,
        path_string(&synced.ciphertext_path),
        path_string(&out.path().join("photo.jpg")),
    );
    assert!(matches!(opened, Err(FfiError::Workspace { .. })));
    assert_eq!(dir_names(out.path()), Vec::<String>::new());
}

/// The verbs refuse what they cannot act on as typed errors: a missing ciphertext file, a
/// destination that names no file, and a malformed provenance head.
#[test]
fn ffi_apply_and_open_from_disk_surface_bad_arguments_as_errors() {
    let lib = tempfile::TempDir::new().unwrap();
    let blobs = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let album = workspace.create_album("Trip".into()).unwrap();
    let synced = synced_original(&workspace, &album, original_plaintext(1024), blobs.path());
    let missing = path_string(&blobs.path().join("missing.blob"));
    let missing_path = missing.clone();
    let ciphertext = path_string(&synced.ciphertext_path);

    match workspace.apply_sync_entry_from_file(synced.head.clone(), missing.clone()) {
        Err(FfiError::Workspace { detail }) => assert!(detail.contains("missing.blob")),
        other => panic!("expected a workspace error, got {other:?}"),
    }
    match workspace.open_synced_original(
        synced.head.clone(),
        missing,
        path_string(&blobs.path().join("out.jpg")),
    ) {
        Err(FfiError::Workspace { .. }) => {}
        other => panic!("expected a workspace error, got {other:?}"),
    }
    match workspace.open_synced_original(synced.head.clone(), ciphertext.clone(), "/".into()) {
        Err(FfiError::InvalidArgument { .. }) => {}
        other => panic!("expected InvalidArgument, got {other:?}"),
    }
    let bad_head = FfiSyncHead {
        local_chain_head: Some(vec![0; 31]),
        ..synced.head.clone()
    };
    match workspace.apply_sync_entry_from_file(bad_head.clone(), ciphertext) {
        Err(FfiError::InvalidArgument { .. }) => {}
        other => panic!("expected InvalidArgument, got {other:?}"),
    }
    // A malformed argument is refused before any file is touched: paired with a ciphertext
    // path that does not exist, it is still InvalidArgument, never the file's error.
    let bad_album = FfiSyncHead {
        album_id: vec![0; 3],
        ..synced.head
    };
    for head in [bad_head, bad_album] {
        match workspace.apply_sync_entry_from_file(head.clone(), missing_path.clone()) {
            Err(FfiError::InvalidArgument { .. }) => {}
            other => panic!("expected InvalidArgument before the file is read, got {other:?}"),
        }
        match workspace.open_synced_original(
            head,
            missing_path.clone(),
            path_string(&blobs.path().join("out.jpg")),
        ) {
            Err(FfiError::InvalidArgument { .. }) => {}
            other => panic!("expected InvalidArgument before the file is read, got {other:?}"),
        }
    }
    assert!(!blobs.path().join("out.jpg").exists());
}

/// Escrow put/get and device-directory publish, through the session handle. The
/// workspace mints both documents (the master key and the identity key never cross the
/// boundary); the session only ever carries opaque bytes.
#[tokio::test]
async fn ffi_escrow_and_device_directory_round_trip() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let recovery_secret = vec![0x5Au8; 32];

    // The escrow blob is minted inside core; what comes out is the wrapped document.
    let blob = workspace
        .escrow_blob(recovery_secret.clone(), FfiDeviceTier::LowRam, 1, None)
        .unwrap();
    assert!(!blob.is_empty());
    // It opens under the secret it was minted with, and under nothing else.
    assert!(
        workspace
            .verify_escrow_blob(blob.clone(), recovery_secret.clone())
            .unwrap()
    );
    assert!(
        !workspace
            .verify_escrow_blob(blob.clone(), b"the wrong secret".to_vec())
            .unwrap()
    );

    let server = flow_server().await;
    let session = FfiCapsuleClient::new(
        format!("{}/v1/auth", server.base_url()),
        format!("{}/v1/upload", server.base_url()),
        None,
        None,
    )
    .unwrap()
    .login("a@example.com".into(), "pw".into())
    .await
    .map(finished)
    .unwrap();
    let api_base = format!("{}/api", server.base_url());

    // Nothing enrolled yet: the fetch is a typed escrow failure, not a panic or an empty blob.
    assert!(matches!(
        session.escrow_get(api_base.clone()).await,
        Err(FfiError::Escrow { .. })
    ));

    // put → get round-trips the opaque document byte-for-byte, and what comes back still
    // opens under the recovery secret — which is the whole point of storing it.
    let first = session
        .escrow_put(api_base.clone(), blob.clone())
        .await
        .unwrap();
    assert_eq!(
        first,
        FfiEscrowStored {
            stored_at: "2026-01-01T00:00:00Z".to_owned(),
            replaced: false,
            generation: 1,
            effective_in: None,
        },
        "a first escrow is recovery set up, with the server's stored_at as RFC 3339"
    );
    // Storing again over it is a replacement — the event that retires the old secret.
    let second = session
        .escrow_put(api_base.clone(), blob.clone())
        .await
        .unwrap();
    assert!(second.replaced, "a second escrow replaces the first");
    let fetched = session.escrow_get(api_base.clone()).await.unwrap();
    assert_eq!(fetched, blob, "the escrow blob is stored verbatim");
    assert!(
        workspace
            .verify_escrow_blob(fetched, recovery_secret)
            .unwrap()
    );

    // The directory names its recovery key once, and a replacement is signed by the old one.
    let named = workspace.adopt_recovery_key(blob.clone(), None).unwrap();
    assert_eq!(
        named.expect("a directory to publish"),
        workspace.signed_device_directory().unwrap()
    );
    assert_eq!(
        workspace.adopt_recovery_key(blob.clone(), None).unwrap(),
        None
    );
    let held = |recovery_secret: &[u8]| FfiReplacedEscrow {
        escrow: blob.clone(),
        recovery_secret: recovery_secret.to_vec(),
    };
    let replace = |held| workspace.escrow_blob(vec![7; 32], FfiDeviceTier::LowRam, 2, Some(held));
    assert!(replace(held(b"the wrong secret")).is_err());
    let next = replace(held(&[0x5A; 32])).unwrap();
    let named = workspace.adopt_recovery_key(next, Some(held(&[0x5A; 32])));
    assert!(named.unwrap().is_some());

    // The identity key crosses the boundary as the workspace's public bytes; anything that is
    // not a hybrid verifying key is refused before a request is made.
    assert!(matches!(
        session
            .publish_device_directory(
                api_base.clone(),
                workspace.signed_device_directory().unwrap(),
                b"not a verifying key".to_vec(),
            )
            .await,
        Err(FfiError::InvalidArgument { .. })
    ));
    let version = session
        .publish_device_directory(
            api_base,
            workspace.signed_device_directory().unwrap(),
            workspace.user_ik_public().unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(version, 1);
}

// ─── hardware-signer constructor parity ────────────────────────────────

/// A software stand-in for a P-256 secure element, implementing **this namespace's**
/// [`FfiHardwareSigner`] exactly as a Swift `SecureEnclaveSigner` or a Kotlin
/// `StrongBoxSigner` does: `enroll`/`classical_public_key` return an uncompressed SEC1
/// public key (`0x04‖x‖y`), and `sign_classical` returns a DER-encoded ECDSA signature
/// over `SHA-256(msg)`.
struct MockElement {
    sk: p256::ecdsa::SigningKey,
    /// A conforming element refuses to reveal its private bytes; `true` simulates one
    /// that does not, which is a failure by contract.
    exportable: bool,
    /// `Some` makes every call fail, standing in for a locked/absent element.
    fails_with: Option<&'static str>,
}

impl MockElement {
    fn new() -> Self {
        Self {
            sk: p256::ecdsa::SigningKey::from_slice(&[7u8; 32]).expect("valid P-256 scalar"),
            exportable: false,
            fails_with: None,
        }
    }

    fn unavailable() -> Self {
        Self {
            fails_with: Some("no secure element"),
            ..Self::new()
        }
    }

    fn guard(&self) -> Result<(), FfiHardwareSignerError> {
        match self.fails_with {
            Some(detail) => Err(FfiHardwareSignerError::Unavailable {
                detail: detail.into(),
            }),
            None => Ok(()),
        }
    }
}

impl FfiHardwareSigner for MockElement {
    fn enroll(&self, key_alias: String) -> Result<Vec<u8>, FfiHardwareSignerError> {
        self.classical_public_key(key_alias)
    }

    fn classical_public_key(&self, _key_alias: String) -> Result<Vec<u8>, FfiHardwareSignerError> {
        self.guard()?;
        Ok(self
            .sk
            .verifying_key()
            .to_sec1_point(false)
            .as_bytes()
            .to_vec())
    }

    fn sign_classical(
        &self,
        _key_alias: String,
        msg: Vec<u8>,
    ) -> Result<Vec<u8>, FfiHardwareSignerError> {
        self.guard()?;
        use p256::ecdsa::signature::Signer as _;
        let sig: p256::ecdsa::Signature = self.sk.sign(&msg);
        Ok(sig.to_der().as_bytes().to_vec())
    }

    fn assert_non_exportable(&self, _key_alias: String) -> Result<(), FfiHardwareSignerError> {
        self.guard()?;
        if self.exportable {
            Err(FfiHardwareSignerError::Exportable {
                detail: "mock key is exportable".into(),
            })
        } else {
            Ok(())
        }
    }
}

/// **Constructor parity.** A workspace whose device signing key is hardware-bound over
/// P-256 — reached through *this* namespace's foreign-trait seam rather than
/// `capsule-core`'s — drives the same loop and its assets verify through the chokepoint.
/// That is the whole point of the seam: the classical signature is produced by the
/// element, composed with a software ML-DSA-65 half, and `verify_asset` dispatches on
/// the published key's P-256 tag.
///
/// If the adapter mis-delegated (wrong alias, swapped arguments, dropped bytes) the
/// signature would not verify and this would fail — which is exactly what an
/// FFI-namespace duplicate of the trait needs pinned.
#[tokio::test]
async fn ffi_p256_hardware_signer_constructor_reaches_the_same_flow() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = FfiWorkspace::create_with_p256_hardware_signer(
        lib.path().to_string_lossy().into_owned(),
        b"test-passphrase".to_vec(),
        FfiDeviceTier::LowRam,
        Arc::new(MockElement::new()),
        "capsule-device-dsk".into(),
        vec![9u8; 32],
        client_build(),
    )
    .expect("a hardware-bound workspace enrolls");

    let album = workspace.create_album("Trip".into()).unwrap();
    let asset = workspace
        .seal_asset(
            album.clone(),
            "hw.jpg".into(),
            b"\xFF\xD8\xFF hw bytes".to_vec(),
        )
        .unwrap();

    // The manifest was signed by the hardware-composed hybrid key and verifies.
    assert!(matches!(
        workspace.verify_asset(asset.clone()).unwrap(),
        FfiVerifyOutcome::Accept
    ));

    // And so does the same asset as a remote feed entry — the device the directory
    // publishes is the hardware-composed one, so the chokepoint resolves it.
    let blobs = workspace.upload_blobs(asset.clone()).unwrap();
    let outcome = workspace
        .apply_sync_entry(FfiSyncEntry {
            album_id: uuid::Uuid::parse_str(&album).unwrap().as_bytes().to_vec(),
            manifest_cbor: workspace.provenance_head(asset).unwrap(),
            metadata_blob: blobs[1].bytes.clone(),
            original_ciphertext: blobs[2].bytes.clone(),
            local_chain_head: None,
        })
        .unwrap();
    assert!(matches!(outcome, FfiSyncApplyOutcome::Applied { .. }));
}

/// An element that refuses (locked, absent, biometric cancelled) fails enrollment as a
/// typed error rather than panicking across the boundary, and a wrong-length ML seed is
/// refused before the element is touched at all.
#[test]
fn ffi_hardware_enrollment_failures_are_typed() {
    let lib = tempfile::TempDir::new().unwrap();
    let root = lib.path().to_string_lossy().into_owned();

    // `Arc<FfiWorkspace>` (the Ok type) is not Debug, so match rather than `unwrap_err`.
    match FfiWorkspace::create_with_p256_hardware_signer(
        root.clone(),
        b"pw".to_vec(),
        FfiDeviceTier::LowRam,
        Arc::new(MockElement::unavailable()),
        "capsule-device-dsk".into(),
        vec![9u8; 32],
        client_build(),
    ) {
        Err(FfiError::Workspace { .. }) => {}
        Err(other) => panic!("expected a typed workspace error, got {other:?}"),
        Ok(_) => panic!("an unavailable element must not yield a workspace"),
    }

    match FfiWorkspace::create_with_p256_hardware_signer(
        root,
        b"pw".to_vec(),
        FfiDeviceTier::LowRam,
        Arc::new(MockElement::new()),
        "capsule-device-dsk".into(),
        vec![9u8; 16],
        client_build(),
    ) {
        Err(FfiError::InvalidArgument { .. }) => {}
        Err(other) => panic!("expected InvalidArgument for a short ml_seed, got {other:?}"),
        Ok(_) => panic!("a short ml_seed must not yield a workspace"),
    }
}

/// **Relaunch.** A library created on a hardware P-256 signing key reopens through
/// `open_with_p256_hardware_signer` on the same key: the signed device directory it publishes is
/// byte-identical across the relaunch and an asset sealed before it still verifies. Plain `open`
/// and an element that cannot produce the key are refused, as typed workspace errors, rather
/// than reopening the library on the software key.
#[test]
fn ffi_p256_hardware_signer_library_reopens_on_the_same_key() {
    let lib = tempfile::TempDir::new().unwrap();
    let root = lib.path().to_string_lossy().into_owned();
    let (directory, asset) = {
        let workspace = FfiWorkspace::create_with_p256_hardware_signer(
            root.clone(),
            b"pw".to_vec(),
            FfiDeviceTier::LowRam,
            Arc::new(MockElement::new()),
            "capsule-device-dsk".into(),
            vec![9u8; 32],
            client_build(),
        )
        .expect("a hardware-bound workspace enrolls");
        let album = workspace.create_album("Trip".into()).unwrap();
        let asset = workspace
            .seal_asset(album, "hw.jpg".into(), b"\xFF\xD8\xFF hw bytes".to_vec())
            .unwrap();
        (workspace.signed_device_directory().unwrap(), asset)
    };

    match FfiWorkspace::open(
        root.clone(),
        b"pw".to_vec(),
        FfiDeviceTier::LowRam,
        client_build(),
    ) {
        Err(FfiError::Workspace { .. }) => {}
        Err(other) => panic!("expected a typed workspace error, got {other:?}"),
        Ok(_) => panic!("a hardware-signed library must not open on the software key"),
    }
    match FfiWorkspace::open_with_p256_hardware_signer(
        root.clone(),
        b"pw".to_vec(),
        FfiDeviceTier::LowRam,
        Arc::new(MockElement::unavailable()),
        "capsule-device-dsk".into(),
        client_build(),
    ) {
        Err(FfiError::Workspace { .. }) => {}
        Err(other) => panic!("expected a typed workspace error, got {other:?}"),
        Ok(_) => panic!("an unavailable element must not yield a workspace"),
    }

    let reopened = FfiWorkspace::open_with_p256_hardware_signer(
        root,
        b"pw".to_vec(),
        FfiDeviceTier::LowRam,
        Arc::new(MockElement::new()),
        "capsule-device-dsk".into(),
        client_build(),
    )
    .expect("the library reopens with its element");
    assert_eq!(reopened.signed_device_directory().unwrap(), directory);
    assert!(matches!(
        reopened.verify_asset(asset).unwrap(),
        FfiVerifyOutcome::Accept
    ));
}

/// A library created on the software key opens through `open_with_p256_hardware_signer` on that
/// key, its published directory unchanged: the library's own record decides, so an app may
/// always pass its element on relaunch, including over a library from before the binding was
/// recorded.
#[test]
fn ffi_p256_hardware_signer_open_keeps_a_software_library_on_its_software_key() {
    let lib = tempfile::TempDir::new().unwrap();
    let root = lib.path().to_string_lossy().into_owned();
    let directory = FfiWorkspace::create(
        root.clone(),
        b"pw".to_vec(),
        FfiDeviceTier::LowRam,
        client_build(),
    )
    .unwrap()
    .signed_device_directory()
    .unwrap();

    let reopened = FfiWorkspace::open_with_p256_hardware_signer(
        root,
        b"pw".to_vec(),
        FfiDeviceTier::LowRam,
        Arc::new(MockElement::unavailable()),
        "capsule-device-dsk".into(),
        client_build(),
    )
    .expect("a software library ignores the element");
    assert_eq!(reopened.signed_device_directory().unwrap(), directory);
}

// ─── Ed25519 hardware signer + hardware DEK (the harness surfaces, #424) ─────

/// A software stand-in for an **Ed25519** element behind [`FfiHardwareSigner`]: a 32-byte
/// public key and a 64-byte signature over `msg` — the shape
/// [`FfiWorkspace::create_with_hardware_signer`] composes, and the one the native
/// `SoftwareSigner` harnesses implement.
struct MockEd25519Element(ed25519_dalek::SigningKey);

impl FfiHardwareSigner for MockEd25519Element {
    fn enroll(&self, key_alias: String) -> Result<Vec<u8>, FfiHardwareSignerError> {
        self.classical_public_key(key_alias)
    }

    fn classical_public_key(&self, _key_alias: String) -> Result<Vec<u8>, FfiHardwareSignerError> {
        Ok(self.0.verifying_key().to_bytes().to_vec())
    }

    fn sign_classical(
        &self,
        _key_alias: String,
        msg: Vec<u8>,
    ) -> Result<Vec<u8>, FfiHardwareSignerError> {
        use ed25519_dalek::Signer as _;
        Ok(self.0.sign(&msg).to_bytes().to_vec())
    }

    fn assert_non_exportable(&self, _key_alias: String) -> Result<(), FfiHardwareSignerError> {
        Ok(())
    }
}

/// The Ed25519 constructor composes a foreign element into a workspace whose assets verify
/// through the chokepoint and read back — so a mis-delegating adapter (wrong alias, dropped
/// bytes, swapped arguments) fails here rather than on a device.
#[test]
fn ffi_ed25519_hardware_signer_constructor_round_trips() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = FfiWorkspace::create_with_hardware_signer(
        lib.path().to_string_lossy().into_owned(),
        b"test-passphrase".to_vec(),
        FfiDeviceTier::LowRam,
        Arc::new(MockEd25519Element(ed25519_dalek::SigningKey::from_bytes(
            &[5u8; 32],
        ))),
        "capsule-device-dsk".into(),
        vec![6u8; 32],
        client_build(),
    )
    .expect("an Ed25519 hardware-bound workspace enrolls");

    let album = workspace.create_album("Trip".into()).unwrap();
    let asset = workspace
        .seal_asset(album, "ed.jpg".into(), b"\xFF\xD8\xFF ed bytes".to_vec())
        .unwrap();
    assert!(matches!(
        workspace.verify_asset(asset.clone()).unwrap(),
        FfiVerifyOutcome::Accept
    ));
    assert_eq!(
        workspace.read_plaintext(asset).unwrap(),
        b"\xFF\xD8\xFF ed bytes"
    );
}

/// The Ed25519 constructor refuses a P-256 element (a 65-byte SEC1 key is not a 32-byte
/// Ed25519 key) and a short ML seed as typed errors, never a panic or a half-built workspace.
#[test]
fn ffi_ed25519_hardware_enrollment_failures_are_typed() {
    let lib = tempfile::TempDir::new().unwrap();
    let root = lib.path().to_string_lossy().into_owned();

    match FfiWorkspace::create_with_hardware_signer(
        root.clone(),
        b"pw".to_vec(),
        FfiDeviceTier::LowRam,
        Arc::new(MockElement::new()),
        "capsule-device-dsk".into(),
        vec![9u8; 32],
        client_build(),
    ) {
        Err(FfiError::Workspace { .. }) => {}
        Err(other) => panic!("expected a typed workspace error, got {other:?}"),
        Ok(_) => panic!("a P-256 element must not enroll as Ed25519"),
    }

    match FfiWorkspace::create_with_hardware_signer(
        root,
        b"pw".to_vec(),
        FfiDeviceTier::LowRam,
        Arc::new(MockEd25519Element(ed25519_dalek::SigningKey::from_bytes(
            &[5u8; 32],
        ))),
        "capsule-device-dsk".into(),
        vec![6u8; 16],
        client_build(),
    ) {
        Err(FfiError::InvalidArgument { .. }) => {}
        Err(other) => panic!("expected InvalidArgument for a short ml_seed, got {other:?}"),
        Ok(_) => panic!("a short ml_seed must not yield a workspace"),
    }
}

/// A software stand-in for a P-256 **key-agreement** element behind
/// [`FfiHardwareKeyAgreement`]: uncompressed SEC1 public key, raw 32-byte ECDH x-coordinate —
/// the shapes Secure Enclave `P256.KeyAgreement` and StrongBox ECDH emit. `corrupt` flips the
/// shared secret, standing in for an element whose ECDH disagrees with its published key;
/// `unavailable` makes enrollment fail, standing in for a device with no key-agreement element.
struct MockKeyAgreement {
    sk: p256::SecretKey,
    corrupt: bool,
    unavailable: bool,
}

impl MockKeyAgreement {
    fn new(corrupt: bool) -> Self {
        Self {
            sk: p256::SecretKey::from_slice(&[7u8; 32]).expect("valid P-256 scalar"),
            corrupt,
            unavailable: false,
        }
    }

    fn unavailable() -> Self {
        Self {
            unavailable: true,
            ..Self::new(false)
        }
    }
}

impl FfiHardwareKeyAgreement for MockKeyAgreement {
    fn enroll(&self, key_alias: String) -> Result<Vec<u8>, FfiHardwareSignerError> {
        self.public_key(key_alias)
    }

    fn public_key(&self, _key_alias: String) -> Result<Vec<u8>, FfiHardwareSignerError> {
        use p256::elliptic_curve::sec1::ToSec1Point as _;
        if self.unavailable {
            return Err(FfiHardwareSignerError::Unavailable {
                detail: "no secure element".into(),
            });
        }
        Ok(self
            .sk
            .public_key()
            .to_sec1_point(false)
            .as_bytes()
            .to_vec())
    }

    fn key_agreement(
        &self,
        _key_alias: String,
        peer_public: Vec<u8>,
    ) -> Result<Vec<u8>, FfiHardwareSignerError> {
        let peer = p256::PublicKey::from_sec1_bytes(&peer_public).map_err(|e| {
            FfiHardwareSignerError::Backend {
                detail: e.to_string(),
            }
        })?;
        let shared = p256::ecdh::diffie_hellman(self.sk.to_nonzero_scalar(), peer.as_affine());
        let mut secret = shared.raw_secret_bytes().to_vec();
        if self.corrupt {
            secret[0] ^= 0xff;
        }
        Ok(secret)
    }

    fn assert_non_exportable(&self, _key_alias: String) -> Result<(), FfiHardwareSignerError> {
        Ok(())
    }
}

/// The hardware DEK round-trip reports `true` only when the element's ECDH composes into the
/// hybrid KEM: an honest element recovers the sender's secret, a disagreeing one does not, and
/// a short ML seed is a typed error rather than a panic, as is an element that fails enrollment.
#[test]
fn ffi_p256_hardware_dek_round_trip_tracks_the_element() {
    assert!(
        p256_hardware_dek_round_trip(
            Arc::new(MockKeyAgreement::new(false)),
            "device-dek".into(),
            vec![9u8; 32],
        )
        .unwrap()
    );
    assert!(
        !p256_hardware_dek_round_trip(
            Arc::new(MockKeyAgreement::new(true)),
            "device-dek".into(),
            vec![9u8; 32],
        )
        .unwrap()
    );
    match p256_hardware_dek_round_trip(
        Arc::new(MockKeyAgreement::new(false)),
        "device-dek".into(),
        vec![9u8; 16],
    ) {
        Err(FfiError::InvalidArgument { .. }) => {}
        other => panic!("expected InvalidArgument for a short ml_seed, got {other:?}"),
    }
    match p256_hardware_dek_round_trip(
        Arc::new(MockKeyAgreement::unavailable()),
        "device-dek".into(),
        vec![9u8; 32],
    ) {
        Err(FfiError::Workspace { detail }) => assert!(
            detail.contains("hardware P-256 DEK enrollment failed"),
            "unexpected enrollment error detail: {detail}"
        ),
        other => panic!("expected Workspace for a failing element enrollment, got {other:?}"),
    }
}

// ─── foreign-thrown element errors (issue #1061) ─────────────────────────────

/// What a [`ForeignStyleElement`] throws from every call.
#[derive(Clone)]
enum Thrown {
    /// A declared `FfiHardwareSignerException` / `FfiHardwareSignerError`.
    Declared(FfiHardwareSignerError),
    /// Anything else the foreign side throws (an unchecked `KeyStoreException`, a Swift
    /// error of another type): uniffi reports it as an unexpected error carrying its text.
    Undeclared(&'static str),
}

/// An element whose every call fails **the way a foreign one does**: its error does not
/// travel as a Rust value but as the call status a Kotlin or Swift implementation writes —
/// the lowered error buffer for a declared error, an unexpected-error string otherwise —
/// and is lifted back through the very uniffi path a generated foreign-trait call takes.
/// A flat error panics in that lift ("Can't lift flat errors"); this element pins that it
/// cannot again.
struct ForeignStyleElement(Thrown);

impl ForeignStyleElement {
    fn call<R>(&self) -> Result<R, FfiHardwareSignerError>
    where
        R: uniffi::LiftReturn<crate::UniFfiTag>,
        R::ReturnType: Default,
    {
        let status = match self.0.clone() {
            Thrown::Declared(err) => uniffi::RustCallStatus {
                code: uniffi::RustCallStatusCode::Error,
                error_buf: std::mem::ManuallyDrop::new(
                    <FfiHardwareSignerError as uniffi::LowerError<crate::UniFfiTag>>::lower_error(
                        err,
                    ),
                ),
            },
            Thrown::Undeclared(text) => uniffi::RustCallStatus::error(text),
        };
        <Result<R, FfiHardwareSignerError> as uniffi::LiftReturn<crate::UniFfiTag>>::lift_foreign_return(
            Default::default(),
            status,
        )
    }
}

impl FfiHardwareSigner for ForeignStyleElement {
    fn enroll(&self, _key_alias: String) -> Result<Vec<u8>, FfiHardwareSignerError> {
        self.call()
    }
    fn classical_public_key(&self, _key_alias: String) -> Result<Vec<u8>, FfiHardwareSignerError> {
        self.call()
    }
    fn sign_classical(
        &self,
        _key_alias: String,
        _msg: Vec<u8>,
    ) -> Result<Vec<u8>, FfiHardwareSignerError> {
        self.call()
    }
    fn assert_non_exportable(&self, _key_alias: String) -> Result<(), FfiHardwareSignerError> {
        self.call()
    }
}

impl FfiHardwareKeyAgreement for ForeignStyleElement {
    fn enroll(&self, _key_alias: String) -> Result<Vec<u8>, FfiHardwareSignerError> {
        self.call()
    }
    fn public_key(&self, _key_alias: String) -> Result<Vec<u8>, FfiHardwareSignerError> {
        self.call()
    }
    fn key_agreement(
        &self,
        _key_alias: String,
        _peer_public: Vec<u8>,
    ) -> Result<Vec<u8>, FfiHardwareSignerError> {
        self.call()
    }
    fn assert_non_exportable(&self, _key_alias: String) -> Result<(), FfiHardwareSignerError> {
        self.call()
    }
}

/// Every variant an element can throw, each with a distinct detail.
fn every_hardware_error() -> Vec<FfiHardwareSignerError> {
    vec![
        FfiHardwareSignerError::AuthCancelled {
            detail: "biometric cancelled".into(),
        },
        FfiHardwareSignerError::Unavailable {
            detail: "keystore refused".into(),
        },
        FfiHardwareSignerError::NotFound {
            detail: "no StrongBox key for alias".into(),
        },
        FfiHardwareSignerError::Exportable {
            detail: "software key is exportable".into(),
        },
        FfiHardwareSignerError::Backend {
            detail: "keymint returned 7".into(),
        },
    ]
}

/// Each variant a foreign element throws is lifted back **as itself**, detail included, on
/// both return shapes the seams use (bytes and unit), and core receives the matching variant.
#[test]
fn ffi_foreign_thrown_hardware_errors_lift_as_themselves() {
    for thrown in every_hardware_error() {
        let element = ForeignStyleElement(Thrown::Declared(thrown.clone()));
        assert_eq!(
            FfiHardwareSigner::enroll(&element, "a".into()).unwrap_err(),
            thrown
        );
        assert_eq!(
            FfiHardwareSigner::assert_non_exportable(&element, "a".into()).unwrap_err(),
            thrown
        );
        let core = HardwareSignerError::from(thrown.clone());
        let same = match (&thrown, &core) {
            (FfiHardwareSignerError::AuthCancelled { .. }, HardwareSignerError::AuthCancelled)
            | (FfiHardwareSignerError::Unavailable { .. }, HardwareSignerError::Unavailable)
            | (FfiHardwareSignerError::NotFound { .. }, HardwareSignerError::NotFound)
            | (FfiHardwareSignerError::Exportable { .. }, HardwareSignerError::Exportable) => true,
            (
                FfiHardwareSignerError::Backend { detail },
                HardwareSignerError::Backend(core_detail),
            ) => detail == core_detail,
            _ => false,
        };
        assert!(same, "{thrown:?} reached core as {core:?}");
    }
}

/// An element that throws something it never declared is lifted as a typed `Backend`
/// failure carrying the foreign text, rather than panicking with the workspace lock held.
#[test]
fn ffi_undeclared_foreign_throw_lifts_as_backend() {
    let element = ForeignStyleElement(Thrown::Undeclared("java.security.KeyStoreException"));
    match FfiHardwareSigner::sign_classical(&element, "a".into(), b"m".to_vec()) {
        Err(FfiHardwareSignerError::Backend { detail }) => assert!(
            detail.contains("java.security.KeyStoreException"),
            "the foreign text is lost: {detail}"
        ),
        other => panic!("expected Backend, got {other:?}"),
    }
}

/// **Through the verbs.** Whatever a foreign element throws — each declared variant, and an
/// undeclared exception — creating a workspace on it, on either signer constructor, and the
/// key-agreement round trip all fail with a typed [`FfiError::Workspace`], never a panic.
#[test]
fn ffi_foreign_thrown_element_errors_fail_the_verbs_typed() {
    let throws = every_hardware_error()
        .into_iter()
        .map(Thrown::Declared)
        .chain([Thrown::Undeclared("java.lang.IllegalStateException")]);
    for thrown in throws {
        let lib = tempfile::TempDir::new().unwrap();
        let root = lib.path().to_string_lossy().into_owned();
        let element = Arc::new(ForeignStyleElement(thrown));
        for created in [
            FfiWorkspace::create_with_p256_hardware_signer(
                root.clone(),
                b"pw".to_vec(),
                FfiDeviceTier::LowRam,
                element.clone(),
                "capsule-device-dsk".into(),
                vec![9u8; 32],
                client_build(),
            ),
            FfiWorkspace::create_with_hardware_signer(
                root.clone(),
                b"pw".to_vec(),
                FfiDeviceTier::LowRam,
                element.clone(),
                "capsule-device-dsk".into(),
                vec![9u8; 32],
                client_build(),
            ),
        ] {
            match created {
                Err(FfiError::Workspace { .. }) => {}
                Err(other) => panic!("expected a typed workspace error, got {other:?}"),
                Ok(_) => panic!("a throwing element must not yield a workspace"),
            }
        }
        match p256_hardware_dek_round_trip(element, "device-dek".into(), vec![9u8; 32]) {
            Err(FfiError::Workspace { .. }) => {}
            other => panic!("expected Workspace from a throwing key agreement, got {other:?}"),
        }
    }
}

/// The workspace surfaces typed errors instead of panicking across the boundary.
#[test]
fn ffi_workspace_surfaces_errors_instead_of_panicking() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());

    // A malformed UUID is an InvalidArgument, not a panic.
    match workspace.verify_asset("not-a-uuid".into()) {
        Err(FfiError::InvalidArgument { .. }) => {}
        other => panic!("expected InvalidArgument, got {other:?}"),
    }
    // An unknown asset is a typed workspace error.
    let missing = uuid::Uuid::now_v7().to_string();
    assert!(workspace.read_plaintext(missing.clone()).is_err());
    assert!(workspace.signed_manifest(missing.clone()).is_err());
    assert!(workspace.provenance_head(missing).is_err());
    // A short chain head is refused before any verification runs.
    match workspace.apply_sync_entry(FfiSyncEntry {
        album_id: uuid::Uuid::now_v7().as_bytes().to_vec(),
        manifest_cbor: vec![0xa0],
        metadata_blob: Vec::new(),
        original_ciphertext: Vec::new(),
        local_chain_head: Some(vec![0u8; 4]),
    }) {
        Err(FfiError::InvalidArgument { .. }) => {}
        other => panic!("expected InvalidArgument, got {other:?}"),
    }
}

/// **No newer epoch to re-seal at** (issue #822). A refused create this device cannot re-seal
/// because it holds no newer album epoch fails as the upload refusal it is, with the server's
/// code. Its detail must not claim a key is missing: the server refuses a revoked device,
/// withdrawn write access or a role conflict the same way, and none of those is a missing key.
#[test]
fn a_refused_create_with_no_newer_epoch_does_not_claim_a_missing_key() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let album = workspace
        .ensure_album(workspace.default_album_id().unwrap(), "Camera Roll".into())
        .unwrap();
    let asset = workspace
        .seal_asset(album, "IMG_0042.JPG".into(), b"photo".to_vec())
        .unwrap();
    let refused = UploadError::Rejected {
        status: 400,
        code: Some("error.upload.envelope_rejected".into()),
        message: "the manifest envelope did not survive re-validation at finalization".into(),
    };

    match workspace.reseal(&uuid::Uuid::parse_str(&asset).unwrap(), &refused) {
        Err(FfiError::Upload { code, detail }) => {
            assert_eq!(code.as_deref(), Some("error.upload.envelope_rejected"));
            assert!(
                detail.contains("no newer epoch to re-seal it at"),
                "{detail}"
            );
            assert!(
                !detail.contains("key"),
                "the detail must not claim a key is missing: {detail}"
            );
        }
        other => panic!("expected an Upload refusal, got {other:?}"),
    }
}

/// A transfer that gave up waiting out a coded answer reaches the bindings with that code, so
/// an app still localizes what the server said.
#[test]
fn a_given_up_wait_reaches_the_bindings_with_the_servers_code() {
    let gave_up = UploadError::WaitsExhausted {
        status: 500,
        code: Some("error.upload.storage_inconsistent".into()),
        message: "the staged upload and the session's byte count disagree".into(),
        reason: "server-requested wait: exceeded 64 recovery attempts".into(),
    };
    match FfiError::from(gave_up) {
        FfiError::Upload { code, detail } => {
            assert_eq!(code.as_deref(), Some("error.upload.storage_inconsistent"));
            assert!(detail.contains("HTTP 500"), "{detail}");
        }
        other => panic!("expected an Upload error, got {other:?}"),
    }
}

// ─── Labels and regions ──────────────────────────────────────────────────────

/// A workspace holding one sealed asset, and that asset's album and id.
fn labelled_fixture(root: &std::path::Path) -> (Arc<FfiWorkspace>, String, String) {
    let workspace = enroll(root);
    let album = workspace
        .ensure_album(workspace.default_album_id().unwrap(), "Camera Roll".into())
        .unwrap();
    let asset = workspace
        .seal_asset(album.clone(), "IMG_0042.JPG".into(), b"photo".to_vec())
        .unwrap();
    (workspace, album, asset)
}

fn refusal<T: std::fmt::Debug>(result: Result<T, FfiError>) -> FfiLabelRefusal {
    match result {
        Err(FfiError::Label { refusal, .. }) => refusal,
        other => panic!("expected a label refusal, got {other:?}"),
    }
}

const CIRCLE: FfiRegionShape = FfiRegionShape::Circle {
    cx: 0.5,
    cy: 0.5,
    r: 0.25,
};

/// A region is marked with its first labels normalized and sorted, listed oldest first,
/// relabelled through the region target, and deleted for good.
#[test]
fn ffi_regions_are_marked_labelled_and_deleted() {
    let lib = tempfile::TempDir::new().unwrap();
    let (workspace, _, asset) = labelled_fixture(lib.path());
    assert!(workspace.regions(asset.clone()).unwrap().is_empty());

    let first = workspace
        .add_region(asset.clone(), CIRCLE, vec!["  Zoe ".into(), "Ada".into()])
        .unwrap();
    assert_eq!(first.shape, CIRCLE);
    assert_eq!(first.labels, ["Ada", "Zoe"]);
    let rect = FfiRegionShape::Rect {
        x: 0.0,
        y: 0.0,
        w: 0.5,
        h: 1.0,
    };
    let second = workspace.add_region(asset.clone(), rect, vec![]).unwrap();
    assert_eq!(
        workspace.regions(asset.clone()).unwrap(),
        [first.clone(), second.clone()]
    );

    let target = FfiLabelTarget::Region {
        asset_id: asset.clone(),
        region_id: first.region_id.clone(),
    };
    assert_eq!(
        workspace.add_label(target.clone(), "Cy".into()).unwrap(),
        ["Ada", "Cy", "Zoe"]
    );
    assert_eq!(
        workspace
            .remove_label(target.clone(), "Zoe".into())
            .unwrap(),
        ["Ada", "Cy"]
    );
    // A label the region does not carry writes nothing and answers the unchanged list.
    assert_eq!(
        workspace
            .remove_label(target.clone(), "Nobody".into())
            .unwrap(),
        ["Ada", "Cy"]
    );
    assert_eq!(workspace.labels(target.clone()).unwrap(), ["Ada", "Cy"]);

    workspace
        .delete_region(asset.clone(), first.region_id.clone())
        .unwrap();
    assert_eq!(workspace.regions(asset.clone()).unwrap(), [second]);
    // A deleted region is gone for every verb.
    assert_eq!(
        refusal(workspace.labels(target.clone())),
        FfiLabelRefusal::NotFound
    );
    assert_eq!(
        refusal(workspace.add_label(target, "Ada".into())),
        FfiLabelRefusal::NotFound
    );
    assert_eq!(
        refusal(workspace.delete_region(asset, first.region_id)),
        FfiLabelRefusal::NotFound
    );
}

/// A refused label or shape writes nothing, and each refusal is named.
#[test]
fn ffi_label_and_region_refusals_are_typed_and_write_nothing() {
    let lib = tempfile::TempDir::new().unwrap();
    let (workspace, _, asset) = labelled_fixture(lib.path());

    assert_eq!(
        refusal(workspace.add_region(asset.clone(), CIRCLE, vec!["Ada".into(), "  ".into()])),
        FfiLabelRefusal::LabelEmpty
    );
    assert_eq!(
        refusal(workspace.add_region(asset.clone(), CIRCLE, vec!["x".repeat(257)])),
        FfiLabelRefusal::LabelTooLong { bytes: 257 }
    );
    let past_edge = FfiRegionShape::Circle {
        cx: 0.1,
        cy: 0.5,
        r: 0.25,
    };
    assert_eq!(
        refusal(workspace.add_region(asset.clone(), past_edge, vec![])),
        FfiLabelRefusal::RegionPastEdge
    );
    let empty = FfiRegionShape::Rect {
        x: 0.1,
        y: 0.1,
        w: 0.0,
        h: 0.5,
    };
    assert_eq!(
        refusal(workspace.add_region(asset.clone(), empty, vec![])),
        FfiLabelRefusal::RegionEmpty
    );
    let outside = FfiRegionShape::Rect {
        x: -0.1,
        y: 0.1,
        w: 0.2,
        h: 0.5,
    };
    assert_eq!(
        refusal(workspace.add_region(asset.clone(), outside, vec![])),
        FfiLabelRefusal::RegionOutOfRange
    );
    assert!(workspace.regions(asset.clone()).unwrap().is_empty());

    let missing = uuid::Uuid::now_v7().to_string();
    assert_eq!(
        refusal(workspace.regions(missing.clone())),
        FfiLabelRefusal::NotFound
    );
    assert_eq!(
        refusal(workspace.add_region(missing.clone(), CIRCLE, vec![])),
        FfiLabelRefusal::NotFound
    );
    assert_eq!(
        refusal(workspace.labels(FfiLabelTarget::Stack {
            stack_id: missing.clone()
        })),
        FfiLabelRefusal::NotFound
    );
    assert_eq!(
        refusal(workspace.add_label(
            FfiLabelTarget::Album {
                album_id: missing.clone()
            },
            "Trips".into()
        )),
        FfiLabelRefusal::NotFound
    );
    // A malformed id is the caller's argument, not a missing target.
    match workspace.labels(FfiLabelTarget::Region {
        asset_id: asset,
        region_id: "not-a-uuid".into(),
    }) {
        Err(FfiError::InvalidArgument { .. }) => {}
        other => panic!("expected InvalidArgument, got {other:?}"),
    }
}

/// An album's labels are added normalized, removed, and refused by the same rule.
#[test]
fn ffi_album_labels_round_trip() {
    let lib = tempfile::TempDir::new().unwrap();
    let (workspace, album, _) = labelled_fixture(lib.path());
    let target = FfiLabelTarget::Album { album_id: album };

    assert!(workspace.labels(target.clone()).unwrap().is_empty());
    assert_eq!(
        workspace
            .add_label(target.clone(), " Trips ".into())
            .unwrap(),
        ["Trips"]
    );
    assert_eq!(
        workspace
            .add_label(target.clone(), "Family".into())
            .unwrap(),
        ["Family", "Trips"]
    );
    assert_eq!(
        refusal(workspace.add_label(target.clone(), "\n".into())),
        FfiLabelRefusal::LabelEmpty
    );
    assert_eq!(
        workspace
            .remove_label(target.clone(), "Trips".into())
            .unwrap(),
        ["Family"]
    );
    assert_eq!(workspace.labels(target).unwrap(), ["Family"]);
}

// ─── Trash ───────────────────────────────────────────────────────────────────

fn trash_refusal<T: std::fmt::Debug>(
    result: Result<T, FfiError>,
) -> (FfiTrashRefusal, Option<String>, Option<String>) {
    match result {
        Err(FfiError::Trash {
            refusal,
            code,
            retention_until,
            ..
        }) => (refusal, code, retention_until),
        other => panic!("expected a trash refusal, got {other:?}"),
    }
}

/// A drain whose feed lists `asset` at its current chain head (its `delete`, once trashed),
/// with `changed_at` as the latest server clock reading it saw.
fn drained(workspace: &FfiWorkspace, asset: &str, changed_at: Option<String>) -> FfiFeedDrain {
    let head = workspace.provenance_head(asset.to_owned()).unwrap();
    FfiFeedDrain {
        latest_changed_at: changed_at,
        server_heads: std::collections::HashMap::from([(asset.to_owned(), head)]),
        // The server received the delete as it was signed.
        deadlines: workspace
            .trash()
            .unwrap()
            .into_iter()
            .filter_map(|entry| Some((entry.asset_id, entry.retention_until?)))
            .collect(),
    }
}

/// The retention sweep judges a deadline only after a drain, by the server's latest
/// `changed_at` alone, never expires a delete the server has not indexed, and refuses a stamp
/// that is not RFC 3339.
#[test]
fn ffi_expired_trash_is_gated_on_a_drain_and_judged_by_the_server_clock() {
    let lib = tempfile::TempDir::new().unwrap();
    let (workspace, _, asset) = labelled_fixture(lib.path());
    let entry = workspace.delete_asset(asset.clone(), 0).unwrap();
    let until = entry.retention_until.clone().unwrap();
    let before: jiff::Timestamp = until.parse().unwrap();
    let before = (before - jiff::SignedDuration::from_secs(1)).to_string();

    assert!(workspace.expired_trash(None).unwrap().is_empty());
    assert!(
        workspace
            .expired_trash(Some(drained(&workspace, &asset, None)))
            .unwrap()
            .is_empty(),
        "no server clock reading, though this device's clock is past the window"
    );
    assert!(
        workspace
            .expired_trash(Some(drained(&workspace, &asset, Some(before))))
            .unwrap()
            .is_empty(),
        "the server's clock has not reached the window"
    );
    let expired = workspace
        .expired_trash(Some(drained(&workspace, &asset, Some(until.clone()))))
        .unwrap();
    assert_eq!(
        expired
            .iter()
            .map(|e| e.asset_id.clone())
            .collect::<Vec<_>>(),
        vec![asset.clone()]
    );
    assert!(!expired[0].restorable, "judged at the server's instant");

    let mut held = drained(&workspace, &asset, Some(until.clone()));
    held.server_heads.clear();
    held.server_heads
        .insert("not-a-uuid".into(), b"ignored".to_vec());
    assert!(
        workspace.expired_trash(Some(held)).unwrap().is_empty(),
        "a held delete never expires"
    );
    let mut no_record = drained(&workspace, &asset, Some(until));
    no_record.server_heads.insert(asset, Vec::new());
    assert!(
        workspace.expired_trash(Some(no_record)).unwrap().is_empty(),
        "an entry with no record is no evidence the delete was indexed"
    );
    assert!(matches!(
        workspace.expired_trash(Some(FfiFeedDrain {
            latest_changed_at: Some("yesterday".into()),
            server_heads: std::collections::HashMap::new(),
            deadlines: std::collections::HashMap::new(),
        })),
        Err(FfiError::InvalidArgument { .. })
    ));
}

/// Delete, restore and purge go through the workspace's signed records: a retried delete keeps
/// its window, a restore leaves the trash, and an early purge hands back the signed re-issue
/// the server needs before the asset leaves the workspace.
#[test]
fn ffi_trash_verbs_delete_restore_and_purge_through_signed_records() {
    use capsule_core::crypto::provenance::{Action, ProvenanceRecord};

    let lib = tempfile::TempDir::new().unwrap();
    let (workspace, _, asset) = labelled_fixture(lib.path());
    assert!(workspace.trash().unwrap().is_empty());

    let entry = workspace.delete_asset(asset.clone(), 30).unwrap();
    let head: ProvenanceRecord =
        capsule_core::cbor::from_slice(&workspace.provenance_head(asset.clone()).unwrap()).unwrap();
    assert_eq!(
        head.manifest.core.action,
        Action::Delete,
        "the provenance head is the chain's head, not the create an upload carries"
    );
    assert_eq!(entry.asset_id, asset);
    assert!(entry.restorable);
    assert!(entry.retention_until.is_some());
    assert_eq!(workspace.trash().unwrap(), vec![entry.clone()]);
    let signed_at = Some(entry.deleted_at.clone());
    assert!(
        workspace
            .expired_trash(Some(drained(&workspace, &asset, signed_at)))
            .unwrap()
            .is_empty(),
        "the window is open at the instant the delete was signed"
    );
    assert_eq!(
        workspace.delete_asset(asset.clone(), 1).unwrap(),
        entry,
        "a retried delete signs nothing and keeps the first window"
    );

    workspace.restore_asset(asset.clone()).unwrap();
    assert!(workspace.trash().unwrap().is_empty());
    assert_eq!(
        trash_refusal(workspace.restore_asset(asset.clone())).0,
        FfiTrashRefusal::NotInTrash
    );
    assert_eq!(
        trash_refusal(workspace.purge_asset(asset.clone())).0,
        FfiTrashRefusal::NotInTrash,
        "a purge never skips the trash"
    );

    workspace.delete_asset(asset.clone(), 30).unwrap();
    let purged = workspace.purge_asset(asset.clone()).unwrap();
    assert_eq!(purged.asset_id, asset);
    let record: ProvenanceRecord = capsule_core::cbor::from_slice(
        purged
            .reissue_record
            .as_deref()
            .expect("an early purge re-issues"),
    )
    .unwrap();
    assert_eq!(record.manifest.core.action, Action::Delete);
    assert_eq!(
        workspace.purged_record(asset.clone()).unwrap(),
        purged.reissue_record,
        "a re-issue whose delivery failed can be resent from the kept chain"
    );
    assert!(!workspace.asset_ids().unwrap().contains(&asset));
    assert!(workspace.trash().unwrap().is_empty());
    assert_eq!(
        trash_refusal(workspace.purge_asset(asset)).0,
        FfiTrashRefusal::NotFound
    );
}

/// A feed entry for an asset this device purged is refused with the stable `Purged` code and
/// the asset id as its detail, so a catalog never upserts a purged asset back.
#[test]
fn ffi_sync_apply_refuses_an_asset_this_device_purged() {
    let lib = tempfile::TempDir::new().unwrap();
    let blobs = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let album = workspace.create_album("Trip".into()).unwrap();
    let synced = synced_original(&workspace, &album, original_plaintext(1024), blobs.path());
    let apply = || {
        workspace
            .apply_sync_entry_from_file(synced.head.clone(), path_string(&synced.ciphertext_path))
            .unwrap()
    };
    assert!(matches!(apply(), FfiSyncApplyOutcome::Applied { .. }));

    workspace.delete_asset(synced.asset.clone(), 30).unwrap();
    workspace.purge_asset(synced.asset.clone()).unwrap();
    match apply() {
        FfiSyncApplyOutcome::Quarantined { reason, detail } => {
            assert_eq!(reason, "Purged");
            assert_eq!(detail, Some(synced.asset.clone()));
        }
        other => panic!("expected the tombstone to refuse the entry, got {other:?}"),
    }
}

/// A delete whose window has already closed is expired, refuses a restore with the server's
/// own code and floor, and purges without a re-issue.
/// An app hears of a file that could not go to the trash with its photo, and the same call again takes
/// it along.
#[test]
fn ffi_names_a_file_that_was_left_behind() {
    let lib = tempfile::TempDir::new().unwrap();
    let (workspace, _, asset) = labelled_fixture(lib.path());
    let photo: uuid::Uuid = asset.parse().unwrap();
    let file = workspace
        .with(|ws| {
            let source = lib.path().with_extension("dop");
            std::fs::write(&source, "settings").unwrap();
            let album = ws.asset(&photo).unwrap().album_id;
            let file = ws.import_asset(album, &source).unwrap();
            std::fs::remove_file(&source).unwrap();
            ws.set_attachment(&file, Some(photo)).unwrap();
            ws.hold_newer(vec![file]);
            Ok(file)
        })
        .unwrap();
    workspace.delete_asset(asset.clone(), 30).unwrap();
    let left = workspace.files_left_behind(vec![asset.clone()]).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(
        (&left[0].asset_id, &left[0].photo),
        (&file.to_string(), &asset)
    );
    assert!(!left[0].in_trash);

    let hold_none = |ws: &mut capsule_library::lifecycle::Workspace| {
        ws.hold_newer(vec![]);
        Ok(())
    };
    workspace.with(hold_none).unwrap();
    workspace.delete_asset(asset.clone(), 30).unwrap();
    assert_eq!(workspace.files_left_behind(vec![asset]).unwrap(), []);
    assert_eq!(workspace.trash().unwrap().len(), 2);
}

#[test]
fn ffi_trash_refuses_a_restore_after_retention_until() {
    let lib = tempfile::TempDir::new().unwrap();
    let (workspace, _, asset) = labelled_fixture(lib.path());

    let entry = workspace.delete_asset(asset.clone(), 0).unwrap();
    assert!(!entry.restorable);
    let server_now = Some("2100-01-01T00:00:00Z".to_owned());
    assert_eq!(
        workspace
            .expired_trash(Some(drained(&workspace, &asset, server_now)))
            .unwrap(),
        vec![entry.clone()]
    );
    assert!(
        workspace.expired_trash(None).unwrap().is_empty(),
        "without a drained feed nothing has expired"
    );

    let (refusal, code, until) = trash_refusal(workspace.restore_asset(asset.clone()));
    assert_eq!(refusal, FfiTrashRefusal::RetentionElapsed);
    assert_eq!(
        code.as_deref(),
        Some(capsule_i18n::error_codes::UPLOAD_RETENTION_ELAPSED)
    );
    assert_eq!(until, entry.retention_until);
    assert_eq!(workspace.trash().unwrap().len(), 1, "it stays in the trash");

    assert!(
        workspace
            .purge_asset(asset)
            .unwrap()
            .reissue_record
            .is_none()
    );
}

/// Another device of this FFI workspace's account, as an enrolled second device is: a library
/// workspace made from the account's master key that holds `album`'s keys, with a device
/// directory listing both devices on each side.
fn other_device(
    workspace: &FfiWorkspace,
    album: &str,
    root: &std::path::Path,
) -> capsule_library::lifecycle::Workspace {
    use capsule_core::crypto::primitives::DeviceTier;
    use capsule_library::lifecycle::Workspace;

    let album = uuid::Uuid::parse_str(album).unwrap();
    workspace
        .with(|ws| {
            let secret = b"a recovery secret for the other device";
            let escrow = ws.escrow_master_key(secret, DeviceTier::LowRam)?;
            let master = capsule_core::backup::recover_master_key(&escrow, secret).unwrap();
            let mut other = Workspace::create_from_master(
                root,
                b"other device",
                DeviceTier::LowRam.params(),
                capsule_core::crypto::keys::MasterKey::from_bytes(*master),
                ws.user_id(),
                &ws.sealed_identity(),
            )?;
            other.adopt_album_key_escrows(&[(album, ws.album_key_escrow(&album)?)])?;
            let entry = other
                .device_directory()
                .device(&other.device_id())
                .unwrap()
                .clone();
            let both = ws.cross_sign_device(entry)?;
            assert!(other.extend_account_directory(&both)?.is_none());
            Ok(other)
        })
        .unwrap()
}

/// The feed head of `asset`'s latest record on `ws`, with its original ciphertext written to
/// `dir` as `fetch_blob_to_path` would leave it.
fn remote_head(
    ws: &capsule_library::lifecycle::Workspace,
    asset: uuid::Uuid,
    local_chain_head: Option<Vec<u8>>,
    dir: &std::path::Path,
) -> (FfiSyncHead, std::path::PathBuf) {
    let state = ws.asset(&asset).unwrap();
    let head = state.chain.records().last().unwrap();
    let metadata_blob = if head.manifest.core.action.binds_metadata_blob() {
        ws.sealed_metadata(&asset).unwrap()
    } else {
        Vec::new()
    };
    let ciphertext = dir.join(format!("{}.blob", uuid::Uuid::now_v7()));
    let original = ws.upload_bundle(&asset).unwrap().original.to_vec().unwrap();
    std::fs::write(&ciphertext, original).unwrap();
    (
        FfiSyncHead {
            album_id: state.album_id.as_bytes().to_vec(),
            manifest_cbor: capsule_core::cbor::to_canonical_vec(head).unwrap(),
            metadata_blob,
            local_chain_head,
        },
        ciphertext,
    )
}

/// A device several records behind, with an edit of its own the server never accepted, catches up
/// through the history verb: the app passes the head it last saw and what it fetched, and the edit
/// is signed again on the entry's record.
#[test]
fn ffi_a_held_asset_with_its_own_edit_catches_up_from_the_history() {
    let (lib, other_lib, blobs, out) = (
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
    );
    let workspace = enroll(lib.path());
    let album = workspace.create_album("Trip".into()).unwrap();
    let mut other = other_device(&workspace, &album, other_lib.path());
    let photo = blobs.path().join("IMG_0004.JPG");
    std::fs::write(&photo, original_plaintext(4096)).unwrap();
    let asset = other
        .import_asset(uuid::Uuid::parse_str(&album).unwrap(), &photo)
        .unwrap();
    let (create, ciphertext) = remote_head(&other, asset, None, blobs.path());
    let seen = match workspace
        .open_synced_original(
            create,
            path_string(&ciphertext),
            path_string(&out.path().join("create")),
        )
        .unwrap()
    {
        FfiOpenedOriginal::Opened { facts } => facts.provenance_head,
        other => panic!("expected the create to open, got {other:?}"),
    };

    workspace
        .with(|ws| Ok(ws.set_caption(&asset, "Pond")?))
        .unwrap();
    other.tag_add(&asset, "one").unwrap();
    other.tag_add(&asset, "two").unwrap();
    other.set_caption(&asset, "Lake").unwrap();
    let records: Vec<Vec<u8>> = other
        .asset(&asset)
        .unwrap()
        .chain
        .records()
        .iter()
        .map(|record| capsule_core::cbor::to_canonical_vec(record).unwrap())
        .collect();
    let (head, ciphertext) = remote_head(&other, asset, Some(seen), blobs.path());
    match workspace
        .open_synced_history(
            head,
            records[..records.len() - 1].to_vec(),
            path_string(&ciphertext),
            path_string(&out.path().join("edit")),
        )
        .unwrap()
    {
        FfiOpenedOriginal::Opened { facts } => assert!(facts.adopted),
        other => panic!("expected the edit to open, got {other:?}"),
    }
    let (caption, tags, chain) = workspace
        .with(|ws| {
            let held = ws.asset(&asset).unwrap();
            Ok((
                held.sidecar.caption.get().cloned(),
                held.sidecar.tags_user.value(),
                held.chain.records().len(),
            ))
        })
        .unwrap();
    assert_eq!(caption.as_deref(), Some("Pond"));
    assert_eq!(tags.len(), 2);
    assert_eq!(chain, records.len() + 1);
}

/// **Synced assets are held.** A create another device of the account imported is opened and
/// adopted: the facts say so, the user tag its create carries is in `asset_tags`, and the trash
/// verbs work on it, the delete this device signs chaining onto the other device's head (which
/// that device verifies). A delete the other device signs is adopted by the apply verb, after
/// which this device purges the asset it never imported.
#[test]
fn ffi_a_synced_asset_is_adopted_and_takes_the_trash_verbs() {
    use capsule_library::lifecycle::{SidecarEnrichment, SignedImportOptions};

    let (lib, other_lib, blobs, out) = (
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
    );
    let workspace = enroll(lib.path());
    let album = workspace.create_album("Trip".into()).unwrap();
    let mut other = other_device(&workspace, &album, other_lib.path());

    let photo = blobs.path().join("IMG_0001.JPG");
    std::fs::write(&photo, original_plaintext(4096)).unwrap();
    let options = SignedImportOptions {
        enrichment: Some(SidecarEnrichment {
            tags: vec!["harbour".into()],
            ..SidecarEnrichment::default()
        }),
        ..SignedImportOptions::default()
    };
    let asset = other
        .import_asset_with(uuid::Uuid::parse_str(&album).unwrap(), &photo, &options)
        .unwrap()
        .asset_id;
    let remote = other.asset(&asset).unwrap().chain.head().unwrap();

    let (head, ciphertext) = remote_head(&other, asset, None, blobs.path());
    let destination = out.path().join("staged");
    let facts = match workspace
        .open_synced_original(head, path_string(&ciphertext), path_string(&destination))
        .unwrap()
    {
        FfiOpenedOriginal::Opened { facts } => facts,
        other => panic!("expected the create to open, got {other:?}"),
    };
    assert!(facts.adopted, "the workspace holds the synced asset");
    assert_eq!(facts.provenance_head, remote.as_bytes().to_vec());
    assert_eq!(
        workspace.read_plaintext(asset.to_string()).unwrap(),
        original_plaintext(4096)
    );
    assert_eq!(
        std::fs::read(&destination).unwrap(),
        original_plaintext(4096),
        "the opened original is still the caller's"
    );
    let tags = workspace
        .with(|ws| Ok(ws.db().tags_for(&asset.to_string()).unwrap()))
        .unwrap();
    assert_eq!(tags, vec!["harbour".to_string()]);

    workspace.delete_asset(asset.to_string(), 30).unwrap();
    let delete = capsule_core::crypto::provenance::ProvenanceRecord::decode(
        &workspace.provenance_head(asset.to_string()).unwrap(),
    )
    .unwrap();
    assert_eq!(delete.prior_provenance_hash, Some(remote));
    let ours = workspace
        .with(|ws| Ok(remote_head(ws, asset, None, blobs.path())))
        .unwrap()
        .0;
    let verdict = other
        .apply_remote_entry(capsule_library::lifecycle::RemoteEntry {
            album_id: uuid::Uuid::parse_str(&album).unwrap(),
            manifest_cbor: &ours.manifest_cbor,
            metadata_blob: &ours.metadata_blob,
            original_ciphertext: &other
                .upload_bundle(&asset)
                .unwrap()
                .original
                .to_vec()
                .unwrap(),
            local_chain_head: Some(remote),
        })
        .unwrap();
    assert!(
        verdict.facts().is_some(),
        "the other device verifies this device's delete: {verdict:?}"
    );
    workspace.restore_asset(asset.to_string()).unwrap();
    assert!(workspace.trash().unwrap().is_empty());

    // A delete the other device signs, adopted by the apply verb. On a fresh pair: this
    // device's own delete and restore above moved its chain past the other device's.
    let (lib2, other_lib2) = (
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
    );
    let workspace = enroll(lib2.path());
    let album = workspace.create_album("Trip".into()).unwrap();
    let mut other = other_device(&workspace, &album, other_lib2.path());
    let asset = other
        .import_asset_with(uuid::Uuid::parse_str(&album).unwrap(), &photo, &options)
        .unwrap()
        .asset_id;
    let (head, ciphertext) = remote_head(&other, asset, None, blobs.path());
    let staged = out.path().join("staged-2");
    assert!(matches!(
        workspace
            .open_synced_original(head, path_string(&ciphertext), path_string(&staged))
            .unwrap(),
        FfiOpenedOriginal::Opened { facts } if facts.adopted
    ));
    let create = other.asset(&asset).unwrap().chain.head().unwrap();
    other.soft_delete(&asset, 30).unwrap();
    let (head, ciphertext) = remote_head(
        &other,
        asset,
        Some(create.as_bytes().to_vec()),
        blobs.path(),
    );
    match workspace
        .apply_sync_entry_from_file(head, path_string(&ciphertext))
        .unwrap()
    {
        FfiSyncApplyOutcome::Applied { facts } => {
            assert_eq!(facts.action, "delete");
            assert!(facts.adopted, "the remote delete advanced the held chain");
        }
        other => panic!("expected the delete to apply, got {other:?}"),
    }
    assert_eq!(
        workspace
            .trash()
            .unwrap()
            .into_iter()
            .map(|entry| entry.asset_id)
            .collect::<Vec<_>>(),
        vec![asset.to_string()]
    );
    workspace.purge_asset(asset.to_string()).unwrap();
    assert!(workspace.read_plaintext(asset.to_string()).is_err());
}

/// **An asset first seen past its create is not adopted.** An entry whose record follows a
/// create this workspace never held verifies (the caller's catalog kept the create's head) but
/// cannot start a chain, so both the open and the apply verb answer it with `adopted == false`,
/// and the workspace still does not hold the asset: the app's catalog writer must keep its row.
#[test]
fn ffi_an_entry_past_an_unheld_create_is_applied_but_not_adopted() {
    use capsule_library::lifecycle::{SidecarEnrichment, SignedImportOptions};

    let (lib, other_lib, blobs, out) = (
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
    );
    let workspace = enroll(lib.path());
    let album = workspace.create_album("Trip".into()).unwrap();
    let mut other = other_device(&workspace, &album, other_lib.path());

    let photo = blobs.path().join("IMG_0002.JPG");
    std::fs::write(&photo, original_plaintext(4096)).unwrap();
    let options = SignedImportOptions {
        enrichment: Some(SidecarEnrichment {
            tags: vec!["harbour".into()],
            ..SidecarEnrichment::default()
        }),
        ..SignedImportOptions::default()
    };
    let asset = other
        .import_asset_with(uuid::Uuid::parse_str(&album).unwrap(), &photo, &options)
        .unwrap()
        .asset_id;
    let create = other.asset(&asset).unwrap().chain.head().unwrap();
    other.tag_add(&asset, "dusk").unwrap();

    let (head, ciphertext) = remote_head(
        &other,
        asset,
        Some(create.as_bytes().to_vec()),
        blobs.path(),
    );
    let destination = out.path().join("staged");
    match workspace
        .open_synced_original(
            head.clone(),
            path_string(&ciphertext),
            path_string(&destination),
        )
        .unwrap()
    {
        FfiOpenedOriginal::Opened { facts } => {
            assert!(!facts.adopted, "a chain cannot start past its create");
        }
        other => panic!("expected the edit to open, got {other:?}"),
    }
    assert_eq!(
        std::fs::read(&destination).unwrap(),
        original_plaintext(4096)
    );

    match workspace
        .apply_sync_entry_from_file(head, path_string(&ciphertext))
        .unwrap()
    {
        FfiSyncApplyOutcome::Applied { facts } => {
            assert!(!facts.adopted, "the apply verb does not adopt it either");
        }
        other => panic!("expected the edit to apply, got {other:?}"),
    }
    assert!(
        workspace.read_plaintext(asset.to_string()).is_err(),
        "the workspace does not hold the asset"
    );
    assert!(workspace.provenance_head(asset.to_string()).is_err());
}

/// A mock serving each of `records` at `/v1/blob/{its content address}` by `Range`, as the
/// server serves an asset's superseded provenance records, and `404` for anything else.
async fn records_server(records: Vec<Vec<u8>>) -> MockServer {
    let held: std::collections::HashMap<String, Vec<u8>> = records
        .into_iter()
        .map(|bytes| {
            (
                capsule_core::crypto::hash::hash_bytes(&bytes).to_hex(),
                bytes,
            )
        })
        .collect();
    MockServer::start(move |req: &MockRequest| {
        let blob = req
            .path
            .strip_prefix("/v1/blob/")
            .and_then(|hash| held.get(hash));
        match (req.method.as_str(), blob) {
            ("POST", _) if req.path == "/v1/auth/login" => {
                MockResponse::new(200, "OK").json_body(token_json())
            }
            ("GET", Some(blob)) => {
                let range = req
                    .header("Range")
                    .and_then(|r| r.strip_prefix("bytes="))
                    .and_then(|r| r.split_once('-'))
                    .unwrap_or(("0", ""));
                let start: usize = range.0.parse().unwrap_or(0);
                let end = range
                    .1
                    .parse::<usize>()
                    .ok()
                    .map_or(blob.len(), |e| (e + 1).min(blob.len()));
                let mut response = MockResponse::new(206, "Partial Content")
                    .header("Content-Type", "application/octet-stream");
                response.body = blob[start.min(end)..end].to_vec();
                response
            }
            _ => MockResponse::new(404, "Not Found").json_body(r#"{"error":"no route"}"#),
        }
    })
    .await
}

/// **An asset first seen at a `delete` is adopted from its fetched history.** The session walks
/// the delete's links back to the create through the blob route and fetches the live metadata
/// blob the delete names without a size, and the workspace verifies the
/// records in order, opens the original, and holds the asset from its create with its live
/// sidecar: the asset is in this device's trash with the tags its edit added, and restores. A
/// history missing its create is refused and places nothing, and a record the server will not
/// serve is a fetch error naming it.
#[tokio::test]
async fn ffi_an_asset_first_seen_at_a_delete_is_adopted_from_its_fetched_history() {
    use capsule_library::lifecycle::{SidecarEnrichment, SignedImportOptions};

    let (lib, other_lib, blobs, out) = (
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
    );
    let workspace = enroll(lib.path());
    let album = workspace.create_album("Trip".into()).unwrap();
    let mut other = other_device(&workspace, &album, other_lib.path());

    let photo = blobs.path().join("IMG_0003.JPG");
    std::fs::write(&photo, original_plaintext(4096)).unwrap();
    let options = SignedImportOptions {
        enrichment: Some(SidecarEnrichment {
            tags: vec!["harbour".into()],
            ..SidecarEnrichment::default()
        }),
        ..SignedImportOptions::default()
    };
    let asset = other
        .import_asset_with(uuid::Uuid::parse_str(&album).unwrap(), &photo, &options)
        .unwrap()
        .asset_id;
    other.tag_add(&asset, "dusk").unwrap();
    other.soft_delete(&asset, 30).unwrap();
    let records: Vec<Vec<u8>> = other
        .asset(&asset)
        .unwrap()
        .chain
        .records()
        .iter()
        .map(|record| capsule_core::cbor::to_canonical_vec(record).unwrap())
        .collect();
    let history = records[..records.len() - 1].to_vec();

    // The feed entry of the delete names the asset's live metadata blob by address only; the
    // server serves it, as it serves the superseded records, while the asset is in trash.
    let (mut head, ciphertext) = remote_head(&other, asset, None, blobs.path());
    let live_metadata = other.sealed_metadata(&asset).unwrap();
    let mut served = history.clone();
    served.push(live_metadata.clone());

    let server = records_server(served).await;
    let session = login(&server).await;
    head.metadata_blob = session
        .fetch_metadata_blob(
            format!("{}/v1", server.base_url()),
            capsule_core::crypto::hash::hash_bytes(&live_metadata).to_hex(),
        )
        .await
        .unwrap();
    assert_eq!(
        head.metadata_blob, live_metadata,
        "the sidecar, byte for byte"
    );
    let fetched = session
        .fetch_provenance_history(
            format!("{}/v1", server.base_url()),
            head.manifest_cbor.clone(),
        )
        .await
        .unwrap();
    assert_eq!(fetched, history, "oldest first, byte for byte");

    // Missing its create: refused, and nothing placed or held.
    let destination = out.path().join("opened");
    match workspace
        .open_synced_history(
            head.clone(),
            fetched[1..].to_vec(),
            path_string(&ciphertext),
            path_string(&destination),
        )
        .unwrap()
    {
        FfiOpenedOriginal::Refused {
            outcome: FfiSyncApplyOutcome::Quarantined { reason, .. },
        } => assert_eq!(reason, "Rejected.ForgedChain"),
        other => panic!("expected the history to be refused, got {other:?}"),
    }
    assert!(dir_names(out.path()).is_empty(), "nothing placed or staged");
    assert!(workspace.provenance_head(asset.to_string()).is_err());

    match workspace
        .open_synced_history(
            head.clone(),
            fetched,
            path_string(&ciphertext),
            path_string(&destination),
        )
        .unwrap()
    {
        FfiOpenedOriginal::Opened { facts } => {
            assert!(facts.adopted, "the asset is held from its create");
            assert_eq!(facts.action, "delete");
        }
        other => panic!("expected the delete to open, got {other:?}"),
    }

    // Held now: the same entry is opened as `open_synced_original` opens it, against its own
    // head, and a history that would not even decode is not read.
    let again = out.path().join("again");
    let held_entry = FfiSyncHead {
        local_chain_head: Some(
            capsule_core::crypto::hash::hash_bytes(&history[1])
                .as_bytes()
                .to_vec(),
        ),
        ..head
    };
    match workspace
        .open_synced_history(
            held_entry,
            vec![b"not a record".to_vec()],
            path_string(&ciphertext),
            path_string(&again),
        )
        .unwrap()
    {
        FfiOpenedOriginal::Opened { facts } => {
            assert!(facts.adopted, "the held chain already contains the delete");
            assert_eq!(facts.action, "delete");
        }
        other => panic!("expected the held asset's entry to open, got {other:?}"),
    }
    assert_eq!(
        std::fs::read(&destination).unwrap(),
        original_plaintext(4096)
    );
    assert_eq!(
        workspace.provenance_head(asset.to_string()).unwrap(),
        records[records.len() - 1]
    );
    assert_eq!(
        workspace
            .trash()
            .unwrap()
            .into_iter()
            .map(|entry| entry.asset_id)
            .collect::<Vec<_>>(),
        vec![asset.to_string()]
    );
    let tags = workspace
        .with(|ws| Ok(ws.db().tags_for(&asset.to_string()).unwrap()))
        .unwrap();
    assert_eq!(tags, vec!["dusk".to_string(), "harbour".to_string()]);
    workspace.restore_asset(asset.to_string()).unwrap();
    assert!(workspace.trash().unwrap().is_empty());

    // A record the server does not serve stops the walk, with the code that tells a permanent
    // refusal from a transient one.
    let server = records_server(history[1..].to_vec()).await;
    let session = login(&server).await;
    match session
        .fetch_provenance_history(
            format!("{}/v1", server.base_url()),
            records[records.len() - 1].clone(),
        )
        .await
    {
        Err(FfiError::Fetch { code, detail }) => {
            let create = capsule_core::crypto::hash::hash_bytes(&history[0]).to_hex();
            assert!(detail.contains(&create), "{detail}");
            assert_eq!(code.as_deref(), Some(capsule_i18n::error_codes::BLOB_GONE));
        }
        other => panic!("expected a fetch error, got {other:?}"),
    }
}

/// **A device that first sees an asset at its `delete` on an album page adopts and restores
/// it.** The album page's tombstone names no metadata blob and no blob, so the device walks the
/// delete's history, names the live metadata blob (the newest record that binds one) and the
/// original (the delete's commitment) from those records, fetches both through the blob route,
/// and opens the entry from its history: the asset is held in trash with its edited tags and
/// restores. The same entry with its metadata blob left empty is refused and places nothing.
#[tokio::test]
async fn ffi_an_asset_first_seen_deleted_on_an_album_page_is_adopted_from_its_named_sources() {
    use capsule_library::lifecycle::{SidecarEnrichment, SignedImportOptions};

    let (lib, other_lib, blobs, out) = (
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
    );
    let workspace = enroll(lib.path());
    let album = workspace.create_album("Trip".into()).unwrap();
    let mut other = other_device(&workspace, &album, other_lib.path());

    let photo = blobs.path().join("IMG_0004.JPG");
    std::fs::write(&photo, original_plaintext(4096)).unwrap();
    let options = SignedImportOptions {
        enrichment: Some(SidecarEnrichment {
            tags: vec!["harbour".into()],
            ..SidecarEnrichment::default()
        }),
        ..SignedImportOptions::default()
    };
    let asset = other
        .import_asset_with(uuid::Uuid::parse_str(&album).unwrap(), &photo, &options)
        .unwrap()
        .asset_id;
    other.tag_add(&asset, "dusk").unwrap();
    other.soft_delete(&asset, 30).unwrap();
    let records: Vec<Vec<u8>> = other
        .asset(&asset)
        .unwrap()
        .chain
        .records()
        .iter()
        .map(|record| capsule_core::cbor::to_canonical_vec(record).unwrap())
        .collect();
    let history = records[..records.len() - 1].to_vec();

    // The album page's tombstone: its delete record, and no metadata blob.
    let (head, served_original) = remote_head(&other, asset, None, blobs.path());
    assert!(head.metadata_blob.is_empty(), "an album page names none");
    let live_metadata = other.sealed_metadata(&asset).unwrap();
    let ciphertext = std::fs::read(&served_original).unwrap();
    let mut served = history.clone();
    served.extend([live_metadata.clone(), ciphertext.clone()]);
    let server = records_server(served).await;
    let session = login(&server).await;
    let blob_base = format!("{}/v1", server.base_url());

    let fetched = session
        .fetch_provenance_history(blob_base.clone(), head.manifest_cbor.clone())
        .await
        .unwrap();
    assert_eq!(fetched, history);
    let sources = synced_history_sources(head.manifest_cbor.clone(), fetched.clone()).unwrap();
    assert_eq!(
        sources.metadata_blob_hash,
        capsule_core::crypto::hash::hash_bytes(&live_metadata).to_hex(),
        "the live blob, not the create's"
    );
    assert_eq!(
        sources.original.ciphertext_hash,
        capsule_core::crypto::hash::hash_bytes(&ciphertext).to_hex()
    );
    assert_eq!(sources.original.size, ciphertext.len() as u64);
    assert_eq!(sources.original.role, "original");

    let metadata_blob = session
        .fetch_metadata_blob(blob_base.clone(), sources.metadata_blob_hash.clone())
        .await
        .unwrap();
    let original = out.path().join("original.blob");
    session
        .fetch_blob_to_path(
            blob_base,
            sources.original.ciphertext_hash.clone(),
            sources.original.size,
            path_string(&original),
        )
        .await
        .unwrap();

    // Left as the page served it, the entry's empty metadata blob binds to nothing.
    let placed = out.path().join("placed");
    std::fs::create_dir(&placed).unwrap();
    let destination = placed.join("opened");
    match workspace
        .open_synced_history(
            head.clone(),
            fetched.clone(),
            path_string(&original),
            path_string(&destination),
        )
        .unwrap()
    {
        FfiOpenedOriginal::Refused { .. } => {}
        other => panic!("expected an unbound metadata blob to be refused, got {other:?}"),
    }
    assert!(dir_names(&placed).is_empty(), "nothing placed or staged");
    assert!(workspace.provenance_head(asset.to_string()).is_err());

    let entry = FfiSyncHead {
        metadata_blob,
        ..head
    };
    match workspace
        .open_synced_history(
            entry,
            fetched,
            path_string(&original),
            path_string(&destination),
        )
        .unwrap()
    {
        FfiOpenedOriginal::Opened { facts } => {
            assert!(facts.adopted, "the asset is held from its create");
            assert_eq!(facts.action, "delete");
        }
        other => panic!("expected the delete to open, got {other:?}"),
    }
    assert_eq!(
        std::fs::read(&destination).unwrap(),
        original_plaintext(4096)
    );
    assert_eq!(
        workspace.provenance_head(asset.to_string()).unwrap(),
        records[records.len() - 1]
    );
    let tags = workspace
        .with(|ws| Ok(ws.db().tags_for(&asset.to_string()).unwrap()))
        .unwrap();
    assert_eq!(tags, vec!["dusk".to_string(), "harbour".to_string()]);
    assert_eq!(
        workspace
            .trash()
            .unwrap()
            .into_iter()
            .map(|entry| entry.asset_id)
            .collect::<Vec<_>>(),
        vec![asset.to_string()]
    );
    workspace.restore_asset(asset.to_string()).unwrap();
    assert!(workspace.trash().unwrap().is_empty());
}

/// A head that does not decode names no sources: a sync error naming the head, with no network
/// reached. (A chain binding no metadata blob is the SDK's `HistoryError::Unbound`, mapped the
/// same way.)
#[test]
fn ffi_synced_history_sources_refuses_what_names_no_sources() {
    match synced_history_sources(b"not a record".to_vec(), Vec::new()) {
        Err(FfiError::Sync { detail, .. }) => assert!(detail.contains("head"), "{detail}"),
        Err(other) => panic!("expected a sync error, got {other:?}"),
        Ok(sources) => panic!("expected a sync error, got {}", sources.metadata_blob_hash),
    }
}

/// **A tombstone's window runs from the server's receipt**: one that asks for days is open at any
/// receipt, one that asks for none is closed at once; a record that is not a delete has none. An instant that is not RFC
/// 3339 is a bad argument and a head that does not decode a sync error.
#[test]
fn ffi_synced_retention_closed_judges_from_the_receipt() {
    let (lib, other_lib, blobs) = (
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
    );
    let workspace = enroll(lib.path());
    let album = workspace.create_album("Trip".into()).unwrap();
    let mut other = other_device(&workspace, &album, other_lib.path());
    let photo = blobs.path().join("IMG_0005.JPG");
    std::fs::write(&photo, original_plaintext(4096)).unwrap();
    let asset = other
        .import_asset(uuid::Uuid::parse_str(&album).unwrap(), &photo)
        .unwrap();
    let (create, _) = remote_head(&other, asset, None, blobs.path());
    other.soft_delete(&asset, 30).unwrap();
    let (delete, _) = remote_head(&other, asset, None, blobs.path());
    let received = "2999-01-01T00:00:00Z".to_owned();
    assert!(!synced_retention_closed(delete.manifest_cbor.clone(), received.clone()).unwrap());
    assert!(!synced_retention_closed(create.manifest_cbor, received.clone()).unwrap());
    let purge = other
        .purge(&asset)
        .unwrap()
        .reissue
        .expect("an early purge");
    let ends = capsule_core::cbor::to_canonical_vec(&purge).unwrap();
    assert!(synced_retention_closed(ends, received.clone()).unwrap());
    assert!(matches!(
        synced_retention_closed(delete.manifest_cbor, "yesterday".into()),
        Err(FfiError::InvalidArgument { .. })
    ));
    assert!(matches!(
        synced_retention_closed(b"not a record".to_vec(), received),
        Err(FfiError::Sync { .. })
    ));
}

/// **A held asset's album-page tombstone applies against the held original.** The page names
/// no metadata blob and no blob, and none is fetched: the delete is verified against the held
/// chain, adopted, and the asset is in this device's trash. A record of an asset this
/// workspace does not hold is an error, and bytes that are not a record are quarantined.
#[test]
fn ffi_a_held_assets_album_page_tombstone_applies_without_a_fetch() {
    let (lib, other_lib, blobs, out) = (
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
    );
    let workspace = enroll(lib.path());
    let album = workspace.create_album("Trip".into()).unwrap();
    let mut other = other_device(&workspace, &album, other_lib.path());
    let photo = blobs.path().join("IMG_0006.JPG");
    std::fs::write(&photo, original_plaintext(4096)).unwrap();
    let album_id = uuid::Uuid::parse_str(&album).unwrap();
    let asset = other.import_asset(album_id, &photo).unwrap();
    let (head, ciphertext) = remote_head(&other, asset, None, blobs.path());
    assert!(matches!(
        workspace
            .open_synced_original(
                head,
                path_string(&ciphertext),
                path_string(&out.path().join("staged"))
            )
            .unwrap(),
        FfiOpenedOriginal::Opened { facts } if facts.adopted
    ));
    let create = other.asset(&asset).unwrap().chain.head().unwrap();

    // Not held: refused before anything is applied.
    let second = blobs.path().join("IMG_0007.JPG");
    std::fs::write(&second, original_plaintext(2048)).unwrap();
    let stranger = other.import_asset(album_id, &second).unwrap();
    let (unheld, _) = remote_head(&other, stranger, None, blobs.path());
    assert!(matches!(
        workspace.apply_held_sync_entry(unheld),
        Err(FfiError::Workspace { .. })
    ));

    other.soft_delete(&asset, 30).unwrap();
    let (tombstone, _) = remote_head(
        &other,
        asset,
        Some(create.as_bytes().to_vec()),
        blobs.path(),
    );
    assert!(
        tombstone.metadata_blob.is_empty(),
        "an album page names none"
    );
    let malformed = FfiSyncHead {
        manifest_cbor: b"not a record".to_vec(),
        ..tombstone.clone()
    };
    assert!(matches!(
        workspace.apply_held_sync_entry(malformed).unwrap(),
        FfiSyncApplyOutcome::Quarantined { .. }
    ));
    match workspace.apply_held_sync_entry(tombstone.clone()).unwrap() {
        FfiSyncApplyOutcome::Applied { facts } => {
            assert_eq!(facts.action, "delete");
            assert!(facts.adopted, "the delete advanced the held chain");
        }
        other => panic!("expected the delete to apply, got {other:?}"),
    }
    assert_eq!(
        workspace.provenance_head(asset.to_string()).unwrap(),
        tombstone.manifest_cbor
    );
    assert_eq!(
        workspace
            .trash()
            .unwrap()
            .into_iter()
            .map(|entry| entry.asset_id)
            .collect::<Vec<_>>(),
        vec![asset.to_string()]
    );
}

/// An app sees each stage of an import, with a picture to show before the original is sealed, and
/// the stream ends with the workspace.
#[tokio::test]
async fn ffi_import_stages_arrive_in_order_and_end_with_the_workspace() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let album = workspace.create_album("Trip".into()).unwrap();
    let file = lib.path().join("note.txt");
    std::fs::write(&file, b"no pixels here").unwrap();

    let events = workspace.import_events();
    let asset = workspace
        .with(|ws| Ok(ws.import_asset(uuid::Uuid::parse_str(&album).unwrap(), &file)?))
        .unwrap()
        .to_string();
    assert_eq!(
        workspace.provisional_thumbnail_path(asset.clone()).unwrap(),
        None
    );
    drop(workspace);

    let mut stages = Vec::new();
    let mut last = 0;
    while let Some(item) = events.next().await {
        let FfiImportFeedItem::Stage {
            asset_id,
            at_us,
            stage,
        } = item
        else {
            panic!("nothing lagged");
        };
        assert_eq!(asset_id, asset);
        assert!(at_us >= last, "stamped on a monotonic clock");
        last = at_us;
        stages.push(stage);
    }
    assert_eq!(
        stages,
        [
            FfiImportStage::Queued,
            FfiImportStage::Processing,
            FfiImportStage::Encrypting,
            FfiImportStage::Signing,
            FfiImportStage::Done,
        ],
        "a file with no pixels has no early picture"
    );
}

/// The Info page crosses typed and complete: every section, a row for every field, and the user's
/// correction beside what the original said.
#[test]
fn ffi_asset_info_is_the_cores_projection() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    let album = workspace
        .ensure_album(workspace.default_album_id().unwrap(), "Camera Roll".into())
        .unwrap();
    let asset_id = workspace
        .seal_asset(album.clone(), "IMG_7.JPG".into(), original_plaintext(64))
        .unwrap();
    let info = workspace
        .asset_info(asset_id.clone(), vec!["fr".into()])
        .unwrap()
        .expect("held");
    let sections: Vec<_> = info.sections.iter().map(|section| section.id).collect();
    assert_eq!(
        sections,
        [
            FfiInfoSectionId::Caption,
            FfiInfoSectionId::Capture,
            FfiInfoSectionId::Camera,
            FfiInfoSectionId::Location,
            FfiInfoSectionId::Organization,
            FfiInfoSectionId::Library,
        ]
    );
    let content = |field| {
        info.sections
            .iter()
            .flat_map(|section| &section.rows)
            .find(|row| row.field == field)
            .map(|row| row.content.clone())
    };
    assert_eq!(
        content(FfiInfoField::Album),
        Some(FfiInfoContent::Known {
            value: FfiInfoValue::Named {
                id: album,
                name: Some("Camera Roll".into())
            }
        })
    );
    assert_eq!(content(FfiInfoField::Rating), Some(FfiInfoContent::NotSet));
    assert_eq!(
        content(FfiInfoField::CameraModel),
        Some(FfiInfoContent::NotRecorded)
    );
    assert_eq!(
        workspace
            .asset_info(uuid::Uuid::now_v7().to_string(), vec![])
            .unwrap(),
        None
    );
    assert!(matches!(
        workspace.asset_info(asset_id.clone(), vec!["not a tag".into()]),
        Err(FfiError::InvalidArgument { .. })
    ));
}

/// The region decides the unit, and the key names the message that words it.
#[test]
fn ffi_length_follows_the_region() {
    let american = length_in_region(8848.86, "US".into());
    assert_eq!(american.unit, FfiLengthUnit::Mile);
    assert_eq!((american.value, american.decimals), (5.5, 1));
    let canadian = length_in_region(8848.86, "en-CA".into());
    assert_eq!(canadian.key, "measure.length.kilometres");
}

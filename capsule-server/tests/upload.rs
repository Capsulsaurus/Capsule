//! The upload surface: the envelope gate, the chunk rules, and finalization.
//!
//! Every case here drives the **real server** through `TestClient` — the same router
//! production runs, over the in-memory adapters of the two state ports and the blob store. What
//! is doubled is what a deployment would put behind Postgres: the account directory and the
//! album/device authority. Nothing in this file reaches past a port.
//!
//! The rejection cases are organised the way the [upload
//! protocol](../../capsule-docs/src/content/docs/design/transfer/upload.md) organises
//! them — one case per invariant, and one per row of the strictness table — and each asserts
//! the exact status **and** the `error.*` code, because a client switches on the code and a
//! test that only checked the status would let a code change silently.

mod support;

use std::time::{Duration, Instant};

use capsule_server::upload::ChunkPace;
use kynos::http::StatusCode;
use support::{
    Fixture, PROTOCOL_VERSION, album, checksum, create_request, declare_bytes,
    derivative_manifest_upload, described, device, device_key, owner, payload, provenance_upload,
    second_album, signed_provenance_by, two_chunks, user,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use uuid::Uuid;

/// The blob every happy-path case transfers: two 4 KiB chunks.
const CHUNK: usize = 4096;

/// The two chunks of that blob, and the whole thing.
fn blob() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let first = payload(b'a', CHUNK);
    let second = payload(b'b', CHUNK);
    let whole: Vec<u8> = first.iter().chain(second.iter()).copied().collect();
    (first, second, whole)
}

/// The `code` extension a rejection carries.
fn code(body: &serde_json::Value) -> &str {
    body["code"].as_str().unwrap_or("<no code>")
}

// ===========================================================================================
// Opening a session
// ===========================================================================================

#[tokio::test]
async fn a_session_opens_and_says_where_to_send_bytes() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, _, whole) = blob();

    let response = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await;
    response.assert_status(StatusCode::CREATED);

    let body: serde_json::Value = response.json();
    let id = body["id"].as_str().expect("a session id");
    assert_eq!(body["upload_url"], format!("/v1/upload/{id}"));
    assert_eq!(
        body["suggested_chunk_size"], 262_144,
        "an 8 KiB blob is in the smallest tier"
    );
    response.assert_header("location", &format!("/v1/upload/{id}"));
    response.assert_header(
        "x-capsule-advice",
        "chunk=262144, sessions=4, ranges=1, ttl=300",
    );
    // A fresh session has the whole 24-hour cap and the whole one-hour survival floor, in
    // seconds remaining rather than as an instant a skewed client clock would misread.
    response.assert_header("x-capsule-session-expires-in", "86400");
    response.assert_header("x-capsule-session-idle-expires-in", "3600");
    assert!(
        response.header("x-capsule-suggested-chunk-size").is_none(),
        "the advice dictionary replaced the single-valued header"
    );

    // The session the server actually opened, read from the store rather than from the body.
    let record = fixture
        .uploads
        .read_for_test(id)
        .await
        .expect("the session is in the store");
    assert_eq!(record.total_size, whole.len() as u64);
    assert!(record.committed.ranges().is_empty());
    assert_eq!(record.expected_hash, checksum(&whole));
    assert_eq!(record.album_id.as_ref(), Some(&album()));
    assert_eq!(record.owner_id, owner());

    // And the stage the first chunk will be appended to.
    assert_eq!(
        fixture.blobs.staged_len_for_test(id).await,
        Some(0),
        "the stage is open and empty"
    );
}

#[tokio::test]
async fn a_duplicate_create_returns_the_active_session_and_its_offset() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();

    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // The same `(owner, hash, album)` tuple again: the active session, never a second one.
    let response = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await;
    response.assert_status(StatusCode::OK);
    response.assert_header("x-capsule-offset", "4096");
    response.assert_header(
        "x-capsule-advice",
        "chunk=262144, sessions=4, ranges=1, ttl=300",
    );
    response.assert_header("x-capsule-session-expires-in", "86400");
    response.assert_header("x-capsule-session-idle-expires-in", "3600");

    let body: serde_json::Value = response.json();
    assert_eq!(
        body["id"].as_str(),
        Some(id.as_str()),
        "a duplicate create must not open a second session for the same bytes"
    );
}

#[tokio::test]
async fn every_creation_invariant_is_refused_with_its_status_and_code() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, _, whole) = blob();

    // Each case makes exactly one thing wrong with an otherwise valid request.
    type Mutate = fn(&mut serde_json::Value);
    let cases: Vec<(&str, Mutate, StatusCode, &str)> = vec![
        (
            "invariant 1: a protocol version outside the window",
            |body| {
                body["protocol_version"] = "2020-01-01".into();
                body["manifest_envelope"]["protocol_version"] = "2020-01-01".into();
            },
            StatusCode::UPGRADE_REQUIRED,
            "error.protocol.version_unsupported",
        ),
        (
            "invariant 1: a protocol version that is not a date",
            |body| {
                body["protocol_version"] = "yesterday".into();
                body["manifest_envelope"]["protocol_version"] = "yesterday".into();
            },
            StatusCode::BAD_REQUEST,
            "error.upload.malformed_request",
        ),
        (
            "invariant 2: a suite the server does not implement",
            |body| {
                body["crypto_suite_id"] = 0x9999.into();
                body["manifest_envelope"]["crypto_suite_id"] = 0x9999.into();
            },
            StatusCode::BAD_REQUEST,
            "error.upload.unknown_crypto_suite",
        ),
        (
            "invariant 3: a hash that is not the suite's digest",
            |body| {
                body["hash"] = "abcd".into();
                body["manifest_envelope"]["ciphertext_hash"] = "abcd".into();
            },
            StatusCode::BAD_REQUEST,
            "error.upload.invalid_hash",
        ),
        (
            "invariant 4: a zero-length blob",
            |body| body["size"] = 0.into(),
            StatusCode::BAD_REQUEST,
            "error.upload.invalid_size",
        ),
        (
            "invariant 4: a blob past this deployment's ceiling",
            |body| body["size"] = (8_u64 * 1024 * 1024 * 1024).into(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "error.upload.file_too_large",
        ),
        (
            "invariant 5: a content type outside the closed enum",
            |body| body["content_type"] = "application/x-evil".into(),
            StatusCode::BAD_REQUEST,
            "error.upload.unsupported_content_type",
        ),
        (
            "the closed still set: a thumbnail in a format outside it",
            |body| {
                // `image/jpeg` passes invariant 5 — it is an original's content type — so the
                // refusal is the derivative format set's alone.
                body["blob_role"] = "derivative".into();
                body["content_type"] = "image/jpeg".into();
                body["manifest_envelope"]["derivative_role"] = "thumbnail".into();
                body["manifest_envelope"]["derivative_format"] = "image/jpeg".into();
            },
            StatusCode::BAD_REQUEST,
            "error.upload.unknown_derivative_format",
        ),
        (
            "the closed still set: a derivative that does not declare its format",
            |body| {
                body["blob_role"] = "derivative".into();
                body["content_type"] = "image/jxl".into();
                body["manifest_envelope"]["derivative_role"] = "thumbnail".into();
            },
            StatusCode::BAD_REQUEST,
            "error.upload.envelope_mismatch",
        ),
        (
            "invariant 6: an album the authority does not hold",
            |body| {
                body["album_id"] = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eff".into();
                body["manifest_envelope"]["album_id"] =
                    "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eff".into();
            },
            StatusCode::FORBIDDEN,
            "error.upload.album_access_denied",
        ),
        (
            "invariant 6: no album at all, which cannot be checked",
            |body| {
                body["album_id"] = serde_json::Value::Null;
                body["manifest_envelope"]["album_id"] = serde_json::Value::Null;
            },
            StatusCode::FORBIDDEN,
            "error.upload.album_access_denied",
        ),
        (
            "invariant 7: a device the directory does not carry",
            |body| {
                body["manifest_envelope"]["created_by_device"] =
                    "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eaa".into();
            },
            StatusCode::FORBIDDEN,
            "error.upload.device_not_authorized",
        ),
        (
            "invariant 8: a timestamp far outside the drift window",
            |body| body["manifest_envelope"]["timestamp"] = "2020-01-01T00:00:00Z".into(),
            StatusCode::BAD_REQUEST,
            "error.upload.timestamp_out_of_range",
        ),
        (
            "invariant 15: a top-level hash the envelope contradicts",
            |body| {
                body["manifest_envelope"]["ciphertext_hash"] =
                    "2222222222222222222222222222222222222222222222222222222222222222".into();
            },
            StatusCode::BAD_REQUEST,
            "error.upload.envelope_mismatch",
        ),
        (
            "an action this surface does not open sessions for",
            |body| {
                body["manifest_envelope"]["action"] = "metadata-update".into();
                body["manifest_envelope"]["prior_provenance_hash"] =
                    "3333333333333333333333333333333333333333333333333333333333333333".into();
            },
            StatusCode::BAD_REQUEST,
            "error.upload.invalid_action",
        ),
        (
            "an upload on behalf of an owner with no verified relationship",
            |body| body["owner_id"] = "somebody-else".into(),
            StatusCode::FORBIDDEN,
            "error.upload.owner_not_permitted",
        ),
    ];

    for (name, mutate, status, expected) in cases {
        let mut body = create_request(&fixture.clock, &whole, "original");
        mutate(&mut body);

        let response = fixture
            .client
            .post("/v1/upload")
            .header("authorization", &bearer)
            .header("x-capsule-protocol", PROTOCOL_VERSION)
            .json(&body)
            .send()
            .await;
        assert_eq!(response.status(), status, "{name}");
        assert_eq!(
            code(&response.json::<serde_json::Value>()),
            expected,
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_metadata_blob_must_be_the_one_its_manifest_committed_to() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, _, whole) = blob();

    // The fixture commits the metadata role's manifest to this blob's own address: accepted.
    let ok = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &whole, "metadata"))
        .send()
        .await;
    ok.assert_status(StatusCode::CREATED);

    // Committed to some other object: refused as a contradiction (invariant 25).
    let mut body = create_request(&fixture.clock, &whole, "metadata");
    body["manifest_envelope"]["metadata_blob_hash"] =
        "4444444444444444444444444444444444444444444444444444444444444444".into();
    let refused = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&body)
        .send()
        .await;
    refused.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        code(&refused.json::<serde_json::Value>()),
        "error.upload.envelope_mismatch"
    );
}

#[tokio::test]
async fn an_unknown_field_is_a_client_bug_rather_than_something_to_ignore() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, _, whole) = blob();

    let mut body = create_request(&fixture.clock, &whole, "original");
    body["surprise"] = 1.into();

    // Strictness is serde's `deny_unknown_fields`, and Kynos classifies it as a schema
    // failure: `422`. The status is the framework's rather than the taxonomy's `400
    // error.upload.malformed_request`, and it carries no code — recorded, not papered over.
    fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&body)
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
}

/// C1: strictness covers what the server reads. A header it does not know is some proxy's or a newer
/// client's, and changes nothing about the answer.
#[tokio::test]
async fn an_unknown_header_is_ignored() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();

    let created = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-surprise", "1")
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await;
    created.assert_status(StatusCode::CREATED);
    let created: serde_json::Value = created.json();
    let id = created["id"].as_str().expect("a session id");
    fixture
        .chunk(id, 0, &first, &bearer)
        .header("x-capsule-surprise", "1")
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
}

/// B2: every blob of a bundle has a session of its own that keeps the role it declared, and the
/// roles are closed: one the server does not know opens nothing.
#[tokio::test]
async fn each_blob_has_its_own_session_and_a_role_from_the_closed_enum() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;

    let mut opened = std::collections::BTreeSet::new();
    for (marker, role) in [(b'o', "original"), (b'm', "metadata")] {
        let id = fixture
            .open_session(&payload(marker, CHUNK), role, &bearer)
            .await;
        let record = fixture.uploads.read_for_test(&id).await.expect("a session");
        assert_eq!(record.blob_role.as_str(), role);
        assert!(opened.insert(id), "one session per blob");
    }

    let bytes = payload(b's', CHUNK);
    let refused = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .json(&create_request(&fixture.clock, &bytes, "sidecar"))
        .send()
        .await;
    refused.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    let listed: serde_json::Value = fixture
        .client
        .get("/v1/upload/sessions")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let listed = listed["sessions"].as_array().expect("a session list");
    assert_eq!(listed.len(), opened.len(), "the refusal opened nothing");
}

/// P1: a version outside the window is refused before the asset row, the quota or a session is
/// touched. The same create inside the window reserves all three, so the emptiness means something.
#[tokio::test]
async fn a_version_outside_the_window_reserves_nothing() {
    use capsule_server::index::AssetIndex as _;
    use capsule_server::quota::QuotaStore as _;
    use capsule_server::store::{AssetId, UploadSessionStore as _};

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, _, whole) = blob();
    let body = create_request(&fixture.clock, &whole, "original");
    let asset = AssetId::new(
        body["manifest_envelope"]["file_id"]
            .as_str()
            .expect("an id"),
    );

    for (version, status, reserved) in [
        ("2020-01-01", StatusCode::UPGRADE_REQUIRED, false),
        (PROTOCOL_VERSION, StatusCode::CREATED, true),
    ] {
        fixture
            .client
            .post("/v1/upload")
            .header("authorization", &bearer)
            .header("x-capsule-protocol", version)
            .json(&body)
            .send()
            .await
            .assert_status(status);
        let row = fixture.index.read(&asset).await.expect("the index answers");
        assert_eq!(row.is_some(), reserved, "{version}: the asset row");
        let used = fixture
            .quotas
            .usage(&user())
            .await
            .expect("the ledger")
            .used;
        assert_eq!(used != 0, reserved, "{version}: the quota");
        let sessions = fixture.uploads.sessions_for_uploader(&user()).await;
        let sessions = sessions.expect("the store answers");
        assert_eq!(!sessions.is_empty(), reserved, "{version}: the session");
    }
}

#[tokio::test]
async fn the_handshake_gates_every_upload_request() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    // Missing: a coded 400, on every operation — the gate's, not this surface's, which is why
    // the code is the request-level one. `raw()` is the only way the fixture sends no handshake.
    let missing = fixture
        .client
        .raw()
        .post("/v1/upload")
        .header("authorization", &bearer)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await;
    missing.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        code(&missing.json::<serde_json::Value>()),
        "error.request.malformed"
    );

    let head = fixture
        .client
        .raw()
        .head(&format!("/v1/upload/{id}"))
        .header("authorization", &bearer)
        .send()
        .await;
    head.assert_status(StatusCode::BAD_REQUEST);

    // Out of the window: `426`, carrying the window a client can act on — **on the headers**,
    // which is where `capsule-sdk/src/upload.rs` reads it (issue #404). The body carries the
    // code and no second spelling of the window.
    let refused = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", "2020-01-01")
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await;
    refused.assert_status(StatusCode::UPGRADE_REQUIRED);
    refused.assert_header("x-capsule-protocol-min", "2026-01-01");
    refused.assert_header("x-capsule-protocol-max", "2026-12-31");
    refused.assert_header("x-capsule-min-client-build", "0.0.0");
    let body: serde_json::Value = refused.json();
    assert_eq!(code(&body), "error.protocol.version_unsupported");
    assert!(
        body.get("protocol_min").is_none() && body.get("protocol_max").is_none(),
        "the window has one spelling, the headers: {body}"
    );

    // The gate runs before authentication: a client learns it must update without a token.
    fixture
        .client
        .raw()
        .post("/v1/upload")
        .header("x-capsule-protocol", "2020-01-01")
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await
        .assert_status(StatusCode::UPGRADE_REQUIRED);

    // And a read is admitted at any protocol date: the same client can still ask where its
    // session got to, and learns the window from the headers rather than from a refusal.
    let progress = fixture
        .client
        .head(&format!("/v1/upload/{id}"))
        .header("authorization", &bearer)
        .header("x-capsule-protocol", "2020-01-01")
        .send()
        .await;
    progress.assert_status(StatusCode::OK);
    progress.assert_header("x-capsule-protocol-min", "2026-01-01");
}

// ===========================================================================================
// Chunks
// ===========================================================================================

#[tokio::test]
async fn a_full_upload_finalizes_and_the_bytes_become_a_blob() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    let ack = fixture.chunk(&id, 0, &first, &bearer).send().await;
    ack.assert_status(StatusCode::NO_CONTENT);
    ack.assert_header("x-capsule-offset", "4096");
    ack.assert_header("x-capsule-upload-status", "uploading");

    // The completing chunk is answered once it holds the claim, not once finalization ends.
    let done = fixture.chunk(&id, 4096, &second, &bearer).send().await;
    done.assert_status(StatusCode::NO_CONTENT);
    done.assert_header("x-capsule-offset", "8192");
    done.assert_header("x-capsule-upload-status", "waiting_for_processing");

    // The session is terminal and successful…
    assert_eq!(terminal_status(&fixture, &id).await, "completed");

    // …the stage is gone…
    assert_eq!(fixture.blobs.staged_len_for_test(&id).await, None);

    // …and the blob is at its content address, byte for byte.
    assert_eq!(
        fixture.blobs.blob_for_test(&checksum(&whole)).await,
        Some(whole),
        "the bytes the server stored are the bytes the client sent"
    );
}

#[tokio::test]
async fn a_provenance_blob_is_stored_exactly_as_it_arrived() {
    // The signed manifest rides as a provenance blob and the server stores the signed
    // bytes verbatim. Nothing on this path re-serializes anything into manifest bytes, and this
    // is the case that says so.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (request, whole) = provenance_upload(&fixture.clock, |_| {});
    let (first, second) = two_chunks(&whole);
    let id = fixture.open_session_with(&request, &bearer).await;

    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture
        .chunk(&id, 4096, &second, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    assert_eq!(
        fixture.blobs.blob_for_test(&checksum(&whole)).await,
        Some(whole)
    );
}

#[tokio::test]
async fn a_manifest_signed_by_another_device_of_the_account_is_admitted_on_its_signature() {
    // Delegation (peering.md): the uploading device need not be the signer. The session here is
    // the account's, and nothing about it names the origin device; the manifest is admitted
    // because the device it names signed it under the key the directory publishes for it.
    let fixture = Fixture::working();
    let origin = Uuid::parse_str("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e7a").expect("a uuid");
    fixture.authority.add_device(&user(), origin);
    let bearer = fixture.bearer().await;
    let (request, whole) = provenance_upload(&fixture.clock, |request| {
        request["manifest_envelope"]["created_by_device"] = origin.to_string().into();
    });
    let (first, second) = two_chunks(&whole);
    let id = fixture.open_session_with(&request, &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture
        .chunk(&id, 4096, &second, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(
        fixture.blobs.blob_for_test(&checksum(&whole)).await,
        Some(whole)
    );
}

#[tokio::test]
async fn a_manifest_whose_signature_does_not_verify_under_its_signer_is_refused() {
    // The uploader is a device of the account and the envelope names a device of the account:
    // neither admits the manifest. Signed by any key but the named device's, it is refused at
    // finalization, and nothing is stored or published.
    use capsule_server::index::AssetIndex as _;
    use capsule_server::store::AssetId;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (mut request, _) = provenance_upload(&fixture.clock, |_| {});
    let forged = signed_provenance_by(&request, |_| {
        capsule_core::crypto::keys::HybridSigningKey::from_seed_bytes(&[0xEE; 32], &[0xEE; 32])
    });
    declare_bytes(&mut request, &forged);
    let (first, second) = two_chunks(&forged);
    let id = fixture.open_session_with(&request, &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(
        refused_at_finalization(&fixture, &bearer, &id, 4096, &second).await,
        "error.upload.envelope_rejected"
    );
    assert_eq!(fixture.blobs.blob_for_test(&checksum(&forged)).await, None);
    let row = fixture
        .index
        .read(&AssetId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61"))
        .await
        .expect("the index answers")
        .expect("the session reserved a row when it opened");
    assert_eq!(
        row.chain_head, None,
        "the forged manifest was not published"
    );
}

#[tokio::test]
async fn bytes_that_are_not_a_signed_manifest_are_refused_as_a_provenance_blob() {
    // A provenance blob is the signed manifest; arbitrary bytes under that role are admitted on
    // nothing at all.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (mut request, _) = provenance_upload(&fixture.clock, |_| {});
    let (first, second, whole) = blob();
    declare_bytes(&mut request, &whole);
    let id = fixture.open_session_with(&request, &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(
        refused_at_finalization(&fixture, &bearer, &id, 4096, &second).await,
        "error.upload.envelope_rejected"
    );
}

#[tokio::test]
async fn a_manifest_naming_a_revoked_device_is_refused() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (request, whole) = provenance_upload(&fixture.clock, |_| {});
    let (first, second) = two_chunks(&whole);
    let id = fixture.open_session_with(&request, &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture.authority.revoke_device(&user(), device());
    assert_eq!(
        refused_at_finalization(&fixture, &bearer, &id, 4096, &second).await,
        "error.upload.envelope_rejected"
    );
    assert_eq!(fixture.blobs.blob_for_test(&checksum(&whole)).await, None);
}

#[tokio::test]
async fn a_created_manifest_lands_its_album_key_epoch_on_the_row() {
    // #790: the row mirrors the epoch its manifest was sealed under, as a rebuild from the same
    // manifest would, so the integrity scrub finds nothing to disagree about and the album's
    // high-water mark counts the create.
    use capsule_server::index::AssetIndex as _;
    use capsule_server::store::AssetId;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (request, whole) = provenance_upload(&fixture.clock, |request| {
        request["manifest_envelope"]["amk_version"] = serde_json::json!(4);
    });
    let (first, second) = two_chunks(&whole);
    let id = fixture.open_session_with(&request, &bearer).await;

    let asset = AssetId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61");
    let reserved = fixture
        .index
        .read(&asset)
        .await
        .expect("the index answers")
        .expect("the session reserved a row when it opened");
    assert_eq!(
        reserved.amk_version, 0,
        "nothing is published before the manifest lands"
    );

    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture
        .chunk(&id, 4096, &second, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    let row = fixture
        .index
        .read(&asset)
        .await
        .expect("the index answers")
        .expect("the row survives finalization");
    assert!(row.chain_head.is_some(), "the manifest landed");
    assert_eq!(
        row.amk_version, 4,
        "the row carries the epoch the manifest was sealed under"
    );
}

#[tokio::test]
async fn a_create_below_the_albums_epoch_is_refused_at_finalization() {
    // Invariant 18 for a create: a manifest written under an epoch the album has moved past — a
    // removed writer still holding a retired write-tier key — must not publish. The album's
    // mark is set here by a sibling asset already published at epoch 5.
    use capsule_core::crypto::hash::Hash32;
    use capsule_server::blob::ContentAddress;
    use capsule_server::index::{AssetIndex as _, BlobRecord, PendingAsset};
    use capsule_server::store::{AssetId, BlobRole};

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;

    let sibling = AssetId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e99");
    fixture
        .index
        .reserve(PendingAsset {
            created_by: capsule_server::store::UserId::new(owner().as_str()),
            asset_id: sibling.clone(),
            owner_id: owner(),
            album_id: album(),
            protocol_version: PROTOCOL_VERSION.to_owned(),
            crypto_suite_id: capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            created_at: jiff::Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index reserves");
    for (role, seed) in [
        (BlobRole::Provenance, "epoch-5-manifest"),
        (BlobRole::Metadata, "epoch-5-metadata"),
    ] {
        let address = ContentAddress::parse(&checksum(seed.as_bytes())).expect("an address");
        fixture
            .index
            .record_blob(
                &sibling,
                BlobRecord {
                    manifest_sha256: (role == BlobRole::Provenance)
                        .then(|| Hash32::from_hex(address.as_str()).expect("a digest")),
                    named: None,
                    amk_version: (role == BlobRole::Provenance).then_some(5),
                    role,
                    address,
                    size: 32,
                    finalized_at: jiff::Timestamp::UNIX_EPOCH,
                },
            )
            .await
            .expect("the index records");
    }

    let (request, whole) = provenance_upload(&fixture.clock, |request| {
        request["manifest_envelope"]["amk_version"] = serde_json::json!(4);
    });
    let (first, second) = two_chunks(&whole);
    let id = fixture.open_session_with(&request, &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(
        refused_at_finalization(&fixture, &bearer, &id, 4096, &second).await,
        "error.upload.envelope_rejected"
    );

    let row = fixture
        .index
        .read(&AssetId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61"))
        .await
        .expect("the index answers")
        .expect("the session reserved a row when it opened");
    assert!(
        row.blobs.is_empty(),
        "the refused manifest was not recorded"
    );
    assert_eq!(row.chain_head, None);
    assert_eq!(row.amk_version, 0, "a refused epoch is not published");
}

#[tokio::test]
async fn identical_bytes_become_one_object() {
    // Neither asset is published, so neither can lend the other its original: both uploads
    // proceed, and the blob store is what deduplicates them onto one address.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    fixture
        .authority
        .allow_album(&owner(), &second_album(), PROTOCOL_VERSION);
    let (first, second, whole) = blob();

    for album in [album(), second_album()] {
        let mut request = create_request(&fixture.clock, &whole, "original");
        request["album_id"] = serde_json::Value::String(album.as_str().to_owned());
        request["manifest_envelope"]["album_id"] =
            serde_json::Value::String(album.as_str().to_owned());
        // A distinct asset per album: the id is the manifest's, and reserving the *same* id
        // under a second album is a conflict, not a join.
        request["manifest_envelope"]["file_id"] = serde_json::Value::String(format!(
            "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e{:02x}",
            0x61 + u8::from(album == second_album())
        ));

        let id = fixture.open_session_with(&request, &bearer).await;
        fixture
            .chunk(&id, 0, &first, &bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
        fixture
            .chunk(&id, 4096, &second, &bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }

    assert_eq!(
        fixture.blobs.blob_count_for_test().await,
        1,
        "identical ciphertext is one blob, not two"
    );
}

#[tokio::test]
async fn the_same_bytes_in_the_same_album_are_refused_as_a_duplicate() {
    // The other half of the rule, and the one that makes the case above meaningful: within one
    // album a finalized address is `409 error.upload.duplicate_blob`, carrying the asset the
    // client must merge against.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();

    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture
        .chunk(&id, 4096, &second, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    let refusal = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await;
    refusal.assert_status(StatusCode::CONFLICT);
    let problem: serde_json::Value = refusal.json();
    assert_eq!(problem["code"], "error.upload.duplicate_blob");
    assert_eq!(
        problem["existing_asset"], "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61",
        "the client is told which asset to merge against, and nothing else"
    );
}

/// The whole repair (#1370): a deep verdict condemns the bytes, the feed stops listing them, the
/// create that was a duplicate a moment ago opens a session, and its finalization lists them again.
#[tokio::test]
async fn a_corrupt_blob_is_uploaded_again_like_any_other() {
    use capsule_server::attestation::ReceiptLog as _;
    use capsule_server::blob::ContentAddress;
    use capsule_server::index::AssetIndex as _;
    use capsule_server::store::Clock as _;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    finalize_original(&fixture, &bearer, &first, &second).await;
    let address = ContentAddress::parse(&checksum(&whole)).expect("an address");
    let receipts = || async {
        fixture
            .receipts
            .page(&support::owner(), None, 100)
            .await
            .expect("receipts")
            .len()
    };
    let before = receipts().await;

    fixture.blobs.corrupt(&address).await;
    let found = capsule_server::loss::recheck(
        fixture.index.as_ref(),
        fixture.blobs.as_ref(),
        &address,
        fixture.clock.now(),
    )
    .await
    .expect("a recheck");
    assert!(matches!(
        found,
        capsule_server::blob::Recheck::Corrupt { .. }
    ));
    let open = |losses: Vec<capsule_server::index::Loss>| {
        losses
            .iter()
            .filter(|loss| loss.repaired_at.is_none())
            .count()
    };
    assert_eq!(open(fixture.index.losses().await.expect("losses")), 1);

    finalize_original(&fixture, &bearer, &first, &second).await;
    assert_eq!(open(fixture.index.losses().await.expect("losses")), 0);
    assert_eq!(
        fixture.blobs.blob_for_test(&checksum(&whole)).await,
        Some(whole)
    );
    assert_eq!(
        receipts().await,
        before + 1,
        "a repair is attested by a receipt of its own"
    );
}

/// The asset every adoption case asks on behalf of: same owner and album as the default
/// fixture asset, a different id.
const ADOPTER: &str = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e62";

/// Upload `whole` as the default asset's original, through a session, to completion.
async fn finalize_original(fixture: &Fixture, bearer: &str, first: &[u8], second: &[u8]) {
    let whole: Vec<u8> = first.iter().chain(second.iter()).copied().collect();
    let id = fixture.open_session(&whole, "original", bearer).await;
    for (offset, chunk) in [(0_u64, first), (4096, second)] {
        fixture
            .chunk(&id, offset, chunk, bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }
}

/// `POST /v1/upload` for `whole` in `role`, on behalf of [`ADOPTER`].
async fn create_for_adopter(
    fixture: &Fixture,
    bearer: &str,
    whole: &[u8],
    role: &str,
) -> kynos::test::TestResponse {
    let mut request = create_request(&fixture.clock, whole, role);
    request["manifest_envelope"]["file_id"] = ADOPTER.into();
    fixture
        .client
        .post("/v1/upload")
        .header("authorization", bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&request)
        .send()
        .await
}

/// An adoption is held to the check finalization makes: the asset's recorded manifest names other
/// bytes for the role, so the two disagree and the answer is finalization's.
#[tokio::test]
async fn an_adoption_the_assets_manifest_contradicts_is_an_envelope_rejection() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    finalize_original(&fixture, &bearer, &first, &second).await;

    // The adopter's manifest lands first, naming an original that is not these bytes.
    let mut body = create_request(&fixture.clock, b"a create manifest", "provenance");
    body["manifest_envelope"]["file_id"] = ADOPTER.into();
    body["manifest_envelope"]["original_blob_hash"] = checksum(b"other bytes").into();
    body["manifest_envelope"]["metadata_blob_hash"] = checksum(b"a metadata blob").into();
    let manifest = support::sign_provenance_body(&mut body);
    let id = fixture.open_session_with(&body, &bearer).await;
    fixture
        .chunk(&id, 0, &manifest, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(
        fixture.uploads.terminal_for_test(&id).await.status.as_str(),
        "completed"
    );

    let refusal = create_for_adopter(&fixture, &bearer, &whole, "original").await;
    refusal.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        code(&refusal.json::<serde_json::Value>()),
        "error.upload.envelope_rejected"
    );
}

#[tokio::test]
async fn a_second_asset_refused_as_a_duplicate_adopts_the_blob() {
    // #672: the client resolves the `409` as a merge and never uploads these bytes, so the
    // requesting asset must come to name the blob — with a receipt, as any indexed blob has —
    // or the collector counts one holder where two depend on the bytes.
    use capsule_server::blob::ContentAddress;
    use capsule_server::index::AssetIndex as _;
    use capsule_server::store::{AssetId, BlobRole};

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    finalize_original(&fixture, &bearer, &first, &second).await;
    let address = ContentAddress::parse(&checksum(&whole)).expect("an address");

    let refusal = create_for_adopter(&fixture, &bearer, &whole, "original").await;
    refusal.assert_status(StatusCode::CONFLICT);
    let problem: serde_json::Value = refusal.json();
    assert_eq!(code(&problem), "error.upload.duplicate_blob");
    assert_eq!(
        problem["existing_asset"], "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61",
        "the wire answer is the one the merge path already handles"
    );

    let adopter = AssetId::new(ADOPTER);
    let row = fixture
        .index
        .read(&adopter)
        .await
        .expect("the index answers")
        .expect("the adopting asset was reserved");
    assert_eq!(
        row.address_for(BlobRole::Original),
        Some(&address),
        "the requesting asset names the blob it was refused"
    );
    assert_eq!(
        row.blobs
            .iter()
            .find(|blob| blob.address == address)
            .map(|blob| blob.size),
        Some(whole.len() as u64),
        "the adopted size is the store's"
    );
    assert_eq!(
        fixture
            .index
            .reference_count(&address)
            .await
            .expect("the index answers"),
        2,
        "both holders count, so purging one leaves the other's reference"
    );
    let receipts = fixture
        .receipts
        .for_asset(&adopter)
        .await
        .expect("the log answers");
    assert_eq!(receipts.len(), 1, "an adopted blob is receipted once");
    assert_eq!(receipts[0].core.ciphertext_hash.to_hex(), address.as_str());

    // A retried create adopts nothing more: the same answer, no second receipt.
    create_for_adopter(&fixture, &bearer, &whole, "original")
        .await
        .assert_status(StatusCode::CONFLICT);
    assert_eq!(
        fixture
            .receipts
            .for_asset(&adopter)
            .await
            .expect("the log answers")
            .len(),
        1,
        "a retry must not receipt the same reference twice"
    );
    assert_eq!(
        fixture.blobs.blob_count_for_test().await,
        1,
        "adoption stores nothing"
    );
}

/// Publish the default asset, a photo of the seeded album: its original, its metadata and the
/// manifest over them. Returns the original's bytes.
async fn publish_photo(fixture: &Fixture, bearer: &str) -> Vec<u8> {
    let original = support::described("original", 1, &payload(b'o', 8192));
    let metadata = support::described("metadata", 1, &payload(b'm', 4096));
    let mut manifest = create_request(&fixture.clock, b"a create manifest", "provenance");
    manifest["manifest_envelope"]["original_blob_hash"] = checksum(&original).into();
    manifest["manifest_envelope"]["metadata_blob_hash"] = checksum(&metadata).into();
    let record = support::sign_provenance_body(&mut manifest);
    let members = [
        (
            create_request(&fixture.clock, &original, "original"),
            &original,
        ),
        (
            create_request(&fixture.clock, &metadata, "metadata"),
            &metadata,
        ),
        (manifest, &record),
    ];
    for (body, bytes) in members {
        let id = fixture.open_session_with(&body, bearer).await;
        let sent = fixture.chunk(&id, 0, bytes, bearer).send().await;
        sent.assert_status(StatusCode::NO_CONTENT);
        let ended = fixture.uploads.terminal_for_test(&id).await;
        assert_eq!(ended.status.as_str(), "completed");
    }
    original
}

/// `body` as a create of [`ADOPTER`] in the second album.
fn in_second_album(mut body: serde_json::Value) -> serde_json::Value {
    body["album_id"] = second_album().as_str().into();
    body["manifest_envelope"]["album_id"] = second_album().as_str().into();
    body["manifest_envelope"]["file_id"] = ADOPTER.into();
    body
}

async fn create(
    fixture: &Fixture,
    bearer: &str,
    body: &serde_json::Value,
) -> kynos::test::TestResponse {
    let request = fixture.client.post("/v1/upload");
    let request = request.header("authorization", bearer);
    request.json(body).send().await
}

/// A photo in a second album is a second asset over the original the server holds: no byte of it
/// is sent, it is charged once, and either asset can be purged without the other's bytes.
#[tokio::test]
async fn a_photo_in_a_second_album_takes_the_original_the_server_holds() {
    use capsule_server::blob::ContentAddress;
    use capsule_server::index::AssetIndex as _;
    use capsule_server::quota::QuotaStore as _;
    use capsule_server::store::{AssetId, BlobRole};

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let second = second_album();
    let authority = &fixture.authority;
    authority.allow_album(&owner(), &second, PROTOCOL_VERSION);
    let original = publish_photo(&fixture, &bearer).await;
    let address = ContentAddress::parse(&checksum(&original)).unwrap();
    let used = fixture.quotas.usage(&user()).await.unwrap().used;

    let entry = in_second_album(create_request(&fixture.clock, &original, "original"));
    let answer = create(&fixture, &bearer, &entry).await;
    answer.assert_status(StatusCode::CONFLICT);
    let problem: serde_json::Value = answer.json();
    assert_eq!(code(&problem), "error.upload.duplicate_blob");

    let row = fixture.index.read(&AssetId::new(ADOPTER)).await.unwrap();
    let row = row.expect("the entry has a row of its own");
    assert_eq!(row.album_id, second);
    assert_eq!(row.address_for(BlobRole::Original), Some(&address));
    assert_eq!(fixture.index.reference_count(&address).await.unwrap(), 2);
    assert_eq!(fixture.quotas.usage(&user()).await.unwrap().used, used);

    // Only the original is one: a blob sealed for one album has no place in the other.
    let metadata = support::described("metadata", 1, &payload(b'm', 4096));
    let other = in_second_album(create_request(&fixture.clock, &metadata, "metadata"));
    let answer = create(&fixture, &bearer, &other).await;
    answer.assert_status(StatusCode::CREATED);
}

/// The original of an album the caller cannot write to is not theirs to take: they are told what
/// anybody who holds the bytes is told, and send them.
#[tokio::test]
async fn an_original_of_an_album_the_uploader_cannot_write_is_not_taken() {
    use capsule_server::index::AssetIndex as _;
    use capsule_server::membership::MemberRole;
    use capsule_server::store::{AssetId, UserId};

    for role in [None, Some(MemberRole::Reader), Some(MemberRole::Writer)] {
        let (fixture, bob) = with_bob(role).await;
        let second = second_album();
        let authority = &fixture.authority;
        authority.allow_album(&owner(), &second, PROTOCOL_VERSION);
        authority.share(&second, &UserId::new(BOB), MemberRole::Writer);
        let bearer = fixture.bearer().await;
        let original = publish_photo(&fixture, &bearer).await;

        let entry = in_second_album(bobs_request(&fixture, &original));
        let answer = create(&fixture, &bob, &entry).await;
        let row = fixture.index.read(&AssetId::new(ADOPTER)).await.unwrap();
        let taken = row.is_some_and(|row| !row.blobs.is_empty());
        if role == Some(MemberRole::Writer) {
            answer.assert_status(StatusCode::CONFLICT);
            assert!(taken);
        } else {
            answer.assert_status(StatusCode::CREATED);
            assert!(!taken, "{role:?}");
        }
    }
}

#[tokio::test]
async fn an_adoption_the_ledger_cannot_record_is_unavailable_and_records_nothing() {
    use capsule_server::blob::ContentAddress;
    use capsule_server::index::AssetIndex as _;
    use capsule_server::store::{AssetId, BlobRole};

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    finalize_original(&fixture, &bearer, &first, &second).await;

    fixture.ledger.set_unavailable(true);
    let refusal = create_for_adopter(&fixture, &bearer, &whole, "original").await;
    refusal.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(code(&refusal.json()), "error.upload.unavailable");

    let row = fixture
        .index
        .read(&AssetId::new(ADOPTER))
        .await
        .expect("the index answers")
        .expect("the adopting asset was reserved");
    assert_eq!(
        row.address_for(BlobRole::Original),
        None,
        "no row is indexed without its custody entry"
    );
    assert_eq!(
        fixture
            .index
            .reference_count(&ContentAddress::parse(&checksum(&whole)).expect("an address"))
            .await
            .expect("the index answers"),
        1
    );

    // Once the ledger is back, the retry the `503` invited adopts.
    fixture.ledger.set_unavailable(false);
    create_for_adopter(&fixture, &bearer, &whole, "original")
        .await
        .assert_status(StatusCode::CONFLICT);
}

#[tokio::test]
async fn an_adoption_contradicting_a_held_original_is_an_envelope_mismatch() {
    // The adopting asset already holds other bytes as its original. Answering `409` would tell
    // the client its asset now names these bytes, which it cannot: a singular role is named by
    // the signed manifest, and finalization refuses the same re-point.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    finalize_original(&fixture, &bearer, &first, &second).await;

    let other = payload(b'z', CHUNK);
    let mut request = create_request(&fixture.clock, &other, "original");
    request["manifest_envelope"]["file_id"] = ADOPTER.into();
    let id = fixture.open_session_with(&request, &bearer).await;
    fixture
        .chunk(&id, 0, &other, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    let refusal = create_for_adopter(&fixture, &bearer, &whole, "original").await;
    refusal.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(code(&refusal.json()), "error.upload.envelope_mismatch");
}

#[tokio::test]
async fn a_duplicate_whose_bytes_are_gone_opens_a_session_instead_of_adopting() {
    // A dangling reference — a row naming bytes the store lacks — is never adopted: that would
    // receipt custody the server does not have. An ordinary session lets the bytes come back.
    use capsule_server::blob::{BlobStore as _, ContentAddress};

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    finalize_original(&fixture, &bearer, &first, &second).await;
    let address = ContentAddress::parse(&checksum(&whole)).expect("an address");
    assert!(
        fixture
            .blobs
            .remove(&address)
            .await
            .expect("the store answers")
    );

    create_for_adopter(&fixture, &bearer, &whole, "original")
        .await
        .assert_status(StatusCode::CREATED);
}

/// D3, D4: a retry of the asset that holds the bytes, and a member of a `replace`, are refused as
/// duplicates and record nothing. The adoption after them does, and leaves the first asset's row
/// as it was.
#[tokio::test]
async fn a_retry_and_a_replace_member_are_refused_without_adopting() {
    use capsule_server::index::AssetIndex as _;
    use capsule_server::store::AssetId;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let original = publish_photo(&fixture, &bearer).await;
    let holder = AssetId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61");
    let adopter = AssetId::new(ADOPTER);
    let row = || async {
        fixture
            .index
            .read(&holder)
            .await
            .expect("the index answers")
    };
    let entries = || async { fixture.verified_ledger(&owner()).await.len() };
    let (published, before) = (row().await.expect("published"), entries().await);

    let retry = create_request(&fixture.clock, &original, "original");
    let prior = checksum(b"a chain head");
    let mut member = support::replace_request(&fixture.clock, &original, "original", &prior, None);
    member["manifest_envelope"]["file_id"] = ADOPTER.into();
    for request in [&retry, &member] {
        let refusal = create(&fixture, &bearer, request).await;
        refusal.assert_status(StatusCode::CONFLICT);
        assert_eq!(code(&refusal.json()), "error.upload.duplicate_blob");
        assert_eq!(entries().await, before, "nothing was taken into custody");
        assert_eq!(fixture.index.read(&adopter).await.expect("the index"), None);
    }

    create_for_adopter(&fixture, &bearer, &original, "original")
        .await
        .assert_status(StatusCode::CONFLICT);
    assert!(entries().await > before, "a create of another asset adopts");
    assert_eq!(row().await.expect("still there"), published, "additive");
}

#[tokio::test]
async fn a_manifest_is_never_adopted_across_assets() {
    // A signed manifest names its own asset, so two assets cannot share one; the plain `409`
    // stands and nothing is recorded.
    use capsule_server::index::AssetIndex as _;
    use capsule_server::store::{AssetId, BlobRole};

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (request, whole) = provenance_upload(&fixture.clock, |_| {});
    let (first, second) = two_chunks(&whole);
    let id = fixture.open_session_with(&request, &bearer).await;
    for (offset, chunk) in [(0_u64, &first), (4096, &second)] {
        fixture
            .chunk(&id, offset, chunk, &bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }

    create_for_adopter(&fixture, &bearer, &whole, "provenance")
        .await
        .assert_status(StatusCode::CONFLICT);
    let row = fixture
        .index
        .read(&AssetId::new(ADOPTER))
        .await
        .expect("the index answers")
        .expect("the adopting asset was reserved");
    assert_eq!(row.address_for(BlobRole::Provenance), None);
}

#[tokio::test]
async fn a_replayed_chunk_is_a_no_op_that_answers_the_same_offset() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    let first_ack = fixture.chunk(&id, 0, &first, &bearer).send().await;
    first_ack.assert_status(StatusCode::NO_CONTENT);
    first_ack.assert_header("x-capsule-offset", "4096");

    // The same `(upload, offset, checksum)` tuple: the client lost the acknowledgement, not the
    // bytes. It gets the same answer and nothing is appended twice.
    let replay = fixture.chunk(&id, 0, &first, &bearer).send().await;
    replay.assert_status(StatusCode::NO_CONTENT);
    replay.assert_header("x-capsule-offset", "4096");

    assert_eq!(
        fixture.blobs.staged_len_for_test(&id).await,
        Some(4096),
        "a replay appends nothing"
    );
}

#[tokio::test]
async fn every_chunk_rule_is_refused_with_its_status_and_code() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    // Missing offset.
    let response = fixture
        .client
        .patch(&format!("/v1/upload/{id}"))
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("x-capsule-checksum", &checksum(&first))
        .body("application/octet-stream", first.clone())
        .send()
        .await;
    response.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        code(&response.json::<serde_json::Value>()),
        "error.upload.missing_offset"
    );

    // Missing checksum — the idempotency tuple is undefined without it.
    let response = fixture
        .client
        .patch(&format!("/v1/upload/{id}"))
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("x-capsule-offset", "0")
        .body("application/octet-stream", first.clone())
        .send()
        .await;
    response.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        code(&response.json::<serde_json::Value>()),
        "error.upload.missing_checksum"
    );

    // A checksum that is not the body's: nothing is persisted.
    let response = fixture
        .chunk(&id, 0, &first, &bearer)
        .header("x-capsule-checksum", &checksum(&second))
        .send()
        .await;
    response.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        code(&response.json::<serde_json::Value>()),
        "error.upload.checksum_mismatch"
    );
    assert_eq!(
        fixture.blobs.staged_len_for_test(&id).await,
        Some(0),
        "a corrupted chunk leaves the offset where it was"
    );

    // An empty body.
    let empty: Vec<u8> = Vec::new();
    let response = fixture.chunk(&id, 0, &empty, &bearer).send().await;
    response.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        code(&response.json::<serde_json::Value>()),
        "error.upload.empty_chunk"
    );

    // A non-final chunk that is not 4 KiB-aligned.
    let unaligned = payload(b'c', 4000);
    let response = fixture.chunk(&id, 0, &unaligned, &bearer).send().await;
    response.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        code(&response.json::<serde_json::Value>()),
        "error.upload.chunk_not_aligned"
    );

    // A body that is not opaque bytes.
    let response = fixture
        .client
        .patch(&format!("/v1/upload/{id}"))
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&first))
        .json(&serde_json::json!({ "not": "bytes" }))
        .send()
        .await;
    response.assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(
        code(&response.json::<serde_json::Value>()),
        "error.upload.unsupported_media_type"
    );

    // An offset off the 4 KiB grid, even for the range that ends the blob.
    let response = fixture
        .chunk(&id, 100, &second[100..], &bearer)
        .send()
        .await;
    response.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        code(&response.json::<serde_json::Value>()),
        "error.upload.chunk_not_aligned"
    );

    // A range past a gap commits where it lies: the prefix stays at zero, and the set says so.
    let response = fixture.chunk(&id, 4096, &second, &bearer).send().await;
    response.assert_status(StatusCode::NO_CONTENT);
    assert_eq!(response.header("x-capsule-offset"), Some("0"));
    assert_eq!(response.header("x-capsule-committed"), Some("4096-8191"));
    assert_eq!(
        response.header("x-capsule-upload-status"),
        Some("uploading")
    );
}

/// A committed range sent again is a duplicate whatever its bytes: nothing is written, nothing
/// compared, and a committed byte is never touched (transfer/upload.md, admission).
#[tokio::test]
async fn a_committed_range_sent_again_writes_nothing_whatever_its_bytes() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // Offset 0 again, with different bytes: answered as the duplicate it is, and dropped.
    let response = fixture.chunk(&id, 0, &second, &bearer).send().await;
    response.assert_status(StatusCode::NO_CONTENT);
    assert_eq!(response.header("x-capsule-offset"), Some("4096"));
    assert_eq!(response.header("x-capsule-committed"), Some("0-4095"));

    // The rest lands, and the blob finalizes from the bytes that first committed.
    fixture
        .chunk(&id, 4096, &second, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(
        terminal_status(&fixture, &id).await,
        "completed",
        "the duplicate's bytes never reached the stage"
    );
}

/// A range that is partly committed is refused with the set to re-plan from, on the body and on
/// `X-Capsule-Committed`, and writes nothing; it carries no wait, because nothing is in flight.
#[tokio::test]
async fn a_partly_committed_range_is_a_range_conflict_carrying_the_committed_set() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    let response = fixture.chunk(&id, 0, &whole, &bearer).send().await;
    response.assert_status(StatusCode::CONFLICT);
    assert_eq!(response.header("x-capsule-committed"), Some("0-4095"));
    assert!(
        response.header("retry-after").is_none(),
        "a conflict with committed bytes is not waited out"
    );
    let body: serde_json::Value = response.json();
    assert_eq!(code(&body), "error.upload.range_conflict");
    assert_eq!(body["committed"], "0-4095");
    assert_eq!(
        fixture.blobs.staged_len_for_test(&id).await,
        Some(4096),
        "nothing of the refused range was written"
    );
}

#[tokio::test]
async fn a_chunk_past_the_declared_size_fails_the_session() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // 8 KiB more onto an 8 KiB declaration: the declaration is broken, so the session is
    // unsalvageable by definition.
    let too_much = payload(b'd', 8192);
    let response = fixture.chunk(&id, 4096, &too_much, &bearer).send().await;
    response.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        code(&response.json::<serde_json::Value>()),
        "error.upload.size_exceeded"
    );

    let record = fixture
        .uploads
        .read_for_test(&id)
        .await
        .expect("the session is retained as a receipt");
    assert_eq!(record.status.as_str(), "failed_processing");
    assert_eq!(
        fixture.blobs.staged_len_for_test(&id).await,
        None,
        "a failed session's bytes are dropped"
    );
}

/// The declaration is checked before the overlap: a range that is both is past the size, and ends
/// the session, rather than a conflict the client would re-plan from for ever.
#[tokio::test]
async fn a_range_past_the_declared_size_fails_the_session_even_where_it_overlaps() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    let too_much = payload(b'd', 12 * 1024);
    let response = fixture.chunk(&id, 0, &too_much, &bearer).send().await;
    response.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        code(&response.json::<serde_json::Value>()),
        "error.upload.size_exceeded"
    );
    let record = fixture
        .uploads
        .read_for_test(&id)
        .await
        .expect("the session is retained as a receipt");
    assert_eq!(record.status.as_str(), "failed_processing");
}

#[tokio::test]
async fn a_chunk_past_the_protocol_ceiling_is_refused() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    // One byte past 16 MiB, and comfortably under the 32 MiB transport backstop — which is why
    // this rejection is the protocol's coded one rather than a bare framework `413`.
    let oversized = payload(b'e', 16 * 1024 * 1024 + 1);
    let response = fixture.chunk(&id, 0, &oversized, &bearer).send().await;
    response.assert_status(StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        code(&response.json::<serde_json::Value>()),
        "error.upload.chunk_too_large"
    );
}

#[tokio::test]
async fn a_foreign_session_is_indistinguishable_from_an_unknown_one() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    let unknown = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eee";

    let intruder = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000ff")
        .await;

    // Every operation answers the session somebody else holds exactly as it answers one that
    // was never opened — status, code and body — so a guessed id confirms nothing.
    for method in ["PATCH", "HEAD", "DELETE"] {
        let ask = |session: &str| {
            let request = fixture
                .client
                .method(
                    method.parse().expect("an HTTP method"),
                    &format!("/v1/upload/{session}"),
                )
                .header("authorization", &intruder)
                .header("x-capsule-protocol", PROTOCOL_VERSION);
            if method == "PATCH" {
                request
                    .header("x-capsule-offset", "0")
                    .header("x-capsule-checksum", &checksum(&first))
                    .body("application/octet-stream", first.clone())
            } else {
                request
            }
        };
        let foreign = ask(&id).send().await;
        let never = ask(unknown).send().await;
        foreign.assert_status(StatusCode::NOT_FOUND);
        never.assert_status(StatusCode::NOT_FOUND);
        assert_eq!(
            support::masked_request_id(foreign.bytes()),
            support::masked_request_id(never.bytes()),
            "{method} tells them apart"
        );
        if method != "HEAD" {
            assert_eq!(
                code(&foreign.json::<serde_json::Value>()),
                "error.upload.session_not_found"
            );
        }
    }

    // And the intruder's attempts left the session exactly as the uploader left it.
    assert_eq!(fixture.blobs.staged_len_for_test(&id).await, Some(0));
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn an_unknown_session_is_indistinguishable_from_an_expired_one() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, _) = blob();

    let response = fixture
        .chunk("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eee", 0, &first, &bearer)
        .send()
        .await;
    response.assert_status(StatusCode::NOT_FOUND);
    assert_eq!(
        code(&response.json::<serde_json::Value>()),
        "error.upload.session_not_found"
    );
}

#[tokio::test]
async fn a_chunk_after_finalization_is_refused() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture
        .chunk(&id, 4096, &second, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // The terminal outcome is read through `HEAD`; a chunk against it is refused.
    let response = fixture.chunk(&id, 0, &first, &bearer).send().await;
    response.assert_status(StatusCode::CONFLICT);
    assert_eq!(
        code(&response.json::<serde_json::Value>()),
        "error.upload.session_not_active"
    );
}

/// L3: a session that expired, one that was discarded and one that never existed get one answer,
/// on every operation, and the client's create opens a fresh session.
#[tokio::test]
async fn an_expired_a_discarded_and_an_unknown_session_are_one_404() {
    use capsule_server::store::upload::LIFETIME_CAP;
    use capsule_server::store::{UploadId, UploadSessionStore as _};

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let expired = fixture.open_session(&whole, "original", &bearer).await;
    fixture.clock.advance(LIFETIME_CAP);
    // The day outlived the access token too.
    let bearer = fixture.bearer().await;
    let discarded = fixture
        .open_session(&payload(b'd', CHUNK), "derivative", &bearer)
        .await;
    fixture
        .uploads
        .discard(&UploadId::new(discarded.as_str()))
        .await
        .expect("the store discards");
    let never = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eee";

    for method in ["PATCH", "HEAD", "DELETE"] {
        let mut answers = Vec::new();
        for id in [expired.as_str(), discarded.as_str(), never] {
            let request = if method == "PATCH" {
                fixture.chunk(id, 0, &first, &bearer)
            } else {
                fixture
                    .client
                    .method(
                        method.parse().expect("an HTTP method"),
                        &format!("/v1/upload/{id}"),
                    )
                    .header("authorization", &bearer)
            };
            let answer = request.send().await;
            answer.assert_status(StatusCode::NOT_FOUND);
            if method != "HEAD" {
                assert_eq!(code(&answer.json()), "error.upload.session_not_found");
            }
            answers.push(support::masked_request_id(answer.bytes()));
        }
        assert_eq!(answers[0], answers[2], "{method}: expired and unknown");
        assert_eq!(answers[1], answers[2], "{method}: discarded and unknown");
    }

    let again = fixture.open_session(&whole, "original", &bearer).await;
    assert_ne!(again, expired, "the client starts that blob again");
}

/// H4: a session is its uploader's account's, not an access token's. The token that opened it is
/// rotated away in the middle of the transfer, and the new one finishes it.
#[tokio::test]
async fn a_refresh_in_the_middle_of_an_upload_does_not_end_it() {
    let fixture = Fixture::working();
    let pair = fixture.login().await;
    let opened_with = format!("Bearer {}", pair.access_token);
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &opened_with).await;
    fixture
        .chunk(&id, 0, &first, &opened_with)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    let refreshed: capsule_server::routes::auth::TokenResponse = fixture
        .client
        .post("/v1/auth/refresh")
        .header("accept", "application/json")
        .json(&serde_json::json!({ "refresh_token": pair.refresh_token }))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let bearer = format!("Bearer {}", refreshed.access_token);
    assert_ne!(bearer, opened_with);

    let resumed = head(&fixture, &bearer, &id).await;
    resumed.assert_status(StatusCode::OK);
    resumed.assert_header("x-capsule-offset", "4096");
    fixture
        .chunk(&id, 4096, &second, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
}

/// The fields of every event logged while it is installed, and its `level`.
#[derive(Clone, Default)]
struct Logged(std::sync::Arc<std::sync::Mutex<Vec<std::collections::BTreeMap<String, String>>>>);

impl Logged {
    /// Whether one line names both the session and the code. The path calls a session
    /// `upload_id` and the finalizer calls it `upload`.
    fn names(&self, id: &str, code: &str) -> bool {
        self.0.lock().expect("the log").iter().any(|line| {
            let field = |name: &str| line.get(name).map(String::as_str);
            (field("upload_id") == Some(id) || field("upload") == Some(id))
                && field("code") == Some(code)
        })
    }

    /// Whether a line at `level` names the session.
    fn names_at(&self, id: &str, level: &str) -> bool {
        self.0.lock().expect("the log").iter().any(|line| {
            line.get("upload_id").map(String::as_str) == Some(id)
                && line.get("level").map(String::as_str) == Some(level)
        })
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Logged {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Fields(std::collections::BTreeMap<String, String>);
        impl tracing::field::Visit for Fields {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.0.insert(field.name().to_owned(), value.to_owned());
            }
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.insert(field.name().to_owned(), format!("{value:?}"));
            }
        }
        let mut fields = Fields(std::collections::BTreeMap::new());
        event.record(&mut fields);
        let level = event.metadata().level().to_string();
        fields.0.insert("level".to_owned(), level);
        self.0.lock().expect("the log").push(fields.0);
    }
}

/// H5: what the client is told by code, the operator finds in the log by the upload id and the
/// same code, whether the request was refused or the finalization behind it.
#[tokio::test]
async fn every_refusal_is_logged_with_its_upload_id_and_code() {
    use tracing_subscriber::layer::SubscriberExt as _;

    let logged = Logged::default();
    // This runtime has one thread, so the server's work is logged here too.
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(logged.clone()));
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    let unknown = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eee";

    let refused = fixture.chunk(&id, 1, &first, &bearer).send().await;
    let refusal = code(&refused.json()).to_owned();
    assert_ne!(refusal, "<no code>");
    assert!(logged.names(&id, &refusal), "a chunk: {refusal}");

    head(&fixture, &bearer, unknown)
        .await
        .assert_status(StatusCode::NOT_FOUND);
    assert!(logged.names(unknown, "error.upload.session_not_found"));

    // The declaration is honest about neither chunk, so the re-hash refuses the bytes.
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let refusal = refused_at_finalization(&fixture, &bearer, &id, 4096, &first).await;
    assert_eq!(refusal, "error.upload.content_hash_mismatch");
    assert!(logged.names(&id, &refusal), "a finalization: {refusal}");

    let cancelled = fixture
        .client
        .delete(&format!("/v1/upload/{id}"))
        .header("authorization", &bearer)
        .send()
        .await;
    cancelled.assert_status(StatusCode::CONFLICT);
    assert!(logged.names(&id, "error.upload.session_not_active"));
}

// ===========================================================================================
// Finalization
// ===========================================================================================

#[tokio::test]
async fn bytes_that_do_not_hash_to_the_declaration_fail_the_session() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();

    // Declare the blob, then send different bytes for the second chunk. Each chunk's own
    // checksum is honest, so only the whole-blob recomputation can catch this — which is
    // exactly what invariant 14 is for.
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    let substituted = payload(b'z', 4096);
    assert_eq!(
        refused_at_finalization(&fixture, &bearer, &id, 4096, &substituted).await,
        "error.upload.content_hash_mismatch"
    );

    let record = fixture.uploads.read_for_test(&id).await.expect("a receipt");
    assert_eq!(record.status.as_str(), "failed_processing");
    assert_eq!(fixture.blobs.staged_len_for_test(&id).await, None);
    assert_eq!(
        fixture.blobs.blob_count_for_test().await,
        0,
        "nothing is committed when the hash does not match"
    );
}

#[tokio::test]
async fn finalization_re_checks_the_envelope_against_the_present() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // The device is revoked while the transfer is in flight. Creation validated against a
    // directory that carried it; finalization must not.
    fixture.authority.revoke_device(&support::user(), device());

    assert_eq!(
        refused_at_finalization(&fixture, &bearer, &id, 4096, &second).await,
        "error.upload.envelope_rejected"
    );
    assert_eq!(
        fixture.blobs.blob_count_for_test().await,
        0,
        "a write refused at finalization commits nothing"
    );
}

#[tokio::test]
async fn a_closed_album_stops_a_transfer_that_was_already_in_flight() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture.authority.close_album(&owner(), &album());

    assert_eq!(
        refused_at_finalization(&fixture, &bearer, &id, 4096, &second).await,
        "error.upload.envelope_rejected"
    );
}

#[tokio::test]
async fn unsharing_a_member_stops_a_transfer_that_was_already_in_flight() {
    // Finalization re-asks the authority for the *uploader*, so a writer removed from the roster
    // between the first chunk and the last is refused where a closed album is refused.
    use capsule_server::membership::MemberRole;

    let (fixture, bearer) = with_bob(Some(MemberRole::Writer)).await;
    let (first, second, whole) = blob();
    let id = fixture
        .open_session_with(&bobs_request(&fixture, &whole), &bearer)
        .await;

    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture
        .authority
        .unshare(&album(), &capsule_server::store::UserId::new(BOB));

    assert_eq!(
        refused_at_finalization(&fixture, &bearer, &id, 4096, &second).await,
        "error.upload.envelope_rejected"
    );
    assert_eq!(
        fixture.blobs.blob_count_for_test().await,
        0,
        "a write refused at finalization commits nothing"
    );
}

#[tokio::test]
async fn losing_the_finalize_claim_is_a_race_rather_than_a_failure() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // A concurrent finalizer takes the claim in the one window this request cannot see: after
    // its own chunk is recorded and before it reaches `claim_finalize`. The chunk was still
    // accepted, so answering it with a `409` — as the Salvo server did — would tell the client
    // its own good work had failed.
    fixture.uploads.claim_after_next_progress();

    let response = fixture.chunk(&id, 4096, &second, &bearer).send().await;
    response.assert_status(StatusCode::NO_CONTENT);
    response.assert_header("x-capsule-offset", "8192");
    response.assert_header("x-capsule-upload-status", "waiting_for_processing");
}

/// The completing `PATCH` and `HEAD` are answered within a bound that does not depend on the
/// blob: a re-hash that never ends — a stage whose every read is parked — holds up neither, and
/// the finalization they started still reaches `Completed` once the disk answers.
#[tokio::test]
async fn neither_the_completing_chunk_nor_head_waits_for_the_re_hash() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // Every read of the stage parks: the re-hash is as slow as a 4 GiB blob on a slow disk.
    let hold = fixture.blobs.hold_staged_reads();
    let bound = Duration::from_secs(5);
    let done = tokio::time::timeout(bound, fixture.chunk(&id, 4096, &second, &bearer).send())
        .await
        .expect("the completing chunk is answered while the re-hash is parked");
    done.assert_status(StatusCode::NO_CONTENT);
    done.assert_header("x-capsule-upload-status", "waiting_for_processing");
    tokio::time::timeout(bound, hold.entered.notified())
        .await
        .expect("the detached finalization reached the re-hash");

    let polled = tokio::time::timeout(bound, head(&fixture, &bearer, &id))
        .await
        .expect("HEAD is answered while the re-hash is parked");
    polled.assert_status(StatusCode::OK);
    polled.assert_header("x-capsule-offset", "8192");
    polled.assert_header("x-capsule-upload-status", "waiting_for_processing");
    assert_eq!(polled.header("x-capsule-upload-error"), None);

    // The disk answers; the finalization nobody is waiting on finishes.
    // One permit is enough: each parked read gives it back as it goes on.
    hold.release.add_permits(1);
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
    head(&fixture, &bearer, &id)
        .await
        .assert_header("x-capsule-upload-status", "completed");
    assert_indexed_and_stored(&fixture, &bearer, &whole).await;
}

#[tokio::test]
async fn an_acknowledged_chunk_that_did_not_land_is_the_servers_inconsistency() {
    use tracing_subscriber::layer::SubscriberExt as _;

    let logged = Logged::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(logged.clone()));
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    // The range is recorded and acknowledged, and the stage under it is lost: the committed set
    // names bytes the server no longer holds, and no re-send can bring them back.
    fixture.blobs.swallow_next_append();
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    assert!(!logged.names_at(&id, "ERROR"), "nothing is wrong yet");
    let response = fixture.chunk(&id, 4096, &second, &bearer).send().await;
    response.assert_status(StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        response.header("retry-after").is_none(),
        "a failure a retry cannot repair is never told to wait"
    );
    assert!(logged.names_at(&id, "ERROR"), "an operator has to look");
    assert_eq!(
        code(&response.json::<serde_json::Value>()),
        "error.upload.storage_inconsistent"
    );
    assert_eq!(
        fixture.blobs.staged_len_for_test(&id).await,
        None,
        "and the write recreated no stage"
    );
}

// ===========================================================================================
// Progress and cancellation
// ===========================================================================================

#[tokio::test]
async fn head_reports_the_authoritative_offset_and_state() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    let before = fixture
        .client
        .head(&format!("/v1/upload/{id}"))
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await;
    before.assert_status(StatusCode::OK);
    before.assert_header("x-capsule-offset", "0");
    before.assert_header("x-capsule-content-length", "8192");
    before.assert_header("x-capsule-upload-status", "pending");
    before.assert_header("cache-control", "no-store");
    before.assert_header(
        "x-capsule-advice",
        "chunk=262144, sessions=4, ranges=1, ttl=300",
    );
    before.assert_header("x-capsule-session-expires-in", "86400");
    before.assert_header("x-capsule-session-idle-expires-in", "3600");
    assert!(before.bytes().is_empty(), "a HEAD carries no body");

    // Time passes before the first chunk: the cap counts down from creation, and the floor
    // restarts from the chunk.
    fixture.clock.advance(jiff::SignedDuration::from_secs(600));
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture.clock.advance(jiff::SignedDuration::from_secs(60));

    let after = fixture
        .client
        .head(&format!("/v1/upload/{id}"))
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await;
    after.assert_header("x-capsule-offset", "4096");
    after.assert_header("x-capsule-upload-status", "uploading");
    after.assert_header("x-capsule-session-expires-in", "85740");
    after.assert_header("x-capsule-session-idle-expires-in", "3540");
}

#[tokio::test]
async fn cancelling_takes_the_session_and_its_bytes_together() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    fixture
        .client
        .delete(&format!("/v1/upload/{id}"))
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    assert!(fixture.uploads.read_for_test(&id).await.is_none());
    assert_eq!(fixture.blobs.staged_len_for_test(&id).await, None);

    // And it is now indistinguishable from a session that never existed.
    fixture
        .client
        .head(&format!("/v1/upload/{id}"))
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_finalizing_session_is_not_interruptible() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture.uploads.claim_for_test(&id).await;

    let response = fixture
        .client
        .delete(&format!("/v1/upload/{id}"))
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await;
    response.assert_status(StatusCode::CONFLICT);
    assert_eq!(
        code(&response.json::<serde_json::Value>()),
        "error.upload.session_not_active"
    );
}

// ===========================================================================================
// Collaborator failure
// ===========================================================================================

#[tokio::test]
async fn a_store_that_cannot_answer_is_a_coded_503_with_retry_after() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    fixture.uploads.set_unavailable(true);

    let chunking = fixture.chunk(&id, 0, &first, &bearer).send().await;
    chunking.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    assert_waits(&chunking, "error.upload.unavailable");

    let creating = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await;
    creating.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    assert_waits(&creating, "error.upload.unavailable");
}

/// The refusal carries `code` and its wait in seconds, as `retry_after` and as `Retry-After`: a
/// duration, so a client whose clock is wrong waits as long as any other
/// (transfer/index.md, D2).
fn assert_waits(response: &kynos::test::TestResponse, expected: &str) {
    let body = response.json::<serde_json::Value>();
    assert_eq!(code(&body), expected);
    let member = body["retry_after"].as_u64().expect("a wait names itself");
    let header = response
        .header("retry-after")
        .expect("and repeats it on Retry-After")
        .parse::<u64>()
        .expect("in delta-seconds");
    assert!(header > 0, "a wait is never zero seconds from now");
    assert_eq!(header, member, "the header and the member name one wait");
}

// ===========================================================================================
// Hostile clients (transfer/upload.md, Hostile Clients)
// ===========================================================================================

#[tokio::test]
async fn a_full_disk_mid_chunk_is_a_507_and_the_retry_at_the_same_offset_lands() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    fixture.blobs.fill_disk_on_next_append();
    let full = fixture.chunk(&id, 0, &first, &bearer).send().await;
    full.assert_status(StatusCode::INSUFFICIENT_STORAGE);
    assert_waits(&full, "error.upload.storage_full");
    assert_eq!(
        fixture.blobs.staged_len_for_test(&id).await,
        Some(0),
        "nothing of the refused chunk was kept"
    );

    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture
        .chunk(&id, 4096, &second, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(
        fixture
            .blobs
            .blob_for_test(&checksum(&whole))
            .await
            .as_deref(),
        Some(whole.as_slice()),
        "and the upload completes with exactly its bytes"
    );
}

/// A disk that fills after the last range landed fails the finalization with the code that says
/// so, commits nothing, and gives the reservation back: the same upload opened again lands.
#[tokio::test]
async fn a_full_disk_at_the_finalize_commit_fails_with_storage_full() {
    use capsule_server::quota::QuotaStore as _;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    fixture.blobs.fill_disk_on_next_commit();
    let code = refused_at_finalization(&fixture, &bearer, &id, 4096, &second).await;
    assert_eq!(code, "error.upload.storage_full");
    assert_eq!(fixture.blobs.blob_for_test(&checksum(&whole)).await, None);
    assert_eq!(fixture.blobs.staged_len_for_test(&id).await, None);
    let uploader = fixture
        .uploads
        .read_for_test(&id)
        .await
        .expect("readable")
        .upload_user_id;
    let usage = fixture.quotas.usage(&uploader).await.expect("answers");
    assert_eq!(usage.used, 0, "nothing is stored, so nothing is charged");

    let again = fixture.open_session(&whole, "original", &bearer).await;
    for (offset, bytes) in [(0, &first), (4096, &second)] {
        fixture
            .chunk(&again, offset, bytes, &bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }
    assert_eq!(terminal_status(&fixture, &again).await, "completed");
}

/// A chunk that breaks the declaration ends the session, status first: while the store refuses
/// that write, the session keeps its stage and still takes the ranges it was opened for.
#[tokio::test]
async fn a_refusal_the_store_cannot_record_leaves_the_session_whole() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    fixture.uploads.refuse_status_writes(true);
    let past_the_end = vec![7_u8; 2 * whole.len()];
    let refused = fixture
        .chunk(&id, 4096, &past_the_end, &bearer)
        .send()
        .await;
    refused.assert_status(StatusCode::BAD_REQUEST);
    fixture.uploads.refuse_status_writes(false);

    fixture
        .chunk(&id, 4096, &second, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
}

/// A failed flush fails the session, and until a restart the store opens no new one and still
/// reads (transfer/index.md, F1 and F4).
#[tokio::test]
async fn a_failed_flush_fails_the_session_and_the_degraded_root_opens_no_new_one() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    fixture.blobs.set_degraded(true);
    let failed = fixture.chunk(&id, 4096, &second, &bearer).send().await;
    failed.assert_status(StatusCode::INTERNAL_SERVER_ERROR);
    let problem: serde_json::Value = failed.json();
    assert_eq!(problem["code"], "error.upload.storage_failed");
    assert_eq!(
        fixture.blobs.staged_len_for_test(&id).await,
        None,
        "the stage is deleted, never flushed again"
    );
    let head = head(&fixture, &bearer, &id).await;
    head.assert_status(StatusCode::OK);
    head.assert_header("x-capsule-upload-status", "failed_processing");
    head.assert_header("x-capsule-upload-error", "error.upload.storage_failed");
    // The retry of the same chunk cannot turn the lost range into an acknowledged one.
    fixture
        .chunk(&id, 4096, &second, &bearer)
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);

    let create = || {
        fixture
            .client
            .post("/v1/upload")
            .header("authorization", &bearer)
            .header("x-capsule-protocol", PROTOCOL_VERSION)
            .json(&create_request(&fixture.clock, &whole, "original"))
            .send()
    };
    let refused = create().await;
    refused.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    assert_waits(&refused, "error.upload.unavailable");

    fixture.blobs.set_degraded(false);
    create().await.assert_status(StatusCode::CREATED);
}

/// Below the free-space reserve a new session and a new range both wait, and the session that was
/// open finishes once there is room.
#[tokio::test]
async fn below_the_reserve_a_session_and_a_range_wait_and_then_land() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    fixture.blobs.set_below_reserve(true);
    let refused = fixture.chunk(&id, 4096, &second, &bearer).send().await;
    refused.assert_status(StatusCode::INSUFFICIENT_STORAGE);
    assert_waits(&refused, "error.upload.storage_full");
    // Other bytes: a create for the same ones answers the session already open.
    let other = whole.iter().rev().copied().collect::<Vec<_>>();
    let refused = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &other, "metadata"))
        .send()
        .await;
    refused.assert_status(StatusCode::INSUFFICIENT_STORAGE);
    assert_waits(&refused, "error.upload.storage_full");

    fixture.blobs.set_below_reserve(false);
    fixture
        .chunk(&id, 4096, &second, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
}

#[tokio::test]
async fn a_full_disk_at_creation_is_a_507_that_leaves_no_session() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, _, whole) = blob();

    fixture.blobs.fill_disk_on_next_begin();
    let response = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await;
    response.assert_status(StatusCode::INSUFFICIENT_STORAGE);
    assert_waits(&response, "error.upload.storage_full");

    // And the retry opens a fresh session rather than finding a half-made one.
    fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await
        .assert_status(StatusCode::CREATED);
}

/// A crash between a range's fsync and its record leaves bytes on the stage that the committed
/// set does not cover. They are garbage: the client, never acknowledged, sends the range again,
/// and it lands over them.
#[tokio::test]
async fn a_range_written_but_never_recorded_is_simply_sent_again() {
    use capsule_server::blob::BlobStore as _;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    // Garbage where the first range belongs — a write that died mid-way, never recorded.
    fixture
        .blobs
        .write_staged(
            &capsule_server::store::UploadId::new(id.as_str()),
            0,
            &payload(b'z', 4096),
        )
        .await
        .expect("the stage takes the bytes");
    let head = head(&fixture, &bearer, &id).await;
    head.assert_header("x-capsule-offset", "0");
    head.assert_header("x-capsule-committed", "");

    // The client, never having been acknowledged, sends the range again.
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(fixture.blobs.staged_len_for_test(&id).await, Some(4096));
    fixture
        .chunk(&id, 4096, &second, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(
        fixture
            .blobs
            .blob_for_test(&checksum(&whole))
            .await
            .as_deref(),
        Some(whole.as_slice())
    );
}

/// Two requests for one range never write it at once. A range overlapping one in flight is a
/// `range_conflict` with `Retry-After` at once, and writes nothing; a re-send of exactly the
/// range in flight — the lost acknowledgement a current client re-sends after — waits for the
/// first attempt and is answered as the duplicate it then is.
#[tokio::test]
async fn a_range_sent_while_it_is_in_flight_waits_or_conflicts() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    // Park the first write inside the blob store, so the later requests arrive while the
    // first holds its claim.
    let hold = fixture.blobs.hold_appends();
    let racing = async {
        let one = fixture.chunk(&id, 0, &first, &bearer).send();
        let rest = async {
            hold.entered.notified().await;
            let overlap = fixture.chunk(&id, 0, &whole, &bearer).send().await;
            let resend = fixture.chunk(&id, 0, &first, &bearer).send();
            let release = async {
                assert!(
                    tokio::time::timeout(
                        std::time::Duration::from_millis(50),
                        hold.entered.notified()
                    )
                    .await
                    .is_err(),
                    "neither later request reached the blob store"
                );
                hold.release.add_permits(1);
            };
            let (resend, ()) = tokio::join!(resend, release);
            (overlap, resend)
        };
        tokio::join!(one, rest)
    };
    let (one, (overlap, resend)) = racing.await;
    one.assert_status(StatusCode::NO_CONTENT);
    one.assert_header("x-capsule-offset", "4096");

    overlap.assert_status(StatusCode::CONFLICT);
    overlap.assert_header("x-capsule-committed", "");
    assert!(
        overlap.header("retry-after").is_some(),
        "a conflict with a range in flight is waited out"
    );
    let body: serde_json::Value = overlap.json();
    assert_eq!(code(&body), "error.upload.range_conflict");

    resend.assert_status(StatusCode::NO_CONTENT);
    resend.assert_header("x-capsule-committed", "0-4095");
    assert_eq!(
        fixture.blobs.staged_len_for_test(&id).await,
        Some(4096),
        "the range was written exactly once"
    );
}

/// A session's in-flight cap is fixed at creation and advertised as `ranges`; one range more,
/// even a disjoint one, is `too_many_in_flight` with `Retry-After`, and writes nothing.
#[tokio::test]
async fn a_range_past_the_in_flight_cap_is_refused_with_a_wait() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    let head = head(&fixture, &bearer, &id).await;
    assert!(
        head.header("x-capsule-advice")
            .is_some_and(|advice| advice.contains("ranges=1")),
        "a new session is advertised its cap of one"
    );

    let hold = fixture.blobs.hold_appends();
    let racing = async {
        let one = fixture.chunk(&id, 0, &first, &bearer).send();
        let two = async {
            hold.entered.notified().await;
            let refused = fixture.chunk(&id, 4096, &second, &bearer).send().await;
            hold.release.add_permits(1);
            refused
        };
        tokio::join!(one, two)
    };
    let (one, two) = racing.await;
    one.assert_status(StatusCode::NO_CONTENT);
    two.assert_status(StatusCode::CONFLICT);
    assert!(two.header("retry-after").is_some());
    assert!(
        two.header("x-capsule-committed").is_none(),
        "only a range conflict carries the set"
    );
    assert_eq!(code(&two.json()), "error.upload.too_many_in_flight");

    hold.release.add_permits(8);
    fixture
        .chunk(&id, 4096, &second, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
}

/// C10: a session created at the protocol's limit takes 16 ranges at once, says so, and refuses a
/// 17th until one of them has landed.
#[tokio::test]
async fn a_session_at_the_limit_takes_sixteen_ranges_at_once_and_no_more() {
    use capsule_server::upload::chunk::MAX_IN_FLIGHT_RANGES;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let blocks = usize::from(MAX_IN_FLIGHT_RANGES) + 1;
    assert_eq!(blocks, 17);
    let whole = payload(b'c', blocks * CHUNK);
    let block = |index: usize| &whole[index * CHUNK..(index + 1) * CHUNK];
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .uploads
        .cap_in_flight_for_test(&id, MAX_IN_FLIGHT_RANGES)
        .await;
    let advised = head(&fixture, &bearer, &id).await;
    assert!(
        advised
            .header("x-capsule-advice")
            .is_some_and(|advice| advice.contains("ranges=16"))
    );

    let hold = fixture.blobs.hold_appends();
    let send = |index: usize| {
        fixture
            .chunk(&id, (index * CHUNK) as u64, block(index), &bearer)
            .send()
    };
    // Each is parked inside its write before the next is sent.
    let mut parked = Vec::new();
    for index in 0..16 {
        let mut next = Box::pin(send(index));
        tokio::select! {
            answered = &mut next => panic!("range {index} was answered early: {answered:?}"),
            () = hold.entered.notified() => parked.push(next),
        }
    }
    let refused = send(16).await;
    refused.assert_status(StatusCode::CONFLICT);
    assert_eq!(code(&refused.json()), "error.upload.too_many_in_flight");
    hold.release.add_permits(blocks);
    for landed in parked {
        landed.await.assert_status(StatusCode::NO_CONTENT);
    }
    send(16).await.assert_status(StatusCode::NO_CONTENT);
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
}

/// The committed set holds at most 64 fragments: a range that would make a 65th is
/// `too_fragmented` and writes nothing, while a range that fills a gap is still admitted.
#[tokio::test]
async fn a_range_past_the_fragment_bound_is_refused_and_a_gap_fill_is_not() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let blocks = 130;
    let whole = payload(b'f', blocks * CHUNK);
    let block = |index: usize| &whole[index * CHUNK..(index + 1) * CHUNK];
    let id = fixture.open_session(&whole, "original", &bearer).await;

    // Every other block: 64 fragments, with a gap after each.
    for index in (0..128).step_by(2) {
        fixture
            .chunk(&id, (index * CHUNK) as u64, block(index), &bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }
    let refused = fixture
        .chunk(&id, (129 * CHUNK) as u64, block(129), &bearer)
        .send()
        .await;
    refused.assert_status(StatusCode::CONFLICT);
    assert!(
        refused.header("retry-after").is_none(),
        "nothing is in flight, so there is nothing to wait out"
    );
    assert_eq!(code(&refused.json()), "error.upload.too_fragmented");

    let filled = fixture
        .chunk(&id, CHUNK as u64, block(1), &bearer)
        .send()
        .await;
    filled.assert_status(StatusCode::NO_CONTENT);
    assert_eq!(filled.header("x-capsule-offset"), Some("12288"));
    assert_eq!(
        filled
            .header("x-capsule-committed")
            .map(|set| set.split(',').count()),
        Some(63),
        "a gap fill joins two fragments into one"
    );
}

/// A claim is released only once its write has returned, whether or not the request that took
/// it is still there: a client that gives up on a slow write and retries is refused until that
/// write lands, so the abandoned write can never overwrite the retry. The retry waits the
/// server's bound for that write first; time is paused so the bound passes at once.
#[tokio::test(start_paused = true)]
async fn an_abandoned_write_keeps_its_claim_until_it_returns() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    let hold = fixture.blobs.hold_appends();
    {
        // The client's request reaches the blob store, and the client gives up on it.
        let abandoned = fixture.chunk(&id, 0, &first, &bearer).send();
        tokio::pin!(abandoned);
        tokio::select! {
            _ = &mut abandoned => panic!("the write is parked; the request cannot finish"),
            () = hold.entered.notified() => {}
        }
    }

    // Its retry, with the same range, finds the claim still held by the write nobody awaits,
    // and still held once the wait for it is over.
    let retry = fixture.chunk(&id, 0, &first, &bearer).send().await;
    retry.assert_status(StatusCode::CONFLICT);
    assert_eq!(code(&retry.json()), "error.upload.range_conflict");
    assert!(retry.header("retry-after").is_some());

    // The abandoned write returns, records, and releases its claim.
    hold.release.add_permits(1);
    let settled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let record = fixture
                .uploads
                .read_for_test(&id)
                .await
                .expect("the session is live");
            if record.committed.prefix() == 4096 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(settled.is_ok(), "the abandoned write ran to its record");

    // From here the retry is the duplicate it is, and the session finishes normally.
    hold.release.add_permits(8);
    let again = fixture.chunk(&id, 0, &first, &bearer).send().await;
    again.assert_status(StatusCode::NO_CONTENT);
    fixture
        .chunk(&id, 4096, &second, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
}

#[tokio::test]
async fn a_spent_budget_is_a_429_with_retry_after_on_both_writes() {
    use capsule_server::counter::{CounterKey, budgets};
    use capsule_server::store::UserId;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    let account = UserId::new(support::user().as_str());

    fixture
        .spend_budget(
            &CounterKey::UploadChunks(account.clone()),
            budgets::UPLOAD_CHUNKS,
        )
        .await;
    let chunking = fixture.chunk(&id, 0, &first, &bearer).send().await;
    chunking.assert_status(StatusCode::TOO_MANY_REQUESTS);
    assert_waits(&chunking, "error.upload.rate_limited");

    fixture
        .spend_budget(
            &CounterKey::UploadSessions(account),
            budgets::UPLOAD_SESSIONS,
        )
        .await;
    let creating = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await;
    creating.assert_status(StatusCode::TOO_MANY_REQUESTS);
    assert_waits(&creating, "error.upload.rate_limited");

    // The window passes, and the account is admitted again.
    fixture.clock.advance(jiff::SignedDuration::from_mins(1));
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
}

/// A socket peer for a case that varies the source address. No proxy is trusted in the
/// fixture, so the peer is the client the per-source limiters key on.
fn from(address: &str) -> std::net::SocketAddr {
    std::net::SocketAddr::new(address.parse().expect("a test address"), 40_000)
}

#[tokio::test]
async fn a_spent_source_budget_is_a_429_on_both_writes_and_spares_another_address() {
    use capsule_server::counter::{CounterKey, budgets};

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    let create = |peer: &str| {
        fixture
            .client
            .post("/v1/upload")
            .header("authorization", &bearer)
            .header("x-capsule-protocol", PROTOCOL_VERSION)
            .json(&create_request(&fixture.clock, &whole, "original"))
            .peer(from(peer))
    };

    // The address's budgets are spent; the account's are untouched.
    fixture
        .spend_budget(
            &CounterKey::UploadChunksSource("203.0.113.9".to_owned()),
            budgets::UPLOAD_CHUNKS_SOURCE,
        )
        .await;
    fixture
        .spend_budget(
            &CounterKey::UploadSessionsSource("203.0.113.9".to_owned()),
            budgets::UPLOAD_SESSIONS_SOURCE,
        )
        .await;

    let chunking = fixture
        .chunk(&id, 0, &first, &bearer)
        .peer(from("203.0.113.9"))
        .send()
        .await;
    chunking.assert_status(StatusCode::TOO_MANY_REQUESTS);
    assert_waits(&chunking, "error.upload.rate_limited");

    let creating = create("203.0.113.9").send().await;
    creating.assert_status(StatusCode::TOO_MANY_REQUESTS);
    assert_waits(&creating, "error.upload.rate_limited");

    // The same account from another address is admitted on both writes: the create finds the
    // session it already holds, and the chunk lands.
    create("198.51.100.7")
        .send()
        .await
        .assert_status(StatusCode::OK);
    fixture
        .chunk(&id, 0, &first, &bearer)
        .peer(from("198.51.100.7"))
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_request_the_account_budget_refuses_spends_nothing_of_its_address() {
    use capsule_server::counter::{CounterKey, CounterStore as _, Verdict, budgets};
    use capsule_server::store::UserId;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    let account = UserId::new(support::user().as_str());
    let source = CounterKey::UploadChunksSource("203.0.113.9".to_owned());

    fixture
        .spend_budget(&CounterKey::UploadChunks(account), budgets::UPLOAD_CHUNKS)
        .await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .peer(from("203.0.113.9"))
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);

    // Had the refused request been charged to the address, one hit would be gone from it.
    let verdict = fixture
        .counters
        .peek(&source, budgets::UPLOAD_CHUNKS_SOURCE, fixture.now())
        .await
        .expect("the in-memory counters answer");
    assert_eq!(
        verdict,
        Verdict::Admitted {
            remaining: budgets::UPLOAD_CHUNKS_SOURCE.limit
        }
    );
}

#[tokio::test]
async fn an_account_at_its_live_session_cap_is_a_429_but_may_still_resume() {
    use capsule_server::counter::budgets;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, _, whole) = blob();
    let held = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .uploads
        .fill_live_sessions_for_test(
            &support::user(),
            budgets::UPLOAD_LIVE_SESSIONS - 1,
            fixture.now(),
        )
        .await;

    let other = payload(b'z', 4096);
    let refused = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &other, "derivative"))
        .send()
        .await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    assert_waits(&refused, "error.upload.rate_limited");

    // The session it already holds is handed back, not refused.
    let resumed: serde_json::Value = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    assert_eq!(resumed["id"], held.as_str());
}

#[tokio::test]
async fn an_authority_that_cannot_answer_refuses_rather_than_assuming() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, _, whole) = blob();

    fixture.authority.set_unavailable(true);

    let response = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await;
    response.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        code(&response.json::<serde_json::Value>()),
        "error.upload.unavailable"
    );
}

// ===========================================================================================
// The crash boundary
// ===========================================================================================

/// **E2E case 11.** A crash between the blob rename and the index commit leaves no dangling
/// reference, and the retry recovers.
///
/// The order finalization runs in is the contract, and it is the way round it is *because* of
/// this case (`upload/finalize.rs`): the blob is committed onto its content address — a rename
/// and an fsync, irreversible — and only then is it recorded against its asset. A crash in that
/// window leaves a blob nothing references, which is the **safe** half of the trade: an orphan
/// is what refcount GC exists to collect, while an asset row naming a blob the store does not
/// hold is a dangling reference the feed would serve and the scrub would report as an integrity
/// error that is never auto-repaired.
///
/// What is asserted, in the order a recovering operator would look at it:
///
/// 1. the session is terminal and **failed**, not left claimed forever;
/// 2. the bytes are at their content address — custody was taken, and telling the client
///    otherwise would be a lie about something the server holds;
/// 3. the asset row is still `Pending` and holds no sequence number, so nothing was published
///    and there is no zombie visible row;
/// 4. **nothing references the blob** — `find_reference` is `None` and `reference_count` is 0 —
///    which is the property the whole ordering exists to guarantee;
/// 5. the collector marks it, so the orphan is reclaimable rather than permanent;
/// 6. and the retry publishes, because `BlobStore::commit` is idempotent on identical ciphertext.
///
/// The crash is injected through the `AssetIndex` port itself (`support::fault`), so no
/// production code carries a test hook. The *process*-level restart — a real kill and a second
/// process over the same blob root and database, and the sweep a later `gc` process makes of the
/// orphan an earlier one marked — is `tests/binary.rs`'s `postgres_conformance` case.
#[tokio::test]
async fn finalization_crash_between_rename_and_commit_leaves_no_dangling_reference() {
    use capsule_server::blob::ContentAddress;
    use capsule_server::gc::{CollectionContext, Mode, collect};
    use capsule_server::index::{AssetIndex, AssetState};
    use capsule_server::store::{AssetId, OwnerId};

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    let address = ContentAddress::parse(&checksum(&whole)).expect("the digest is an address");
    // The asset the suite's manifests name; the session reserved its row when it opened.
    let asset = AssetId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61");

    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // The last chunk completes the declared size, so this request is the one that claims
    // finalization. The index call fails inside the detached finalization, never in the request.
    fixture.index_fault.arm();
    let accepted = fixture.chunk(&id, 4096, &second, &bearer).send().await;
    accepted.assert_status(StatusCode::NO_CONTENT);
    accepted.assert_header("x-capsule-upload-status", "waiting_for_processing");

    // 1. Terminal and failed. A claimed session that is never driven anywhere is the state the
    //    finalization state machine exists to make unreachable.
    assert_eq!(terminal_status(&fixture, &id).await, "failed_processing");
    assert_eq!(
        fixture.index_fault.fired(),
        1,
        "the fault never fired, so everything below is describing an ordinary upload"
    );
    head(&fixture, &bearer, &id)
        .await
        .assert_header("x-capsule-upload-error", "error.upload.unavailable");

    // 2. Custody was taken: the rename happened before the index call that was lost.
    assert_eq!(
        fixture.blobs.blob_for_test(&checksum(&whole)).await,
        Some(whole.clone()),
        "the bytes committed before the crash window are the bytes the server holds"
    );

    // 3. No zombie row: the asset is exactly where it was before the transfer.
    let row = fixture
        .index
        .read(&asset)
        .await
        .expect("the index answers")
        .expect("the session reserved a row when it opened");
    assert_eq!(row.state, AssetState::Pending);
    assert_eq!(row.sync_seq, None, "a lost transaction published nothing");
    assert!(row.blobs.is_empty(), "and recorded no blob");

    // 4. The property the ordering exists for. A dangling reference is the failure mode the
    //    other order would produce, and it is the one nothing can repair automatically.
    assert_eq!(
        fixture
            .index
            .find_reference(&address)
            .await
            .expect("the index answers"),
        None,
        "a blob nothing references must not be reachable through the serving path"
    );
    assert_eq!(
        fixture
            .index
            .reference_count(&address)
            .await
            .expect("the index answers"),
        0,
    );
    assert!(
        fixture
            .index
            .feed_page(&OwnerId::new(owner().as_str()), 0, 10)
            .await
            .expect("the index answers")
            .is_empty(),
        "nothing was published, so nothing reaches a client's feed"
    );

    // 5. The orphan is reclaimable. The collector marks a zero-reference blob on one pass and
    //    sweeps it on a later one once the grace window has passed, so a mark is the whole of
    //    what a first pass should do — and it is what makes "an orphan GC collects" true rather
    //    than a hope.
    let collection = CollectionContext::new(
        fixture.references(),
        fixture.blobs.clone(),
        fixture.marks.clone(),
        fixture.quotas.clone(),
        fixture.clock.clone(),
        capsule_server::gc::DEFAULT_GRACE_WINDOW,
    );
    let report = collect(&collection, Mode::Apply)
        .await
        .expect("a collection pass runs");
    assert!(
        report.marked.contains(&address),
        "the crashed upload's blob must be collectable, got {report:?}"
    );
    assert!(
        report.dangling.is_empty(),
        "a crash in this window must never produce a dangling reference: {report:?}"
    );

    // 6. And the client retries. `BlobStore::commit` is idempotent on identical ciphertext, so
    //    the second transfer lands on the occupied address and the asset finally publishes.
    let retry = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&retry, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture
        .chunk(&retry, 4096, &second, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(
        fixture
            .uploads
            .read_for_test(&retry)
            .await
            .expect("the retry's session survives")
            .status
            .as_str(),
        "completed",
    );
    let recovered = fixture
        .index
        .read(&asset)
        .await
        .expect("the index answers")
        .expect("the row is still there");
    assert_eq!(
        recovered.address_for(capsule_server::store::BlobRole::Original),
        Some(&address),
        "the retry recorded the blob the crash lost",
    );
    assert_eq!(
        fixture
            .index
            .reference_count(&address)
            .await
            .expect("the index answers"),
        1,
        "and the orphan is an orphan no longer",
    );
    assert_eq!(
        fixture.blobs.blob_for_test(&checksum(&whole)).await,
        Some(whole),
        "the bytes are unchanged: an identical ciphertext is one object",
    );
}

// ===========================================================================================
// A claim outlives its finalizer (#801)
// ===========================================================================================

/// The asset the suite's default manifests name.
const DEFAULT_ASSET: &str = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61";

/// Wait, boundedly, for `id`'s session to reach a terminal status, and return it.
///
/// Finalization is its own task once the request that started it is gone, so a case that dropped
/// that request has nothing to await but the store.
async fn terminal_status(fixture: &Fixture, id: &str) -> &'static str {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = fixture
                .uploads
                .read_for_test(id)
                .await
                .expect("the session survives as a receipt");
            if record.status.is_terminal() {
                return record.status.as_str();
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("a claimed session reaches a terminal status")
}

/// Send the chunk that completes `id`, whose finalization is going to refuse it, and return the
/// `error.*` code `HEAD` reports for it.
///
/// The completing chunk is accepted — `204`, `waiting_for_processing` — because it never waits
/// for finalization. The refusal is read the way a client reads it: from `HEAD` once the session
/// is terminal, in `X-Capsule-Upload-Error`, and from the session list.
async fn refused_at_finalization(
    fixture: &Fixture,
    bearer: &str,
    id: &str,
    offset: u64,
    chunk: &[u8],
) -> String {
    let accepted = fixture.chunk(id, offset, chunk, bearer).send().await;
    accepted.assert_status(StatusCode::NO_CONTENT);
    accepted.assert_header("x-capsule-upload-status", "waiting_for_processing");
    assert_eq!(terminal_status(fixture, id).await, "failed_processing");

    let reported = head(fixture, bearer, id).await;
    reported.assert_status(StatusCode::OK);
    reported.assert_header("x-capsule-upload-status", "failed_processing");
    let code = reported
        .header("x-capsule-upload-error")
        .expect("a failed session names why")
        .to_owned();

    let listed: serde_json::Value = fixture
        .client
        .get("/v1/upload/sessions")
        .header("authorization", bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let session = listed["sessions"]
        .as_array()
        .expect("a session list")
        .iter()
        .find(|session| session["id"] == id)
        .expect("the failed session is listed");
    assert_eq!(session["status"], "failed_processing");
    assert_eq!(
        session["error_code"].as_str(),
        Some(code.as_str()),
        "the list carries the code HEAD does"
    );
    code
}

/// The default asset's original is indexed at `whole`'s address, and `/storage/verify` says the
/// server stores it there — the two facts a client converging on its upload reads. The asset is
/// still pending, its manifest never sent, so the same answer does not call it durable.
async fn assert_indexed_and_stored(fixture: &Fixture, bearer: &str, whole: &[u8]) {
    use capsule_server::blob::ContentAddress;
    use capsule_server::index::AssetIndex as _;
    use capsule_server::store::{AssetId, BlobRole};

    let address = ContentAddress::parse(&checksum(whole)).expect("the digest is an address");
    let asset = AssetId::new(DEFAULT_ASSET);
    let row = fixture
        .index
        .read(&asset)
        .await
        .expect("the index answers")
        .expect("the session reserved a row when it opened");
    assert_eq!(
        row.address_for(BlobRole::Original),
        Some(&address),
        "the original is recorded against its asset"
    );

    let verdict: serde_json::Value = fixture
        .client
        .post("/v1/storage/verify")
        .header("authorization", bearer)
        .header("accept", "application/json")
        .json(&serde_json::json!({
            "assets": [{ "asset_id": DEFAULT_ASSET, "blob_hashes": [address.as_str()] }],
        }))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let blob = &verdict["verdicts"][0]["blobs"][0];
    assert_eq!(
        (&blob["stored"], &blob["indexed"]),
        (&true.into(), &true.into()),
        "the server holds the blob: {verdict}"
    );
    assert_eq!(verdict["verdicts"][0]["durable"], false, "{verdict}");
}

#[tokio::test]
async fn a_client_that_disconnects_mid_finalize_does_not_strand_its_session() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // The last chunk claims finalization and is answered at once; its finalization is parked
    // after its commit has landed, with nobody left waiting on it — the client is gone between
    // the commit and the index write.
    let hold = fixture.blobs.hold_commits();
    let answered = fixture.chunk(&id, 4096, &second, &bearer).send().await;
    answered.assert_status(StatusCode::NO_CONTENT);
    answered.assert_header("x-capsule-upload-status", "waiting_for_processing");
    drop(answered);
    tokio::time::timeout(Duration::from_secs(10), hold.entered.notified())
        .await
        .expect("the detached finalization reaches its commit");

    assert_eq!(
        fixture.blobs.staged_len_for_test(&id).await,
        None,
        "the commit landed before the request went away"
    );
    hold.release.add_permits(1);

    // The finalization the request started finishes without it.
    assert_eq!(terminal_status(&fixture, &id).await, "completed");

    // And the client's rerun converges: the bytes are finalized, so re-creating them names the
    // asset that holds them rather than handing back a session nobody is driving.
    let rerun = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await;
    rerun.assert_status(StatusCode::CONFLICT);
    let problem: serde_json::Value = rerun.json();
    assert_eq!(problem["code"], "error.upload.duplicate_blob");
    assert_eq!(problem["existing_asset"], DEFAULT_ASSET);

    assert_indexed_and_stored(&fixture, &bearer, &whole).await;
}

/// Leave `id` the way a process killed mid-finalize leaves it: every byte staged and counted,
/// the claim taken — and, when `committed`, the stage already on its content address.
async fn strand(fixture: &Fixture, id: &str, second: &[u8], whole: &[u8], committed: bool) {
    use capsule_server::blob::{BlobStore as _, ContentAddress};
    use capsule_server::store::UploadId;

    let upload = UploadId::new(id);
    record_chunk_at(fixture, id, whole.len() - second.len(), second).await;
    fixture.uploads.claim_for_test(id).await;
    if committed {
        let address = ContentAddress::parse(&checksum(whole)).expect("the digest is an address");
        fixture
            .blobs
            .commit(&upload, &address)
            .await
            .expect("the stage commits");
    }
}

/// Stage and record `second` at offset 4096 the way the completing chunk does, and nothing more:
/// the session is left full and unclaimed, as a request lost before its claim leaves it.
async fn record_last_chunk(fixture: &Fixture, id: &str, second: &[u8]) {
    record_chunk_at(fixture, id, CHUNK, second).await;
}

/// The same, at `offset`.
async fn record_chunk_at(fixture: &Fixture, id: &str, offset: usize, second: &[u8]) {
    use capsule_server::blob::BlobStore as _;
    use capsule_server::store::{Clock as _, CommittedRange, UploadId, UploadSessionStore as _};

    let upload = UploadId::new(id);
    fixture
        .blobs
        .write_staged(&upload, offset as u64, second)
        .await
        .expect("the stage takes the range");
    fixture
        .uploads
        .record_range(
            &upload,
            CommittedRange {
                start: offset as u64,
                end: (offset + second.len()) as u64,
                accepted_at: fixture.clock.now(),
            },
        )
        .await
        .expect("the store records the range")
        .expect("the session is live");
}

#[tokio::test]
async fn a_full_session_nobody_finalized_is_finalized_by_the_replay_of_its_last_chunk() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    record_last_chunk(&fixture, &id, &second).await;
    let stranded = fixture
        .uploads
        .read_for_test(&id)
        .await
        .expect("the session is live");
    assert_eq!(
        (stranded.committed.prefix(), stranded.status.as_str()),
        (8192, "uploading"),
        "full, and nobody has claimed its finalization"
    );

    let replay = fixture.chunk(&id, 4096, &second, &bearer).send().await;
    replay.assert_status(StatusCode::NO_CONTENT);
    assert_eq!(
        replay.header("x-capsule-offset"),
        Some("8192"),
        "the replay is answered with the offset its chunk reached"
    );
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
    assert_indexed_and_stored(&fixture, &bearer, &whole).await;
}

#[tokio::test]
async fn a_replay_on_a_session_still_short_of_its_size_finalizes_nothing() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    for _ in 0..2 {
        fixture
            .chunk(&id, 0, &first, &bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }
    let record = fixture
        .uploads
        .read_for_test(&id)
        .await
        .expect("the session is live");
    assert_eq!(
        (record.committed.prefix(), record.status.as_str()),
        (4096, "uploading"),
        "a replay mid-upload claims nothing"
    );
}

/// Open a session for `whole`, land its first chunk, and record its last the way a process that
/// died before claiming leaves it: full and unclaimed. `last` is what the stage receives.
async fn leave_full_and_unclaimed(
    fixture: &Fixture,
    bearer: &str,
    first: &[u8],
    last: &[u8],
    whole: &[u8],
) -> String {
    let id = fixture.open_session(whole, "original", bearer).await;
    fixture
        .chunk(&id, 0, first, bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    record_last_chunk(fixture, &id, last).await;
    let stranded = fixture
        .uploads
        .read_for_test(&id)
        .await
        .expect("the session is live");
    assert!(
        stranded.is_full_and_unclaimed(),
        "full, and nobody has claimed its finalization: {stranded:?}"
    );
    id
}

/// The client's duplicate `create` for `whole`, as `UploadClient::upload_with` resumes.
async fn create_again(fixture: &Fixture, bearer: &str, whole: &[u8]) -> kynos::test::TestResponse {
    fixture
        .client
        .post("/v1/upload")
        .header("authorization", bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, whole, "original"))
        .send()
        .await
}

/// The client's `HEAD` on `id`.
async fn head(fixture: &Fixture, bearer: &str, id: &str) -> kynos::test::TestResponse {
    fixture
        .client
        .head(&format!("/v1/upload/{id}"))
        .header("authorization", bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
}

#[tokio::test]
async fn a_duplicate_create_finalizes_a_full_session_nobody_claimed() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = leave_full_and_unclaimed(&fixture, &bearer, &first, &second, &whole).await;

    // The SDK resumes from the duplicate create's offset and, at the size, sends nothing more.
    let response = create_again(&fixture, &bearer, &whole).await;
    response.assert_status(StatusCode::OK);
    response.assert_header("x-capsule-offset", "8192");
    // Started, never awaited: the answer is the claimed session as it stands.
    response.assert_header("x-capsule-upload-status", "waiting_for_processing");
    // The expiry is the claimed session's: a claimed session is never discarded under pressure
    // and lives to the cap, so the idle count is the cap's, not the survival floor's.
    let expires_in = response
        .header("x-capsule-session-expires-in")
        .expect("the cap is stated")
        .to_owned();
    assert_ne!(expires_in, "3600", "the cap, not the floor");
    response.assert_header("x-capsule-session-idle-expires-in", &expires_in);
    let body: serde_json::Value = response.json();
    assert_eq!(body["id"].as_str(), Some(id.as_str()), "the same session");

    // Finished after the answer, with no chunk replayed.
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
    assert_indexed_and_stored(&fixture, &bearer, &whole).await;

    // Asked again, the bytes are held: the finalized tuple is the duplicate it always was.
    create_again(&fixture, &bearer, &whole)
        .await
        .assert_status(StatusCode::CONFLICT);
}

#[tokio::test]
async fn head_finalizes_a_full_session_nobody_claimed_and_reports_it_completed() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = leave_full_and_unclaimed(&fixture, &bearer, &first, &second, &whole).await;

    // HEAD takes the claim and answers the state as it stands; it never waits for the outcome.
    let response = head(&fixture, &bearer, &id).await;
    response.assert_status(StatusCode::OK);
    response.assert_header("x-capsule-offset", "8192");
    response.assert_header("x-capsule-content-length", "8192");
    response.assert_header("x-capsule-upload-status", "waiting_for_processing");
    assert_eq!(response.header("x-capsule-upload-error"), None);

    // The client polls; the finalization HEAD started reaches its end without it.
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
    assert_indexed_and_stored(&fixture, &bearer, &whole).await;

    // A later HEAD reads the terminal state and finalizes nothing twice.
    let settled = head(&fixture, &bearer, &id).await;
    settled.assert_header("x-capsule-upload-status", "completed");
    assert_eq!(
        settled.header("x-capsule-upload-error"),
        None,
        "a completed session carries no failure code"
    );
}

#[tokio::test]
async fn head_reports_a_full_session_whose_bytes_do_not_hash_as_failed() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id =
        leave_full_and_unclaimed(&fixture, &bearer, &first, &payload(b'x', 4096), &whole).await;

    head(&fixture, &bearer, &id)
        .await
        .assert_header("x-capsule-upload-status", "waiting_for_processing");
    assert_eq!(terminal_status(&fixture, &id).await, "failed_processing");
    let failed = head(&fixture, &bearer, &id).await;
    failed.assert_header("x-capsule-upload-status", "failed_processing");
    failed.assert_header(
        "x-capsule-upload-error",
        "error.upload.content_hash_mismatch",
    );
    assert_eq!(
        fixture.blobs.staged_len_for_test(&id).await,
        None,
        "the stage is dropped"
    );
}

#[tokio::test]
async fn a_duplicate_create_whose_full_session_will_not_finalize_opens_a_fresh_one() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    // The stage holds bytes that do not hash to the declaration: finalization refuses them.
    let id =
        leave_full_and_unclaimed(&fixture, &bearer, &first, &payload(b'x', 4096), &whole).await;

    // The duplicate create starts the finalization and hands the claimed session back.
    let response = create_again(&fixture, &bearer, &whole).await;
    response.assert_status(StatusCode::OK);
    response.assert_header("x-capsule-upload-status", "waiting_for_processing");
    let body: serde_json::Value = response.json();
    assert_eq!(body["id"].as_str(), Some(id.as_str()));
    assert_eq!(terminal_status(&fixture, &id).await, "failed_processing");
    head(&fixture, &bearer, &id).await.assert_header(
        "x-capsule-upload-error",
        "error.upload.content_hash_mismatch",
    );

    // Refused, the session is terminal, so the client's next create opens a fresh one.
    let response = create_again(&fixture, &bearer, &whole).await;
    response.assert_status(StatusCode::CREATED);
    let body: serde_json::Value = response.json();
    let fresh = body["id"].as_str().expect("a session id").to_owned();
    assert_ne!(fresh, id, "the refused session is not handed back");

    // The client sends its bytes again, and they land.
    let (first, second, _) = blob();
    for (offset, chunk) in [(0, &first), (4096, &second)] {
        fixture
            .chunk(&fresh, offset, chunk, &bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }
    assert_eq!(terminal_status(&fixture, &fresh).await, "completed");
    assert_indexed_and_stored(&fixture, &bearer, &whole).await;
}

#[tokio::test]
async fn a_full_session_nobody_claimed_is_finalized_at_boot() {
    use capsule_server::attestation::AttestationContext;
    use capsule_server::upload::UploadContext;
    use capsule_server::upload::finalize::{finish_unclaimed, full_unclaimed};
    use kynos::di::Provides as _;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = leave_full_and_unclaimed(&fixture, &bearer, &first, &second, &whole).await;
    // A session still short of its size is somebody's transfer in progress, not a finish.
    let other_first = payload(b'p', CHUNK);
    let other_whole: Vec<u8> = other_first
        .iter()
        .chain(payload(b'q', CHUNK).iter())
        .copied()
        .collect();
    let in_progress = fixture
        .open_session(&other_whole, "derivative", &bearer)
        .await;
    fixture
        .chunk(&in_progress, 0, &other_first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    let app = fixture.app();
    let upload: UploadContext = app.provide();
    let attestation: AttestationContext = app.provide();
    let full = full_unclaimed(upload.sessions())
        .await
        .expect("the store lists its sessions");
    assert_eq!(
        full.iter()
            .map(|record| record.upload_id.as_str())
            .collect::<Vec<_>>(),
        vec![id.as_str()],
        "only the full session is listed"
    );
    let recovery = finish_unclaimed(&upload, &attestation, full).await;
    assert_eq!(recovery.completed.len(), 1, "{recovery:?}");
    assert!(recovery.failed.is_empty(), "{recovery:?}");
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
    assert_indexed_and_stored(&fixture, &bearer, &whole).await;
    assert_eq!(
        fixture
            .uploads
            .read_for_test(&in_progress)
            .await
            .expect("the transfer is live")
            .status
            .as_str(),
        "uploading",
        "a transfer in progress is left to its client"
    );

    // A second boot finds nothing full and unclaimed.
    assert!(
        full_unclaimed(upload.sessions())
            .await
            .expect("the store lists its sessions")
            .is_empty()
    );
}

/// Run boot recovery over the fixture's stores, as a restarted process would before it binds.
async fn recover_at_boot(fixture: &Fixture) -> capsule_server::upload::finalize::Recovery {
    use capsule_server::attestation::AttestationContext;
    use capsule_server::upload::UploadContext;
    use kynos::di::Provides as _;

    let app = fixture.app();
    let upload: UploadContext = app.provide();
    let attestation: AttestationContext = app.provide();
    let stranded = upload
        .sessions()
        .claimed()
        .await
        .expect("the store lists its claims");
    capsule_server::upload::finalize::recover(&upload, &attestation, stranded).await
}

#[tokio::test]
async fn a_claim_whose_process_died_after_its_commit_is_recovered_at_boot() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    strand(&fixture, &id, &second, &whole, true).await;
    assert_eq!(fixture.blobs.staged_len_for_test(&id).await, None);

    let recovery = recover_at_boot(&fixture).await;
    assert_eq!(
        recovery
            .completed
            .iter()
            .map(capsule_server::store::UploadId::as_str)
            .collect::<Vec<_>>(),
        vec![id.as_str()],
        "the stranded claim is driven to completion: {recovery:?}"
    );
    assert!(recovery.failed.is_empty(), "{recovery:?}");
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
    assert_indexed_and_stored(&fixture, &bearer, &whole).await;

    // Custody was ledgered and the index write paired with it, as for a live finalization.
    let ledger = verified_ledger(&fixture).await;
    assert!(
        ledger.iter().any(|entry| matches!(
            &entry.core.event,
            capsule_server::ledger::LedgerEvent::Indexed { upload_id, .. } if upload_id == &id
        )),
        "the recovered write is ledgered"
    );

    // A second boot finds nothing left to recover.
    assert_eq!(
        recover_at_boot(&fixture).await,
        capsule_server::upload::finalize::Recovery::default()
    );
}

/// The process may have died between the rename and the flush of its directory, so recovery flushes
/// the blob it finds before any custody entry names it (filesystem/server.md, B2).
#[tokio::test]
async fn a_recovered_claim_whose_blob_cannot_be_flushed_is_neither_ledgered_nor_indexed() {
    use capsule_server::index::AssetIndex as _;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    strand(&fixture, &id, &second, &whole, true).await;
    fixture.blobs.fail_flush_of(&checksum(&whole));

    let recovery = recover_at_boot(&fixture).await;
    assert_eq!(recovery.failed.len(), 1, "{recovery:?}");
    let head = head(&fixture, &bearer, &id).await;
    head.assert_header("x-capsule-upload-status", "failed_processing");
    head.assert_header("x-capsule-upload-error", "error.upload.storage_failed");
    assert!(custody_of(&fixture, &id).await.is_empty());
    let row = fixture
        .index
        .read(&capsule_server::store::AssetId::new(DEFAULT_ASSET))
        .await
        .expect("the index answers")
        .expect("the session reserved a row");
    assert!(row.blobs.is_empty(), "{row:?}");
}

#[tokio::test]
async fn a_claim_whose_process_died_before_its_commit_is_recovered_at_boot() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    strand(&fixture, &id, &second, &whole, false).await;

    let recovery = recover_at_boot(&fixture).await;
    assert_eq!(recovery.completed.len(), 1, "{recovery:?}");
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
    assert_eq!(fixture.blobs.staged_len_for_test(&id).await, None);
    assert_indexed_and_stored(&fixture, &bearer, &whole).await;
}

/// A finalizer whose reservation was swept before its commit, and whose ledger then cannot
/// charge the committed bytes, leaves the session claimed rather than `Completed` with the
/// bytes charged to nobody; the re-driven claim charges them and completes (#1059).
#[tokio::test]
async fn a_completion_whose_bytes_cannot_be_charged_stays_claimed_until_they_are() {
    use capsule_server::blob::ContentAddress;
    use capsule_server::quota::QuotaStore as _;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    strand(&fixture, &id, &second, &whole, true).await;
    let address = ContentAddress::parse(&checksum(&whole)).expect("the digest is an address");
    // The sweep released the reservation before the commit landed.
    let (uploader, size) = fixture
        .quotas
        .release_attribution(&address)
        .await
        .expect("the ledger answers")
        .expect("the session reserved its bytes");
    fixture.quotas.set_charges_unavailable(true);

    let recovery = recover_at_boot(&fixture).await;
    assert!(recovery.completed.is_empty(), "{recovery:?}");
    assert_eq!(
        fixture
            .uploads
            .read_for_test(&id)
            .await
            .expect("the session survives")
            .status
            .as_str(),
        "waiting_for_processing",
        "a completion nobody is charged for is not written"
    );

    fixture.quotas.set_charges_unavailable(false);
    let recovery = recover_at_boot(&fixture).await;
    assert_eq!(recovery.completed.len(), 1, "{recovery:?}");
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
    assert_eq!(
        fixture
            .quotas
            .usage(&uploader)
            .await
            .expect("the ledger answers")
            .used,
        size,
        "the committed bytes are charged to their uploader"
    );
}

/// A finalizer whose reservation is still held, and whose ledger then cannot settle it,
/// completes: the reservation still charges the uploader, and the sweep settles it on finding
/// the blob (#1059).
#[tokio::test]
async fn a_completion_whose_reservation_cannot_be_settled_completes_still_charged() {
    use capsule_server::quota::QuotaStore as _;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    strand(&fixture, &id, &second, &whole, true).await;
    fixture.quotas.set_settles_unavailable(true);

    let recovery = recover_at_boot(&fixture).await;
    assert_eq!(recovery.completed.len(), 1, "{recovery:?}");
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
    fixture.quotas.set_settles_unavailable(false);
    let record = fixture
        .uploads
        .read_for_test(&id)
        .await
        .expect("the session survives");
    assert_eq!(
        fixture
            .quotas
            .usage(&record.upload_user_id)
            .await
            .expect("the ledger answers")
            .used,
        whole.len() as u64,
        "the unsettled reservation still charges the uploader"
    );
}

#[tokio::test]
async fn a_recovered_claim_with_neither_stage_nor_blob_fails_rather_than_completing() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    // Claimed with half its bytes staged and nothing committed: no source holds the declared
    // blob, so recovery must not record one.
    fixture.uploads.claim_for_test(&id).await;

    let recovery = recover_at_boot(&fixture).await;
    assert_eq!(recovery.failed.len(), 1, "{recovery:?}");
    assert_eq!(terminal_status(&fixture, &id).await, "failed_processing");
}

/// Where in finalization the process dies, for the cases past the commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiedAfter {
    /// Step 5: custody ledgered, the index write never committed.
    Custody,
    /// Step 6: the index rows and the receipt committed, and the answer was lost — so no
    /// `indexed` entry follows the custody entry.
    IndexWrite,
}

/// Finalize `whole` through the route and kill the process at `died`, leaving the claim.
///
/// The index fault loses one finalization write at the chosen point; the refused status write is
/// the process being gone, so neither `Completed` nor the `FailedProcessing` the finalizer falls
/// back to ever lands. What is left is the session a dead finalizer leaves: claimed, its blob
/// committed, its custody ledgered — and, at [`DiedAfter::IndexWrite`], its row written.
async fn die_mid_finalize(fixture: &Fixture, bearer: &str, died: DiedAfter) -> (String, Vec<u8>) {
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", bearer).await;
    fixture
        .chunk(&id, 0, &first, bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    match died {
        DiedAfter::Custody => fixture.index_fault.arm(),
        DiedAfter::IndexWrite => fixture.index_fault.arm_after_commit(),
    }
    fixture.uploads.refuse_status_writes(true);
    let refused_before = fixture.uploads.refused_status_writes();
    // The request is answered once it holds the claim; the finalization it started dies later,
    // detached, at its refused terminal write.
    fixture
        .chunk(&id, 4096, &second, bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    tokio::time::timeout(Duration::from_secs(10), async {
        while fixture.uploads.refused_status_writes() == refused_before {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the detached finalization reaches its terminal write");
    fixture.uploads.refuse_status_writes(false);

    assert_eq!(
        fixture.index_fault.fired(),
        1,
        "the fault never fired, so the case would describe an ordinary upload"
    );
    assert_eq!(
        fixture
            .uploads
            .read_for_test(&id)
            .await
            .expect("the session is live")
            .status
            .as_str(),
        "waiting_for_processing",
        "the claim outlived its finalizer"
    );
    (id, whole)
}

/// The custody entries `id` produced, as a rebuild pairs them.
async fn custody_of(fixture: &Fixture, id: &str) -> Vec<capsule_server::ledger::replay::Custody> {
    capsule_server::ledger::replay::custody(&verified_ledger(fixture).await)
        .into_iter()
        .filter(|custody| custody.upload_id == id)
        .collect()
}

/// S1: a finalization whose terminal write an outage refused is finished by the running server,
/// even once the outage has outlasted the 24-hour cap.
#[tokio::test]
async fn a_finalization_an_outage_stranded_is_finished_without_a_reboot() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, whole) = die_mid_finalize(&fixture, &bearer, DiedAfter::IndexWrite).await;
    let mut upkeep = fixture.upkeep();

    fixture.uploads.refuse_status_writes(true);
    upkeep.pass().await;
    assert!(
        fixture.uploads.claimed_for_test(&id).await,
        "the store still refuses the write, so the claim waits"
    );

    fixture.clock.advance(jiff::SignedDuration::from_hours(30));
    fixture.uploads.refuse_status_writes(false);
    upkeep.pass().await;
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
    let bearer = fixture.bearer().await;
    assert_indexed_and_stored(&fixture, &bearer, &whole).await;
}

/// S1: a refusal whose status write was lost keeps the bytes, so the next pass reaches the same
/// refusal rather than one about a missing stage.
#[tokio::test]
async fn a_refusal_an_outage_stranded_is_recorded_as_it_was() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture.uploads.refuse_status_writes(true);
    let refused_before = fixture.uploads.refused_status_writes();
    let wrong = vec![0_u8; second.len()];
    fixture
        .chunk(&id, 4096, &wrong, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    tokio::time::timeout(Duration::from_secs(10), async {
        while fixture.uploads.refused_status_writes() == refused_before {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the detached finalization reaches its terminal write");
    fixture.uploads.refuse_status_writes(false);

    // The refused finalizer may still be returning; a pass leaves it alone until it has.
    let mut upkeep = fixture.upkeep();
    tokio::time::timeout(Duration::from_secs(10), async {
        while fixture.uploads.claimed_for_test(&id).await {
            upkeep.pass().await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("upkeep ends the claim");
    let record = fixture.uploads.read_for_test(&id).await.expect("readable");
    assert_eq!(record.status.as_str(), "failed_processing");
    assert_eq!(
        record.failure_code.as_deref(),
        Some("error.upload.content_hash_mismatch")
    );
}

/// I10: an expired session leaves no stage and no reservation behind, in a server that does not
/// restart; a stage younger than the grace is a create still opening its session.
#[tokio::test]
async fn an_expired_sessions_stage_and_charge_go_without_a_reboot() {
    use capsule_server::blob::BlobStore as _;
    use capsule_server::quota::QuotaStore as _;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let upload = capsule_server::store::UploadId::new(id);
    let uploader = fixture
        .uploads
        .read_for_test(upload.as_str())
        .await
        .expect("live")
        .upload_user_id;
    let staged = async || fixture.blobs.staged().await.expect("listed");
    let mut upkeep = fixture.upkeep();

    upkeep.pass().await;
    assert_eq!(
        staged().await,
        std::slice::from_ref(&upload),
        "a live session's stage"
    );
    fixture.clock.advance(jiff::SignedDuration::from_hours(48));
    upkeep.pass().await;
    assert_eq!(staged().await, [upload], "only just seen without a session");
    fixture.clock.advance(jiff::SignedDuration::from_mins(10));
    upkeep.pass().await;
    assert!(staged().await.is_empty(), "the stage outlived its session");
    let usage = fixture.quotas.usage(&uploader).await.expect("answers");
    assert_eq!(usage.used, 0, "and so did its reservation");
}

/// Recover a claim whose finalizer died at `died`, and assert it converges on success.
async fn recover_past_the_commit(died: DiedAfter) {
    use capsule_server::blob::ContentAddress;
    use capsule_server::index::AssetIndex as _;
    use capsule_server::ledger::replay::Resolution;
    use capsule_server::store::AssetId;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, whole) = die_mid_finalize(&fixture, &bearer, died).await;
    let address = ContentAddress::parse(&checksum(&whole)).expect("the digest is an address");
    let asset = AssetId::new(DEFAULT_ASSET);

    let before = custody_of(&fixture, &id).await;
    assert_eq!(
        before.len(),
        1,
        "one custody entry, ledgered before the index"
    );
    assert_eq!(
        before[0].resolution,
        Resolution::Unresolved,
        "and nothing resolved it before the process died"
    );
    let row_before = fixture
        .index
        .read(&asset)
        .await
        .expect("the index answers")
        .expect("the session reserved a row");
    assert_eq!(
        row_before
            .address_for(capsule_server::store::BlobRole::Original)
            .is_some(),
        died == DiedAfter::IndexWrite,
        "the row holds the blob exactly when the index write committed"
    );

    let recovery = recover_at_boot(&fixture).await;
    assert_eq!(
        recovery
            .completed
            .iter()
            .map(capsule_server::store::UploadId::as_str)
            .collect::<Vec<_>>(),
        vec![id.as_str()],
        "the claim completes rather than failing: {recovery:?}"
    );
    assert!(recovery.failed.is_empty(), "{recovery:?}");
    assert_eq!(terminal_status(&fixture, &id).await, "completed");
    assert_indexed_and_stored(&fixture, &bearer, &whole).await;

    // The index wrote the blob once. Where the dead finalizer's write had committed, the retry
    // was answered as already held — the position it minted is the one the asset keeps.
    assert_eq!(
        fixture
            .index
            .reference_count(&address)
            .await
            .expect("the index answers"),
        1,
        "one reference, however many times the write was attempted"
    );
    let row_after = fixture
        .index
        .read(&asset)
        .await
        .expect("the index answers")
        .expect("the row is still there");
    if died == DiedAfter::IndexWrite {
        assert_eq!(
            row_after.sync_seq, row_before.sync_seq,
            "an already-held blob mints no second sequence number"
        );
    }

    // The retry ledgered a second custody entry, and the index write that resolved it resolves
    // the dead finalizer's entry too: a rebuild replays neither as an unproven write.
    let after = custody_of(&fixture, &id).await;
    assert_eq!(
        after.len(),
        2,
        "the recovery's custody entry follows the first"
    );
    for custody in &after {
        assert_eq!(
            custody.resolution,
            Resolution::Indexed {
                sync_seq: row_after.sync_seq,
                album_seq: row_after.album_seq,
            },
            "every custody entry for the upload pairs with the index write: {after:?}"
        );
    }
}

#[tokio::test]
async fn a_claim_whose_process_died_after_ledgering_custody_completes_at_boot() {
    recover_past_the_commit(DiedAfter::Custody).await;
}

#[tokio::test]
async fn a_claim_whose_process_died_after_its_index_write_completes_at_boot() {
    recover_past_the_commit(DiedAfter::IndexWrite).await;
}

// ===========================================================================================
// The startup scrub (transfer/upload.md, Session Lifetime and Discard)
// ===========================================================================================

/// Run the startup scrub over the fixture's stores, as a restarted process does before recovery.
async fn scrub_at_boot(fixture: &Fixture) -> capsule_server::upload::scrub::StartupScrub {
    use capsule_server::upload::UploadContext;
    use kynos::di::Provides as _;

    let upload: UploadContext = fixture.app().provide();
    let drops: capsule_server::drop::DropContext = fixture.app().provide();
    capsule_server::upload::scrub::startup(&upload, drops.drops()).await
}

/// Stage bytes under `id` with no session, as a creation that died after its stage leaves.
async fn plant_orphan_stage(fixture: &Fixture, id: &str) {
    use capsule_server::blob::BlobStore as _;

    fixture
        .blobs
        .begin(&capsule_server::store::UploadId::new(id))
        .await
        .expect("the in-memory store stages");
}

/// Upload bytes are hashed on the blocking pool, both as a chunk arrives and as its blob is
/// finalized, so the async threads answer other requests meanwhile (#1377).
#[tokio::test]
async fn a_chunk_and_a_finalization_wait_for_a_hashing_thread_and_nothing_else_does() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second) = (payload(b'a', 65_536), payload(b'b', 65_536));
    let whole = [first.clone(), second.clone()].concat();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    let head = || async {
        fixture
            .client
            .head(&format!("/v1/upload/{id}"))
            .header("authorization", &bearer)
            .header("x-capsule-protocol", PROTOCOL_VERSION)
            .send()
            .await
            .assert_status(StatusCode::OK);
    };

    support::NoHashing::begin()
        .await
        .stalls(fixture.chunk(&id, 0, &first, &bearer).send(), head())
        .await
        .assert_status(StatusCode::NO_CONTENT);

    strand(&fixture, &id, &second, &whole, false).await;
    let recovery = support::NoHashing::begin()
        .await
        .stalls(recover_at_boot(&fixture), head())
        .await;
    assert_eq!(recovery.completed.len(), 1, "{recovery:?}");
}

#[tokio::test]
async fn a_boot_turns_a_lost_stage_into_the_uniform_404_and_drops_orphaned_stages() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    // The range is recorded and its stage is lost: until a boot, every write is a `500`.
    fixture.blobs.swallow_next_append();
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let orphan = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e01";
    plant_orphan_stage(&fixture, orphan).await;
    // A claimed session without a stage is finalization's, never the scrub's.
    let claimed = fixture
        .open_session(&payload(b'c', CHUNK * 2), "derivative", &bearer)
        .await;
    fixture.uploads.claim_for_test(&claimed).await;
    {
        use capsule_server::blob::BlobStore as _;
        fixture
            .blobs
            .abandon(&capsule_server::store::UploadId::new(claimed.as_str()))
            .await
            .expect("the in-memory store abandons");
    }

    let report = scrub_at_boot(&fixture).await;
    assert_eq!(
        report
            .abandoned
            .iter()
            .map(capsule_server::store::UploadId::as_str)
            .collect::<Vec<_>>(),
        vec![orphan],
        "{report:?}"
    );
    assert_eq!(
        report
            .discarded
            .iter()
            .map(capsule_server::store::UploadId::as_str)
            .collect::<Vec<_>>(),
        vec![id.as_str()],
        "{report:?}"
    );
    assert_eq!(fixture.blobs.staged_len_for_test(orphan).await, None);
    assert_eq!(
        fixture
            .uploads
            .read_for_test(&claimed)
            .await
            .map(|record| record.status.as_str()),
        Some("waiting_for_processing"),
        "the claim is left to boot recovery"
    );

    // The client reads the uniform 404 and re-creates, and the bytes land.
    let response = fixture.chunk(&id, 4096, &second, &bearer).send().await;
    response.assert_status(StatusCode::NOT_FOUND);
    assert_eq!(
        code(&response.json::<serde_json::Value>()),
        "error.upload.session_not_found"
    );
    let recreated = create_again(&fixture, &bearer, &whole).await;
    recreated.assert_status(StatusCode::CREATED);
    let fresh = recreated.json::<serde_json::Value>()["id"]
        .as_str()
        .expect("the session id")
        .to_owned();
    assert_ne!(fresh, id, "a fresh session");
    for (offset, chunk) in [(0, &first), (4096, &second)] {
        fixture
            .chunk(&fresh, offset, chunk, &bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }
    assert_eq!(terminal_status(&fixture, &fresh).await, "completed");

    // A second boot has nothing left to repair.
    assert_eq!(
        scrub_at_boot(&fixture).await,
        capsule_server::upload::scrub::StartupScrub::default()
    );
}

#[tokio::test]
async fn a_session_store_that_cannot_answer_keeps_every_stage_and_session() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture.blobs.swallow_next_append();
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let orphan = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e02";
    plant_orphan_stage(&fixture, orphan).await;

    fixture.uploads.set_unavailable(true);
    let report = scrub_at_boot(&fixture).await;
    fixture.uploads.set_unavailable(false);

    assert_eq!(
        report,
        capsule_server::upload::scrub::StartupScrub::default(),
        "nothing it could not read is repaired"
    );
    assert!(
        fixture.blobs.staged_len_for_test(orphan).await.is_some(),
        "a stage whose session could not be read is kept"
    );
    assert!(
        fixture.uploads.read_for_test(&id).await.is_some(),
        "a session the store could not list is kept"
    );
    // The next boot, with the store answering, repairs both.
    let report = scrub_at_boot(&fixture).await;
    assert_eq!(report.abandoned.len(), 1, "{report:?}");
    assert_eq!(report.discarded.len(), 1, "{report:?}");
}

// ===========================================================================================
// Member writes
// ===========================================================================================

/// A second account, on the seeded album's roster in whatever role a case puts it.
const BOB: &str = "01937b7c-0000-7000-8000-0000000000b0";

/// Bob's own device, in Bob's own directory: invariant 7 is answered from the *uploader's*
/// directory, whoever the album belongs to.
fn bobs_device() -> uuid::Uuid {
    uuid::Uuid::parse_str("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eb0").expect("a uuid")
}

/// A create request for `bytes`, as Bob's device would sign it.
fn bobs_request(fixture: &Fixture, bytes: &[u8]) -> serde_json::Value {
    let mut body = create_request(&fixture.clock, bytes, "original");
    body["manifest_envelope"]["created_by_user"] = BOB.into();
    body["manifest_envelope"]["created_by_device"] = bobs_device().to_string().into();
    body
}

/// A fixture where Bob has a device and, when `role` is given, a seat on the seeded album.
async fn with_bob(role: Option<capsule_server::membership::MemberRole>) -> (Fixture, String) {
    let fixture = Fixture::working();
    let bob = capsule_server::store::UserId::new(BOB);
    fixture.authority.add_device(&bob, bobs_device());
    if let Some(role) = role {
        fixture.authority.share(&album(), &bob, role);
    }
    let bearer = fixture.other_bearer(BOB).await;
    (fixture, bearer)
}

#[tokio::test]
async fn a_writer_member_uploads_into_the_owners_album_and_pays_for_it() {
    use capsule_server::membership::MemberRole;
    use capsule_server::quota::QuotaStore as _;

    let (fixture, bearer) = with_bob(Some(MemberRole::Writer)).await;
    let bytes = payload(b'm', 8192);

    // No declared owner: the session is filed under the album's owner, because that is whose
    // feed every member's devices read — and it is billed to the uploader, who spent the bytes.
    let body: serde_json::Value = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .json(&bobs_request(&fixture, &bytes))
        .send()
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    let record = fixture
        .uploads
        .read_for_test(body["id"].as_str().expect("a session id"))
        .await
        .expect("the session is in the store");
    assert_eq!(record.owner_id, owner(), "filed under the album owner");
    assert_eq!(
        record.upload_user_id,
        capsule_server::store::UserId::new(BOB),
        "uploaded by the member"
    );
    assert_eq!(
        fixture
            .quotas
            .usage(&capsule_server::store::UserId::new(BOB))
            .await
            .expect("the ledger answers")
            .used,
        bytes.len() as u64,
        "the uploader pays"
    );
    assert_eq!(
        fixture
            .quotas
            .usage(&support::user())
            .await
            .expect("the ledger answers")
            .used,
        0,
        "and the owner does not"
    );

    // Declaring the album owner explicitly agrees with the authority and is accepted.
    let mut agreeing = bobs_request(&fixture, &payload(b'n', 8192));
    agreeing["owner_id"] = owner().as_str().into();
    fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .json(&agreeing)
        .send()
        .await
        .assert_status(StatusCode::CREATED);
}

/// Q3: the owner may look at a member's session and end it, and may not write into it: the bytes
/// are the uploader's to send.
#[tokio::test]
async fn the_owner_reads_and_cancels_a_members_session_but_never_writes_to_it() {
    use capsule_server::membership::MemberRole;

    let (fixture, bob) = with_bob(Some(MemberRole::Writer)).await;
    let owner = fixture.bearer().await;
    let bytes = payload(b'm', CHUNK * 2);
    let id = fixture
        .open_session_with(&bobs_request(&fixture, &bytes), &bob)
        .await;

    let refused = fixture.chunk(&id, 0, &bytes, &owner).send().await;
    refused.assert_status(StatusCode::NOT_FOUND);
    assert_eq!(code(&refused.json()), "error.upload.session_not_found");
    assert_eq!(fixture.blobs.staged_len_for_test(&id).await, Some(0));

    fixture
        .chunk(&id, 0, &bytes[..CHUNK], &bob)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let seen = head(&fixture, &owner, &id).await;
    seen.assert_status(StatusCode::OK);
    seen.assert_header("x-capsule-offset", "4096");

    fixture
        .client
        .delete(&format!("/v1/upload/{id}"))
        .header("authorization", &owner)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    head(&fixture, &bob, &id)
        .await
        .assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_member_may_not_declare_anyone_but_the_album_owner_as_owner() {
    use capsule_server::membership::MemberRole;

    let (fixture, bearer) = with_bob(Some(MemberRole::Writer)).await;
    let bytes = payload(b'o', 8192);
    // Themselves included: a member's asset under the member's own namespace would be one the
    // album owner's feed never carries.
    for declared in [BOB, "01937b7c-0000-7000-8000-0000000000c0"] {
        let mut body = bobs_request(&fixture, &bytes);
        body["owner_id"] = declared.into();
        let problem: serde_json::Value = fixture
            .client
            .post("/v1/upload")
            .header("authorization", &bearer)
            .json(&body)
            .send()
            .await
            .assert_status(StatusCode::FORBIDDEN)
            .json();
        assert_eq!(problem["code"], "error.upload.owner_not_permitted");
    }
}

/// Bob's create, refused with the album's one `403`.
async fn refused(fixture: &Fixture, bearer: &str) -> serde_json::Value {
    fixture
        .client
        .post("/v1/upload")
        .header("authorization", bearer)
        .json(&bobs_request(fixture, &payload(b'r', 8192)))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN)
        .json()
}

#[tokio::test]
async fn a_reader_a_former_member_and_a_stranger_get_the_one_album_refusal() {
    use capsule_server::membership::MemberRole;

    // A reader: may fetch, may not add.
    let (fixture, bearer) = with_bob(Some(MemberRole::Reader)).await;
    let reader = refused(&fixture, &bearer).await;
    assert_eq!(reader["code"], "error.upload.album_access_denied");

    // A former writer: once on the roster, since removed. Same answer.
    let (fixture, bearer) = with_bob(Some(MemberRole::Writer)).await;
    fixture
        .authority
        .unshare(&album(), &capsule_server::store::UserId::new(BOB));
    let former = refused(&fixture, &bearer).await;

    // A stranger whose envelope is the same well-formed one the writer case above is admitted
    // with: the authority refuses before the device or the battery is consulted, so a good
    // envelope from a non-member buys nothing.
    let (fixture, bearer) = with_bob(None).await;
    let stranger = refused(&fixture, &bearer).await;

    let (reader, former, stranger) = (
        support::without_request_id(reader),
        support::without_request_id(former),
        support::without_request_id(stranger),
    );
    assert_eq!(reader, former, "one body for every refusal");
    assert_eq!(former, stranger, "one body for every refusal");
}

#[tokio::test]
async fn a_members_upload_is_still_checked_against_the_members_own_directory() {
    use capsule_server::membership::MemberRole;

    // Invariant 7 does not move with the namespace: Bob writes under the owner's album, but the
    // device on the envelope has to be in *Bob's* directory — naming the owner's device is a
    // device Bob has not published.
    let (fixture, bearer) = with_bob(Some(MemberRole::Writer)).await;
    let mut body = bobs_request(&fixture, &payload(b'd', 8192));
    body["manifest_envelope"]["created_by_device"] = device().to_string().into();
    let problem: serde_json::Value = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .json(&body)
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN)
        .json();
    assert_eq!(problem["code"], "error.upload.device_not_authorized");
}

/// **An upload is attributed to the account that made it.** The manifest envelope's
/// `created_by_user` is stored and served back as the asset's provenance and nothing later
/// re-derives it, so a writer member could otherwise file an asset into the owner's album under
/// a third account's name. Invariant 7's device half is already bound to the *uploader's* own
/// directory; this is the account half of the same rule.
#[tokio::test]
async fn an_upload_attributed_to_another_account_is_refused() {
    use capsule_server::membership::MemberRole;

    let (fixture, bearer) = with_bob(Some(MemberRole::Writer)).await;

    let mut forged = bobs_request(&fixture, &payload(b'x', 8192));
    forged["manifest_envelope"]["created_by_user"] = support::user().as_str().into();
    let problem: serde_json::Value = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .json(&forged)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST)
        .json();
    assert_eq!(problem["code"], "error.upload.envelope_mismatch");

    // The matching arm: Bob's own create, under Bob's own name, still opens a session.
    fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .json(&bobs_request(&fixture, &payload(b'y', 8192)))
        .send()
        .await
        .assert_status(StatusCode::CREATED);
}

// ===========================================================================================
// The owner ledger (#696)
// ===========================================================================================

/// Transfer `whole` as its two chunks, arming nothing, and return the session id.
async fn transfer(fixture: &Fixture, bearer: &str) -> (String, Vec<u8>) {
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", bearer).await;
    fixture
        .chunk(&id, 0, &first, bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let last = fixture.chunk(&id, 4096, &second, bearer).send().await;
    drop(last);
    (id, whole)
}

/// Verify the owner's ledger under the fixture's attestation key.
async fn verified_ledger(fixture: &Fixture) -> Vec<capsule_server::ledger::LedgerEntry> {
    use capsule_server::attestation::ReceiptSigner as _;
    use capsule_server::ledger::{OwnerLedger as _, verify_chain};

    let scan = fixture
        .ledger
        .scan(&owner())
        .await
        .expect("the ledger reads");
    let key = fixture.attestation_key.clone();
    let report = verify_chain(
        &owner(),
        &scan,
        &|id| (*id == key.key_id()).then(|| key.verifying_key()),
        None,
    );
    assert_eq!(report.fault, None, "the owner's ledger verifies to its end");
    assert_eq!(report.verified, scan.entries.len());
    scan.entries
}

/// A finalization ledgers its custody before the index write, and the write's sequence number
/// and receipt after it.
#[tokio::test]
async fn finalization_ledgers_custody_then_the_index_write() {
    use capsule_server::ledger::LedgerEvent;
    use capsule_server::store::UploadId;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, whole) = transfer(&fixture, &bearer).await;
    assert_eq!(
        fixture
            .uploads
            .read_for_test(&id)
            .await
            .expect("the session survives")
            .status
            .as_str(),
        "completed"
    );

    let entries = verified_ledger(&fixture).await;
    let [custody, indexed] = entries.as_slice() else {
        panic!("one custody and one indexed entry, got {entries:?}");
    };
    let LedgerEvent::Custody {
        upload_id,
        content_hash,
        size,
        blob_role,
        ..
    } = &custody.core.event
    else {
        panic!("the first entry is the custody: {custody:?}");
    };
    assert_eq!(upload_id, &id);
    assert_eq!(content_hash.to_hex(), checksum(&whole));
    assert_eq!(*size, whole.len() as u64);
    assert_eq!(blob_role, "original");

    let receipt = fixture
        .receipts
        .for_upload(&UploadId::new(&id))
        .await
        .expect("the log answers")
        .expect("the write was receipted");
    let LedgerEvent::Indexed {
        upload_id,
        receipt: ledgered,
        ..
    } = &indexed.core.event
    else {
        panic!("the second entry is the index write: {indexed:?}");
    };
    assert_eq!(upload_id, &id);
    assert_eq!(
        ledgered.as_deref(),
        Some(&receipt),
        "the ledger holds the receipt the index issued"
    );
    assert_eq!(indexed.core.prior_entry_hash, Some(custody.chain_hash()));
}

/// Every append records the ledger's head in the index, so a later tail cut at an entry
/// boundary is caught against it (#757).
#[tokio::test]
async fn finalization_anchors_the_ledger_head_in_the_index() {
    use capsule_server::index::AssetIndex as _;
    use capsule_server::ledger::LedgerHead;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    transfer(&fixture, &bearer).await;

    let entries = verified_ledger(&fixture).await;
    let last = entries.last().expect("the finalization ledgered");
    assert_eq!(
        fixture
            .index
            .ledger_head(&owner())
            .await
            .expect("the index answers"),
        Some(LedgerHead {
            seq: last.core.seq,
            hash: last.chain_hash(),
        }),
        "the anchor is the ledger's last entry"
    );
}

/// An index that cannot record the head does not fail an append that is already durable: the
/// anchor stays behind, which weakens the check and never fakes a fault.
#[tokio::test]
async fn an_index_that_cannot_anchor_does_not_fail_the_append() {
    use std::sync::Arc;

    use capsule_server::index::AssetIndex as _;
    use capsule_server::ledger::{AnchoredLedger, InMemoryLedger, LedgerEvent, OwnerLedger as _};

    let fixture = Fixture::working();
    let inner = Arc::new(InMemoryLedger::new());
    let index = Arc::new(support::SwitchableIndex::new(fixture.authority.clone()));
    let ledger = AnchoredLedger::new(inner.clone(), index.clone());
    index.set_unavailable(true);

    let entry = ledger
        .append(
            &owner(),
            LedgerEvent::Directory {
                user_id: "user-1".to_owned(),
                directory_version: 1,
                document_hash: capsule_core::crypto::hash::hash_bytes(b"directory"),
            },
            jiff::Timestamp::UNIX_EPOCH,
            fixture.attestation_key.as_ref(),
        )
        .await
        .expect("the append is not failed by the anchor");
    assert_eq!(entry.core.seq, 1);
    assert_eq!(
        inner
            .scan(&owner())
            .await
            .expect("the ledger reads")
            .entries,
        vec![entry]
    );

    index.set_unavailable(false);
    assert_eq!(
        index
            .ledger_head(&owner())
            .await
            .expect("the index answers"),
        None,
        "nothing was anchored while the index was down"
    );
}

/// A crash between the ledger append and the index commit leaves a replayable entry and no row:
/// the entry names the blob and the asset, and nothing was indexed.
#[tokio::test]
async fn a_crash_after_the_ledger_append_leaves_an_entry_and_never_a_row() {
    use capsule_server::index::{AssetIndex as _, AssetState};
    use capsule_server::ledger::LedgerEvent;
    use capsule_server::store::AssetId;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    fixture.index_fault.arm();
    let (id, whole) = transfer(&fixture, &bearer).await;
    assert_eq!(fixture.index_fault.fired(), 1, "the crash fired");

    let row = fixture
        .index
        .read(&AssetId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61"))
        .await
        .expect("the index answers")
        .expect("the session reserved a row");
    assert_eq!(row.state, AssetState::Pending);
    assert!(row.blobs.is_empty(), "nothing was indexed");

    let entries = verified_ledger(&fixture).await;
    let [custody] = entries.as_slice() else {
        panic!("only the custody entry, got {entries:?}");
    };
    let LedgerEvent::Custody {
        upload_id,
        asset_id,
        content_hash,
        ..
    } = &custody.core.event
    else {
        panic!("a custody entry: {custody:?}");
    };
    assert_eq!(upload_id, &id);
    assert_eq!(asset_id, "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61");
    assert_eq!(
        content_hash.to_hex(),
        checksum(&whole),
        "the entry names the committed blob, so a rebuild can replay it"
    );
}

/// A ledger that cannot append fails the finalization before the index is touched.
#[tokio::test]
async fn a_ledger_that_cannot_append_fails_finalization_before_the_index() {
    use capsule_server::index::{AssetIndex as _, AssetState};
    use capsule_server::ledger::OwnerLedger as _;
    use capsule_server::store::AssetId;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    fixture.ledger.set_unavailable(true);
    let (id, _) = transfer(&fixture, &bearer).await;

    assert_eq!(
        fixture
            .uploads
            .read_for_test(&id)
            .await
            .expect("the session survives")
            .status
            .as_str(),
        "failed_processing"
    );
    let row = fixture
        .index
        .read(&AssetId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61"))
        .await
        .expect("the index answers")
        .expect("the session reserved a row");
    assert_eq!(row.state, AssetState::Pending);
    assert!(row.blobs.is_empty(), "no row without a ledger entry");
    assert!(
        fixture
            .ledger
            .scan(&owner())
            .await
            .expect("the ledger reads")
            .entries
            .is_empty()
    );
}

// ===========================================================================================
// The chunk read pace, on a socket (#717, #1041)
// ===========================================================================================

/// A `PATCH` head for `chunk` at `offset`, declaring the whole chunk's length.
fn chunk_head(id: &str, offset: u64, chunk: &[u8], bearer: &str) -> String {
    format!(
        "PATCH /v1/upload/{id} HTTP/1.1\r\n\
         Host: capsule.test\r\n\
         Authorization: {bearer}\r\n\
         X-Capsule-Protocol: {PROTOCOL_VERSION}\r\n\
         X-Capsule-Offset: {offset}\r\n\
         X-Capsule-Checksum: {}\r\n\
         Content-Type: application/octet-stream\r\n\
         Content-Length: {}\r\n\
         \r\n",
        checksum(chunk),
        chunk.len()
    )
}

/// A `PATCH` head for `chunk` at `offset` that declares no length: `Transfer-Encoding: chunked`.
fn chunked_head(id: &str, offset: u64, chunk: &[u8], bearer: &str) -> String {
    format!(
        "PATCH /v1/upload/{id} HTTP/1.1\r\n\
         Host: capsule.test\r\n\
         Authorization: {bearer}\r\n\
         X-Capsule-Protocol: {PROTOCOL_VERSION}\r\n\
         X-Capsule-Offset: {offset}\r\n\
         X-Capsule-Checksum: {}\r\n\
         Content-Type: application/octet-stream\r\n\
         Transfer-Encoding: chunked\r\n\
         \r\n",
        checksum(chunk),
    )
}

/// One HTTP/1 chunked-coding frame carrying `piece`.
fn chunk_frame(piece: &[u8]) -> Vec<u8> {
    let mut frame = format!("{:x}\r\n", piece.len()).into_bytes();
    frame.extend_from_slice(piece);
    frame.extend_from_slice(b"\r\n");
    frame
}

/// A fixture with `pace` on its chunk reads, serving on a socket, and an open session.
async fn paced_fixture(pace: ChunkPace) -> (Fixture, std::net::SocketAddr, String, String) {
    let fixture = Fixture::working();
    fixture.chunk_pace.set(pace);
    let bearer = fixture.bearer().await;
    let (_, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    let address = support::serve_on_socket(fixture.app(), Duration::from_secs(30)).await;
    (fixture, address, id, bearer)
}

#[tokio::test]
async fn a_chunk_body_that_stalls_is_refused_and_the_connection_closed() {
    let stall = Duration::from_millis(300);
    let (fixture, address, id, bearer) = paced_fixture(ChunkPace::new(stall, 0)).await;
    let (first, _, _) = blob();

    let mut stream = TcpStream::connect(address).await.expect("it connects");
    let started = Instant::now();
    stream
        .write_all(chunk_head(&id, 0, &first, &bearer).as_bytes())
        .await
        .expect("the head writes");
    // A hundred bytes of the 4 KiB the head declares, and then nothing.
    stream.write_all(&first[..100]).await.expect("it writes");

    let answer = support::read_until_closed(&mut stream).await;
    assert!(answer.starts_with("HTTP/1.1 408"), "{answer}");
    assert!(answer.contains("error.upload.chunk_timeout"), "{answer}");
    assert!(
        started.elapsed() >= stall,
        "refused before the stall bound passed"
    );

    // Nothing of the chunk was kept, so the client's retry at the same offset is the right one.
    let record = fixture
        .uploads
        .read_for_test(&id)
        .await
        .expect("the session survives");
    assert_eq!(record.committed.prefix(), 0);
    assert_eq!(fixture.blobs.staged_len_for_test(&id).await, Some(0));
}

/// The server's own request-body idle timer, firing before the chunk pace's stall bound does,
/// is the same stall: `408 error.upload.chunk_timeout`, which the SDK recovers from, never the
/// `400 error.upload.malformed_request` a transport failure gets (#1344).
///
/// The body is the one Kynos wraps on a real socket, so the read fails with its `BodyStalled`.
#[tokio::test]
async fn a_chunk_body_the_server_idle_timer_cuts_is_refused_as_a_stall() {
    let body_idle = Duration::from_millis(300);
    let fixture = Fixture::working();
    // A pace that would wait a minute: only the server's timer can cut inside the test.
    fixture
        .chunk_pace
        .set(ChunkPace::new(Duration::from_secs(60), 0));
    let bearer = fixture.bearer().await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    let address =
        support::serve_on_socket_with_body_idle(fixture.app(), Duration::from_secs(30), body_idle)
            .await;

    let mut stream = TcpStream::connect(address).await.expect("it connects");
    let started = Instant::now();
    stream
        .write_all(chunk_head(&id, 0, &first, &bearer).as_bytes())
        .await
        .expect("the head writes");
    // A hundred bytes of the 4 KiB the head declares, and then nothing.
    stream.write_all(&first[..100]).await.expect("it writes");

    let answer = support::read_until_closed(&mut stream).await;
    assert!(answer.starts_with("HTTP/1.1 408"), "{answer}");
    assert!(answer.contains("error.upload.chunk_timeout"), "{answer}");
    assert!(
        started.elapsed() >= body_idle,
        "refused before the idle bound passed"
    );
    let record = fixture
        .uploads
        .read_for_test(&id)
        .await
        .expect("the session survives");
    assert_eq!(record.committed.prefix(), 0);
}

#[tokio::test]
async fn a_chunk_body_that_trickles_below_the_minimum_rate_is_refused() {
    // A floor of 64 KiB/s owed after a 300 ms grace.
    let pace = ChunkPace::new(Duration::from_millis(300), 64 * 1024);
    let (fixture, address, id, bearer) = paced_fixture(pace).await;
    let (first, _, _) = blob();

    let stream = TcpStream::connect(address).await.expect("it connects");
    let (mut reader, mut writer) = stream.into_split();
    let head = chunk_head(&id, 0, &first, &bearer);
    // Bytes keep arriving, so the body never stalls — but at 5 KiB/s, far below the floor:
    // eight pieces a tenth of a second apart. Write errors are expected once the server has
    // answered and stopped reading.
    let trickle = tokio::spawn(async move {
        if writer.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        for piece in first.chunks(512) {
            if writer.write_all(piece).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });

    let mut received = Vec::new();
    let mut buffer = [0_u8; 4096];
    tokio::time::timeout(support::SOCKET_PATIENCE, async {
        loop {
            match reader.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => received.extend_from_slice(&buffer[..read]),
            }
        }
    })
    .await
    .expect("the server answered and closed within the patience bound");
    let answer = String::from_utf8_lossy(&received);
    assert!(answer.starts_with("HTTP/1.1 408"), "{answer}");
    assert!(answer.contains("error.upload.chunk_timeout"), "{answer}");
    trickle.await.expect("the writer ends");

    let record = fixture
        .uploads
        .read_for_test(&id)
        .await
        .expect("the session survives");
    assert_eq!(
        record.committed.prefix(),
        0,
        "nothing of a refused chunk is kept"
    );
}

/// A chunk that declares no length is read by the body-size cap before any extractor runs, so
/// it is paced outside that cap: stalled part-way with chunked coding, it is still refused.
#[tokio::test]
async fn a_length_less_chunk_body_that_stalls_is_refused() {
    let stall = Duration::from_millis(300);
    let (fixture, address, id, bearer) = paced_fixture(ChunkPace::new(stall, 0)).await;
    let (first, _, _) = blob();

    let stream = TcpStream::connect(address).await.expect("it connects");
    let (mut reader, mut writer) = stream.into_split();
    let head = chunked_head(&id, 0, &first, &bearer);
    let started = Instant::now();
    // Four frames, then nothing — the connection held open, no terminator. Without the pace the
    // body-size cap would wait on it for ever. The writer is kept until the answer is read.
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let trickle = tokio::spawn(async move {
        if writer.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        for piece in first.chunks(256).take(4) {
            if writer.write_all(&chunk_frame(piece)).await.is_err() {
                return;
            }
        }
        let _ = stopped.await;
    });

    let mut received = Vec::new();
    let mut buffer = [0_u8; 4096];
    tokio::time::timeout(support::SOCKET_PATIENCE, async {
        loop {
            match reader.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => received.extend_from_slice(&buffer[..read]),
            }
        }
    })
    .await
    .expect("the server answered and closed within the patience bound");
    let answer = String::from_utf8_lossy(&received);
    assert!(answer.starts_with("HTTP/1.1 408"), "{answer}");
    assert!(answer.contains("error.upload.chunk_timeout"), "{answer}");
    assert!(started.elapsed() >= stall, "refused before the stall bound");
    let _ = stop.send(());
    trickle.await.expect("the writer ends");

    let record = fixture
        .uploads
        .read_for_test(&id)
        .await
        .expect("the session survives");
    assert_eq!(
        record.committed.prefix(),
        0,
        "nothing of a refused chunk is kept"
    );
}

/// The pace the socket tests read under: a 300 ms stall bound and a 1 KiB/s floor.
fn trickle_pace() -> ChunkPace {
    ChunkPace::new(Duration::from_millis(300), 1024)
}

/// A length-less chunk that keeps arriving lands however long it takes in total: sixteen frames
/// a tenth of a second apart is over five stall bounds end to end.
#[tokio::test]
async fn a_length_less_chunk_body_that_trickles_past_the_stall_bound_lands() {
    let (fixture, address, id, bearer) = paced_fixture(trickle_pace()).await;
    let (first, _, _) = blob();

    let mut stream = TcpStream::connect(address).await.expect("it connects");
    let started = Instant::now();
    stream
        .write_all(chunked_head(&id, 0, &first, &bearer).as_bytes())
        .await
        .expect("the head writes");
    for piece in first.chunks(256) {
        stream
            .write_all(&chunk_frame(piece))
            .await
            .expect("it writes");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(started.elapsed() > 4 * trickle_pace().stall);
    stream.write_all(b"0\r\n\r\n").await.expect("it writes");

    let answer = support::read_response(&mut stream).await;
    assert!(answer.starts_with("HTTP/1.1 204"), "{answer}");
    let record = fixture
        .uploads
        .read_for_test(&id)
        .await
        .expect("the session survives");
    assert_eq!(record.committed.prefix(), 4096);
}

/// A chunk is never cut for its total duration: a slow but steady body, above the floor and
/// never silent for the stall bound, lands after several stall bounds end to end.
#[tokio::test]
async fn a_slow_but_steady_chunk_body_past_the_stall_bound_lands() {
    let (fixture, address, id, bearer) = paced_fixture(trickle_pace()).await;
    let (first, _, _) = blob();

    let mut stream = TcpStream::connect(address).await.expect("it connects");
    let started = Instant::now();
    stream
        .write_all(chunk_head(&id, 0, &first, &bearer).as_bytes())
        .await
        .expect("the head writes");
    for piece in first.chunks(256) {
        stream.write_all(piece).await.expect("it writes");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(started.elapsed() > 4 * trickle_pace().stall);

    let answer = support::read_response(&mut stream).await;
    assert!(answer.starts_with("HTTP/1.1 204"), "{answer}");
    assert!(
        answer
            .to_ascii_lowercase()
            .contains("x-capsule-offset: 4096"),
        "{answer}"
    );
    let record = fixture
        .uploads
        .read_for_test(&id)
        .await
        .expect("the session survives");
    assert_eq!(record.committed.prefix(), 4096);
}

// ===========================================================================================
// Facts that change between the battery (step 3) and the index transaction (step 6)
// ===========================================================================================

/// Drive `request`'s manifest to just past its commit (step 4), run `change` there, let the
/// finalization go on, and return the terminal status and whether the index recorded the manifest.
///
/// A refused finalization also owes the collector its bytes and the rebuild its answer: the
/// custody entry is resolved as refused, no receipt was written, and a collection past the grace
/// window sweeps the committed blob and releases its attribution.
async fn change_between_battery_and_index(
    fixture: &Fixture,
    bearer: &str,
    request: &serde_json::Value,
    whole: &[u8],
    change: impl FnOnce(&Fixture),
) -> (&'static str, bool) {
    use capsule_server::index::AssetIndex as _;
    use capsule_server::store::AssetId;

    let (first, second) = two_chunks(whole);
    let id = fixture.open_session_with(request, bearer).await;
    fixture
        .chunk(&id, 0, &first, bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let hold = fixture.blobs.hold_commits();
    fixture
        .chunk(&id, 4096, &second, bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    tokio::time::timeout(Duration::from_secs(10), hold.entered.notified())
        .await
        .expect("the finalization reaches its commit, past the battery");
    change(fixture);
    hold.release.add_permits(1);
    let status = terminal_status(fixture, &id).await;
    if status == "failed_processing" {
        owes_nothing(fixture, &id, request).await;
    }
    let asset = request["manifest_envelope"]["file_id"]
        .as_str()
        .expect("an asset id");
    let held = fixture
        .index
        .read(&AssetId::new(asset))
        .await
        .expect("the index answers")
        .is_some_and(|row| row.chain_head.is_some());
    (status, held)
}

/// What a finalization refused inside its index transaction leaves: the session's code, a
/// resolved custody entry, no receipt, and a blob the collector takes.
async fn owes_nothing(fixture: &Fixture, id: &str, request: &serde_json::Value) {
    use capsule_server::blob::{BlobStore as _, ContentAddress};
    use capsule_server::gc::{CollectionContext, Mode, collect};
    use capsule_server::ledger::OwnerLedger as _;
    use capsule_server::ledger::replay::{Resolution, custody};
    use capsule_server::quota::QuotaStore as _;
    use capsule_server::store::{UploadId, UploadSessionStore as _};

    let upload = UploadId::new(id);
    let session = fixture
        .uploads
        .read(&upload)
        .await
        .expect("the store answers")
        .expect("the session is kept");
    assert_eq!(
        session.failure_code.as_deref(),
        Some("error.upload.envelope_rejected")
    );
    let entries = fixture.ledger.scan(&owner()).await.expect("scan").entries;
    let resolved = custody(&entries)
        .into_iter()
        .find(|entry| entry.upload_id == id)
        .expect("the custody entry was written before the index was asked");
    assert_eq!(resolved.resolution, Resolution::Refused);
    assert_eq!(
        fixture
            .receipts
            .for_upload(&upload)
            .await
            .expect("the log answers"),
        None
    );

    let address = ContentAddress::parse(request["hash"].as_str().expect("a hash")).expect("parses");
    assert!(
        fixture.blobs.stat(&address).await.expect("stat").is_some(),
        "the bytes were committed before the refusal"
    );
    let used = || async {
        fixture
            .quotas
            .usage(&session.upload_user_id)
            .await
            .expect("the quota ledger answers")
            .used
    };
    assert_ne!(used().await, 0);
    let collector = CollectionContext::new(
        fixture.references(),
        fixture.blobs.clone(),
        fixture.marks.clone(),
        fixture.quotas.clone(),
        fixture.clock.clone(),
        capsule_server::gc::DEFAULT_GRACE_WINDOW,
    );
    collect(&collector, Mode::Apply)
        .await
        .expect("the first pass marks");
    fixture.clock.advance(jiff::SignedDuration::from_hours(49));
    collect(&collector, Mode::Apply)
        .await
        .expect("the second pass sweeps");
    assert!(fixture.blobs.stat(&address).await.expect("stat").is_none());
    assert_eq!(used().await, 0, "the attribution goes with the bytes");
}

#[tokio::test]
async fn a_device_revoked_between_battery_and_index_is_refused() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (request, whole) = provenance_upload(&fixture.clock, |_| {});
    let got = change_between_battery_and_index(&fixture, &bearer, &request, &whole, |fixture| {
        fixture.authority.revoke_device(&user(), device());
    })
    .await;
    assert_eq!(got, ("failed_processing", false));
}

#[tokio::test]
async fn an_album_closed_between_battery_and_index_is_refused() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (request, whole) = provenance_upload(&fixture.clock, |_| {});
    let got = change_between_battery_and_index(&fixture, &bearer, &request, &whole, |fixture| {
        fixture.authority.close_album(&owner(), &album());
    })
    .await;
    assert_eq!(got, ("failed_processing", false));
}

#[tokio::test]
async fn a_writer_removed_between_battery_and_index_is_refused() {
    use capsule_server::membership::MemberRole;

    let (fixture, bearer) = with_bob(Some(MemberRole::Writer)).await;
    let (request, whole) = provenance_upload(&fixture.clock, |request| {
        request["manifest_envelope"]["created_by_user"] = BOB.into();
        request["manifest_envelope"]["created_by_device"] = bobs_device().to_string().into();
    });
    let got = change_between_battery_and_index(&fixture, &bearer, &request, &whole, |fixture| {
        fixture
            .authority
            .unshare(&album(), &capsule_server::store::UserId::new(BOB));
    })
    .await;
    assert_eq!(got, ("failed_processing", false));
}

/// With nothing changed, the same drive completes and records the manifest.
#[tokio::test]
async fn a_finalization_whose_authority_holds_completes() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (request, whole) = provenance_upload(&fixture.clock, |_| {});
    let got = change_between_battery_and_index(&fixture, &bearer, &request, &whole, |_| {}).await;
    assert_eq!(got, ("completed", true));
}

/// Upload `whole` under `request` and return the terminal status.
async fn drive_to_terminal(
    fixture: &Fixture,
    bearer: &str,
    request: &serde_json::Value,
    whole: &[u8],
) -> &'static str {
    let (first, second) = two_chunks(whole);
    let id = fixture.open_session_with(request, bearer).await;
    for (offset, chunk) in [(0_u64, first), (4096, second)] {
        fixture
            .chunk(&id, offset, &chunk, bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }
    terminal_status(fixture, &id).await
}

/// The manifest names one original; the bytes that land are another. Whichever lands second is
/// the one that should be refused.
async fn mismatched_original(original_first: bool) -> Vec<&'static str> {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, _, original) = blob();
    let original_request = create_request(&fixture.clock, &original, "original");
    let (manifest_request, manifest) = provenance_upload(&fixture.clock, |request| {
        request["manifest_envelope"]["original_blob_hash"] = "33".repeat(32).into();
    });
    let mut order = vec![
        (&original_request, &original),
        (&manifest_request, &manifest),
    ];
    if !original_first {
        order.reverse();
    }
    let mut statuses = Vec::new();
    for (request, bytes) in order {
        statuses.push(drive_to_terminal(&fixture, &bearer, request, bytes).await);
    }
    statuses
}

#[tokio::test]
async fn a_manifest_naming_another_original_than_the_held_one_is_refused() {
    assert_eq!(
        mismatched_original(true).await,
        ["completed", "failed_processing"]
    );
}

#[tokio::test]
async fn an_original_the_held_manifest_does_not_name_is_refused() {
    assert_eq!(
        mismatched_original(false).await,
        ["completed", "failed_processing"]
    );
}

// ===========================================================================================
// A blob's header and its manifest
// ===========================================================================================

/// Upload `bytes` under `request` and return how the session ended.
async fn finish(
    fixture: &Fixture,
    bearer: &str,
    request: &serde_json::Value,
    bytes: &[u8],
) -> &'static str {
    let id = fixture.open_session_with(request, bearer).await;
    for (index, chunk) in bytes.chunks(CHUNK).enumerate() {
        fixture
            .chunk(&id, (index * CHUNK) as u64, chunk, bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }
    terminal_status(fixture, &id).await
}

#[tokio::test]
async fn a_blob_whose_header_is_not_its_manifests_is_refused_in_either_order() {
    // Invariant 36. The header lies about its epoch, which is the one thing the manifest here
    // says otherwise, for each of the two blobs a manifest names and whichever side lands last.
    for role in ["original", "metadata"] {
        for epoch in [4, 5] {
            for manifest_first in [false, true] {
                let fixture = Fixture::working();
                let bearer = fixture.bearer().await;
                let blob = described(role, epoch, &payload(b'h', 512));
                let blob_request = create_request(&fixture.clock, &blob, role);
                let (manifest_request, manifest) = provenance_upload(&fixture.clock, |request| {
                    let envelope = &mut request["manifest_envelope"];
                    envelope["amk_version"] = 4.into();
                    envelope[if role == "metadata" {
                        "metadata_blob_hash"
                    } else {
                        "original_blob_hash"
                    }] = checksum(&blob).into();
                });
                let blob_side = (&blob_request, &blob);
                let manifest_side = (&manifest_request, &manifest);
                let (early, late) = if manifest_first {
                    (manifest_side, blob_side)
                } else {
                    (blob_side, manifest_side)
                };
                assert_eq!(
                    finish(&fixture, &bearer, early.0, early.1).await,
                    "completed"
                );
                let expected = if epoch == 4 {
                    "completed"
                } else {
                    "failed_processing"
                };
                assert_eq!(
                    finish(&fixture, &bearer, late.0, late.1).await,
                    expected,
                    "{role} at epoch {epoch}, manifest first: {manifest_first}"
                );
            }
        }
    }
}

/// The key `support` publishes for the device every request here names.
fn signing_key() -> capsule_core::crypto::keys::HybridSigningKey {
    device_key(device())
}

#[tokio::test]
async fn a_derivative_manifest_is_admitted_only_under_its_signers_key() {
    // A thumbnail stands in for the photo, so its manifest is held to the rule the photo's is:
    // a device of the uploader's directory signed it, for this asset, and it is not revoked.
    use capsule_core::crypto::provenance::DerivativeCore;

    type Adjust = fn(&mut DerivativeCore);
    let forged =
        capsule_core::crypto::keys::HybridSigningKey::from_seed_bytes(&[0xEE; 32], &[0xEE; 32]);
    let cases: [(&str, bool, Adjust, bool); 5] = [
        ("the generating device's own", true, |_| {}, true),
        ("another key's signature", false, |_| {}, false),
        (
            "another asset's derivative",
            true,
            |core| core.source_asset_id = Uuid::from_u128(7),
            false,
        ),
        (
            "a device the directory does not list",
            true,
            |core| core.generated_by_device = Uuid::from_u128(8),
            false,
        ),
        (
            "a format outside the closed set",
            true,
            |core| core.format = "image/jpeg".into(),
            false,
        ),
    ];
    for (name, own_key, adjust, admitted) in cases {
        let fixture = Fixture::working();
        let bearer = fixture.bearer().await;
        let key = if own_key { &signing_key() } else { &forged };
        let (request, bytes) =
            derivative_manifest_upload(&fixture.clock, &"44".repeat(32), key, adjust);
        let expected = if admitted {
            "completed"
        } else {
            "failed_processing"
        };
        assert_eq!(
            finish(&fixture, &bearer, &request, &bytes).await,
            expected,
            "{name}"
        );
        assert_eq!(
            fixture
                .blobs
                .blob_for_test(&checksum(&bytes))
                .await
                .is_some(),
            admitted,
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_derivative_manifest_of_a_device_revoked_since_creation_is_refused() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let generator = Uuid::parse_str("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e7b").expect("a uuid");
    fixture.authority.add_device(&user(), generator);
    // Generated by a device other than the one the envelope names, which is still in force.
    let (request, bytes) = derivative_manifest_upload(
        &fixture.clock,
        &"44".repeat(32),
        &device_key(generator),
        |core| core.generated_by_device = generator,
    );
    let (first, second) = two_chunks(&bytes);
    let id = fixture.open_session_with(&request, &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture.authority.revoke_device(&user(), generator);
    assert_eq!(
        refused_at_finalization(&fixture, &bearer, &id, 4096, &second).await,
        "error.upload.envelope_rejected"
    );
}

#[tokio::test]
async fn a_derivative_manifest_is_never_adopted_across_assets() {
    use capsule_server::index::AssetIndex as _;
    use capsule_server::store::AssetId;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (mut request, bytes) =
        derivative_manifest_upload(&fixture.clock, &"44".repeat(32), &signing_key(), |_| {});
    assert_eq!(
        finish(&fixture, &bearer, &request, &bytes).await,
        "completed"
    );
    request["manifest_envelope"]["file_id"] = ADOPTER.into();
    fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&request)
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);
    let row = fixture
        .index
        .read(&AssetId::new(ADOPTER))
        .await
        .expect("the index answers")
        .expect("the adopting asset was reserved");
    assert!(row.blobs.is_empty(), "{:?}", row.blobs);
}

#[tokio::test]
async fn a_derivative_whose_header_is_not_its_manifests_is_refused_in_either_order() {
    // Invariant 36 for a derivative. `derivative_core` says epoch 9.
    for epoch in [9, 5] {
        for manifest_first in [false, true] {
            let fixture = Fixture::working();
            let bearer = fixture.bearer().await;
            let blob = described("derivative", epoch, &payload(b'h', 512));
            let mut blob_request = create_request(&fixture.clock, &blob, "derivative");
            blob_request["content_type"] = "image/avif".into();
            blob_request["manifest_envelope"]["derivative_role"] = "thumbnail".into();
            blob_request["manifest_envelope"]["derivative_format"] = "image/avif".into();
            let (manifest_request, manifest) = derivative_manifest_upload(
                &fixture.clock,
                &checksum(&blob),
                &signing_key(),
                |_| {},
            );
            let blob_side = (&blob_request, &blob);
            let manifest_side = (&manifest_request, &manifest);
            let (early, late) = if manifest_first {
                (manifest_side, blob_side)
            } else {
                (blob_side, manifest_side)
            };
            assert_eq!(
                finish(&fixture, &bearer, early.0, early.1).await,
                "completed"
            );
            let expected = if epoch == 9 {
                "completed"
            } else {
                "failed_processing"
            };
            assert_eq!(
                finish(&fixture, &bearer, late.0, late.1).await,
                expected,
                "epoch {epoch}, manifest first: {manifest_first}"
            );
        }
    }
}

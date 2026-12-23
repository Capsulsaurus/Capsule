//! `GET /v1/upload/{id}/receipt` — custody receipts, end to end.
//!
//! The case that carries the acceptance is `a_finalized_upload_yields_a_verifiable_receipt`: it
//! verifies the fetched bytes the way a **client** does — through `capsule_core`'s own
//! `verify_receipt`, under the key the fixture holds — because a receipt the client cannot
//! verify is worse than no receipt at all. It is the server claiming accountability it does not
//! actually have.

mod support;

use base64::Engine as _;
use capsule_core::crypto::hash::hash_bytes;
use capsule_core::crypto::receipts::{
    BlobRole, CustodyReceipt, ReceiptExpectations, ReceiptRejection, verify_receipt,
};
use kynos::http::StatusCode;
use serde_json::Value;
use support::{Fixture, PROTOCOL_VERSION, checksum, payload};

/// Two 4 KiB chunks and the whole they make.
fn blob() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut first = support::described("original", 1, &payload(b'a', 4096));
    first.truncate(4096);
    let second = payload(b'b', 4096);
    let whole: Vec<u8> = first.iter().chain(second.iter()).copied().collect();
    (first, second, whole)
}

/// The bearer for the seeded account.
async fn token(fixture: &Fixture) -> String {
    format!("Bearer {}", fixture.login().await.access_token)
}

/// Fetch the receipt for `id`, asserting the status.
async fn fetch(
    fixture: &Fixture,
    bearer: &str,
    id: &str,
    expect: StatusCode,
) -> kynos::test::TestResponse {
    let response = fixture
        .client
        .get(&format!("/v1/upload/{id}/receipt"))
        .header("authorization", bearer)
        .send()
        .await;
    response.assert_status(expect);
    response
}

/// Upload `bytes` to completion and return the session id.
async fn upload(
    fixture: &Fixture,
    bearer: &str,
    first: &[u8],
    second: &[u8],
    whole: &[u8],
) -> String {
    let id = fixture.open_session(whole, "original", bearer).await;
    fixture
        .chunk(&id, 0, first, bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture
        .chunk(&id, 4096, second, bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    id
}

// ===========================================================================================

/// The whole point: a client can verify what it fetched.
#[tokio::test]
async fn a_finalized_upload_yields_a_verifiable_receipt() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    let (first, second, whole) = blob();
    let id = upload(&fixture, &bearer, &first, &second, &whole).await;

    let response = fetch(&fixture, &bearer, &id, StatusCode::OK).await;
    assert_eq!(
        response.header("content-type"),
        Some("application/cbor"),
        "the signature covers the canonical encoding, so the wire carries what the log holds"
    );

    let receipt = CustodyReceipt::from_canonical_cbor(response.bytes())
        .expect("the served bytes decode as a receipt");

    // Verified the way a client does: core's own predicate, under the published key.
    assert_eq!(
        verify_receipt(
            &receipt,
            &[fixture.attestation_key.verifying_key()],
            &ReceiptExpectations {
                ciphertext_hash: hash_bytes(&whole),
                size: whole.len() as u64,
                role: BlobRole::Original,
                envelope_hash: receipt.core.envelope_hash,
            },
            receipt
                .core
                .received_at
                .parse::<jiff::Timestamp>()
                .expect("an instant")
                .as_second(),
        ),
        Ok(()),
    );
    assert_eq!(receipt.core.upload_id, id);
    assert_eq!(receipt.core.receipt_seq, 1);
    assert_eq!(receipt.core.protocol_version, PROTOCOL_VERSION);
}

/// The receipt attests to what the **server** recomputed, not to what the client declared.
#[tokio::test]
async fn the_receipt_names_the_bytes_the_server_hashed() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    let (first, second, whole) = blob();
    let id = upload(&fixture, &bearer, &first, &second, &whole).await;

    let receipt = CustodyReceipt::from_canonical_cbor(
        fetch(&fixture, &bearer, &id, StatusCode::OK).await.bytes(),
    )
    .expect("a receipt");

    assert_eq!(receipt.core.ciphertext_hash.to_hex(), checksum(&whole));
    assert_eq!(receipt.core.size, whole.len() as u64);
    assert_eq!(receipt.core.blob_role, "original");
    assert_eq!(
        verify_receipt(
            &receipt,
            &[fixture.attestation_key.verifying_key()],
            &ReceiptExpectations {
                // A client that uploaded *different* bytes cannot match this receipt.
                ciphertext_hash: hash_bytes(b"bytes nobody uploaded"),
                size: whole.len() as u64,
                role: BlobRole::Original,
                envelope_hash: receipt.core.envelope_hash,
            },
            receipt
                .core
                .received_at
                .parse::<jiff::Timestamp>()
                .expect("an instant")
                .as_second(),
        ),
        Err(ReceiptRejection::FieldMismatch("ciphertext_hash")),
    );
}

/// A session that has not finalized has no receipt, and says so distinguishably.
#[tokio::test]
async fn an_unfinalized_upload_has_no_receipt_yet() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    let (first, _, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;

    let problem: Value = fetch(&fixture, &bearer, &id, StatusCode::CONFLICT)
        .await
        .json();
    assert_eq!(problem["code"], "error.upload.receipt_not_available");

    // Half-uploaded is still not finalized.
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fetch(&fixture, &bearer, &id, StatusCode::CONFLICT).await;
}

/// An unknown session and somebody else's are one answer.
#[tokio::test]
async fn an_unknown_session_has_no_receipt_and_no_disclosure() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    let problem: Value = fetch(
        &fixture,
        &bearer,
        "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e6f",
        StatusCode::NOT_FOUND,
    )
    .await
    .json();
    assert_eq!(problem["code"], "error.upload.session_not_found");
}

/// One custody event, one receipt — and two guards, not one.
///
/// The session state machine is the first: a finalized session is terminal, so a client
/// re-sending its last chunk is refused before issuance is reached. The log's own idempotency is
/// the second, covered by `a_reissued_upload_returns_the_same_receipt` in the port's suite. Two
/// signed statements about one custody event would be indistinguishable from the server
/// double-counting, so it is worth having both.
#[tokio::test]
async fn a_finalized_session_refuses_a_retry_and_its_receipt_is_unchanged() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    let (first, second, whole) = blob();
    let id = upload(&fixture, &bearer, &first, &second, &whole).await;
    let before = fetch(&fixture, &bearer, &id, StatusCode::OK)
        .await
        .bytes()
        .clone();

    // The client lost the acknowledgement and re-sends the last chunk.
    let retry = fixture.chunk(&id, 4096, &second, &bearer).send().await;
    retry.assert_status(StatusCode::CONFLICT);
    let problem: Value = retry.json();
    assert_eq!(problem["code"], "error.upload.session_not_active");

    let after = fetch(&fixture, &bearer, &id, StatusCode::OK)
        .await
        .bytes()
        .clone();
    assert_eq!(
        before, after,
        "the receipt is evidence a client keeps; re-reading it must return the same bytes"
    );
    let receipt = CustodyReceipt::from_canonical_cbor(&after).expect("a receipt");
    assert_eq!(receipt.core.receipt_seq, 1);
}

/// Two uploads chain, and the chain is over the signed bytes.
#[tokio::test]
async fn successive_receipts_chain() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;

    let (first, second, whole) = blob();
    let one = upload(&fixture, &bearer, &first, &second, &whole).await;

    // A second, distinct blob in another album — so it is not a duplicate.
    fixture.authority.allow_album(
        &support::owner(),
        &support::second_album(),
        PROTOCOL_VERSION,
    );
    let other = payload(b'z', 8192);
    let mut request = support::create_request(&fixture.clock, &other, "original");
    request["album_id"] = Value::String(support::second_album().as_str().to_owned());
    request["manifest_envelope"]["album_id"] =
        Value::String(support::second_album().as_str().to_owned());
    request["manifest_envelope"]["file_id"] =
        Value::String("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e62".to_owned());
    let two = fixture.open_session_with(&request, &bearer).await;
    for offset in [0_u64, 4096] {
        let start = usize::try_from(offset).expect("an offset");
        fixture
            .chunk(&two, offset, &other[start..start + 4096], &bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }

    let first_receipt = CustodyReceipt::from_canonical_cbor(
        fetch(&fixture, &bearer, &one, StatusCode::OK).await.bytes(),
    )
    .expect("a receipt");
    let second_receipt = CustodyReceipt::from_canonical_cbor(
        fetch(&fixture, &bearer, &two, StatusCode::OK).await.bytes(),
    )
    .expect("a receipt");

    assert_eq!(first_receipt.core.receipt_seq, 1);
    assert_eq!(second_receipt.core.receipt_seq, 2);
    assert_eq!(
        second_receipt.core.prior_receipt_hash,
        Some(hash_bytes(&first_receipt.to_canonical_cbor())),
        "the chain is over the signed bytes, so altering a predecessor breaks its successor"
    );
}

/// Reading a receipt needs a credential.
#[tokio::test]
async fn a_receipt_requires_a_credential() {
    let fixture = Fixture::working();
    fixture
        .client
        .get("/v1/upload/018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e6f/receipt")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
}

/// The published key resolves the receipt, which is what makes it evidence rather than a blob.
#[tokio::test]
async fn the_published_key_history_verifies_a_fetched_receipt() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    let (first, second, whole) = blob();
    let id = upload(&fixture, &bearer, &first, &second, &whole).await;

    let receipt = CustodyReceipt::from_canonical_cbor(
        fetch(&fixture, &bearer, &id, StatusCode::OK).await.bytes(),
    )
    .expect("a receipt");

    // The registry record is public: no credential, because a client pinning the key that
    // checks the server's own liability must not need the server's permission to do it.
    let published: Value = fixture
        .client
        .get("/.well-known/capsule/attestation-keys")
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();

    assert_eq!(published["server_id"], receipt.core.server_id);
    let keys = published["keys"].as_array().expect("a key history");
    assert_eq!(keys.len(), 1);
    assert_eq!(
        keys[0]["key_id"],
        receipt.core.server_key_id.to_hex(),
        "a receipt names the key that signed it, and that key has to resolve in the record"
    );
    assert_eq!(keys[0]["algorithm"], "hybrid-ed25519-mldsa65");
    assert_eq!(
        keys[0]["active_to"],
        Value::Null,
        "the active key has not stopped signing"
    );

    // And the published bytes are the key that actually verifies it.
    let public = base64::engine::general_purpose::STANDARD
        .decode(keys[0]["public"].as_str().expect("a base64 key"))
        .expect("base64");
    assert_eq!(
        public,
        fixture.attestation_key.verifying_key().to_bytes(),
        "publishing a key the server does not sign with would emit evidence nobody can check"
    );
}

// ===========================================================================================
// The chain position the receipt attests
// ===========================================================================================

/// The provenance blob's receipt names the manifest's SHA-256; nothing else's does.
///
/// The defect this replaced: `envelope_hash` was `SHA-256(serde_json::to_string(projection))` —
/// a hash of bytes the *server* invented, over the JSON mirror of the manifest rather than the
/// manifest. No client outside this exact Rust type could reproduce it, and reordering a field
/// of that type would have silently invalidated every receipt ever issued.
#[tokio::test]
async fn only_the_manifests_own_receipt_names_the_chain_position() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;

    // The signed manifest, uploaded as the provenance blob it is.
    let (request, manifest) = support::provenance_upload(&fixture.clock, |request| {
        request["manifest_envelope"]["original_blob_hash"] = checksum(&blob().2).into();
    });
    let manifest_upload = fixture.open_session_with(&request, &bearer).await;
    fixture
        .chunk(&manifest_upload, 0, &manifest, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    let provenance = CustodyReceipt::from_canonical_cbor(
        fetch(&fixture, &bearer, &manifest_upload, StatusCode::OK)
            .await
            .bytes(),
    )
    .expect("a receipt");
    assert_eq!(
        provenance.core.envelope_hash,
        Some(hash_bytes(&manifest)),
        "the chain position is a SHA-256 the server computed over the bytes it committed, which \
         is exactly what a client can compute before it opens the session"
    );
    assert_eq!(
        provenance.core.ciphertext_hash,
        hash_bytes(&manifest),
        "and it names the same manifest as the custody it attests, because the provenance blob \
         *is* the manifest"
    );

    // Any other blob's receipt says nothing about the chain, because the manifest already
    // commits to that blob's hash and a second statement is a second thing to keep consistent.
    let (first, second, whole) = blob();
    let original = upload(&fixture, &bearer, &first, &second, &whole).await;
    let receipt = CustodyReceipt::from_canonical_cbor(
        fetch(&fixture, &bearer, &original, StatusCode::OK)
            .await
            .bytes(),
    )
    .expect("a receipt");
    assert_eq!(receipt.core.envelope_hash, None);
}

/// A client's expectation is exact, which is only possible because the value is deterministic.
#[tokio::test]
async fn a_client_can_form_the_expectation_before_it_uploads() {
    // The property the old value did not have. A client knows its manifest's digest the moment
    // it signs, so it can state what the receipt must say *before* the session exists — which is
    // what makes `verify_receipt`'s equality check meaningful rather than a tautology fed from
    // the receipt itself.
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    let (request, manifest) = support::provenance_upload(&fixture.clock, |_| {});
    let expected_position = hash_bytes(&manifest);

    let id = fixture.open_session_with(&request, &bearer).await;
    fixture
        .chunk(&id, 0, &manifest, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let receipt = CustodyReceipt::from_canonical_cbor(
        fetch(&fixture, &bearer, &id, StatusCode::OK).await.bytes(),
    )
    .expect("a receipt");

    assert_eq!(
        verify_receipt(
            &receipt,
            &[fixture.attestation_key.verifying_key()],
            &ReceiptExpectations {
                ciphertext_hash: expected_position,
                size: manifest.len() as u64,
                role: BlobRole::Provenance,
                envelope_hash: Some(expected_position),
            },
            receipt
                .core
                .received_at
                .parse::<jiff::Timestamp>()
                .expect("an instant")
                .as_second(),
        ),
        Ok(())
    );
}

// ===========================================================================================
// The durable chain — `GET /v1/assets/{asset_id}/receipts`
// ===========================================================================================

/// Fetch the whole chain for `asset`, asserting the status.
async fn chain(
    fixture: &Fixture,
    bearer: &str,
    asset: &str,
    expect: StatusCode,
) -> kynos::test::TestResponse {
    let response = fixture
        .client
        .get(&format!("/v1/assets/{asset}/receipts"))
        .header("authorization", bearer)
        .header("accept", "application/json")
        .send()
        .await;
    response.assert_status(expect);
    response
}

/// The asset every fixture upload files itself under — the manifest envelope's `file_id`.
const UPLOADED_ASSET: &str = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61";

#[tokio::test]
async fn the_chain_carries_the_bytes_a_client_verifies() {
    // The projection is a convenience; `receipt_cbor` is the receipt. A client that trusted the
    // scalars would be trusting this server's JSON encoder rather than its signature.
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    let (first, second, whole) = blob();
    let id = upload(&fixture, &bearer, &first, &second, &whole).await;

    let body: Value = chain(&fixture, &bearer, UPLOADED_ASSET, StatusCode::OK)
        .await
        .json();
    assert_eq!(body["asset_id"], UPLOADED_ASSET);
    let entries = body["receipts"].as_array().expect("a receipts array");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["upload_id"], id);

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(entries[0]["receipt_cbor"].as_str().expect("base64 CBOR"))
        .expect("the CBOR decodes from base64");
    let receipt = CustodyReceipt::from_canonical_cbor(&bytes).expect("a receipt");
    assert_eq!(
        verify_receipt(
            &receipt,
            &[fixture.attestation_key.verifying_key()],
            &ReceiptExpectations {
                ciphertext_hash: hash_bytes(&whole),
                size: whole.len() as u64,
                role: BlobRole::Original,
                envelope_hash: receipt.core.envelope_hash,
            },
            receipt
                .core
                .received_at
                .parse::<jiff::Timestamp>()
                .expect("an instant")
                .as_second(),
        ),
        Ok(()),
        "the base64 in the listing is the same signed object the single-receipt route serves"
    );

    // And the projection agrees with what it is a projection of.
    assert_eq!(entries[0]["receipt_seq"], receipt.core.receipt_seq);
    assert_eq!(
        entries[0]["ciphertext_hash"],
        receipt.core.ciphertext_hash.to_hex()
    );
    assert_eq!(entries[0]["size"], receipt.core.size);
    assert_eq!(entries[0]["blob_role"], receipt.core.blob_role);
}

#[tokio::test]
async fn the_chain_is_every_blob_of_the_bundle_in_sequence_order() {
    // The durable half of the surface: one asset, several blobs, one chain. This is what a
    // dispute is settled from, so the order is the server's own sequence and not the store's
    // iteration order.
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    let (first, second, whole) = blob();
    upload(&fixture, &bearer, &first, &second, &whole).await;

    let metadata = support::payload(b'm', 4096);
    let id = fixture.open_session(&metadata, "metadata", &bearer).await;
    fixture
        .chunk(&id, 0, &metadata, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    let body: Value = chain(&fixture, &bearer, UPLOADED_ASSET, StatusCode::OK)
        .await
        .json();
    let entries = body["receipts"].as_array().expect("an array");
    assert_eq!(entries.len(), 2);
    let seqs: Vec<u64> = entries
        .iter()
        .map(|entry| entry["receipt_seq"].as_u64().expect("a sequence number"))
        .collect();
    assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]), "{seqs:?}");
    let roles: Vec<&str> = entries
        .iter()
        .map(|entry| entry["blob_role"].as_str().expect("a role"))
        .collect();
    assert!(
        roles.contains(&"original") && roles.contains(&"metadata"),
        "{roles:?}"
    );
}

#[tokio::test]
async fn an_asset_with_nothing_finalized_has_an_empty_chain() {
    // A normal answer, not a 404: the asset exists and its bundle is still in flight.
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    let (_, _, whole) = blob();
    fixture.open_session(&whole, "original", &bearer).await;

    let body: Value = chain(&fixture, &bearer, UPLOADED_ASSET, StatusCode::OK)
        .await
        .json();
    assert_eq!(body["receipts"].as_array().expect("an array").len(), 0);
}

#[tokio::test]
async fn another_accounts_chain_is_404_and_not_403() {
    // One answer for "no such asset" and "not yours". A stranger must not be able to tell a
    // real asset id from a guessed one by reading the status line — the same rule
    // blob reads follow.
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    let (first, second, whole) = blob();
    upload(&fixture, &bearer, &first, &second, &whole).await;

    let stranger = fixture
        .other_bearer("018f3f1e-0000-7000-8000-00000000fffe")
        .await;
    let real: Value = chain(&fixture, &stranger, UPLOADED_ASSET, StatusCode::NOT_FOUND)
        .await
        .json();
    let invented: Value = chain(
        &fixture,
        &stranger,
        "018f3f1e-0000-7000-8000-0000deadbeef",
        StatusCode::NOT_FOUND,
    )
    .await
    .json();
    assert_eq!(real["code"], "error.storage.asset_not_found");
    assert_eq!(
        real["code"], invented["code"],
        "a real asset and an invented one must be indistinguishable to a stranger"
    );
}

#[tokio::test]
async fn the_chain_answers_500_when_the_index_cannot() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    fixture.index.set_unavailable(true);

    let body: Value = chain(
        &fixture,
        &bearer,
        UPLOADED_ASSET,
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await
    .json();
    assert_eq!(body["code"], "error.storage.unavailable");
}

// ===========================================================================================
// Fault injection: custody and its receipt are one commit (#693)
// ===========================================================================================

/// Where a finalization is made to fail.
#[derive(Debug, Clone, Copy)]
enum Fault {
    /// The session store stops answering as the last chunk arrives — before the claim.
    SessionStore,
    /// The last chunk's bytes are lost while the session counts them, so the re-hash over the
    /// stage cannot match.
    StagedBytes,
    /// The uploading device is revoked before the last chunk, so the envelope re-check refuses.
    Envelope,
    /// The record-and-receipt transaction never commits.
    BeforeCommit,
    /// The record-and-receipt transaction commits and its answer is lost — the state a crash
    /// between the commit and `Completed` leaves too.
    AfterCommit,
}

impl Fault {
    /// Arm the fault, just before the chunk that finalizes.
    fn arm(self, fixture: &Fixture) {
        match self {
            Self::SessionStore => fixture.uploads.set_unavailable(true),
            Self::StagedBytes => fixture.blobs.swallow_next_append(),
            Self::Envelope => fixture
                .authority
                .revoke_device(&support::user(), support::device()),
            Self::BeforeCommit => fixture.index_fault.arm(),
            Self::AfterCommit => fixture.index_fault.arm_after_commit(),
        }
    }

    /// Undo whatever the fault left switched, as recovery would.
    fn clear(self, fixture: &Fixture) {
        match self {
            Self::SessionStore => fixture.uploads.set_unavailable(false),
            Self::Envelope => {
                use capsule_server::store::Clock as _;
                fixture.authority.add_device(
                    &support::user(),
                    support::device(),
                    fixture.clock.now(),
                );
            }
            Self::StagedBytes | Self::BeforeCommit | Self::AfterCommit => {}
        }
    }
}

/// The invariant: the asset holds the blob exactly when a receipt attests to it, and every
/// receipt attests to bytes the store holds.
///
/// Returns how many receipts the asset has, for the retry's idempotency check.
async fn assert_custody_is_receipted(fixture: &Fixture, whole: &[u8], fault: Fault) -> usize {
    use capsule_server::blob::ContentAddress;
    use capsule_server::index::AssetIndex as _;
    use capsule_server::store::AssetId;

    let address = ContentAddress::parse(&checksum(whole)).expect("the digest is an address");
    let asset = AssetId::new(UPLOADED_ASSET);
    let indexed = fixture
        .index
        .read(&asset)
        .await
        .expect("the index answers")
        .is_some_and(|row| row.blobs.iter().any(|blob| blob.address == address));
    let receipts = {
        fixture
            .receipts
            .for_asset(&asset)
            .await
            .expect("the log answers")
    };

    assert_eq!(
        indexed,
        !receipts.is_empty(),
        "after a {fault:?} fault the asset {} the blob and the log holds {} receipt(s) for it",
        if indexed { "holds" } else { "does not hold" },
        receipts.len(),
    );
    for receipt in &receipts {
        assert_eq!(
            receipt.core.ciphertext_hash.to_hex(),
            address.as_str(),
            "a receipt attests to bytes other than the ones recorded"
        );
        assert_eq!(
            fixture.blobs.blob_for_test(address.as_str()).await,
            Some(whole.to_vec()),
            "a receipt attests to bytes the store does not hold"
        );
    }
    receipts.len()
}

/// Upload `whole` again in a fresh session, accepting the duplicate answer a committed first
/// attempt produces.
async fn retry(fixture: &Fixture, bearer: &str, first: &[u8], second: &[u8], whole: &[u8]) {
    let created = fixture
        .client
        .post("/v1/upload")
        .header("authorization", bearer)
        .json(&support::create_request(&fixture.clock, whole, "original"))
        .send()
        .await;
    if created.status() == StatusCode::CONFLICT {
        let problem: Value = created.json();
        assert_eq!(
            problem["code"], "error.upload.duplicate_blob",
            "the only refusal a retry may meet is that the first attempt already committed"
        );
        return;
    }
    // `201` for a fresh session, or `200` resuming the one a fault left active: the resumed
    // session continues from its own offset, as a client resuming from `HEAD` would.
    let resumed = created.status() == StatusCode::OK;
    if !resumed {
        created.assert_status(StatusCode::CREATED);
    }
    let body: Value = created.json();
    let id = body["id"].as_str().expect("a session id").to_owned();
    let from = fixture
        .uploads
        .read_for_test(&id)
        .await
        .expect("the session exists")
        .committed
        .prefix();
    for (offset, chunk) in [(0_u64, first), (4096, second)] {
        if offset < from {
            continue;
        }
        fixture
            .chunk(&id, offset, chunk, bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }
}

/// Fail finalization at `fault`, check the invariant, retry, and check it again.
async fn fault_then_retry(fault: Fault) {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    let (first, second, whole) = blob();
    let id = fixture.open_session(&whole, "original", &bearer).await;
    fixture
        .chunk(&id, 0, &first, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    fault.arm(&fixture);
    let finalizing = fixture.chunk(&id, 4096, &second, &bearer).send().await;
    if matches!(fault, Fault::SessionStore) {
        // The store is down before the claim: the chunk itself is refused.
        assert_ne!(
            finalizing.status(),
            StatusCode::NO_CONTENT,
            "the {fault:?} fault never surfaced, so this case describes an ordinary upload"
        );
    } else {
        // Every later fault is finalization's, which no chunk waits for: the chunk is accepted
        // and the detached finalization fails the session after the answer.
        finalizing.assert_status(StatusCode::NO_CONTENT);
        assert_eq!(
            fixture.uploads.terminal_for_test(&id).await.status.as_str(),
            "failed_processing",
            "the {fault:?} fault never surfaced, so this case describes an ordinary upload"
        );
    }

    if matches!(fault, Fault::BeforeCommit | Fault::AfterCommit) {
        assert_eq!(
            fixture.index_fault.fired(),
            1,
            "the index fault never fired"
        );
    }
    fault.clear(&fixture);

    let after_fault = assert_custody_is_receipted(&fixture, &whole, fault).await;
    if matches!(fault, Fault::AfterCommit) {
        assert_eq!(after_fault, 1, "the committed write carries its receipt");
    } else {
        assert_eq!(
            after_fault, 0,
            "a write that never committed left a receipt"
        );
    }

    retry(&fixture, &bearer, &first, &second, &whole).await;
    assert_eq!(
        assert_custody_is_receipted(&fixture, &whole, fault).await,
        1,
        "after a {fault:?} fault and a retry the blob is held under exactly one receipt"
    );
}

#[tokio::test]
async fn a_session_store_fault_leaves_no_custody_and_the_retry_is_receipted() {
    fault_then_retry(Fault::SessionStore).await;
}

#[tokio::test]
async fn a_staged_bytes_fault_leaves_no_custody_and_the_retry_is_receipted() {
    fault_then_retry(Fault::StagedBytes).await;
}

#[tokio::test]
async fn an_envelope_fault_leaves_no_custody_and_the_retry_is_receipted() {
    fault_then_retry(Fault::Envelope).await;
}

#[tokio::test]
async fn a_fault_before_the_custody_commit_leaves_neither_row_nor_receipt() {
    fault_then_retry(Fault::BeforeCommit).await;
}

#[tokio::test]
async fn a_fault_after_the_custody_commit_leaves_both_and_the_retry_adds_neither() {
    fault_then_retry(Fault::AfterCommit).await;
}

#[tokio::test]
async fn the_chain_needs_a_credential() {
    let fixture = Fixture::working();
    fixture
        .client
        .get(&format!("/v1/assets/{UPLOADED_ASSET}/receipts"))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
}

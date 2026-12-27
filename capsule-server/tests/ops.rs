//! `POST /v1/albums/{album_id}/ops` — the lifecycle-write surface, end to end.
//!
//! This is the only producer of a tombstone the sync feed has, so half of what these cases
//! assert is not about the response at all: it is about what a *second device* sees on the feed
//! afterwards. A delete that returns `200` and never reaches the feed has deleted nothing as far
//! as every other device is concerned.

mod support;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_server::blob::{BlobStore, ContentAddress};
use capsule_server::index::{AssetIndex, BlobRecord, PendingAsset};
use capsule_server::store::{AssetId, BlobRole, Clock, OwnerId};
use jiff::Timestamp;
use kynos::http::StatusCode;
use serde_json::{Value, json};
use support::{Fixture, PROTOCOL_VERSION, album, device, owner, second_album, user};

/// The asset every case operates on.
const ASSET: &str = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61";

/// The bearer for the seeded account.
async fn token(fixture: &Fixture) -> String {
    format!("Bearer {}", fixture.login().await.access_token)
}

/// Put `bytes` in the store at their own address.
async fn store(fixture: &Fixture, bytes: &[u8]) -> ContentAddress {
    let address = ContentAddress::parse(&support::checksum(bytes)).expect("a content address");
    fixture.blobs.put(&address, bytes).await.expect("stored");
    address
}

/// The chain head a published asset carries: its create manifest's provenance blob.
///
/// A lifecycle op must name it, and a real client knows it because it wrote the manifest. The
/// tests spell it out so that "what does the first op chain onto" is visible rather than
/// implied.
fn created_head() -> String {
    support::checksum(b"published-provenance")
}

/// Publish [`ASSET`] into the index so there is something to operate on.
async fn publish(fixture: &Fixture) -> AssetId {
    publish_with(fixture, b"published-provenance").await
}

/// [`publish`], under the create record `create`.
async fn publish_with(fixture: &Fixture, create: &[u8]) -> AssetId {
    let id = AssetId::new(ASSET);
    fixture
        .index
        .reserve(PendingAsset {
            created_by: capsule_server::store::UserId::new(owner().as_str()),
            asset_id: id.clone(),
            owner_id: owner(),
            album_id: album(),
            protocol_version: PROTOCOL_VERSION.to_owned(),
            crypto_suite_id: capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            created_at: Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index reserves");
    for (role, seed) in [
        (BlobRole::Provenance, create),
        (BlobRole::Metadata, b"published-metadata".as_slice()),
    ] {
        let address = store(fixture, seed).await;
        fixture
            .index
            .record_blob(
                &id,
                BlobRecord {
                    // A provenance blob carries the chain position finalization computed over
                    // its bytes; the addresses here are SHA-256 digests, so it is the
                    // same value, arriving the way the port requires rather than by inference.
                    manifest_sha256: (role == BlobRole::Provenance)
                        .then(|| Hash32::from_hex(address.as_str()).expect("a digest")),
                    role,
                    address,
                    size: seed.len() as u64,
                    named: None,
                    amk_version: None,
                    finalized_at: Timestamp::UNIX_EPOCH,
                },
            )
            .await
            .expect("the index records");
    }
    id
}

/// A signed manifest's bytes, distinct per `seed`.
///
/// Not valid CBOR on purpose: this surface stores the bytes verbatim and never parses them, so
/// feeding it something parseable would be testing less than the contract allows.
fn manifest(seed: &str) -> Vec<u8> {
    format!("signed-lifecycle-manifest-{seed}").into_bytes()
}

/// A well-formed op bundle for `action`, chaining onto `prior`.
fn bundle(
    fixture: &Fixture,
    action: &str,
    seed: &str,
    prior: Option<&str>,
    metadata: Option<&[u8]>,
) -> Value {
    let manifest = manifest(seed);
    json!({
        "manifest_envelope": {
            "crypto_suite_id": capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            "protocol_version": PROTOCOL_VERSION,
            "album_id": album().as_str(),
            "file_id": ASSET,
            "amk_version": 1,
            "ciphertext_hash": support::checksum(b"the asset's original ciphertext"),
            "plaintext_size": 4096,
            "chunk_size": 65_536,
            "key_mode": "derived",
            "metadata_blob_hash": metadata.map(support::checksum),
            "created_by_user": user().as_str(),
            "created_by_device": device().to_string(),
            "client_version": "capsule-cli/0.1.0",
            "timestamp": fixture.clock.now().to_string(),
            "action": action,
            "prior_provenance_hash": prior,
            "retention_until": Value::Null,
        },
        "manifest_cbor": BASE64.encode(&manifest),
        "metadata_blob": metadata.map(|b| BASE64.encode(b)),
    })
}

/// The hex hash of the manifest `bundle` would send for `seed` — the chain head it becomes.
fn manifest_hash(seed: &str) -> String {
    hash_bytes(&manifest(seed)).to_hex()
}

/// Apply `body` to the seeded album, asserting the status.
async fn apply(fixture: &Fixture, bearer: &str, body: &Value, expect: StatusCode) -> Value {
    apply_to(fixture, bearer, album().as_str(), body, expect).await
}

/// The same, against an arbitrary album path.
async fn apply_to(
    fixture: &Fixture,
    bearer: &str,
    album_path: &str,
    body: &Value,
    expect: StatusCode,
) -> Value {
    fixture
        .client
        .post(&format!("/v1/albums/{album_path}/ops"))
        .header("authorization", bearer)
        .header("accept", "application/json")
        .json(body)
        .send()
        .await
        .assert_status(expect)
        .json()
}

/// The caller's feed, as a second device would read it.
async fn feed(fixture: &Fixture, bearer: &str) -> Value {
    fixture
        .client
        .get("/v1/sync")
        .header("authorization", bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json()
}

// ===========================================================================================

/// A delete tombstones the asset, and the tombstone reaches the feed carrying its signed delete
/// record and, on the owner's own feed, exactly the blobs a restore needs (#1192).
#[tokio::test]
async fn a_delete_tombstones_the_asset_and_reaches_the_feed() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;

    let applied = apply(
        &fixture,
        &bearer,
        &bundle(&fixture, "delete", "d1", Some(&created_head()), None),
        StatusCode::OK,
    )
    .await;
    assert_eq!(applied["asset_id"], ASSET);
    assert_eq!(applied["action"], "delete");
    assert_eq!(applied["replayed"], false);

    let page = feed(&fixture, &bearer).await;
    let entry = &page["entries"][0];
    assert_eq!(entry["change"], "deleted");
    assert_eq!(entry["sync_seq"], applied["sync_seq"]);
    let served = entry["manifest_cbor"]
        .as_str()
        .expect("a tombstone carries its delete record");
    assert_eq!(
        BASE64.decode(served).expect("base64"),
        manifest("d1"),
        "the delete record, byte for byte: it is how a client reads the retention window"
    );
    assert!(
        entry["blobs"].as_array().expect("blob refs").is_empty(),
        "the owner's tombstone names only an original a restore needs, and none has landed"
    );
    assert_eq!(
        entry["metadata_blob"],
        support::checksum(b"published-metadata"),
        "the owner's own feed names the live metadata blob a restoring device adopts from"
    );
    assert_eq!(entry["original_held"], false);
}

/// A restore returns the asset, and both changes are on the feed in order.
#[tokio::test]
async fn a_delete_then_restore_round_trips_through_the_feed() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;

    let deleted = apply(
        &fixture,
        &bearer,
        &bundle(&fixture, "delete", "d1", Some(&created_head()), None),
        StatusCode::OK,
    )
    .await;
    let restored = apply(
        &fixture,
        &bearer,
        &bundle(
            &fixture,
            "trash-restore",
            "r1",
            Some(&manifest_hash("d1")),
            None,
        ),
        StatusCode::OK,
    )
    .await;
    assert!(
        restored["sync_seq"].as_u64() > deleted["sync_seq"].as_u64(),
        "a restore must sit above the delete it undoes, or a caught-up reader never sees it"
    );

    let page = feed(&fixture, &bearer).await;
    let entry = &page["entries"][0];
    assert_eq!(
        entry["change"], "created",
        "to a reader at zero it is a new asset"
    );
    assert_eq!(entry["sync_seq"], restored["sync_seq"]);
    assert_ne!(
        entry["manifest_cbor"],
        Value::Null,
        "a restored asset points at its manifest again"
    );
}

/// The feed serves the exact manifest bytes the op carried.
#[tokio::test]
async fn the_feed_serves_the_lifecycle_manifest_byte_for_byte() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;

    apply(
        &fixture,
        &bearer,
        &bundle(
            &fixture,
            "metadata-update",
            "m1",
            Some(&created_head()),
            Some(b"new metadata"),
        ),
        StatusCode::OK,
    )
    .await;

    let page = feed(&fixture, &bearer).await;
    let served = page["entries"][0]["manifest_cbor"]
        .as_str()
        .expect("the entry carries its manifest");
    assert_eq!(
        BASE64.decode(served).expect("base64"),
        manifest("m1"),
        "the feed must serve the bytes the client signed, not a re-serialization of them"
    );
    assert_eq!(
        page["entries"][0]["metadata_blob"],
        support::checksum(b"new metadata"),
        "the metadata update did not re-point the metadata blob"
    );

    // #1128: the re-pointed blobs are recorded at the sizes of the bytes the op carried.
    let row = fixture
        .index
        .read(&AssetId::new(ASSET))
        .await
        .expect("the index answers")
        .expect("the asset exists");
    let size = |role| {
        row.blobs
            .iter()
            .find(|blob| blob.role == role)
            .map(|blob| blob.size)
    };
    assert_eq!(
        size(BlobRole::Provenance),
        Some(manifest("m1").len() as u64)
    );
    assert_eq!(size(BlobRole::Metadata), Some(b"new metadata".len() as u64));
}

/// The same manifest twice is one application, one sequence number, one identical body.
#[tokio::test]
async fn a_replayed_manifest_returns_the_same_response_and_writes_nothing() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;
    let body = bundle(&fixture, "delete", "d1", Some(&created_head()), None);

    let first = apply(&fixture, &bearer, &body, StatusCode::OK).await;
    let second = apply(&fixture, &bearer, &body, StatusCode::OK).await;

    assert_eq!(first["sync_seq"], second["sync_seq"]);
    assert_eq!(first["asset_id"], second["asset_id"]);
    assert_eq!(first["action"], second["action"]);
    assert_eq!(
        second["replayed"], true,
        "the advisory flag is the only field that may differ, and a correct client ignores it"
    );

    let page = feed(&fixture, &bearer).await;
    assert_eq!(
        page["entries"].as_array().expect("entries").len(),
        1,
        "a replay minted a second feed position"
    );
}

/// Invariant 17: a manifest that does not chain onto the head is refused, and told the head.
#[tokio::test]
async fn a_manifest_that_does_not_chain_is_a_stale_revival() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;
    apply(
        &fixture,
        &bearer,
        &bundle(&fixture, "delete", "d1", Some(&created_head()), None),
        StatusCode::OK,
    )
    .await;

    // A second op still naming the *create* as its predecessor — the shape a replayed old
    // manifest takes when it is resubmitted to resurrect a deleted asset. The delete has moved
    // the head, so this no longer chains.
    let problem = apply(
        &fixture,
        &bearer,
        &bundle(&fixture, "trash-restore", "r1", Some(&created_head()), None),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(problem["code"], "error.upload.stale_revival");
    assert_eq!(
        problem["chain_head"],
        manifest_hash("d1"),
        "the owner is told what to rebase onto, which is the difference between recovering \
         and retrying a losing manifest forever"
    );

    let page = feed(&fixture, &bearer).await;
    assert_eq!(
        page["entries"][0]["change"], "deleted",
        "a refused op must have written nothing"
    );
}

/// A `trash-restore` the server receives once the delete's signed retention floor has passed,
/// by the server's clock, is refused with a typed `409`, and writes nothing (#871).
#[tokio::test]
async fn a_restore_after_the_retention_window_is_refused() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;
    let floor = fixture.clock.now() + jiff::SignedDuration::from_hours(8 * 24);
    let mut delete = bundle(&fixture, "delete", "d1", Some(&created_head()), None);
    delete["manifest_envelope"]["retention_until"] = floor.to_string().into();
    apply(&fixture, &bearer, &delete, StatusCode::OK).await;
    let before = feed(&fixture, &bearer).await;

    fixture
        .clock
        .advance(jiff::SignedDuration::from_hours(8 * 24 + 1));
    // The access token from before has expired with the advance; a fresh one is the same user.
    let bearer = token(&fixture).await;
    let problem = apply(
        &fixture,
        &bearer,
        &bundle(
            &fixture,
            "trash-restore",
            "r1",
            Some(&manifest_hash("d1")),
            None,
        ),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(problem["code"], "error.upload.retention_elapsed");
    assert_eq!(problem["retention_elapsed_for"], 3600);

    assert_eq!(
        feed(&fixture, &bearer).await,
        before,
        "a refused restore mints no feed position and leaves the tombstone in place"
    );
}

/// Ask for a window of `hours`, on a device whose clock is `ahead` of the server's.
fn asking(fixture: &Fixture, mut delete: Value, hours: i64, ahead: jiff::SignedDuration) -> Value {
    let signed = fixture.clock.now() + ahead;
    let until = signed + jiff::SignedDuration::from_hours(hours);
    delete["manifest_envelope"]["timestamp"] = signed.to_string().into();
    delete["manifest_envelope"]["retention_until"] = until.to_string().into();
    delete
}

/// A window is as long as the owner asked, counted from when the server received the delete: a
/// device's clock, ahead or behind, moves its end by nothing, and the feed says what is left as a
/// length (#1578).
#[tokio::test]
async fn a_window_runs_from_the_receipt_whatever_the_devices_clock_says() {
    for minutes in [-2, 0, 2] {
        let fixture = Fixture::working();
        let bearer = token(&fixture).await;
        publish(&fixture).await;
        let delete = bundle(&fixture, "delete", "d1", Some(&created_head()), None);
        let skew = jiff::SignedDuration::from_mins(minutes);
        let delete = asking(&fixture, delete, 8 * 24, skew);
        apply(&fixture, &bearer, &delete, StatusCode::OK).await;

        let entry = feed(&fixture, &bearer).await["entries"][0].clone();
        assert_eq!(entry["retention_secs"], 8 * 24 * 3600, "{minutes}");
        assert_eq!(entry["changed_at"], fixture.clock.now().to_string());
    }
}

/// A delete that asks for no time, as a purge signs and as whoever copied a device could, leaves the
/// photo for the server's minimum. The feed says so, the ledger keeps it, and a restore on the last
/// day is taken.
#[tokio::test]
async fn a_delete_that_asks_for_no_time_leaves_the_servers_minimum() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;
    for (seed, prior, hours) in [
        ("d1", created_head(), 30 * 24),
        ("d2", manifest_hash("d1"), 0),
    ] {
        let delete = bundle(&fixture, "delete", seed, Some(&prior), None);
        let delete = asking(&fixture, delete, hours, jiff::SignedDuration::ZERO);
        apply(&fixture, &bearer, &delete, StatusCode::OK).await;
    }
    let entry = feed(&fixture, &bearer).await["entries"][0].clone();
    assert_eq!(entry["retention_secs"], 7 * 24 * 3600);

    let hours = jiff::SignedDuration::from_hours(7 * 24 - 1);
    fixture.clock.advance(hours);
    let bearer = token(&fixture).await;
    let prior = manifest_hash("d2");
    let restore = bundle(&fixture, "trash-restore", "r1", Some(&prior), None);
    apply(&fixture, &bearer, &restore, StatusCode::OK).await;
}

/// A member who did not add the photo cannot have it purged sooner than the album says (#1578).
/// One who asks for longer, or who made it, has what they ask for.
#[tokio::test]
async fn a_members_short_window_is_the_albums_at_least() {
    use capsule_server::membership::MemberRole;

    const ALBUMS: u64 = capsule_core::sidecar::MIN_ALBUM_RETENTION_SECS;
    let hours = i64::try_from(ALBUMS / 3600).expect("small");
    for (asked, kept) in [(1, ALBUMS), (hours + 1, ALBUMS + 3600)] {
        let (fixture, bob) = with_bob(Some(MemberRole::Writer)).await;
        let delete = bobs_delete(&fixture);
        let delete = asking(&fixture, delete, asked, jiff::SignedDuration::ZERO);
        apply(&fixture, &bob, &delete, StatusCode::OK).await;

        let owner = token(&fixture).await;
        let entry = feed(&fixture, &owner).await["entries"][0].clone();
        assert_eq!(entry["retention_secs"], kept, "asked for {asked} hours");
    }
}

/// A lifecycle manifest with no predecessor is malformed, not stale.
///
/// The distinction matters to a client: `409` says "re-read and rebase", and this cannot be
/// rebased because the manifest never claimed to follow anything. Every non-`create` action
/// chains by definition — the asset it acts on was created by something.
#[tokio::test]
async fn a_lifecycle_manifest_with_no_predecessor_is_malformed_not_stale() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;

    let problem = apply(
        &fixture,
        &bearer,
        &bundle(&fixture, "delete", "d1", None, None),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(problem["code"], "error.upload.envelope_mismatch");
}

/// Invariant 16: an action that moves bytes is an upload, not a lifecycle op.
#[tokio::test]
async fn a_byte_moving_action_is_refused_as_an_upload() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;

    for action in ["create", "replace"] {
        let problem = apply(
            &fixture,
            &bearer,
            &bundle(&fixture, action, "x", Some(&created_head()), None),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(
            problem["code"], "error.upload.invalid_action",
            "{action} moves blob bytes and belongs to the upload protocol"
        );
    }
}

/// Invariant 16: an action outside the closed enum is refused before anything else.
#[tokio::test]
async fn an_unknown_action_is_refused() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;

    let problem = apply(
        &fixture,
        &bearer,
        &bundle(
            &fixture,
            "future-action-not-yet-defined",
            "x",
            Some(&created_head()),
            None,
        ),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(problem["code"], "error.upload.envelope_mismatch");
}

/// The derivative pair belongs to a derivative upload; a lifecycle write moves no blob bytes, so
/// a manifest that declares either half of it is refused rather than accepted unchecked.
#[tokio::test]
async fn a_lifecycle_write_may_not_declare_a_derivative() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;

    for (field, value) in [
        ("derivative_role", "thumbnail"),
        ("derivative_format", "image/jxl"),
    ] {
        let mut body = bundle(&fixture, "delete", "d1", Some(&created_head()), None);
        body["manifest_envelope"][field] = json!(value);

        let problem = apply(&fixture, &bearer, &body, StatusCode::BAD_REQUEST).await;
        assert_eq!(problem["code"], "error.upload.envelope_mismatch", "{field}");
        assert!(
            problem["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains(field)),
            "the problem names {field}: {problem}"
        );
    }
}

/// Invariant 25: a metadata blob must be the one its manifest committed to.
#[tokio::test]
async fn a_metadata_blob_must_be_the_one_the_manifest_committed_to() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;

    // The manifest commits to one blob and the bundle carries another.
    let mut body = bundle(
        &fixture,
        "metadata-update",
        "m1",
        Some(&created_head()),
        Some(b"the committed metadata"),
    );
    body["metadata_blob"] = json!(BASE64.encode(b"different metadata entirely"));

    let problem = apply(&fixture, &bearer, &body, StatusCode::BAD_REQUEST).await;
    assert_eq!(problem["code"], "error.upload.envelope_mismatch");

    // And a blob with nothing committing to it, or a commitment with no blob.
    let mut orphan = bundle(
        &fixture,
        "metadata-update",
        "m2",
        Some(&created_head()),
        None,
    );
    orphan["metadata_blob"] = json!(BASE64.encode(b"unclaimed"));
    apply(&fixture, &bearer, &orphan, StatusCode::BAD_REQUEST).await;

    let mut promised = bundle(
        &fixture,
        "metadata-update",
        "m3",
        Some(&created_head()),
        Some(b"promised metadata"),
    );
    promised["metadata_blob"] = Value::Null;
    apply(&fixture, &bearer, &promised, StatusCode::BAD_REQUEST).await;
}

/// The envelope must agree with the path it arrived on.
#[tokio::test]
async fn an_envelope_that_names_another_album_is_refused() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;
    fixture
        .authority
        .allow_album(&owner(), &second_album(), PROTOCOL_VERSION);

    let problem = apply_to(
        &fixture,
        &bearer,
        second_album().as_str(),
        &bundle(&fixture, "delete", "d1", Some(&created_head()), None),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(problem["code"], "error.upload.envelope_mismatch");
}

/// An album the caller cannot write is refused before the manifest is even parsed.
#[tokio::test]
async fn an_album_without_write_capability_is_refused() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;
    fixture.authority.close_album(&owner(), &album());

    let problem = apply(
        &fixture,
        &bearer,
        &bundle(&fixture, "delete", "d1", Some(&created_head()), None),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(problem["code"], "error.upload.album_access_denied");
}

/// An asset that is not this caller's is indistinguishable from one that does not exist.
#[tokio::test]
async fn an_asset_that_is_not_the_callers_is_refused_without_disclosure() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    // Somebody else's asset, under the album this caller *can* write.
    fixture
        .index
        .reserve(PendingAsset {
            created_by: capsule_server::store::UserId::new(OwnerId::new("somebody-else").as_str()),
            asset_id: AssetId::new(ASSET),
            owner_id: OwnerId::new("somebody-else"),
            album_id: album(),
            protocol_version: PROTOCOL_VERSION.to_owned(),
            crypto_suite_id: capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            created_at: Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index reserves");

    let theirs = apply(
        &fixture,
        &bearer,
        &bundle(&fixture, "delete", "d1", Some(&created_head()), None),
        StatusCode::FORBIDDEN,
    )
    .await;

    // And an asset that was never reserved at all.
    let empty = Fixture::working();
    let empty_bearer = token(&empty).await;
    let absent = apply(
        &empty,
        &empty_bearer,
        &bundle(&empty, "delete", "d1", Some(&created_head()), None),
        StatusCode::FORBIDDEN,
    )
    .await;

    assert_eq!(
        support::without_request_id(theirs),
        support::without_request_id(absent),
        "the asset id is the manifest's own field and therefore client-chosen, so a guess must \
         buy nothing — including the knowledge that it guessed right"
    );
}

/// A store that cannot answer is a coded failure, and nothing is applied.
#[tokio::test]
async fn an_unreachable_index_is_a_coded_failure() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;
    fixture.index.set_unavailable(true);

    let problem = apply(
        &fixture,
        &bearer,
        &bundle(&fixture, "delete", "d1", Some(&created_head()), None),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(problem["code"], "error.upload.unavailable");
}

/// The surface needs a credential.
#[tokio::test]
async fn a_lifecycle_write_requires_a_credential() {
    let fixture = Fixture::working();
    let body = bundle(&fixture, "delete", "d1", Some(&created_head()), None);
    fixture
        .client
        .post(&format!("/v1/albums/{}/ops", album()))
        .json(&body)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
}

// ===========================================================================================
// Member writes
// ===========================================================================================

/// A second account, on the seeded album's roster in whatever role a case puts it.
const BOB: &str = "01937b7c-0000-7000-8000-0000000000b0";

fn bobs_device() -> uuid::Uuid {
    uuid::Uuid::parse_str("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eb0").expect("a uuid")
}

/// A fixture with the owner's asset published, Bob's device known, and Bob seated as `role`.
async fn with_bob(role: Option<capsule_server::membership::MemberRole>) -> (Fixture, String) {
    let fixture = Fixture::working();
    publish(&fixture).await;
    let bob = capsule_server::store::UserId::new(BOB);
    fixture.authority.add_device(&bob, bobs_device());
    if let Some(role) = role {
        fixture.authority.share(&album(), &bob, role);
    }
    let bearer = fixture.other_bearer(BOB).await;
    (fixture, bearer)
}

/// The delete bundle a writer member's device really produces, continuing the owner's chain.
///
/// **Both identity fields are Bob's**, and that is what `capsule_core` emits: a lifecycle record
/// names the account and device that *signed it*, re-minted per write by
/// `lifecycle::provenance::sign_lifecycle`, never inherited from the chain head. It has to be —
/// `verify_asset` resolves `created_by_device` inside `created_by_user`'s directory (step 6) and
/// verifies `device_sig` under that entry (step 8), so a record naming anyone but its signer
/// cannot verify. The owner's album is protected by `write_sig` at step 10 instead, which is why
/// a member writing under their own name takes nothing from the owner.
///
/// The asset stays the owner's: it is filed under the owner's namespace, it lands on the owner's
/// feed, and the `create` record at the head of the chain still names the owner as creator. Only
/// *this record* is Bob's, because Bob wrote it.
fn bobs_delete(fixture: &Fixture) -> Value {
    let mut body = bundle(
        fixture,
        "delete",
        "bob-deletes",
        Some(&created_head()),
        None,
    );
    body["manifest_envelope"]["created_by_user"] = BOB.into();
    body["manifest_envelope"]["created_by_device"] = bobs_device().to_string().into();
    body
}

#[tokio::test]
async fn a_writer_members_op_is_filed_under_the_owner_and_reaches_the_owners_feed() {
    use capsule_server::membership::MemberRole;

    let (fixture, bob) = with_bob(Some(MemberRole::Writer)).await;
    let owner_bearer = token(&fixture).await;
    let before = feed(&fixture, &owner_bearer).await;
    let body = apply(&fixture, &bob, &bobs_delete(&fixture), StatusCode::OK).await;
    assert_eq!(body["action"], "delete");

    // The owner's feed — the one every member's devices read — advanced with the tombstone.
    let owners = feed(&fixture, &owner_bearer).await;
    assert_ne!(owners, before, "the member's op advanced the owner's feed");
    let entry = &owners["entries"][0];
    assert_eq!(entry["asset_id"], ASSET);
    assert_eq!(entry["change"], "deleted");
    assert_eq!(
        entry["sync_seq"], body["sync_seq"],
        "the feed position is the one the op was answered with"
    );
    // And Bob's own feed does not: the op was not filed under the member.
    let bobs = feed(&fixture, &bob).await;
    assert_eq!(bobs["entries"].as_array().map(Vec::len), Some(0));
}

#[tokio::test]
async fn a_reader_a_former_member_and_a_stranger_cannot_apply_an_op() {
    use capsule_server::membership::MemberRole;

    let (fixture, bob) = with_bob(Some(MemberRole::Reader)).await;
    let reader = apply(
        &fixture,
        &bob,
        &bobs_delete(&fixture),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(reader["code"], "error.upload.album_access_denied");

    let (fixture, bob) = with_bob(Some(MemberRole::Writer)).await;
    fixture
        .authority
        .unshare(&album(), &capsule_server::store::UserId::new(BOB));
    let former = apply(
        &fixture,
        &bob,
        &bobs_delete(&fixture),
        StatusCode::FORBIDDEN,
    )
    .await;

    let (fixture, bob) = with_bob(None).await;
    let owner_bearer = token(&fixture).await;
    let before = feed(&fixture, &owner_bearer).await;
    let stranger = apply(
        &fixture,
        &bob,
        &bobs_delete(&fixture),
        StatusCode::FORBIDDEN,
    )
    .await;

    let (reader, former, stranger) = (
        support::without_request_id(reader),
        support::without_request_id(former),
        support::without_request_id(stranger),
    );
    assert_eq!(reader, former);
    assert_eq!(former, stranger);
    // Nothing reached the owner's feed.
    assert_eq!(feed(&fixture, &owner_bearer).await, before);
}

#[tokio::test]
async fn a_members_op_is_checked_against_the_members_own_directory() {
    use capsule_server::membership::MemberRole;

    let (fixture, bob) = with_bob(Some(MemberRole::Writer)).await;
    let mut body = bobs_delete(&fixture);
    body["manifest_envelope"]["created_by_device"] = device().to_string().into();
    let problem = apply(&fixture, &bob, &body, StatusCode::BAD_REQUEST).await;
    assert_eq!(problem["code"], "error.upload.device_not_authorized");
}

/// A suspension removes uploading and sharing and nothing else: the album's owner and a writer
/// member both keep every lifecycle write, a delete above all, whatever their standing.
#[tokio::test]
async fn a_suspended_account_keeps_every_lifecycle_write() {
    use capsule_server::membership::MemberRole;
    use capsule_server::moderation::{
        ModerationAction, ModerationEvent, ModerationStore as _, Standing,
    };
    use capsule_server::store::UserId;

    async fn suspend(fixture: &Fixture, user: &str) {
        let since = fixture.clock.now();
        fixture
            .moderation
            .apply(
                ModerationEvent {
                    user_id: UserId::new(user),
                    action: ModerationAction::Suspended,
                    asset_id: None,
                    at: since,
                    reason: None,
                },
                Some(Standing::Suspended { since }),
                fixture.attestation_key.as_ref(),
            )
            .await
            .expect("the moderation store applies");
    }

    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;
    suspend(&fixture, user().as_str()).await;
    let mut prior = created_head();
    for (action, seed, metadata) in [
        ("metadata-update", "s1", Some(b"edited".as_slice())),
        ("delete", "s2", None),
        ("trash-restore", "s3", None),
    ] {
        let body = bundle(&fixture, action, seed, Some(&prior), metadata);
        apply(&fixture, &bearer, &body, StatusCode::OK).await;
        prior = manifest_hash(seed);
    }

    let (fixture, bob) = with_bob(Some(MemberRole::Writer)).await;
    suspend(&fixture, BOB).await;
    apply(&fixture, &bob, &bobs_delete(&fixture), StatusCode::OK).await;
}

/// **The owner creates, a writer member deletes, and the write is accepted** — authored by the
/// member, filed under the owner, landing on the owner's feed.
///
/// The case the membership widening exists for, and the one that pins the settled rule after
/// three passes over it. A lifecycle record names its own signer, so the member's delete is
/// authored by the member; the *asset* stays the owner's, which is what the namespace and the
/// feed assert here. The `create` record at the head of the chain is where the creator lives.
///
/// The second arm is the other half of invariant 7: swap in the owner's device — an account Bob
/// cannot publish devices for — and the write is refused, because the device a manifest names
/// must live in the caller's own directory.
#[tokio::test]
async fn a_member_continues_the_owners_chain_under_their_own_authorship() {
    use capsule_server::membership::MemberRole;

    let (fixture, bob) = with_bob(Some(MemberRole::Writer)).await;
    let owner_bearer = token(&fixture).await;
    let before = feed(&fixture, &owner_bearer).await;

    let body = bobs_delete(&fixture);
    assert_eq!(
        body["manifest_envelope"]["created_by_user"],
        Value::from(BOB),
        "the record names the account that signed it"
    );
    assert_ne!(
        body["manifest_envelope"]["created_by_user"],
        Value::from(user().as_str()),
        "which is not the album's owner, and that is the point of the case"
    );

    let applied = apply(&fixture, &bob, &body, StatusCode::OK).await;
    assert_eq!(applied["action"], "delete");

    // The asset is still the owner's: the member's write lands on the owner's feed.
    let owners = feed(&fixture, &owner_bearer).await;
    assert_ne!(owners, before, "the member's op advanced the owner's feed");
    assert_eq!(owners["entries"][0]["asset_id"], ASSET);
    assert_eq!(owners["entries"][0]["change"], "deleted");
    assert_eq!(owners["entries"][0]["sync_seq"], applied["sync_seq"]);

    // Invariant 7's device half: a device the caller has not published is refused.
    let (fixture, bob) = with_bob(Some(MemberRole::Writer)).await;
    let mut owners_device = bobs_delete(&fixture);
    owners_device["manifest_envelope"]["created_by_device"] = device().to_string().into();
    let problem = apply(&fixture, &bob, &owners_device, StatusCode::BAD_REQUEST).await;
    assert_eq!(problem["code"], "error.upload.device_not_authorized");
}

/// **A write may not be attributed to another account.** Invariant 7's account half, and the
/// refusal that opening the surface to every writer member makes necessary: were only the album
/// owner able to reach it, the field could only plausibly be their own.
#[tokio::test]
async fn an_op_attributed_to_another_account_is_refused() {
    use capsule_server::membership::MemberRole;

    let (fixture, bob) = with_bob(Some(MemberRole::Writer)).await;
    let owner_bearer = token(&fixture).await;
    let before = feed(&fixture, &owner_bearer).await;

    // The member attributing their delete to the album's owner.
    let mut forged = bobs_delete(&fixture);
    forged["manifest_envelope"]["created_by_user"] = user().as_str().into();
    let problem = apply(&fixture, &bob, &forged, StatusCode::BAD_REQUEST).await;
    assert_eq!(problem["code"], "error.upload.envelope_mismatch");
    assert_eq!(
        feed(&fixture, &owner_bearer).await,
        before,
        "and nothing was written"
    );

    // The owner attributing theirs to the member: the rule is "the author is the caller", not
    // "the author is the owner".
    let mut theirs = bundle(&fixture, "delete", "d-owner", Some(&created_head()), None);
    theirs["manifest_envelope"]["created_by_user"] = BOB.into();
    let mine = apply(&fixture, &owner_bearer, &theirs, StatusCode::BAD_REQUEST).await;
    assert_eq!(mine["code"], "error.upload.envelope_mismatch");
}

// ===========================================================================================
// The owner ledger (#753)
// ===========================================================================================

/// The kinds of the owner's verified ledger, in order.
async fn ledger_kinds(fixture: &Fixture) -> Vec<&'static str> {
    fixture
        .verified_ledger(&owner())
        .await
        .iter()
        .map(|entry| entry.core.event.kind())
        .collect()
}

/// An op is ledgered before the index applies it, and the sequence number it took after.
#[tokio::test]
async fn an_op_is_ledgered_before_the_index_and_its_sequence_after() {
    use capsule_server::index::DeleteTerms;
    use capsule_server::ledger::LedgerEvent;

    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;

    let applied = apply(
        &fixture,
        &bearer,
        &bundle(&fixture, "delete", "d1", Some(&created_head()), None),
        StatusCode::OK,
    )
    .await;

    let entries = fixture.verified_ledger(&owner()).await;
    let [before, after] = entries.as_slice() else {
        panic!("two lifecycle entries, got {entries:?}");
    };
    let expected = |sync_seq| LedgerEvent::Lifecycle {
        terms: Some(DeleteTerms {
            min_retention_secs: 7 * 24 * 3600,
            ..DeleteTerms::by_owner(&owner())
        }),
        asset_id: ASSET.to_owned(),
        action: "delete".to_owned(),
        manifest_hash: Some(Hash32::from_hex(&manifest_hash("d1")).expect("a digest")),
        sync_seq,
        album_seq: sync_seq,
    };
    assert_eq!(
        before.core.event,
        expected(None),
        "the entry written before the index call cannot know the sequence number"
    );
    assert_eq!(
        after.core.event,
        expected(Some(
            applied["sync_seq"].as_u64().expect("a sequence number")
        )),
        "the entry after it carries the position the op holds"
    );
}

/// A ledger that cannot append refuses the op before the index is touched.
#[tokio::test]
async fn a_ledger_that_cannot_append_refuses_the_op_and_applies_nothing() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;
    let before = feed(&fixture, &bearer).await;
    fixture.ledger.set_unavailable(true);

    let problem = apply(
        &fixture,
        &bearer,
        &bundle(&fixture, "delete", "d1", Some(&created_head()), None),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(problem["code"], "error.upload.unavailable");
    assert_eq!(
        feed(&fixture, &bearer).await,
        before,
        "no change without a ledger entry"
    );

    // And the same manifest applies once the ledger is back: the refusal wrote nothing the
    // retry would trip over.
    fixture.ledger.set_unavailable(false);
    apply(
        &fixture,
        &bearer,
        &bundle(&fixture, "delete", "d1", Some(&created_head()), None),
        StatusCode::OK,
    )
    .await;
    assert_eq!(ledger_kinds(&fixture).await, ["lifecycle", "lifecycle"]);
}

/// An op the index refuses leaves its first entry and no second one.
#[tokio::test]
async fn a_refused_op_leaves_only_the_entry_written_before_the_index() {
    use capsule_server::ledger::LedgerEvent;

    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;

    // Chains onto nothing the asset holds: invariant 17 refuses it inside the index.
    apply(
        &fixture,
        &bearer,
        &bundle(
            &fixture,
            "delete",
            "d1",
            Some(&manifest_hash("elsewhere")),
            None,
        ),
        StatusCode::CONFLICT,
    )
    .await;

    let entries = fixture.verified_ledger(&owner()).await;
    let [only] = entries.as_slice() else {
        panic!("one entry, got {entries:?}");
    };
    assert!(
        matches!(
            &only.core.event,
            LedgerEvent::Lifecycle { sync_seq: None, .. }
        ),
        "the refused op is recorded as attempted, with no sequence number: {only:?}"
    );
}

/// A malformed predecessor or retention floor is the client's `400`, refused before the ledger:
/// an op that never reached the index's checks leaves no entry for a rebuild to replay.
#[tokio::test]
async fn a_malformed_envelope_field_is_refused_before_the_ledger() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;

    let mut bad_prior = bundle(&fixture, "delete", "d1", Some(&created_head()), None);
    bad_prior["manifest_envelope"]["prior_provenance_hash"] = "not a digest".into();
    let mut bad_retention = bundle(&fixture, "delete", "d2", Some(&created_head()), None);
    bad_retention["manifest_envelope"]["retention_until"] = "not an instant".into();

    for body in [bad_prior, bad_retention] {
        let problem = apply(&fixture, &bearer, &body, StatusCode::BAD_REQUEST).await;
        assert_eq!(problem["code"], "error.upload.envelope_mismatch");
    }
    assert!(
        fixture.verified_ledger(&owner()).await.is_empty(),
        "a refusal before the index call ledgers nothing"
    );
}

/// The chain verifies across every producer: a finalization, a directory publish and ops.
#[tokio::test]
async fn the_chain_verifies_after_finalizations_directory_publishes_and_ops() {
    use capsule_core::crypto::keys::{DeviceDirectory, DirectoryCore, HybridSigningKey};

    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    publish(&fixture).await;

    // A finalization: the asset's original, in one chunk.
    let original = vec![b'o'; 4096];
    let session = fixture.open_session(&original, "original", &bearer).await;
    fixture
        .chunk(&session, 0, &original, &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // A device-directory publish.
    let ik = HybridSigningKey::generate();
    let directory: DeviceDirectory = DirectoryCore {
        user_id: uuid::Uuid::parse_str(user().as_str()).expect("the seeded account is a uuid"),
        directory_version: 1,
        updated_at: "2026-01-01T00:00:00Z".to_owned(),
        devices: Vec::new(),
        recovery: None,
        unknown: Default::default(),
    }
    .sign(&ik);
    fixture
        .client
        .post("/v1/auth/devices/directory")
        .header("authorization", &bearer)
        .header(
            "x-capsule-identity-key",
            &BASE64.encode(ik.verifying_key().to_bytes()),
        )
        .body(
            "application/cbor",
            capsule_core::cbor::to_canonical_vec(&directory).expect("a directory serializes"),
        )
        .send()
        .await
        .assert_status(StatusCode::OK);

    // Two ops.
    apply(
        &fixture,
        &bearer,
        &bundle(&fixture, "delete", "d1", Some(&created_head()), None),
        StatusCode::OK,
    )
    .await;
    apply(
        &fixture,
        &bearer,
        &bundle(
            &fixture,
            "trash-restore",
            "r1",
            Some(&manifest_hash("d1")),
            None,
        ),
        StatusCode::OK,
    )
    .await;

    assert_eq!(
        ledger_kinds(&fixture).await,
        [
            "custody",
            "indexed",
            "directory",
            "lifecycle",
            "lifecycle",
            "lifecycle",
            "lifecycle"
        ],
        "one owner, one chain, every producer in the order the server accepted its write"
    );
}

/// A device revoked after the handler read it and before the op reached the index is refused in
/// the index transaction: nothing is applied, and no position is recorded for the op.
#[tokio::test]
async fn a_device_revoked_after_the_check_is_refused_by_the_index() {
    use capsule_server::ledger::OwnerLedger as _;

    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    let asset = publish(&fixture).await;
    let before = fixture.index.read(&asset).await.expect("the index answers");
    let body = bundle(&fixture, "delete", "late", Some(&created_head()), None);

    fixture.authority.revoke_after_next_lookup();
    let refused = apply(&fixture, &bearer, &body, StatusCode::BAD_REQUEST).await;
    assert_eq!(refused["code"], "error.upload.device_not_authorized");

    assert_eq!(
        fixture.index.read(&asset).await.expect("the index answers"),
        before
    );
    let entries = fixture.ledger.scan(&owner()).await.expect("scan").entries;
    let recorded = capsule_server::ledger::replay::lifecycle(&entries);
    assert!(
        recorded.iter().all(|op| op.sync_seq.is_none()),
        "{recorded:?}"
    );
}

/// A member is told their op's position in the album's numbers, first time and on a replay: the
/// owner's count what they publish into albums the member cannot see.
#[tokio::test]
async fn a_member_is_told_an_ops_position_in_the_albums_numbers() {
    use capsule_server::membership::MemberRole;

    let (fixture, bob) = with_bob(Some(MemberRole::Writer)).await;
    let elsewhere = AssetId::new("elsewhere");
    fixture
        .index
        .reserve(PendingAsset {
            created_by: capsule_server::store::UserId::new(owner().as_str()),
            asset_id: elsewhere.clone(),
            owner_id: owner(),
            album_id: second_album(),
            protocol_version: PROTOCOL_VERSION.to_owned(),
            crypto_suite_id: capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            created_at: fixture.clock.now(),
        })
        .await
        .expect("reserve");
    for (role, seed) in [(BlobRole::Provenance, "ep"), (BlobRole::Metadata, "em")] {
        fixture
            .index
            .record_blob(
                &elsewhere,
                BlobRecord {
                    role,
                    address: ContentAddress::parse(&support::checksum(seed.as_bytes()))
                        .expect("an address"),
                    size: 1,
                    manifest_sha256: None,
                    named: None,
                    amk_version: None,
                    finalized_at: fixture.clock.now(),
                },
            )
            .await
            .expect("record");
    }
    let body = bobs_delete(&fixture);
    for replayed in [false, true] {
        let applied = apply(&fixture, &bob, &body, StatusCode::OK).await;
        assert_eq!(applied["sync_seq"], 2, "{applied}");
        assert_eq!(applied["replayed"], replayed);
    }
    let row = fixture
        .index
        .read(&AssetId::new(ASSET))
        .await
        .expect("read")
        .expect("the row exists");
    assert_eq!(row.sync_seq, Some(3));
}

// ===========================================================================================
// Checkpoints (#1479)
// ===========================================================================================

/// A signed record for a metadata update of [`ASSET`] chaining onto `prior` (a create for `None`),
/// and the op that carries it. `releases` makes it a checkpoint over those records.
fn signed_update(
    fixture: &Fixture,
    prior: Option<&[u8]>,
    releases: Option<&[&[u8]]>,
    key: impl Fn(uuid::Uuid) -> capsule_core::crypto::keys::HybridSigningKey,
) -> (Value, Vec<u8>) {
    use capsule_core::crypto::provenance::{Checkpoint, ProvenanceRecord};

    let metadata = b"edited metadata";
    let action = if prior.is_some() {
        "metadata-update"
    } else {
        "create"
    };
    let mut body = bundle(
        fixture,
        action,
        "unused",
        prior.map(support::checksum).as_deref(),
        Some(metadata),
    );
    let ciphertext = body["manifest_envelope"]["ciphertext_hash"].clone();
    body["manifest_envelope"]["original_blob_hash"] = ciphertext;
    let mut record = support::signed_provenance_by(&body, &key);
    if let Some(chain) = releases {
        let mut core = ProvenanceRecord::decode(&record)
            .expect("a record")
            .manifest
            .core;
        core.checkpoint = Some(Checkpoint {
            after: hash_bytes(chain[0]),
            replaced: chain[1..].iter().map(|record| hash_bytes(record)).collect(),
        });
        let prior = core.prior_provenance_hash;
        let key = key(device());
        let signed = core.sign(&key, &key).expect("a software key signs");
        record = capsule_core::cbor::to_canonical_vec(&ProvenanceRecord::new(
            ASSET.parse().expect("a uuid"),
            signed,
            prior,
        ))
        .expect("a record encodes");
    }
    body["manifest_envelope"]
        .as_object_mut()
        .expect("an object")
        .remove("original_blob_hash");
    body["manifest_cbor"] = BASE64.encode(&record).into();
    (body, record)
}

async fn chain_of(fixture: &Fixture) -> Vec<ContentAddress> {
    let row = fixture
        .index
        .read(&AssetId::new(ASSET))
        .await
        .expect("read")
        .expect("a row");
    let head = row.address_for(BlobRole::Provenance).cloned();
    row.superseded.into_iter().chain(head).collect()
}

/// A checkpoint is the one op whose signature the server checks: the owner's own releases the
/// records it stands for, and one that is forged, or that names a record which is kept, writes
/// nothing at all.
#[tokio::test]
async fn a_checkpoint_releases_records_only_on_the_owners_signature() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    let (_, create) = signed_update(&fixture, None, None, support::device_key);
    publish_with(&fixture, &create).await;
    let (body, first) = signed_update(&fixture, Some(&create), None, support::device_key);
    apply(&fixture, &bearer, &body, StatusCode::OK).await;
    fixture.clock.advance(jiff::SignedDuration::from_secs(1));
    let (body, second) = signed_update(&fixture, Some(&first), None, support::device_key);
    apply(&fixture, &bearer, &body, StatusCode::OK).await;
    let held = chain_of(&fixture).await;
    assert_eq!(held.len(), 3);
    let ledgered = ledger_kinds(&fixture).await.len();

    let whole: [&[u8]; 3] = [&create, &first, &second];
    let forged = |_| capsule_core::crypto::keys::HybridSigningKey::from_seed64(&[0x77; 64]);
    let (body, _) = signed_update(&fixture, Some(&second), Some(&whole), forged);
    let problem = apply(&fixture, &bearer, &body, StatusCode::BAD_REQUEST).await;
    assert_eq!(problem["code"], "error.upload.envelope_mismatch");
    assert!(problem.to_string().contains("does not verify"), "{problem}");

    // After an edit, which is itself one a later checkpoint may replace.
    let (body, _) = signed_update(
        &fixture,
        Some(&second),
        Some(&whole[1..]),
        support::device_key,
    );
    let problem = apply(&fixture, &bearer, &body, StatusCode::BAD_REQUEST).await;
    assert_eq!(problem["code"], "error.upload.envelope_mismatch");

    // One that leaves out a record held here would hide it from the next device.
    let gap = [whole[0], whole[2]];
    let (body, _) = signed_update(&fixture, Some(&second), Some(&gap), support::device_key);
    let problem = apply(&fixture, &bearer, &body, StatusCode::CONFLICT).await;
    assert_eq!(problem["code"], "error.upload.stale_revival");
    assert_eq!(chain_of(&fixture).await, held);
    let after = ledger_kinds(&fixture).await.len();
    assert_eq!(after, ledgered, "a rebuild never sees one judged stale");

    let (body, checkpoint) =
        signed_update(&fixture, Some(&second), Some(&whole), support::device_key);
    let applied = apply(&fixture, &bearer, &body, StatusCode::OK).await;
    assert_eq!(applied["action"], "metadata-update");
    let address = ContentAddress::parse(&support::checksum(&checkpoint)).expect("an address");
    assert_eq!(chain_of(&fixture).await, [held[0].clone(), address]);
    let again = apply(&fixture, &bearer, &body, StatusCode::OK).await;
    assert_eq!(again["replayed"], true);
    assert_eq!(again["sync_seq"], applied["sync_seq"]);
}

/// The owner's device already has its checkpoint in its chain. A record this server lost does not
/// refuse it, or no later edit of that photo could ever be sent: the rest is released, the lost one
/// stays named, and the next edit is taken.
#[tokio::test]
async fn a_checkpoint_over_a_lost_record_is_taken_and_edits_go_on() {
    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    let (_, create) = signed_update(&fixture, None, None, support::device_key);
    publish_with(&fixture, &create).await;
    let (body, first) = signed_update(&fixture, Some(&create), None, support::device_key);
    apply(&fixture, &bearer, &body, StatusCode::OK).await;
    fixture.clock.advance(jiff::SignedDuration::from_secs(1));
    let (body, second) = signed_update(&fixture, Some(&first), None, support::device_key);
    apply(&fixture, &bearer, &body, StatusCode::OK).await;
    let held = chain_of(&fixture).await;
    fixture.blobs.remove(&held[1]).await.expect("lost");

    let (body, checkpoint) = signed_update(
        &fixture,
        Some(&second),
        Some(&[&create, &first, &second]),
        support::device_key,
    );
    apply(&fixture, &bearer, &body, StatusCode::OK).await;
    let address = ContentAddress::parse(&support::checksum(&checkpoint)).expect("an address");
    assert_eq!(
        chain_of(&fixture).await,
        [held[0].clone(), held[1].clone(), address]
    );

    let (body, _) = signed_update(&fixture, Some(&checkpoint), None, support::device_key);
    apply(&fixture, &bearer, &body, StatusCode::OK).await;
}

/// After an account ended its owner still deletes and restores, from a device that was in force, and
/// nothing else is written: not another op, not one that brings bytes, not a member's delete.
#[tokio::test]
async fn only_the_owners_delete_and_restore_go_on_after_the_account_ended() {
    use capsule_server::membership::MemberRole;

    let fixture = Fixture::working();
    let bearer = token(&fixture).await;
    let asset = publish(&fixture).await;
    fixture.authority.end_account(&user());

    let blob: &[u8] = b"a metadata blob";
    for (action, seed, metadata) in [
        ("metadata-update", "m1", Some(blob)),
        ("trash-restore", "r0", Some(blob)),
        ("delete", "d0", Some(blob)),
    ] {
        let body = bundle(&fixture, action, seed, Some(&created_head()), metadata);
        let refused = apply(&fixture, &bearer, &body, StatusCode::BAD_REQUEST).await;
        assert_eq!(
            refused["code"], "error.upload.device_not_authorized",
            "{action}"
        );
    }
    let body = bundle(&fixture, "delete", "d1", Some(&created_head()), None);
    fixture.authority.revoke_device(&user(), device());
    apply(&fixture, &bearer, &body, StatusCode::BAD_REQUEST).await;
    fixture.authority.add_device(&user(), device());
    let applied = apply(&fixture, &bearer, &body, StatusCode::OK).await;
    assert_eq!(applied["replayed"], false);
    let row = fixture.index.read(&asset).await.expect("the index answers");
    assert_eq!(
        row.expect("indexed").state,
        capsule_server::index::AssetState::Tombstoned
    );

    // Whoever signed that delete, the owner takes it back.
    let prior = manifest_hash("d1");
    let body = bundle(&fixture, "trash-restore", "r1", Some(&prior), None);
    fixture.authority.revoke_device(&user(), device());
    apply(&fixture, &bearer, &body, StatusCode::BAD_REQUEST).await;
    fixture.authority.add_device(&user(), device());
    apply(&fixture, &bearer, &body, StatusCode::OK).await;
    let row = fixture.index.read(&asset).await.expect("the index answers");
    assert_eq!(
        row.expect("indexed").state,
        capsule_server::index::AssetState::Visible
    );

    let (fixture, bob) = with_bob(Some(MemberRole::Writer)).await;
    fixture
        .authority
        .end_account(&capsule_server::store::UserId::new(BOB));
    let refused = apply(
        &fixture,
        &bob,
        &bobs_delete(&fixture),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(refused["code"], "error.upload.device_not_authorized");
}

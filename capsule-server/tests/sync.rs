//! `GET /v1/sync` — the key-free sync feed, end to end.
//!
//! Every case drives the built service in-process. What is asserted against the *index* is
//! asserted against the store the server actually read, never against a second reading of the
//! response body — a response can say anything.

mod support;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::hash::Hash32;
use capsule_server::blob::{BlobStore, ContentAddress};
use capsule_server::index::{
    AssetIndex, BlobRecord, LifecycleOp, OpAction, OpBlob, OpOutcome, PendingAsset, PurgeOutcome,
};
use capsule_server::membership::{MemberRole, MembershipStore as _, RosterRecord};
use capsule_server::store::{AlbumId, AssetId, BlobRole, OwnerId, UserId};
use capsule_server::sync::{CURSOR_KEY_LEN, CursorCodec, CursorScope};
use jiff::Timestamp;
use kynos::http::StatusCode;
use serde_json::Value;
use support::{CURSOR_KEY, Fixture, PROTOCOL_VERSION, album, owner, second_album};

/// The bytes a manifest for `asset` is made of.
///
/// Distinct per asset so "the feed served *this* asset's manifest" is checkable, and not valid
/// CBOR on purpose: this surface is contractually forbidden from parsing it, so a test that fed
/// it something parseable would be testing less.
fn manifest_bytes(asset: &str) -> Vec<u8> {
    format!("signed-manifest-for-{asset}").into_bytes()
}

/// Put `bytes` in the blob store at their own address and return it.
async fn store_blob(fixture: &Fixture, bytes: &[u8]) -> ContentAddress {
    let address = ContentAddress::parse(&support::checksum(bytes)).expect("a content address");
    fixture
        .blobs
        .put(&address, bytes)
        .await
        .expect("the in-memory store accepts");
    address
}

/// Publish `asset` into the fixture's index with a real provenance blob behind it.
///
/// Returns the asset id and the sequence number publication minted.
async fn publish(fixture: &Fixture, asset: &str) -> (AssetId, u64) {
    let id = AssetId::new(asset);
    fixture
        .index
        .reserve(PendingAsset {
            created_by: capsule_server::store::UserId::new(owner().as_str()),
            asset_id: id.clone(),
            owner_id: owner(),
            album_id: album(),
            protocol_version: PROTOCOL_VERSION.to_owned(),
            crypto_suite_id: 1,
            created_at: Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index reserves");

    let provenance = store_blob(fixture, &manifest_bytes(asset)).await;
    record(fixture, &id, BlobRole::Provenance, &provenance, 0).await;

    let metadata = store_blob(fixture, format!("metadata-{asset}").as_bytes()).await;
    let seq = record(fixture, &id, BlobRole::Metadata, &metadata, 0)
        .await
        .expect("landing the index tier publishes the asset");
    (id, seq)
}

/// Record one finalized blob, returning the sequence number it minted.
async fn record(
    fixture: &Fixture,
    asset: &AssetId,
    role: BlobRole,
    address: &ContentAddress,
    size: u64,
) -> Option<u64> {
    match fixture
        .index
        .record_blob(
            asset,
            BlobRecord {
                role,
                address: address.clone(),
                size,
                manifest_sha256: None,
                named: None,
                amk_version: None,
                finalized_at: Timestamp::UNIX_EPOCH,
            },
        )
        .await
        .expect("the index records")
    {
        capsule_server::index::BlobOutcome::Recorded { minted, .. } => minted,
        other => panic!("recording a {role:?} blob answered {other:?}"),
    }
}

/// Ask for a page, asserting the status.
async fn page(fixture: &Fixture, bearer: &str, query: &str, expect: StatusCode) -> Value {
    let path = if query.is_empty() {
        "/v1/sync".to_owned()
    } else {
        format!("/v1/sync?{query}")
    };
    fixture
        .client
        .get(&path)
        .header("authorization", bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(expect)
        .json()
}

/// The bearer for the fixture's seeded account.
async fn bearer(fixture: &Fixture) -> String {
    format!("Bearer {}", fixture.login().await.access_token)
}

// ===========================================================================================

/// A client with no cursor gets everything, in order, with a cursor that resumes.
#[tokio::test]
async fn a_first_sync_returns_the_whole_library_in_sequence_order() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let mut published = Vec::new();
    for n in 0..3 {
        published.push(publish(&fixture, &format!("asset-{n}")).await);
    }

    let body = page(&fixture, &bearer, "", StatusCode::OK).await;
    let entries = body["entries"].as_array().expect("a page of entries");
    assert_eq!(entries.len(), 3);
    for (entry, (asset, seq)) in entries.iter().zip(&published) {
        assert_eq!(entry["asset_id"], asset.as_str());
        assert_eq!(entry["sync_seq"], *seq);
        assert_eq!(
            entry["change"], "created",
            "a client that has never looked has never seen any of these"
        );
        assert_eq!(entry["album_id"], album().as_str());
        assert_eq!(entry["protocol_version"], PROTOCOL_VERSION);
    }
    assert_eq!(
        body["has_more"], false,
        "the whole library fit in one page and the client should not poll again"
    );

    // The cursor resumes exactly where the page ended.
    let cursor = body["next_cursor"].as_str().expect("every page has one");
    let resumed = page(
        &fixture,
        &bearer,
        &format!("cursor={cursor}"),
        StatusCode::OK,
    )
    .await;
    assert!(
        resumed["entries"].as_array().expect("an array").is_empty(),
        "resuming from the end of a page returned entries the client already has"
    );
}

/// The manifest a client verifies is the manifest a client uploaded.
///
/// The defect this replaces was not "the bytes were slightly different" — the retired feed
/// re-serialized the server's envelope *projection*, which carries neither `device_sig` nor
/// `write_sig`, so `verify_asset` had nothing to check. Byte equality is the only assertion
/// that distinguishes "served the blob" from "rebuilt something similar".
#[tokio::test]
async fn the_feed_serves_the_uploaded_manifest_byte_for_byte() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    publish(&fixture, "verbatim").await;

    let body = page(&fixture, &bearer, "", StatusCode::OK).await;
    let served = body["entries"][0]["manifest_cbor"]
        .as_str()
        .expect("a published asset carries its manifest");
    let decoded = BASE64.decode(served).expect("the feed emits base64");

    assert_eq!(
        decoded,
        manifest_bytes("verbatim"),
        "the feed did not serve the bytes the provenance blob holds"
    );
}

/// A derivative's signed manifest rides its entry inline and verbatim (#556), never in the blob
/// list, and a tombstone carries none.
#[tokio::test]
async fn the_feed_inlines_each_derivative_manifest_byte_for_byte() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let (asset, _) = publish(&fixture, "derived").await;

    let thumbnail = b"signed-derivative-manifest-thumbnail".to_vec();
    let preview = b"signed-derivative-manifest-preview".to_vec();
    let mut held = Vec::new();
    for bytes in [&thumbnail, &preview] {
        let address = store_blob(&fixture, bytes).await;
        record(&fixture, &asset, BlobRole::DerivativeManifest, &address, 0).await;
        held.push((address, bytes.clone()));
    }
    // A manifest the index names and the store cannot produce is left out, not a failed page.
    let missing = ContentAddress::parse(&support::checksum(b"never stored")).expect("an address");
    record(&fixture, &asset, BlobRole::DerivativeManifest, &missing, 0).await;

    let body = page(&fixture, &bearer, "", StatusCode::OK).await;
    let entry = body["entries"]
        .as_array()
        .expect("an array")
        .last()
        .expect("the asset is in the feed");
    let served: Vec<Vec<u8>> = entry["derivative_manifests"]
        .as_array()
        .expect("the entry carries its derivative manifests")
        .iter()
        .map(|encoded| {
            BASE64
                .decode(encoded.as_str().expect("base64 text"))
                .expect("the feed emits base64")
        })
        .collect();
    held.sort_by(|a, b| a.0.cmp(&b.0));
    let expected: Vec<Vec<u8>> = held.into_iter().map(|(_, bytes)| bytes).collect();
    assert_eq!(
        served, expected,
        "the feed serves every stored manifest's exact bytes, in address order"
    );
    assert!(
        entry["blobs"]
            .as_array()
            .expect("an array")
            .iter()
            .all(|blob| blob["role"] != "derivative_manifest"),
        "a client that predates the role must never meet it in the blob list"
    );

    fixture
        .index
        .tombstone(&asset, Timestamp::UNIX_EPOCH)
        .await
        .expect("the index tombstones");
    let body = page(&fixture, &bearer, "", StatusCode::OK).await;
    let entry = &body["entries"][0];
    assert_eq!(entry["change"], "deleted");
    assert!(
        entry["derivative_manifests"]
            .as_array()
            .expect("an array")
            .is_empty(),
        "a tombstone hands back no manifest for an asset that is gone"
    );
}

/// An asset whose original has not landed is `awaiting-original`, and the flip reaches the feed.
#[tokio::test]
async fn original_held_flips_when_the_original_lands() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let (asset, published) = publish(&fixture, "staged").await;

    let body = page(&fixture, &bearer, "", StatusCode::OK).await;
    assert_eq!(
        body["entries"][0]["original_held"], false,
        "an asset published from its index tier alone is awaiting-original"
    );
    assert!(
        body["entries"][0]["blobs"]
            .as_array()
            .expect("an array")
            .is_empty(),
        "no original and no derivative have landed, so the blob list is empty"
    );

    let original = store_blob(&fixture, b"ciphertext-original").await;
    record(&fixture, &asset, BlobRole::Original, &original, 4096).await;

    let after = page(
        &fixture,
        &bearer,
        &format!("cursor={}", body["next_cursor"].as_str().expect("a cursor")),
        StatusCode::OK,
    )
    .await;
    let entry = &after["entries"][0];
    assert_eq!(entry["original_held"], true);
    assert_eq!(
        entry["change"], "updated",
        "the client had already seen this asset created"
    );
    assert!(
        entry["sync_seq"].as_u64().expect("a number") > published,
        "the flip must advance the sequence or no client learns about it"
    );
    assert_eq!(entry["blobs"][0]["role"], "original");
    assert_eq!(entry["blobs"][0]["hash"], original.as_str());
    assert_eq!(entry["blobs"][0]["size"], 4096);
}

/// Move `asset` to trash with a signed delete whose bytes are `delete_manifest`, its retention
/// floor at `retention_until`.
async fn delete(
    fixture: &Fixture,
    asset: &AssetId,
    delete_manifest: &[u8],
    retention_until: Timestamp,
) {
    let provenance = store_blob(fixture, delete_manifest).await;
    let chain_head = fixture
        .index
        .read(asset)
        .await
        .expect("the index reads")
        .expect("the row exists")
        .chain_head;
    let outcome = fixture
        .index
        .apply_op(LifecycleOp {
            terms: capsule_server::index::DeleteTerms::by_owner(&owner()),
            asset_id: asset.clone(),
            owner_id: owner(),
            album_id: album(),
            action: OpAction::Delete,
            manifest_hash: Hash32::from_bytes([0xde; 32]),
            prior_provenance_hash: chain_head,
            amk_version: 1,
            provenance: OpBlob {
                address: provenance,
                size: delete_manifest.len() as u64,
            },
            metadata: None,
            original: None,
            releases: None,
            retention_until: Some(retention_until),
            at: Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index applies");
    assert!(
        matches!(outcome, OpOutcome::Applied { .. }),
        "the delete applies: {outcome:?}"
    );
}

/// A tombstone carries its signed delete record and names exactly the blobs a restore needs
/// (#1192): the record tells a client the retention window, and a device that first sees the
/// asset at its delete adopts it from its live metadata blob and its original, which the serving
/// path hands its readers until that window closes. No derivative and no derivative manifest:
/// the restore's own entry names them again.
#[tokio::test]
async fn a_tombstone_carries_its_delete_record_and_names_what_a_restore_needs() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let (asset, _) = publish(&fixture, "doomed").await;
    let original = store_blob(&fixture, b"original-of-doomed").await;
    record(&fixture, &asset, BlobRole::Original, &original, 18).await;
    let derivative = store_blob(&fixture, b"thumbnail-of-doomed").await;
    record(&fixture, &asset, BlobRole::Derivative, &derivative, 19).await;
    let derivative_manifest = store_blob(&fixture, b"derivative-manifest-of-doomed").await;
    record(
        &fixture,
        &asset,
        BlobRole::DerivativeManifest,
        &derivative_manifest,
        29,
    )
    .await;
    let metadata = store_blob(&fixture, b"metadata-doomed").await;
    let record = b"signed-delete-for-doomed";
    delete(
        &fixture,
        &asset,
        record,
        Timestamp::from_second(60).expect("an instant"),
    )
    .await;

    let body = page(&fixture, &bearer, "", StatusCode::OK).await;
    let entry = &body["entries"][0];
    assert_eq!(entry["change"], "deleted");
    assert_eq!(
        entry["manifest_cbor"],
        BASE64.encode(record),
        "a tombstone serves its delete record byte for byte, so a client can read its window"
    );
    assert_eq!(
        entry["metadata_blob"],
        metadata.as_str(),
        "the live metadata blob, which the adopting device opens the sidecar from"
    );
    assert_eq!(
        entry["blobs"],
        serde_json::json!([{ "role": "original", "hash": original.as_str(), "size": 18 }]),
        "the original alone: derivatives are not what a restore needs"
    );
    assert_eq!(entry["original_held"], true);
    assert_eq!(entry["derivative_manifests"], serde_json::json!([]));
    assert_eq!(
        entry["purged"], false,
        "an asset in trash is still restorable, so its tombstone is no purge"
    );
}

/// A purge drops the delete record with the rest of the asset's references, so the entry of a
/// purged asset carries no manifest, and says it is purged: the positive evidence a device that
/// first syncs after the purge records its tombstone on (#885).
#[tokio::test]
async fn a_purged_tombstone_carries_no_manifest_and_the_purge_signal() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let (asset, _) = publish(&fixture, "purged").await;
    let until = Timestamp::from_second(60).expect("an instant");
    delete(&fixture, &asset, b"signed-delete-for-purged", until).await;
    let outcome = fixture
        .index
        .purge(&asset, until)
        .await
        .expect("the index purges");
    assert!(
        matches!(outcome, PurgeOutcome::Purged(_)),
        "the window has closed: {outcome:?}"
    );

    let body = page(&fixture, &bearer, "", StatusCode::OK).await;
    let entry = &body["entries"][0];
    assert_eq!(entry["change"], "deleted");
    assert!(
        entry["manifest_cbor"].is_null(),
        "the purge dropped the provenance blob, and the feed must not invent one"
    );
    assert_eq!(
        entry["purged"], true,
        "a purged asset's tombstone carries the signal a client records its tombstone on"
    );
    assert!(
        entry["metadata_blob"].is_null(),
        "a purge dropped the reference, so the entry names no blob to fetch"
    );
    assert_eq!(entry["blobs"], serde_json::json!([]));
    assert_eq!(entry["original_held"], false);
}

/// Apply one lifecycle op to `asset`, chaining onto its head, with `manifest` as its provenance
/// blob and `original` as the replaced original when it carries one.
async fn apply(
    fixture: &Fixture,
    asset: &AssetId,
    action: OpAction,
    manifest: &[u8],
    original: Option<&[u8]>,
) {
    let provenance = OpBlob {
        address: store_blob(fixture, manifest).await,
        size: manifest.len() as u64,
    };
    let original = match original {
        Some(bytes) => Some(OpBlob {
            address: store_blob(fixture, bytes).await,
            size: bytes.len() as u64,
        }),
        None => None,
    };
    let chain_head = fixture
        .index
        .read(asset)
        .await
        .expect("the index reads")
        .expect("the row exists")
        .chain_head;
    let outcome = fixture
        .index
        .apply_op(LifecycleOp {
            terms: capsule_server::index::DeleteTerms::by_owner(&owner()),
            asset_id: asset.clone(),
            owner_id: owner(),
            album_id: album(),
            action,
            manifest_hash: capsule_core::crypto::hash::hash_bytes(manifest),
            prior_provenance_hash: chain_head,
            amk_version: 1,
            provenance,
            metadata: None,
            original,
            releases: None,
            retention_until: None,
            at: Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index applies");
    assert!(
        matches!(outcome, OpOutcome::Applied { .. }),
        "the {action:?} applies: {outcome:?}"
    );
}

/// The served blobs of the only entry on a fresh page, asserting none is listed at size 0.
async fn served_blobs(fixture: &Fixture, bearer: &str, after: &str) -> Vec<Value> {
    let body = page(fixture, bearer, "", StatusCode::OK).await;
    let blobs = body["entries"][0]["blobs"]
        .as_array()
        .expect("an array")
        .clone();
    assert!(!blobs.is_empty(), "after {after} the entry lists its blobs");
    for blob in &blobs {
        assert!(
            blob["size"].as_u64().expect("a size") > 0,
            "after {after} the feed served a blob at size 0, which a client budgets as free \
             and a federation puller refuses under invariant 4: {blob}"
        );
    }
    blobs
}

/// No served blob is listed at size 0 after a `derivative-add` or a `replace` (#1128).
#[tokio::test]
async fn a_lifecycle_op_never_serves_a_blob_at_size_zero() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let (asset, _) = publish(&fixture, "sized").await;
    let original = store_blob(&fixture, b"ciphertext-original-sized").await;
    record(&fixture, &asset, BlobRole::Original, &original, 25).await;
    let thumbnail = b"ciphertext-thumbnail-sized";
    let derivative = store_blob(&fixture, thumbnail).await;
    record(
        &fixture,
        &asset,
        BlobRole::Derivative,
        &derivative,
        thumbnail.len() as u64,
    )
    .await;

    apply(
        &fixture,
        &asset,
        OpAction::Derivative,
        b"signed-derivative-add-for-sized",
        None,
    )
    .await;
    served_blobs(&fixture, &bearer, "a derivative-add").await;

    let replaced = b"ciphertext-replaced-original-sized, longer than the first";
    apply(
        &fixture,
        &asset,
        OpAction::Replace,
        b"signed-replace-for-sized",
        Some(replaced),
    )
    .await;
    let blobs = served_blobs(&fixture, &bearer, "a replace").await;
    let original = blobs
        .iter()
        .find(|blob| blob["role"] == "original")
        .expect("the replaced original is served");
    assert_eq!(
        original["hash"],
        support::checksum(replaced),
        "the feed serves the replaced original"
    );
    assert_eq!(
        original["size"],
        replaced.len() as u64,
        "at the size the replace measured"
    );
}

/// Paging sees every entry exactly once, at any page size.
#[tokio::test]
async fn paging_resumes_without_gaps_or_repeats() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let mut expected = Vec::new();
    for n in 0..5 {
        expected.push(publish(&fixture, &format!("paged-{n}")).await.0);
    }

    let mut seen = Vec::new();
    let mut cursor = String::new();
    loop {
        let query = if cursor.is_empty() {
            "page_size=2".to_owned()
        } else {
            format!("cursor={cursor}&page_size=2")
        };
        let body = page(&fixture, &bearer, &query, StatusCode::OK).await;
        let entries = body["entries"].as_array().expect("an array").clone();
        cursor = body["next_cursor"].as_str().expect("a cursor").to_owned();
        if entries.is_empty() {
            assert_eq!(
                body["has_more"], false,
                "an empty page must not tell the client to keep asking"
            );
            break;
        }
        assert!(entries.len() <= 2, "the page size was not honoured");
        for entry in entries {
            seen.push(entry["asset_id"].as_str().expect("an asset id").to_owned());
        }
    }

    let expected: Vec<String> = expected
        .iter()
        .map(std::string::ToString::to_string)
        .collect();
    assert_eq!(seen, expected);
}

/// The same cursor twice is the same page: a cursor names a position, it does not consume one.
#[tokio::test]
async fn the_feed_is_idempotent_for_one_cursor() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    publish(&fixture, "stable").await;

    let first = page(&fixture, &bearer, "", StatusCode::OK).await;
    let second = page(&fixture, &bearer, "", StatusCode::OK).await;
    assert_eq!(
        first, second,
        "a retried sync returned something different, so a lost response is not harmless"
    );
}

/// A page size past the ceiling is clamped, not refused.
#[tokio::test]
async fn an_outsized_page_request_is_clamped() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    publish(&fixture, "clamped").await;

    for query in ["page_size=0", "page_size=4294967295"] {
        let body = page(&fixture, &bearer, query, StatusCode::OK).await;
        assert_eq!(
            body["entries"].as_array().expect("an array").len(),
            1,
            "{query} should have been clamped into range, not refused"
        );
    }
}

/// The feed is scoped to the caller's own library.
#[tokio::test]
async fn the_feed_shows_only_the_callers_own_library() {
    let fixture = Fixture::working();
    publish(&fixture, "mine").await;

    let stranger = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000ff")
        .await;
    let body = page(&fixture, &stranger, "", StatusCode::OK).await;
    assert!(
        body["entries"].as_array().expect("an array").is_empty(),
        "another account's feed served this library's assets"
    );
    assert_eq!(body["has_more"], false);
}

/// A forged or mutated cursor is refused with the code the client switches on.
#[tokio::test]
async fn a_forged_cursor_is_refused_with_its_code() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    publish(&fixture, "guarded").await;

    for cursor in [
        "not-a-cursor",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    ] {
        let body = page(
            &fixture,
            &bearer,
            &format!("cursor={cursor}"),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(
            body["code"], "error.sync.cursor_invalid",
            "the client switches on the code, not on the status"
        );
    }
}

/// A validly-MAC'd cursor issued to another owner does not authenticate here.
///
/// The retired MAC covered only the position, so this cursor would have been accepted. It
/// matters because sequence numbers are minted per owner: position 500 is a different
/// point in every library, so a foreign cursor is a way to skip your own unseen entries.
#[tokio::test]
async fn another_owners_cursor_is_refused_even_under_the_right_key() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    publish(&fixture, "bound").await;

    let codec = CursorCodec::new(&CURSOR_KEY);
    let foreign = codec.encode(
        &CursorScope::feed(&capsule_server::store::OwnerId::new(
            "01937b7c-0000-7000-8000-0000000000ff",
        )),
        0,
        0,
    );

    let body = page(
        &fixture,
        &bearer,
        &format!("cursor={foreign}"),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(body["code"], "error.sync.cursor_invalid");
}

/// A cursor from a server holding a different key does not authenticate.
#[tokio::test]
async fn another_servers_cursor_is_refused() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    publish(&fixture, "keyed").await;

    let elsewhere =
        CursorCodec::new(&[0x11; CURSOR_KEY_LEN]).encode(&CursorScope::feed(&owner()), 0, 0);
    let body = page(
        &fixture,
        &bearer,
        &format!("cursor={elsewhere}"),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(body["code"], "error.sync.cursor_invalid");
}

/// A cursor from before a rebuild moved the owner's sync epoch is refused with its own code, and
/// an empty cursor resyncs from zero in the new epoch (#697).
///
/// The old cursor is authentic, so `cursor_invalid` would be the wrong answer: the client's
/// recovery differs (it drops its high-water marks as well), and only a distinct code lets it.
#[tokio::test]
async fn a_cursor_from_before_an_epoch_bump_is_stale_and_an_empty_cursor_resyncs() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    publish(&fixture, "before-rebuild").await;

    let first = page(&fixture, &bearer, "", StatusCode::OK).await;
    let old = first["next_cursor"].as_str().expect("a cursor").to_owned();

    let epoch = fixture
        .index
        .bump_sync_epoch(&owner())
        .await
        .expect("the index bumps");
    assert_eq!(epoch, 1);

    let body = page(
        &fixture,
        &bearer,
        &format!("cursor={old}"),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(body["code"], "error.sync.cursor_stale");

    // From zero, in the new epoch: the whole library again, and a cursor that resumes.
    let again = page(&fixture, &bearer, "", StatusCode::OK).await;
    assert_eq!(again["entries"].as_array().expect("an array").len(), 1);
    let resumed = again["next_cursor"].as_str().expect("a cursor");
    let next = page(
        &fixture,
        &bearer,
        &format!("cursor={resumed}"),
        StatusCode::OK,
    )
    .await;
    assert_eq!(next["entries"].as_array().expect("an array").len(), 0);
}

/// A cursor naming an epoch the owner has not reached was never minted here: invalid, not stale.
#[tokio::test]
async fn a_cursor_from_an_epoch_not_yet_reached_is_invalid() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    publish(&fixture, "future-epoch").await;

    let ahead = CursorCodec::new(&CURSOR_KEY).encode(&CursorScope::feed(&owner()), 5, 1);
    let body = page(
        &fixture,
        &bearer,
        &format!("cursor={ahead}"),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(body["code"], "error.sync.cursor_invalid");
}

/// An index that cannot answer is a coded `500`, not a silent empty page.
///
/// The distinction matters to a client: an empty page means "you are caught up" and advances
/// nothing, while a `500` means "ask again". The retired feed had no code here at all.
#[tokio::test]
async fn an_unreachable_index_is_a_coded_failure_not_an_empty_page() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    publish(&fixture, "unreachable").await;

    fixture.index.set_unavailable(true);
    let body = page(&fixture, &bearer, "", StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(body["code"], "error.sync.unavailable");
    fixture.index.set_unavailable(false);

    let recovered = page(&fixture, &bearer, "", StatusCode::OK).await;
    assert_eq!(recovered["entries"].as_array().expect("an array").len(), 1);
}

/// A manifest the store cannot produce costs the entry its manifest, not the client its page.
///
/// Every way this fails is the *server's* inconsistency. Failing the whole page would make one
/// storage fault look like an outage, and would hide the assets the client can still act on.
#[tokio::test]
async fn a_missing_provenance_blob_still_yields_an_entry() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;

    let id = AssetId::new("dangling");
    fixture
        .index
        .reserve(PendingAsset {
            created_by: capsule_server::store::UserId::new(owner().as_str()),
            asset_id: id.clone(),
            owner_id: owner(),
            album_id: album(),
            protocol_version: PROTOCOL_VERSION.to_owned(),
            crypto_suite_id: 1,
            created_at: Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index reserves");
    // Recorded against the index but never put in the store: the shape a half-completed GC or
    // a restored database leaves behind.
    let absent = ContentAddress::parse(&support::checksum(b"never-stored")).expect("an address");
    record(&fixture, &id, BlobRole::Provenance, &absent, 0).await;
    let metadata = store_blob(&fixture, b"metadata-dangling").await;
    record(&fixture, &id, BlobRole::Metadata, &metadata, 0).await;

    let body = page(&fixture, &bearer, "", StatusCode::OK).await;
    let entry = &body["entries"][0];
    assert_eq!(entry["asset_id"], "dangling");
    assert!(
        entry["manifest_cbor"].is_null(),
        "there is no manifest to serve and the feed must not invent one"
    );
    assert_eq!(
        entry["purged"], false,
        "a manifest the store cannot produce is no purge"
    );
    assert_eq!(
        entry["metadata_blob"],
        metadata.as_str(),
        "the rest of the entry is still true and still useful"
    );
}

/// An unauthenticated request never reaches the feed.
#[tokio::test]
async fn the_feed_requires_a_credential() {
    let fixture = Fixture::working();
    publish(&fixture, "private").await;

    fixture
        .client
        .get("/v1/sync")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
}

/// An upload through the real surface becomes a feed entry — E2E case 3's server half.
///
/// Every other case in this file reaches the index directly, which proves the feed reads what
/// the index holds and nothing about whether an *upload* ever puts anything there. This is the
/// case that fails if the two modules are wired to different stores, or if creation mints a
/// fresh asset id per session instead of taking the manifest's.
#[tokio::test]
async fn an_upload_through_the_surface_becomes_a_feed_entry() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;

    // The bundle's index tier, both blobs under the one asset the manifest names.
    let (manifest, manifest_bytes) = upload_manifest(&fixture, &bearer).await;
    let metadata = upload(&fixture, &bearer, "metadata", 0xB2).await;

    let body = page(&fixture, &bearer, "", StatusCode::OK).await;
    let entries = body["entries"].as_array().expect("entries");
    assert_eq!(
        entries.len(),
        1,
        "two blobs of one bundle became {} assets",
        entries.len()
    );

    let entry = &entries[0];
    assert_eq!(
        entry["asset_id"], "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61",
        "the feed's asset id is the manifest's `file_id`, not a server-minted one"
    );
    assert_eq!(entry["change"], "created");
    assert_eq!(entry["album_id"], album().as_str());
    assert_eq!(
        entry["original_held"], false,
        "the original has not landed, and the feed says so rather than implying it"
    );
    assert_eq!(entry["metadata_blob"], metadata.as_str());
    assert!(
        entry["blobs"].as_array().expect("blob refs").is_empty(),
        "the index tier rides in its own fields; `blobs` is the original and derivatives, and \
         listing the manifest there twice is how a client double-fetches it"
    );
    assert_ne!(manifest.as_str(), metadata.as_str());

    let decoded = BASE64
        .decode(
            entry["manifest_cbor"]
                .as_str()
                .expect("the entry carries its manifest"),
        )
        .expect("the feed emits base64");
    assert_eq!(
        decoded, manifest_bytes,
        "the feed served something other than the provenance bytes the client uploaded"
    );

    // The original arrives afterwards and the flip is observable, which is what makes this a
    // round trip rather than a snapshot.
    let original = upload(&fixture, &bearer, "original", 0xC3).await;
    let body = page(&fixture, &bearer, "", StatusCode::OK).await;
    let entry = &body["entries"][0];
    assert_eq!(entry["original_held"], true);
    assert_eq!(entry["change"], "created", "still new to a reader at zero");
    assert!(
        entry["blobs"]
            .as_array()
            .expect("blob refs")
            .iter()
            .any(|blob| blob["hash"] == original.as_str()),
        "the original's reference did not reach the feed"
    );
}

/// Two chunks of a blob of `role`, under the header the uploaded manifest describes.
fn blob_of(role: &str, marker: u8) -> Vec<u8> {
    let mut bytes = support::described(role, 1, &support::payload(marker, 8192));
    bytes.truncate(8192);
    bytes
}

/// Upload one blob of `role` end to end and return the address it committed to.
async fn upload(fixture: &Fixture, bearer: &str, role: &str, marker: u8) -> ContentAddress {
    let bytes = blob_of(role, marker);
    let id = fixture.open_session(&bytes, role, bearer).await;
    for offset in [0_u64, 4096] {
        let start = usize::try_from(offset).expect("a test offset fits");
        fixture
            .chunk(&id, offset, &bytes[start..start + 4096], bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }
    ContentAddress::parse(&support::checksum(&bytes)).expect("a content address")
}

/// Upload the default asset's signed manifest — its provenance blob — through a session to
/// completion, returning its address and bytes.
async fn upload_manifest(fixture: &Fixture, bearer: &str) -> (ContentAddress, Vec<u8>) {
    let (request, bytes) = support::provenance_upload(&fixture.clock, |request| {
        // The metadata and original blobs the case uploads beside it.
        request["manifest_envelope"]["metadata_blob_hash"] =
            support::checksum(&blob_of("metadata", 0xB2)).into();
        request["manifest_envelope"]["original_blob_hash"] =
            support::checksum(&blob_of("original", 0xC3)).into();
    });
    let (first, second) = support::two_chunks(&bytes);
    let id = fixture.open_session_with(&request, bearer).await;
    for (offset, chunk) in [(0_u64, &first), (4096, &second)] {
        fixture
            .chunk(&id, offset, chunk, bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }
    let address = ContentAddress::parse(&support::checksum(&bytes)).expect("a content address");
    (address, bytes)
}

// ===========================================================================================
// Album pages for members
// ===========================================================================================

/// A second account, on the seeded album's roster in whatever state a case puts it.
const BOB: &str = "01937b7c-0000-7000-8000-0000000000b0";

/// Publish `asset` into `into`, returning the sequence number publication minted.
async fn publish_into(fixture: &Fixture, asset: &str, into: &AlbumId) -> u64 {
    let id = AssetId::new(asset);
    fixture
        .index
        .reserve(PendingAsset {
            created_by: capsule_server::store::UserId::new(owner().as_str()),
            asset_id: id.clone(),
            owner_id: owner(),
            album_id: into.clone(),
            protocol_version: PROTOCOL_VERSION.to_owned(),
            crypto_suite_id: 1,
            created_at: Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index reserves");
    let provenance = store_blob(fixture, &manifest_bytes(asset)).await;
    record(fixture, &id, BlobRole::Provenance, &provenance, 0).await;
    let metadata = store_blob(fixture, format!("metadata-{asset}").as_bytes()).await;
    record(fixture, &id, BlobRole::Metadata, &metadata, 0)
        .await
        .expect("landing the index tier publishes the asset")
}

/// Provision the seeded album to the seeded account, so the page has an owner to ask about.
async fn provision(fixture: &Fixture, bearer: &str) {
    fixture
        .client
        .post("/v1/albums")
        .header("authorization", bearer)
        .header("accept", "application/json")
        .json(&serde_json::json!({ "album_id": album().as_str() }))
        .send()
        .await
        .assert_status(StatusCode::CREATED);
}

/// The seeded album's roster at `version`, naming `members`.
async fn roster(fixture: &Fixture, version: u64, members: &[(&str, MemberRole)]) {
    fixture
        .members
        .apply_roster(
            RosterRecord {
                album_id: album(),
                roster_version: version,
                amk_epoch: version,
                attested_by_device: support::device(),
                received_at: Timestamp::UNIX_EPOCH,
                document: format!("sync-test-v{version}").into_bytes(),
            },
            members
                .iter()
                .map(|(user, role)| (UserId::new(*user), *role))
                .collect(),
        )
        .await
        .expect("the store applies");
}

/// Ask for a page and its raw response, for cases comparing bodies.
async fn page_raw(fixture: &Fixture, bearer: &str, query: &str) -> kynos::test::TestResponse {
    fixture
        .client
        .get(&format!("/v1/sync?{query}"))
        .header("authorization", bearer)
        .header("accept", "application/json")
        .send()
        .await
}

#[tokio::test]
async fn a_member_reads_the_albums_page_over_the_albums_sequence() {
    let fixture = Fixture::working();
    let owner_bearer = bearer(&fixture).await;
    provision(&fixture, &owner_bearer).await;
    publish_into(&fixture, "shared-1", &album()).await;
    publish_into(&fixture, "private-1", &second_album()).await;
    publish_into(&fixture, "shared-2", &album()).await;
    // After the album's last entry, so the album head and the owner's allocator differ.
    publish_into(&fixture, "private-2", &second_album()).await;
    roster(&fixture, 1, &[(BOB, MemberRole::Reader)]).await;
    let bob = fixture.other_bearer(BOB).await;

    let body = page(
        &fixture,
        &bob,
        &format!("album_id={}", album()),
        StatusCode::OK,
    )
    .await;
    let entries = body["entries"].as_array().expect("an array");
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry["sync_seq"].as_u64().expect("a position"))
            .collect::<Vec<_>>(),
        vec![1, 2],
        "the album's own sequence, in order"
    );
    assert!(
        entries
            .iter()
            .all(|entry| entry["album_id"] == album().as_str()),
        "nothing from the owner's other albums"
    );
    assert_eq!(body["has_more"], false);
    // The cursor is bound to (bob, album): it decodes for that scope and names the last entry.
    let cursor = body["next_cursor"].as_str().expect("a cursor");
    assert_eq!(
        fixture.cursors.decode(
            &CursorScope::album(&OwnerId::new(BOB), &album()),
            Some(cursor)
        ),
        Ok(Some(capsule_server::sync::CursorPosition {
            epoch: 0,
            position: 2
        }))
    );

    // Bob's own feed is still empty: the member's read did not move anything into his library.
    let own = page(&fixture, &bob, "", StatusCode::OK).await;
    assert!(own["entries"].as_array().expect("an array").is_empty());
}

#[tokio::test]
async fn a_member_granted_at_a_later_epoch_still_reads_the_albums_whole_history() {
    // Pinned on purpose (#525): the history policy lives in the MLS group, and neither of its
    // settings hides an older entry — full history decrypts it, capped history shows it as a
    // placeholder — so the server hands every current member the album's page from the start.
    let fixture = Fixture::working();
    let owner_bearer = bearer(&fixture).await;
    provision(&fixture, &owner_bearer).await;
    let before = publish_into(&fixture, "before-bob", &album()).await;
    roster(&fixture, 1, &[]).await;
    // Bob joins at epoch 2, after the album already holds an entry.
    roster(&fixture, 2, &[(BOB, MemberRole::Reader)]).await;
    let during = publish_into(&fixture, "with-bob", &album()).await;
    // Removed at 3, an entry lands while he is off the roster, and he is re-admitted at 4.
    roster(&fixture, 3, &[]).await;
    let gap = publish_into(&fixture, "while-bob-was-away", &album()).await;
    roster(&fixture, 4, &[(BOB, MemberRole::Reader)]).await;
    let bob = fixture.other_bearer(BOB).await;

    let body = page(
        &fixture,
        &bob,
        &format!("album_id={}", album()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        body["entries"]
            .as_array()
            .expect("an array")
            .iter()
            .map(|entry| entry["sync_seq"].as_u64().expect("a position"))
            .collect::<Vec<_>>(),
        vec![before, during, gap],
        "the page starts at the album's first entry, not at the membership's granted epoch"
    );
    assert_eq!(body["has_more"], false);
}

#[tokio::test]
async fn an_album_cursor_is_refused_on_the_callers_own_feed() {
    // Both shapes carry the owner's sequence numbers, so a cursor that crossed between them
    // would skip a member's unseen entries.
    let fixture = Fixture::working();
    let owner_bearer = bearer(&fixture).await;
    provision(&fixture, &owner_bearer).await;
    publish_into(&fixture, "shared-1", &album()).await;
    roster(&fixture, 1, &[(BOB, MemberRole::Reader)]).await;
    let bob = fixture.other_bearer(BOB).await;

    let on_album = page(
        &fixture,
        &bob,
        &format!("album_id={}", album()),
        StatusCode::OK,
    )
    .await;
    let cursor = on_album["next_cursor"]
        .as_str()
        .expect("a cursor")
        .to_owned();
    let body = page(
        &fixture,
        &bob,
        &format!("cursor={cursor}"),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(body["code"], "error.sync.cursor_invalid");
    // And the owner's own feed cursor is not an album cursor either.
    let own = page(&fixture, &owner_bearer, "", StatusCode::OK).await;
    let own_cursor = own["next_cursor"].as_str().expect("a cursor").to_owned();
    let body = page(
        &fixture,
        &owner_bearer,
        &format!("album_id={}&cursor={own_cursor}", album()),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(body["code"], "error.sync.cursor_invalid");
}

#[tokio::test]
async fn a_non_member_a_former_member_and_an_unknown_album_get_one_refusal() {
    let fixture = Fixture::working();
    let owner_bearer = bearer(&fixture).await;
    provision(&fixture, &owner_bearer).await;
    publish_into(&fixture, "shared-1", &album()).await;
    roster(&fixture, 1, &[(BOB, MemberRole::Writer)]).await;
    let bob = fixture.other_bearer(BOB).await;

    // Never a member of the *other* album (which is not even provisioned).
    let unknown = page_raw(&fixture, &bob, &format!("album_id={}", second_album())).await;
    unknown.assert_status(StatusCode::FORBIDDEN);
    let unknown: Value = unknown.json();
    assert_eq!(unknown["code"], "error.sync.album_access_denied");

    // Removed from the roster.
    roster(&fixture, 2, &[]).await;
    let former = page_raw(&fixture, &bob, &format!("album_id={}", album())).await;
    former.assert_status(StatusCode::FORBIDDEN);
    let former: Value = former.json();

    // A stranger to a provisioned, shared album.
    let carol = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000c0")
        .await;
    roster(&fixture, 3, &[(BOB, MemberRole::Writer)]).await;
    let stranger = page_raw(&fixture, &carol, &format!("album_id={}", album())).await;
    stranger.assert_status(StatusCode::FORBIDDEN);
    let stranger: Value = stranger.json();
    // And re-admitted Bob reads again.
    page(
        &fixture,
        &bob,
        &format!("album_id={}", album()),
        StatusCode::OK,
    )
    .await;

    let (unknown, former, stranger) = (
        support::without_request_id(unknown),
        support::without_request_id(former),
        support::without_request_id(stranger),
    );
    assert_eq!(unknown, former, "one body for every refusal");
    assert_eq!(former, stranger, "one body for every refusal");
}

#[tokio::test]
async fn the_owner_reads_an_album_page_too_and_it_pages() {
    let fixture = Fixture::working();
    let owner_bearer = bearer(&fixture).await;
    provision(&fixture, &owner_bearer).await;
    publish_into(&fixture, "shared-1", &album()).await;
    publish_into(&fixture, "private-1", &second_album()).await;
    publish_into(&fixture, "shared-2", &album()).await;
    // After the album's last entry: the owner's allocator is now past the album's head, which
    // is what makes the final `has_more` a statement about the album and not the allocator.
    publish_into(&fixture, "private-2", &second_album()).await;

    let one = page(
        &fixture,
        &owner_bearer,
        &format!("album_id={}&page_size=1", album()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(one["entries"][0]["sync_seq"], 1);
    assert_eq!(
        one["has_more"], true,
        "the album's head is past this position"
    );
    let cursor = one["next_cursor"].as_str().expect("a cursor").to_owned();
    let two = page(
        &fixture,
        &owner_bearer,
        &format!("album_id={}&page_size=1&cursor={cursor}", album()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(two["entries"][0]["sync_seq"], 2);
    assert_eq!(
        two["has_more"], false,
        "the head is the album's last entry, not the owner's allocator, which minted more in \
         another album"
    );
}

#[tokio::test]
async fn a_store_that_cannot_answer_the_album_question_is_an_outage() {
    let fixture = Fixture::working();
    let owner_bearer = bearer(&fixture).await;
    provision(&fixture, &owner_bearer).await;
    roster(&fixture, 1, &[(BOB, MemberRole::Reader)]).await;
    let bob = fixture.other_bearer(BOB).await;

    fixture.members.set_unavailable(true);
    let body = page(
        &fixture,
        &bob,
        &format!("album_id={}", album()),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(body["code"], "error.sync.unavailable");
    fixture.members.set_unavailable(false);

    fixture.albums.set_unavailable(true);
    let body = page(
        &fixture,
        &owner_bearer,
        &format!("album_id={}", album()),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(body["code"], "error.sync.unavailable");
    fixture.albums.set_unavailable(false);
}

/// A member's page does not count what the owner published into albums the member cannot see.
#[tokio::test]
async fn a_members_page_does_not_count_the_owners_other_albums() {
    let fixture = Fixture::working();
    let owner_bearer = bearer(&fixture).await;
    provision(&fixture, &owner_bearer).await;
    roster(&fixture, 1, &[(BOB, MemberRole::Reader)]).await;
    let bob = fixture.other_bearer(BOB).await;
    publish_into(&fixture, "shared-1", &album()).await;
    for n in 0..5 {
        publish_into(&fixture, &format!("private-{n}"), &second_album()).await;
    }
    publish_into(&fixture, "shared-2", &album()).await;
    let body = page(
        &fixture,
        &bob,
        &format!("album_id={}", album()),
        StatusCode::OK,
    )
    .await;
    let seqs: Vec<u64> = body["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|entry| entry["sync_seq"].as_u64().expect("a sequence"))
        .collect();
    assert_eq!(seqs, [1, 2], "the gap is the owner's private activity");
}

/// The cursor's payload is readable by whoever holds it, so a member's names the album's position.
#[tokio::test]
async fn a_members_cursor_does_not_state_the_owners_position() {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    let fixture = Fixture::working();
    let owner_bearer = bearer(&fixture).await;
    provision(&fixture, &owner_bearer).await;
    roster(&fixture, 1, &[(BOB, MemberRole::Reader)]).await;
    let bob = fixture.other_bearer(BOB).await;
    for n in 0..5 {
        publish_into(&fixture, &format!("private-{n}"), &second_album()).await;
    }
    publish_into(&fixture, "shared-1", &album()).await;
    let body = page(
        &fixture,
        &bob,
        &format!("album_id={}", album()),
        StatusCode::OK,
    )
    .await;
    let cursor = URL_SAFE_NO_PAD
        .decode(body["next_cursor"].as_str().expect("a cursor"))
        .expect("base64url");
    let position = u64::from_be_bytes(cursor[1..9].try_into().expect("eight bytes"));
    assert_eq!(position, 1);
}

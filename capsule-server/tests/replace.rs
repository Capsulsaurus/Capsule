//! `replace` rides the upload protocol, end to end.
//!
//! The action the authorization doc always listed beside `create` — *"a write that moves blob
//! bytes is an upload by definition"* — and which neither surface served: the upload gate
//! accepted `create` and nothing else, and the lifecycle route refuses everything that moves
//! bytes. So `replace` fell between them.
//!
//! What makes it more than a widened allow-list is that a replace mutates an asset that is
//! **already visible**. A `create` assembles its bundle incrementally in a `Pending` row nobody
//! can see; a replace cannot, because a window in which the new original is referenced by the
//! old manifest is a window in which `verify_asset` fails for every client that fetches the
//! asset. So it is applied as one act, at the moment its manifest lands — which makes the
//! manifest the member that lands **last**, and makes it the member that has to be able to name
//! what the asset will hold.

mod support;

use capsule_core::crypto::hash::hash_bytes;
use capsule_server::index::{AssetIndex, AssetState};
use capsule_server::store::{AssetId, BlobRole};
use kynos::http::StatusCode;
use support::{
    Fixture, PROTOCOL_VERSION, checksum, create_request, described, described_replacement, payload,
    replace_request, sign_provenance_body,
};

/// The asset every case in this file works on — the id `create_request` fixes.
fn asset() -> AssetId {
    AssetId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61")
}

/// Upload `bytes` under `role` through the real protocol, in one chunk, and wait for its
/// finalization to complete — as a client does, polling `HEAD`, before it sends the member that
/// must land after it.
async fn upload(fixture: &Fixture, body: &serde_json::Value, bytes: &[u8], bearer: &str) {
    let id = fixture.open_session_with(body, bearer).await;
    fixture
        .chunk(&id, 0, bytes, bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(
        fixture.uploads.terminal_for_test(&id).await.status.as_str(),
        "completed"
    );
}

/// The manifest member of a bundle: `body`, a provenance body, declared at the manifest its
/// envelope describes, signed by the device it names.
fn signed(mut body: serde_json::Value) -> (serde_json::Value, Vec<u8>) {
    let bytes = sign_provenance_body(&mut body);
    (body, bytes)
}

/// The replace manifest for the bundle `(original, metadata)`, chained on `prior`.
fn replace_manifest(
    fixture: &Fixture,
    prior: &str,
    original: &[u8],
    metadata: &[u8],
) -> (serde_json::Value, Vec<u8>) {
    signed(replace_request(
        &fixture.clock,
        b"a replace manifest",
        "provenance",
        prior,
        Some((&checksum(original), &checksum(metadata))),
    ))
}

/// Publish the asset the ordinary way, and return `(original bytes, chain head hex)`.
async fn publish(fixture: &Fixture, bearer: &str) -> (Vec<u8>, String) {
    let original = described("original", 1, &payload(b'o', 8192));
    let metadata = described("metadata", 1, &payload(b'm', 4096));

    for (bytes, role) in [(&original, "original"), (&metadata, "metadata")] {
        let body = create_request(&fixture.clock, bytes, role);
        upload(fixture, &body, bytes, bearer).await;
    }
    let mut body = create_request(&fixture.clock, b"a create manifest", "provenance");
    body["manifest_envelope"]["metadata_blob_hash"] = checksum(&metadata).into();
    body["manifest_envelope"]["original_blob_hash"] = checksum(&original).into();
    let (body, manifest) = signed(body);
    upload(fixture, &body, &manifest, bearer).await;

    let row = fixture
        .index
        .read(&asset())
        .await
        .expect("the index answers")
        .expect("the asset exists");
    assert_eq!(row.state, AssetState::Visible, "the bundle published");
    (original, checksum(&manifest))
}

/// The address the asset holds under `role`.
async fn held(fixture: &Fixture, role: BlobRole) -> String {
    fixture
        .index
        .read(&asset())
        .await
        .expect("the index answers")
        .expect("the asset exists")
        .address_for(role)
        .expect("the role is held")
        .as_str()
        .to_owned()
}

// ===========================================================================================

#[tokio::test]
async fn a_replace_bundle_supersedes_the_original_and_reaches_the_feed() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first_original, head) = publish(&fixture, &bearer).await;
    let published_seq = fixture
        .index
        .read(&asset())
        .await
        .expect("the index answers")
        .expect("the asset exists")
        .sync_seq
        .expect("publication minted a sequence number");

    // A device that has already seen the asset, so the replace is an update *to it*.
    let cursor = caught_up(&fixture, &bearer).await;

    let original = described_replacement("original", 1, &payload(b'O', 8192));
    let metadata = described("metadata", 1, &payload(b'M', 4096));
    assert_ne!(original, first_original);

    // Bytes first. Each of these commits its blob and applies nothing — the index still points
    // at the old bundle after both of them.
    for (bytes, role) in [(&original, "original"), (&metadata, "metadata")] {
        let body = replace_request(&fixture.clock, bytes, role, &head, None);
        upload(&fixture, &body, bytes, &bearer).await;
    }
    assert_eq!(
        held(&fixture, BlobRole::Original).await,
        checksum(&first_original),
        "a replace's bytes landing must not move the asset; only its manifest does"
    );

    // The manifest, which is the act.
    let (body, manifest) = replace_manifest(&fixture, &head, &original, &metadata);
    upload(&fixture, &body, &manifest, &bearer).await;

    assert_eq!(
        held(&fixture, BlobRole::Original).await,
        checksum(&original)
    );
    assert_eq!(
        held(&fixture, BlobRole::Metadata).await,
        checksum(&metadata)
    );
    assert_eq!(
        held(&fixture, BlobRole::Provenance).await,
        checksum(&manifest),
        "the feed serves the newest manifest, so the provenance reference moves with the chain"
    );

    let row = fixture
        .index
        .read(&asset())
        .await
        .expect("the index answers")
        .expect("the asset exists");
    assert_eq!(
        row.chain_head,
        Some(hash_bytes(&manifest)),
        "the new manifest is the chain the next lifecycle write must name"
    );
    assert!(
        row.sync_seq > Some(published_seq),
        "a replace is a change every device has to hear about, so it takes a new position"
    );
    // #1128: each re-pointed member is recorded at the size its bytes have, never at 0.
    for (role, bytes) in [
        (BlobRole::Original, &original),
        (BlobRole::Metadata, &metadata),
        (BlobRole::Provenance, &manifest),
    ] {
        let size = row
            .blobs
            .iter()
            .find(|blob| blob.role == role)
            .map(|blob| blob.size);
        assert_eq!(size, Some(bytes.len() as u64), "{role:?}");
    }

    // And it reaches a device that had already seen the asset as an **update**, not as a new
    // asset. The distinction is a fact about the reader rather than about the row — a device
    // syncing for the first time sees a `created` — so this is asserted from a cursor taken
    // before the replace, which is the only place the difference is observable.
    let entry = entry_after(&fixture, &bearer, cursor.as_deref()).await;
    assert_eq!(entry["change"], "updated");
}

/// The replaced asset's entry on a feed page read from `cursor`.
async fn entry_after(fixture: &Fixture, bearer: &str, cursor: Option<&str>) -> serde_json::Value {
    let path = cursor.map_or_else(
        || "/v1/sync".to_owned(),
        |cursor| format!("/v1/sync?cursor={cursor}"),
    );
    let feed: serde_json::Value = fixture
        .client
        .get(&path)
        .header("authorization", bearer)
        .header("accept", "application/json")
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    feed["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .find(|entry| entry["asset_id"] == serde_json::json!(asset().as_str()))
        .cloned()
        .expect("the replaced asset is on the feed")
}

/// The cursor a device holds after syncing everything there is.
async fn caught_up(fixture: &Fixture, bearer: &str) -> Option<String> {
    let feed: serde_json::Value = fixture
        .client
        .get("/v1/sync")
        .header("authorization", bearer)
        .header("accept", "application/json")
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    feed["next_cursor"].as_str().map(ToOwned::to_owned)
}

/// Send a replace manifest as `id`'s only chunk, and return the `error.*` code its refused
/// finalization reports.
///
/// The chunk is accepted — no chunk waits for finalization — and the refusal is read the way a
/// client reads it: from `HEAD`'s `X-Capsule-Upload-Error` once the session is terminal.
async fn refused_at_finalization(
    fixture: &Fixture,
    bearer: &str,
    id: &str,
    manifest: &[u8],
) -> String {
    let accepted = fixture.chunk(id, 0, manifest, bearer).send().await;
    accepted.assert_status(StatusCode::NO_CONTENT);
    accepted.assert_header("x-capsule-upload-status", "waiting_for_processing");
    assert_eq!(
        fixture.uploads.terminal_for_test(id).await.status.as_str(),
        "failed_processing"
    );
    let reported = fixture
        .client
        .head(&format!("/v1/upload/{id}"))
        .header("authorization", bearer)
        .send()
        .await;
    reported.assert_status(StatusCode::OK);
    reported.assert_header("x-capsule-upload-status", "failed_processing");
    reported
        .header("x-capsule-upload-error")
        .expect("a failed session names why")
        .to_owned()
}

#[tokio::test]
async fn a_manifest_that_arrives_before_its_bundle_is_refused_and_retryable() {
    use capsule_server::blob::{BlobStore as _, ContentAddress};

    // The one ordering rule this protocol has, and the reason it is a `409` rather than a `400`:
    // the request is not wrong, it is early. A client that retries the manifest after the rest
    // of the bundle commits succeeds, which is what makes this different from every other
    // refusal on this surface.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, head) = publish(&fixture, &bearer).await;

    let original = described_replacement("original", 1, &payload(b'O', 8192));
    let metadata = described("metadata", 1, &payload(b'M', 4096));
    let original_hex = checksum(&original);

    let (body, manifest) = replace_manifest(&fixture, &head, &original, &metadata);
    let refused = fixture
        .client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&body)
        .send()
        .await;
    refused.assert_status(StatusCode::CONFLICT);
    assert_eq!(
        refused.json::<serde_json::Value>()["code"],
        "error.upload.replace_incomplete"
    );
    assert!(
        refused
            .header("retry-after")
            .and_then(|wait| wait.parse::<u64>().ok())
            .is_some_and(|wait| wait > 0),
        "the client is told to come back"
    );

    let members = || async {
        for (bytes, role) in [(&original, "original"), (&metadata, "metadata")] {
            let body = replace_request(&fixture.clock, bytes, role, &head, None);
            upload(&fixture, &body, bytes, &bearer).await;
        }
    };
    members().await;

    // A member lost between the create and the finalization is refused there, by the same code.
    let early = fixture.open_session_with(&body, &bearer).await;
    let lost = ContentAddress::parse(&original_hex).expect("an address");
    assert!(
        fixture
            .blobs
            .remove(&lost)
            .await
            .expect("the store removes")
    );
    assert_eq!(
        refused_at_finalization(&fixture, &bearer, &early, &manifest).await,
        "error.upload.replace_incomplete"
    );
    assert_eq!(
        held(&fixture, BlobRole::Provenance).await,
        head,
        "a refused replace changes nothing at all"
    );
    // The custody entry the refused manifest wrote is resolved, so a rebuild does not replay it.
    {
        use capsule_server::ledger::{LedgerEvent, OwnerLedger as _};
        let scan = fixture
            .ledger
            .scan(&support::owner())
            .await
            .expect("the ledger reads");
        let [.., custody, refused] = scan.entries.as_slice() else {
            panic!("the refusal was ledgered: {:?}", scan.entries);
        };
        assert!(
            matches!(&custody.core.event, LedgerEvent::Custody { upload_id, .. } if *upload_id == early),
            "{custody:?}"
        );
        assert!(
            matches!(&refused.core.event, LedgerEvent::Refused { upload_id, .. } if *upload_id == early),
            "{refused:?}"
        );
    }

    // The bytes, then the same manifest again.
    members().await;
    upload(&fixture, &body, &manifest, &bearer).await;
    assert_eq!(held(&fixture, BlobRole::Original).await, original_hex);
}

/// R4, F12: a member of a replace is receipted and writes no row. When its manifest never comes,
/// the collector takes the blob and the account gets its bytes back, and the asset keeps its own.
#[tokio::test]
async fn an_abandoned_replace_is_collected_and_its_quota_credited() {
    use capsule_server::blob::ContentAddress;
    use capsule_server::gc::{CollectionContext, DEFAULT_GRACE_WINDOW, Mode, collect};
    use capsule_server::quota::QuotaStore as _;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, head) = publish(&fixture, &bearer).await;
    let row = || async {
        fixture
            .index
            .read(&asset())
            .await
            .expect("the index answers")
    };
    let used = || async {
        let usage = fixture.quotas.usage(&support::user()).await;
        usage.expect("the ledger answers").used
    };
    let receipts = || async {
        let filed = fixture.receipts.for_asset(&asset()).await;
        filed.expect("the log answers")
    };
    let (published, charged, attested) = (row().await, used().await, receipts().await.len());

    let original = described_replacement("original", 1, &payload(b'O', 8192));
    let body = replace_request(&fixture.clock, &original, "original", &head, None);
    upload(&fixture, &body, &original, &bearer).await;
    assert_eq!(row().await, published, "a member writes no row");
    let filed = receipts().await;
    assert_eq!(filed.len(), attested + 1, "and is receipted");
    assert!(
        filed
            .iter()
            .any(|receipt| receipt.core.ciphertext_hash == hash_bytes(&original))
    );
    assert_eq!(used().await, charged + original.len() as u64);

    let collector = CollectionContext::new(
        fixture.references(),
        fixture.blobs.clone(),
        fixture.marks.clone(),
        fixture.quotas.clone(),
        fixture.clock.clone(),
        DEFAULT_GRACE_WINDOW,
    );
    collect(&collector, Mode::Apply).await.expect("a mark pass");
    fixture
        .clock
        .advance(DEFAULT_GRACE_WINDOW + jiff::SignedDuration::from_hours(1));
    let report = collect(&collector, Mode::Apply)
        .await
        .expect("a sweep pass");
    let abandoned = ContentAddress::parse(&checksum(&original)).expect("an address");
    assert_eq!(report.swept, [abandoned], "the abandoned member alone");
    assert_eq!(used().await, charged, "its bytes are credited back");
    assert_eq!(row().await, published, "the asset is as it was");
}

/// R5: an address is not a proof of having sent the bytes. A replace naming a blob the store holds
/// from somebody else, or that this account sent for another asset, is answered exactly as one
/// naming a blob nobody holds, at the create (#1785).
#[tokio::test]
async fn a_replace_may_not_name_a_blob_its_uploader_never_sent_for_the_asset() {
    use capsule_server::blob::{BlobStore as _, ContentAddress};

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, head) = publish(&fixture, &bearer).await;

    let metadata = described("metadata", 1, &payload(b'M', 4096));
    let body = replace_request(&fixture.clock, &metadata, "metadata", &head, None);
    upload(&fixture, &body, &metadata, &bearer).await;

    // Somebody else's ciphertext, in the same store.
    let foreign = described_replacement("original", 1, &payload(b'F', 8192));
    let foreign_address = ContentAddress::parse(&checksum(&foreign)).expect("an address");
    fixture
        .blobs
        .put(&foreign_address, &foreign)
        .await
        .expect("the store takes it");
    // This account's own bytes, sent for another asset.
    let sibling = described_replacement("original", 1, &payload(b'S', 8192));
    let mut other = create_request(&fixture.clock, &sibling, "original");
    other["manifest_envelope"]["file_id"] = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e99".into();
    upload(&fixture, &other, &sibling, &bearer).await;
    let absent = described_replacement("original", 1, &payload(b'A', 8192));

    let mut answers = Vec::new();
    for named in [&foreign, &sibling, &absent] {
        let (body, _) = replace_manifest(&fixture, &head, named, &metadata);
        let refused = fixture
            .client
            .post("/v1/upload")
            .header("authorization", &bearer)
            .header("x-capsule-protocol", PROTOCOL_VERSION)
            .json(&body)
            .send()
            .await;
        refused.assert_status(StatusCode::CONFLICT);
        answers.push(support::without_request_id(refused.json()));
    }
    assert_eq!(answers[0]["code"], "error.upload.replace_incomplete");
    assert_eq!(
        answers[0], answers[2],
        "the store holds it, and says so to nobody"
    );
    assert_eq!(answers[1], answers[2]);
    assert_eq!(held(&fixture, BlobRole::Provenance).await, head);
}

/// Point the asset at `original` and at a manifest hashing to `manifest`, over `prior`, as a replace
/// this account sent nothing for would.
async fn repoint(fixture: &Fixture, prior: &str, manifest: &[u8], original: &[u8]) {
    use capsule_core::crypto::hash::Hash32;
    use capsule_server::blob::ContentAddress;
    use capsule_server::index::{LifecycleOp, OpAction, OpBlob, OpOutcome};

    let row = fixture.index.read(&asset()).await.expect("answers");
    let row = row.expect("the asset exists");
    let blob = |bytes: &[u8]| OpBlob {
        address: ContentAddress::parse(&checksum(bytes)).expect("an address"),
        size: bytes.len() as u64,
    };
    let outcome = fixture
        .index
        .apply_op(LifecycleOp {
            terms: capsule_server::index::DeleteTerms::by_owner(&row.owner_id),
            asset_id: asset(),
            owner_id: row.owner_id.clone(),
            album_id: row.album_id.clone(),
            action: OpAction::Replace,
            manifest_hash: hash_bytes(manifest),
            prior_provenance_hash: Some(Hash32::from_hex(prior).expect("a hash")),
            amk_version: row.amk_version,
            provenance: blob(manifest),
            metadata: None,
            original: Some(blob(original)),
            releases: None,
            retention_until: None,
            at: row.updated_at,
        })
        .await
        .expect("the index answers");
    assert!(matches!(outcome, OpOutcome::Applied { .. }), "{outcome:?}");
}

/// The same refusal at finalization, where the create's answer no longer holds: the asset held the
/// blob, which this account never sent, when the session opened, and has let go of it since. The
/// store still has the bytes, and the refusal is the one an absent blob gets (#1785).
#[tokio::test]
async fn a_replace_is_refused_at_finalization_for_a_blob_its_uploader_never_sent() {
    use capsule_server::blob::{BlobStore as _, ContentAddress};

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, head) = publish(&fixture, &bearer).await;
    let metadata = described("metadata", 1, &payload(b'm', 4096));
    let foreign = described_replacement("original", 1, &payload(b'F', 8192));
    let foreign_address = ContentAddress::parse(&checksum(&foreign)).expect("an address");
    fixture
        .blobs
        .put(&foreign_address, &foreign)
        .await
        .expect("the store takes it");
    repoint(&fixture, &head, b"names the foreign blob", &foreign).await;

    let prior = checksum(b"names the foreign blob");
    let (body, manifest) = replace_manifest(&fixture, &prior, &foreign, &metadata);
    let id = fixture.open_session_with(&body, &bearer).await;
    let next = described_replacement("original", 1, &payload(b'N', 8192));
    repoint(&fixture, &prior, b"lets go of it", &next).await;

    assert_eq!(
        refused_at_finalization(&fixture, &bearer, &id, &manifest).await,
        "error.upload.replace_incomplete"
    );
    let claimed = fixture.blobs.claim(&foreign_address).await;
    assert!(claimed.expect("the store answers").is_some(), "held still");
    assert_eq!(
        held(&fixture, BlobRole::Provenance).await,
        checksum(b"lets go of it")
    );
}

/// R5's other half: a blob the asset holds needs no second upload to be named again.
#[tokio::test]
async fn a_replace_names_a_blob_the_asset_holds_already() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, head) = publish(&fixture, &bearer).await;

    // Only the original changes: the metadata blob is the one the create landed.
    let original = described_replacement("original", 1, &payload(b'O', 8192));
    let metadata = described("metadata", 1, &payload(b'm', 4096));
    let body = replace_request(&fixture.clock, &original, "original", &head, None);
    upload(&fixture, &body, &original, &bearer).await;
    let (body, manifest) = replace_manifest(&fixture, &head, &original, &metadata);
    upload(&fixture, &body, &manifest, &bearer).await;
    assert_eq!(
        held(&fixture, BlobRole::Original).await,
        checksum(&original)
    );
}

#[tokio::test]
async fn a_replace_that_does_not_chain_onto_the_head_is_refused() {
    // Invariant 17, decided where the comparison and the write are one operation. A gate-side
    // check would let two concurrent replaces both pass and double-apply, which is the stale
    // revival the invariant exists to catch, reintroduced by the code enforcing it.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, head) = publish(&fixture, &bearer).await;

    let original = described_replacement("original", 1, &payload(b'O', 8192));
    let metadata = described("metadata", 1, &payload(b'M', 4096));
    for (bytes, role) in [(&original, "original"), (&metadata, "metadata")] {
        let body = replace_request(&fixture.clock, bytes, role, &head, None);
        upload(&fixture, &body, bytes, &bearer).await;
    }

    let stale = checksum(b"a manifest this asset never had");
    let (body, manifest) = replace_manifest(&fixture, &stale, &original, &metadata);
    let id = fixture.open_session_with(&body, &bearer).await;
    assert_eq!(
        refused_at_finalization(&fixture, &bearer, &id, &manifest).await,
        "error.upload.stale_revival"
    );
    assert_eq!(
        held(&fixture, BlobRole::Original).await,
        checksum(&described("original", 1, &payload(b'o', 8192))),
        "a refused replace leaves the asset exactly as it was"
    );

    let _ = head;
}

/// Q4: a second file under an epoch and nonce prefix the asset has used is refused with its own
/// code and changes nothing, and the same bytes again are a repeat and pass. The history is the
/// whole chain, not the head.
#[tokio::test]
async fn a_replace_that_reuses_a_nonce_prefix_is_refused() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (_, created) = publish(&fixture, &bearer).await;

    // Every `replace` the fixture signs names one prefix, so a second one repeats the first's.
    let mut head = created;
    let bundle = |tail: u8| {
        (
            described_replacement("original", 1, &payload(tail, 8192)),
            described("metadata", 1, &payload(tail, 4096)),
        )
    };
    for (tail, blobs_held, passes) in [
        (b'O', false, true),
        (b'P', false, false),
        (b'O', true, true),
    ] {
        let (original, metadata) = bundle(tail);
        if !blobs_held {
            for (bytes, role) in [(&original, "original"), (&metadata, "metadata")] {
                let body = replace_request(&fixture.clock, bytes, role, &head, None);
                upload(&fixture, &body, bytes, &bearer).await;
            }
        }
        let (body, manifest) = replace_manifest(&fixture, &head, &original, &metadata);
        if passes {
            upload(&fixture, &body, &manifest, &bearer).await;
            head = checksum(&manifest);
        } else {
            let id = fixture.open_session_with(&body, &bearer).await;
            assert_eq!(
                refused_at_finalization(&fixture, &bearer, &id, &manifest).await,
                "error.upload.nonce_reused"
            );
        }
        assert_eq!(held(&fixture, BlobRole::Provenance).await, head);
    }
}

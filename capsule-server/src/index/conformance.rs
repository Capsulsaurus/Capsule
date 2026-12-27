//! The one suite every [`AssetIndex`] adapter must pass.
//!
//! It lives in `src/` for the reason [`crate::store::conformance`] does: it is part of the
//! contract, not a test of one implementation, so it has to be runnable against an adapter
//! written elsewhere. Everything is generic over `&dyn AssetIndex`, so a Postgres-backed smoke
//! test is one [`run_all`] call and costs nothing in a binary that never makes one.
//!
//! # What this suite can prove about single-sequence allocation, and what it cannot
//!
//! The port's central claim is that a sequence number is allocated inside the same critical
//! section that makes its row readable, so a reader can never page past a number that is still
//! uncommitted. **A single-process suite cannot exhibit that race**, because the window it
//! would have to observe exists only between two concurrent transactions. Saying otherwise
//! would claim more than a conformance suite can: it proves the operations that exist behave
//! consistently, never that a property holds under conditions it cannot create.
//!
//! So the suite asserts the property's **observable consequences** — every minted number is
//! reachable through the feed, numbers are strictly increasing per owner, and paging over any
//! page size sees every published asset exactly once — and the structural guarantee stays where
//! it belongs: in the adapter, as one mutex here and as a row lock held to commit in Postgres.
//! An adapter that mints outside its critical section passes this suite and is still wrong,
//! which is worth knowing rather than papering over.
//!
//! # Reusing an index
//!
//! Every case scopes its owners and assets to itself, so cases may share one index and
//! [`run_all`] does.

use std::collections::BTreeSet;

use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::crypto::keys::{DeviceEntry, DirectoryCore, HybridSigningKey};
use capsule_core::crypto::receipts::CustodyReceipt;
use jiff::Timestamp;
use uuid::Uuid;

use super::authority::{AuthorityFault, WritePrecondition};
use super::{
    AssetIndex, AssetRow, AssetState, BlobOutcome, BlobRecord, ChangeKind, Custody, FeedPosition,
    HoldOutcome, LifecycleOp, Loss, LossRecord, NamedBlobs, OpAction, OpBlob, OpOutcome,
    PendingAsset, PurgeOutcome, Receipted, Released, Reservation, RestoreOutcome, ServingHold,
    SizeRepair,
};
use crate::album::{AlbumRecord, AlbumStore};
use crate::attestation::{ReceiptDraft, ReceiptLog, ReceiptPlace, ReceiptSigner};
use crate::blob::ContentAddress;
use crate::blob::address::CONTENT_ADDRESS_LEN;
use crate::directory::conformance::publish_next;
use crate::directory::{DeviceDirectoryStore, PublishedDirectory};
use crate::ledger::LedgerHead;
use crate::membership::{MemberRole, MembershipStore, RosterRecord};
use crate::store::{AlbumId, AssetId, BlobRole, OwnerId, UploadId, UserId};

/// Unwrap an index result, failing with the operation that was expected to work.
#[track_caller]
pub(crate) fn ok<T>(result: Result<T, crate::store::StoreError>, doing: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("the index could not {doing}: {error}"),
    }
}

/// A deterministic content address from a seed, so a case can name blobs readably.
fn address(seed: &str) -> ContentAddress {
    let mut hex = String::with_capacity(CONTENT_ADDRESS_LEN);
    for byte in seed.bytes().cycle() {
        if hex.len() == CONTENT_ADDRESS_LEN {
            break;
        }
        hex.push(char::from_digit(u32::from(byte % 16), 16).unwrap_or('0'));
    }
    match ContentAddress::parse(&hex) {
        Ok(parsed) => parsed,
        Err(error) => panic!("the suite built a malformed address from {seed:?}: {error}"),
    }
}

/// The size [`sized`] gives the blob named by `seed`: non-zero and distinct per seed length,
/// so a case can tell which op's size a reference carries.
fn size_of(seed: &str) -> u64 {
    4096 + seed.len() as u64
}

/// A lifecycle op's blob from a seed: [`address`] at [`size_of`].
fn sized(seed: &str) -> OpBlob {
    OpBlob {
        address: address(seed),
        size: size_of(seed),
    }
}

/// A pending row for `case`'s asset `n`, under `case`'s own owner and album.
pub(crate) fn pending(case: &str, n: u32) -> PendingAsset {
    PendingAsset {
        created_by: crate::store::UserId::new(OwnerId::new(format!("{case}-owner")).as_str()),
        asset_id: AssetId::new(format!("{case}-asset-{n}")),
        owner_id: OwnerId::new(format!("{case}-owner")),
        album_id: AlbumId::new(format!("{case}-album")),
        protocol_version: "2026-01-01".to_owned(),
        crypto_suite_id: 1,
        created_at: Timestamp::UNIX_EPOCH,
    }
}

/// A finalized blob of `role`, addressed from `seed`.
///
/// A provenance blob carries a `manifest_sha256`, because that is what a real finalization
/// computes over the bytes it committed and it is what the chain head is set from.
/// Taken from the address here only because the double's addresses *are* SHA-256 digests; the
/// port is what refuses to make that assumption.
///
/// It also carries the manifest's album-key epoch, as finalization does, at `0` — below every
/// lifecycle op [`op`] builds, so a case about the chain is not also a case about the epoch.
pub(crate) fn blob(role: BlobRole, seed: &str) -> BlobRecord {
    let address = address(seed);
    BlobRecord {
        manifest_sha256: (role == BlobRole::Provenance)
            .then(|| Hash32::from_hex(address.as_str()).expect("an address is a digest")),
        named: None,
        amk_version: (role == BlobRole::Provenance).then_some(0),
        role,
        address,
        size: 1024,
        finalized_at: Timestamp::UNIX_EPOCH,
    }
}

/// Record `blob` and return the sequence number it minted, failing on any non-`Recorded`
/// outcome — the shape almost every case wants.
async fn record(index: &dyn AssetIndex, asset: &AssetId, record: BlobRecord) -> Option<u64> {
    let role = record.role;
    match ok(index.record_blob(asset, record).await, "record a blob") {
        BlobOutcome::Recorded { minted, .. } => minted,
        other => panic!("recording a {role:?} blob on {asset} answered {other:?}"),
    }
}

/// Publish `case`'s asset `n`: reserve it, then land its index tier.
///
/// Returns the asset id and the sequence number publication minted.
pub(crate) async fn publish(index: &dyn AssetIndex, case: &str, n: u32) -> (AssetId, u64) {
    let row = pending(case, n);
    let asset = row.asset_id.clone();
    ok(index.reserve(row).await, "reserve a row");
    record(
        index,
        &asset,
        blob(BlobRole::Provenance, &format!("{case}p{n}")),
    )
    .await;
    let seq = record(
        index,
        &asset,
        blob(BlobRole::Metadata, &format!("{case}m{n}")),
    )
    .await;
    let Some(seq) = seq else {
        panic!("landing the index tier of {asset} published nothing")
    };
    (asset, seq)
}

// ---------------------------------------------------------------------------------------
// Reservation
// ---------------------------------------------------------------------------------------

/// Every session of a bundle reserves unconditionally; the second one joins.
pub async fn reserving_twice_joins_the_same_row(index: &dyn AssetIndex) {
    let row = pending("join", 1);
    let asset = row.asset_id.clone();

    let Reservation::Created(created) = ok(index.reserve(row.clone()).await, "reserve") else {
        panic!("the first reservation of {asset} did not create a row")
    };
    assert_eq!(created.state, AssetState::Pending);
    assert!(
        created.sync_seq.is_none(),
        "a pending row must not hold a sequence number: nothing can see it"
    );

    let Reservation::Joined(joined) = ok(index.reserve(row).await, "reserve again") else {
        panic!("a sibling session of {asset}'s bundle did not join the existing row")
    };
    assert_eq!(*joined, *created);
}

/// A reservation that disagrees with the existing row is refused, and says nothing about it.
pub async fn a_disagreeing_reservation_is_refused_without_disclosure(index: &dyn AssetIndex) {
    let mine = pending("conflict", 1);
    let asset = mine.asset_id.clone();
    ok(index.reserve(mine).await, "reserve");

    let mut theirs = pending("conflict", 1);
    theirs.owner_id = OwnerId::new("conflict-other-owner");

    let outcome = ok(index.reserve(theirs).await, "reserve under another owner");
    assert_eq!(
        outcome,
        Reservation::Conflict,
        "a guessed asset id must not join another owner's bundle"
    );

    // The disclosure property is structural — `Conflict` has no payload — and this is what
    // states it as a test rather than as a comment.
    let rendered = format!("{outcome:?}");
    assert!(
        !rendered.contains("conflict-album") && !rendered.contains(asset.as_str()),
        "the refusal leaked something about the existing row: {rendered}"
    );
}

// ---------------------------------------------------------------------------------------
// Publication
// ---------------------------------------------------------------------------------------

/// The index tier is a conjunction: neither blob publishes on its own.
pub async fn publication_needs_both_index_tier_blobs(index: &dyn AssetIndex) {
    let row = pending("tier", 1);
    let asset = row.asset_id.clone();
    ok(index.reserve(row).await, "reserve");

    assert_eq!(
        record(index, &asset, blob(BlobRole::Metadata, "tier-m")).await,
        None,
        "a metadata blob alone published an asset whose manifest no client can verify"
    );
    let after_metadata = ok(index.read(&asset).await, "read").expect("the row exists");
    assert_eq!(after_metadata.state, AssetState::Pending);

    assert_eq!(
        record(index, &asset, blob(BlobRole::Derivative, "tier-d")).await,
        None,
        "a derivative must never publish an asset"
    );

    let seq = record(index, &asset, blob(BlobRole::Provenance, "tier-p"))
        .await
        .expect("the manifest completes the index tier");
    let published = ok(index.read(&asset).await, "read").expect("the row exists");
    assert_eq!(published.state, AssetState::Visible);
    assert_eq!(published.sync_seq, Some(seq));
    assert_eq!(
        published.first_seq,
        Some(seq),
        "the first publication is the row's first sequence number"
    );
}

/// The bundle has no wire ordering, so the gate must not depend on which blob arrives last.
pub async fn either_arrival_order_publishes(index: &dyn AssetIndex) {
    let forward = pending("order", 1);
    let a = forward.asset_id.clone();
    ok(index.reserve(forward).await, "reserve");
    assert_eq!(
        record(index, &a, blob(BlobRole::Provenance, "order-p1")).await,
        None
    );
    assert!(
        record(index, &a, blob(BlobRole::Metadata, "order-m1"))
            .await
            .is_some()
    );

    let reverse = pending("order", 2);
    let b = reverse.asset_id.clone();
    ok(index.reserve(reverse).await, "reserve");
    assert_eq!(
        record(index, &b, blob(BlobRole::Metadata, "order-m2")).await,
        None
    );
    assert!(
        record(index, &b, blob(BlobRole::Provenance, "order-p2"))
            .await
            .is_some(),
        "the reverse arrival order left the asset unpublished"
    );
}

/// Re-recording the same blob is a retry, not a change.
pub async fn re_recording_a_blob_mints_nothing(index: &dyn AssetIndex) {
    let (asset, seq) = publish(index, "retry", 1).await;

    let outcome = ok(
        index
            .record_blob(&asset, blob(BlobRole::Metadata, "retrym1"))
            .await,
        "re-record",
    );
    let BlobOutcome::AlreadyHeld(row) = outcome else {
        panic!("a retried finalization was not recognised as one: {outcome:?}")
    };
    assert_eq!(
        row.sync_seq,
        Some(seq),
        "a retry minted a second sequence number and would publish the asset twice"
    );
}

/// A singular role cannot be re-pointed at different bytes.
pub async fn a_singular_role_cannot_be_repointed(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "repoint", 1).await;

    for role in [BlobRole::Metadata, BlobRole::Provenance] {
        let outcome = ok(
            index
                .record_blob(&asset, blob(role, "repoint-different"))
                .await,
            "re-point a singular role",
        );
        assert_eq!(
            outcome,
            BlobOutcome::Conflict,
            "{role:?} was silently re-pointed, which lets a later session swap the bytes a \
             signature already covers"
        );
    }

    // Derivatives are plural: an asset has a thumbnail *and* a preview.
    assert!(
        record(index, &asset, blob(BlobRole::Derivative, "repoint-d1"))
            .await
            .is_some()
    );
    assert!(
        record(index, &asset, blob(BlobRole::Derivative, "repoint-d2"))
            .await
            .is_some(),
        "a second derivative was refused; derivatives are not singular"
    );
}

/// Recording against a row nobody reserved is a miss, not an implicit create.
pub async fn recording_against_an_unreserved_asset_is_not_found(index: &dyn AssetIndex) {
    let outcome = ok(
        index
            .record_blob(
                &AssetId::new("unreserved-asset"),
                blob(BlobRole::Metadata, "orphan"),
            )
            .await,
        "record against nothing",
    );
    assert_eq!(outcome, BlobOutcome::NotFound);
}

// ---------------------------------------------------------------------------------------
// The feed
// ---------------------------------------------------------------------------------------

/// `original_held` follows the original blob, through the row and through the feed.
pub async fn original_held_follows_the_original_blob(index: &dyn AssetIndex) {
    let owner = OwnerId::new("held-owner");
    let (asset, seq) = publish(index, "held", 1).await;

    let page = ok(index.feed_page(&owner, seq - 1, 10).await, "page the feed");
    let entry = page.first().expect("the published asset is in the feed");
    assert_eq!(entry.asset_id, asset);
    assert!(
        !entry.original_held,
        "an asset published from its index tier alone is awaiting-original"
    );

    let flipped = record(index, &asset, blob(BlobRole::Original, "held-o"))
        .await
        .expect("the original landing is a publishable change");
    assert!(flipped > seq);

    let page = ok(index.feed_page(&owner, seq, 10).await, "page the feed");
    let entry = page.first().expect("the flip reached the feed");
    assert!(
        entry.original_held,
        "the original landed and the feed still says awaiting-original"
    );
    assert_eq!(
        entry.change,
        ChangeKind::Updated,
        "a reader that had already seen the asset saw it created a second time"
    );
}

/// A lost blob leaves every entry that names it, which is published again, and comes back the same
/// way when it is repaired; one nothing names is not recorded (#1370).
pub async fn a_lost_blob_leaves_the_feed_until_it_is_repaired(index: &dyn AssetIndex) {
    let owner = OwnerId::new("lost-owner");
    let (asset, _) = publish(index, "lost", 1).await;
    let seq = record(index, &asset, blob(BlobRole::Original, "lost-o"))
        .await
        .expect("published");
    let whole = ok(index.feed_page(&owner, 0, 10).await, "page the feed").remove(0);
    let original = whole.blobs[0].address.clone();
    let at = |seconds| Timestamp::from_second(seconds).expect("an instant");
    let mine = || async {
        ok(index.losses().await, "losses")
            .into_iter()
            .find(|loss| loss.address == original)
    };

    assert!(!ok(index.record_repair(&original, at(1)).await, "repair"));
    assert_eq!(
        ok(index.record_loss(&original, at(2)).await, "lose"),
        LossRecord::Recorded { entries: 1 }
    );
    assert_eq!(
        ok(index.record_loss(&original, at(3)).await, "lose again"),
        LossRecord::Known
    );
    assert_eq!(
        mine().await,
        Some(Loss {
            address: original.clone(),
            found_at: at(2),
            repaired_at: None
        })
    );
    let entry = ok(index.feed_page(&owner, seq, 10).await, "page the feed").remove(0);
    assert_eq!(entry.asset_id, asset);
    assert!(!entry.original_held);
    assert!(entry.blobs.is_empty());
    assert_eq!(entry.metadata, whole.metadata);
    let album = ok(
        index.album_feed_page(&owner, &entry.album_id, 0, 10).await,
        "page the album",
    );
    assert!(!album[0].original_held, "the album's page says the same");

    assert!(ok(index.record_repair(&original, at(4)).await, "repair"));
    let back = ok(
        index.feed_page(&owner, entry.sync_seq, 10).await,
        "page the feed",
    )
    .remove(0);
    assert!(back.original_held);
    assert_eq!(back.blobs, whole.blobs);

    // Lost a second time, it is a new loss.
    assert_eq!(
        ok(index.record_loss(&original, at(5)).await, "lose"),
        LossRecord::Recorded { entries: 1 }
    );
    assert_eq!(mine().await.map(|loss| loss.found_at), Some(at(5)));
    assert!(ok(index.forget_loss(&original).await, "forget"));
    assert_eq!(mine().await, None);

    let stray = blob(BlobRole::Original, "lost-stray").address;
    assert_eq!(
        ok(index.record_loss(&stray, at(6)).await, "lose"),
        LossRecord::Unreferenced
    );
    assert!(!ok(index.forget_loss(&stray).await, "forget"));
}

/// A derivative's signed manifest is a plural role that reaches the feed on its own list (#556):
/// two of them are both held, a retried finalization mints nothing, and neither appears in the
/// entry's blob list, which a client that predates the role decodes strictly.
pub async fn derivative_manifests_are_plural_and_reach_the_feed_apart(index: &dyn AssetIndex) {
    let owner = OwnerId::new("dman-owner");
    let (asset, seq) = publish(index, "dman", 1).await;

    let thumbnail = record(
        index,
        &asset,
        blob(BlobRole::DerivativeManifest, "dman-thumbnail"),
    )
    .await
    .expect("a manifest landing on a visible asset is a publishable change");
    let preview = record(
        index,
        &asset,
        blob(BlobRole::DerivativeManifest, "dman-preview"),
    )
    .await
    .expect("a second manifest is an addition, not a conflict");
    assert!(seq < thumbnail && thumbnail < preview);
    record(index, &asset, blob(BlobRole::Derivative, "dman-d")).await;

    match ok(
        index
            .record_blob(&asset, blob(BlobRole::DerivativeManifest, "dman-thumbnail"))
            .await,
        "re-record a derivative manifest",
    ) {
        BlobOutcome::AlreadyHeld(_) => {}
        other => panic!("a retried manifest finalization answered {other:?}"),
    }

    let page = ok(index.feed_page(&owner, seq, 10).await, "page the feed");
    let entry = page.last().expect("the asset is in the feed");
    let mut expected = vec![address("dman-thumbnail"), address("dman-preview")];
    expected.sort();
    assert_eq!(
        entry.derivative_manifests, expected,
        "both manifests reach the feed, in address order"
    );
    assert!(
        entry
            .blobs
            .iter()
            .all(|blob| blob.role != BlobRole::DerivativeManifest),
        "the blob list never names the role"
    );
    assert!(
        entry
            .blobs
            .iter()
            .any(|blob| blob.role == BlobRole::Derivative),
        "the derivative itself is still listed"
    );

    let row = ok(index.read(&asset).await, "read the row").expect("the row exists");
    assert!(
        row.is_publishable(),
        "a manifest does not disturb the index tier"
    );
}

/// The change kind is a fact about the reader, not about the asset.
pub async fn the_change_kind_is_relative_to_the_reader(index: &dyn AssetIndex) {
    let owner = OwnerId::new("kind-owner");
    let (_, first) = publish(index, "kind", 1).await;
    let asset = AssetId::new("kind-asset-1");
    let second = record(index, &asset, blob(BlobRole::Original, "kind-o"))
        .await
        .expect("the original landing publishes an update");

    // A reader who has never looked: the asset is new to them, whatever has happened since.
    let fresh = ok(index.feed_page(&owner, 0, 10).await, "page from the start");
    assert_eq!(fresh.len(), 1, "a latest-state feed shows each asset once");
    assert_eq!(fresh[0].change, ChangeKind::Created);
    assert_eq!(fresh[0].sync_seq, second);

    // A reader who saw the creation: the same row is an update.
    let resuming = ok(index.feed_page(&owner, first, 10).await, "resume");
    assert_eq!(resuming.len(), 1);
    assert_eq!(resuming[0].change, ChangeKind::Updated);

    // And a reader who is caught up sees nothing at all.
    let caught_up = ok(index.feed_page(&owner, second, 10).await, "resume at head");
    assert!(caught_up.is_empty());
}

/// Paging is ordered, bounded and resumable, at any page size.
pub async fn paging_is_ordered_bounded_and_resumable(index: &dyn AssetIndex) {
    let owner = OwnerId::new("page-owner");
    let mut published = Vec::new();
    for n in 0..5 {
        published.push(publish(index, "page", n).await);
    }

    for page_size in [1_usize, 2, 5, 50] {
        let mut cursor = 0_u64;
        let mut seen = Vec::new();
        loop {
            let page = ok(
                index.feed_page(&owner, cursor, page_size).await,
                "page the feed",
            );
            if page.is_empty() {
                break;
            }
            assert!(
                page.len() <= page_size,
                "a page of {} exceeded the requested {page_size}",
                page.len()
            );
            for entry in &page {
                assert!(
                    entry.sync_seq > cursor,
                    "an entry at {} came back for a cursor already past it",
                    entry.sync_seq
                );
                cursor = entry.sync_seq;
                seen.push(entry.asset_id.clone());
            }
        }
        let expected: Vec<_> = published.iter().map(|(asset, _)| asset.clone()).collect();
        assert_eq!(
            seen, expected,
            "paging at {page_size} did not see every asset exactly once, in sequence order"
        );
    }
}

/// Every number the index mints is reachable through the feed.
///
/// The observable half of the single-sequence claim — see the module docs on what this can and
/// cannot prove.
pub async fn every_minted_number_is_reachable(index: &dyn AssetIndex) {
    let owner = OwnerId::new("reach-owner");
    let mut minted = Vec::new();
    for n in 0..4 {
        let (asset, seq) = publish(index, "reach", n).await;
        minted.push(seq);
        // Interleave a second publishable change, so the owner's numbers are not simply the
        // order the assets were created in.
        if n % 2 == 0 {
            let flipped = record(
                index,
                &asset,
                blob(BlobRole::Original, &format!("reacho{n}")),
            )
            .await
            .expect("the original landing publishes an update");
            minted.push(flipped);
        }
    }

    let mut previous = 0;
    for seq in &minted {
        assert!(
            *seq > previous,
            "sequence numbers must be strictly increasing per owner; {seq} followed {previous}"
        );
        previous = *seq;
    }

    let head = ok(index.head_seq(&owner).await, "read the head");
    assert_eq!(
        head, previous,
        "the head must be the highest number the owner has minted"
    );

    // Each row's *latest* number is in the feed. Superseded numbers are not, by design: this
    // is a latest-state feed, so a reader is never handed an entry it would immediately
    // overwrite.
    let live: Vec<u64> = ok(index.feed_page(&owner, 0, 100).await, "page the feed")
        .iter()
        .map(|entry| entry.sync_seq)
        .collect();
    for seq in live {
        assert!(
            minted.contains(&seq),
            "the feed served {seq}, which was never minted"
        );
    }
}

/// An album sees a monotonic subsequence of its owner's numbers.
pub async fn an_albums_numbers_are_monotonic_with_gaps(index: &dyn AssetIndex) {
    let owner = OwnerId::new("album-owner");
    // Two albums under one owner, publications interleaved.
    for n in 0..4 {
        let mut row = pending("album", n);
        row.owner_id = owner.clone();
        row.album_id = AlbumId::new(if n % 2 == 0 { "album-a" } else { "album-b" });
        let asset = row.asset_id.clone();
        ok(index.reserve(row).await, "reserve");
        record(
            index,
            &asset,
            blob(BlobRole::Provenance, &format!("albp{n}")),
        )
        .await;
        record(index, &asset, blob(BlobRole::Metadata, &format!("albm{n}"))).await;
    }

    let page = ok(index.feed_page(&owner, 0, 100).await, "page the feed");
    for album in ["album-a", "album-b"] {
        let seqs: Vec<u64> = page
            .iter()
            .filter(|entry| entry.album_id.as_str() == album)
            .map(|entry| entry.sync_seq)
            .collect();
        assert!(seqs.len() >= 2, "{album} should have published twice");
        assert!(
            seqs.windows(2).all(|pair| pair[0] < pair[1]),
            "{album}'s numbers are not strictly increasing: {seqs:?}"
        );
    }
    // Gaps are the point: the design contracts monotonicity, never contiguity, and a client
    // that required contiguity would break the moment a sibling album wrote.
    let a_seqs: Vec<u64> = page
        .iter()
        .filter(|entry| entry.album_id.as_str() == "album-a")
        .map(|entry| entry.sync_seq)
        .collect();
    assert!(
        a_seqs.windows(2).any(|pair| pair[1] - pair[0] > 1),
        "the interleaved albums produced no gap, so this case is no longer testing anything"
    );
}

// ---------------------------------------------------------------------------------------
// Tombstones
// ---------------------------------------------------------------------------------------

/// A deletion reaches a reader that never saw the asset.
pub async fn a_tombstone_reaches_every_reader(index: &dyn AssetIndex) {
    let owner = OwnerId::new("tomb-owner");
    let (asset, published) = publish(index, "tomb", 1).await;

    let row = ok(
        index.tombstone(&asset, Timestamp::UNIX_EPOCH).await,
        "tombstone",
    )
    .expect("the row exists");
    assert_eq!(row.state, AssetState::Tombstoned);
    let deleted = row.sync_seq.expect("a retraction is a publishable change");
    assert!(deleted > published);

    let fresh = ok(index.feed_page(&owner, 0, 10).await, "page from the start");
    assert_eq!(fresh.len(), 1);
    assert_eq!(
        fresh[0].change,
        ChangeKind::Deleted,
        "a reader that never saw the asset must still be told it is gone"
    );

    // Tombstoning twice is idempotent: the asset's final word does not get a second number.
    let again = ok(
        index.tombstone(&asset, Timestamp::UNIX_EPOCH).await,
        "tombstone again",
    )
    .expect("the row exists");
    assert_eq!(again.sync_seq, Some(deleted));
}

/// A row nobody could see needs no retraction.
pub async fn tombstoning_a_pending_row_publishes_nothing(index: &dyn AssetIndex) {
    let owner = OwnerId::new("pendtomb-owner");
    let row = pending("pendtomb", 1);
    let asset = row.asset_id.clone();
    ok(index.reserve(row).await, "reserve");

    let tombstoned = ok(
        index.tombstone(&asset, Timestamp::UNIX_EPOCH).await,
        "tombstone",
    )
    .expect("the row exists");
    assert_eq!(tombstoned.state, AssetState::Tombstoned);
    assert_eq!(
        tombstoned.sync_seq, None,
        "an abandoned half-bundle consumed a sequence number nobody can use"
    );
    assert!(
        ok(index.feed_page(&owner, 0, 10).await, "page the feed").is_empty(),
        "a row no device ever saw was retracted to every device"
    );

    // The id is spent: a caller cannot reserve a tombstoned asset back into life.
    assert_eq!(
        ok(index.reserve(pending("pendtomb", 1)).await, "re-reserve"),
        Reservation::Joined(Box::new(tombstoned)),
        "re-reserving must return the tombstone rather than a fresh pending row"
    );
}

/// A blob that lands after the tombstone is held but publishes nothing.
pub async fn a_late_blob_does_not_revive_a_tombstone(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "late", 1).await;
    let deleted = ok(
        index.tombstone(&asset, Timestamp::UNIX_EPOCH).await,
        "tombstone",
    )
    .expect("the row exists")
    .sync_seq
    .expect("a retraction is publishable");

    assert_eq!(
        record(index, &asset, blob(BlobRole::Original, "late-o")).await,
        None,
        "a late original republished a deleted asset"
    );
    let row = ok(index.read(&asset).await, "read").expect("the row exists");
    assert_eq!(row.state, AssetState::Tombstoned);
    assert_eq!(row.sync_seq, Some(deleted));
    assert!(
        row.address_for(BlobRole::Original).is_some(),
        "the reference must still be held; GC decides what to do with the bytes, not this port"
    );
}

// ---------------------------------------------------------------------------------------
// Lookup
// ---------------------------------------------------------------------------------------

/// The duplicate lookup is scoped to owner *and* album, and both scopes carry weight.
pub async fn the_duplicate_lookup_is_scoped_to_owner_and_album(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "find", 1).await;
    let mine = OwnerId::new("find-owner");
    let theirs = OwnerId::new("find-other-owner");
    let album = AlbumId::new("find-album");
    let elsewhere = AlbumId::new("find-second-album");
    let held = address("findm1");

    assert_eq!(
        ok(
            index.find_by_address(&mine, &album, &held).await,
            "look up my blob"
        ),
        Some(asset.clone()),
    );
    assert_eq!(
        ok(
            index.find_by_address(&theirs, &album, &held).await,
            "look up another owner's blob"
        ),
        None,
        "answering across owners tells one account what another holds",
    );
    assert_eq!(
        ok(
            index.find_by_address(&mine, &elsewhere, &held).await,
            "look up my blob from another album"
        ),
        None,
        "the same bytes in a second album are not a duplicate: there is nothing to merge, \
         so the upload proceeds and the blob store deduplicates the ciphertext instead",
    );
    assert_eq!(
        ok(
            index
                .find_by_address(&mine, &album, &address("never-stored"))
                .await,
            "look up an unheld blob"
        ),
        None,
    );

    // The second album's copy is its own asset, and *it* is what a repeat upload there finds.
    let second = AssetId::new("find-second-asset");
    ok(
        index
            .reserve(PendingAsset {
                created_by: crate::store::UserId::new(mine.as_str()),
                asset_id: second.clone(),
                owner_id: mine.clone(),
                album_id: elsewhere.clone(),
                protocol_version: "2026-01-01".to_owned(),
                crypto_suite_id: 1,
                created_at: Timestamp::UNIX_EPOCH,
            })
            .await,
        "reserve the second album's row",
    );
    record(
        index,
        &second,
        BlobRecord {
            role: BlobRole::Metadata,
            address: held.clone(),
            size: 1024,
            manifest_sha256: None,
            named: None,
            amk_version: None,
            finalized_at: Timestamp::UNIX_EPOCH,
        },
    )
    .await;
    assert_eq!(
        ok(
            index.find_by_address(&mine, &elsewhere, &held).await,
            "look up the second album's copy"
        ),
        Some(second),
    );
    assert_eq!(
        ok(
            index.find_by_address(&mine, &album, &held).await,
            "look up the first album's copy"
        ),
        Some(asset),
        "the second album's row must not shadow the first album's answer",
    );
}

/// The serving lookup answers about liveness, and pending rows are not live.
pub async fn the_serving_lookup_ignores_unpublished_rows(index: &dyn AssetIndex) {
    let row = pending("serve-pending", 1);
    let asset = row.asset_id.clone();
    ok(index.reserve(row).await, "reserve a row");
    let held = address("servep1");
    record(index, &asset, blob(BlobRole::Provenance, "servep1")).await;

    assert_eq!(
        ok(index.find_reference(&held).await, "look up a pending blob"),
        None,
        "an asset in nobody's feed must not be fetchable by content address",
    );

    // Publishing it makes the same address a live reference.
    record(index, &asset, blob(BlobRole::Metadata, "servepm1")).await;
    let reference = ok(
        index.find_reference(&held).await,
        "look up a published blob",
    )
    .expect("a published asset's blob is a live reference");
    assert_eq!(reference.asset_id, asset);
    assert_eq!(reference.role, BlobRole::Provenance);
    assert_eq!(reference.state, AssetState::Visible);
}

/// A tombstone makes its blobs gone, and `original_held` rides along for the pending case.
pub async fn the_serving_lookup_reports_state_and_original_holding(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "serve-state", 1).await;
    let held = address("serve-statem1");

    let reference = ok(index.find_reference(&held).await, "look up a live blob")
        .expect("a published asset's blob is a live reference");
    assert_eq!(reference.state, AssetState::Visible);
    assert!(
        !reference.original_held,
        "no original has landed, and the reference must say so rather than imply it"
    );

    record(index, &asset, blob(BlobRole::Original, "serve-stateo1")).await;
    let reference = ok(
        index.find_reference(&address("serve-stateo1")).await,
        "look up an original",
    )
    .expect("the original is a live reference");
    assert!(reference.original_held);
    assert_eq!(reference.role, BlobRole::Original);

    ok(
        index.tombstone(&asset, Timestamp::UNIX_EPOCH).await,
        "tombstone",
    );
    let reference = ok(
        index.find_reference(&held).await,
        "look up a tombstoned blob",
    )
    .expect("the reference survives the tombstone; GC owns the bytes, not this port");
    assert_eq!(
        reference.state,
        AssetState::Tombstoned,
        "a deleted asset's blob is gone, not unknown",
    );
}

/// Deleting one asset must not take a shared blob's other holder with it.
pub async fn a_live_holder_outranks_a_deleted_one(index: &dyn AssetIndex) {
    let shared = address("serve-shared");
    let thumbnail = || BlobRecord {
        role: BlobRole::Derivative,
        address: shared.clone(),
        size: 1024,
        manifest_sha256: None,
        named: None,
        amk_version: None,
        finalized_at: Timestamp::UNIX_EPOCH,
    };

    let (first, _) = publish(index, "serve-shared", 1).await;
    let (second, _) = publish(index, "serve-shared", 2).await;
    record(index, &first, thumbnail()).await;
    record(index, &second, thumbnail()).await;

    ok(
        index.tombstone(&first, Timestamp::UNIX_EPOCH).await,
        "tombstone the first holder",
    );

    let reference = ok(index.find_reference(&shared).await, "look up a shared blob")
        .expect("a shared blob with a live holder is a live reference");
    assert_eq!(
        reference.asset_id, second,
        "deleting one asset made a blob another asset still holds unservable",
    );
    assert_eq!(reference.state, AssetState::Visible);
}

/// Bytes shared across unrelated owners are listed once per holder, live first (#462).
///
/// The serving path judges a caller against the holder it is entitled through, so the index
/// owes it every holder — with each one's own owner and album — rather than the one that sorts
/// first. A deleted holder stays in the list, after every live one, so an owner fetching their
/// own deleted asset is still told `410` while a stranger's live copy exists.
pub async fn a_shared_address_lists_every_holder_across_owners(index: &dyn AssetIndex) {
    let shared = address("serve-xown");
    let thumbnail = || BlobRecord {
        role: BlobRole::Derivative,
        address: shared.clone(),
        size: 1024,
        manifest_sha256: None,
        named: None,
        amk_version: None,
        finalized_at: Timestamp::UNIX_EPOCH,
    };

    // Three owners, three albums. `0` sorts first by asset id and is deleted; `a` and `b` are
    // live and sort in that order.
    let (deleted, _) = publish(index, "serve-xown-0", 1).await;
    let (first, _) = publish(index, "serve-xown-a", 1).await;
    let (second, _) = publish(index, "serve-xown-b", 1).await;
    for asset in [&deleted, &first, &second] {
        record(index, asset, thumbnail()).await;
    }
    ok(
        index.tombstone(&deleted, Timestamp::UNIX_EPOCH).await,
        "tombstone one holder",
    );
    // A pending row naming the same bytes is not a holder.
    let unpublished = pending("serve-xown-p", 1);
    let unpublished_id = unpublished.asset_id.clone();
    ok(index.reserve(unpublished).await, "reserve a row");
    record(index, &unpublished_id, thumbnail()).await;

    let references = ok(
        index.find_references(&shared).await,
        "list a shared blob's holders",
    );
    let listed: Vec<(&str, &str, &str, AssetState)> = references
        .iter()
        .map(|reference| {
            (
                reference.asset_id.as_str(),
                reference.owner_id.as_str(),
                reference.album_id.as_str(),
                reference.state,
            )
        })
        .collect();
    assert_eq!(
        listed,
        vec![
            (
                first.as_str(),
                "serve-xown-a-owner",
                "serve-xown-a-album",
                AssetState::Visible
            ),
            (
                second.as_str(),
                "serve-xown-b-owner",
                "serve-xown-b-album",
                AssetState::Visible
            ),
            (
                deleted.as_str(),
                "serve-xown-0-owner",
                "serve-xown-0-album",
                AssetState::Tombstoned
            ),
        ],
        "every published holder, live ones first, each under its own owner and album"
    );
    assert!(
        references
            .iter()
            .all(|reference| reference.role == BlobRole::Derivative),
        "each holder reports the role the address holds in its own bundle"
    );

    assert_eq!(
        ok(index.find_reference(&shared).await, "look up a shared blob")
            .map(|reference| reference.asset_id),
        Some(first),
        "the single-reference convenience is the first of the list"
    );
    assert!(
        ok(
            index.find_references(&address("serve-xown-none")).await,
            "list an unknown blob's holders"
        )
        .is_empty(),
        "an address nothing holds has no holders"
    );
}

// ---------------------------------------------------------------------------------------
// Lifecycle writes
// ---------------------------------------------------------------------------------------

/// A manifest hash from a seed, so a case can name one readably.
fn manifest(seed: u8) -> Hash32 {
    Hash32([seed; 32])
}

/// The chain head `asset` currently carries.
pub(crate) async fn head_of(index: &dyn AssetIndex, asset: &AssetId) -> Option<Hash32> {
    ok(index.read(asset).await, "read a row").and_then(|row| row.chain_head)
}

/// A lifecycle op for `case`'s asset `n`, chaining onto `prior` and producing `hash`.
pub(crate) fn op(
    case: &str,
    n: u32,
    action: OpAction,
    prior: Option<Hash32>,
    hash: Hash32,
) -> LifecycleOp {
    LifecycleOp {
        terms: crate::index::DeleteTerms::by_owner(&OwnerId::new(format!("{case}-owner"))),
        asset_id: AssetId::new(format!("{case}-asset-{n}")),
        owner_id: OwnerId::new(format!("{case}-owner")),
        album_id: AlbumId::new(format!("{case}-album")),
        action,
        manifest_hash: hash,
        prior_provenance_hash: prior,
        amk_version: 1,
        provenance: sized(&format!("{case}prov{n}")),
        original: None,
        metadata: None,
        releases: None,
        retention_until: None,
        at: Timestamp::UNIX_EPOCH,
    }
}

/// Publication establishes a chain head, and each op must name the one before it.
///
/// The head a `create` establishes is its **provenance blob's** content address: the manifest
/// is uploaded as that blob and never re-declared, so its address is the only handle the server
/// has on it. Every case here therefore starts from `publish`'s provenance seed rather than
/// from `None` — which is also what a real first lifecycle op does.
pub async fn a_lifecycle_write_extends_the_chain(index: &dyn AssetIndex) {
    let (asset, published) = publish(index, "op-chain", 1).await;
    let created = head_of(index, &asset).await;
    assert!(
        created.is_some(),
        "a published asset must carry the chain its first lifecycle op has to name"
    );
    let first = manifest(1);

    let OpOutcome::Applied { row, sync_seq } = ok(
        index
            .apply_op(op("op-chain", 1, OpAction::MetadataUpdate, created, first))
            .await,
        "apply the first op",
    ) else {
        panic!("a well-formed first op was not applied")
    };
    assert!(
        sync_seq > published,
        "a change must sit above the publication it changes, or a caught-up reader misses it"
    );
    assert_eq!(row.chain_head, Some(first));

    // A second op must name the first as its predecessor — naming the *create* again is the
    // shape a replayed old manifest takes.
    let second = manifest(2);
    let stale = ok(
        index
            .apply_op(op("op-chain", 1, OpAction::MetadataUpdate, created, second))
            .await,
        "apply an unchained op",
    );
    assert_eq!(
        stale,
        OpOutcome::StaleChain { head: Some(first) },
        "an op that does not name the stored head is invariant 17's stale revival",
    );

    let OpOutcome::Applied { row, .. } = ok(
        index
            .apply_op(op(
                "op-chain",
                1,
                OpAction::MetadataUpdate,
                Some(first),
                second,
            ))
            .await,
        "apply the chained op",
    ) else {
        panic!("an op chaining onto the head was not applied")
    };
    assert_eq!(row.chain_head, Some(second));
    let _ = asset;
}

/// The same manifest twice is one application and one sequence number.
pub async fn re_applying_a_manifest_is_a_replay(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "op-replay", 1).await;
    let created = head_of(index, &asset).await;
    let hash = manifest(3);
    let OpOutcome::Applied { sync_seq, .. } = ok(
        index
            .apply_op(op("op-replay", 1, OpAction::Delete, created, hash))
            .await,
        "apply",
    ) else {
        panic!("a well-formed op was not applied")
    };

    // The replay names the head it chained onto, which is *no longer* the head — which is
    // exactly why the idempotency check must run before invariant 17.
    assert_eq!(
        ok(
            index
                .apply_op(op("op-replay", 1, OpAction::Delete, created, hash))
                .await,
            "replay",
        ),
        OpOutcome::Replayed {
            sync_seq,
            album_seq: sync_seq,
        },
        "a lost acknowledgement must not cost a second sequence number, and must not be \
         answered as a stale chain — the client's only fault was not hearing the first answer",
    );
    assert_eq!(
        ok(
            index.head_seq(&OwnerId::new("op-replay-owner")).await,
            "head"
        ),
        sync_seq,
        "a replay minted a number"
    );
}

/// Two identical submissions racing produce one application and one replay.
///
/// The window this closes is not hypothetical: an adapter that checks its idempotency store,
/// then takes the asset's lock, has read *before* the lock and decided *after* it. Two clients
/// retrying the same manifest — or one client whose first attempt is still in flight when its
/// retry timer fires — both find nothing, and the loser then serializes behind a winner that has
/// meanwhile applied the very manifest it looked for.
///
/// Answering that loser from what it read before the lock is wrong twice over. It would fail
/// invariant 17 against a chain head the winner has just advanced, and report `StaleChain` to a
/// client whose manifest *was* applied — moments ago, by the winner — which is precisely the
/// answer `re_applying_a_manifest_is_a_replay` exists to forbid in the sequential case.
///
/// A single-process suite cannot force a particular interleaving, so this asserts the property
/// that holds under *every* interleaving: one `Applied`, one `Replayed`, the same sequence
/// number in both, and exactly one number minted.
pub async fn racing_identical_submissions_apply_once_and_replay_once(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "op-race", 1).await;
    let created = head_of(index, &asset).await;
    // A seed of its own. `applied_manifests` is keyed on the hash **globally**, not per asset —
    // which is the point of it — so a case that reused another case's manifest would be told
    // `Replayed` for a submission it had never made, and would take that for its own answer.
    let hash = manifest(41);
    let owner = OwnerId::new("op-race-owner");
    let before = ok(index.head_seq(&owner).await, "head");

    let (first, second) = tokio::join!(
        index.apply_op(op("op-race", 1, OpAction::Delete, created, hash)),
        index.apply_op(op("op-race", 1, OpAction::Delete, created, hash)),
    );
    let outcomes = [ok(first, "apply"), ok(second, "apply")];

    let applied: Vec<u64> = outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            OpOutcome::Applied { sync_seq, .. } => Some(*sync_seq),
            _ => None,
        })
        .collect();
    let replayed: Vec<u64> = outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            OpOutcome::Replayed { sync_seq, .. } => Some(*sync_seq),
            _ => None,
        })
        .collect();
    assert_eq!(
        applied.len(),
        1,
        "exactly one of two identical submissions applies, got {outcomes:?}"
    );
    assert_eq!(
        replayed.len(),
        1,
        "the other is a replay and never a stale chain, got {outcomes:?}"
    );
    assert_eq!(
        applied[0], replayed[0],
        "a replay reports the number the application minted"
    );

    assert_eq!(
        ok(index.head_seq(&owner).await, "head"),
        before.saturating_add(1),
        "two identical submissions cost one sequence number, not two"
    );
}

/// A delete tombstones, a restore un-tombstones, and both reach the feed.
pub async fn delete_and_restore_are_both_publishable_changes(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "op-cycle", 1).await;
    let created = head_of(index, &asset).await;
    let owner = OwnerId::new("op-cycle-owner");
    let deleted = manifest(4);
    let restored = manifest(5);

    let OpOutcome::Applied {
        row,
        sync_seq: at_delete,
    } = ok(
        index
            .apply_op(op("op-cycle", 1, OpAction::Delete, created, deleted))
            .await,
        "delete",
    )
    else {
        panic!("a delete was not applied")
    };
    assert_eq!(row.state, AssetState::Tombstoned);

    let OpOutcome::Applied {
        row,
        sync_seq: at_restore,
    } = ok(
        index
            .apply_op(op(
                "op-cycle",
                1,
                OpAction::TrashRestore,
                Some(deleted),
                restored,
            ))
            .await,
        "restore",
    )
    else {
        panic!("a restore was not applied")
    };
    assert_eq!(row.state, AssetState::Visible);
    assert!(at_restore > at_delete);

    // A reader who saw the asset before the delete sees the restore as an update, not as a
    // resurrection it has to guess at.
    let page = ok(index.feed_page(&owner, at_delete, 10).await, "page");
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].sync_seq, at_restore);
    assert_eq!(page[0].change, ChangeKind::Updated);
}

/// An epoch below the album's high-water mark is refused, whichever asset it arrives on.
pub async fn an_epoch_that_regresses_the_album_is_refused(index: &dyn AssetIndex) {
    let (first_asset, _) = publish(index, "op-epoch", 1).await;
    let (second_asset, _) = publish(index, "op-epoch", 2).await;

    let mut forward = op(
        "op-epoch",
        1,
        OpAction::MetadataUpdate,
        head_of(index, &first_asset).await,
        manifest(6),
    );
    forward.amk_version = 9;
    let OpOutcome::Applied { .. } = ok(index.apply_op(forward).await, "advance the epoch") else {
        panic!("an advancing epoch was refused")
    };

    // A *different* asset in the same album may not re-admit the epoch the album left behind.
    let mut backward = op(
        "op-epoch",
        2,
        OpAction::MetadataUpdate,
        head_of(index, &second_asset).await,
        manifest(7),
    );
    backward.amk_version = 8;
    assert_eq!(
        ok(index.apply_op(backward).await, "regress the epoch"),
        OpOutcome::AmkRegressed { stored: 9 },
        "invariant 18 is an album rule, so a stale asset must not be a way back to a retired \
         epoch",
    );
}

/// A create's row carries its manifest's album-key epoch, and that epoch counts toward the
/// album's high-water mark (#790).
///
/// The epoch rides the provenance blob, like the chain head: a member that is not the manifest
/// leaves it alone, and the row a rebuild would assemble from the same manifest is the row the
/// write path made. A row left at `0` would be reported by the integrity scrub as disagreeing
/// with the manifest it publishes, and would let a lifecycle op on a sibling asset re-admit an
/// epoch the album's own creates had already moved past.
pub async fn a_create_carries_its_manifests_epoch(index: &dyn AssetIndex) {
    let case = "create-epoch";
    // Published first, at epoch 0, so the create below is what moves the album's mark.
    let (sibling, _) = publish(index, case, 2).await;
    let row = pending(case, 1);
    let asset = row.asset_id.clone();
    ok(index.reserve(row).await, "reserve a row");

    // A non-manifest member says nothing about the epoch, even when it names one.
    let mut metadata = blob(BlobRole::Metadata, "create-epochm1");
    metadata.amk_version = Some(7);
    record(index, &asset, metadata).await;
    let stored = ok(index.read(&asset).await, "read the pending row").expect("the row exists");
    assert_eq!(
        stored.amk_version, 0,
        "only the manifest's own blob carries the manifest's epoch"
    );

    let mut provenance = blob(BlobRole::Provenance, "create-epochp1");
    provenance.amk_version = Some(3);
    let BlobOutcome::Recorded { row, minted } = ok(
        index.record_blob(&asset, provenance).await,
        "record the manifest",
    ) else {
        panic!("the manifest was not recorded")
    };
    assert!(minted.is_some(), "the index tier is complete");
    assert_eq!(
        row.amk_version, 3,
        "the returned row carries the epoch its manifest was sealed under"
    );
    let stored = ok(index.read(&asset).await, "read the published row").expect("the row exists");
    assert_eq!(
        stored.amk_version, 3,
        "the stored row agrees with the manifest"
    );

    // The create's epoch is the album's high-water mark: a sibling may not regress below it.
    let mut behind = op(
        case,
        2,
        OpAction::MetadataUpdate,
        head_of(index, &sibling).await,
        manifest(94),
    );
    behind.amk_version = 2;
    assert_eq!(
        ok(
            index.apply_op(behind).await,
            "regress below a create's epoch"
        ),
        OpOutcome::AmkRegressed { stored: 3 },
        "an epoch a create established is part of the album's history",
    );
}

/// A create whose manifest was written under an epoch below the album's high-water mark is
/// refused when the manifest lands, and leaves the row as it was (invariant 18).
///
/// The create-side half of [`an_epoch_that_regresses_the_album_is_refused`]: a removed writer
/// still holding a retired write-tier key must not be able to publish a *new* asset at that
/// epoch either. The same epoch as the mark is not a regression, and a member that is not the
/// manifest carries no epoch to refuse.
pub async fn a_create_below_the_albums_epoch_is_refused(index: &dyn AssetIndex) {
    let case = "create-epoch-regress";
    let (ahead, _) = publish(index, case, 1).await;
    let mut forward = op(
        case,
        1,
        OpAction::MetadataUpdate,
        head_of(index, &ahead).await,
        manifest(95),
    );
    forward.amk_version = 5;
    let OpOutcome::Applied { .. } = ok(index.apply_op(forward).await, "advance the epoch") else {
        panic!("an advancing epoch was refused")
    };

    let row = pending(case, 2);
    let asset = row.asset_id.clone();
    ok(index.reserve(row).await, "reserve a row");
    record(
        index,
        &asset,
        blob(BlobRole::Metadata, "create-epoch-regressm2"),
    )
    .await;

    let mut stale = blob(BlobRole::Provenance, "create-epoch-regressp2");
    stale.amk_version = Some(4);
    assert_eq!(
        ok(
            index.record_blob(&asset, stale).await,
            "record a stale manifest"
        ),
        BlobOutcome::AmkRegressed { stored: 5 },
        "a create may not publish an epoch the album has moved past",
    );
    let unchanged = ok(index.read(&asset).await, "read the refused row").expect("the row exists");
    assert_eq!(
        unchanged.state,
        AssetState::Pending,
        "nothing was published"
    );
    assert_eq!(unchanged.chain_head, None);
    assert_eq!(unchanged.amk_version, 0);
    assert!(
        unchanged.address_for(BlobRole::Provenance).is_none(),
        "the refused manifest is not referenced"
    );

    let mut current = blob(BlobRole::Provenance, "create-epoch-regressp2b");
    current.amk_version = Some(5);
    let BlobOutcome::Recorded { row, minted } = ok(
        index.record_blob(&asset, current).await,
        "record a current manifest",
    ) else {
        panic!("a manifest at the album's own epoch was refused")
    };
    assert!(minted.is_some(), "the index tier is complete");
    assert_eq!(row.amk_version, 5);
}

/// How many albums [`racing_epochs_in_one_album_are_decided_in_sequence_order`] races in.
///
/// One race is a coin toss for an adapter whose epoch check is not serialized per album; a
/// handful of independent albums, alternating which op is submitted first, makes the
/// interleaving that exposes it the likely outcome rather than the lucky one.
const EPOCH_RACE_ROUNDS: u8 = 16;

/// A manifest hash unique to one op of one epoch-race round.
///
/// [`manifest`]'s hashes are one byte repeated; these never are, so they cannot collide with
/// one, and `applied_manifests` is keyed on the hash globally.
fn race_manifest(round: u8, which: u8) -> Hash32 {
    let mut bytes = [0xE5; 32];
    bytes[0] = round;
    bytes[1] = which;
    Hash32(bytes)
}

/// Two ops on **different** assets of one album, racing across an epoch boundary, are decided
/// as if one ran entirely before the other.
///
/// Invariant 18 is an album rule, so the epoch an op is checked against is the album's high-water
/// mark — a fact no single asset row holds. An adapter that locks only the target asset reads
/// that mark with nothing stopping a concurrent op on a sibling from moving it: an op at epoch 1
/// and an op at epoch 2 both read 0, both pass, and the epoch-1 op can commit *after* the
/// epoch-2 one. A reader of the feed then sees the album step back to an epoch it had already
/// left — exactly what [`an_epoch_that_regresses_the_album_is_refused`] forbids sequentially.
///
/// No interleaving can be forced from here, so this asserts what holds under every serial
/// order: either the epoch-1 op is applied and sits **below** the epoch-2 op in the sequence,
/// or it arrived second and is refused against the epoch the album has moved to.
pub async fn racing_epochs_in_one_album_are_decided_in_sequence_order(index: &dyn AssetIndex) {
    for round in 0..EPOCH_RACE_ROUNDS {
        let case = format!("op-epoch-race-{round}");
        let (ahead_asset, _) = publish(index, &case, 1).await;
        let (behind_asset, _) = publish(index, &case, 2).await;

        let mut ahead = op(
            &case,
            1,
            OpAction::MetadataUpdate,
            head_of(index, &ahead_asset).await,
            race_manifest(round, 1),
        );
        ahead.amk_version = 2;
        let mut behind = op(
            &case,
            2,
            OpAction::MetadataUpdate,
            head_of(index, &behind_asset).await,
            race_manifest(round, 2),
        );
        behind.amk_version = 1;

        // Alternate which op is polled first, so neither submission order is the only one tried.
        let (ahead, behind) = if round % 2 == 0 {
            tokio::join!(index.apply_op(ahead), index.apply_op(behind))
        } else {
            let (behind, ahead) = tokio::join!(index.apply_op(behind), index.apply_op(ahead));
            (ahead, behind)
        };
        let ahead = ok(ahead, "apply the advancing op");
        let behind = ok(behind, "apply the trailing op");

        let OpOutcome::Applied {
            sync_seq: ahead_seq,
            ..
        } = ahead
        else {
            panic!("round {round}: an op advancing the album's epoch was refused: {ahead:?}")
        };
        match behind {
            OpOutcome::Applied {
                sync_seq: behind_seq,
                ..
            } => assert!(
                behind_seq < ahead_seq,
                "round {round}: the epoch-1 op was admitted at {behind_seq}, after the epoch-2 op \
                 at {ahead_seq} — the album's epoch went backwards in its own feed",
            ),
            OpOutcome::AmkRegressed { stored } => assert_eq!(
                stored, 2,
                "round {round}: a refusal names the epoch the album moved to"
            ),
            other => panic!("round {round}: the trailing op answered {other:?}"),
        }
    }
}

/// An op against somebody else's asset, a missing one, or an unpublished one is one answer.
pub async fn an_op_on_an_asset_that_is_not_the_callers_is_not_found(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "op-scope", 1).await;
    let created = head_of(index, &asset).await;

    let mut theirs = op("op-scope", 1, OpAction::Delete, created, manifest(8));
    theirs.owner_id = OwnerId::new("op-scope-other-owner");
    assert_eq!(
        ok(index.apply_op(theirs).await, "apply as another owner"),
        OpOutcome::NotFound,
    );

    let mut elsewhere = op("op-scope", 1, OpAction::Delete, created, manifest(9));
    elsewhere.album_id = AlbumId::new("op-scope-other-album");
    assert_eq!(
        ok(
            index.apply_op(elsewhere).await,
            "apply against another album"
        ),
        OpOutcome::NotFound,
        "the album is part of the address, not decoration",
    );

    let mut absent = op("op-scope", 99, OpAction::Delete, created, manifest(10));
    absent.asset_id = AssetId::new("op-scope-no-such-asset");
    assert_eq!(
        ok(index.apply_op(absent).await, "apply against nothing"),
        OpOutcome::NotFound,
    );

    // A reserved-but-unpublished row is also not found: an op against a half-finished upload is
    // a client bug about which asset, not about which manifest.
    let pending = pending("op-scope-pending", 1);
    let pending_id = pending.asset_id.clone();
    ok(index.reserve(pending).await, "reserve");
    let mut half = op("op-scope-pending", 1, OpAction::Delete, None, manifest(11));
    half.asset_id = pending_id;
    assert_eq!(
        ok(index.apply_op(half).await, "apply against a pending row"),
        OpOutcome::NotFound,
    );
    let _ = asset;
}

/// The size `row` records for its `role` reference, if it holds one.
fn size_for(row: &AssetRow, role: BlobRole) -> Option<u64> {
    row.blobs
        .iter()
        .find(|blob| blob.role == role)
        .map(|blob| blob.size)
}

/// Every lifecycle op records each blob it re-points at the size the op carried (#1128).
///
/// The sync feed serves a row's sizes verbatim, for a client to budget a fetch by and for a
/// federation puller to re-check invariant 4 against; a re-point that recorded `0` failed every
/// pull of an asset that had seen any op.
pub async fn every_lifecycle_op_records_its_blobs_at_their_sizes(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "op-size", 1).await;
    record(index, &asset, blob(BlobRole::Original, "op-size-o1")).await;

    let steps: [(OpAction, &str, Option<&str>, Option<&str>); 5] = [
        (
            OpAction::MetadataUpdate,
            "op-size-p2",
            Some("op-size-m2"),
            None,
        ),
        (OpAction::Derivative, "op-size-p3x", None, None),
        (OpAction::Delete, "op-size-p4xx", None, None),
        (OpAction::TrashRestore, "op-size-p5xxx", None, None),
        (
            OpAction::Replace,
            "op-size-p6xxxx",
            Some("op-size-m6xxxx"),
            Some("op-size-o6xxxxx"),
        ),
    ];
    // Manifest seeds no other case uses: the replay table is index-wide.
    for (n, (action, provenance, metadata, original)) in (140_u8..).zip(steps) {
        let mut step = op(
            "op-size",
            1,
            action,
            head_of(index, &asset).await,
            manifest(n),
        );
        step.provenance = sized(provenance);
        step.metadata = metadata.map(sized);
        step.original = original.map(sized);
        let outcome = ok(index.apply_op(step).await, "apply an op");
        assert!(
            matches!(outcome, OpOutcome::Applied { .. }),
            "{action:?} answered {outcome:?}"
        );

        let row = ok(index.read(&asset).await, "read").expect("the row exists");
        assert_eq!(
            size_for(&row, BlobRole::Provenance),
            Some(size_of(provenance)),
            "{action:?} records its manifest at the size it carried"
        );
        if let Some(metadata) = metadata {
            assert_eq!(
                size_for(&row, BlobRole::Metadata),
                Some(size_of(metadata)),
                "{action:?} records its metadata blob at the size it carried"
            );
        }
        if let Some(original) = original {
            assert_eq!(
                size_for(&row, BlobRole::Original),
                Some(size_of(original)),
                "{action:?} records its original at the size it carried"
            );
        }
        assert!(
            row.blobs.iter().all(|blob| blob.size > 0),
            "after {action:?} no reference is recorded at size 0: {:?}",
            row.blobs
        );
    }
}

/// A size repair fills in a reference recorded at size `0` and touches nothing else.
///
/// The `repair-sizes` pass's one write. It must never change an address or a non-zero size,
/// must not invent a `0`, and must answer the same on a second run — the properties that let an
/// operator run it twice, or beside a live server, without changing anything it should not.
pub async fn a_size_repair_fills_only_a_zero_size(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "size-fix", 1).await;
    // A re-point recorded at size 0 — what an op wrote before ops carried their sizes.
    let mut legacy = op(
        "size-fix",
        1,
        OpAction::MetadataUpdate,
        head_of(index, &asset).await,
        manifest(40),
    );
    legacy.provenance = OpBlob {
        address: address("size-fix-p2"),
        size: 0,
    };
    legacy.metadata = Some(OpBlob {
        address: address("size-fix-m2"),
        size: 0,
    });
    ok(index.apply_op(legacy).await, "apply a legacy op");
    record(index, &asset, blob(BlobRole::Original, "size-fix-o1")).await;
    let before = ok(index.read(&asset).await, "read").expect("the row exists");

    let repair = |role, seed: &'static str, size| {
        let asset = asset.clone();
        async move {
            ok(
                index
                    .repair_blob_size(&asset, role, &address(seed), size)
                    .await,
                "repair a size",
            )
        }
    };

    // Nothing that does not match a size-0 reference exactly writes.
    assert_eq!(
        repair(BlobRole::Provenance, "size-fix-other", 77).await,
        SizeRepair::Unchanged,
        "another address is not this reference"
    );
    assert_eq!(
        repair(BlobRole::Metadata, "size-fix-p2", 77).await,
        SizeRepair::Unchanged,
        "another role is not this reference"
    );
    assert_eq!(
        repair(BlobRole::Provenance, "size-fix-p2", 0).await,
        SizeRepair::Unchanged,
        "a repair to 0 writes nothing"
    );
    assert_eq!(
        repair(BlobRole::Original, "size-fix-o1", 77).await,
        SizeRepair::Unchanged,
        "a non-zero size is never changed"
    );
    assert_eq!(
        ok(index.read(&asset).await, "read").expect("the row exists"),
        before,
        "no refused repair changed the row"
    );

    assert_eq!(
        repair(BlobRole::Provenance, "size-fix-p2", 512).await,
        SizeRepair::Repaired
    );
    assert_eq!(
        repair(BlobRole::Metadata, "size-fix-m2", 256).await,
        SizeRepair::Repaired
    );
    let after = ok(index.read(&asset).await, "read").expect("the row exists");
    assert_eq!(size_for(&after, BlobRole::Provenance), Some(512));
    assert_eq!(size_for(&after, BlobRole::Metadata), Some(256));
    assert_eq!(
        size_for(&after, BlobRole::Original),
        size_for(&before, BlobRole::Original)
    );
    let addresses = |row: &AssetRow| {
        row.blobs
            .iter()
            .map(|blob| (blob.role, blob.address.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(addresses(&after), addresses(&before), "no address moved");
    // The repaired row moves to its owner's feed head, so a device that synced it at size 0
    // is sent it again.
    let owner = before.owner_id.clone();
    let moved = after.sync_seq.expect("a published row keeps a position");
    assert!(
        moved > before.sync_seq.expect("the row was published"),
        "a repair moves the row's feed position"
    );
    assert_eq!(
        moved,
        ok(index.head_seq(&owner).await, "head"),
        "the repaired row is the feed's head"
    );
    assert_eq!(
        AssetRow {
            blobs: before.blobs.clone(),
            sync_seq: before.sync_seq,
            album_seq: before.album_seq,
            ..after.clone()
        },
        before,
        "nothing but the sizes and the feed position changed"
    );

    // Idempotent: the same repair again, or a different size for the repaired reference, finds
    // nothing at 0.
    assert_eq!(
        repair(BlobRole::Provenance, "size-fix-p2", 512).await,
        SizeRepair::Unchanged
    );
    assert_eq!(
        repair(BlobRole::Provenance, "size-fix-p2", 9).await,
        SizeRepair::Unchanged
    );
    assert_eq!(
        ok(index.read(&asset).await, "read").expect("the row exists"),
        after
    );

    assert_eq!(
        ok(
            index
                .repair_blob_size(
                    &AssetId::new("size-fix-unknown"),
                    BlobRole::Provenance,
                    &address("size-fix-p2"),
                    512,
                )
                .await,
            "repair an unknown asset"
        ),
        SizeRepair::NotFound
    );
}

/// A lifecycle write **retains** the manifest it supersedes.
///
/// The provenance role moves; the manifest it moved off does not become an orphan. Two
/// documented capabilities rest on that — the scrub's chain walk, and the takedown rebuttal,
/// which answers an accusation with the user's own signed `delete` manifest — and both were
/// quietly lost while a re-point simply dropped the address.
pub async fn a_lifecycle_write_retains_the_manifest_it_supersedes(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "op-keep", 1).await;
    let first = ok(index.read(&asset).await, "read")
        .expect("the row exists")
        .address_for(BlobRole::Provenance)
        .cloned()
        .expect("publication landed a manifest");

    let mut update = op(
        "op-keep",
        1,
        OpAction::MetadataUpdate,
        head_of(index, &asset).await,
        manifest(31),
    );
    // Each link is its own object. `op` reuses one provenance address, and content addressing
    // means two identical manifests *are* one blob — so a case about a chain has to vary it, or
    // it is asserting about a single link twice.
    update.provenance = sized("op-keep-prov-2");
    ok(index.apply_op(update).await, "apply");

    let row = ok(index.read(&asset).await, "read").expect("the row exists");
    assert_ne!(
        row.address_for(BlobRole::Provenance),
        Some(&first),
        "the current manifest moved"
    );
    assert_eq!(
        row.superseded,
        vec![first.clone()],
        "and the one it moved off is retained, not dropped"
    );
    assert_eq!(
        ok(index.reference_count(&first).await, "count"),
        1,
        "a retained manifest is a reference, which is what keeps the collector off it"
    );
    assert!(
        !ok(index.let_go(&first).await, "ask what was let go"),
        "and one the asset has not let go of"
    );

    // A second write extends the record rather than replacing it: the chain is the whole point.
    let mut again = op(
        "op-keep",
        1,
        OpAction::MetadataUpdate,
        head_of(index, &asset).await,
        manifest(32),
    );
    again.provenance = sized("op-keep-prov-3");
    ok(index.apply_op(again).await, "apply");
    assert_eq!(
        ok(index.read(&asset).await, "read")
            .expect("the row exists")
            .superseded
            .len(),
        2,
        "oldest first, and every link kept"
    );

    // And the retention ends where the user's own signed delete said it would.
    let mut delete = op(
        "op-keep",
        1,
        OpAction::Delete,
        head_of(index, &asset).await,
        manifest(33),
    );
    delete.provenance = sized("op-keep-prov-4");
    delete.retention_until = Some(Timestamp::UNIX_EPOCH);
    ok(index.apply_op(delete).await, "delete");
    assert!(matches!(
        ok(index.purge(&asset, Timestamp::UNIX_EPOCH).await, "purge"),
        PurgeOutcome::Purged(_)
    ));
    assert_eq!(
        ok(index.reference_count(&first).await, "count after a purge"),
        0,
        "a purge is the close of the retention window, so the chain goes with the bytes"
    );
    assert!(
        ok(index.let_go(&first).await, "ask what was let go"),
        "and the purge says that it dropped the chain"
    );
}

/// A `replace` re-points the **original**, which is the role `record_blob` refuses to move.
///
/// The refusal is not softened by this: an *upload* that swapped the original would swap bytes
/// under a signature that still verifies against the old ones, and `BlobOutcome::Conflict` is
/// what stops it. A replace arrives with a manifest that chains onto the one it supersedes, and
/// that chain check is the difference between an authorized replacement and the defect — which
/// is why it is an `apply_op` and not a relaxed `record_blob`.
pub async fn a_replace_repoints_the_original_the_upload_path_may_not_move(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "op-repl", 1).await;
    // `publish` lands the index tier — the manifest and the metadata blob — because that is what
    // makes an asset visible. The original arrives afterwards, exactly as it does under a staged
    // upload, and it is the role this case is about.
    record(index, &asset, blob(BlobRole::Original, "op-repl-o1")).await;
    let before = ok(index.read(&asset).await, "read")
        .expect("the row exists")
        .address_for(BlobRole::Original)
        .cloned()
        .expect("the original landed");

    // The upload path cannot do this, and that is the property being contrasted.
    assert_eq!(
        ok(
            index
                .record_blob(&asset, blob(BlobRole::Original, "op-repl-newbytes"))
                .await,
            "record a second original"
        ),
        BlobOutcome::Conflict,
        "an upload may never re-point a singular role; only an authorized write may"
    );

    let mut replace = op(
        "op-repl",
        1,
        OpAction::Replace,
        head_of(index, &asset).await,
        manifest(77),
    );
    replace.original = Some(sized("op-repl-newbytes"));
    replace.metadata = Some(sized("op-repl-newmeta"));
    let sync_seq = match ok(index.apply_op(replace).await, "apply a replace") {
        OpOutcome::Applied { sync_seq, .. } => sync_seq,
        other => panic!("a replace answered {other:?}"),
    };

    let row = ok(index.read(&asset).await, "read").expect("the row exists");
    assert_eq!(
        row.address_for(BlobRole::Original),
        Some(&address("op-repl-newbytes")),
        "the asset holds the new bytes"
    );
    assert_ne!(row.address_for(BlobRole::Original), Some(&before));
    assert!(
        ok(index.let_go(&before).await, "ask what was let go"),
        "a replaced original is one the asset let go of"
    );
    assert!(
        !ok(
            index.let_go(&address("op-repl-newbytes")).await,
            "ask what was let go"
        ),
        "the one it holds now is not"
    );
    assert_eq!(
        row.address_for(BlobRole::Metadata),
        Some(&address("op-repl-newmeta"))
    );
    assert_eq!(row.chain_head, Some(manifest(77)));
    assert_eq!(
        row.state,
        AssetState::Visible,
        "a replace changes an asset's bytes and not its lifecycle state"
    );
    assert_eq!(row.sync_seq, Some(sync_seq));

    // And it is one write: a replace that does not chain onto the new head is refused, exactly
    // as any other lifecycle write is.
    let mut stale = op(
        "op-repl",
        1,
        OpAction::Replace,
        Some(manifest(1)),
        manifest(78),
    );
    stale.original = Some(sized("op-repl-newerbytes"));
    assert_eq!(
        ok(index.apply_op(stale).await, "apply a stale replace"),
        OpOutcome::StaleChain {
            head: Some(manifest(77))
        }
    );
}

/// A lifecycle write re-points the provenance blob, which is the one authorized way a singular
/// role moves.
pub async fn a_lifecycle_write_repoints_the_provenance_blob(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "op-prov", 1).await;
    let before = ok(index.read(&asset).await, "read")
        .expect("the row exists")
        .address_for(BlobRole::Provenance)
        .cloned()
        .expect("publication landed a provenance blob");

    let mut update = op(
        "op-prov",
        1,
        OpAction::MetadataUpdate,
        head_of(index, &asset).await,
        manifest(12),
    );
    update.metadata = Some(sized("op-prov-newmeta"));
    ok(index.apply_op(update).await, "apply");

    let row = ok(index.read(&asset).await, "read").expect("the row exists");
    let after = row
        .address_for(BlobRole::Provenance)
        .expect("the op landed a provenance blob");
    assert_ne!(
        after, &before,
        "the feed must serve the newest manifest, so the provenance reference moves with the \
         chain rather than being frozen at publication"
    );
    assert_eq!(
        row.address_for(BlobRole::Metadata),
        Some(&address("op-prov-newmeta")),
        "a metadata update that did not re-point the metadata blob updated nothing"
    );
    assert_eq!(
        ok(
            index.find_reference(&before).await,
            "look up the superseded manifest"
        )
        .map(|reference| (reference.asset_id, reference.role)),
        Some((asset, BlobRole::Provenance)),
        "the superseded manifest is still the asset's provenance record, not the current one"
    );
}

/// `edits` metadata updates of `case`'s asset, then the checkpoint that stands for them.
async fn edited(index: &dyn AssetIndex, case: &str, edits: u8) -> (AssetId, LifecycleOp) {
    let (asset, _) = publish(index, case, 1).await;
    for n in 1..=edits {
        let mut edit = op(
            case,
            1,
            OpAction::MetadataUpdate,
            head_of(index, &asset).await,
            hash_bytes(format!("{case}-{n}").as_bytes()),
        );
        edit.provenance = sized(&format!("{case}-edit-{n}"));
        assert!(matches!(
            ok(index.apply_op(edit).await, "edit"),
            OpOutcome::Applied { .. }
        ));
    }
    let row = ok(index.read(&asset).await, "read").expect("the row exists");
    let mut checkpoint = op(
        case,
        1,
        OpAction::MetadataUpdate,
        row.chain_head,
        hash_bytes(format!("{case}-checkpoint").as_bytes()),
    );
    checkpoint.provenance = sized(&format!("{case}-checkpoint"));
    checkpoint.releases = Some(Released {
        onto: row.chain_head.expect("a head"),
        records: row.chain().skip(1).cloned().collect(),
        missed: Vec::new(),
    });
    (asset, checkpoint)
}

/// A checkpoint takes the head and hands the records it releases to the collector, and only those.
/// Judged against another head than the row now has, it is stale and writes nothing.
pub async fn a_checkpoint_releases_the_records_it_was_judged_against(index: &dyn AssetIndex) {
    let (asset, mut checkpoint) = edited(index, "checkpoint", 4).await;
    let before = ok(index.read(&asset).await, "read").expect("the row exists");
    let released = checkpoint.releases.as_mut().expect("it releases");
    // One the server could not read is left out, and is kept.
    let unjudged = released.records.remove(1);
    let released = released.clone();

    let mut stale = checkpoint.clone();
    stale.releases = Some(Released {
        onto: hash_bytes(b"checkpoint-3"),
        records: released.records.clone(),
        missed: Vec::new(),
    });
    assert_eq!(
        ok(index.apply_op(stale).await, "a stale checkpoint"),
        OpOutcome::StaleChain {
            head: before.chain_head
        }
    );
    assert_eq!(ok(index.read(&asset).await, "read").as_ref(), Some(&before));

    let OpOutcome::Applied { row, .. } =
        ok(index.apply_op(checkpoint.clone()).await, "a checkpoint")
    else {
        panic!("the checkpoint applies");
    };
    let kept = vec![before.superseded[0].clone(), unjudged.clone()];
    assert_eq!(row.superseded, kept);
    assert_eq!(row.chain_head, Some(checkpoint.manifest_hash));
    assert_eq!(
        ok(index.read(&asset).await, "read").map(|row| row.superseded),
        Some(kept)
    );
    assert_eq!(ok(index.reference_count(&unjudged).await, "count"), 1);
    for gone in &released.records {
        assert_eq!(ok(index.reference_count(gone).await, "count"), 0);
        assert!(ok(index.let_go(gone).await, "let go"), "{gone}");
    }
    assert!(matches!(
        ok(index.apply_op(checkpoint).await, "again"),
        OpOutcome::Replayed { .. }
    ));
}

/// An index behind at a delete takes the checkpoint past it and its restore, and the asset is live
/// with nothing left to purge by, even when the delete's window has closed. After the purge there
/// is nothing to bring back.
pub async fn a_checkpoint_brings_back_an_asset_that_is_not_purged(index: &dyn AssetIndex) {
    for (case, purged) in [("checkpoint-behind", false), ("checkpoint-purged", true)] {
        let (asset, mut checkpoint) = edited(index, case, 1).await;
        let mut delete = op(
            case,
            1,
            OpAction::Delete,
            head_of(index, &asset).await,
            hash_bytes(format!("{case}-delete").as_bytes()),
        );
        delete.provenance = sized(&format!("{case}-delete"));
        delete.retention_until = Some(Timestamp::UNIX_EPOCH);
        let deleted = delete.manifest_hash;
        ok(index.apply_op(delete).await, "delete");
        assert!(
            matches!(
                ok(index.apply_op(checkpoint.clone()).await, "judged before it"),
                OpOutcome::StaleChain { .. }
            ),
            "a checkpoint judged before the delete landed"
        );
        checkpoint.releases.as_mut().expect("it releases").onto = deleted;
        if purged {
            let outcome = index.purge(&asset, Timestamp::UNIX_EPOCH).await;
            assert!(matches!(ok(outcome, "purge"), PurgeOutcome::Purged(_)));
            assert_eq!(
                ok(index.apply_op(checkpoint).await, "after the purge"),
                OpOutcome::RetentionElapsed {
                    retention_until: Timestamp::UNIX_EPOCH
                }
            );
            continue;
        }
        ok(index.apply_op(checkpoint).await, "a checkpoint");
        let row = ok(index.read(&asset).await, "read").expect("the row exists");
        assert_eq!(row.state, AssetState::Visible);
        assert_eq!(row.retention_until, None);
        assert_eq!(
            ok(index.purge(&asset, Timestamp::MAX).await, "purge"),
            PurgeOutcome::NotTombstoned
        );
    }
}

/// A hold deletes nothing, so a checkpoint of a held asset is taken and every record stays.
pub async fn a_checkpoint_releases_nothing_of_a_held_asset(index: &dyn AssetIndex) {
    let (asset, mut checkpoint) = edited(index, "checkpoint-hold", 2).await;
    let releases = checkpoint.releases.as_mut().expect("it releases");
    // One the row had not reached: the hold keeps that too.
    releases.missed = vec![sized("checkpoint-hold-missed").address];
    let held = [releases.records.clone(), releases.missed.clone()].concat();
    ok(
        index.set_hold(&asset, Some(ServingHold::LegalHold)).await,
        "hold",
    );
    let OpOutcome::Applied { row, .. } = ok(index.apply_op(checkpoint).await, "a checkpoint")
    else {
        panic!("the checkpoint applies");
    };
    assert_eq!(row.superseded[1..], held);
    let stored = ok(index.read(&asset).await, "read").expect("the row exists");
    assert_eq!(stored.superseded, row.superseded);
}

/// A superseded manifest is a **provenance reference** of the asset that moved past it (#1188),
/// in the asset's lifecycle state, until a purge drops the chain.
///
/// It is what lets a device first seeing an asset past its `create` fetch the records the feed's
/// latest one names by `prior_provenance_hash`, under the read authority that decides the live
/// record. Every holder is still listed, so a manifest two chains pass through names both.
pub async fn a_superseded_manifest_is_served_as_a_provenance_reference(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "serve-past", 1).await;
    let first = ok(index.read(&asset).await, "read")
        .expect("the row exists")
        .address_for(BlobRole::Provenance)
        .cloned()
        .expect("publication landed a manifest");

    let mut update = op(
        "serve-past",
        1,
        OpAction::MetadataUpdate,
        head_of(index, &asset).await,
        manifest(241),
    );
    update.provenance = sized("serve-past-prov-2");
    let outcome = ok(index.apply_op(update).await, "apply");
    assert!(
        matches!(outcome, OpOutcome::Applied { .. }),
        "the edit applies: {outcome:?}"
    );

    let references = ok(
        index.find_references(&first).await,
        "look up the first record",
    );
    assert_eq!(references.len(), 1, "{references:?}");
    let reference = &references[0];
    assert_eq!(reference.asset_id, asset);
    assert_eq!(reference.role, BlobRole::Provenance);
    assert_eq!(reference.state, AssetState::Visible);
    assert_eq!(
        reference.owner_id,
        pending("serve-past", 1).owner_id,
        "the reference carries the owner the read authority decides on"
    );
    assert_eq!(reference.album_id, pending("serve-past", 1).album_id);
    assert_eq!(
        reference.retention_until, None,
        "a live asset signed no window"
    );
    // The current manifest is still found in its own role, alongside.
    assert_eq!(
        ok(
            index.find_reference(&address("serve-past-prov-2")).await,
            "look up the current record"
        )
        .map(|reference| reference.role),
        Some(BlobRole::Provenance)
    );

    // A delete leaves the earlier records referenced, in the tombstone's state.
    let mut delete = op(
        "serve-past",
        1,
        OpAction::Delete,
        head_of(index, &asset).await,
        manifest(242),
    );
    delete.provenance = sized("serve-past-prov-3");
    delete.retention_until = Some(Timestamp::UNIX_EPOCH);
    ok(index.apply_op(delete).await, "delete");
    let reference = ok(index.find_reference(&first).await, "look up after a delete")
        .expect("a tombstone keeps its chain until the purge");
    assert_eq!(reference.state, AssetState::Tombstoned);
    assert_eq!(reference.role, BlobRole::Provenance);
    // The tombstone's reference carries the window its delete signed (#1192), and the window
    // is what decides whether its reader may still fetch it.
    assert_eq!(reference.retention_until, Some(Timestamp::UNIX_EPOCH));
    assert!(
        reference.readable_at(
            Timestamp::UNIX_EPOCH
                .checked_sub(jiff::SignedDuration::from_secs(1))
                .expect("in range")
        ),
        "inside the window the trashed asset is readable"
    );
    assert!(
        !reference.readable_at(Timestamp::UNIX_EPOCH),
        "at the deadline the window has closed"
    );

    // The purge closes the retention window, and the records stop being references with it.
    assert!(matches!(
        ok(index.purge(&asset, Timestamp::UNIX_EPOCH).await, "purge"),
        PurgeOutcome::Purged(_)
    ));
    assert!(
        ok(index.find_references(&first).await, "look up after a purge").is_empty(),
        "a purged chain is served by nobody"
    );
    assert!(
        ok(
            index.find_references(&address("serve-past-prov-2")).await,
            "look up a purged record"
        )
        .is_empty()
    );
}

/// Reference counting is a query over the rows, and a tombstone still references.
pub async fn references_are_counted_from_the_rows_that_name_them(index: &dyn AssetIndex) {
    let shared = address("refcount-shared");
    let (first, _) = publish(index, "refcount", 1).await;
    let (second, _) = publish(index, "refcount", 2).await;
    assert_eq!(
        ok(
            index.reference_count(&shared).await,
            "count an unheld address"
        ),
        0,
    );

    for asset in [&first, &second] {
        record(
            index,
            asset,
            BlobRecord {
                role: BlobRole::Derivative,
                address: shared.clone(),
                size: 16,
                manifest_sha256: None,
                named: None,
                amk_version: None,
                finalized_at: Timestamp::UNIX_EPOCH,
            },
        )
        .await;
    }
    assert_eq!(
        ok(
            index.reference_count(&shared).await,
            "count a shared address"
        ),
        2,
        "content addressing means one blob serves many assets, and the count is what stops the \
         collector treating the second holder as an orphan",
    );

    // A tombstone still references: deleting is not purging.
    let head = ok(index.read(&first).await, "read")
        .expect("the row exists")
        .chain_head;
    let deleted = ok(
        index
            .apply_op(op("refcount", 1, OpAction::Delete, head, manifest(20)))
            .await,
        "delete",
    );
    assert!(matches!(deleted, OpOutcome::Applied { .. }));
    assert_eq!(
        ok(index.reference_count(&shared).await, "count after a delete"),
        2,
        "trash still occupies storage, which is what makes it recoverable",
    );
}

/// A purge records every address it drops, for good, another asset's hold on it or not (#1372).
pub async fn a_purge_records_what_it_let_go(index: &dyn AssetIndex) {
    let shared = address("let-go-shared");
    let let_go = async |address: &ContentAddress| {
        ok(index.let_go(address).await, "ask what an asset let go")
    };
    assert!(!let_go(&shared).await, "nothing ever referenced it");

    let mut assets = Vec::new();
    for tag in [1, 2] {
        let (asset, _) = publish(index, "let-go", tag).await;
        record(index, &asset, blob(BlobRole::Original, "let-go-shared")).await;
        assets.push(asset);
    }
    for (tag, (asset, left)) in (1_u32..).zip(assets.iter().zip([1, 0])) {
        let row = ok(index.read(asset).await, "read").expect("the row exists");
        let held: Vec<ContentAddress> = row.references().cloned().collect();
        let mut delete = op(
            "let-go",
            tag,
            OpAction::Delete,
            row.chain_head,
            manifest(120 + u8::try_from(tag).expect("a small tag")),
        );
        delete.retention_until = Some(Timestamp::UNIX_EPOCH);
        delete.provenance = sized(&format!("let-go-delete-{tag}"));
        assert!(matches!(
            ok(index.apply_op(delete).await, "delete"),
            OpOutcome::Applied { .. }
        ));
        assert_eq!(let_go(&shared).await, tag > 1, "a delete drops nothing");
        assert!(matches!(
            ok(index.purge(asset, Timestamp::UNIX_EPOCH).await, "purge"),
            PurgeOutcome::Purged(_)
        ));
        for address in held.iter().chain([&shared]) {
            assert!(let_go(address).await, "the purge dropped {address}");
        }
        assert_eq!(
            ok(index.reference_count(&shared).await, "count"),
            left,
            "the record is of what was dropped, not of who still holds it"
        );
    }
}

/// What a rebuild says an asset let go is remembered beside what the index dropped itself, once or
/// again, and changes no reference.
pub async fn a_rebuild_records_what_was_let_go(index: &dyn AssetIndex) {
    let let_go = async |address: &ContentAddress| {
        ok(index.let_go(address).await, "ask what an asset let go")
    };
    let (asset, _) = publish(index, "record-let-go", 1).await;
    let row = ok(index.read(&asset).await, "read").expect("the row exists");
    let told: BTreeSet<ContentAddress> = ["told-one", "told-two"].map(address).into();
    let nothing = BTreeSet::new();
    for addresses in [&nothing, &told, &told] {
        ok(
            index.record_let_go(addresses).await,
            "record what was let go",
        );
    }
    for address in &told {
        assert!(let_go(address).await, "{address}");
        assert_eq!(ok(index.reference_count(address).await, "count"), 0);
    }
    for held in row.references() {
        assert!(!let_go(held).await, "{held} was never named");
    }
    assert_eq!(ok(index.read(&asset).await, "read"), Some(row));
}

/// Purging drops the references and keeps the tombstone.
pub async fn purging_drops_the_references_and_keeps_the_tombstone(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "purge", 1).await;
    let head = ok(index.read(&asset).await, "read")
        .expect("the row exists")
        .chain_head;
    let mut delete = op("purge", 1, OpAction::Delete, head, manifest(21));
    delete.retention_until = Some(Timestamp::UNIX_EPOCH);
    ok(index.apply_op(delete).await, "delete");

    let listed = ok(index.tombstoned(10).await, "list tombstones");
    assert!(
        listed.iter().any(|row| row.asset_id == asset),
        "a tombstoned row is the purge worker's input and has to be findable"
    );
    assert_eq!(
        listed
            .iter()
            .find(|row| row.asset_id == asset)
            .and_then(|row| row.retention_until),
        Some(Timestamp::UNIX_EPOCH),
        "the retention deadline rides on the row, because the purge reads it from there \
         rather than from a server policy",
    );

    let PurgeOutcome::Purged(purged) =
        ok(index.purge(&asset, Timestamp::UNIX_EPOCH).await, "purge")
    else {
        panic!("a tombstone past its deadline is purged");
    };
    assert!(purged.blobs.is_empty());
    assert_eq!(
        purged.state,
        AssetState::Tombstoned,
        "removing the row would make the deletion invisible to a client that has not synced \
         since it, rather than final",
    );
    assert!(
        !ok(
            index.tombstoned(10).await,
            "list tombstones after the purge"
        )
        .iter()
        .any(|row| row.asset_id == asset),
        "a purged tombstone holds nothing to purge; listing it again would re-report it on \
         every pass and, oldest first, starve a bounded pass of the tombstones still waiting",
    );
    assert_eq!(
        ok(
            index
                .purge(&AssetId::new("purge-no-such-asset"), Timestamp::UNIX_EPOCH)
                .await,
            "purge nothing"
        ),
        PurgeOutcome::Unknown,
    );
}

/// A purge re-checks, under the row's lock, that the row is still purgeable.
///
/// The worker lists tombstones from a snapshot and purges them one at a time. A restore that
/// commits in between must keep its bytes, so the index — not the listing — decides; and a
/// tombstone whose deadline is absent or not yet reached is never purged at all.
///
/// The restore that races is one the server accepted *before* the window closed (its `at` is
/// inside the floor), applied after the listing of a purge whose `now` is past it: the only
/// restore that can race a purge, since one accepted later is refused outright.
pub async fn a_purge_rechecks_state_and_retention_under_the_lock(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "purge-race", 1).await;
    let head = head_of(index, &asset).await;
    let mut delete = op("purge-race", 1, OpAction::Delete, head, manifest(91));
    delete.provenance = sized("purge-race-delete");
    delete.retention_until = Some(Timestamp::UNIX_EPOCH + jiff::SignedDuration::from_hours(1));
    let deleted = ok(index.apply_op(delete).await, "delete");
    assert!(matches!(deleted, OpOutcome::Applied { .. }), "{deleted:?}");

    // The worker's listing, taken before the restore.
    let listed = ok(index.tombstoned(10_000).await, "list tombstones");
    assert!(listed.iter().any(|row| row.asset_id == asset));

    // The restore commits between the listing and the purge.
    let mut restore = op(
        "purge-race",
        1,
        OpAction::TrashRestore,
        head_of(index, &asset).await,
        manifest(92),
    );
    restore.provenance = sized("purge-race-restore");
    let restored = ok(index.apply_op(restore).await, "restore");
    assert!(
        matches!(restored, OpOutcome::Applied { .. }),
        "{restored:?}"
    );
    let before = ok(index.read(&asset).await, "read").expect("the row exists");
    assert_eq!(before.state, AssetState::Visible);

    let later = Timestamp::UNIX_EPOCH + jiff::SignedDuration::from_hours(24 * 3650);
    assert_eq!(
        ok(index.purge(&asset, later).await, "purge a restored row"),
        PurgeOutcome::NotTombstoned,
    );
    let after = ok(index.read(&asset).await, "read").expect("the row exists");
    assert_eq!(
        after.blobs, before.blobs,
        "a restored asset keeps its bytes"
    );
    assert_eq!(after.superseded, before.superseded);
    for blob in &before.blobs {
        assert!(
            ok(index.reference_count(&blob.address).await, "count") > 0,
            "{} is still referenced, so no collection can sweep it",
            blob.address
        );
    }

    // A tombstone still inside its floor, and one with no floor, are retained.
    let (inside, _) = publish(index, "purge-floor", 1).await;
    let mut delete = op(
        "purge-floor",
        1,
        OpAction::Delete,
        head_of(index, &inside).await,
        manifest(93),
    );
    delete.retention_until = Some(later);
    let deleted = ok(index.apply_op(delete).await, "delete");
    assert!(matches!(deleted, OpOutcome::Applied { .. }), "{deleted:?}");
    assert_eq!(
        ok(
            index.purge(&inside, Timestamp::UNIX_EPOCH).await,
            "purge early"
        ),
        PurgeOutcome::Retained,
    );
    assert!(
        !ok(index.read(&inside).await, "read")
            .expect("row")
            .blobs
            .is_empty()
    );

    let (floorless, _) = publish(index, "purge-floorless", 1).await;
    ok(
        index.tombstone(&floorless, Timestamp::UNIX_EPOCH).await,
        "tombstone",
    );
    assert_eq!(
        ok(
            index.purge(&floorless, later).await,
            "purge a floorless tombstone"
        ),
        PurgeOutcome::Retained,
    );
    assert!(
        !ok(index.read(&floorless).await, "read")
            .expect("row")
            .blobs
            .is_empty()
    );
}

/// The row keeps who made the asset, and the window of a delete by anybody but them and the owner
/// is at least the album's. A second one moves nothing (#1578).
pub async fn only_the_creator_and_the_owner_shorten_a_window(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "windows", 1).await;
    let row = ok(index.read(&asset).await, "read").expect("the row exists");
    let creator = row.created_by.clone().expect("the creator is kept");
    let hour = Timestamp::UNIX_EPOCH + jiff::SignedDuration::from_hours(1);
    let days = 40;
    let terms = |by: UserId| super::DeleteTerms {
        by: Some(by),
        album_retention_secs: days * 24 * 60 * 60,
        min_retention_secs: 0,
    };
    let delete = |by: UserId, head, seed| {
        let mut delete = op("windows", 1, OpAction::Delete, head, manifest(seed));
        delete.retention_until = Some(hour);
        delete.terms = terms(by);
        delete
    };
    let albums = Timestamp::UNIX_EPOCH + jiff::SignedDuration::from_hours(40 * 24);

    let member = UserId::new("a member who made nothing");
    let mut head = row.chain_head;
    for seed in [24, 25] {
        let member = delete(member.clone(), head, seed);
        ok(index.apply_op(member).await, "delete");
        let row = ok(index.read(&asset).await, "read").expect("the row exists");
        assert_eq!(row.retention_until, Some(albums));
        head = row.chain_head;
    }
    ok(index.apply_op(delete(creator, head, 26)).await, "delete");
    let row = ok(index.read(&asset).await, "read").expect("the row exists");
    assert_eq!(
        row.retention_until,
        Some(hour),
        "the creator ends it sooner"
    );
}

/// A delete that asks for no time, by the owner, leaves the asset for the server's minimum: it is not
/// purged before, and a restore just before the end is taken.
pub async fn nobody_deletes_under_the_servers_minimum(index: &dyn AssetIndex) {
    let case = "minimum";
    let (asset, _) = publish(index, case, 1).await;
    let day = jiff::SignedDuration::from_hours(24);
    let end = Timestamp::UNIX_EPOCH + day * 7;
    let head = head_of(index, &asset).await;
    let mut delete = op(case, 1, OpAction::Delete, head, manifest(111));
    delete.retention_until = Some(Timestamp::UNIX_EPOCH);
    delete.terms.min_retention_secs = 7 * 24 * 60 * 60;
    ok(index.apply_op(delete).await, "delete");
    let row = ok(index.read(&asset).await, "read").expect("the row exists");
    assert_eq!(row.retention_until, Some(end));

    let early = end - jiff::SignedDuration::from_secs(1);
    assert_eq!(
        ok(index.purge(&asset, early).await, "purge early"),
        PurgeOutcome::Retained
    );
    let mut restore = op(
        case,
        1,
        OpAction::TrashRestore,
        row.chain_head,
        manifest(112),
    );
    restore.at = early;
    let restored = ok(index.apply_op(restore).await, "restore");
    assert!(
        matches!(restored, OpOutcome::Applied { .. }),
        "{restored:?}"
    );
}

/// A restore clears the retention floor.
pub async fn a_restore_clears_the_retention_floor(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "restore-floor", 1).await;
    let head = ok(index.read(&asset).await, "read")
        .expect("the row exists")
        .chain_head;
    let mut delete = op("restore-floor", 1, OpAction::Delete, head, manifest(22));
    // Inside the window: the restore below is accepted at the epoch, an hour before it closes.
    delete.retention_until = Some(Timestamp::UNIX_EPOCH + jiff::SignedDuration::from_hours(1));
    ok(index.apply_op(delete).await, "delete");

    let head = ok(index.read(&asset).await, "read")
        .expect("the row exists")
        .chain_head;
    ok(
        index
            .apply_op(op(
                "restore-floor",
                1,
                OpAction::TrashRestore,
                head,
                manifest(23),
            ))
            .await,
        "restore",
    );
    let row = ok(index.read(&asset).await, "read").expect("the row exists");
    assert_eq!(row.state, AssetState::Visible);
    assert_eq!(
        row.retention_until, None,
        "an asset back in the live set has no window left to run out"
    );
}

/// A `trash-restore` the server accepts at or after the tombstone's retention deadline is
/// refused, writing nothing and minting no number; and once a purge has committed, every
/// restore is refused, whenever it was stamped.
///
/// The window is the one [`super::purge_refusal`] closes: at the floor exactly, a purge is
/// admissible and a restore is not, so no instant admits both. A restore applied inside the
/// window and retried after it is still a replay, a tombstone with no floor stays restorable,
/// and an op that is not a restore is not refused for the window.
pub async fn a_restore_after_the_retention_window_is_refused(index: &dyn AssetIndex) {
    let floor = Timestamp::UNIX_EPOCH + jiff::SignedDuration::from_hours(1);
    let after_floor = floor + jiff::SignedDuration::from_hours(1);

    let (asset, _) = publish(index, "restore-late", 1).await;
    let mut delete = op(
        "restore-late",
        1,
        OpAction::Delete,
        head_of(index, &asset).await,
        manifest(101),
    );
    delete.provenance = sized("restore-late-delete");
    delete.retention_until = Some(floor);
    let deleted = ok(index.apply_op(delete).await, "delete");
    assert!(matches!(deleted, OpOutcome::Applied { .. }), "{deleted:?}");
    let before = ok(index.read(&asset).await, "read").expect("the row exists");

    // At the floor exactly: the window has closed.
    let mut late = op(
        "restore-late",
        1,
        OpAction::TrashRestore,
        before.chain_head,
        manifest(102),
    );
    late.provenance = sized("restore-late-restore");
    late.at = floor;
    assert_eq!(
        ok(index.apply_op(late.clone()).await, "restore at the floor"),
        OpOutcome::RetentionElapsed {
            retention_until: floor
        },
    );
    assert_eq!(
        ok(index.read(&asset).await, "read").expect("the row exists"),
        before,
        "a refused restore writes nothing: the row stays a tombstone with its floor, its head \
         and its number",
    );
    // Recorded nowhere, so resending it is refused again rather than answered as a replay.
    assert_eq!(
        ok(index.apply_op(late).await, "resend the late restore"),
        OpOutcome::RetentionElapsed {
            retention_until: floor
        },
    );

    // An op that is not a restore is not the window's to refuse, and the number it takes is
    // the one after the delete's: the refusals minted none.
    let mut touch = op(
        "restore-late",
        1,
        OpAction::MetadataUpdate,
        before.chain_head,
        manifest(103),
    );
    touch.provenance = sized("restore-late-touch");
    touch.at = after_floor;
    let OpOutcome::Applied { row, sync_seq } = ok(
        index.apply_op(touch).await,
        "metadata update past the floor",
    ) else {
        panic!("a metadata update to a tombstone is not refused for the window");
    };
    assert_eq!(row.state, AssetState::Tombstoned);
    assert_eq!(row.retention_until, Some(floor));
    assert_eq!(
        Some(sync_seq),
        before.sync_seq.map(|seq| seq + 1),
        "no refused restore consumed a sequence number",
    );

    // After the purge commits, a restore is refused and cannot revive a row whose references
    // are gone — even one the server stamped inside the window, which reached the row lock only
    // after the purge did.
    assert!(matches!(
        ok(index.purge(&asset, floor).await, "purge at the floor"),
        PurgeOutcome::Purged(_)
    ));
    let purged = ok(index.read(&asset).await, "read").expect("the tombstone stays");
    let mut revive = op(
        "restore-late",
        1,
        OpAction::TrashRestore,
        purged.chain_head,
        manifest(104),
    );
    revive.provenance = sized("restore-late-revive");
    revive.at = Timestamp::UNIX_EPOCH;
    assert_eq!(
        ok(index.apply_op(revive).await, "restore a purged row"),
        OpOutcome::RetentionElapsed {
            retention_until: floor
        },
    );
    let still = ok(index.read(&asset).await, "read").expect("the tombstone stays");
    assert_eq!(still, purged, "a purged asset stays purged");
    assert_eq!(still.state, AssetState::Tombstoned);
    assert!(still.blobs.is_empty());

    // A restore applied inside the window, retried after it closed, is the same op arriving
    // twice: a replay, not a refusal.
    let (inside, _) = publish(index, "restore-inside", 1).await;
    let mut delete = op(
        "restore-inside",
        1,
        OpAction::Delete,
        head_of(index, &inside).await,
        manifest(105),
    );
    delete.provenance = sized("restore-inside-delete");
    delete.retention_until = Some(floor);
    let deleted = ok(index.apply_op(delete).await, "delete");
    assert!(matches!(deleted, OpOutcome::Applied { .. }), "{deleted:?}");
    let mut restore = op(
        "restore-inside",
        1,
        OpAction::TrashRestore,
        head_of(index, &inside).await,
        manifest(106),
    );
    restore.provenance = sized("restore-inside-restore");
    let OpOutcome::Applied { sync_seq, .. } =
        ok(index.apply_op(restore.clone()).await, "restore inside")
    else {
        panic!("a restore inside the window is applied");
    };
    restore.at = after_floor;
    assert_eq!(
        ok(index.apply_op(restore).await, "retry after the floor"),
        OpOutcome::Replayed {
            sync_seq,
            album_seq: sync_seq,
        },
    );

    // A tombstone with no floor has no window to close.
    let (floorless, _) = publish(index, "restore-floorless", 1).await;
    let mut delete = op(
        "restore-floorless",
        1,
        OpAction::Delete,
        head_of(index, &floorless).await,
        manifest(107),
    );
    delete.provenance = sized("restore-floorless-delete");
    let deleted = ok(index.apply_op(delete).await, "delete without a floor");
    assert!(matches!(deleted, OpOutcome::Applied { .. }), "{deleted:?}");
    let mut restore = op(
        "restore-floorless",
        1,
        OpAction::TrashRestore,
        head_of(index, &floorless).await,
        manifest(108),
    );
    restore.provenance = sized("restore-floorless-restore");
    restore.at = after_floor;
    assert!(matches!(
        ok(
            index.apply_op(restore).await,
            "restore a floorless tombstone"
        ),
        OpOutcome::Applied { .. }
    ));
}

/// Run every case against `index`, in order.
/// A serving hold is placed, reported on every reference, and lifted.
///
/// Three separate claims, and the third is the one a takedown's reversibility rests
/// on: a lifted hold leaves the row exactly as it was, because the hold never touched the
/// state, the blobs or the feed position in the first place.
pub async fn a_serving_hold_is_placed_reported_and_lifted(index: &dyn AssetIndex) {
    let (asset, _) = publish(index, "takedown", 1).await;
    let metadata = address("takedownm1");
    record(index, &asset, blob(BlobRole::Original, "takedowno1")).await;

    let before = ok(index.read(&asset).await, "read the row").expect("the asset exists");
    assert_eq!(before.hold, None, "a published asset is under no hold");

    assert_eq!(
        ok(
            index.set_hold(&asset, Some(ServingHold::Takedown)).await,
            "place a takedown",
        ),
        HoldOutcome::Applied
    );
    assert_eq!(
        ok(
            index.set_hold(&asset, Some(ServingHold::Takedown)).await,
            "re-place the same takedown",
        ),
        HoldOutcome::Unchanged,
        "re-applying a takedown is not a second takedown, and a moderation log must not say it was",
    );

    // Every blob of the asset carries the hold, because the hold is the asset's.
    for held in [&metadata, &address("takedowno1")] {
        let reference = ok(index.find_reference(held).await, "look up a held blob")
            .expect("a hold does not remove the reference");
        assert_eq!(reference.hold, Some(ServingHold::Takedown));
    }

    let during = ok(index.read(&asset).await, "read the held row").expect("the asset exists");
    assert_eq!(
        during.state, before.state,
        "a hold is a serving constraint; it must not move the asset's lifecycle state",
    );
    assert_eq!(
        during.blobs, before.blobs,
        "a takedown is not a destruction: every blob reference survives it",
    );
    assert_eq!(
        during.sync_seq, before.sync_seq,
        "a hold publishes nothing; it is invisible to the feed",
    );

    // A legal hold replaces a takedown rather than stacking with it.
    assert_eq!(
        ok(
            index.set_hold(&asset, Some(ServingHold::LegalHold)).await,
            "escalate to a legal hold",
        ),
        HoldOutcome::Applied
    );

    assert_eq!(
        ok(index.set_hold(&asset, None).await, "lift the hold"),
        HoldOutcome::Applied
    );
    assert_eq!(
        ok(index.set_hold(&asset, None).await, "lift it again"),
        HoldOutcome::Unchanged
    );

    let after = ok(index.read(&asset).await, "read the freed row").expect("the asset exists");
    assert_eq!(after.hold, None);
    assert_eq!(
        after.blobs, before.blobs,
        "lifting restores serving and nothing else, because nothing else changed",
    );
    let reference = ok(
        index.find_reference(&metadata).await,
        "look up a freed blob",
    )
    .expect("the reference is still live");
    assert_eq!(reference.hold, None);
}

/// A hold on an asset that does not exist is `NotFound`, not a silently created row.
pub async fn holding_an_unknown_asset_is_not_found(index: &dyn AssetIndex) {
    assert_eq!(
        ok(
            index
                .set_hold(&AssetId::new("hold-nobody"), Some(ServingHold::Takedown))
                .await,
            "hold a stranger",
        ),
        HoldOutcome::NotFound
    );
}

// ---------------------------------------------------------------------------------------
// The scrub's walk
// ---------------------------------------------------------------------------------------

/// Every row is walked, whatever its state, and the walk resumes where it stopped.
///
/// The scrub's input, and it was uncovered until the Postgres adapter arrived — which is
/// exactly the shape of gap a shared suite exists to close. Two properties, and both are the
/// port's own words:
///
/// - *"Every row, whatever its state. A scrub that skipped pending or tombstoned rows would
///   skip exactly the rows a half-finished write leaves behind."*
/// - *"an interrupted pass resumes where it stopped rather than starting over — which for a
///   store worth scrubbing is the difference between a check that finishes and one that never
///   does."*
pub async fn the_row_walk_covers_every_state_and_resumes(index: &dyn AssetIndex) {
    // One row in each state, so a filter on state would drop one of them.
    let pending_only = pending("walk", 1);
    let unseen = pending_only.asset_id.clone();
    ok(index.reserve(pending_only).await, "reserve a pending row");
    let (visible, _) = publish(index, "walk", 2).await;
    let (deleted, _) = publish(index, "walk", 3).await;
    ok(
        index.tombstone(&deleted, Timestamp::UNIX_EPOCH).await,
        "tombstone a row",
    );

    for page_size in [1_usize, 2, 50] {
        let mut cursor: Option<AssetId> = None;
        let mut seen: Vec<AssetId> = Vec::new();
        loop {
            let page = ok(
                index.rows(cursor.as_ref(), page_size).await,
                "walk the asset rows",
            );
            if page.is_empty() {
                break;
            }
            assert!(
                page.len() <= page_size,
                "a page of {} exceeded the requested {page_size}",
                page.len()
            );
            for row in &page {
                if let Some(previous) = seen.last() {
                    assert!(
                        &row.asset_id > previous,
                        "the walk went backwards: {} came after {previous}",
                        row.asset_id
                    );
                }
                seen.push(row.asset_id.clone());
            }
            cursor = page.last().map(|row| row.asset_id.clone());
        }

        for expected in [&unseen, &visible, &deleted] {
            assert!(
                seen.contains(expected),
                "the walk at page size {page_size} missed {expected}; a scrub that skips a \
                 pending or tombstoned row skips exactly the rows a half-finished write leaves \
                 behind"
            );
        }
        let mut unique = seen.clone();
        unique.dedup();
        assert_eq!(
            unique.len(),
            seen.len(),
            "the walk at page size {page_size} returned a row twice"
        );
    }
}

/// The walk's order is the identifier's own byte order, not a locale's.
///
/// Asset ids are the manifest's client-chosen `file_id`, so they are full of punctuation and are
/// not a shape the suite gets to pick. A backend ordering them under a locale collation — which
/// is what `en_US.utf8` does, ignoring `-` at the primary level — walks them in a different
/// order from the deterministic double, and a cursor handed between the two skips rows. The
/// three ids below are the smallest set where byte order and a punctuation-ignoring collation
/// disagree.
pub async fn the_row_walk_orders_by_the_identifiers_own_bytes(index: &dyn AssetIndex) {
    let ids = ["walkord-a-b", "walkord-ab", "walkord-a-c"];
    for id in ids {
        let mut row = pending("walkord", 0);
        row.asset_id = AssetId::new(id);
        ok(index.reserve(row).await, "reserve a row");
    }

    // Started just below the three ids rather than at the beginning: the suite shares one index
    // across its cases, so a fixed page from the start would stop reaching them as cases grow.
    let floor = AssetId::new("walkord");
    let walked: Vec<String> = ok(index.rows(Some(&floor), 100).await, "walk the asset rows")
        .into_iter()
        .filter(|row| row.asset_id.as_str().starts_with("walkord-"))
        .map(|row| row.asset_id.as_str().to_owned())
        .collect();
    let mut expected: Vec<String> = ids.iter().map(|id| (*id).to_owned()).collect();
    expected.sort();
    assert_eq!(
        walked, expected,
        "the walk must order asset ids by their bytes, so a cursor means the same thing to \
         every adapter"
    );
}

/// An album page carries the album's own sequence, which nothing outside the album consumes.
///
/// The page, its resumption and its head say nothing about what the owner published elsewhere:
/// the numbers are 1, 2, … whatever lands in other albums between and after them.
pub async fn an_album_page_carries_the_albums_own_sequence(index: &dyn AssetIndex) {
    let owner = OwnerId::new("albumpage-owner");
    let shared = AlbumId::new("albumpage-shared");
    let private = AlbumId::new("albumpage-private");
    let mut in_shared = Vec::new();
    for (n, album) in [(1_u32, &shared), (2, &private), (3, &shared), (4, &private)] {
        let row = PendingAsset {
            created_by: crate::store::UserId::new(owner.as_str()),
            asset_id: AssetId::new(format!("albumpage-asset-{n}")),
            owner_id: owner.clone(),
            album_id: album.clone(),
            protocol_version: "2026-01-01".to_owned(),
            crypto_suite_id: 1,
            created_at: Timestamp::UNIX_EPOCH,
        };
        let asset = row.asset_id.clone();
        ok(index.reserve(row).await, "reserve a row");
        record(
            index,
            &asset,
            blob(BlobRole::Provenance, &format!("albumpage-p{n}")),
        )
        .await;
        let seq = record(
            index,
            &asset,
            blob(BlobRole::Metadata, &format!("albumpage-m{n}")),
        )
        .await
        .expect("landing the index tier publishes");
        assert_eq!(
            seq,
            u64::from(n),
            "the owner's own sequence counts every album"
        );
        if album == &shared {
            in_shared.push(u64::try_from(in_shared.len() + 1).expect("a small count"));
        }
    }

    let page = ok(
        index.album_feed_page(&owner, &shared, 0, 10).await,
        "page an album",
    );
    assert_eq!(
        page.iter().map(|entry| entry.sync_seq).collect::<Vec<_>>(),
        in_shared,
        "nothing the owner published elsewhere consumed one of the album's numbers"
    );
    assert!(page.iter().all(|entry| entry.album_id == shared));
    assert_eq!(
        ok(
            index.album_head_seq(&owner, &shared).await,
            "read an album head"
        ),
        in_shared[1],
        "the head is the album's last entry, whatever the owner minted elsewhere since"
    );
    // Resuming past the first shared entry yields exactly the second.
    let resumed = ok(
        index
            .album_feed_page(&owner, &shared, in_shared[0], 10)
            .await,
        "resume an album page",
    );
    assert_eq!(resumed.len(), 1);
    assert_eq!(resumed[0].sync_seq, in_shared[1]);
    // And a bounded page is bounded.
    assert_eq!(
        ok(
            index.album_feed_page(&owner, &shared, 0, 1).await,
            "page one"
        )
        .len(),
        1
    );

    // A row another account filed under the *same* album id is not this album's: the page is
    // bound to the owner the album record names, which is what the index is keyed on.
    let squatter = OwnerId::new("albumpage-squatter");
    let row = PendingAsset {
        created_by: crate::store::UserId::new(squatter.as_str()),
        asset_id: AssetId::new("albumpage-asset-squat"),
        owner_id: squatter.clone(),
        album_id: shared.clone(),
        protocol_version: "2026-01-01".to_owned(),
        crypto_suite_id: 1,
        created_at: Timestamp::UNIX_EPOCH,
    };
    ok(index.reserve(row).await, "reserve a row");
    record(
        index,
        &AssetId::new("albumpage-asset-squat"),
        blob(BlobRole::Provenance, "albumpage-ps"),
    )
    .await;
    record(
        index,
        &AssetId::new("albumpage-asset-squat"),
        blob(BlobRole::Metadata, "albumpage-ms"),
    )
    .await;
    assert_eq!(
        ok(
            index.album_feed_page(&owner, &shared, 0, 10).await,
            "page an album"
        )
        .len(),
        2,
        "another owner's row under the same album id is not on this owner's album page"
    );
    assert_eq!(
        ok(
            index.album_head_seq(&owner, &shared).await,
            "read an album head"
        ),
        in_shared[1]
    );

    // Every later change takes the album's next number too, and the change kind is judged in
    // the album's numbers: a reader past the first publication sees an update.
    let first = AssetId::new("albumpage-asset-1");
    let update = LifecycleOp {
        terms: crate::index::DeleteTerms::by_owner(&owner),
        asset_id: first.clone(),
        owner_id: owner.clone(),
        album_id: shared.clone(),
        ..op(
            "albumpage",
            1,
            OpAction::Delete,
            head_of(index, &first).await,
            capsule_core::crypto::hash::hash_bytes(b"albumpage-delete"),
        )
    };
    ok(index.apply_op(update).await, "apply");
    let after = ok(
        index.album_feed_page(&owner, &shared, 2, 10).await,
        "resume an album page",
    );
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].sync_seq, 3);
    assert_eq!(after[0].asset_id, first);
    let row = ok(index.read(&first).await, "read").expect("the row exists");
    assert_eq!(row.position(), Some(FeedPosition { owner: 5, album: 3 }));
    assert_eq!((row.first_seq, row.album_first_seq), (Some(1), Some(1)));
    let late = AssetId::new("albumpage-asset-3");
    record(index, &late, blob(BlobRole::Original, "albumpage-o3")).await;
    let seen = ok(
        index.album_feed_page(&owner, &shared, 3, 10).await,
        "resume an album page",
    );
    assert_eq!(seen[0].sync_seq, 4);
    assert_eq!(seen[0].change, ChangeKind::Updated);

    // An album nothing was filed into: empty, head zero — not an error.
    let unknown = AlbumId::new("albumpage-unknown");
    assert!(
        ok(
            index.album_feed_page(&owner, &unknown, 0, 10).await,
            "page an unknown album"
        )
        .is_empty()
    );
    assert_eq!(
        ok(
            index.album_head_seq(&owner, &unknown).await,
            "head of an unknown album"
        ),
        0
    );
}

// ---------------------------------------------------------------------------------------
// The blobs a manifest names
// ---------------------------------------------------------------------------------------

/// A create's manifest for `case`, naming the original and metadata blobs `seed`ed as given.
fn naming(case: &str, original: &str, metadata: &str) -> BlobRecord {
    BlobRecord {
        named: Some(NamedBlobs {
            original: Some(address(original)),
            metadata: Some(address(metadata)),
        }),
        ..blob(BlobRole::Provenance, &format!("{case}-p"))
    }
}

/// Whichever of a manifest and a blob it names lands second is compared with the first, in both
/// roles and in either order; the refusal writes nothing, and the named blob is still admitted.
pub async fn a_blob_its_manifest_does_not_name_is_refused_in_either_order(index: &dyn AssetIndex) {
    for (n, role) in [BlobRole::Original, BlobRole::Metadata]
        .into_iter()
        .enumerate()
    {
        for manifest_first in [true, false] {
            let case = format!("named-{n}-{manifest_first}");
            let row = pending(&case, 1);
            let asset = row.asset_id.clone();
            ok(index.reserve(row).await, "reserve");
            let (right, wrong) = (format!("{case}-right"), format!("{case}-wrong"));
            let manifest = match role {
                BlobRole::Original => naming(&case, &right, &format!("{case}-m")),
                _ => naming(&case, &format!("{case}-o"), &right),
            };
            let (first, second) = if manifest_first {
                (manifest.clone(), blob(role, &wrong))
            } else {
                (blob(role, &wrong), manifest.clone())
            };
            record(index, &asset, first).await;
            let before = ok(index.read(&asset).await, "read");
            assert_eq!(
                ok(index.record_blob(&asset, second).await, "record"),
                BlobOutcome::NotNamed(role),
                "{case}"
            );
            assert_eq!(ok(index.read(&asset).await, "read"), before, "{case}");
            if manifest_first {
                record(index, &asset, blob(role, &right)).await;
            }
        }
    }
}

/// An op that re-points a named role moves the name with it: the replaced blob's own address is
/// what a later blob is compared with.
pub async fn a_lifecycle_write_moves_the_names_it_repoints(index: &dyn AssetIndex) {
    let case = "named-op";
    let row = pending(case, 1);
    let asset = row.asset_id.clone();
    ok(index.reserve(row).await, "reserve");
    record(index, &asset, naming(case, "named-op-o", "named-op-m")).await;
    record(index, &asset, blob(BlobRole::Metadata, "named-op-m")).await;
    let mut update = op(
        case,
        1,
        OpAction::MetadataUpdate,
        head_of(index, &asset).await,
        capsule_core::crypto::hash::hash_bytes(b"named-op-update"),
    );
    update.metadata = Some(sized("named-op-m2"));
    ok(index.apply_op(update).await, "apply");
    let held = ok(index.read(&asset).await, "read").expect("the row exists");
    assert_eq!(
        held.named,
        Some(NamedBlobs {
            original: Some(address("named-op-o")),
            metadata: Some(address("named-op-m2")),
        })
    );
    // The original is still awaited, and still the one the create named.
    assert_eq!(
        ok(
            index
                .record_blob(&asset, blob(BlobRole::Original, "named-op-other"))
                .await,
            "record"
        ),
        BlobOutcome::NotNamed(BlobRole::Original)
    );
    record(index, &asset, blob(BlobRole::Original, "named-op-o")).await;
}

// ---------------------------------------------------------------------------------------
// Custody: the rows and the receipt are one write (#693)
// ---------------------------------------------------------------------------------------

/// The draft a finalization of `upload` against `case`'s asset `n` hands the index.
pub(crate) fn draft(case: &str, n: u32, upload: &str, record: &BlobRecord) -> ReceiptDraft {
    ReceiptDraft {
        owner_id: OwnerId::new(format!("{case}-owner")),
        crypto_suite_id: 1,
        protocol_version: "2026-01-01".to_owned(),
        upload_id: UploadId::new(format!("{case}-{upload}")),
        asset_id: AssetId::new(format!("{case}-asset-{n}")),
        blob_role: record.role.as_str().to_owned(),
        ciphertext_hash: Hash32::from_hex(record.address.as_str()).expect("an address is a digest"),
        size: record.size,
        envelope_hash: record.manifest_sha256,
        uploaded_by_user: format!("{case}-user"),
        uploaded_by_device: None,
        received_at: "1970-01-01T00:00:00Z".to_owned(),
    }
}

/// What the log holds for `upload` — the read a client's receipt request makes.
async fn logged(receipts: &dyn ReceiptLog, upload: &UploadId) -> Option<CustodyReceipt> {
    match receipts.filed_for_upload(upload).await {
        Ok(found) => found.map(|filed| match filed.place {
            ReceiptPlace::Held(receipt) => *receipt,
            ReceiptPlace::Ledger(at) => panic!("nothing ledgered {upload}, and it is at {at}"),
        }),
        Err(error) => panic!("the receipt log could not answer for {upload}: {error}"),
    }
}

/// The stores a write's authority is decided on: each adapter's own three, over the data its
/// index reads.
#[derive(Clone, Copy)]
pub struct Stand<'a> {
    /// Device directories.
    pub directories: &'a dyn DeviceDirectoryStore,
    /// Albums.
    pub albums: &'a dyn AlbumStore,
    /// Rosters.
    pub members: &'a dyn MembershipStore,
}

/// How a [`Stand`]'s case stops authorizing a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lapse {
    /// The device is revoked in a newer directory.
    DeviceRevoked,
    /// A newer directory does not list the device at all.
    DeviceUnlisted,
    /// The writer is removed by a newer roster.
    WriterRemoved,
    /// The writer is made a reader by a newer roster.
    WriterDemoted,
}

impl Lapse {
    /// Every way, for a case that holds for all of them.
    pub const ALL: [Self; 4] = [
        Self::DeviceRevoked,
        Self::DeviceUnlisted,
        Self::WriterRemoved,
        Self::WriterDemoted,
    ];

    /// What the index answers once it happened.
    pub fn fault(self) -> AuthorityFault {
        match self {
            Self::DeviceRevoked | Self::DeviceUnlisted => AuthorityFault::DeviceNotAuthorized,
            Self::WriterRemoved | Self::WriterDemoted => AuthorityFault::AlbumNotWritable,
        }
    }
}

/// The device every [`Stand`] case writes with.
const STAND_DEVICE: Uuid = Uuid::from_u128(0x0193_7b7c_0000_7000_8000_0000_0000_00d1);

/// `user`'s directory at `version`. The store never reads a signature, so the key is a constant.
pub(crate) fn stand_directory(
    user: &UserId,
    version: u64,
    listed: bool,
    revoked: bool,
) -> PublishedDirectory {
    let key = HybridSigningKey::from_seed64(&[7; 64]);
    let core = DirectoryCore {
        user_id: Uuid::nil(),
        directory_version: version,
        updated_at: "1970-01-01T00:00:00Z".to_owned(),
        devices: listed
            .then(|| DeviceEntry {
                device_id: STAND_DEVICE,
                dsk_public: key.verifying_key(),
                dek_public: None,
                added_at: "1970-01-01T00:00:00Z".to_owned(),
                revoked_at: revoked.then(|| "1970-01-02T00:00:00Z".to_owned()),
                unknown: std::collections::BTreeMap::new(),
            })
            .into_iter()
            .collect(),
        recovery: None,
        unknown: std::collections::BTreeMap::new(),
    };
    PublishedDirectory {
        revoked: None,
        user_id: user.clone(),
        directory_version: version,
        document: capsule_core::cbor::to_canonical_vec(&core.sign(&key))
            .expect("a directory serializes"),
        identity_key: vec![7; 32],
        published_at: Timestamp::UNIX_EPOCH,
    }
}

/// `album`'s roster at `version`.
pub(crate) fn stand_roster(album: &AlbumId, version: u64) -> RosterRecord {
    RosterRecord {
        album_id: album.clone(),
        roster_version: version,
        amk_epoch: version,
        attested_by_device: STAND_DEVICE,
        received_at: Timestamp::UNIX_EPOCH,
        document: format!("{album}/v{version}").into_bytes(),
    }
}

impl Stand<'_> {
    /// Provision `case`'s album, and a writer member of it with one published device.
    pub async fn provision(self, case: &str) -> WritePrecondition {
        let row = pending(case, 1);
        let writer = UserId::new(format!("{case}-writer"));
        ok(
            self.albums
                .provision(AlbumRecord {
                    retention_secs: capsule_core::sidecar::MIN_ALBUM_RETENTION_SECS,
                    album_id: row.album_id.clone(),
                    owner_id: row.owner_id.clone(),
                    protocol_version: row.protocol_version.clone(),
                    created_at: Timestamp::UNIX_EPOCH,
                    upgrade: None,
                })
                .await,
            "provision an album",
        );
        ok(
            publish_next(self.directories, stand_directory(&writer, 1, true, false)).await,
            "publish a directory",
        );
        ok(
            self.members
                .apply_roster(
                    stand_roster(&row.album_id, 1),
                    vec![(writer.clone(), MemberRole::Writer)],
                )
                .await,
            "apply a roster",
        );
        WritePrecondition {
            uploader: writer,
            device: STAND_DEVICE,
            album: row.album_id,
            owner: row.owner_id,
            protocol_pin: row.protocol_version,
            owners_trash: false,
        }
    }

    /// Take `authority` away, the way `lapse` names.
    pub async fn lapse(self, authority: &WritePrecondition, lapse: Lapse) {
        match lapse {
            Lapse::DeviceRevoked | Lapse::DeviceUnlisted => {
                let revoked = lapse == Lapse::DeviceRevoked;
                let next = stand_directory(&authority.uploader, 2, revoked, revoked);
                ok(
                    publish_next(self.directories, next).await,
                    "publish a directory",
                );
            }
            Lapse::WriterRemoved | Lapse::WriterDemoted => {
                let left = (lapse == Lapse::WriterDemoted)
                    .then(|| (authority.uploader.clone(), MemberRole::Reader))
                    .into_iter()
                    .collect();
                ok(
                    self.members
                        .apply_roster(stand_roster(&authority.album, 2), left)
                        .await,
                    "apply a roster",
                );
            }
        }
    }
}

/// Every write a request reaches is refused once its device or write membership lapsed, or the
/// album is not the one the request read: no row, no number and no receipt (invariant 15).
pub async fn a_write_whose_authority_lapsed_is_refused(
    index: &dyn AssetIndex,
    receipts: &dyn ReceiptLog,
    signer: &dyn ReceiptSigner,
    stand: Stand<'_>,
) {
    for (n, lapse) in Lapse::ALL.into_iter().enumerate() {
        let case = format!("lapse-{n}");
        let authority = stand.provision(&case).await;
        stand.lapse(&authority, lapse).await;
        refuses_every_write(index, receipts, signer, &case, &authority, lapse.fault()).await;
    }
    let held = stand.provision("lapse-album").await;
    let changed = [
        WritePrecondition {
            album: AlbumId::new("lapse-nowhere"),
            ..held.clone()
        },
        WritePrecondition {
            owner: OwnerId::new("lapse-someone-else"),
            ..held.clone()
        },
        WritePrecondition {
            protocol_pin: "2025-01-01".to_owned(),
            ..held
        },
    ];
    for (n, authority) in changed.iter().enumerate() {
        let case = format!("lapse-album-{n}");
        let fault = AuthorityFault::AlbumNotWritable;
        refuses_every_write(index, receipts, signer, &case, authority, fault).await;
    }
}

/// Each authorized write of the port, against `case`'s assets, answers `fault` and writes nothing.
async fn refuses_every_write(
    index: &dyn AssetIndex,
    receipts: &dyn ReceiptLog,
    signer: &dyn ReceiptSigner,
    case: &str,
    authority: &WritePrecondition,
    fault: AuthorityFault,
) {
    let (asset, seq) = publish(index, case, 1).await;
    let head = head_of(index, &asset).await;
    let before = ok(index.read(&asset).await, "read");

    let original = blob(BlobRole::Original, &format!("{case}-o"));
    let record_draft = draft(case, 1, "record", &original);
    let custody = |draft| Custody {
        draft,
        signer,
        authority,
    };
    let recorded = ok(
        index
            .record_blob_with_receipt(&asset, original.clone(), custody(&record_draft))
            .await,
        "record a blob",
    );
    assert_eq!(recorded.outcome, BlobOutcome::Unauthorized(fault), "{case}");
    assert_eq!(recorded.receipt, None);

    let hash = capsule_core::crypto::hash::hash_bytes(case.as_bytes());
    let replace = op(case, 1, OpAction::Replace, head, hash);
    let replace_draft = draft(case, 1, "replace", &original);
    let replaced = ok(
        index
            .apply_op_with_receipt(replace, custody(&replace_draft))
            .await,
        "apply a replace",
    );
    assert_eq!(replaced.outcome, OpOutcome::Unauthorized(fault), "{case}");
    assert_eq!(replaced.receipt, None);

    let delete = op(case, 1, OpAction::Delete, head, hash);
    assert_eq!(
        ok(
            index.apply_op_under(delete, authority).await,
            "apply a delete"
        ),
        OpOutcome::Unauthorized(fault),
        "{case}"
    );

    let member_draft = draft(case, 1, "member", &original);
    assert_eq!(
        ok(
            index.issue_receipt(custody(&member_draft)).await,
            "issue a receipt"
        ),
        Err(fault),
        "{case}"
    );

    let lost = rebuilt(case, 2, seq + 1);
    let lost_id = lost.asset_id.clone();
    assert_eq!(
        ok(index.restore_under(lost, authority).await, "restore a row"),
        RestoreOutcome::Unauthorized(fault),
        "{case}"
    );
    assert_eq!(ok(index.read(&lost_id).await, "read"), None);

    assert_eq!(ok(index.read(&asset).await, "read"), before, "{case}");
    assert_eq!(
        ok(
            index.head_seq(&OwnerId::new(format!("{case}-owner"))).await,
            "read"
        ),
        seq
    );
    for refused in [&record_draft, &replace_draft, &member_draft] {
        assert_eq!(logged(receipts, &refused.upload_id).await, None, "{case}");
    }
}

/// Once the owner's account ended, the index takes their delete and their restore and refuses every
/// other write. A member's is not the owner's, whatever the caller claims of it.
pub async fn an_owners_trash_outlives_the_account(
    index: &dyn AssetIndex,
    receipts: &dyn ReceiptLog,
    signer: &dyn ReceiptSigner,
    stand: Stand<'_>,
) {
    let fault = AuthorityFault::DeviceNotAuthorized;
    let mut cases = Vec::new();
    for case in ["ended-owner", "ended-member"] {
        let mut authority = stand.provision(case).await;
        if case == "ended-owner" {
            authority.uploader = UserId::new(authority.owner.as_str());
            ok(
                publish_next(
                    stand.directories,
                    stand_directory(&authority.uploader, 1, true, false),
                )
                .await,
                "publish a directory",
            );
        }
        ok(
            stand
                .directories
                .revoke(&authority.uploader, &[7; 32], b"certificate".to_vec())
                .await,
            "end an account",
        );
        cases.push((case, authority));
    }
    for (n, (case, authority)) in cases.iter().enumerate() {
        let refused = format!("{case}-refused");
        refuses_every_write(index, receipts, signer, &refused, authority, fault).await;
        let (asset, _) = publish(index, case, 1).await;
        let head = head_of(index, &asset).await;
        let hash = capsule_core::crypto::hash::hash_bytes(case.as_bytes());
        let delete = op(case, 1, OpAction::Delete, head, hash);
        let claimed = WritePrecondition {
            owners_trash: true,
            ..authority.clone()
        };
        let outcome = ok(
            index.apply_op_under(delete, &claimed).await,
            "apply a delete",
        );
        if n == 0 {
            assert!(matches!(outcome, OpOutcome::Applied { .. }), "{outcome:?}");
            let restore = op(case, 1, OpAction::TrashRestore, Some(hash), manifest(113));
            let restored = ok(
                index.apply_op_under(restore, &claimed).await,
                "apply a restore",
            );
            assert!(
                matches!(restored, OpOutcome::Applied { .. }),
                "{restored:?}"
            );
        } else {
            assert_eq!(outcome, OpOutcome::Unauthorized(fault));
        }
    }
}

/// A write that committed is answered as held, and an op as replayed, whatever has lapsed since:
/// nothing is being written.
pub async fn a_committed_write_is_held_after_its_authority_lapses(
    index: &dyn AssetIndex,
    receipts: &dyn ReceiptLog,
    signer: &dyn ReceiptSigner,
    stand: Stand<'_>,
) {
    let case = "lapse-after";
    let authority = &stand.provision(case).await;
    let (asset, _) = publish(index, case, 1).await;
    let head = head_of(index, &asset).await;
    let original = blob(BlobRole::Original, "lapse-after-o");
    let draft = draft(case, 1, "u1", &original);
    let custody = Custody {
        draft: &draft,
        signer,
        authority,
    };
    let first = ok(
        index
            .record_blob_with_receipt(&asset, original.clone(), custody)
            .await,
        "record a blob",
    );
    assert!(matches!(first.outcome, BlobOutcome::Recorded { .. }));
    let delete = op(case, 1, OpAction::Delete, head, manifest(251));
    let applied = ok(
        index.apply_op_under(delete.clone(), authority).await,
        "apply a delete",
    );
    assert!(matches!(applied, OpOutcome::Applied { .. }));

    stand.lapse(authority, Lapse::DeviceRevoked).await;
    let again = ok(
        index
            .record_blob_with_receipt(&asset, original, custody)
            .await,
        "retry the record",
    );
    assert!(matches!(again.outcome, BlobOutcome::AlreadyHeld(_)));
    assert_eq!(again.receipt, first.receipt);
    assert_eq!(
        logged(receipts, &draft.upload_id).await,
        first.receipt,
        "the retry gets the receipt it has"
    );
    let replayed = ok(
        index.apply_op_under(delete, authority).await,
        "retry the delete",
    );
    assert!(matches!(replayed, OpOutcome::Replayed { .. }));
}

/// A recorded blob and its receipt are one commit, and the receipt attests to what was recorded.
pub async fn recording_with_a_receipt_commits_both(
    index: &dyn AssetIndex,
    receipts: &dyn ReceiptLog,
    signer: &dyn ReceiptSigner,
    stand: Stand<'_>,
) {
    let authority = &stand.provision("custody").await;
    let row = pending("custody", 1);
    let asset = row.asset_id.clone();
    ok(index.reserve(row).await, "reserve");
    let original = blob(BlobRole::Original, "custody-o1");
    let draft = draft("custody", 1, "u1", &original);

    let Receipted { outcome, receipt } = ok(
        index
            .record_blob_with_receipt(
                &asset,
                original.clone(),
                Custody {
                    draft: &draft,
                    signer,
                    authority,
                },
            )
            .await,
        "record a blob with its receipt",
    );
    assert!(
        matches!(outcome, BlobOutcome::Recorded { .. }),
        "a first custody write records the blob, and answered {outcome:?}"
    );
    let Some(receipt) = receipt else {
        panic!("a recorded blob came back without the receipt that commits with it")
    };
    assert_eq!(receipt.core.upload_id, draft.upload_id.as_str());
    assert_eq!(receipt.core.asset_id, asset.as_str());
    assert_eq!(receipt.core.ciphertext_hash, draft.ciphertext_hash);
    assert_eq!(receipt.core.server_key_id, signer.key_id());
    assert_eq!(
        logged(receipts, &draft.upload_id).await,
        Some(receipt),
        "the receipt the index wrote is the one the log serves"
    );
    let held = ok(index.read(&asset).await, "read").expect("the row exists");
    assert_eq!(
        held.address_for(BlobRole::Original),
        Some(&original.address)
    );
}

/// A retried custody write is free: the blob is already held and the receipt is the one the
/// first attempt committed, not a second signed statement about the same custody event.
pub async fn a_retried_custody_write_returns_the_same_receipt(
    index: &dyn AssetIndex,
    receipts: &dyn ReceiptLog,
    signer: &dyn ReceiptSigner,
    stand: Stand<'_>,
) {
    let authority = &stand.provision("custody-retry").await;
    let row = pending("custody-retry", 1);
    let asset = row.asset_id.clone();
    ok(index.reserve(row).await, "reserve");
    let original = blob(BlobRole::Original, "custody-retry-o1");
    let draft = draft("custody-retry", 1, "u1", &original);
    let custody = Custody {
        draft: &draft,
        signer,
        authority,
    };

    let first = ok(
        index
            .record_blob_with_receipt(&asset, original.clone(), custody)
            .await,
        "record a blob with its receipt",
    );
    let again = ok(
        index
            .record_blob_with_receipt(&asset, original, custody)
            .await,
        "retry the same custody write",
    );
    assert!(
        matches!(again.outcome, BlobOutcome::AlreadyHeld(_)),
        "a retry of a committed custody write is a retry, and answered {:?}",
        again.outcome
    );
    assert!(first.receipt.is_some());
    assert_eq!(
        again.receipt, first.receipt,
        "a retry must get the receipt it already has"
    );
    assert_eq!(
        ok(
            receipts.filed_for_asset(&asset).await,
            "list the asset's receipts"
        )
        .len(),
        1,
        "one custody event, one receipt"
    );
}

/// A refused custody write commits nothing — not the row, and not a receipt.
pub async fn a_refused_custody_write_writes_no_receipt(
    index: &dyn AssetIndex,
    receipts: &dyn ReceiptLog,
    signer: &dyn ReceiptSigner,
    stand: Stand<'_>,
) {
    let authority = &stand.provision("custody-refused").await;
    let row = pending("custody-refused", 1);
    let asset = row.asset_id.clone();
    ok(index.reserve(row).await, "reserve");
    record(
        index,
        &asset,
        blob(BlobRole::Original, "custody-refused-o1"),
    )
    .await;

    // A second original under a role the asset already holds is a conflict.
    let other = blob(BlobRole::Original, "custody-refused-o2");
    let draft_conflict = draft("custody-refused", 1, "u2", &other);
    let refused = ok(
        index
            .record_blob_with_receipt(
                &asset,
                other,
                Custody {
                    draft: &draft_conflict,
                    signer,
                    authority,
                },
            )
            .await,
        "record a conflicting blob",
    );
    assert_eq!(refused.outcome, BlobOutcome::Conflict);
    assert_eq!(refused.receipt, None, "a refusal must not be receipted");
    assert_eq!(logged(receipts, &draft_conflict.upload_id).await, None);

    // An asset nobody reserved.
    let stray = blob(BlobRole::Original, "custody-refused-o3");
    let draft_stray = draft("custody-refused", 9, "u3", &stray);
    let missing = ok(
        index
            .record_blob_with_receipt(
                &AssetId::new("custody-refused-asset-9"),
                stray,
                Custody {
                    draft: &draft_stray,
                    signer,
                    authority,
                },
            )
            .await,
        "record against an unreserved asset",
    );
    assert_eq!(missing.outcome, BlobOutcome::NotFound);
    assert_eq!(missing.receipt, None);
    assert_eq!(logged(receipts, &draft_stray.upload_id).await, None);
}

/// A `replace` applied with its receipt commits both; its replay returns the same receipt; and
/// an op the index refuses writes none.
pub async fn applying_with_a_receipt_commits_both(
    index: &dyn AssetIndex,
    receipts: &dyn ReceiptLog,
    signer: &dyn ReceiptSigner,
    stand: Stand<'_>,
) {
    let authority = &stand.provision("custody-op").await;
    let (asset, _) = publish(index, "custody-op", 1).await;
    let created = head_of(index, &asset).await;
    let provenance = blob(BlobRole::Provenance, "custody-op-p2");
    let draft = draft("custody-op", 1, "u1", &provenance);
    let custody = Custody {
        draft: &draft,
        signer,
        authority,
    };
    let replace = op("custody-op", 1, OpAction::Replace, created, manifest(201));

    let applied = ok(
        index.apply_op_with_receipt(replace.clone(), custody).await,
        "apply a replace with its receipt",
    );
    assert!(
        matches!(applied.outcome, OpOutcome::Applied { .. }),
        "a chained replace applies, and answered {:?}",
        applied.outcome
    );
    let Some(receipt) = applied.receipt.clone() else {
        panic!("an applied op came back without the receipt that commits with it")
    };
    assert_eq!(logged(receipts, &draft.upload_id).await, Some(receipt));

    let replayed = ok(
        index.apply_op_with_receipt(replace, custody).await,
        "replay the replace",
    );
    assert!(matches!(replayed.outcome, OpOutcome::Replayed { .. }));
    assert_eq!(
        replayed.receipt, applied.receipt,
        "a replay must get the receipt it already has"
    );

    // Stale: names the create's head after the replace moved it.
    let stale_draft = self::draft("custody-op", 1, "u2", &provenance);
    let stale = ok(
        index
            .apply_op_with_receipt(
                op("custody-op", 1, OpAction::Replace, created, manifest(202)),
                Custody {
                    draft: &stale_draft,
                    signer,
                    authority,
                },
            )
            .await,
        "apply a stale replace",
    );
    assert!(matches!(stale.outcome, OpOutcome::StaleChain { .. }));
    assert_eq!(stale.receipt, None, "a refused op must not be receipted");
    assert_eq!(logged(receipts, &stale_draft.upload_id).await, None);
}

/// The custody cases, against an index and the receipt log it writes to.
///
/// Separate from [`run_all`] because it needs the log: an adapter's custody receipts are only
/// observable through the [`ReceiptLog`] that serves them, which for each adapter is the one
/// sharing its store — the same table in Postgres, the same `Arc` in memory.
pub async fn run_custody(
    index: &dyn AssetIndex,
    receipts: &dyn ReceiptLog,
    signer: &dyn ReceiptSigner,
    stand: Stand<'_>,
) {
    recording_with_a_receipt_commits_both(index, receipts, signer, stand).await;
    a_retried_custody_write_returns_the_same_receipt(index, receipts, signer, stand).await;
    a_refused_custody_write_writes_no_receipt(index, receipts, signer, stand).await;
    applying_with_a_receipt_commits_both(index, receipts, signer, stand).await;
    a_write_whose_authority_lapsed_is_refused(index, receipts, signer, stand).await;
    a_committed_write_is_held_after_its_authority_lapses(index, receipts, signer, stand).await;
    an_owners_trash_outlives_the_account(index, receipts, signer, stand).await;
}

/// A signer for the custody cases.
pub fn suite_signer() -> crate::attestation::LocalAttestationKey {
    crate::attestation::LocalAttestationKey::new(
        "https://custody.suite.test",
        capsule_core::crypto::keys::HybridSigningKey::generate(),
    )
}

// ---------------------------------------------------------------------------------------
// Sync epoch and restore (#697)
// ---------------------------------------------------------------------------------------

/// An owner starts at epoch 0, and each bump moves only that owner forward.
pub async fn a_sync_epoch_starts_at_zero_and_only_rises(index: &dyn AssetIndex) {
    let owner = OwnerId::new("epoch-owner");
    let other = OwnerId::new("epoch-other-owner");
    assert_eq!(ok(index.sync_epoch(&owner).await, "read an epoch"), 0);
    assert_eq!(ok(index.bump_sync_epoch(&owner).await, "bump an epoch"), 1);
    assert_eq!(ok(index.bump_sync_epoch(&owner).await, "bump an epoch"), 2);
    assert_eq!(ok(index.sync_epoch(&owner).await, "read an epoch"), 2);
    assert_eq!(
        ok(index.sync_epoch(&other).await, "read an epoch"),
        0,
        "one owner's bump moved another's epoch"
    );
}

/// An owner's ledger head is absent until recorded, only rises, keeps the first hash at a
/// position, and moves down or clears only by a reset (#757).
pub async fn a_ledger_head_only_rises_until_it_is_reset(index: &dyn AssetIndex) {
    let owner = OwnerId::new("ledger-head-owner");
    let other = OwnerId::new("ledger-head-other-owner");
    let head = |seq: u64, tag: &[u8]| LedgerHead {
        seq,
        hash: capsule_core::crypto::hash::hash_bytes(tag),
    };
    let read = |owner| async move { ok(index.ledger_head(owner).await, "read a ledger head") };

    assert_eq!(read(&owner).await, None);
    ok(
        index
            .record_ledger_head(&owner, head(2, b"two"), Timestamp::UNIX_EPOCH)
            .await,
        "record a head",
    );
    assert_eq!(read(&owner).await, Some(head(2, b"two")));

    // A late, lower record does not pull the anchor back below an entry the ledger holds.
    ok(
        index
            .record_ledger_head(&owner, head(1, b"one"), Timestamp::UNIX_EPOCH)
            .await,
        "record a lower head",
    );
    assert_eq!(read(&owner).await, Some(head(2, b"two")));
    // A second claim to the recorded position does not replace its hash.
    ok(
        index
            .record_ledger_head(&owner, head(2, b"rival"), Timestamp::UNIX_EPOCH)
            .await,
        "record a rival head",
    );
    assert_eq!(read(&owner).await, Some(head(2, b"two")));
    ok(
        index
            .record_ledger_head(&owner, head(5, b"five"), Timestamp::UNIX_EPOCH)
            .await,
        "record a higher head",
    );
    assert_eq!(read(&owner).await, Some(head(5, b"five")));
    assert_eq!(read(&other).await, None, "one owner's head moved another's");
    let listed = ok(index.anchored_owners().await, "list the anchored owners");
    assert!(listed.contains(&owner), "an anchored owner is not listed");
    assert!(!listed.contains(&other), "an owner with no head is listed");
    assert!(
        listed.windows(2).all(|pair| pair[0] < pair[1]),
        "anchored owners are not in ascending order: {listed:?}"
    );

    // A reset is the one write that lowers it, and `None` clears it.
    ok(
        index
            .reset_ledger_head(&owner, Some(head(3, b"three")))
            .await,
        "reset a head",
    );
    assert_eq!(read(&owner).await, Some(head(3, b"three")));
    ok(index.reset_ledger_head(&owner, None).await, "clear a head");
    assert_eq!(read(&owner).await, None);
    assert!(
        !ok(index.anchored_owners().await, "list the anchored owners").contains(&owner),
        "a cleared owner is still listed"
    );
    ok(
        index.reset_ledger_head(&other, None).await,
        "clear an absent head",
    );
    assert_eq!(read(&other).await, None);
}

/// The newest recorded instant is the newest any owner recorded, whatever came after it, until an
/// operator acknowledges it; then none is past the instant they did (#1480).
///
/// Far in the future, so the instants other cases record do not reach it.
pub async fn the_newest_recorded_instant_holds_until_it_is_acknowledged(index: &dyn AssetIndex) {
    let owner = OwnerId::new("recorded-owner");
    let other = OwnerId::new("recorded-other-owner");
    let at = |seconds: i64| Timestamp::from_second(9_000_000_000 + seconds).expect("an instant");
    let record = |owner, seq, seconds| async move {
        let head = LedgerHead {
            seq,
            hash: capsule_core::crypto::hash::hash_bytes(b"recorded"),
        };
        ok(
            index.record_ledger_head(owner, head, at(seconds)).await,
            "record a head",
        );
    };
    let newest = || async { ok(index.newest_recorded().await, "read the newest instant") };

    record(&owner, 1, 50).await;
    record(&owner, 2, 20).await;
    record(&other, 1, 30).await;
    assert_eq!(newest().await, Some(at(50)));

    ok(
        index.acknowledge_recorded(at(50), at(10)).await,
        "acknowledge an instant",
    );
    assert_eq!(newest().await, Some(at(10)));
    record(&owner, 3, 15).await;
    assert_eq!(newest().await, Some(at(15)));

    for owner in [&owner, &other] {
        ok(index.reset_ledger_head(owner, None).await, "clear a head");
    }
}

/// The row a rebuild reconstructs for `case`'s asset `n`, published at `sync_seq`.
fn rebuilt(case: &str, n: u32, sync_seq: u64) -> AssetRow {
    let pending = pending(case, n);
    let provenance = blob(BlobRole::Provenance, &format!("{case}p{n}"));
    let metadata = blob(BlobRole::Metadata, &format!("{case}m{n}"));
    let mut blobs = vec![
        super::BlobRef {
            role: provenance.role,
            address: provenance.address,
            size: provenance.size,
        },
        super::BlobRef {
            role: metadata.role,
            address: metadata.address,
            size: metadata.size,
        },
    ];
    blobs.sort();
    AssetRow {
        created_by: Some(crate::store::UserId::new(pending.owner_id.as_str())),
        asset_id: pending.asset_id,
        owner_id: pending.owner_id,
        album_id: pending.album_id,
        protocol_version: pending.protocol_version,
        crypto_suite_id: pending.crypto_suite_id,
        state: AssetState::Visible,
        blobs,
        first_seq: Some(sync_seq),
        sync_seq: Some(sync_seq),
        album_first_seq: Some(sync_seq),
        album_seq: Some(sync_seq),
        chain_head: provenance.manifest_sha256,
        named: None,
        amk_version: 0,
        superseded: Vec::new(),
        hold: None,
        retention_until: None,
        created_at: Timestamp::UNIX_EPOCH,
        updated_at: Timestamp::UNIX_EPOCH,
    }
}

/// A restored row keeps its number, reaches the feed, and the allocator moves past it.
pub async fn a_restored_row_keeps_its_number_and_the_allocator_moves_past_it(
    index: &dyn AssetIndex,
) {
    let row = rebuilt("restore", 1, 7);
    let owner = row.owner_id.clone();
    assert_eq!(
        ok(index.restore(row.clone()).await, "restore a row"),
        RestoreOutcome::Restored
    );
    assert_eq!(
        ok(index.read(&row.asset_id).await, "read").as_ref(),
        Some(&row),
        "a restored row is not the row the rebuild handed over"
    );
    assert_eq!(ok(index.head_seq(&owner).await, "read the head"), 7);
    let page = ok(index.feed_page(&owner, 0, 10).await, "read the feed");
    assert_eq!(
        page.iter().map(|entry| entry.sync_seq).collect::<Vec<_>>(),
        vec![7],
        "a restored row is missing from its owner's feed"
    );

    // The next publication cannot re-issue a restored number.
    let (_, minted) = publish(index, "restore", 2).await;
    assert_eq!(minted, 8);
    let next = ok(
        index.album_feed_page(&owner, &row.album_id, 7, 10).await,
        "read the album page",
    );
    assert_eq!(
        next.iter().map(|entry| entry.sync_seq).collect::<Vec<_>>(),
        vec![8],
        "the album's allocator moves past a restored number too"
    );
}

/// A row whose owner number is proven and whose album number is not keeps the one and is given
/// the other, and the two allocators move independently.
pub async fn a_restored_rows_two_numbers_are_restored_apart(index: &dyn AssetIndex) {
    let mut row = rebuilt("restore-apart", 1, 40);
    row.album_seq = None;
    row.album_first_seq = None;
    ok(index.restore(row.clone()).await, "restore");
    let restored = ok(index.read(&row.asset_id).await, "read").expect("the row exists");
    assert_eq!(
        restored.position(),
        Some(FeedPosition {
            owner: 40,
            album: 1
        })
    );
    let (next, _) = publish(index, "restore-apart", 2).await;
    let next = ok(index.read(&next).await, "read").expect("the row exists");
    assert_eq!(
        next.position(),
        Some(FeedPosition {
            owner: 41,
            album: 2
        })
    );
}

/// A restored row with no number is numbered by the owner's allocator, as a publication is.
pub async fn a_restored_row_without_a_number_takes_the_allocators_next(index: &dyn AssetIndex) {
    let (_, published) = publish(index, "restore-mint", 1).await;
    let mut row = rebuilt("restore-mint", 2, 0);
    row.sync_seq = None;
    row.first_seq = None;
    row.album_seq = None;
    row.album_first_seq = None;
    assert_eq!(
        ok(
            index.restore(row.clone()).await,
            "restore an unnumbered row"
        ),
        RestoreOutcome::Restored
    );
    let restored = ok(index.read(&row.asset_id).await, "read").expect("the row exists");
    assert_eq!(restored.sync_seq, Some(published + 1));
    assert_eq!(restored.first_seq, Some(published + 1));
    assert_eq!(restored.album_seq, Some(published + 1));
    assert_eq!(restored.album_first_seq, Some(published + 1));
    // And the allocator has moved past it.
    let (_, next) = publish(index, "restore-mint", 3).await;
    assert_eq!(next, published + 2);
}

/// A row the index already holds is returned unchanged, never overwritten.
pub async fn restoring_over_an_existing_row_overwrites_nothing(index: &dyn AssetIndex) {
    let (asset, seq) = publish(index, "restore-over", 1).await;
    let before = ok(index.read(&asset).await, "read").expect("the row exists");

    let mut rival = rebuilt("restore-over", 1, seq + 40);
    rival.album_id = AlbumId::new("restore-over-another-album");
    let outcome = ok(index.restore(rival).await, "restore over a row");
    assert_eq!(outcome, RestoreOutcome::Present(Box::new(before.clone())));
    assert_eq!(
        ok(index.read(&asset).await, "read").as_ref(),
        Some(&before),
        "a restore overwrote a row the index already held"
    );
    assert_eq!(
        ok(index.head_seq(&before.owner_id).await, "read the head"),
        seq,
        "a refused restore still moved the allocator"
    );
}

pub async fn run_all(index: &dyn AssetIndex) {
    a_blob_its_manifest_does_not_name_is_refused_in_either_order(index).await;
    a_lifecycle_write_moves_the_names_it_repoints(index).await;
    reserving_twice_joins_the_same_row(index).await;
    a_disagreeing_reservation_is_refused_without_disclosure(index).await;
    publication_needs_both_index_tier_blobs(index).await;
    either_arrival_order_publishes(index).await;
    re_recording_a_blob_mints_nothing(index).await;
    a_singular_role_cannot_be_repointed(index).await;
    recording_against_an_unreserved_asset_is_not_found(index).await;
    original_held_follows_the_original_blob(index).await;
    a_lost_blob_leaves_the_feed_until_it_is_repaired(index).await;
    derivative_manifests_are_plural_and_reach_the_feed_apart(index).await;
    the_change_kind_is_relative_to_the_reader(index).await;
    paging_is_ordered_bounded_and_resumable(index).await;
    every_minted_number_is_reachable(index).await;
    an_album_page_carries_the_albums_own_sequence(index).await;
    an_albums_numbers_are_monotonic_with_gaps(index).await;
    a_tombstone_reaches_every_reader(index).await;
    tombstoning_a_pending_row_publishes_nothing(index).await;
    a_late_blob_does_not_revive_a_tombstone(index).await;
    the_duplicate_lookup_is_scoped_to_owner_and_album(index).await;
    the_serving_lookup_ignores_unpublished_rows(index).await;
    the_serving_lookup_reports_state_and_original_holding(index).await;
    a_live_holder_outranks_a_deleted_one(index).await;
    a_shared_address_lists_every_holder_across_owners(index).await;
    a_lifecycle_write_extends_the_chain(index).await;
    re_applying_a_manifest_is_a_replay(index).await;
    racing_identical_submissions_apply_once_and_replay_once(index).await;
    delete_and_restore_are_both_publishable_changes(index).await;
    an_epoch_that_regresses_the_album_is_refused(index).await;
    a_create_carries_its_manifests_epoch(index).await;
    a_create_below_the_albums_epoch_is_refused(index).await;
    racing_epochs_in_one_album_are_decided_in_sequence_order(index).await;
    an_op_on_an_asset_that_is_not_the_callers_is_not_found(index).await;
    a_lifecycle_write_repoints_the_provenance_blob(index).await;
    a_replace_repoints_the_original_the_upload_path_may_not_move(index).await;
    every_lifecycle_op_records_its_blobs_at_their_sizes(index).await;
    a_size_repair_fills_only_a_zero_size(index).await;
    a_lifecycle_write_retains_the_manifest_it_supersedes(index).await;
    a_superseded_manifest_is_served_as_a_provenance_reference(index).await;
    a_checkpoint_releases_the_records_it_was_judged_against(index).await;
    a_checkpoint_brings_back_an_asset_that_is_not_purged(index).await;
    a_checkpoint_releases_nothing_of_a_held_asset(index).await;
    references_are_counted_from_the_rows_that_name_them(index).await;
    purging_drops_the_references_and_keeps_the_tombstone(index).await;
    a_purge_records_what_it_let_go(index).await;
    a_rebuild_records_what_was_let_go(index).await;
    a_purge_rechecks_state_and_retention_under_the_lock(index).await;
    a_restore_clears_the_retention_floor(index).await;
    only_the_creator_and_the_owner_shorten_a_window(index).await;
    nobody_deletes_under_the_servers_minimum(index).await;
    a_restore_after_the_retention_window_is_refused(index).await;
    a_serving_hold_is_placed_reported_and_lifted(index).await;
    holding_an_unknown_asset_is_not_found(index).await;
    the_row_walk_covers_every_state_and_resumes(index).await;
    the_row_walk_orders_by_the_identifiers_own_bytes(index).await;
    a_sync_epoch_starts_at_zero_and_only_rises(index).await;
    a_ledger_head_only_rises_until_it_is_reset(index).await;
    the_newest_recorded_instant_holds_until_it_is_acknowledged(index).await;
    a_restored_row_keeps_its_number_and_the_allocator_moves_past_it(index).await;
    a_restored_row_without_a_number_takes_the_allocators_next(index).await;
    a_restored_rows_two_numbers_are_restored_apart(index).await;
    restoring_over_an_existing_row_overwrites_nothing(index).await;
}

#[cfg(test)]
mod tests;

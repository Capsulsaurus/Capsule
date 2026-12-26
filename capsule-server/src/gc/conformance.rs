//! The one suite every [`CollectionStore`] adapter must pass.
//!
//! # The rules the suite exists to protect
//!
//! - **A mark is one fact per address.** Marking twice is one mark, and the second call says so
//!   by answering `false`; re-marking moves the instant to the later one, which delays a sweep
//!   rather than hastening it.
//! - **The instant is the one the sweep is decided on.** `marked_since` gives back what `mark`
//!   was handed, at no coarser than microsecond precision and never *later* than it — a stored
//!   instant that drifted forward would hold a blob past its window, one that drifted backward
//!   by more than the storage resolution would sweep it early.
//! - **Unmarking is exact.** It removes one address's mark, says whether there was one, and
//!   leaves every other mark alone.
//! - **The listing is in address order.** `marks` walks addresses by their bytes, which is the
//!   order the blob store enumerates in and the order a collection report reads in.
//!
//! # Faults and interleavings
//!
//! [`run_collector`] drives a whole collection pass over the mark store under test, with the
//! clock stepped back, with the disk failing the removal, and with a claim committing between
//! the collector's last question and the removal.
//!
//! An **asset row** cannot commit at that last point. [`CollectionStore::sweep`] holds the
//! address's mark from before it asks `keep` until the removal is done, and
//! [`ClaimedBlobs`](super::ClaimedBlobs) unmarks an address before anything is placed there or
//! claimed. So a write either unmarks first, and the sweep finds no mark to act on, or waits for
//! the whole sweep and then finds the blob gone. [`an_unmark_waits_for_the_sweep`] is the case.
//!
//! # Reusing a harness
//!
//! Every case scopes its own addresses, so cases may share one store and [`run_all`] does. The
//! listing case therefore asserts on its own addresses' relative order, not on the whole list.

use capsule_core::crypto::hash::hash_bytes;
use jiff::{SignedDuration, Timestamp};

use super::{CollectionStore, Swept};
use crate::blob::ContentAddress;
use crate::store::StoreError;

/// The store under test.
pub trait Harness: Send + Sync {
    /// The mark store under test.
    fn marks(&self) -> &dyn CollectionStore;
}

/// Unwrap a store result, failing with the operation that was expected to work.
#[track_caller]
fn ok<T>(result: Result<T, StoreError>, doing: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("a conforming collection store must succeed at {doing}: {error}"),
    }
}

/// `case`'s blob `name`, as a content address no other case can produce.
fn address(case: &str, name: &str) -> ContentAddress {
    ContentAddress::parse(&hash_bytes(format!("{case}/{name}").as_bytes()).to_hex())
        .expect("a digest is an address")
}

/// A whole-microsecond instant `secs` seconds after a fixed origin.
fn at(secs: i64) -> Timestamp {
    Timestamp::UNIX_EPOCH + SignedDuration::from_secs(1_700_000_000 + secs)
}

/// `address`'s mark, if any.
async fn since(h: &dyn Harness, address: &ContentAddress) -> Option<Timestamp> {
    ok(h.marks().marked_since(address).await, "read a mark")
}

// ===========================================================================================
// Marking
// ===========================================================================================

/// An address nobody marked is not marked, and does not appear in the listing.
pub async fn an_unmarked_address_has_no_mark(h: &dyn Harness) {
    let blob = address("unmarked", "a");
    assert_eq!(since(h, &blob).await, None);
    let listed = ok(h.marks().marks().await, "list the marks");
    assert!(
        listed.iter().all(|(listed, _)| listed != &blob),
        "an address nobody marked must not be listed"
    );
}

/// The first mark is recorded, answers `true`, and reads back with its instant.
pub async fn the_first_mark_is_recorded_with_its_instant(h: &dyn Harness) {
    let blob = address("first", "a");
    assert!(
        ok(h.marks().mark(&blob, at(10)).await, "mark a blob"),
        "the first mark of an address must answer true"
    );
    assert_eq!(since(h, &blob).await, Some(at(10)));
    let listed = ok(h.marks().marks().await, "list the marks");
    assert!(
        listed.contains(&(blob, at(10))),
        "a marked address must be listed with its instant"
    );
}

/// Marking an already-marked address answers `false`, stays one mark, and re-stamps it.
pub async fn marking_twice_is_one_mark_restamped(h: &dyn Harness) {
    let blob = address("twice", "a");
    assert!(ok(h.marks().mark(&blob, at(10)).await, "mark a blob"));
    assert!(
        !ok(h.marks().mark(&blob, at(20)).await, "mark it again"),
        "a second mark of the same address must answer false"
    );
    assert_eq!(
        since(h, &blob).await,
        Some(at(20)),
        "a re-mark moves the instant to the later one, which delays the sweep"
    );
    let listed = ok(h.marks().marks().await, "list the marks");
    assert_eq!(
        listed.iter().filter(|(listed, _)| listed == &blob).count(),
        1,
        "two marks of one address are one listed mark"
    );
}

/// An instant comes back at microsecond precision or finer, and never later than it went in.
///
/// An adapter whose column is coarser than the instant may truncate; it may not round up, and
/// it may not lose more than the column's resolution.
pub async fn the_mark_instant_round_trips_to_the_microsecond(h: &dyn Harness) {
    let blob = address("precise", "a");
    let precise = Timestamp::from_nanosecond(1_700_000_000_123_456_789).expect("an instant");
    assert!(ok(h.marks().mark(&blob, precise).await, "mark a blob"));
    let held = since(h, &blob).await.expect("the mark is held");
    assert!(
        held <= precise,
        "a stored mark must never move later: {held} > {precise}"
    );
    assert!(
        precise.duration_since(held) < SignedDuration::from_micros(1),
        "a stored mark may lose at most sub-microsecond precision: {held} vs {precise}"
    );
}

// ===========================================================================================
// Unmarking
// ===========================================================================================

/// Unmarking removes the mark and answers `true`; unmarking again answers `false`.
pub async fn unmarking_removes_the_mark_once(h: &dyn Harness) {
    let blob = address("unmark", "a");
    assert!(ok(h.marks().mark(&blob, at(10)).await, "mark a blob"));
    assert!(
        ok(h.marks().unmark(&blob).await, "unmark it"),
        "unmarking a marked address must answer true"
    );
    assert_eq!(since(h, &blob).await, None);
    assert!(
        !ok(h.marks().unmark(&blob).await, "unmark it again"),
        "unmarking an unmarked address must answer false"
    );
    let listed = ok(h.marks().marks().await, "list the marks");
    assert!(listed.iter().all(|(listed, _)| listed != &blob));
}

/// Unmarking an address nobody marked answers `false` and changes nothing.
pub async fn unmarking_an_unknown_address_changes_nothing(h: &dyn Harness) {
    let kept = address("unknown", "kept");
    let never = address("unknown", "never");
    assert!(ok(h.marks().mark(&kept, at(10)).await, "mark a blob"));
    assert!(!ok(
        h.marks().unmark(&never).await,
        "unmark an unknown address"
    ));
    assert_eq!(since(h, &kept).await, Some(at(10)));
}

/// A blob that is unmarked and later marked again carries the new instant.
pub async fn a_mark_after_an_unmark_is_a_fresh_mark(h: &dyn Harness) {
    let blob = address("remark", "a");
    assert!(ok(h.marks().mark(&blob, at(10)).await, "mark a blob"));
    assert!(ok(h.marks().unmark(&blob).await, "unmark it"));
    assert!(
        ok(h.marks().mark(&blob, at(30)).await, "mark it afresh"),
        "a mark after an unmark is a first mark again"
    );
    assert_eq!(since(h, &blob).await, Some(at(30)));
}

/// One address's mark never leaks into another's.
pub async fn marks_do_not_leak_between_addresses(h: &dyn Harness) {
    let one = address("isolated", "one");
    let two = address("isolated", "two");
    assert!(ok(h.marks().mark(&one, at(10)).await, "mark one"));
    assert_eq!(
        since(h, &two).await,
        None,
        "marking one address marks no other"
    );
    assert!(ok(h.marks().mark(&two, at(20)).await, "mark two"));
    assert!(ok(h.marks().unmark(&one).await, "unmark one"));
    assert_eq!(since(h, &one).await, None);
    assert_eq!(
        since(h, &two).await,
        Some(at(20)),
        "unmarking one address leaves another's mark exactly as it was"
    );
}

// ===========================================================================================
// Listing
// ===========================================================================================

/// The listing walks addresses in their byte order, each with its own instant.
pub async fn the_listing_is_in_address_order(h: &dyn Harness) {
    let mut mine: Vec<ContentAddress> =
        (0..6).map(|n| address("ordered", &n.to_string())).collect();
    // Marked in reverse of the order they will be listed in, so an adapter that returned rows
    // in insertion order would fail.
    mine.sort();
    for (offset, blob) in mine.iter().rev().enumerate() {
        let offset = i64::try_from(offset).expect("small");
        assert!(ok(h.marks().mark(blob, at(offset)).await, "mark a blob"));
    }
    let listed = ok(h.marks().marks().await, "list the marks");
    let all: Vec<&ContentAddress> = listed.iter().map(|(address, _)| address).collect();
    let mut sorted = all.clone();
    sorted.sort();
    assert_eq!(all, sorted, "the whole listing must be in address order");
    let ours: Vec<&ContentAddress> = all.into_iter().filter(|a| mine.contains(a)).collect();
    assert_eq!(ours, mine.iter().collect::<Vec<_>>());
    for (offset, blob) in mine.iter().rev().enumerate() {
        let offset = i64::try_from(offset).expect("small");
        assert!(
            listed.contains(&(blob.clone(), at(offset))),
            "each listed address carries its own instant"
        );
    }
}

// ===========================================================================================
// Sweeping (#1367)
// ===========================================================================================

/// Sweep `blob`, marked by `at(10)`, with a store that keeps it or not, and answer what happened
/// and whether the removal ran.
async fn sweep(h: &dyn Harness, blob: &ContentAddress, keep: bool) -> (Swept, bool) {
    let removed = std::sync::atomic::AtomicBool::new(false);
    let ran = &removed;
    let swept = ok(
        h.marks()
            .sweep(
                blob,
                at(10),
                Box::pin(async move { Ok(keep) }),
                Box::pin(async move {
                    ran.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                }),
            )
            .await,
        "sweep a blob",
    );
    (swept, removed.into_inner())
}

/// A sweep removes what is still marked and still unreferenced, and nothing else, and takes the
/// mark away whichever it was.
pub async fn a_sweep_needs_the_mark_and_no_reference(h: &dyn Harness) {
    let blob = address("sweep", "a");
    assert_eq!(sweep(h, &blob, false).await, (Swept::Unmarked, false));
    ok(h.marks().mark(&blob, at(20)).await, "mark it later");
    assert_eq!(
        sweep(h, &blob, false).await,
        (Swept::Unmarked, false),
        "a mark that was made again since it was read starts a new window"
    );
    ok(h.marks().mark(&blob, at(10)).await, "mark it");
    assert_eq!(sweep(h, &blob, true).await, (Swept::Kept, false));
    assert_eq!(since(h, &blob).await, None);
    ok(h.marks().mark(&blob, at(10)).await, "mark it");
    assert_eq!(sweep(h, &blob, false).await, (Swept::Removed, true));
    assert_eq!(since(h, &blob).await, None);
}

/// A write that unmarks an address waits for the sweep of it that is under way, so it sees the
/// store as the sweep leaves it.
pub async fn an_unmark_waits_for_the_sweep(h: &dyn Harness) {
    let blob = address("sweep-race", "a");
    ok(h.marks().mark(&blob, at(10)).await, "mark it");
    let order = std::sync::Mutex::new(Vec::new());
    let note = |what: &'static str| {
        order
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(what);
    };
    let (note, begun) = (&note, tokio::sync::Notify::new());
    let entered = &begun;
    let sweep = h.marks().sweep(
        &blob,
        at(10),
        Box::pin(async move { Ok(false) }),
        Box::pin(async move {
            entered.notify_one();
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            note("removed");
            Ok(())
        }),
    );
    let write = async {
        entered.notified().await;
        assert!(
            !ok(h.marks().unmark(&blob).await, "unmark it"),
            "the sweep took the mark"
        );
        note("claimed");
    };
    let (swept, ()) = tokio::join!(sweep, write);
    assert_eq!(ok(swept, "sweep"), Swept::Removed);
    assert_eq!(
        order.into_inner().expect("not poisoned"),
        ["removed", "claimed"]
    );
}

// ===========================================================================================
// Shared references (#672)
// ===========================================================================================

/// A clock the shared-blob case moves past the grace window.
#[derive(Debug)]
struct SteppedClock(std::sync::Mutex<Timestamp>);

impl crate::store::Clock for SteppedClock {
    fn now(&self) -> Timestamp {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl SteppedClock {
    fn advance(&self, by: SignedDuration) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += by;
    }
}

/// The host counts as this clock goes, so no pass sees a jump.
impl super::purge_clock::BootClock for SteppedClock {
    fn boot_time(&self) -> std::io::Result<Option<super::purge_clock::BootTime>> {
        Ok(Some(super::purge_clock::BootTime {
            boot_id: "gc.conformance".to_owned(),
            elapsed: crate::store::Clock::now(self).duration_since(at(0)),
        }))
    }
}

/// Two assets hold one blob; purging one and collecting past the window leaves the other's
/// bytes in the store, byte-equal.
///
/// The whole pipeline rather than one port, because the property is a conjunction: the
/// **index** must count both rows that name the address and drop only the purged one's, and the
/// **collector** must ask that count before it marks and again before it sweeps. An index
/// adapter whose reference count missed a second holder, or a mark store that kept a mark the
/// collector should have cancelled, each sweeps the survivor's bytes — which is the data loss
/// #672 names. Run against an index adapter and a mark store adapter of the same backend, with
/// the in-memory blob store, quota and share doubles around them.
///
/// The asset ids are fixed, so a harness runs this on a store no other case has written.
pub async fn a_shared_blob_survives_purging_one_holder(
    index: std::sync::Arc<dyn crate::index::AssetIndex>,
    marks: std::sync::Arc<dyn CollectionStore>,
) {
    use std::sync::Arc;

    use crate::blob::{BlobStore, InMemoryBlobStore};
    use crate::index::{BlobRecord, LifecycleOp, OpAction, OpOutcome, PendingAsset, Reservation};
    use crate::store::{AlbumId, AssetId, BlobRole, OwnerId};

    let blobs = Arc::new(InMemoryBlobStore::new());
    let clock = Arc::new(SteppedClock(std::sync::Mutex::new(at(0))));
    let context = super::CollectionContext::new(
        super::References::new(
            index.clone(),
            Arc::new(crate::store::memory::InMemoryUploadSessions::with_default_ttl(clock.clone())),
            Arc::new(crate::drop::InMemoryDrops::new()),
            Arc::new(crate::share::InMemoryShares::new()),
        ),
        blobs.clone(),
        marks,
        Arc::new(crate::quota::InMemoryQuota::new()),
        clock.clone(),
        super::DEFAULT_GRACE_WINDOW,
    )
    // An applied purge ledgers each purge first (#767); the in-memory ledger is enough here.
    .with_attestation(crate::attestation::AttestationContext::new(
        Arc::new(crate::attestation::InMemoryReceipts::new()),
        Arc::new(crate::attestation::LocalAttestationKey::new(
            "gc.conformance",
            capsule_core::crypto::keys::HybridSigningKey::from_seed64(&[7; 64]),
        )),
        jiff::Timestamp::UNIX_EPOCH,
    ))
    .with_purge_clock(super::PurgeClock::new(
        Arc::new(super::purge_clock::InMemoryPurgeReadings::default()),
        clock.clone(),
    ));
    let owner = OwnerId::new("gc-shared-owner");
    let album = AlbumId::new("gc-shared-album");
    let store = |bytes: Vec<u8>| {
        let blobs = blobs.clone();
        async move {
            let address = ContentAddress::parse(&hash_bytes(&bytes).to_hex())
                .expect("a digest is an address");
            blobs
                .put(&address, &bytes)
                .await
                .expect("the blob store stores");
            address
        }
    };

    let shared_bytes = b"gc-shared/one ciphertext, two assets".to_vec();
    let shared = store(shared_bytes.clone()).await;
    let first = AssetId::new("gc-shared-first");
    let second = AssetId::new("gc-shared-second");
    let mut first_own = Vec::new();
    for asset in [&first, &second] {
        let reserved = ok(
            index
                .reserve(PendingAsset {
                    created_by: crate::store::UserId::new(owner.as_str()),
                    asset_id: asset.clone(),
                    owner_id: owner.clone(),
                    album_id: album.clone(),
                    protocol_version: "2026-01-01".to_owned(),
                    crypto_suite_id: 1,
                    created_at: at(0),
                })
                .await,
            "reserve an asset",
        );
        assert!(matches!(reserved, Reservation::Created(_)));
        for (role, address) in [
            (
                BlobRole::Provenance,
                store(format!("{asset}/provenance").into_bytes()).await,
            ),
            (
                BlobRole::Metadata,
                store(format!("{asset}/metadata").into_bytes()).await,
            ),
            (BlobRole::Original, shared.clone()),
        ] {
            if asset == &first && role != BlobRole::Original {
                first_own.push(address.clone());
            }
            ok(
                index
                    .record_blob(
                        asset,
                        BlobRecord {
                            role,
                            address,
                            size: 16,
                            manifest_sha256: None,
                            named: None,
                            amk_version: None,
                            finalized_at: at(0),
                        },
                    )
                    .await,
                "record a blob",
            );
        }
    }
    assert_eq!(
        ok(index.reference_count(&shared).await, "count references"),
        2,
        "both holders are references"
    );

    // Delete the first asset under a retention floor that has already passed, then purge it.
    let delete_manifest = store(b"gc-shared/delete manifest".to_vec()).await;
    let prior = ok(index.read(&first).await, "read the first asset")
        .expect("the first asset exists")
        .chain_head;
    let deleted = ok(
        index
            .apply_op(LifecycleOp {
                terms: crate::index::DeleteTerms::by_owner(&owner),
                asset_id: first.clone(),
                owner_id: owner.clone(),
                album_id: album.clone(),
                action: OpAction::Delete,
                manifest_hash: capsule_core::crypto::hash::Hash32([0x72; 32]),
                prior_provenance_hash: prior,
                amk_version: 1,
                provenance: crate::index::OpBlob {
                    address: delete_manifest.clone(),
                    size: b"gc-shared/delete manifest".len() as u64,
                },
                original: None,
                metadata: None,
                releases: None,
                retention_until: Some(at(1)),
                at: at(1),
            })
            .await,
        "delete the first asset",
    );
    assert!(matches!(deleted, OpOutcome::Applied { .. }), "{deleted:?}");
    clock.advance(SignedDuration::from_secs(10));
    let purged = super::purge_expired(&context, super::Mode::Apply, 64)
        .await
        .expect("purge");
    assert!(purged.purged.contains(&first), "{purged:?}");
    assert_eq!(
        ok(index.reference_count(&shared).await, "count references"),
        1,
        "the purge drops only the purged holder's reference"
    );

    // Two passes, the second past the window: the purged asset's own blobs are swept, which is
    // what shows the collector ran; the shared blob is neither marked nor swept.
    let report = ok(
        super::collect(&context, super::Mode::Apply).await,
        "collect",
    );
    assert!(!report.marked.contains(&shared), "{report:?}");
    clock.advance(super::DEFAULT_GRACE_WINDOW + SignedDuration::from_secs(1));
    let report = ok(
        super::collect(&context, super::Mode::Apply).await,
        "collect past the window",
    );
    assert!(
        first_own.iter().all(|own| report.swept.contains(own)),
        "the purged asset's own blobs are collectable: {report:?}"
    );
    assert!(!report.swept.contains(&shared), "{report:?}");

    // The survivor restores: its row still names the address, and the store hands back the
    // bytes it was given.
    let survivor = ok(index.read(&second).await, "read the survivor").expect("the survivor exists");
    let address = survivor
        .address_for(BlobRole::Original)
        .expect("the survivor still names its original");
    let restored = blobs
        .read_at(address, 0, shared_bytes.len() + 1)
        .await
        .expect("the blob store answers")
        .expect("the survivor's original is still held");
    assert_eq!(restored, shared_bytes, "the survivor restores byte-equal");
}

// ===========================================================================================
// Share links and purged assets (#1372)
// ===========================================================================================

/// The stores of one backend, and what a share link and the collector ask of them.
struct LinkCase {
    index: std::sync::Arc<dyn crate::index::AssetIndex>,
    shares: std::sync::Arc<dyn crate::share::ShareStore>,
    clock: std::sync::Arc<SteppedClock>,
    serve: crate::serve::ServeContext,
    references: super::References,
}

/// The account every link of [`a_link_neither_serves_nor_keeps_purged_bytes`] is issued by.
const ISSUER: &str = "gc-link-issuer";

impl LinkCase {
    fn new(
        index: std::sync::Arc<dyn crate::index::AssetIndex>,
        shares: std::sync::Arc<dyn crate::share::ShareStore>,
        marks: std::sync::Arc<dyn CollectionStore>,
    ) -> Self {
        use std::sync::Arc;
        let clock = Arc::new(SteppedClock(std::sync::Mutex::new(at(0))));
        let uploads: Arc<dyn crate::store::UploadSessionStore> =
            Arc::new(crate::store::memory::InMemoryUploadSessions::with_default_ttl(clock.clone()));
        let serve = crate::serve::ServeContext::new(
            index.clone(),
            Arc::new(crate::blob::InMemoryBlobStore::new()),
            marks,
            uploads.clone(),
            Arc::new(crate::serve::MembershipAuthority::new(Arc::new(
                crate::membership::InMemoryMembership::new(),
            ))),
            clock.clone(),
        );
        let references = super::References::new(
            index.clone(),
            uploads,
            Arc::new(crate::drop::InMemoryDrops::new()),
            shares.clone(),
        );
        Self {
            index,
            shares,
            clock,
            serve,
            references,
        }
    }

    /// A live link of [`ISSUER`]'s whose record is `metadata`, written straight to the store: the
    /// route's own check cannot see what happens to the address afterwards.
    async fn link(&self, metadata: &ContentAddress) -> crate::share::ShareRecord {
        let opaque_id = metadata.as_str()[..crate::share::OPAQUE_ID_HEX_LEN].to_owned();
        let record = crate::share::ShareRecord {
            opaque_id,
            owner_id: crate::store::UserId::new(ISSUER),
            scope: capsule_core::sharing::ShareScope::Album(uuid::Uuid::nil()),
            serves: [metadata.clone()].into(),
            metadata: metadata.clone(),
            wrapped_secret: None,
            expires_at: None,
            revoked_at: None,
        };
        assert_eq!(
            ok(self.shares.issue(record.clone()).await, "issue a link"),
            crate::share::IssueOutcome::Issued
        );
        record
    }

    /// Whether `link` serves its record, and what keeps the bytes of it.
    async fn standing(&self, link: &crate::share::ShareRecord) -> (bool, Option<super::Reference>) {
        let serves = crate::serve::shareable(&self.serve, link, &link.metadata)
            .await
            .expect("the serve decision is made");
        let now = crate::store::Clock::now(self.clock.as_ref());
        let kept = ok(
            self.references.keeping(&link.metadata, now).await,
            "ask what keeps a blob",
        );
        (serves, kept)
    }

    /// A published asset of `owner` whose original is `original`.
    async fn upload(&self, asset: &str, owner: &str, original: &ContentAddress) {
        use crate::store::{AlbumId, AssetId, BlobRole, OwnerId};
        let id = AssetId::new(asset);
        ok(
            self.index
                .reserve(crate::index::PendingAsset {
                    created_by: crate::store::UserId::new(OwnerId::new(owner).as_str()),
                    asset_id: id.clone(),
                    owner_id: OwnerId::new(owner),
                    album_id: AlbumId::new(format!("{owner}-album")),
                    protocol_version: "2026-01-01".to_owned(),
                    crypto_suite_id: 1,
                    created_at: at(0),
                })
                .await,
            "reserve an asset",
        );
        for (role, address) in [
            (BlobRole::Provenance, address(asset, "provenance")),
            (BlobRole::Metadata, address(asset, "metadata")),
            (BlobRole::Original, original.clone()),
        ] {
            let recorded = ok(
                self.index
                    .record_blob(
                        &id,
                        crate::index::BlobRecord {
                            role,
                            address,
                            size: 16,
                            manifest_sha256: None,
                            named: None,
                            amk_version: None,
                            finalized_at: at(0),
                        },
                    )
                    .await,
                "record a blob",
            );
            assert!(
                matches!(recorded, crate::index::BlobOutcome::Recorded { .. }),
                "{recorded:?}"
            );
        }
    }

    /// Apply `action` to `asset`, naming `metadata` as its metadata blob where there is one.
    async fn write(
        &self,
        asset: &str,
        action: crate::index::OpAction,
        metadata: Option<ContentAddress>,
    ) {
        let id = crate::store::AssetId::new(asset);
        let row = ok(self.index.read(&id).await, "read an asset").expect("the asset exists");
        let provenance = address(asset, action.as_str());
        let sized = |address| crate::index::OpBlob { address, size: 16 };
        let applied = ok(
            self.index
                .apply_op(crate::index::LifecycleOp {
                    terms: crate::index::DeleteTerms::by_owner(&row.owner_id),
                    asset_id: id,
                    owner_id: row.owner_id,
                    album_id: row.album_id,
                    action,
                    manifest_hash: capsule_core::crypto::hash::Hash32::from_hex(
                        provenance.as_str(),
                    )
                    .expect("a digest"),
                    prior_provenance_hash: row.chain_head,
                    amk_version: 1,
                    provenance: sized(provenance),
                    original: None,
                    metadata: metadata.map(sized),
                    releases: None,
                    retention_until: Some(
                        crate::store::Clock::now(self.clock.as_ref())
                            + SignedDuration::from_secs(5),
                    ),
                    at: crate::store::Clock::now(self.clock.as_ref()),
                })
                .await,
            "write to an asset",
        );
        assert!(
            matches!(applied, crate::index::OpOutcome::Applied { .. }),
            "{applied:?}"
        );
    }

    /// Delete `asset`, let its window close, and purge it, asserting that `link` serves nothing
    /// from the close on.
    async fn delete_and_purge(&self, asset: &str, link: &crate::share::ShareRecord) {
        self.write(asset, crate::index::OpAction::Delete, None)
            .await;
        self.clock.advance(SignedDuration::from_secs(10));
        assert!(!self.standing(link).await.0, "{asset}: its window closed");
        let now = crate::store::Clock::now(self.clock.as_ref());
        let purged = ok(
            self.index
                .purge(&crate::store::AssetId::new(asset), now)
                .await,
            "purge",
        );
        assert!(
            matches!(purged, crate::index::PurgeOutcome::Purged(_)),
            "{purged:?}"
        );
    }
}

/// A link whose record is an asset's blob, as a modified client can issue, serves it only as that
/// asset allows, and after the purge neither serves it nor keeps its bytes. In every order.
///
/// A property of the index and the share store together: the purge must record what it dropped in
/// the write that drops it, and the serve path and the collector must both ask.
///
/// The ids are fixed, so a harness runs this on stores no other case has written.
pub async fn a_link_neither_serves_nor_keeps_purged_bytes(
    index: std::sync::Arc<dyn crate::index::AssetIndex>,
    shares: std::sync::Arc<dyn crate::share::ShareStore>,
    marks: std::sync::Arc<dyn CollectionStore>,
) {
    use super::Reference::{Asset, Share};
    use crate::index::{OpAction, ServingHold};

    let case = LinkCase::new(index, shares, marks);
    let photo = |name: &str| address("gc-link", name);
    let nothing = (false, None);

    // What the exemption is for.
    let honest = case.link(&photo("a real record")).await;
    assert_eq!(case.standing(&honest).await, (true, Some(Share)));

    // Issued while the asset references it, then taken down, then purged.
    case.upload("gc-link-before", ISSUER, &photo("before"))
        .await;
    let link = case.link(&photo("before")).await;
    assert_eq!(case.standing(&link).await, (true, Some(Asset)));
    ok(
        case.index
            .set_hold(
                &crate::store::AssetId::new("gc-link-before"),
                Some(ServingHold::Takedown),
            )
            .await,
        "place a hold",
    );
    assert_eq!(case.standing(&link).await, (false, Some(Asset)));
    case.delete_and_purge("gc-link-before", &link).await;
    assert_eq!(case.standing(&link).await, nothing);

    // Issued first, and the same bytes uploaded afterwards.
    let link = case.link(&photo("after")).await;
    assert_eq!(case.standing(&link).await, (true, Some(Share)));
    case.upload("gc-link-after", ISSUER, &photo("after")).await;
    assert_eq!(case.standing(&link).await, (true, Some(Asset)));
    case.delete_and_purge("gc-link-after", &link).await;
    assert_eq!(case.standing(&link).await, nothing);

    // Issued after the purge.
    let link = case.link(&address("gc-link-after", "metadata")).await;
    assert_eq!(case.standing(&link).await, nothing);

    // Held by two assets of the issuer's and one of a stranger's, which go one by one.
    let link = case.link(&photo("shared")).await;
    for (asset, owner) in [
        ("gc-link-shared-1", ISSUER),
        ("gc-link-shared-2", ISSUER),
        ("gc-link-shared-3", "gc-link-stranger"),
    ] {
        case.upload(asset, owner, &photo("shared")).await;
    }
    case.write("gc-link-shared-1", OpAction::Delete, None).await;
    case.clock.advance(SignedDuration::from_secs(10));
    let now = crate::store::Clock::now(case.clock.as_ref());
    ok(
        case.index
            .purge(&crate::store::AssetId::new("gc-link-shared-1"), now)
            .await,
        "purge",
    );
    assert_eq!(
        case.standing(&link).await,
        (true, Some(Asset)),
        "the issuer's other asset still holds it"
    );
    case.delete_and_purge("gc-link-shared-2", &link).await;
    assert_eq!(
        case.standing(&link).await,
        (false, Some(Asset)),
        "a stranger's asset keeps the bytes and lends the link nothing"
    );
    case.delete_and_purge("gc-link-shared-3", &link).await;
    assert_eq!(case.standing(&link).await, nothing);

    // A blob an edit replaced is let go of as a purged one is.
    case.upload("gc-link-edited", ISSUER, &photo("edited"))
        .await;
    let link = case.link(&address("gc-link-edited", "metadata")).await;
    case.write(
        "gc-link-edited",
        OpAction::MetadataUpdate,
        Some(photo("new metadata")),
    )
    .await;
    assert_eq!(case.standing(&link).await, nothing);

    assert_eq!(case.standing(&honest).await, (true, Some(Share)));
}

// ===========================================================================================
// Faults and interleavings
// ===========================================================================================

/// A pulled-album claim that commits at the one point only a forced interleaving reaches: after
/// the collector has asked whether anything holds the blob, and before it removes it.
#[derive(Debug, Default)]
struct ClaimAtTheSweep(std::sync::atomic::AtomicBool);

impl super::HeldBlobs for ClaimAtTheSweep {
    fn holds<'a>(&'a self, _address: &'a ContentAddress) -> crate::store::StoreFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }

    fn sweep_unless_held<'a>(
        &'a self,
        _address: &'a ContentAddress,
        sweep: crate::store::StoreFuture<'a, ()>,
    ) -> crate::store::StoreFuture<'a, bool> {
        Box::pin(async move {
            if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(true);
            }
            sweep.await?;
            Ok(false)
        })
    }
}

/// One orphan blob, already marked, and the collector over it.
struct MarkedOrphan {
    context: super::CollectionContext,
    blobs: std::sync::Arc<crate::blob::InMemoryBlobStore>,
    clock: std::sync::Arc<SteppedClock>,
    claims: std::sync::Arc<ClaimAtTheSweep>,
    address: ContentAddress,
    marked_at: Timestamp,
}

impl MarkedOrphan {
    /// A fresh collector over `marks`, after the pass that marks `case`'s one orphan.
    async fn new(marks: std::sync::Arc<dyn CollectionStore>, case: &str) -> Self {
        use std::sync::Arc;

        use crate::blob::BlobStore;

        let marked_at = at(1_000_000);
        let blobs = Arc::new(crate::blob::InMemoryBlobStore::new());
        let clock = Arc::new(SteppedClock(std::sync::Mutex::new(marked_at)));
        let claims = Arc::new(ClaimAtTheSweep::default());
        let address = address(case, "orphan");
        ok(marks.unmark(&address).await, "clear an earlier run's mark");
        blobs
            .put(&address, b"an orphan")
            .await
            .expect("the blob store stores");
        let context = super::CollectionContext::new(
            super::References::new(
                Arc::new(crate::index::memory::InMemoryAssetIndex::new()),
                Arc::new(
                    crate::store::memory::InMemoryUploadSessions::with_default_ttl(clock.clone()),
                ),
                Arc::new(crate::drop::InMemoryDrops::new()),
                Arc::new(crate::share::InMemoryShares::new()),
            )
            .with_held_blobs(claims.clone()),
            blobs.clone(),
            marks,
            Arc::new(crate::quota::InMemoryQuota::new()),
            clock.clone(),
            super::DEFAULT_GRACE_WINDOW,
        );
        let report = ok(
            super::collect(&context, super::Mode::Apply).await,
            "the marking pass",
        );
        assert_eq!(report.marked, vec![address.clone()]);
        Self {
            context,
            blobs,
            clock,
            claims,
            address,
            marked_at,
        }
    }

    /// One applied pass.
    async fn collect(&self) -> Result<super::CollectionReport, StoreError> {
        super::collect(&self.context, super::Mode::Apply).await
    }

    /// Whether the store still holds the blob.
    async fn is_stored(&self) -> bool {
        use crate::blob::BlobStore;

        self.blobs
            .stat(&self.address)
            .await
            .expect("the blob store answers")
            .is_some()
    }

    /// The mark's instant, if the blob is marked.
    async fn marked_since(&self) -> Option<Timestamp> {
        ok(
            self.context.marks().marked_since(&self.address).await,
            "marked_since",
        )
    }
}

/// A clock stepped back past the mark sweeps nothing and moves no mark, and the window still
/// ends where it was to end.
pub async fn a_clock_stepped_back_sweeps_nothing_early(marks: std::sync::Arc<dyn CollectionStore>) {
    let orphan = MarkedOrphan::new(marks, "stepped-back").await;
    for step in [
        SignedDuration::from_hours(-48),
        SignedDuration::from_hours(48) + super::DEFAULT_GRACE_WINDOW,
    ] {
        orphan.clock.advance(step);
        let report = ok(orphan.collect().await, "a pass inside the window");
        assert_eq!(report, super::CollectionReport::default());
        assert!(orphan.is_stored().await);
        assert_eq!(orphan.marked_since().await, Some(orphan.marked_at));
    }

    orphan.clock.advance(SignedDuration::from_secs(1));
    let report = ok(orphan.collect().await, "a pass past the window");
    assert_eq!(report.swept, vec![orphan.address.clone()]);
}

/// A removal the disk refuses fails the pass with the mark kept, so the next pass sweeps the
/// blob instead of forgetting it or starting its window again.
pub async fn a_removal_that_fails_keeps_the_mark(marks: std::sync::Arc<dyn CollectionStore>) {
    use crate::blob::conformance::Harness as _;

    let orphan = MarkedOrphan::new(marks, "failed-removal").await;
    orphan
        .clock
        .advance(super::DEFAULT_GRACE_WINDOW + SignedDuration::from_secs(1));

    orphan.blobs.faults().arm(0);
    let outcome = orphan.collect().await;
    assert!(orphan.blobs.faults().disarm(), "the removal met the fault");
    assert!(outcome.is_err(), "a pass reports what the disk did");
    assert!(orphan.is_stored().await);
    assert_eq!(orphan.marked_since().await, Some(orphan.marked_at));

    let report = ok(orphan.collect().await, "the pass after the fault");
    assert_eq!(report.swept, vec![orphan.address.clone()]);
    assert!(!orphan.is_stored().await);
    assert_eq!(orphan.marked_since().await, None);
}

/// A claim that commits after the collector's last question and before its removal keeps the
/// bytes and cancels the mark, so a later release starts a whole new window.
pub async fn a_claim_landing_at_the_sweep_keeps_the_blob(
    marks: std::sync::Arc<dyn CollectionStore>,
) {
    let orphan = MarkedOrphan::new(marks, "claimed-at-sweep").await;
    orphan
        .clock
        .advance(super::DEFAULT_GRACE_WINDOW + SignedDuration::from_secs(1));

    orphan
        .claims
        .0
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let report = ok(orphan.collect().await, "the contested pass");
    assert_eq!(report.unmarked, vec![orphan.address.clone()]);
    assert!(report.swept.is_empty(), "{report:?}");
    assert!(orphan.is_stored().await);
    assert_eq!(orphan.marked_since().await, None);
}

// ===========================================================================================
// The whole suite
// ===========================================================================================

/// Run every case above against one harness, in order.
pub async fn run_all(h: &dyn Harness) {
    an_unmarked_address_has_no_mark(h).await;
    the_first_mark_is_recorded_with_its_instant(h).await;
    marking_twice_is_one_mark_restamped(h).await;
    the_mark_instant_round_trips_to_the_microsecond(h).await;
    unmarking_removes_the_mark_once(h).await;
    unmarking_an_unknown_address_changes_nothing(h).await;
    a_mark_after_an_unmark_is_a_fresh_mark(h).await;
    marks_do_not_leak_between_addresses(h).await;
    the_listing_is_in_address_order(h).await;
    a_sweep_needs_the_mark_and_no_reference(h).await;
    an_unmark_waits_for_the_sweep(h).await;
}

/// Run every fault and interleaving case against one mark store, in order.
pub async fn run_collector(marks: std::sync::Arc<dyn CollectionStore>) {
    a_clock_stepped_back_sweeps_nothing_early(marks.clone()).await;
    a_removal_that_fails_keeps_the_mark(marks.clone()).await;
    a_claim_landing_at_the_sweep_keeps_the_blob(marks).await;
}

#[cfg(test)]
mod tests;

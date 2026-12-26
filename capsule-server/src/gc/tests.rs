//! The collector's own suite.
//!
//! Every case here is really the same question from a different angle: *would this pass have
//! deleted bytes something still needs?* The mark, the window, the re-confirmation and the
//! dangling arm all exist to make the answer no, so the suite is weighted toward the cases
//! where a naive collector would say yes.

use std::sync::Arc;

use capsule_core::crypto::hash::{Hash32, hash_bytes};

use super::memory::InMemoryCollection;
use super::*;
use crate::attestation::{
    AttestationContext, InMemoryReceipts, LocalAttestationKey, PublishedKey, ReceiptSigner as _,
};
use crate::blob::{BlobStore, InMemoryBlobStore};
use crate::index::memory::InMemoryAssetIndex;
use crate::index::{
    AssetIndex, BlobRecord, LifecycleOp, OpAction, OpOutcome, PendingAsset, Reservation,
};
use crate::ledger::replay::LedgerKeys;
use crate::ledger::{InMemoryLedger, LedgerError, LedgerEvent, OwnerLedger};
use crate::store::{AlbumId, BlobRole, Clock, OwnerId, SystemClock};

/// The attestation key every harness signs its owner-ledger entries with.
fn attestation_key() -> Arc<LocalAttestationKey> {
    Arc::new(LocalAttestationKey::new(
        "gc.test",
        capsule_core::crypto::keys::HybridSigningKey::from_seed64(&[7; 64]),
    ))
}

/// An attestation context appending to `ledger`.
fn attestation_over(ledger: Arc<dyn OwnerLedger>) -> AttestationContext {
    AttestationContext::new(
        Arc::new(InMemoryReceipts::new()),
        attestation_key(),
        Timestamp::UNIX_EPOCH,
    )
    .with_ledger(ledger)
}

/// A test clock that starts at the epoch and moves when told.
#[derive(Debug, Default)]
pub(super) struct StepClock(std::sync::Mutex<Timestamp>);

impl StepClock {
    fn new() -> Arc<Self> {
        Arc::new(Self(std::sync::Mutex::new(Timestamp::UNIX_EPOCH)))
    }

    pub(super) fn advance(&self, by: SignedDuration) {
        let mut now = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *now += by;
    }
}

impl crate::store::Clock for StepClock {
    fn now(&self) -> Timestamp {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The host counts as this clock goes, so no pass sees a jump.
impl purge_clock::BootClock for StepClock {
    fn boot_time(&self) -> std::io::Result<Option<purge_clock::BootTime>> {
        Ok(Some(purge_clock::BootTime {
            boot_id: "gc.test".to_owned(),
            elapsed: self.now().duration_since(Timestamp::UNIX_EPOCH),
        }))
    }
}

/// A purge clock over a host that counts as `clock` goes.
fn purge_clock_of(clock: &Arc<StepClock>) -> PurgeClock {
    PurgeClock::new(
        Arc::new(purge_clock::InMemoryPurgeReadings::default()),
        clock.clone(),
    )
}

/// The four collaborators plus the clock, assembled.
pub(super) struct Harness {
    pub(super) context: CollectionContext,
    pub(super) index: Arc<InMemoryAssetIndex>,
    pub(super) blobs: Arc<InMemoryBlobStore>,
    marks: Arc<InMemoryCollection>,
    quotas: Arc<crate::quota::InMemoryQuota>,
    shares: Arc<crate::share::InMemoryShares>,
    uploads: Arc<crate::store::memory::InMemoryUploadSessions>,
    drops: Arc<crate::drop::InMemoryDrops>,
    pub(super) clock: Arc<StepClock>,
    /// The owner ledgers the purge appends to.
    ledger: Arc<InMemoryLedger>,
    /// Signs into [`Self::ledger`].
    attestation: AttestationContext,
}

impl Harness {
    pub(super) fn new() -> Self {
        let index = Arc::new(InMemoryAssetIndex::new());
        let blobs = Arc::new(InMemoryBlobStore::new());
        let marks = Arc::new(InMemoryCollection::new());
        let quotas = Arc::new(crate::quota::InMemoryQuota::new());
        let shares = Arc::new(crate::share::InMemoryShares::new());
        let clock = StepClock::new();
        let uploads =
            Arc::new(crate::store::memory::InMemoryUploadSessions::with_default_ttl(clock.clone()));
        let drops = Arc::new(crate::drop::InMemoryDrops::new());
        let ledger = Arc::new(InMemoryLedger::new());
        let attestation = attestation_over(ledger.clone());
        let context = CollectionContext::new(
            References::new(
                index.clone(),
                uploads.clone(),
                drops.clone(),
                shares.clone(),
            ),
            blobs.clone(),
            marks.clone(),
            quotas.clone(),
            clock.clone(),
            DEFAULT_GRACE_WINDOW,
        )
        .with_attestation(attestation.clone())
        .with_purge_clock(purge_clock_of(&clock));
        Self {
            context,
            index,
            blobs,
            marks,
            quotas,
            shares,
            uploads,
            drops,
            clock,
            ledger,
            attestation,
        }
    }

    /// A collector over these stores whose index is `index`, ledgering through `attestation`.
    fn collector(
        &self,
        index: Arc<dyn AssetIndex>,
        attestation: Option<AttestationContext>,
    ) -> CollectionContext {
        let context = CollectionContext::new(
            References::new(
                index,
                self.uploads.clone(),
                self.drops.clone(),
                self.shares.clone(),
            ),
            self.blobs.clone(),
            self.marks.clone(),
            self.quotas.clone(),
            self.clock.clone(),
            DEFAULT_GRACE_WINDOW,
        )
        .with_purge_clock(purge_clock_of(&self.clock));
        match attestation {
            Some(attestation) => context.with_attestation(attestation),
            None => context,
        }
    }

    /// The collector, also counting `held`'s claims.
    fn counting(&self, held: Arc<dyn HeldBlobs>) -> CollectionContext {
        let mut context = self.context.clone();
        context.references = context.references.with_held_blobs(held);
        context
    }

    /// The owner ledger of the harness's one owner, as appended so far.
    async fn ledger_entries(&self) -> Vec<crate::ledger::LedgerEntry> {
        self.ledger
            .scan(&OwnerId::new("gc-owner"))
            .await
            .expect("the ledger scans")
            .entries
    }

    /// Issue a link that serves `serves`, the first of them its metadata record.
    async fn share(
        &self,
        tag: u8,
        serves: &[&ContentAddress],
        expires_at: Option<Timestamp>,
    ) -> String {
        use crate::share::{IssueOutcome, ShareRecord, ShareStore as _};
        let opaque_id = format!("{tag:032x}");
        let outcome = self
            .shares
            .issue(ShareRecord {
                opaque_id: opaque_id.clone(),
                owner_id: crate::store::UserId::new("gc-owner"),
                scope: capsule_core::sharing::ShareScope::Album(uuid::Uuid::nil()),
                serves: serves.iter().map(|address| (*address).clone()).collect(),
                metadata: serves[0].clone(),
                wrapped_secret: None,
                expires_at,
                revoked_at: None,
            })
            .await
            .expect("the share store issues");
        assert_eq!(outcome, IssueOutcome::Issued);
        opaque_id
    }

    /// Put `bytes` in the store and return their address.
    async fn store(&self, bytes: &[u8]) -> ContentAddress {
        let address = ContentAddress::parse(&hash_bytes(bytes).to_hex()).expect("an address");
        self.blobs.put(&address, bytes).await.expect("stored");
        address
    }

    /// Store `bytes` and name them as a lifecycle op's blob, at their size.
    async fn op_blob(&self, bytes: &[u8]) -> crate::index::OpBlob {
        crate::index::OpBlob {
            address: self.store(bytes).await,
            size: bytes.len() as u64,
        }
    }

    /// Publish `asset` holding `bytes` as a derivative, and return the address.
    pub(super) async fn publish(&self, asset: &str, bytes: &[u8]) -> ContentAddress {
        let id = AssetId::new(asset);
        let reserved = self
            .index
            .reserve(PendingAsset {
                created_by: crate::store::UserId::new(OwnerId::new("gc-owner").as_str()),
                asset_id: id.clone(),
                owner_id: OwnerId::new("gc-owner"),
                album_id: AlbumId::new("gc-album"),
                protocol_version: "2026-01-01".to_owned(),
                crypto_suite_id: 1,
                created_at: Timestamp::UNIX_EPOCH,
            })
            .await
            .expect("the index reserves");
        assert!(matches!(reserved, Reservation::Created(_)));

        for (role, seed) in [
            (BlobRole::Provenance, format!("{asset}-provenance")),
            (BlobRole::Metadata, format!("{asset}-metadata")),
        ] {
            let address = self.store(seed.as_bytes()).await;
            self.record(&id, role, &address).await;
        }
        let address = self.store(bytes).await;
        self.record(&id, BlobRole::Derivative, &address).await;
        address
    }

    async fn record(&self, asset: &AssetId, role: BlobRole, address: &ContentAddress) {
        self.index
            .record_blob(
                asset,
                BlobRecord {
                    role,
                    address: address.clone(),
                    size: 16,
                    manifest_sha256: None,
                    named: None,
                    amk_version: None,
                    finalized_at: Timestamp::UNIX_EPOCH,
                },
            )
            .await
            .expect("the index records");
    }

    /// Tombstone `asset` with a retention floor.
    async fn delete(&self, asset: &str, retention_until: Option<Timestamp>, seed: u8) {
        let outcome = self
            .index
            .apply_op(LifecycleOp {
                terms: crate::index::DeleteTerms::by_owner(&OwnerId::new("gc-owner")),
                asset_id: AssetId::new(asset),
                owner_id: OwnerId::new("gc-owner"),
                album_id: AlbumId::new("gc-album"),
                action: OpAction::Delete,
                manifest_hash: Hash32([seed; 32]),
                prior_provenance_hash: self
                    .index
                    .read(&AssetId::new(asset))
                    .await
                    .expect("read")
                    .expect("the row exists")
                    .chain_head,
                amk_version: 1,
                provenance: self
                    .op_blob(format!("{asset}-delete-manifest").as_bytes())
                    .await,
                original: None,
                metadata: None,
                releases: None,
                retention_until,
                at: self.clock.now(),
            })
            .await
            .expect("the index applies");
        assert!(matches!(outcome, OpOutcome::Applied { .. }));
    }
}

use crate::quota::QuotaStore as _;

impl Harness {
    /// Charge `address` to `user` so a later sweep has something to credit back.
    async fn charge(&self, user: &str, address: &ContentAddress, size: u64) {
        let outcome = self
            .quotas
            .charge(
                &crate::store::UserId::new(user),
                address,
                size,
                self.clock.now(),
                crate::quota::QuotaLimits::unlimited(),
            )
            .await
            .expect("the ledger charges");
        assert!(matches!(
            outcome,
            crate::quota::ChargeOutcome::Charged { .. }
        ));
    }

    /// What `user` currently owes.
    async fn used(&self, user: &str) -> u64 {
        self.quotas
            .usage(&crate::store::UserId::new(user))
            .await
            .expect("the ledger answers")
            .used
    }
}

/// A day, for readability.
fn days(n: i64) -> SignedDuration {
    SignedDuration::from_hours(n * 24)
}

// ===========================================================================================

#[tokio::test]
async fn a_referenced_blob_is_never_marked() {
    let h = Harness::new();
    h.publish("live", b"referenced bytes").await;

    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert!(
        report.marked.is_empty(),
        "every blob in the store belongs to a live asset, so nothing is collectable"
    );
    assert!(report.swept.is_empty());
}

#[tokio::test]
async fn an_orphan_is_marked_then_swept_after_the_window() {
    let h = Harness::new();
    let orphan = h.store(b"a finalization-crash orphan").await;

    // First pass: zero references, so it is marked and nothing else.
    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert_eq!(report.marked, vec![orphan.clone()]);
    assert!(report.swept.is_empty(), "a mark is not a sweep");
    assert!(h.blobs.stat(&orphan).await.expect("stat").is_some());

    // Inside the window: still nothing.
    h.clock.advance(days(1) - SignedDuration::from_hours(1));
    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert!(report.marked.is_empty());
    assert!(report.swept.is_empty());

    // Past it: swept, and the mark goes with the bytes.
    h.clock.advance(SignedDuration::from_hours(2));
    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert_eq!(report.swept, vec![orphan.clone()]);
    assert!(h.blobs.stat(&orphan).await.expect("stat").is_none());
    assert_eq!(h.marks.marks().await.expect("marks"), Vec::new());
}

#[tokio::test]
async fn a_reference_reappearing_during_the_window_cancels_the_mark() {
    let h = Harness::new();
    let shared = h.store(b"an in-flight finalization's bytes").await;
    collect(&h.context, Mode::Apply).await.expect("a pass");
    assert_eq!(h.marks.marks().await.expect("marks").len(), 1);

    // The retry lands: an asset now references it.
    h.publish("late", b"an unrelated derivative").await;
    h.record(&AssetId::new("late"), BlobRole::Derivative, &shared)
        .await;

    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert_eq!(
        report.unmarked,
        vec![shared.clone()],
        "a reference reappearing mid-window must cancel the mark, not merely defer the sweep"
    );

    // And the window does not resume where it left off: past the original grace, still there.
    h.clock.advance(days(2));
    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert!(report.swept.is_empty());
    assert!(h.blobs.stat(&shared).await.expect("stat").is_some());
}

/// #653: a share link's sealed metadata record has no asset row, and a live link must keep it.
#[tokio::test]
async fn a_live_shares_record_is_never_marked() {
    let h = Harness::new();
    let record = h.store(b"a sealed share-metadata/v2 record").await;
    let covered = h.publish("covered", b"an original the link serves").await;
    h.share(1, &[&record, &covered], None).await;

    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert!(report.marked.is_empty(), "{report:?}");
    h.clock.advance(days(3));
    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert!(
        report.marked.is_empty() && report.swept.is_empty(),
        "{report:?}"
    );
    assert!(h.blobs.stat(&record).await.expect("stat").is_some());
    assert!(h.blobs.stat(&covered).await.expect("stat").is_some());
}

/// Once the last link naming a blob is revoked, the blob is an ordinary orphan.
#[tokio::test]
async fn a_revoked_shares_blob_is_marked_then_swept() {
    use crate::share::ShareStore as _;
    let h = Harness::new();
    let record = h.store(b"a record whose link is revoked").await;
    let id = h.share(2, &[&record], None).await;
    assert!(
        h.shares
            .revoke(&crate::store::UserId::new("gc-owner"), &id, h.clock.now())
            .await
            .expect("revoke")
    );

    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert_eq!(report.marked, vec![record.clone()]);
    h.clock.advance(days(2));
    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert_eq!(report.swept, vec![record.clone()]);
    assert!(h.blobs.stat(&record).await.expect("stat").is_none());
}

/// An expiring link holds its blob until the expiry and not after; a link issued mid-window over
/// the same blob cancels the mark, exactly as an asset reference reappearing would.
#[tokio::test]
async fn an_expired_shares_blob_is_collectable_and_a_new_link_reprieves_it() {
    let h = Harness::new();
    let record = h.store(b"a record whose link expires").await;
    h.share(3, &[&record], Some(h.clock.now() + days(1))).await;

    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert!(
        report.marked.is_empty(),
        "live until its expiry: {report:?}"
    );

    h.clock.advance(days(1));
    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert_eq!(
        report.marked,
        vec![record.clone()],
        "not live at its expiry instant"
    );

    h.share(4, &[&record], None).await;
    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert_eq!(report.unmarked, vec![record.clone()]);
    h.clock.advance(days(2));
    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert!(report.swept.is_empty(), "{report:?}");
}

#[tokio::test]
async fn a_dry_run_changes_nothing() {
    let h = Harness::new();
    let orphan = h.store(b"an orphan under a dry run").await;

    let report = collect(&h.context, Mode::DryRun).await.expect("a pass");
    assert_eq!(report.marked, vec![orphan.clone()]);
    assert_eq!(
        h.marks.marks().await.expect("marks"),
        Vec::new(),
        "a dry run that marked would make the next real pass sweep a window early"
    );

    h.clock.advance(days(2));
    let report = collect(&h.context, Mode::DryRun).await.expect("a pass");
    assert_eq!(
        report.marked,
        vec![orphan.clone()],
        "still unmarked, so a second dry run reports the same first step"
    );
    assert!(h.blobs.stat(&orphan).await.expect("stat").is_some());
}

/// A staged upload publishes an asset before its original lands. The missing original is no
/// dangling reference, and a pass over the store takes nothing of the asset (O3 of the download
/// design).
#[tokio::test]
async fn an_original_that_has_not_landed_is_no_dangling_reference() {
    let h = Harness::new();
    let held = h.publish("staged", b"a thumbnail").await;
    let original = ContentAddress::parse(&hash_bytes(b"still on the phone").to_hex())
        .expect("a content address");

    let found = dangling(&h.context, &[held, original])
        .await
        .expect("the check runs");
    assert_eq!(found, Vec::new());
    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert!(report.marked.is_empty() && report.swept.is_empty());
}

#[tokio::test]
async fn a_dangling_reference_is_reported_and_never_deleted() {
    let h = Harness::new();
    let held = h.publish("dangling", b"bytes that go missing").await;
    h.blobs.remove(&held).await.expect("the store removes");

    let found = dangling(&h.context, std::slice::from_ref(&held))
        .await
        .expect("the check runs");
    assert_eq!(found, vec![held.clone()]);

    // And it is not collectable: the row still references it, so a collection pass sees a
    // reference count above zero for an address the store does not hold.
    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert!(!report.swept.contains(&held));
    assert_eq!(
        h.index
            .read(&AssetId::new("dangling"))
            .await
            .expect("read")
            .expect("the row exists")
            .blobs
            .len(),
        3,
        "erasing the row would destroy the only record that the asset should exist"
    );
}

#[tokio::test]
async fn a_tombstoned_assets_blobs_are_still_referenced() {
    let h = Harness::new();
    let held = h.publish("deleted", b"trash still occupies storage").await;
    h.delete("deleted", Some(Timestamp::UNIX_EPOCH + days(30)), 1)
        .await;

    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert!(
        !report.marked.contains(&held),
        "deleting is not purging: the bytes stay until the signed retention window has passed, \
         which is what makes trash recoverable"
    );
}

#[tokio::test]
async fn the_purge_honours_the_signed_retention_floor() {
    let h = Harness::new();
    let held = h.publish("retained", b"a photo in the trash").await;
    h.delete("retained", Some(Timestamp::UNIX_EPOCH + days(30)), 1)
        .await;

    // Halfway through: refused, and reported as waiting.
    h.clock.advance(days(15));
    let report = purge_expired(&h.context, Mode::Apply, 10)
        .await
        .expect("a pass");
    assert!(report.purged.is_empty());
    assert_eq!(report.retained, vec![AssetId::new("retained")]);

    // Past it: purged, and the blob becomes collectable.
    h.clock.advance(days(16));
    let report = purge_expired(&h.context, Mode::Apply, 10)
        .await
        .expect("a pass");
    assert_eq!(report.purged, vec![AssetId::new("retained")]);

    let row = h
        .index
        .read(&AssetId::new("retained"))
        .await
        .expect("read")
        .expect("the row exists");
    assert!(row.blobs.is_empty());
    assert_eq!(
        row.state,
        crate::index::AssetState::Tombstoned,
        "the tombstone stays: a client that has not synced since the delete still has to learn \
         about it, so removing the row would make the deletion invisible rather than final"
    );

    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert!(report.marked.contains(&held));
}

/// A host for which no time passes, whatever the clock says.
#[derive(Debug)]
struct StoppedBootClock;

impl purge_clock::BootClock for StoppedBootClock {
    fn boot_time(&self) -> std::io::Result<Option<purge_clock::BootTime>> {
        Ok(Some(purge_clock::BootTime {
            boot_id: "gc.test".to_owned(),
            elapsed: SignedDuration::from_secs(1),
        }))
    }
}

#[tokio::test]
async fn a_clock_that_jumped_past_the_retention_floor_purges_nothing() {
    let h = Harness::new();
    let context = h.context.clone().with_purge_clock(PurgeClock::new(
        Arc::new(purge_clock::InMemoryPurgeReadings::default()),
        Arc::new(StoppedBootClock),
    ));
    let held = h.publish("jumped", b"a photo still in the trash").await;
    h.delete("jumped", Some(Timestamp::UNIX_EPOCH + days(30)), 1)
        .await;
    purge_expired(&context, Mode::Apply, 10)
        .await
        .expect("the first pass runs");

    // The clock says the window is over, and the host says no time passed.
    h.clock.advance(days(31));
    for mode in [Mode::DryRun, Mode::Apply] {
        let refused = purge_expired(&context, mode, 10).await;
        assert!(
            matches!(refused, Err(PurgeError::ClockJumped { .. })),
            "{refused:?}"
        );
    }
    let blobs = || async {
        h.index
            .read(&AssetId::new("jumped"))
            .await
            .expect("read")
            .expect("the row exists")
            .blobs
    };
    assert!(blobs().await.iter().any(|blob| blob.address == held));
    assert!(h.ledger_entries().await.is_empty(), "nothing was ledgered");

    // The operator says the clock is right.
    let report = purge_expired(
        &context.acknowledging(Some(Timestamp::UNIX_EPOCH)),
        Mode::Apply,
        10,
    )
    .await
    .expect("an acknowledged pass runs");
    assert_eq!(report.purged, vec![AssetId::new("jumped")]);
    assert!(blobs().await.is_empty());
}

#[tokio::test]
async fn an_applied_purge_without_a_purge_clock_is_refused() {
    let h = Harness::new();
    let mut context = h.context.clone();
    context.purge_clock = None;
    let error = purge_expired(&context, Mode::Apply, 10)
        .await
        .expect_err("nothing checks the clock");
    assert!(error.to_string().contains("purge clock"), "{error}");
    purge_expired(&context, Mode::DryRun, 10)
        .await
        .expect("a dry run deletes nothing");
}

#[tokio::test]
async fn a_purged_tombstone_is_not_reported_again_nor_holds_a_bounded_pass_back() {
    let h = Harness::new();
    h.publish("first", b"deleted first").await;
    h.delete("first", Some(Timestamp::UNIX_EPOCH), 1).await;
    h.clock.advance(days(1));
    let report = purge_expired(&h.context, Mode::Apply, 1)
        .await
        .expect("a pass");
    assert_eq!(report.purged, vec![AssetId::new("first")]);

    // A later deletion, behind the purged one in the oldest-first listing.
    h.publish("second", b"deleted later").await;
    h.delete("second", Some(Timestamp::UNIX_EPOCH), 2).await;
    h.clock.advance(days(1));
    let report = purge_expired(&h.context, Mode::Apply, 1)
        .await
        .expect("a pass");
    assert_eq!(
        report.purged,
        vec![AssetId::new("second")],
        "a page of one goes to the tombstone still holding bytes, not the one already emptied"
    );

    let report = purge_expired(&h.context, Mode::Apply, 10)
        .await
        .expect("a pass");
    assert_eq!(report, PurgeReport::default(), "nothing is left to purge");
}

#[tokio::test]
async fn a_tombstone_with_no_signed_retention_is_never_purged() {
    let h = Harness::new();
    h.publish("floorless", b"a delete whose manifest carried no floor")
        .await;
    h.delete("floorless", None, 1).await;

    h.clock.advance(days(3650));
    let report = purge_expired(&h.context, Mode::Apply, 10)
        .await
        .expect("a pass");
    assert!(
        report.purged.is_empty(),
        "absent is not 'immediately' — reading it that way would purge exactly the assets whose \
         delete manifest the server failed to project a field out of"
    );
    assert_eq!(report.retained, vec![AssetId::new("floorless")]);
}

#[tokio::test]
async fn a_restore_clears_the_retention_floor() {
    let h = Harness::new();
    h.publish("restored", b"deleted then recovered").await;
    h.delete("restored", Some(Timestamp::UNIX_EPOCH + days(30)), 1)
        .await;

    let id = AssetId::new("restored");
    let head = h
        .index
        .read(&id)
        .await
        .expect("read")
        .expect("row")
        .chain_head;
    h.index
        .apply_op(LifecycleOp {
            terms: crate::index::DeleteTerms::by_owner(&OwnerId::new("gc-owner")),
            asset_id: id.clone(),
            owner_id: OwnerId::new("gc-owner"),
            album_id: AlbumId::new("gc-album"),
            action: OpAction::TrashRestore,
            manifest_hash: Hash32([2; 32]),
            prior_provenance_hash: head,
            amk_version: 1,
            provenance: h.op_blob(b"restored-manifest").await,
            original: None,
            metadata: None,
            releases: None,
            retention_until: None,
            at: h.clock.now(),
        })
        .await
        .expect("the index applies");

    assert_eq!(
        h.index
            .read(&id)
            .await
            .expect("read")
            .expect("row")
            .retention_until,
        None,
        "an asset back in the live set has no window left to run out"
    );

    h.clock.advance(days(3650));
    let report = purge_expired(&h.context, Mode::Apply, 10)
        .await
        .expect("a pass");
    assert!(
        report.purged.is_empty(),
        "a restored asset is not in the trash"
    );
    assert!(
        report.retained.is_empty(),
        "and it is not a tombstone at all"
    );
}

#[tokio::test]
async fn a_purge_dry_run_changes_nothing() {
    let h = Harness::new();
    h.publish("preview", b"a purge preview").await;
    h.delete("preview", Some(Timestamp::UNIX_EPOCH), 1).await;
    h.clock.advance(days(1));

    let report = purge_expired(&h.context, Mode::DryRun, 10)
        .await
        .expect("a pass");
    assert_eq!(report.purged, vec![AssetId::new("preview")]);
    assert_eq!(
        h.index
            .read(&AssetId::new("preview"))
            .await
            .expect("read")
            .expect("row")
            .blobs
            .len(),
        3,
        "an operator who cannot preview a destructive batch will eventually run one blind"
    );
}

#[test]
fn the_system_clock_is_a_clock() {
    // Guards the seam the workers take: a production pass reads the trusted server clock, and
    // the retention floor is meaningless compared against anything else.
    let _: &dyn crate::store::Clock = &SystemClock;
}

#[tokio::test]
async fn a_swept_blob_credits_its_bytes_back_to_the_account_they_were_charged_to() {
    // Without this an account's usage only ever goes up: emptying the trash frees disk
    // and frees nothing the user can see, and after enough cycles a quota reflects storage the
    // server no longer holds.
    let h = Harness::new();
    let address = h.publish("credited", b"derivative bytes").await;
    h.charge("uploader", &address, 16).await;
    assert_eq!(h.used("uploader").await, 16);

    h.delete("credited", Some(Timestamp::UNIX_EPOCH), 1).await;
    purge_expired(&h.context, Mode::Apply, 10)
        .await
        .expect("the purge runs");

    // Marked, then swept once the grace window has passed.
    collect(&h.context, Mode::Apply)
        .await
        .expect("the collector marks");
    assert_eq!(
        h.used("uploader").await,
        16,
        "a mark is not a sweep: the bytes are still on disk and still charged"
    );

    h.clock.advance(days(31));
    let report = collect(&h.context, Mode::Apply)
        .await
        .expect("the collector sweeps");

    assert!(report.swept.contains(&address));
    assert!(
        report
            .credited
            .contains(&(crate::store::UserId::new("uploader"), 16)),
        "the pass must be able to say what it gave back and to whom: {:?}",
        report.credited
    );
    assert_eq!(h.used("uploader").await, 0);
}

#[tokio::test]
async fn a_blob_a_second_asset_still_references_credits_nothing() {
    // The reason the credit belongs to the sweep and not to the purge. Two assets share a
    // derivative, one is deleted and purged — refunding there would give back bytes the server
    // is still storing for the surviving holder.
    let h = Harness::new();
    let shared = h.publish("shared-first", b"shared derivative").await;
    let second = h.publish("shared-second", b"second asset").await;
    h.record(
        &AssetId::new("shared-second"),
        BlobRole::Derivative,
        &shared,
    )
    .await;
    h.charge("uploader", &shared, 16).await;

    h.delete("shared-first", Some(Timestamp::UNIX_EPOCH), 2)
        .await;
    purge_expired(&h.context, Mode::Apply, 10)
        .await
        .expect("the purge runs");

    h.clock.advance(days(31));
    let report = collect(&h.context, Mode::Apply)
        .await
        .expect("the collector runs");

    assert!(!report.swept.contains(&shared), "it is still referenced");
    assert!(report.credited.is_empty());
    assert_eq!(
        h.used("uploader").await,
        16,
        "the surviving asset still holds these bytes, so the account still owes them"
    );
    // The second asset's own blobs are untouched, which is what makes the assertion above about
    // sharing rather than about nothing having happened.
    assert!(!report.swept.contains(&second));
}

#[tokio::test]
async fn a_swept_blob_the_ledger_never_saw_credits_nothing_and_is_not_an_error() {
    // The ordinary case for a blob that predates attribution, or one the ledger simply does not
    // hold. `release_attribution` answers `None`, and a sweep that treated that as a failure
    // would stall on the first such blob.
    let h = Harness::new();
    let address = h.publish("unattributed", b"never charged").await;
    h.delete("unattributed", Some(Timestamp::UNIX_EPOCH), 3)
        .await;
    purge_expired(&h.context, Mode::Apply, 10)
        .await
        .expect("the purge runs");
    collect(&h.context, Mode::Apply)
        .await
        .expect("the collector marks");

    h.clock.advance(days(31));
    let report = collect(&h.context, Mode::Apply)
        .await
        .expect("the collector sweeps");

    assert!(report.swept.contains(&address));
    assert!(report.credited.is_empty());
}

#[tokio::test]
async fn a_dry_run_credits_nothing() {
    // A dry run must be readable without being a transaction. It reports what a real pass would
    // sweep and moves no bytes and no ledger entry.
    let h = Harness::new();
    let address = h.publish("dry", b"dry-run bytes").await;
    h.charge("uploader", &address, 16).await;
    h.delete("dry", Some(Timestamp::UNIX_EPOCH), 4).await;
    purge_expired(&h.context, Mode::Apply, 10)
        .await
        .expect("the purge runs");
    collect(&h.context, Mode::Apply)
        .await
        .expect("the collector marks");
    h.clock.advance(days(31));

    let report = collect(&h.context, Mode::DryRun)
        .await
        .expect("the dry run runs");
    assert!(report.swept.contains(&address));
    assert!(report.credited.is_empty());
    assert_eq!(h.used("uploader").await, 16);
}

/// An index that changes a listed row after the purge worker has listed its tombstones and
/// before it purges them, made deterministic: it lands a `restore` (the interleaving a real
/// `TrashRestore` can produce), or treats the `dropped` row as gone by the time it is purged.
#[derive(Debug)]
struct RacesTheListing {
    inner: Arc<InMemoryAssetIndex>,
    restore: std::sync::Mutex<Option<LifecycleOp>>,
    dropped: Option<AssetId>,
    /// When set, every `purge` call first records how many entries this owner ledger holds, so
    /// a test can assert the purge entry was durable before the index was asked.
    ledger: Option<Arc<InMemoryLedger>>,
    /// The ledger lengths [`Self::ledger`] recorded, one per `purge` call.
    ledger_at_purge: std::sync::Mutex<Vec<usize>>,
}

impl RacesTheListing {
    /// An index that changes nothing between the listing and the purge.
    fn new(inner: Arc<InMemoryAssetIndex>) -> Self {
        Self {
            inner,
            restore: std::sync::Mutex::new(None),
            dropped: None,
            ledger: None,
            ledger_at_purge: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl AssetIndex for RacesTheListing {
    fn reserve(&self, asset: PendingAsset) -> crate::index::IndexFuture<'_, Reservation> {
        self.inner.reserve(asset)
    }

    fn read<'a>(
        &'a self,
        asset: &'a AssetId,
    ) -> crate::index::IndexFuture<'a, Option<crate::index::AssetRow>> {
        self.inner.read(asset)
    }

    fn record_blob<'a>(
        &'a self,
        asset: &'a AssetId,
        blob: BlobRecord,
    ) -> crate::index::IndexFuture<'a, crate::index::BlobOutcome> {
        self.inner.record_blob(asset, blob)
    }

    fn record_blob_with_receipt<'a>(
        &'a self,
        asset: &'a AssetId,
        blob: BlobRecord,
        custody: crate::index::Custody<'a>,
    ) -> crate::index::IndexFuture<'a, crate::index::Receipted<crate::index::BlobOutcome>> {
        self.inner.record_blob_with_receipt(asset, blob, custody)
    }

    fn tombstone<'a>(
        &'a self,
        asset: &'a AssetId,
        at: Timestamp,
    ) -> crate::index::IndexFuture<'a, Option<crate::index::AssetRow>> {
        self.inner.tombstone(asset, at)
    }

    fn find_by_address<'a>(
        &'a self,
        owner: &'a OwnerId,
        album: &'a AlbumId,
        address: &'a ContentAddress,
    ) -> crate::index::IndexFuture<'a, Option<AssetId>> {
        self.inner.find_by_address(owner, album, address)
    }

    fn find_references<'a>(
        &'a self,
        address: &'a ContentAddress,
    ) -> crate::index::IndexFuture<'a, Vec<crate::index::BlobReference>> {
        self.inner.find_references(address)
    }

    fn apply_op_under<'a>(
        &'a self,
        op: LifecycleOp,
        authority: &'a crate::index::authority::WritePrecondition,
    ) -> crate::index::IndexFuture<'a, OpOutcome> {
        self.inner.apply_op_under(op, authority)
    }

    fn issue_receipt<'a>(
        &'a self,
        custody: crate::index::Custody<'a>,
    ) -> crate::index::IndexFuture<
        'a,
        Result<
            Option<capsule_core::crypto::receipts::CustodyReceipt>,
            crate::index::authority::AuthorityFault,
        >,
    > {
        self.inner.issue_receipt(custody)
    }

    fn restore_under<'a>(
        &'a self,
        row: crate::index::AssetRow,
        authority: &'a crate::index::authority::WritePrecondition,
    ) -> crate::index::IndexFuture<'a, crate::index::RestoreOutcome> {
        self.inner.restore_under(row, authority)
    }

    fn apply_op(&self, op: LifecycleOp) -> crate::index::IndexFuture<'_, OpOutcome> {
        self.inner.apply_op(op)
    }

    fn apply_op_with_receipt<'a>(
        &'a self,
        op: LifecycleOp,
        custody: crate::index::Custody<'a>,
    ) -> crate::index::IndexFuture<'a, crate::index::Receipted<OpOutcome>> {
        self.inner.apply_op_with_receipt(op, custody)
    }

    fn set_hold<'a>(
        &'a self,
        asset: &'a AssetId,
        hold: Option<crate::index::ServingHold>,
    ) -> crate::index::IndexFuture<'a, crate::index::HoldOutcome> {
        self.inner.set_hold(asset, hold)
    }

    fn repair_blob_size<'a>(
        &'a self,
        asset: &'a AssetId,
        role: BlobRole,
        address: &'a ContentAddress,
        size: u64,
    ) -> crate::index::IndexFuture<'a, crate::index::SizeRepair> {
        self.inner.repair_blob_size(asset, role, address, size)
    }

    fn record_loss<'a>(
        &'a self,
        address: &'a crate::blob::ContentAddress,
        at: Timestamp,
    ) -> crate::index::IndexFuture<'a, crate::index::LossRecord> {
        self.inner.record_loss(address, at)
    }

    fn record_repair<'a>(
        &'a self,
        address: &'a crate::blob::ContentAddress,
        at: Timestamp,
    ) -> crate::index::IndexFuture<'a, bool> {
        self.inner.record_repair(address, at)
    }

    fn forget_loss<'a>(
        &'a self,
        address: &'a crate::blob::ContentAddress,
    ) -> crate::index::IndexFuture<'a, bool> {
        self.inner.forget_loss(address)
    }

    fn losses(&self) -> crate::index::IndexFuture<'_, Vec<crate::index::Loss>> {
        self.inner.losses()
    }

    fn reference_count<'a>(
        &'a self,
        address: &'a ContentAddress,
    ) -> crate::index::IndexFuture<'a, u64> {
        self.inner.reference_count(address)
    }

    fn let_go<'a>(&'a self, address: &'a ContentAddress) -> crate::index::IndexFuture<'a, bool> {
        self.inner.let_go(address)
    }

    fn rows<'a>(
        &'a self,
        after: Option<&'a AssetId>,
        limit: usize,
    ) -> crate::index::IndexFuture<'a, Vec<crate::index::AssetRow>> {
        self.inner.rows(after, limit)
    }

    fn tombstoned(
        &self,
        limit: usize,
    ) -> crate::index::IndexFuture<'_, Vec<crate::index::AssetRow>> {
        Box::pin(async move {
            let listed = self.inner.tombstoned(limit).await?;
            let restore = self
                .restore
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(restore) = restore {
                let outcome = self.inner.apply_op(restore).await?;
                assert!(matches!(outcome, OpOutcome::Applied { .. }), "{outcome:?}");
            }
            Ok(listed)
        })
    }

    fn purge<'a>(
        &'a self,
        asset: &'a AssetId,
        now: Timestamp,
    ) -> crate::index::IndexFuture<'a, crate::index::PurgeOutcome> {
        Box::pin(async move {
            if let Some(ledger) = &self.ledger {
                let held = ledger
                    .scan(&OwnerId::new("gc-owner"))
                    .await
                    .expect("the ledger scans")
                    .entries
                    .len();
                self.ledger_at_purge
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(held);
            }
            if self.dropped.as_ref() == Some(asset) {
                return Ok(crate::index::PurgeOutcome::Unknown);
            }
            self.inner.purge(asset, now).await
        })
    }

    fn feed_page<'a>(
        &'a self,
        owner: &'a OwnerId,
        after: u64,
        limit: usize,
    ) -> crate::index::IndexFuture<'a, Vec<crate::index::FeedEntry>> {
        self.inner.feed_page(owner, after, limit)
    }

    fn head_seq<'a>(&'a self, owner: &'a OwnerId) -> crate::index::IndexFuture<'a, u64> {
        self.inner.head_seq(owner)
    }

    fn album_feed_page<'a>(
        &'a self,
        owner: &'a OwnerId,
        album: &'a AlbumId,
        after: u64,
        limit: usize,
    ) -> crate::index::IndexFuture<'a, Vec<crate::index::FeedEntry>> {
        self.inner.album_feed_page(owner, album, after, limit)
    }

    fn album_head_seq<'a>(
        &'a self,
        owner: &'a OwnerId,
        album: &'a AlbumId,
    ) -> crate::index::IndexFuture<'a, u64> {
        self.inner.album_head_seq(owner, album)
    }

    fn sync_epoch<'a>(&'a self, owner: &'a OwnerId) -> crate::index::IndexFuture<'a, u64> {
        self.inner.sync_epoch(owner)
    }

    fn bump_sync_epoch<'a>(&'a self, owner: &'a OwnerId) -> crate::index::IndexFuture<'a, u64> {
        self.inner.bump_sync_epoch(owner)
    }

    fn ledger_head<'a>(
        &'a self,
        owner: &'a OwnerId,
    ) -> crate::index::IndexFuture<'a, Option<crate::ledger::LedgerHead>> {
        self.inner.ledger_head(owner)
    }

    fn anchored_owners(&self) -> crate::index::IndexFuture<'_, Vec<OwnerId>> {
        self.inner.anchored_owners()
    }

    fn record_ledger_head<'a>(
        &'a self,
        owner: &'a OwnerId,
        head: crate::ledger::LedgerHead,
        recorded_at: Timestamp,
    ) -> crate::index::IndexFuture<'a, ()> {
        self.inner.record_ledger_head(owner, head, recorded_at)
    }

    fn newest_recorded(&self) -> crate::index::IndexFuture<'_, Option<Timestamp>> {
        self.inner.newest_recorded()
    }

    fn acknowledge_recorded(
        &self,
        recorded: Timestamp,
        now: Timestamp,
    ) -> crate::index::IndexFuture<'_, ()> {
        self.inner.acknowledge_recorded(recorded, now)
    }

    fn reset_ledger_head<'a>(
        &'a self,
        owner: &'a OwnerId,
        head: Option<crate::ledger::LedgerHead>,
    ) -> crate::index::IndexFuture<'a, ()> {
        self.inner.reset_ledger_head(owner, head)
    }

    fn restore(
        &self,
        row: crate::index::AssetRow,
    ) -> crate::index::IndexFuture<'_, crate::index::RestoreOutcome> {
        self.inner.restore(row)
    }
}

#[tokio::test]
async fn a_restore_between_listing_and_purge_keeps_its_bytes() {
    let h = Harness::new();
    let held = h.publish("raced", b"restored while the purge ran").await;
    // The window closes an hour from now. The restore below is accepted (its `at` stamped)
    // inside it, and reaches the index only after a purge a day later has listed the row: the
    // one restore that can race a purge, since one accepted after the floor is refused.
    h.delete(
        "raced",
        Some(h.clock.now() + SignedDuration::from_hours(1)),
        1,
    )
    .await;

    let id = AssetId::new("raced");
    let before = h.index.read(&id).await.expect("read").expect("row");
    let restore = LifecycleOp {
        terms: crate::index::DeleteTerms::by_owner(&OwnerId::new("gc-owner")),
        asset_id: id.clone(),
        owner_id: OwnerId::new("gc-owner"),
        album_id: AlbumId::new("gc-album"),
        action: OpAction::TrashRestore,
        manifest_hash: Hash32([2; 32]),
        prior_provenance_hash: before.chain_head,
        amk_version: 1,
        provenance: h.op_blob(b"raced-restore-manifest").await,
        original: None,
        metadata: None,
        releases: None,
        retention_until: None,
        at: h.clock.now(),
    };
    h.clock.advance(days(1));
    let racing = Arc::new(RacesTheListing::new(h.index.clone()));
    *racing
        .restore
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(restore);
    let context = h.collector(racing, Some(h.attestation.clone()));

    let report = purge_expired(&context, Mode::Apply, 10)
        .await
        .expect("a pass");
    assert!(
        report.purged.is_empty(),
        "the listing saw a tombstone, but the row was restored before the purge took its lock"
    );
    assert_eq!(
        report.skipped,
        vec![id.clone()],
        "the report accounts for the listed row the re-check kept"
    );

    let row = h.index.read(&id).await.expect("read").expect("row");
    assert_eq!(row.state, crate::index::AssetState::Visible);
    assert!(
        row.blobs.iter().any(|blob| blob.address == held),
        "a restored asset keeps its references"
    );

    // Two collection passes a grace window apart: a cleared reference would be marked by the
    // first and swept by the second.
    collect(&h.context, Mode::Apply).await.expect("a pass");
    h.clock.advance(days(2));
    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert!(!report.swept.contains(&held), "{report:?}");
    assert!(
        h.blobs.stat(&held).await.expect("stat").is_some(),
        "the restored asset's bytes are still on disk"
    );
}

#[tokio::test]
async fn a_restore_after_the_window_is_refused_and_the_purge_proceeds() {
    let h = Harness::new();
    let held = h.publish("late", b"restored too late").await;
    h.delete(
        "late",
        Some(h.clock.now() + SignedDuration::from_hours(1)),
        1,
    )
    .await;
    h.clock.advance(days(1));

    let id = AssetId::new("late");
    let before = h.index.read(&id).await.expect("read").expect("row");
    let outcome = h
        .index
        .apply_op(LifecycleOp {
            terms: crate::index::DeleteTerms::by_owner(&OwnerId::new("gc-owner")),
            asset_id: id.clone(),
            owner_id: OwnerId::new("gc-owner"),
            album_id: AlbumId::new("gc-album"),
            action: OpAction::TrashRestore,
            manifest_hash: Hash32([2; 32]),
            prior_provenance_hash: before.chain_head,
            amk_version: 1,
            provenance: h.op_blob(b"late-restore-manifest").await,
            original: None,
            metadata: None,
            releases: None,
            retention_until: None,
            at: h.clock.now(),
        })
        .await
        .expect("the index answers");
    assert!(
        matches!(outcome, OpOutcome::RetentionElapsed { .. }),
        "a restore the server accepts after the floor is refused: {outcome:?}"
    );
    assert_eq!(
        h.index.read(&id).await.expect("read").expect("row"),
        before,
        "the refusal wrote nothing"
    );

    let report = purge_expired(&h.context, Mode::Apply, 10)
        .await
        .expect("a pass");
    assert_eq!(
        report.purged,
        vec![id.clone()],
        "the refused restore left the tombstone to its purge"
    );
    let row = h.index.read(&id).await.expect("read").expect("row");
    assert_eq!(row.state, crate::index::AssetState::Tombstoned);
    assert!(!row.blobs.iter().any(|blob| blob.address == held));
}

#[tokio::test]
async fn a_listed_tombstone_whose_row_is_gone_at_purge_time_is_skipped() {
    let h = Harness::new();
    h.publish("vanished", b"its row went before the purge")
        .await;
    h.delete("vanished", Some(Timestamp::UNIX_EPOCH), 1).await;
    h.publish("expired", b"purged in the same pass").await;
    h.delete("expired", Some(Timestamp::UNIX_EPOCH), 2).await;
    h.clock.advance(days(1));

    let id = AssetId::new("vanished");
    let racing = Arc::new(RacesTheListing {
        dropped: Some(id.clone()),
        ..RacesTheListing::new(h.index.clone())
    });
    let context = h.collector(racing, Some(h.attestation.clone()));

    let report = purge_expired(&context, Mode::Apply, 10)
        .await
        .expect("a missing row is accounted for, not an error that fails the pass");
    assert_eq!(
        report.skipped,
        vec![id],
        "the listed row the purge found gone is reported as skipped"
    );
    assert_eq!(
        report.purged,
        vec![AssetId::new("expired")],
        "the rest of the page is still purged"
    );
    assert!(report.retained.is_empty(), "{report:?}");
}

/// A [`ProgressSweep`] that records the instant of every sweep, or fails when told to.
#[derive(Debug, Default)]
struct RecordingSweep {
    swept_at: std::sync::Mutex<Vec<Timestamp>>,
    fails: bool,
}

impl ProgressSweep for RecordingSweep {
    fn sweep_progress(&self, now: Timestamp) -> StoreFuture<'_, usize> {
        Box::pin(async move {
            if self.fails {
                return Err(StoreError::Unavailable {
                    store: "uploads",
                    detail: "the session store is down".to_owned(),
                });
            }
            self.swept_at
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(now);
            Ok(2)
        })
    }
}

impl RecordingSweep {
    fn sweeps(&self) -> Vec<Timestamp> {
        self.swept_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[tokio::test]
async fn an_applied_pass_sweeps_the_upload_progress_view_at_its_own_instant() {
    let h = Harness::new();
    let sweep = Arc::new(RecordingSweep::default());
    let context = h.context.clone().with_progress_sweep(sweep.clone());
    h.clock.advance(days(3));

    collect(&context, Mode::Apply).await.expect("a pass");

    assert_eq!(
        sweep.sweeps(),
        vec![h.clock.now()],
        "one sweep per applied pass, as of the pass's clock"
    );
}

#[tokio::test]
async fn a_dry_run_leaves_the_upload_progress_view_unswept() {
    let h = Harness::new();
    let sweep = Arc::new(RecordingSweep::default());
    let context = h.context.clone().with_progress_sweep(sweep.clone());

    collect(&context, Mode::DryRun).await.expect("a pass");

    assert!(
        sweep.sweeps().is_empty(),
        "the sweep removes entries, and a dry run removes nothing"
    );
}

#[tokio::test]
async fn a_failed_sweep_fails_the_pass_after_the_blobs_were_decided() {
    let h = Harness::new();
    let orphan = h.store(b"an orphan the pass still marks").await;
    let sweep = Arc::new(RecordingSweep {
        fails: true,
        ..RecordingSweep::default()
    });
    let context = h.context.clone().with_progress_sweep(sweep);

    let error = collect(&context, Mode::Apply)
        .await
        .expect_err("a session store that cannot answer fails the pass");

    assert!(matches!(error, StoreError::Unavailable { .. }), "{error:?}");
    assert!(
        h.marks
            .marked_since(&orphan)
            .await
            .expect("a lookup")
            .is_some(),
        "the collection ran to the end before the sweep was tried"
    );
}

#[tokio::test]
async fn the_upload_session_store_sweeps_through_its_pressure_listing() {
    // The production implementation of the port: an unbounded limit at a horizon of `now` must
    // reach every evictable session, which the in-memory double answers in full.
    let clock = StepClock::new();
    let uploads: Arc<dyn crate::store::UploadSessionStore> =
        Arc::new(crate::store::memory::InMemoryUploadSessions::with_default_ttl(clock.clone()));
    for n in 0..3 {
        uploads
            .open(crate::store::upload::UploadSessionRecord {
                upload_id: crate::store::UploadId::new(format!("gc-sweep-{n}")),
                asset_id: AssetId::new(format!("gc-sweep-asset-{n}")),
                owner_id: OwnerId::new("gc-owner"),
                upload_user_id: crate::store::UserId::new("gc-uploader"),
                album_id: None,
                content_type: None,
                expected_hash: format!("{n:064x}"),
                crypto_suite_id: 1,
                protocol_version: "2026-08-29".to_owned(),
                blob_role: BlobRole::Original,
                intent_id: None,
                manifest_envelope: "{}".to_owned(),
                committed: crate::store::CommittedSet::default(),
                in_flight_cap: 1,
                total_size: 1,
                status: crate::store::upload::UploadSessionStatus::Pending,
                failure_code: None,
                created_at: clock.now(),
                last_progress_at: clock.now(),
            })
            .await
            .expect("the session opens");
    }
    clock.advance(SignedDuration::from_secs(1));

    let evictable = uploads.sweep_progress(clock.now()).await.expect("a sweep");

    assert_eq!(evictable, 3);
}

/// An owner ledger that refuses every append, as a full or unwritable blob root would.
#[derive(Debug)]
struct RefusingLedger;

impl OwnerLedger for RefusingLedger {
    fn append<'a>(
        &'a self,
        _owner: &'a OwnerId,
        _event: LedgerEvent,
        _recorded_at: Timestamp,
        _signer: &'a dyn crate::attestation::ReceiptSigner,
    ) -> crate::ledger::LedgerFuture<'a, crate::ledger::LedgerEntry> {
        Box::pin(async {
            Err(LedgerError::StorageFull {
                operation: "append",
            })
        })
    }

    fn checkpoint<'a>(
        &'a self,
        _owner: &'a OwnerId,
        _recorded_at: Timestamp,
        _signer: &'a dyn crate::attestation::ReceiptSigner,
    ) -> crate::ledger::LedgerFuture<'a, Option<crate::ledger::LedgerEntry>> {
        Box::pin(async { Ok(None) })
    }

    fn entry<'a>(
        &'a self,
        _owner: &'a OwnerId,
        _seq: u64,
    ) -> crate::ledger::LedgerFuture<'a, Option<crate::ledger::LedgerEntry>> {
        Box::pin(async { Ok(None) })
    }

    fn unsigned(&self) -> Vec<crate::ledger::Unsigned> {
        Vec::new()
    }

    fn scan<'a>(
        &'a self,
        _owner: &'a OwnerId,
    ) -> crate::ledger::LedgerFuture<'a, crate::ledger::LedgerScan> {
        Box::pin(async {
            Ok(crate::ledger::LedgerScan {
                entries: Vec::new(),
                damage: None,
            })
        })
    }

    fn owners(&self) -> crate::ledger::LedgerFuture<'_, Vec<OwnerId>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Refused like an append: a full ledger keeps nothing beside it either.
    fn attach<'a>(
        &'a self,
        _owner: &'a OwnerId,
        _key: capsule_core::crypto::hash::Hash32,
        _bytes: Vec<u8>,
    ) -> crate::ledger::LedgerFuture<'a, ()> {
        Box::pin(async {
            Err(LedgerError::StorageFull {
                operation: "attach",
            })
        })
    }

    fn attachment<'a>(
        &'a self,
        _owner: &'a OwnerId,
        _key: &'a capsule_core::crypto::hash::Hash32,
    ) -> crate::ledger::LedgerFuture<'a, Option<Vec<u8>>> {
        Box::pin(async { Ok(None) })
    }
}

/// The purge entry `purge_expired` writes for `asset` before the index call.
fn purge_event(asset: &str) -> LedgerEvent {
    purge_entry(asset, PURGE_ACTION, None)
}

/// The entry `purge_expired` writes for `asset` once the index applied the purge ledgered at
/// `purge_seq` (#811).
fn purged_event(asset: &str, purge_seq: u64) -> LedgerEvent {
    purge_entry(asset, PURGED_ACTION, Some(purge_seq))
}

fn purge_entry(asset: &str, action: &str, sync_seq: Option<u64>) -> LedgerEvent {
    LedgerEvent::Lifecycle {
        terms: None,
        asset_id: asset.to_owned(),
        action: action.to_owned(),
        manifest_hash: None,
        sync_seq,
        album_seq: None,
    }
}

#[tokio::test]
async fn a_purge_appends_its_ledger_entry_before_the_index_write() {
    // `design/filesystem/server.md`: an entry is appended **before** the index row commits, so a
    // crash between the two leaves an entry without a row change, never the reverse.
    let h = Harness::new();
    h.publish("ledgered", b"purged under a signed floor").await;
    h.delete("ledgered", Some(Timestamp::UNIX_EPOCH), 1).await;
    h.clock.advance(days(1));

    let observed = Arc::new(RacesTheListing {
        ledger: Some(h.ledger.clone()),
        ..RacesTheListing::new(h.index.clone())
    });
    let context = h.collector(observed.clone(), Some(h.attestation.clone()));
    let report = purge_expired(&context, Mode::Apply, 10)
        .await
        .expect("a pass");
    assert_eq!(report.purged, vec![AssetId::new("ledgered")]);

    let entries = h.ledger_entries().await;
    assert_eq!(
        entries.len(),
        2,
        "one purge: its entry and its confirmation"
    );
    assert_eq!(entries[0].core.event, purge_event("ledgered"));
    assert_eq!(
        entries[1].core.event,
        purged_event("ledgered", 1),
        "the confirmation follows the index's answer"
    );
    assert_eq!(entries[0].core.recorded_at, h.clock.now().to_string());
    assert_eq!(
        *observed
            .ledger_at_purge
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![1],
        "the purge entry was durable when the index was asked to purge"
    );
}

#[tokio::test]
async fn a_failed_ledger_append_leaves_the_tombstones_blobs_referenced() {
    let h = Harness::new();
    let held = h.publish("unledgered", b"the ledger is full").await;
    h.delete("unledgered", Some(Timestamp::UNIX_EPOCH), 1).await;
    h.clock.advance(days(1));

    let refusing = h.collector(
        h.index.clone(),
        Some(attestation_over(Arc::new(RefusingLedger))),
    );
    let report = purge_expired(&refusing, Mode::Apply, 10)
        .await
        .expect("a failed append skips the asset rather than failing the pass");
    let id = AssetId::new("unledgered");
    assert!(report.purged.is_empty(), "{report:?}");
    assert_eq!(report.unrecorded, vec![id.clone()], "counted in the report");

    let row = h.index.read(&id).await.expect("read").expect("row");
    assert_eq!(row.state, crate::index::AssetState::Tombstoned);
    assert!(
        row.blobs.iter().any(|blob| blob.address == held),
        "a purge the ledger does not hold is not applied"
    );

    // Two collection passes a grace window apart: a dropped reference would be swept.
    collect(&h.context, Mode::Apply).await.expect("a pass");
    h.clock.advance(days(2));
    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert!(!report.swept.contains(&held), "{report:?}");

    // The next pass, with a ledger that answers, purges it.
    let report = purge_expired(&h.context, Mode::Apply, 10)
        .await
        .expect("a pass");
    assert_eq!(report.purged, vec![id]);
    assert!(report.unrecorded.is_empty());
}

/// The receipt of a purged asset is still in the owner's ledger, and still its proof of custody.
#[tokio::test]
async fn a_purge_leaves_the_assets_receipts_in_the_ledger() {
    let h = Harness::new();
    let held = h.publish("receipted", b"received, then purged").await;
    let mut draft =
        crate::attestation::conformance::draft("gc", "up", "receipted", b"received, then purged");
    draft.asset_id = AssetId::new("receipted");
    let receipt = crate::attestation::sign_receipt(draft, attestation_key().as_ref(), 1, None);
    let indexed = LedgerEvent::Indexed {
        upload_id: receipt.core.upload_id.clone(),
        asset_id: "receipted".to_owned(),
        sync_seq: None,
        album_seq: None,
        receipt: Some(Box::new(receipt.clone())),
    };
    let owner = OwnerId::new("gc-owner");
    h.attestation
        .append_to_ledger(&owner, indexed, h.clock.now())
        .await
        .expect("the receipt is ledgered");
    h.delete("receipted", Some(Timestamp::UNIX_EPOCH), 1).await;
    h.clock.advance(days(1));

    let report = purge_expired(&h.context, Mode::Apply, 10)
        .await
        .expect("a pass");
    assert_eq!(report.purged, vec![AssetId::new("receipted")]);
    collect(&h.context, Mode::Apply).await.expect("a pass");
    h.clock.advance(days(2));
    collect(&h.context, Mode::Apply).await.expect("a pass");
    assert!(h.blobs.stat(&held).await.expect("stat").is_none());

    let entries = h.ledger.scan(&owner).await.expect("a scan").entries;
    assert_eq!(entries[0].core.event.receipt(), Some(&receipt));
}

#[tokio::test]
async fn the_owners_chain_verifies_after_a_delete_followed_by_a_purge() {
    let h = Harness::new();
    h.publish("chained", b"deleted, then purged").await;
    // The delete's entry, appended as the lifecycle route appends it before the index call.
    h.attestation
        .append_to_ledger(
            &OwnerId::new("gc-owner"),
            LedgerEvent::Lifecycle {
                terms: None,
                asset_id: "chained".to_owned(),
                action: OpAction::Delete.as_str().to_owned(),
                manifest_hash: Some(Hash32([1; 32])),
                sync_seq: None,
                album_seq: None,
            },
            h.clock.now(),
        )
        .await
        .expect("the delete is ledgered");
    h.delete("chained", Some(Timestamp::UNIX_EPOCH), 1).await;
    h.clock.advance(days(1));

    let report = purge_expired(&h.context, Mode::Apply, 10)
        .await
        .expect("a pass");
    assert_eq!(report.purged, vec![AssetId::new("chained")]);

    let owner = OwnerId::new("gc-owner");
    let scan = h.ledger.scan(&owner).await.expect("the ledger scans");
    let key = attestation_key();
    let keys = LedgerKeys::new(vec![PublishedKey {
        key_id: key.key_id(),
        public: key.verifying_key(),
        active_from: Timestamp::UNIX_EPOCH,
        active_to: None,
        succession: None,
    }]);
    let chain = keys.verify(&owner, &scan, None);
    assert_eq!(chain.fault, None, "{chain:?}");
    assert_eq!(
        chain.verified, 3,
        "the delete, the purge and its confirmation all verify"
    );
    assert_eq!(scan.entries[1].core.event, purge_event("chained"));
    assert_eq!(scan.entries[2].core.event, purged_event("chained", 2));

    // Replay reads the purge as a lifecycle op of its own, confirmed, which rebuild empties the
    // tombstone for; the confirmation is not an op.
    let ops = crate::ledger::replay::lifecycle(&scan.entries);
    assert_eq!(
        ops.iter().map(|op| op.action.as_str()).collect::<Vec<_>>(),
        vec![OpAction::Delete.as_str(), PURGE_ACTION]
    );
    assert!(ops[1].confirmed, "{ops:?}");
}

#[tokio::test]
async fn a_purge_the_index_no_longer_allows_is_never_confirmed() {
    // #811: the purge entry is confirmed only once the index answers `Purged`. When the
    // re-check keeps the row, nothing follows it, and rebuild keeps the asset's references.
    let h = Harness::new();
    h.publish("vanished", b"its row went before the purge")
        .await;
    h.delete("vanished", Some(Timestamp::UNIX_EPOCH), 1).await;
    h.clock.advance(days(1));

    let id = AssetId::new("vanished");
    let racing = Arc::new(RacesTheListing {
        dropped: Some(id.clone()),
        ..RacesTheListing::new(h.index.clone())
    });
    let context = h.collector(racing, Some(h.attestation.clone()));
    let report = purge_expired(&context, Mode::Apply, 10)
        .await
        .expect("a pass");
    assert_eq!(report.skipped, vec![id]);

    let entries = h.ledger_entries().await;
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.core.event.clone())
            .collect::<Vec<_>>(),
        vec![purge_event("vanished")]
    );
}

#[tokio::test]
async fn an_applied_purge_without_an_attestation_context_is_refused_before_it_lists() {
    let h = Harness::new();
    let held = h.publish("unsigned", b"no key on this host").await;
    h.delete("unsigned", Some(Timestamp::UNIX_EPOCH), 1).await;
    h.clock.advance(days(1));

    let keyless = h.collector(h.index.clone(), None);
    let error = purge_expired(&keyless, Mode::Apply, 10)
        .await
        .expect_err("a purge no ledger can record is not applied");
    assert!(
        error.to_string().contains("ATTESTATION_KEY_SEED"),
        "{error}"
    );

    let row = h
        .index
        .read(&AssetId::new("unsigned"))
        .await
        .expect("read")
        .expect("row");
    assert!(row.blobs.iter().any(|blob| blob.address == held));

    // A dry run writes nothing, so it needs no key.
    let report = purge_expired(&keyless, Mode::DryRun, 10)
        .await
        .expect("a dry run");
    assert_eq!(report.purged, vec![AssetId::new("unsigned")]);
    assert!(h.ledger_entries().await.is_empty());
}

#[tokio::test]
async fn a_purge_dry_run_appends_nothing_to_the_ledger() {
    let h = Harness::new();
    h.publish("preview", b"a purge preview").await;
    h.delete("preview", Some(Timestamp::UNIX_EPOCH), 1).await;
    h.clock.advance(days(1));

    purge_expired(&h.context, Mode::DryRun, 10)
        .await
        .expect("a pass");
    assert!(h.ledger_entries().await.is_empty());
}

/// An activity log holding `expired` events per account in `stale` recorded a day after the
/// epoch, one event recorded exactly at the horizon of `now`, and one inside the window.
async fn activity_log(
    stale: &[&str],
    expired: usize,
    now: Timestamp,
) -> Arc<crate::activity::InMemoryActivity> {
    use crate::activity::{ActivityEvent, ActivityKind};
    let log = Arc::new(crate::activity::InMemoryActivity::new());
    let event = |user: &str, n: usize, at: Timestamp| ActivityEvent {
        event_id: format!("{user}-{n}"),
        user_id: crate::store::UserId::new(user),
        kind: ActivityKind::SignOut,
        at,
        request_id: None,
        session_id: None,
        subject: None,
    };
    for user in stale {
        for n in 0..expired {
            log.record(
                event(user, n, Timestamp::UNIX_EPOCH + days(1)),
                Timestamp::MIN,
            )
            .await
            .expect("a record");
        }
    }
    let horizon = crate::activity::horizon(now);
    log.record(event("active", 0, horizon), Timestamp::MIN)
        .await
        .expect("a record");
    log.record(event("active", 1, now), Timestamp::MIN)
        .await
        .expect("a record");
    log
}

#[tokio::test]
async fn an_applied_pass_deletes_every_accounts_expired_activity_in_batches() {
    let h = Harness::new();
    h.clock.advance(days(100));
    let now = h.clock.now();
    // More expired events than one batch, across accounts that stopped recording.
    let per_account = ACTIVITY_SWEEP_BATCH / 2 + 3;
    let log = activity_log(&["gone-quiet", "also-quiet"], per_account, now).await;
    let context = h.context.clone().with_activity_sweep(log.clone());

    let report = collect(&context, Mode::Apply).await.expect("a pass");

    assert_eq!(
        report.expired_activity,
        u64::try_from(per_account * 2).expect("a small count")
    );
    assert_eq!(
        log.count_expired(crate::activity::horizon(now))
            .await
            .expect("a count"),
        0,
        "no event past retention remains, for any account"
    );
    for user in ["gone-quiet", "also-quiet"] {
        let held = log
            .recent(&crate::store::UserId::new(user), Timestamp::MIN, usize::MAX)
            .await
            .expect("a read");
        assert!(held.is_empty(), "{user} still holds {held:?}");
    }
    let active = log
        .recent(
            &crate::store::UserId::new("active"),
            Timestamp::MIN,
            usize::MAX,
        )
        .await
        .expect("a read");
    assert_eq!(
        active.len(),
        2,
        "the event at the horizon and the one inside the window are kept"
    );
}

#[tokio::test]
async fn a_dry_run_counts_the_expired_activity_and_deletes_none() {
    let h = Harness::new();
    h.clock.advance(days(100));
    let now = h.clock.now();
    let log = activity_log(&["gone-quiet"], 3, now).await;
    let context = h.context.clone().with_activity_sweep(log.clone());

    let report = collect(&context, Mode::DryRun).await.expect("a pass");

    assert_eq!(report.expired_activity, 3);
    assert_eq!(
        log.count_expired(crate::activity::horizon(now))
            .await
            .expect("a count"),
        3,
        "a dry run deletes nothing"
    );
}

#[tokio::test]
async fn a_collector_without_the_activity_store_sweeps_no_activity() {
    let h = Harness::new();
    h.clock.advance(days(100));

    let report = collect(&h.context, Mode::Apply).await.expect("a pass");

    assert_eq!(report.expired_activity, 0);
}

// ===========================================================================================
// Pulled albums' held metadata blobs (#1141)
// ===========================================================================================

/// Pull one page carrying `bytes` as a metadata blob into `pulled` for `album`, putting the
/// bytes in the harness's blob store as the durable adapter does, and answer their address.
async fn pull_metadata_blob(
    h: &Harness,
    pulled: &crate::federation::pull::InMemoryPulledAlbums,
    album: &str,
    bytes: &[u8],
) -> ContentAddress {
    use crate::federation::pull::PulledAlbums as _;
    use crate::federation::pull::pulled::{Committed, PulledAlbum, ValidatedPage};
    let address = h.store(bytes).await;
    let job = crate::federation::pull::JobKey::new(
        crate::federation::PeerId::new("home.gc.test"),
        AlbumId::new(album),
    );
    let page = ValidatedPage {
        entries: Vec::new(),
        metadata_blobs: std::collections::BTreeMap::from([(hash_bytes(bytes), bytes.to_vec())]),
        state: PulledAlbum {
            cursor: Some("c1".to_owned()),
            high_water: Some(1),
            ..PulledAlbum::default()
        },
    };
    assert_eq!(
        pulled.commit(&job, None, page).await.expect("a commit"),
        Committed::Written
    );
    address
}

/// The regression #1141 is: a pulled page's metadata blob has no asset row and no share link,
/// and the collector swept it once the grace window passed.
#[tokio::test]
async fn a_blob_a_pulled_album_holds_outlives_the_grace_window() {
    let h = Harness::new();
    let pulled = Arc::new(crate::federation::pull::InMemoryPulledAlbums::new());
    let context = h.counting(pulled.clone());
    let held = pull_metadata_blob(&h, &pulled, "held", b"a pulled album's metadata blob").await;
    let orphan = h.store(b"an orphan beside it").await;

    let report = collect(&context, Mode::Apply).await.expect("a pass");
    assert_eq!(report.marked, vec![orphan.clone()], "{report:?}");
    h.clock.advance(days(3));
    let report = collect(&context, Mode::Apply).await.expect("a pass");
    assert_eq!(report.swept, vec![orphan], "past the window: {report:?}");
    assert!(
        h.blobs.stat(&held).await.expect("stat").is_some(),
        "a held pulled metadata blob must outlive the grace window"
    );
    assert_eq!(h.marks.marked_since(&held).await.expect("a lookup"), None);
}

/// Without the claims the same blob is an orphan: the case above is what the builder buys.
#[tokio::test]
async fn a_collector_not_given_the_claims_sweeps_a_pulled_blob() {
    let h = Harness::new();
    let pulled = crate::federation::pull::InMemoryPulledAlbums::new();
    let held = pull_metadata_blob(&h, &pulled, "unclaimed", b"a blob nobody told gc about").await;

    collect(&h.context, Mode::Apply).await.expect("a pass");
    h.clock.advance(days(3));
    let report = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert_eq!(report.swept, vec![held]);
}

/// A blob marked before a pulled album held it — the crash orphan a later commit re-holds, or
/// a page committed mid-window — has its mark cancelled, not merely deferred.
#[tokio::test]
async fn a_marked_blob_a_pulled_album_comes_to_hold_is_unmarked() {
    let h = Harness::new();
    let pulled = Arc::new(crate::federation::pull::InMemoryPulledAlbums::new());
    let context = h.counting(pulled.clone());
    let bytes = b"bytes marked before a page held them";
    let address = h.store(bytes).await;
    let report = collect(&context, Mode::Apply).await.expect("a pass");
    assert_eq!(report.marked, vec![address.clone()]);

    pull_metadata_blob(&h, &pulled, "late", bytes).await;
    let report = collect(&context, Mode::DryRun).await.expect("a dry run");
    assert_eq!(report.unmarked, vec![address.clone()], "{report:?}");
    assert!(
        h.marks
            .marked_since(&address)
            .await
            .expect("a lookup")
            .is_some(),
        "a dry run reports the unmark and leaves the mark"
    );
    let report = collect(&context, Mode::Apply).await.expect("a pass");
    assert_eq!(report.unmarked, vec![address.clone()], "{report:?}");
    assert_eq!(
        h.marks.marked_since(&address).await.expect("a lookup"),
        None
    );

    h.clock.advance(days(3));
    let report = collect(&context, Mode::Apply).await.expect("a pass");
    assert!(
        report.swept.is_empty() && report.marked.is_empty(),
        "{report:?}"
    );
    assert!(h.blobs.stat(&address).await.expect("stat").is_some());
}

/// Claims that answer per a switch, and fail when told to.
#[derive(Debug, Default)]
struct SwitchedClaims {
    holds: std::sync::atomic::AtomicBool,
    fails: std::sync::atomic::AtomicBool,
    asked: std::sync::atomic::AtomicUsize,
    /// A claim that commits between the collector's first question and its sweep: only the
    /// question asked under the sweep's exclusion sees it.
    claimed_at_sweep: std::sync::atomic::AtomicBool,
}

impl HeldBlobs for SwitchedClaims {
    fn holds<'a>(&'a self, _address: &'a ContentAddress) -> StoreFuture<'a, bool> {
        use std::sync::atomic::Ordering;
        Box::pin(async move {
            self.asked.fetch_add(1, Ordering::SeqCst);
            if self.fails.load(Ordering::SeqCst) {
                return Err(StoreError::Unavailable {
                    store: "pulled albums",
                    detail: "the claims cannot be read".to_owned(),
                });
            }
            Ok(self.holds.load(Ordering::SeqCst))
        })
    }

    fn sweep_unless_held<'a>(
        &'a self,
        address: &'a ContentAddress,
        sweep: StoreFuture<'a, ()>,
    ) -> StoreFuture<'a, bool> {
        use std::sync::atomic::Ordering;
        Box::pin(async move {
            if self.holds(address).await? || self.claimed_at_sweep.load(Ordering::SeqCst) {
                return Ok(true);
            }
            sweep.await?;
            Ok(false)
        })
    }
}

/// A claim that becomes visible only under the sweep's exclusion — a pulled commit whose put
/// preceded the collector's first question and whose claim committed before its sweep — keeps
/// the blob: nothing is removed, nothing is credited, and the mark is cancelled.
#[tokio::test]
async fn a_claim_seen_only_at_the_sweep_keeps_the_blob_and_cancels_the_mark() {
    use std::sync::atomic::Ordering;
    let h = Harness::new();
    let claims = Arc::new(SwitchedClaims::default());
    let context = h.counting(claims.clone());
    let address = h
        .store(b"an orphan a pulled commit is about to claim")
        .await;
    let report = collect(&context, Mode::Apply).await.expect("a pass");
    assert_eq!(report.marked, vec![address.clone()], "{report:?}");

    claims.claimed_at_sweep.store(true, Ordering::SeqCst);
    h.clock.advance(days(3));
    let report = collect(&context, Mode::Apply).await.expect("a pass");
    assert!(report.swept.is_empty(), "{report:?}");
    assert!(report.credited.is_empty(), "{report:?}");
    assert_eq!(report.unmarked, vec![address.clone()], "{report:?}");
    assert!(
        h.blobs.stat(&address).await.expect("stat").is_some(),
        "a blob claimed under the sweep's exclusion is not removed"
    );
    assert_eq!(
        h.marks.marked_since(&address).await.expect("a lookup"),
        None
    );
}

/// A claim that cannot be read is never read as "unreferenced": the pass fails, at the mark and
/// at the sweep, and the blob is neither marked nor swept.
#[tokio::test]
async fn a_claim_that_cannot_be_read_fails_the_pass_closed() {
    use std::sync::atomic::Ordering;
    let h = Harness::new();
    let claims = Arc::new(SwitchedClaims::default());
    claims.fails.store(true, Ordering::SeqCst);
    let context = h.counting(claims.clone());
    let address = h.store(b"a blob whose claims are unreadable").await;

    let error = collect(&context, Mode::Apply)
        .await
        .expect_err("the pass fails");
    assert!(matches!(error, StoreError::Unavailable { .. }), "{error:?}");
    assert_eq!(
        h.marks.marked_since(&address).await.expect("a lookup"),
        None,
        "an unreadable claim marks nothing"
    );

    // Marked while the claims answered, then unreadable at the sweep: still kept.
    claims.fails.store(false, Ordering::SeqCst);
    collect(&context, Mode::Apply).await.expect("a pass");
    assert!(
        h.marks
            .marked_since(&address)
            .await
            .expect("a lookup")
            .is_some()
    );
    claims.fails.store(true, Ordering::SeqCst);
    h.clock.advance(days(3));
    collect(&context, Mode::Apply)
        .await
        .expect_err("the sweep pass fails");
    assert!(
        h.blobs.stat(&address).await.expect("stat").is_some(),
        "an unreadable claim at sweep time sweeps nothing"
    );
}

/// The claims are asked only for a blob nothing else references, and a released claim — a
/// forgotten job — leaves its blob to the ordinary mark-then-sweep.
#[tokio::test]
async fn claims_are_asked_last_and_a_released_claim_is_collectable() {
    use std::sync::atomic::Ordering;
    let h = Harness::new();
    let claims = Arc::new(SwitchedClaims::default());
    claims.holds.store(true, Ordering::SeqCst);
    let context = h.counting(claims.clone());
    h.publish("referenced", b"bytes an asset references").await;
    let record = h.store(b"a record a live link serves").await;
    h.share(9, &[&record], None).await;

    collect(&context, Mode::Apply).await.expect("a pass");
    assert_eq!(
        claims.asked.load(Ordering::SeqCst),
        0,
        "a blob an asset or a live link holds costs no claim query"
    );

    let released = h.store(b"a blob whose job was forgotten").await;
    let report = collect(&context, Mode::Apply).await.expect("a pass");
    assert!(report.marked.is_empty(), "held: {report:?}");
    assert_eq!(claims.asked.load(Ordering::SeqCst), 1);

    claims.holds.store(false, Ordering::SeqCst);
    let report = collect(&context, Mode::Apply).await.expect("a pass");
    assert_eq!(report.marked, vec![released.clone()]);
    h.clock.advance(days(3));
    let report = collect(&context, Mode::Apply).await.expect("a pass");
    assert_eq!(report.swept, vec![released]);
}

/// The outcome a blob needs to be kept for the last time it could be: marked, past the window.
async fn marked_past_the_window(harness: &Harness, bytes: &[u8]) -> ContentAddress {
    let address = harness.store(bytes).await;
    collect(&harness.context, Mode::Apply)
        .await
        .expect("a pass");
    let since = harness.marks.marked_since(&address).await.expect("read");
    assert!(since.is_some());
    harness.clock.advance(SignedDuration::from_hours(72));
    address
}

/// #1366: a guest's drop waits for a person, which can take longer than any grace window.
#[tokio::test]
async fn a_drop_waiting_for_review_is_a_reference() {
    use crate::drop::DropStore as _;

    let harness = Harness::new();
    let address = marked_past_the_window(&harness, b"a guest's photo").await;
    let owner = crate::store::UserId::new("gc-owner");
    harness
        .drops
        .deposit(crate::drop::InboxEntry {
            drop_id: "drop".to_owned(),
            owner_id: owner.clone(),
            opaque_id: "link".to_owned(),
            address: address.clone(),
            size: 15,
            declared: crate::drop::conformance::declaration("image/jpeg"),
            received_at: Timestamp::UNIX_EPOCH,
            adopting: false,
        })
        .await
        .expect("filed");
    let report = collect(&harness.context, Mode::Apply)
        .await
        .expect("a pass");
    assert_eq!(report.unmarked, std::slice::from_ref(&address));
    harness.clock.advance(SignedDuration::from_hours(72));
    let report = collect(&harness.context, Mode::Apply)
        .await
        .expect("a pass");
    assert!(report.marked.is_empty() && report.swept.is_empty());

    assert!(
        harness
            .drops
            .discard(&owner, "drop")
            .await
            .expect("discarded")
    );
    let report = collect(&harness.context, Mode::Apply)
        .await
        .expect("a pass");
    assert_eq!(report.marked, [address], "a discarded drop holds nothing");
}

/// #1367: a write that names a marked address takes the mark away, so a collection that was
/// about to sweep it starts the window again.
#[tokio::test]
async fn a_write_claims_a_marked_address_from_the_collector() {
    for put in [true, false] {
        let harness = Harness::new();
        let bytes = b"deduplicated bytes";
        let address = marked_past_the_window(&harness, bytes).await;
        let claimed = ClaimedBlobs::new(harness.blobs.clone(), harness.marks.clone());
        if put {
            let placed = claimed.put(&address, bytes).await.expect("placed");
            assert_eq!(placed, crate::blob::Placement::AlreadyPresent);
        } else {
            let stat = claimed.claim(&address).await.expect("claimed");
            assert_eq!(stat.expect("still there").size, bytes.len() as u64);
        }
        let report = collect(&harness.context, Mode::Apply)
            .await
            .expect("a pass");
        assert!(report.swept.is_empty(), "{report:?}");
        assert!(harness.blobs.stat(&address).await.expect("stat").is_some());
    }
}

/// A reference that moves from an open session to the index while the collector looks is seen at
/// one end or the other (#1366).
#[tokio::test]
async fn a_reference_moving_to_the_index_is_not_missed() {
    #[derive(Debug)]
    struct Finalizing {
        inner: crate::drop::InMemoryDrops,
        index: Arc<InMemoryAssetIndex>,
        blob: std::sync::Mutex<Option<BlobRecord>>,
    }
    // The inbox is asked after the sessions. The blob is indexed at that moment, so its session,
    // asked already, was just over and the first look at the index was too early.
    impl crate::drop::DropStore for Finalizing {
        fn holds<'a>(&'a self, address: &'a ContentAddress) -> StoreFuture<'a, bool> {
            Box::pin(async move {
                let blob = self.blob.lock().expect("not poisoned").take();
                if let Some(blob) = blob {
                    self.index
                        .record_blob(&AssetId::new("moving"), blob)
                        .await
                        .expect("indexed");
                }
                self.inner.holds(address).await
            })
        }
        fn provision(
            &self,
            record: crate::drop::UploadLinkRecord,
        ) -> StoreFuture<'_, crate::drop::LinkProvisionOutcome> {
            self.inner.provision(record)
        }
        fn resolve<'a>(
            &'a self,
            id: &'a str,
        ) -> StoreFuture<'a, Option<crate::drop::UploadLinkRecord>> {
            self.inner.resolve(id)
        }
        fn links<'a>(
            &'a self,
            owner: &'a crate::store::UserId,
        ) -> StoreFuture<'a, Vec<crate::drop::UploadLinkRecord>> {
            self.inner.links(owner)
        }
        fn revoke<'a>(
            &'a self,
            owner: &'a crate::store::UserId,
            id: &'a str,
            at: Timestamp,
        ) -> StoreFuture<'a, bool> {
            self.inner.revoke(owner, id, at)
        }
        fn charge<'a>(
            &'a self,
            id: &'a str,
            size: u64,
            at: Timestamp,
        ) -> StoreFuture<'a, crate::drop::Admission> {
            self.inner.charge(id, size, at)
        }
        fn reserve(
            &self,
            pending: crate::drop::PendingDeposit,
            upload: &crate::store::UploadId,
        ) -> StoreFuture<'_, ()> {
            self.inner.reserve(pending, upload)
        }
        fn take_reservation<'a>(
            &'a self,
            upload: &'a crate::store::UploadId,
        ) -> StoreFuture<'a, Option<crate::drop::PendingDeposit>> {
            self.inner.take_reservation(upload)
        }
        fn refund<'a>(&'a self, id: &'a str, size: u64) -> StoreFuture<'a, ()> {
            self.inner.refund(id, size)
        }
        fn deposit(&self, entry: crate::drop::InboxEntry) -> StoreFuture<'_, ()> {
            self.inner.deposit(entry)
        }
        fn file<'a>(
            &'a self,
            upload: &'a crate::store::UploadId,
            address: &'a ContentAddress,
            at: Timestamp,
        ) -> StoreFuture<'a, Option<crate::drop::InboxEntry>> {
            self.inner.file(upload, address, at)
        }
        fn inbox<'a>(
            &'a self,
            owner: &'a crate::store::UserId,
        ) -> StoreFuture<'a, Vec<crate::drop::InboxEntry>> {
            self.inner.inbox(owner)
        }
        fn claim<'a>(
            &'a self,
            owner: &'a crate::store::UserId,
            drop_id: &'a str,
        ) -> StoreFuture<'a, Option<crate::drop::InboxEntry>> {
            self.inner.claim(owner, drop_id)
        }
        fn settle<'a>(&'a self, drop_id: &'a str) -> StoreFuture<'a, ()> {
            self.inner.settle(drop_id)
        }
        fn release<'a>(&'a self, drop_id: &'a str) -> StoreFuture<'a, ()> {
            self.inner.release(drop_id)
        }
        fn discard<'a>(
            &'a self,
            owner: &'a crate::store::UserId,
            drop_id: &'a str,
        ) -> StoreFuture<'a, bool> {
            self.inner.discard(owner, drop_id)
        }
    }

    let harness = Harness::new();
    let address = harness.store(b"on its way to the index").await;
    harness
        .publish("moving", b"what the asset has already")
        .await;
    let references = References::new(
        harness.index.clone(),
        harness.uploads.clone(),
        Arc::new(Finalizing {
            inner: crate::drop::InMemoryDrops::new(),
            index: harness.index.clone(),
            blob: std::sync::Mutex::new(Some(BlobRecord {
                role: BlobRole::Derivative,
                address: address.clone(),
                size: 23,
                manifest_sha256: None,
                named: None,
                amk_version: None,
                finalized_at: Timestamp::UNIX_EPOCH,
            })),
        }),
        harness.shares.clone(),
    );
    assert_eq!(
        references
            .keeping(&address, Timestamp::UNIX_EPOCH)
            .await
            .expect("answered"),
        Some(Reference::Asset)
    );
}

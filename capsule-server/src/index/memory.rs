//! A deterministic in-memory [`AssetIndex`] — a **test double**, never a deployment mode.
//!
//! The production adapter is PostgreSQL, and the property this double exists to reproduce is
//! the one the port's whole design rests on: **the sequence number is allocated inside the same
//! critical section that makes the row readable**. Postgres gets that from a row lock held to
//! commit; this gets it from holding one mutex across both writes. Two implementations, one
//! guarantee, and [`super::conformance`] is where that stops being a claim.
//!
//! What it deliberately does *not* reproduce is scale. Every lookup here is a scan, which is
//! the right trade for a double that is never asked about more rows than a test wrote, and the
//! wrong one for anything else.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::receipts::CustodyReceipt;
use jiff::Timestamp;

use super::authority::{AuthorityFacts, AuthorityFault, WritePrecondition};
use super::{
    AssetIndex, AssetRow, AssetState, BlobOutcome, BlobRecord, BlobRef, Custody, FeedEntry,
    FeedPosition, HoldOutcome, IndexFuture, LifecycleOp, OpAction, OpOutcome, PendingAsset,
    PurgeOutcome, Receipted, Reservation, RestoreOutcome, Sequence, ServingHold, SizeRepair,
    entry_for, is_singular, set_singular,
};
use crate::attestation::InMemoryReceipts;
use crate::blob::ContentAddress;
use crate::ledger::LedgerHead;
use crate::store::{AlbumId, AssetId, BlobRole, OwnerId, StoreError};

/// Take a lock, recovering rather than propagating a poisoned one — see
/// [`crate::store::memory`], which does the same for the same reason.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Everything the double holds, behind one lock.
///
/// One lock rather than two maps with two locks, because the sequence counter and the row it
/// stamps must move together — that is the entire point (see [`super`]).
#[derive(Debug, Default)]
#[cfg_attr(test, derive(Clone))]
struct Inner {
    rows: BTreeMap<AssetId, AssetRow>,
    /// The sequence number each already-applied lifecycle manifest minted, by its content hash.
    ///
    /// The whole idempotency store: a replay needs the number the first application minted, and
    /// everything else in the response is derivable from the manifest itself.
    applied: BTreeMap<Hash32, FeedPosition>,
    /// The highest sequence number each owner has minted. Absent means none.
    minted: BTreeMap<OwnerId, u64>,
    /// The highest sequence number each album has minted. Absent means none.
    album_minted: BTreeMap<(OwnerId, AlbumId), u64>,
    /// Each owner's sync epoch. Absent means 0.
    epochs: BTreeMap<OwnerId, u64>,
    /// Each owner's recorded ledger head. Absent means none was recorded.
    ledger_heads: BTreeMap<OwnerId, LedgerHead>,
    /// The newest instant each owner's ledger recorded.
    recorded: BTreeMap<OwnerId, Timestamp>,
    /// The blobs on record as lost.
    losses: BTreeMap<ContentAddress, super::Loss>,
    /// Every address a row referenced and dropped.
    let_go: BTreeSet<ContentAddress>,
}

impl Inner {
    /// Write `row` back, remembering every address it no longer references.
    fn put(&mut self, row: AssetRow) {
        if let Some(before) = self.rows.get(&row.asset_id) {
            let dropped = before
                .references()
                .filter(|address| !row.references().any(|kept| kept == *address))
                .cloned();
            self.let_go.extend(dropped);
        }
        self.rows.insert(row.asset_id.clone(), row);
    }

    /// The addresses lost and not repaired.
    fn lost(&self) -> BTreeSet<ContentAddress> {
        self.losses
            .values()
            .filter(|loss| loss.repaired_at.is_none())
            .map(|loss| loss.address.clone())
            .collect()
    }

    /// Move every published row that names `address` to the head of its feeds.
    fn publish_again(&mut self, address: &ContentAddress) -> usize {
        let named: Vec<AssetRow> = self
            .rows
            .values()
            .filter(|row| row.sync_seq.is_some())
            .filter(|row| row.blobs.iter().any(|blob| &blob.address == address))
            .cloned()
            .collect();
        for row in &named {
            let minted = self.mint(row);
            let mut row = row.clone();
            row.move_to(minted);
            self.put(row);
        }
        named.len()
    }

    /// Allocate `owner`'s next sequence number.
    ///
    /// Callable only with the lock held, which is what makes allocation order equal publication
    /// order. Starts at 1 so that `after = 0` means "I have seen nothing".
    /// The highest album-key epoch any row of `album` has been accepted under.
    ///
    /// Derived rather than stored, so it cannot disagree with the rows it summarizes.
    fn album_epoch(&self, album: &AlbumId) -> u64 {
        self.rows
            .values()
            .filter(|row| &row.album_id == album)
            .map(|row| row.amk_version)
            .max()
            .unwrap_or(0)
    }

    /// Allocate the next number of `row`'s owner and of its album.
    fn mint(&mut self, row: &AssetRow) -> FeedPosition {
        let album = (row.owner_id.clone(), row.album_id.clone());
        let next = |minted: &mut u64| {
            *minted = minted.saturating_add(1);
            *minted
        };
        FeedPosition {
            owner: next(self.minted.entry(row.owner_id.clone()).or_insert(0)),
            album: next(self.album_minted.entry(album).or_insert(0)),
        }
    }

    /// [`AssetIndex::record_blob`], with the lock already held.
    fn record(
        &mut self,
        asset: &AssetId,
        blob: BlobRecord,
        authority: Result<(), AuthorityFault>,
    ) -> BlobOutcome {
        let Some(row) = self.rows.get(asset).cloned() else {
            return BlobOutcome::NotFound;
        };

        if row
            .blobs
            .iter()
            .any(|held| held.role == blob.role && held.address == blob.address)
        {
            return BlobOutcome::AlreadyHeld(Box::new(row));
        }
        if let Err(fault) = authority {
            return BlobOutcome::Unauthorized(fault);
        }
        if is_singular(blob.role) && row.blobs.iter().any(|held| held.role == blob.role) {
            return BlobOutcome::Conflict;
        }
        if let Some(role) = super::unnamed_role(&row, &blob) {
            return BlobOutcome::NotNamed(role);
        }
        // Invariant 18 for a create: the manifest landing here publishes its epoch, so it is
        // checked against the album's high-water mark under the same lock `apply_op` reads it
        // under.
        if let Some(submitted) = super::create_epoch(&row, &blob) {
            let stored = self.album_epoch(&row.album_id);
            if submitted < stored {
                tracing::info!(
                    %asset,
                    stored,
                    submitted,
                    "a create was refused: its manifest's album epoch regresses"
                );
                return BlobOutcome::AmkRegressed { stored };
            }
        }

        let mut row = row;
        row.blobs.push(BlobRef {
            role: blob.role,
            address: blob.address,
            size: blob.size,
        });
        // Ordered so two adapters that accepted the same blobs hold the same row — the port
        // contracts role-then-address order and a `Vec` will not sort itself.
        row.blobs.sort();
        row.updated_at = blob.finalized_at;

        // A create's provenance blob is the asset's first accepted manifest, so it is also the
        // chain the first lifecycle op must name (invariant 17). Set here rather than declared
        // by the route because this is where the manifest becomes durable, and a head recorded
        // before the bytes landed would point at a manifest nobody holds.
        //
        // The value is the record's own `manifest_sha256` and never the content address: the two
        // are equal today and are not the same identifier, so deriving one
        // from the other would be correct by coincidence and would break silently the day a
        // suite picks a different content-address digest.
        //
        // The manifest's album-key epoch lands with it, for the same reason: it is a fact of the
        // manifest the row now publishes, and the row is where invariant 18 reads the album's
        // high-water mark.
        if blob.role == BlobRole::Provenance
            && row.chain_head.is_none()
            && let Some(manifest_sha256) = blob.manifest_sha256
        {
            row.chain_head = Some(manifest_sha256);
            row.named = blob.named;
            if let Some(amk_version) = blob.amk_version {
                row.amk_version = amk_version;
            }
        }

        // The publishable check runs over the *bundle*, so a blob completing the index tier and
        // a blob arriving after it are the same code path — which is what keeps "visible" from
        // depending on arrival order.
        let minted = if row.state == AssetState::Tombstoned {
            // A late blob for a deleted asset is stored (the bytes exist and GC must see the
            // reference) but publishes nothing: the tombstone is the asset's final word.
            None
        } else if row.is_publishable() {
            let minted = self.mint(&row);
            row.state = AssetState::Visible;
            row.publish_at(minted);
            Some(minted.owner)
        } else {
            None
        };

        self.put(row.clone());
        BlobOutcome::Recorded {
            row: Box::new(row),
            minted,
        }
    }

    /// [`AssetIndex::apply_op`], with the lock already held.
    fn apply(&mut self, op: LifecycleOp, authority: Result<(), AuthorityFault>) -> OpOutcome {
        // Idempotency first, before any invariant: a byte-identical resubmission of an op that
        // has already been applied is not a stale chain, it is the same op arriving twice.
        // Checking 17 first would answer `409` to a client whose only fault was losing an
        // acknowledgement.
        if let Some(applied) = self.applied.get(&op.manifest_hash).copied() {
            let sync_seq = applied.owner;
            tracing::info!(
                asset = %op.asset_id,
                action = op.action.as_str(),
                sync_seq,
                "a lifecycle write was replayed; nothing was written"
            );
            return OpOutcome::Replayed {
                sync_seq,
                album_seq: applied.album,
            };
        }

        let Some(row) = self.rows.get(&op.asset_id).cloned() else {
            return OpOutcome::NotFound;
        };
        // Not this caller's asset, or not in the album the op was addressed to. Both are the
        // same answer, and neither is distinguishable from an asset that never existed.
        if row.owner_id != op.owner_id || row.album_id != op.album_id {
            tracing::info!(
                asset = %op.asset_id,
                "a lifecycle write was refused: the asset is not this caller's"
            );
            return OpOutcome::NotFound;
        }
        // A row nothing can see yet has no chain to extend. Treated as absent rather than as a
        // stale chain: an op against a half-finished upload is a client bug about *which*
        // asset, not about which manifest.
        if row.state == AssetState::Pending {
            return OpOutcome::NotFound;
        }

        if let Err(fault) = authority {
            return OpOutcome::Unauthorized(fault);
        }

        // Invariant 17.
        if !super::extends_chain(&row, &op) {
            tracing::info!(
                asset = %op.asset_id,
                action = op.action.as_str(),
                "a lifecycle write was refused: it does not chain onto the stored head"
            );
            return OpOutcome::StaleChain {
                head: row.chain_head,
            };
        }

        // Invariant 18, over the album's high-water mark rather than this row's: an epoch is an
        // album-wide fact, so an op on a stale asset must not be able to re-admit an epoch the
        // album has already moved past.
        let stored = self.album_epoch(&op.album_id);
        if op.amk_version < stored {
            tracing::info!(
                asset = %op.asset_id,
                stored,
                submitted = op.amk_version,
                "a lifecycle write was refused: the album epoch regresses"
            );
            return OpOutcome::AmkRegressed { stored };
        }

        // The retention window: a restore at or past the deadline is refused.
        if let Some(refusal) = super::restore_refusal(&row, &op) {
            tracing::info!(
                asset = %op.asset_id,
                retention_until = ?row.retention_until,
                at = %op.at,
                "a trash-restore was refused: the retention window has closed"
            );
            return refusal;
        }

        let before = row.clone();
        let mut row = row;
        row.state = match op.action {
            OpAction::Delete => AssetState::Tombstoned,
            // A restore returns the asset to the live set. Every other action leaves the state
            // alone — a metadata update to a tombstoned asset is still a tombstone, and so is a
            // replace: re-uploading the bytes of something you deleted does not undelete it,
            // because undeleting is what a `trash-restore` is for.
            OpAction::TrashRestore => AssetState::Visible,
            OpAction::MetadataUpdate | OpAction::Derivative | OpAction::Replace => row.state,
        };
        // The provenance blob is re-pointed on every op, which is the one place a singular role
        // legitimately moves: the chain *is* a succession of manifests, so the newest one is
        // what the feed must serve.
        set_singular(&mut row, BlobRole::Provenance, &op.provenance);
        super::release(&mut row, &op);
        if let Some(metadata) = &op.metadata {
            set_singular(&mut row, BlobRole::Metadata, metadata);
        }
        // A replace's whole point. It re-points the one role `record_blob` refuses to
        // move, and the refusal keeps meaning what it means: an *upload* that swapped the
        // original would swap bytes under a signature that still verifies against the old ones,
        // while this arrives with a manifest that chains onto the one it supersedes — which is
        // the difference between an authorized replacement and the defect
        // `BlobOutcome::Conflict` was written to stop.
        if let Some(original) = &op.original {
            set_singular(&mut row, BlobRole::Original, original);
        }
        super::rename(&mut row, &op);
        row.chain_head = Some(op.manifest_hash);
        row.amk_version = op.amk_version;
        row.retention_until = match op.action {
            OpAction::Delete => super::retention::after_delete(&before, &op),
            // Back in the live set: there is no window left to run out.
            OpAction::TrashRestore => None,
            OpAction::MetadataUpdate | OpAction::Derivative | OpAction::Replace => {
                row.retention_until
            }
        };
        row.updated_at = op.at;

        let minted = self.mint(&row);
        let sync_seq = minted.owner;
        row.move_to(minted);
        self.applied.insert(op.manifest_hash, minted);
        self.put(row.clone());
        tracing::info!(
            asset = %op.asset_id,
            action = op.action.as_str(),
            sync_seq,
            "a lifecycle write was applied"
        );
        OpOutcome::Applied {
            row: Box::new(row),
            sync_seq,
        }
    }

    /// [`AssetIndex::restore`], with the lock already held.
    fn restore(
        &mut self,
        mut row: AssetRow,
        authority: Result<(), AuthorityFault>,
    ) -> RestoreOutcome {
        if let Some(existing) = self.rows.get(&row.asset_id) {
            return RestoreOutcome::Present(Box::new(existing.clone()));
        }
        if let Err(fault) = authority {
            return RestoreOutcome::Unauthorized(fault);
        }
        let album = (row.owner_id.clone(), row.album_id.clone());
        // What the row carries raises the allocators; what it does not is unprovable and is
        // numbered by them, under the same lock every publication mints under, so no concurrent
        // write can be handed the same number.
        let next = |minted: &mut u64| {
            *minted = minted.saturating_add(1);
            *minted
        };
        if row.state != AssetState::Pending || row.sync_seq.is_some() {
            let minted = self.minted.entry(row.owner_id.clone()).or_insert(0);
            if let Some(seq) = row.sync_seq {
                *minted = (*minted).max(seq);
            } else {
                row.sync_seq = Some(next(minted));
                row.first_seq = row.sync_seq;
            }
            let minted = self.album_minted.entry(album).or_insert(0);
            if let Some(seq) = row.album_seq {
                *minted = (*minted).max(seq);
            } else {
                row.album_seq = Some(next(minted));
                row.album_first_seq = row.album_seq;
            }
        }
        tracing::debug!(asset = %row.asset_id, sync_seq = ?row.sync_seq, "restored a rebuilt row");
        self.put(row);
        RestoreOutcome::Restored
    }
}

/// The deterministic asset index.
#[derive(Debug, Default)]
pub struct InMemoryAssetIndex {
    inner: Mutex<Inner>,
    /// The receipt log a finalization's custody receipt is appended to, under [`Self::inner`]'s
    /// lock (#693). Shared with the [`crate::attestation::AttestationContext`] that serves it,
    /// so what the index writes is what the receipt route reads.
    receipts: Arc<InMemoryReceipts>,
    /// What a request's write has its authority decided on. An index given none refuses every
    /// such write: there is nothing to decide it on.
    facts: Option<Arc<dyn AuthorityFacts>>,
}

impl InMemoryAssetIndex {
    /// An empty index, with a receipt log of its own.
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty index that appends custody receipts to `receipts`.
    ///
    /// The constructor a composition uses: the attestation context must read the same log, or
    /// every finalized upload would report its receipt as not available.
    pub fn with_receipts(receipts: Arc<InMemoryReceipts>) -> Self {
        Self {
            inner: Mutex::default(),
            receipts,
            facts: None,
        }
    }

    /// The same index, deciding a request's write authority on `facts`.
    #[must_use]
    pub fn with_authority(mut self, facts: Arc<dyn AuthorityFacts>) -> Self {
        self.facts = Some(facts);
        self
    }

    /// Run `write` with the verdict on `authority`, under the facts' locks and then this
    /// index's own: the order the PostgreSQL adapter takes them in.
    fn decided<T>(
        &self,
        authority: &WritePrecondition,
        write: impl FnOnce(&mut Inner, Result<(), AuthorityFault>) -> T,
    ) -> Result<T, StoreError> {
        let facts = self.facts.as_ref().ok_or_else(|| StoreError::Rejected {
            store: "asset-index",
            detail: "this index was given no authority to decide a write on".to_owned(),
        })?;
        let mut write = Some(write);
        let mut written = None;
        facts.while_held(authority, &mut |verdict| {
            if let Some(write) = write.take() {
                written = Some(write(&mut lock(&self.inner), verdict));
            }
        })?;
        written.ok_or_else(|| StoreError::Rejected {
            store: "asset-index",
            detail: "the write's authority was read and its write never run".to_owned(),
        })
    }

    /// Copy what the index holds now, as a database backup does, and answer what puts it back.
    #[cfg(test)]
    pub(crate) fn backup(&self) -> impl Fn(&Self) + Send + Sync + 'static {
        let held = lock(&self.inner).clone();
        move |index| *lock(&index.inner) = held.clone()
    }

    /// Lose the row of `asset`, as an index rebuilt without it has: nothing is remembered of any
    /// write, and the numbers stay minted.
    #[cfg(test)]
    pub(crate) fn lose(&self, asset: &AssetId) {
        let mut inner = lock(&self.inner);
        inner.rows.remove(asset);
        inner.applied.clear();
    }

    /// The receipt log this index appends to.
    pub fn receipts(&self) -> &Arc<InMemoryReceipts> {
        &self.receipts
    }
}

impl AssetIndex for InMemoryAssetIndex {
    fn reserve(&self, asset: PendingAsset) -> IndexFuture<'_, Reservation> {
        Box::pin(async move {
            let mut inner = lock(&self.inner);
            if let Some(existing) = inner.rows.get(&asset.asset_id) {
                let agrees = existing.owner_id == asset.owner_id
                    && existing.album_id == asset.album_id
                    && existing.protocol_version == asset.protocol_version
                    && existing.crypto_suite_id == asset.crypto_suite_id;
                return Ok(if agrees {
                    Reservation::Joined(Box::new(existing.clone()))
                } else {
                    Reservation::Conflict
                });
            }

            let row = AssetRow {
                asset_id: asset.asset_id.clone(),
                owner_id: asset.owner_id,
                album_id: asset.album_id,
                protocol_version: asset.protocol_version,
                crypto_suite_id: asset.crypto_suite_id,
                created_by: Some(asset.created_by),
                state: AssetState::Pending,
                blobs: Vec::new(),
                first_seq: None,
                sync_seq: None,
                album_first_seq: None,
                album_seq: None,
                superseded: Vec::new(),
                chain_head: None,
                amk_version: 0,
                named: None,
                // A newly reserved asset is under no moderation hold. A hold is placed by an
                // admin action and never by a write path, which is what keeps a hold from
                // becoming something an upload can accidentally set.
                hold: None,
                retention_until: None,
                created_at: asset.created_at,
                updated_at: asset.created_at,
            };
            inner.rows.insert(asset.asset_id, row.clone());
            Ok(Reservation::Created(Box::new(row)))
        })
    }

    fn read<'a>(&'a self, asset: &'a AssetId) -> IndexFuture<'a, Option<AssetRow>> {
        Box::pin(async move { Ok(lock(&self.inner).rows.get(asset).cloned()) })
    }

    fn record_blob<'a>(
        &'a self,
        asset: &'a AssetId,
        blob: BlobRecord,
    ) -> IndexFuture<'a, BlobOutcome> {
        Box::pin(async move { Ok(lock(&self.inner).record(asset, blob, Ok(()))) })
    }

    fn record_blob_with_receipt<'a>(
        &'a self,
        asset: &'a AssetId,
        blob: BlobRecord,
        custody: Custody<'a>,
    ) -> IndexFuture<'a, Receipted<BlobOutcome>> {
        Box::pin(async move {
            // The row and the receipt under one held lock: no reader of this index sees the
            // blob before its receipt is in the log, and the append cannot fail.
            self.decided(custody.authority, |inner, verdict| {
                let outcome = inner.record(asset, blob, verdict);
                let receipt = outcome
                    .holds_the_blob()
                    .then(|| self.receipts.append(custody.draft.clone(), custody.signer))
                    .flatten();
                Receipted { outcome, receipt }
            })
        })
    }

    fn tombstone<'a>(
        &'a self,
        asset: &'a AssetId,
        at: Timestamp,
    ) -> IndexFuture<'a, Option<AssetRow>> {
        Box::pin(async move {
            let mut inner = lock(&self.inner);
            let Some(mut row) = inner.rows.get(asset).cloned() else {
                return Ok(None);
            };
            if row.state == AssetState::Tombstoned {
                return Ok(Some(row));
            }

            // A row nobody could see needs no retraction, so it takes no sequence number. It
            // still becomes terminal, so its id cannot be reserved back into life.
            let was_published = row.sync_seq.is_some();
            row.state = AssetState::Tombstoned;
            row.updated_at = at;
            if was_published {
                let minted = inner.mint(&row);
                row.move_to(minted);
            }
            inner.rows.insert(asset.clone(), row.clone());
            Ok(Some(row))
        })
    }

    fn find_by_address<'a>(
        &'a self,
        owner: &'a OwnerId,
        album: &'a AlbumId,
        address: &'a ContentAddress,
    ) -> IndexFuture<'a, Option<AssetId>> {
        Box::pin(async move {
            Ok(lock(&self.inner)
                .rows
                .values()
                .find(|row| {
                    &row.owner_id == owner
                        && &row.album_id == album
                        && row.state != AssetState::Tombstoned
                        && row.blobs.iter().any(|blob| &blob.address == address)
                })
                .map(|row| row.asset_id.clone()))
        })
    }

    fn find_references<'a>(
        &'a self,
        address: &'a ContentAddress,
    ) -> IndexFuture<'a, Vec<super::BlobReference>> {
        Box::pin(async move {
            let inner = lock(&self.inner);
            // Two passes rather than a sort: live references come before tombstoned ones, each
            // in the map's asset-id order, and pending rows are not references at all. A
            // superseded manifest is a provenance reference of the asset it was superseded in.
            let holds = |row: &&AssetRow| {
                row.blobs.iter().any(|blob| &blob.address == address)
                    || row.superseded.contains(address)
            };
            let reference = |row: &AssetRow| super::BlobReference {
                asset_id: row.asset_id.clone(),
                album_id: row.album_id.clone(),
                owner_id: row.owner_id.clone(),
                role: row
                    .blobs
                    .iter()
                    .find(|blob| &blob.address == address)
                    .map_or(BlobRole::Provenance, |blob| blob.role),
                state: row.state,
                original_held: row.original_held(),
                hold: row.hold,
                retention_until: row.retention_until,
            };
            let in_state = |state: AssetState| {
                inner
                    .rows
                    .values()
                    .filter(move |row| row.state == state)
                    .filter(holds)
                    .map(reference)
            };
            Ok(in_state(AssetState::Visible)
                .chain(in_state(AssetState::Tombstoned))
                .collect())
        })
    }

    fn apply_op(&self, op: LifecycleOp) -> IndexFuture<'_, OpOutcome> {
        Box::pin(async move { Ok(lock(&self.inner).apply(op, Ok(()))) })
    }

    fn apply_op_under<'a>(
        &'a self,
        op: LifecycleOp,
        authority: &'a WritePrecondition,
    ) -> IndexFuture<'a, OpOutcome> {
        Box::pin(async move { self.decided(authority, |inner, verdict| inner.apply(op, verdict)) })
    }

    fn issue_receipt<'a>(
        &'a self,
        custody: Custody<'a>,
    ) -> IndexFuture<'a, Result<Option<CustodyReceipt>, AuthorityFault>> {
        Box::pin(async move {
            self.decided(custody.authority, |_, verdict| {
                verdict.map(|()| self.receipts.append(custody.draft.clone(), custody.signer))
            })
        })
    }

    fn apply_op_with_receipt<'a>(
        &'a self,
        op: LifecycleOp,
        custody: Custody<'a>,
    ) -> IndexFuture<'a, Receipted<OpOutcome>> {
        Box::pin(async move {
            // As `record_blob_with_receipt`: the op and its receipt under one held lock.
            self.decided(custody.authority, |inner, verdict| {
                let outcome = inner.apply(op, verdict);
                let receipt = outcome
                    .is_applied()
                    .then(|| self.receipts.append(custody.draft.clone(), custody.signer))
                    .flatten();
                Receipted { outcome, receipt }
            })
        })
    }

    fn set_hold<'a>(
        &'a self,
        asset: &'a AssetId,
        hold: Option<ServingHold>,
    ) -> IndexFuture<'a, HoldOutcome> {
        Box::pin(async move {
            let mut inner = lock(&self.inner);
            let Some(row) = inner.rows.get_mut(asset) else {
                return Ok(HoldOutcome::NotFound);
            };
            if row.hold == hold {
                return Ok(HoldOutcome::Unchanged);
            }
            row.hold = hold;
            if let Some(hold) = hold {
                tracing::info!(
                    %asset,
                    hold = hold.as_str(),
                    "an asset was placed under a serving hold; its bytes are untouched"
                );
            } else {
                tracing::info!(%asset, "an asset's serving hold was lifted");
            }
            Ok(HoldOutcome::Applied)
        })
    }

    fn repair_blob_size<'a>(
        &'a self,
        asset: &'a AssetId,
        role: BlobRole,
        address: &'a ContentAddress,
        size: u64,
    ) -> IndexFuture<'a, SizeRepair> {
        Box::pin(async move {
            let mut inner = lock(&self.inner);
            let Some(mut row) = inner.rows.get(asset).cloned() else {
                return Ok(SizeRepair::NotFound);
            };
            let Some(blob) = row.blobs.iter_mut().find(|blob| {
                size > 0 && blob.size == 0 && blob.role == role && &blob.address == address
            }) else {
                return Ok(SizeRepair::Unchanged);
            };
            blob.size = size;
            // A published row moves to the feed's head, so a device that already synced it at
            // size 0 is sent it again at its real size. An unpublished row has no position.
            if row.sync_seq.is_some() {
                let minted = inner.mint(&row);
                row.move_to(minted);
            }
            let sync_seq = row.sync_seq;
            inner.rows.insert(asset.clone(), row);
            tracing::info!(%asset, role = role.as_str(), %address, size, ?sync_seq, "a blob reference recorded at size 0 now carries its size");
            Ok(SizeRepair::Repaired)
        })
    }

    fn record_loss<'a>(
        &'a self,
        address: &'a ContentAddress,
        at: Timestamp,
    ) -> IndexFuture<'a, super::LossRecord> {
        Box::pin(async move {
            let mut inner = lock(&self.inner);
            if !inner.rows.values().any(|row| {
                row.superseded.contains(address)
                    || row.blobs.iter().any(|blob| &blob.address == address)
            }) {
                return Ok(super::LossRecord::Unreferenced);
            }
            if inner
                .losses
                .get(address)
                .is_some_and(|loss| loss.repaired_at.is_none())
            {
                return Ok(super::LossRecord::Known);
            }
            inner.losses.insert(
                address.clone(),
                super::Loss {
                    address: address.clone(),
                    found_at: at,
                    repaired_at: None,
                },
            );
            let entries = inner.publish_again(address);
            Ok(super::LossRecord::Recorded { entries })
        })
    }

    fn record_repair<'a>(
        &'a self,
        address: &'a ContentAddress,
        at: Timestamp,
    ) -> IndexFuture<'a, bool> {
        Box::pin(async move {
            let mut inner = lock(&self.inner);
            let Some(loss) = inner
                .losses
                .get_mut(address)
                .filter(|loss| loss.repaired_at.is_none())
            else {
                return Ok(false);
            };
            loss.repaired_at = Some(at);
            inner.publish_again(address);
            Ok(true)
        })
    }

    fn forget_loss<'a>(&'a self, address: &'a ContentAddress) -> IndexFuture<'a, bool> {
        Box::pin(async move { Ok(lock(&self.inner).losses.remove(address).is_some()) })
    }

    fn losses(&self) -> IndexFuture<'_, Vec<super::Loss>> {
        Box::pin(async move { Ok(lock(&self.inner).losses.values().cloned().collect()) })
    }

    fn reference_count<'a>(&'a self, address: &'a ContentAddress) -> IndexFuture<'a, u64> {
        Box::pin(async move {
            Ok(lock(&self.inner)
                .rows
                .values()
                .filter(|row| {
                    row.blobs.iter().any(|blob| &blob.address == address)
                        // A manifest the chain has moved past is still referenced.
                        // Without this the collector reclaims the server's own evidence.
                        || row.superseded.contains(address)
                })
                .count() as u64)
        })
    }

    fn let_go<'a>(&'a self, address: &'a ContentAddress) -> IndexFuture<'a, bool> {
        Box::pin(async move { Ok(lock(&self.inner).let_go.contains(address)) })
    }

    fn record_let_go<'a>(&'a self, addresses: &'a BTreeSet<ContentAddress>) -> IndexFuture<'a, ()> {
        Box::pin(async move {
            lock(&self.inner).let_go.extend(addresses.iter().cloned());
            Ok(())
        })
    }

    fn rows<'a>(
        &'a self,
        after: Option<&'a AssetId>,
        limit: usize,
    ) -> IndexFuture<'a, Vec<AssetRow>> {
        Box::pin(async move {
            let inner = lock(&self.inner);
            // The map is keyed by asset id, so its own order *is* the contract's order and the
            // cursor is a range bound rather than a scan-and-filter.
            let range = match after {
                Some(after) => inner
                    .rows
                    .range((
                        std::ops::Bound::Excluded(after.clone()),
                        std::ops::Bound::Unbounded,
                    ))
                    .take(limit)
                    .map(|(_, row)| row.clone())
                    .collect(),
                None => inner.rows.values().take(limit).cloned().collect(),
            };
            Ok(range)
        })
    }

    fn tombstoned(&self, limit: usize) -> IndexFuture<'_, Vec<AssetRow>> {
        Box::pin(async move {
            let inner = lock(&self.inner);
            let mut rows: Vec<AssetRow> = inner
                .rows
                .values()
                // A purged tombstone holds nothing left to purge (see the port's docs).
                .filter(|row| {
                    row.state == AssetState::Tombstoned
                        && !(row.blobs.is_empty() && row.superseded.is_empty())
                })
                .cloned()
                .collect();
            // Oldest change first, so a bounded pass makes progress on the oldest deletions
            // rather than revisiting the same page.
            rows.sort_by(|a, b| {
                (a.updated_at, a.asset_id.as_str()).cmp(&(b.updated_at, b.asset_id.as_str()))
            });
            rows.truncate(limit);
            Ok(rows)
        })
    }

    fn purge<'a>(&'a self, asset: &'a AssetId, now: Timestamp) -> IndexFuture<'a, PurgeOutcome> {
        Box::pin(async move {
            let mut inner = lock(&self.inner);
            let Some(row) = inner.rows.get(asset) else {
                return Ok(PurgeOutcome::Unknown);
            };
            // Re-checked under the lock: the caller's listing may predate a restore.
            if let Some(refusal) = super::purge_refusal(row, now) {
                tracing::info!(%asset, state = ?row.state, ?refusal, "a purge skipped a row that is no longer purgeable");
                return Ok(refusal);
            }
            let mut row = row.clone();
            row.blobs.clear();
            // The chain goes with the bytes it describes. A purge is the end of the retention
            // window the user's own signed delete fixed, so there is nothing left to rebut with
            // and nothing left to rebut about.
            row.superseded.clear();
            inner.put(row.clone());
            tracing::info!(%asset, "purged a tombstoned asset's blob references");
            Ok(PurgeOutcome::Purged(Box::new(row)))
        })
    }

    fn feed_page<'a>(
        &'a self,
        owner: &'a OwnerId,
        after: u64,
        limit: usize,
    ) -> IndexFuture<'a, Vec<FeedEntry>> {
        Box::pin(async move {
            let inner = lock(&self.inner);
            let lost = inner.lost();
            let mut page: Vec<FeedEntry> = inner
                .rows
                .values()
                .filter(|row| &row.owner_id == owner)
                .filter(|row| row.sync_seq.is_some_and(|seq| seq > after))
                .filter_map(|row| entry_for(row, after, Sequence::Owner, &lost))
                .collect();
            page.sort_by_key(|entry| entry.sync_seq);
            page.truncate(limit);
            Ok(page)
        })
    }

    fn head_seq<'a>(&'a self, owner: &'a OwnerId) -> IndexFuture<'a, u64> {
        Box::pin(async move { Ok(lock(&self.inner).minted.get(owner).copied().unwrap_or(0)) })
    }

    fn sync_epoch<'a>(&'a self, owner: &'a OwnerId) -> IndexFuture<'a, u64> {
        Box::pin(async move { Ok(lock(&self.inner).epochs.get(owner).copied().unwrap_or(0)) })
    }

    fn bump_sync_epoch<'a>(&'a self, owner: &'a OwnerId) -> IndexFuture<'a, u64> {
        Box::pin(async move {
            let mut inner = lock(&self.inner);
            let epoch = inner.epochs.entry(owner.clone()).or_insert(0);
            *epoch = epoch.saturating_add(1);
            tracing::info!(%owner, epoch = *epoch, "an owner moved to a new sync epoch");
            Ok(*epoch)
        })
    }

    fn ledger_head<'a>(&'a self, owner: &'a OwnerId) -> IndexFuture<'a, Option<LedgerHead>> {
        Box::pin(async move { Ok(lock(&self.inner).ledger_heads.get(owner).copied()) })
    }

    fn anchored_owners(&self) -> IndexFuture<'_, Vec<OwnerId>> {
        Box::pin(async move { Ok(lock(&self.inner).ledger_heads.keys().cloned().collect()) })
    }

    fn record_ledger_head<'a>(
        &'a self,
        owner: &'a OwnerId,
        head: LedgerHead,
        recorded_at: Timestamp,
    ) -> IndexFuture<'a, ()> {
        Box::pin(async move {
            let mut inner = lock(&self.inner);
            let newest = inner.recorded.entry(owner.clone()).or_insert(recorded_at);
            *newest = (*newest).max(recorded_at);
            let recorded = inner.ledger_heads.get(owner).map(|recorded| recorded.seq);
            if recorded.is_none_or(|seq| seq < head.seq) {
                inner.ledger_heads.insert(owner.clone(), head);
            }
            Ok(())
        })
    }

    fn newest_recorded(&self) -> IndexFuture<'_, Option<Timestamp>> {
        Box::pin(async move { Ok(lock(&self.inner).recorded.values().max().copied()) })
    }

    fn acknowledge_recorded(&self, recorded: Timestamp, now: Timestamp) -> IndexFuture<'_, ()> {
        Box::pin(async move {
            for at in lock(&self.inner).recorded.values_mut() {
                *at = (*at).min(now);
            }
            tracing::info!(%recorded, %now, "acknowledged a recorded instant");
            Ok(())
        })
    }

    fn reset_ledger_head<'a>(
        &'a self,
        owner: &'a OwnerId,
        head: Option<LedgerHead>,
    ) -> IndexFuture<'a, ()> {
        Box::pin(async move {
            let mut inner = lock(&self.inner);
            if let Some(head) = head {
                inner.ledger_heads.insert(owner.clone(), head);
            } else {
                inner.recorded.remove(owner);
                inner.ledger_heads.remove(owner);
            }
            tracing::info!(%owner, ledger_seq = ?head.map(|head| head.seq), "re-anchored an owner ledger");
            Ok(())
        })
    }

    fn restore(&self, row: AssetRow) -> IndexFuture<'_, RestoreOutcome> {
        Box::pin(async move { Ok(lock(&self.inner).restore(row, Ok(()))) })
    }

    fn restore_under<'a>(
        &'a self,
        row: AssetRow,
        authority: &'a WritePrecondition,
    ) -> IndexFuture<'a, RestoreOutcome> {
        Box::pin(
            async move { self.decided(authority, |inner, verdict| inner.restore(row, verdict)) },
        )
    }

    fn album_feed_page<'a>(
        &'a self,
        owner: &'a OwnerId,
        album: &'a AlbumId,
        after: u64,
        limit: usize,
    ) -> IndexFuture<'a, Vec<FeedEntry>> {
        Box::pin(async move {
            let inner = lock(&self.inner);
            let lost = inner.lost();
            let mut page: Vec<FeedEntry> = inner
                .rows
                .values()
                .filter(|row| &row.owner_id == owner && &row.album_id == album)
                .filter(|row| row.album_seq.is_some_and(|seq| seq > after))
                .filter_map(|row| entry_for(row, after, Sequence::Album, &lost))
                .collect();
            page.sort_by_key(|entry| entry.sync_seq);
            page.truncate(limit);
            Ok(page)
        })
    }

    fn album_head_seq<'a>(
        &'a self,
        owner: &'a OwnerId,
        album: &'a AlbumId,
    ) -> IndexFuture<'a, u64> {
        Box::pin(async move {
            Ok(lock(&self.inner)
                .rows
                .values()
                .filter(|row| &row.owner_id == owner && &row.album_id == album)
                .filter_map(|row| row.album_seq)
                .max()
                .unwrap_or(0))
        })
    }
}

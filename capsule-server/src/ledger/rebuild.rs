//! `capsule-server rebuild`: reconstruct the asset index from the owner ledgers and the blobs.
//!
//! [Server Filesystem § Rebuild] is the contract. Per owner:
//!
//! 1. Verify the ledger chain ([`LedgerKeys::verify`]) against the head the index recorded
//!    ([`AssetIndex::ledger_head`]), so a tail cut at an entry boundary is a break too. A break
//!    stops that owner's replay at the last good entry and is reported; other owners continue.
//!    The owners walked are those with a ledger and those the index anchored, so an owner whose
//!    ledger lost every entry is reported too. Under `--apply` the recorded head is then raised
//!    to the verified one, or, after a cut (or a rewrite the operator accepted with
//!    [`RebuildContext::accepting_rewrites`]), moved down to it ([`super`]'s "Where the anchor
//!    lives").
//! 2. Replay the verified entries in ledger order: each custody entry the index did not refuse
//!    (an upload or a drop adoption) and each lifecycle op (a delete, a restore, a metadata
//!    update, a derivative, a retention purge). Read each named blob's presence, decode each
//!    manifest through the one manifest parser ([`super::manifest`]), and assemble the row the
//!    entries imply, the way the index's own writes would have.
//! 3. Compare each row with the index. A row the index lacks is restored with the `sync_seq`
//!    the ledger proved ([`AssetIndex::restore`]); a row it holds is compared and never
//!    overwritten. Quota attribution is recomputed for every restored blob; reference counts are
//!    a query over rows, so restoring the rows is recomputing them.
//! 4. Report blobs nothing names, entries naming a missing blob, and provenance blobs that fail
//!    structural validation (moved to `quarantine/` with their reason, never dropped).
//! 5. Rebuild every account's stored pulled quota total that drifted from what its holdings
//!    derive ([`QuotaStore::reconcile_pulled`], #1183): the drift `capsule-server scrub`
//!    reports and does not repair.
//!
//! When the ledger cannot prove an owner's sequence — the chain breaks, a custody entry was
//! never resolved because the process stopped between it and the index write, or a lifecycle
//! op that still chains has no entry recording its position — the rows it
//! cannot number are given numbers above every number the owner has used, and the owner moves to
//! a new sync epoch ([`AssetIndex::bump_sync_epoch`]), so a client's cursor from before the
//! rebuild is refused rather than resumed against a numbering it never saw.
//!
//! Those numbers come from the owner's allocator inside the restore
//! ([`AssetIndex::restore`]), after every row the ledger did number has raised it, so a server
//! still accepting writes cannot mint the same number for another asset. A row the ledger did
//! number keeps that number; restoring it into an index a running server has kept writing to
//! since the backup was taken can meet a number the server has already re-issued, which is why
//! the self-hosting guide restores with the server stopped.
//!
//! # Dry run by default
//!
//! [`Mode::DryRun`] reads everything and writes nothing: no row, no quota charge, no pulled
//! total rebuilt, no epoch, no quarantine move. The report is the same shape either way, so an
//! operator reads what a rebuild would do before doing it.
//!
//! # Idempotent
//!
//! Every write is conditional on the index not holding the row already, and the quota charge is
//! a no-op for an attributed address, so a second `--apply` over the same ledger restores
//! nothing. The epoch is the one exception worth naming: it bumps again whenever the ledger
//! still cannot prove the sequence, which is harmless (a cursor from the previous epoch is
//! refused, and a client resyncs once more) and is reported.
//!
//! # What a rebuild trusts
//!
//! The ledger's own signatures when the host holds the attestation key's public half, its links
//! otherwise (the report says which). Each replayed manifest's device signature is checked
//! against the device-directory version in force at its position in the ledger
//! ([`super::directory`]), read from the copies each publish attached beside the ledger, so the
//! blob root alone suffices. A manifest that fails the check, or that falls under a version
//! with no usable copy, is reported and its asset is not restored; when the index lacks that
//! row, the owner moves to a new sync epoch, so the clients that hold the manifest re-announce
//! it and the server verifies it against the live directory
//! ([Server Filesystem § Sync Epoch and Client Re-Announce]).
//!
//! An op with no recorded position is re-checked against invariant 17 only (it must chain onto
//! the head the replay has reached). Invariant 18 is album-wide and is not re-run.
//!
//! [Server Filesystem § Rebuild]: https://github.com/Capsulsaurus/Capsule/blob/master/capsule-docs/src/content/docs/design/filesystem/server.md#rebuild
//! [Server Filesystem § Sync Epoch and Client Re-Announce]: https://github.com/Capsulsaurus/Capsule/blob/master/capsule-docs/src/content/docs/design/filesystem/server.md#sync-epoch-and-client-re-announce

pub mod sizes;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::provenance::{Action, AssetManifest, ManifestCore};
use capsule_i18n::error_codes;
use jiff::Timestamp;

use super::directory::{DirectoryFault, DirectoryHistory, Position, Refusal};
use super::manifest::{self, ManifestFault};
use super::replay::{self, Custody, LedgerKeys, PurgeProof, Resolution};
use super::{ChainFault, LedgerEntry, LedgerError, OwnerLedger};
use crate::attestation::{ReceiptLog, filable};
use crate::blob::{BlobError, BlobStore, ContentAddress, QuarantineReason};
use crate::gc::Mode;
use crate::index::{
    AssetIndex, AssetRow, AssetState, BlobRef, NamedBlobs, OpAction, RestoreOutcome, ServingHold,
};
use crate::moderation::{ModerationStore, standing_holds};
use crate::quota::{PulledDrift, QuotaLimits, QuotaStore};
use crate::store::{AlbumId, AssetId, BlobRole, Clock, OwnerId, StoreError, UserId};

/// Why a rebuild could not finish.
///
/// Distinct from what it *found*: a broken chain or a missing blob is a report line, and the
/// pass continues. These are the failures that leave the pass unable to compare at all.
#[derive(Debug, thiserror::Error)]
pub enum RebuildError {
    /// The ledger could not be read.
    #[error(transparent)]
    Ledger(#[from] LedgerError),
    /// The blob store could not be read or written.
    #[error(transparent)]
    Blobs(#[from] BlobError),
    /// The index or the quota store could not answer.
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// The rebuild's collaborators.
#[derive(Debug, Clone)]
pub struct RebuildContext {
    index: Arc<dyn AssetIndex>,
    blobs: Arc<dyn BlobStore>,
    ledger: Arc<dyn OwnerLedger>,
    quotas: Arc<dyn QuotaStore>,
    keys: LedgerKeys,
    clock: Arc<dyn Clock>,
    /// Whether `--apply` also re-anchors an owner whose ledger the anchor caught rewritten.
    accept_rewrites: bool,
    /// The receipt log the ledgers' receipts are filed in again.
    receipts: Option<Arc<dyn ReceiptLog>>,
    /// The moderation record, which says what a restored row is still held by.
    moderation: Option<Arc<dyn ModerationStore>>,
}

impl RebuildContext {
    /// Assembles the rebuild over the stores it reads and writes.
    pub fn new(
        index: Arc<dyn AssetIndex>,
        blobs: Arc<dyn BlobStore>,
        ledger: Arc<dyn OwnerLedger>,
        quotas: Arc<dyn QuotaStore>,
        keys: LedgerKeys,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            index,
            blobs,
            ledger,
            quotas,
            keys,
            clock,
            accept_rewrites: false,
            receipts: None,
            moderation: None,
        }
    }

    /// Under [`Mode::Apply`], also re-anchor an owner whose ledger holds another entry at its
    /// anchored position ([`ChainFault::AnchorMismatch`]), accepting the ledger as it stands.
    ///
    /// The operator's way out of a caught rewrite (`rebuild --apply --accept-rewrites`). Never
    /// the default: the mismatch is the only evidence of the rewrite, so it is kept until an
    /// operator who has read the report says otherwise. The pass still reports the mismatch,
    /// stops that owner's replay before it and moves the owner's epoch; only the anchor moves,
    /// which lets the server append again and the next pass verify the ledger as it now is.
    #[must_use]
    pub fn accepting_rewrites(mut self) -> Self {
        self.accept_rewrites = true;
        self
    }

    /// Also file every receipt the ledgers hold in `receipts`, where it is missing.
    ///
    /// Without it a rebuilt database answers that no blob was ever receipted, and starts each
    /// owner's receipt chain again from 1.
    #[must_use]
    pub fn with_receipts(mut self, receipts: Arc<dyn ReceiptLog>) -> Self {
        self.receipts = Some(receipts);
        self
    }

    /// Also restore each row under the hold its owner's record in `moderation` still shows, and
    /// report the rows that are served although it does.
    ///
    /// The ledger says nothing of a hold, so without it a restored photo that was taken down is
    /// served again.
    #[must_use]
    pub fn with_moderation(mut self, moderation: Arc<dyn ModerationStore>) -> Self {
        self.moderation = Some(moderation);
        self
    }
}

/// A row the index holds that disagrees with the one the ledger implies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowDifference {
    /// The asset.
    pub asset: AssetId,
    /// The facts that disagree, by name.
    pub facts: Vec<&'static str>,
}

/// A receipt in an owner's ledger that a rebuild does not file in the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnfiledReceipt {
    /// The position of the entry that holds it.
    pub ledger_seq: u64,
    /// Why it is left out.
    pub reason: String,
}

/// What a rebuild found, and did, for one owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerReport {
    /// The owner.
    pub owner: OwnerId,
    /// How many ledger entries, from the first, verified.
    pub verified: usize,
    /// Why the chain stopped verifying before its end, if it did.
    pub chain_fault: Option<ChainFault>,
    /// Rows the index lacked: restored under `--apply`, and what would be in a dry run.
    pub restored: Vec<AssetId>,
    /// Rows the index holds that agree with the ledger.
    pub agreed: Vec<AssetId>,
    /// Restored rows, or in a dry run rows to restore, that the owner's moderation record still
    /// holds. They come back held.
    pub held: Vec<AssetId>,
    /// Rows the index serves although the owner's moderation record still holds them: an earlier
    /// restore lost the hold. Never overwritten; the operator places it again.
    pub hold_lost: Vec<AssetId>,
    /// Rows the index holds that disagree with the ledger. Never overwritten.
    pub differs: Vec<RowDifference>,
    /// Rows whose `sync_seq` the ledger cannot prove, numbered above the owner's head.
    pub unprovable: Vec<AssetId>,
    /// Bundles the ledger records without a decodable manifest and metadata blob: nothing a
    /// client could see, so nothing to restore.
    pub incomplete: Vec<AssetId>,
    /// Tombstones a retention purge emptied whose manifests the collector has since swept:
    /// nothing in the blob root names their album any more, so only the database backup holds
    /// their rows. Not a fault: it is what a completed purge leaves.
    pub purged: Vec<AssetId>,
    /// Entries naming a blob the store does not hold.
    pub dangling: Vec<(AssetId, ContentAddress)>,
    /// Provenance blobs that are not a usable manifest, and why. Under `--apply` a malformed one
    /// is moved to `quarantine/` with its reason unless a row still references it; a record a
    /// newer client wrote ([`ManifestFault::NewerVersion`]) is never moved.
    pub unusable_manifests: Vec<(AssetId, ContentAddress, ManifestFault)>,
    /// Provenance blobs whose manifest names another asset than the entry does.
    pub foreign_manifests: Vec<(AssetId, ContentAddress)>,
    /// Manifests whose device signature the directory in force at their position does not
    /// vouch for, and why. Their assets are not restored.
    pub unverified_manifests: Vec<(AssetId, ContentAddress, Refusal)>,
    /// Device-directory versions in this owner's ledger with no usable copy, by ledger position.
    /// A manifest under one is refused as [`Refusal::DirectoryUnavailable`].
    pub unusable_directories: Vec<(u64, DirectoryFault)>,
    /// Whether the owner must move to a new sync epoch: the sequence is not provable.
    pub epoch_bump_needed: bool,
    /// The epoch the owner moved to, under `--apply`.
    pub epoch: Option<u64>,
    /// The position the owner's ledger was re-anchored at after a reported cut or an accepted
    /// rewrite, under `--apply`: `Some(0)` when nothing of the ledger is left. `None` when the
    /// anchor was only raised, or left alone.
    pub reanchored: Option<u64>,
    /// The entries no signature vouches for, and whether each was replayed ([`replay::admit`]).
    pub unvouched: Vec<replay::Unvouched>,
    /// How many of the ledger's receipts were missing from the database and were filed again.
    pub receipts_filed: usize,
    /// The ledger's receipts that are left out of the database. The entries keep them.
    pub receipts_refused: Vec<UnfiledReceipt>,
}

impl OwnerReport {
    /// Whether anything here needs an operator: a fault, as opposed to a row to restore.
    pub fn has_faults(&self) -> bool {
        self.chain_fault.is_some()
            || !self.differs.is_empty()
            || !self.hold_lost.is_empty()
            || !self.dangling.is_empty()
            || !self.unusable_manifests.is_empty()
            || !self.foreign_manifests.is_empty()
            || !self.unverified_manifests.is_empty()
            || !self.unusable_directories.is_empty()
            || !self.receipts_refused.is_empty()
    }
}

/// What one rebuild pass found and did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RebuildReport {
    /// Whether anything was written.
    pub applied: bool,
    /// Whether the ledgers were verified by links only (no attestation key on this host).
    pub links_only: bool,
    /// One report per owner with a ledger, in owner order.
    pub owners: Vec<OwnerReport>,
    /// Blobs no verified ledger entry names and no index row references: left for GC.
    pub orphans: Vec<ContentAddress>,
    /// Accounts whose stored pulled quota total drifted from what their holdings derive
    /// (#1183): rebuilt under `--apply`, and what would be in a dry run. Not a fault: the
    /// derivation is the authority, so rebuilding it is a repair, like restoring a row.
    pub pulled_drift: Vec<PulledDrift>,
}

impl RebuildReport {
    /// Whether any owner's report needs an operator.
    pub fn has_faults(&self) -> bool {
        self.owners.iter().any(OwnerReport::has_faults)
    }
}

/// The lifecycle action a retention purge is ledgered under (#767).
///
/// One constant for the producer ([`crate::gc::purge_expired`]) and this replay, so the two
/// cannot spell it differently.
pub const PURGE: &str = "purge";

/// The lifecycle action that confirms a retention purge the index applied (#811).
///
/// The purge worker appends it, for the same asset, once the index answers that the purge
/// committed. It names the [`PURGE`] entry it confirms by that entry's ledger position, carried
/// in the event's `sync_seq` (a purge mints no sequence number, so the field is otherwise
/// unused here); [`replay::lifecycle`] confirms exactly that entry, and a rebuild empties a
/// tombstone only for a confirmed purge. Naming the entry, rather than taking the latest
/// unconfirmed purge of the asset, keeps two concurrent purge passes from confirming the one the
/// index refused. A reader that predates the confirmation pairs it as a lifecycle op's second
/// entry, which a purge ignores, so the entry is tolerated by older replays. A purge the index refused
/// (the asset was restored, or re-deleted under a later floor, after the worker listed it) is
/// never confirmed, so a rebuild cannot drop references the live row kept, whatever order the
/// purge and the concurrent op reached the ledger in.
pub const PURGED: &str = "purged";

/// Run one rebuild pass.
///
/// # Errors
///
/// [`RebuildError`] when a store cannot be read or written. What the pass found is never an
/// error; see [`RebuildReport`].
#[tracing::instrument(skip(context), fields(mode = ?mode))]
pub async fn rebuild(context: &RebuildContext, mode: Mode) -> Result<RebuildReport, RebuildError> {
    let mut report = RebuildReport {
        applied: mode == Mode::Apply,
        links_only: !context.keys.checks_signatures(),
        ..RebuildReport::default()
    };
    let mut named: BTreeSet<ContentAddress> = BTreeSet::new();

    let owners = super::owners_to_verify(
        context.ledger.owners().await?,
        context.index.anchored_owners().await?,
    );
    let directories = directory_history(context, &owners).await?;
    for owner in owners {
        let owner_report = rebuild_owner(context, mode, &owner, &directories, &mut named).await?;
        tracing::info!(
            %owner,
            verified = owner_report.verified,
            restored = owner_report.restored.len(),
            agreed = owner_report.agreed.len(),
            differs = owner_report.differs.len(),
            unprovable = owner_report.unprovable.len(),
            dangling = owner_report.dangling.len(),
            unusable_manifests = owner_report.unusable_manifests.len(),
            unverified_manifests = owner_report.unverified_manifests.len(),
            epoch = ?owner_report.epoch,
            "rebuilt an owner's rows from its ledger"
        );
        report.owners.push(owner_report);
    }

    report.orphans = orphans(context, &named).await?;
    // After every owner's replay: a restored row's re-charge moves the attributions the pulled
    // total is derived against, so the audit reads the ledger the replay left.
    report.pulled_drift = match mode {
        Mode::Apply => context.quotas.reconcile_pulled().await?,
        Mode::DryRun => context.quotas.pulled_drift().await?,
    };
    tracing::info!(
        applied = report.applied,
        owners = report.owners.len(),
        orphans = report.orphans.len(),
        pulled_drift = report.pulled_drift.len(),
        faults = report.has_faults(),
        "an index rebuild finished"
    );
    Ok(report)
}

/// Every account's accepted device-directory versions, from each owner's verified ledger prefix.
///
/// A pass of its own before any replay, because a manifest a shared album's member signed sits
/// in the album owner's ledger and is verified against the member's. Each ledger is read and
/// verified again by its replay: holding every ledger between the two would hold the whole set
/// in memory, and a rebuild is rare enough to read twice.
async fn directory_history(
    context: &RebuildContext,
    owners: &[OwnerId],
) -> Result<DirectoryHistory, RebuildError> {
    let mut history = DirectoryHistory::new();
    for owner in owners {
        // The anchor first, as in `rebuild_owner`.
        let anchor = context.index.ledger_head(owner).await?;
        let scan = context.ledger.scan(owner).await?;
        let chain = context.keys.verify(owner, &scan, anchor);
        history
            .record(
                context.ledger.as_ref(),
                owner,
                &scan.entries[..chain.verified],
            )
            .await?;
    }
    Ok(history)
}

/// What an unrecorded op was replayed over, to go back to when it turns out not to have been applied.
#[derive(Debug, Clone)]
struct Before {
    head: Option<(ContentAddress, Option<Hash32>, ManifestCore)>,
    state: Option<AssetState>,
    retention_until: Option<Option<Timestamp>>,
    superseded: Vec<ContentAddress>,
    named: NamedBlobs,
    /// The provenance and metadata blobs, which an op re-points.
    blobs: Vec<BlobRef>,
    dangling: Vec<ContentAddress>,
    updated_at: Option<Timestamp>,
    unresolved: bool,
}

impl Before {
    /// The deadline of the delete the asset was in the trash by, if it was there.
    fn running(&self) -> Option<Option<Timestamp>> {
        (self.state == Some(AssetState::Tombstoned)).then(|| self.retention_until.flatten())
    }

    fn head_hash(&self) -> Option<Hash32> {
        self.head.as_ref().and_then(|(_, hash, _)| *hash)
    }
}

/// One asset's facts, accumulated over its ledger entries in ledger order.
#[derive(Debug, Default)]
struct Accumulated {
    blobs: BTreeMap<(BlobRole, String), BlobRef>,
    /// The account each address's storage is attributed to, from its latest custody entry.
    uploaders: BTreeMap<ContentAddress, UserId>,
    superseded: Vec<ContentAddress>,
    /// What the chain head names, as the live row carries it.
    named: NamedBlobs,
    /// The manifest the asset was created under: its album, protocol pin and suite are the
    /// row's for life.
    first: Option<ManifestCore>,
    /// The account the asset was made by, as the live row has it.
    created_by: Option<UserId>,
    /// The chain head: the provenance blob's address, the chain-head hash, and its manifest.
    head: Option<(ContentAddress, Option<Hash32>, ManifestCore)>,
    /// A lifecycle op's state change, when one applied.
    state: Option<AssetState>,
    /// A lifecycle op's retention floor, when one applied.
    retention_until: Option<Option<Timestamp>>,
    /// The state before each op at the head that nothing says the index applied, oldest first. The
    /// next recorded op tells: it chains onto the last of them that was, and the others go.
    unproven: Vec<Before>,
    /// Addresses the replay named that the store does not hold. Reported when the replay ends,
    /// unless a purge retired the reference first.
    dangling: Vec<ContentAddress>,
    /// Whether a retention purge ended the asset's references.
    purged: bool,
    /// Whether a replayed manifest failed its device check: the asset is not restored.
    unverified: bool,
    proven: Vec<u64>,
    /// The album positions recorded beside them. Zero is none: a replay of an op applied before
    /// albums had positions.
    proven_album: Vec<u64>,
    unresolved: bool,
    created_at: Option<Timestamp>,
    updated_at: Option<Timestamp>,
}

impl Accumulated {
    /// Record a position the ledger proved.
    fn prove(&mut self, sync_seq: u64, album_seq: Option<u64>) {
        self.proven.push(sync_seq);
        self.proven_album.extend(album_seq.filter(|seq| *seq > 0));
    }

    /// Record who made the asset, when `core` is the manifest it starts at.
    ///
    /// The account that uploaded it, which the server authenticated, and not the one the manifest
    /// names. A re-announced one was only ever read, so it makes nobody but the owner the creator;
    /// it also starts a lost row anew, so no window from before it is running.
    fn made(&mut self, owner: &OwnerId, custody: &Custody, core: &ManifestCore) {
        if self.first.is_some() && !core.action.is_create() {
            return;
        }
        self.created_by = if custody.reannounced {
            let named = core.created_by_user.to_string();
            (named == owner.as_str()).then(|| UserId::new(named))
        } else {
            Some(UserId::new(custody.upload_user_id.as_str()))
        };
        if custody.reannounced {
            self.unproven.clear();
            self.state = None;
            self.retention_until = None;
        }
        self.first.get_or_insert_with(|| core.clone());
    }

    /// The deadline of the delete the asset is in the trash by, if it is there.
    fn running(&self) -> Option<Option<Timestamp>> {
        (self.state == Some(AssetState::Tombstoned)).then(|| self.retention_until.flatten())
    }

    /// Remember the state before an op that nothing says the index applied. `unresolved` is whether
    /// the asset was before it.
    fn doubt(&mut self, unresolved: bool) {
        let repointed =
            |blob: &&BlobRef| matches!(blob.role, BlobRole::Provenance | BlobRole::Metadata);
        self.unproven.push(Before {
            head: self.head.clone(),
            state: self.state,
            retention_until: self.retention_until,
            superseded: self.superseded.clone(),
            named: self.named.clone(),
            blobs: self.blobs.values().filter(repointed).cloned().collect(),
            dangling: self.dangling.clone(),
            updated_at: self.updated_at,
            unresolved,
        });
    }

    /// Go back to before the unrecorded op at `at` and the ones that followed it: a record the
    /// index applied shows that it did not apply them.
    fn undo(&mut self, at: usize) {
        let before = self.unproven.swap_remove(at);
        self.unproven.clear();
        self.head = before.head;
        self.state = before.state;
        self.retention_until = before.retention_until;
        self.superseded = before.superseded;
        self.named = before.named;
        self.blobs
            .retain(|(role, _), _| *role != BlobRole::Provenance);
        self.blobs.extend(
            before
                .blobs
                .into_iter()
                .map(|blob| ((blob.role, blob.address.as_str().to_owned()), blob)),
        );
        self.dangling = before.dangling;
        self.updated_at = before.updated_at;
        self.unresolved = before.unresolved;
    }

    /// Settle what was in doubt by a record the index applied onto the head `prior`.
    fn settle(&mut self, prior: Option<Hash32>) {
        let head = self.head.as_ref().and_then(|(_, hash, _)| *hash);
        if head != prior
            && let Some(at) = self.doubted_over(prior)
        {
            tracing::debug!(
                "a recorded op chains onto the head before an unrecorded one, which was not applied"
            );
            self.undo(at);
        }
        self.unproven.clear();
    }

    /// The op before which the head was `prior`, the latest of them.
    fn doubted_over(&self, prior: Option<Hash32>) -> Option<usize> {
        self.unproven
            .iter()
            .rposition(|before| before.head_hash() == prior)
    }

    /// Take the names `core` carries, as the index does when its manifest is applied.
    fn renamed(&mut self, core: &ManifestCore) {
        let address = |hash: Hash32| ContentAddress::parse(&hash.to_hex()).ok();
        if matches!(core.action, Action::Create | Action::Replace) {
            self.named.original = address(core.ciphertext_hash);
        }
        if let Some(metadata) = core.metadata_blob_hash {
            self.named.metadata = address(metadata);
        }
    }
}

/// One verified ledger entry a rebuild replays, in ledger order.
enum Replayed {
    Custody(Custody),
    Lifecycle(replay::Lifecycle),
}

impl Replayed {
    fn ledger_seq(&self) -> u64 {
        match self {
            Self::Custody(record) => record.ledger_seq,
            Self::Lifecycle(op) => op.ledger_seq,
        }
    }

    fn asset(&self) -> AssetId {
        match self {
            Self::Custody(record) => AssetId::new(record.asset_id.as_str()),
            Self::Lifecycle(op) => AssetId::new(op.asset_id.as_str()),
        }
    }
}

/// Steps 1–3 for one owner.
async fn rebuild_owner(
    context: &RebuildContext,
    mode: Mode,
    owner: &OwnerId,
    directories: &DirectoryHistory,
    named: &mut BTreeSet<ContentAddress>,
) -> Result<OwnerReport, RebuildError> {
    // The anchor first. A dry run may run beside a server, and an append between the two reads
    // must not look like a ledger cut below its anchor.
    let anchor = context.index.ledger_head(owner).await?;
    let scan = context.ledger.scan(owner).await?;
    let chain = context.keys.verify(owner, &scan, anchor);
    // A reported cut is re-anchored under `--apply`; a caught rewrite only when the operator
    // accepted it.
    let lower = match chain.fault {
        Some(ChainFault::BehindAnchor { .. }) => true,
        Some(ChainFault::AnchorMismatch { .. }) => context.accept_rewrites,
        _ => false,
    };
    let verified_head = chain.head;
    let mut report = OwnerReport {
        owner: owner.clone(),
        verified: chain.verified,
        epoch_bump_needed: chain.fault.is_some(),
        chain_fault: chain.fault,
        restored: Vec::new(),
        agreed: Vec::new(),
        held: Vec::new(),
        hold_lost: Vec::new(),
        differs: Vec::new(),
        unprovable: Vec::new(),
        incomplete: Vec::new(),
        purged: Vec::new(),
        dangling: Vec::new(),
        unusable_manifests: Vec::new(),
        foreign_manifests: Vec::new(),
        unverified_manifests: Vec::new(),
        unusable_directories: directories.faults(owner).to_vec(),
        epoch: None,
        reanchored: None,
        unvouched: Vec::new(),
        receipts_filed: 0,
        receipts_refused: Vec::new(),
    };

    // Ledger order, uploads and lifecycle ops interleaved as the server accepted them, and
    // assets in the order they first appear, so unprovable rows are numbered in the order the
    // server took custody of them.
    let verified = &scan.entries[..chain.verified];
    let purges = if context.keys.checks_signatures() {
        PurgeProof::Signature
    } else {
        // The anchor confirms what is before it only when the walk reached it.
        PurgeProof::AnchoredThrough(
            anchor
                .filter(|anchor| verified_head.is_some_and(|head| head.seq >= anchor.seq))
                .map_or(0, |anchor| anchor.seq),
        )
    };
    let (admitted, unvouched) = replay::admit(verified, chain.signed, purges);
    // A delete that was not replayed is one a client still holds and announces again, which it
    // does only for a new epoch.
    report.epoch_bump_needed |= unvouched
        .iter()
        .any(|entry| !entry.applied && entry.what == OpAction::Delete.as_str());
    report.unvouched = unvouched;
    let mut replayed: Vec<Replayed> = replay::custody(admitted.iter().copied())
        .into_iter()
        .filter(|record| record.resolution != Resolution::Refused)
        .map(Replayed::Custody)
        .chain(
            replay::lifecycle(admitted.iter().copied())
                .into_iter()
                .map(Replayed::Lifecycle),
        )
        .collect();
    replayed.sort_by_key(Replayed::ledger_seq);

    let mut order: Vec<AssetId> = Vec::new();
    let mut assets: BTreeMap<AssetId, Accumulated> = BTreeMap::new();
    let replay = Replay {
        context,
        mode,
        owner,
        directories,
    };
    for entry in replayed {
        let asset = entry.asset();
        if !assets.contains_key(&asset) {
            order.push(asset.clone());
        }
        let facts = assets.entry(asset.clone()).or_default();
        match entry {
            Replayed::Custody(record) => {
                accumulate(&replay, &asset, &record, facts, &mut report, named).await?;
            }
            Replayed::Lifecycle(op) => {
                apply_lifecycle(&replay, &asset, &op, facts, &mut report, named).await?;
            }
        }
    }

    let holds = match &context.moderation {
        Some(moderation) => standing_holds(moderation.as_ref(), owner).await?,
        None => BTreeMap::new(),
    };

    // Rows the ledger numbered are restored first, each raising the owner's allocator past its
    // number; rows it could not number go last and are numbered by that allocator inside the
    // restore, so they land above every proven number and above anything a live server mints
    // meanwhile.
    let mut unnumbered: Vec<(AssetRow, Accumulated)> = Vec::new();
    for asset in order {
        let Some(facts) = assets.remove(&asset) else {
            continue;
        };
        report.dangling.extend(
            facts
                .dangling
                .iter()
                .map(|address| (asset.clone(), address.clone())),
        );
        if facts.unverified {
            // Not restored, and never compared: the ledger cannot vouch for the row. Where the
            // index lacks it, the owner moves epoch so the clients holding the manifest
            // re-announce it, and the server verifies it against the live directory.
            if context.index.read(&asset).await?.is_none() {
                report.epoch_bump_needed = true;
            }
            continue;
        }
        let Some(row) = assemble(owner, &asset, &facts, holds.get(&asset).copied()) else {
            if facts.purged {
                report.purged.push(asset);
            } else {
                report.incomplete.push(asset);
            }
            continue;
        };
        if facts.unresolved || row.position().is_none() {
            // The ledger cannot prove where this write sits in the owner's sequence, so the
            // owner moves epoch and no reader resumes against the old numbering.
            report.unprovable.push(asset.clone());
            report.epoch_bump_needed = true;
        }
        if row.position().is_none() {
            unnumbered.push((row, facts));
            continue;
        }
        compare_or_restore(context, mode, row, &facts, &mut report).await?;
    }
    for (row, facts) in unnumbered {
        compare_or_restore(context, mode, row, &facts, &mut report).await?;
    }

    refile_receipts(context, mode, owner, verified, chain.signed, &mut report).await?;
    if mode == Mode::Apply && report.epoch_bump_needed {
        report.epoch = Some(context.index.bump_sync_epoch(owner).await?);
    }
    if mode == Mode::Apply {
        // The newest rather than the last: a clock that stepped back wrote the last one.
        let recorded_at = verified
            .iter()
            .filter_map(|entry| entry.core.recorded_at.parse::<Timestamp>().ok())
            .max();
        reanchor(context, owner, lower, verified_head, recorded_at).await?;
        if lower {
            report.reanchored = Some(verified_head.map_or(0, |head| head.seq));
        }
    }
    Ok(report)
}

/// File the receipts that `verified`, `owner`'s ledger, holds and the database lacks. A signature
/// covers the first `signed` entries.
///
/// Past those, what vouches for a receipt is its own signature, so it is checked when a key is held:
/// a receipt filed here can become the one the owner's next receipt names. One that is refused is
/// reported, by a dry run too, and the rest are filed.
async fn refile_receipts(
    context: &RebuildContext,
    mode: Mode,
    owner: &OwnerId,
    verified: &[LedgerEntry],
    signed: usize,
    report: &mut OwnerReport,
) -> Result<(), RebuildError> {
    let Some(receipts) = &context.receipts else {
        return Ok(());
    };
    for (index, entry) in verified.iter().enumerate() {
        let Some(receipt) = entry.core.event.receipt() else {
            continue;
        };
        let ledger_seq = entry.core.seq;
        let filed =
            if index >= signed && context.keys.checks_signatures() && !context.keys.signed(receipt)
            {
                Err(StoreError::Rejected {
                    store: "receipts",
                    detail: "no attestation key of this server signed it".to_owned(),
                })
            } else if mode == Mode::Apply {
                receipts.refile(owner, receipt, ledger_seq).await
            } else {
                filable(owner, receipt).map(|_| false)
            };
        match filed {
            Ok(true) => report.receipts_filed += 1,
            Ok(false) => {}
            Err(StoreError::Rejected { detail, .. }) => {
                tracing::warn!(%owner, ledger_seq, reason = %detail, "a ledger's receipt is not filed");
                report.receipts_refused.push(UnfiledReceipt {
                    ledger_seq,
                    reason: detail,
                });
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Bring `owner`'s recorded ledger head in line with what this pass verified.
///
/// With `lower` — a cut the pass reported (the ledger ends below its anchor), or a rewrite the
/// operator accepted ([`RebuildContext::accepting_rewrites`]), each acknowledged by the epoch
/// bump just made — the anchor is moved **down** to the head that verified (cleared when none
/// did): until then the server refuses to extend that owner's ledger
/// ([`super::AnchoredLedger`]), and every pass would report the same fault. Otherwise it is only
/// **raised**, so a rebuild into an empty schema anchors the chain it verified, and a rewrite
/// nobody accepted keeps its evidence.
async fn reanchor(
    context: &RebuildContext,
    owner: &OwnerId,
    lower: bool,
    verified: Option<super::LedgerHead>,
    recorded_at: Option<Timestamp>,
) -> Result<(), RebuildError> {
    if lower {
        context.index.reset_ledger_head(owner, verified).await?;
    } else if let Some(head) = verified {
        context
            .index
            .record_ledger_head(
                owner,
                head,
                recorded_at.unwrap_or_else(|| context.clock.now()),
            )
            .await?;
    }
    Ok(())
}

/// What every replayed entry of one owner is folded with.
struct Replay<'a> {
    context: &'a RebuildContext,
    mode: Mode,
    owner: &'a OwnerId,
    directories: &'a DirectoryHistory,
}

/// A manifest a replayed entry names, where it sits, and what it is stored under.
struct Signed<'a> {
    address: &'a ContentAddress,
    manifest: &'a AssetManifest,
    ledger_seq: u64,
    recorded_at: &'a str,
}

impl Replay<'_> {
    /// Check `signed`'s device signature against the directory in force at its position,
    /// recording a refusal against `asset`.
    ///
    /// `true` when it verified. A refusal marks the asset, which is then not restored.
    fn device_check(
        &self,
        asset: &AssetId,
        signed: &Signed<'_>,
        facts: &mut Accumulated,
        report: &mut OwnerReport,
    ) -> bool {
        let at = Position {
            owner: self.owner,
            seq: signed.ledger_seq,
            recorded_at: signed.recorded_at.parse::<Timestamp>().ok(),
        };
        match self.directories.verify(signed.manifest, at) {
            Ok(()) => true,
            Err(refusal) => {
                tracing::warn!(
                    owner = %self.owner,
                    %asset,
                    address = %signed.address,
                    ledger_seq = signed.ledger_seq,
                    %refusal,
                    "a replayed manifest's device signature is not vouched for; its asset is not restored"
                );
                report
                    .unverified_manifests
                    .push((asset.clone(), signed.address.clone(), refusal));
                facts.unverified = true;
                false
            }
        }
    }
}

/// Fold one custody entry into its asset's facts.
async fn accumulate(
    replay: &Replay<'_>,
    asset: &AssetId,
    record: &Custody,
    facts: &mut Accumulated,
    report: &mut OwnerReport,
    named: &mut BTreeSet<ContentAddress>,
) -> Result<(), RebuildError> {
    let (context, mode) = (replay.context, replay.mode);
    match record.resolution {
        Resolution::Indexed {
            sync_seq: Some(seq),
            album_seq,
        } => facts.prove(seq, album_seq),
        Resolution::Indexed { sync_seq: None, .. } | Resolution::Refused => {}
        Resolution::Unresolved => facts.unresolved = true,
    }
    let at = record.received_at.parse::<Timestamp>().ok();
    facts.created_at = facts.created_at.or(at);
    facts.updated_at = at.or(facts.updated_at);

    let Ok(address) = ContentAddress::parse(&record.content_hash.to_hex()) else {
        return Ok(());
    };
    named.insert(address.clone());
    facts
        .uploaders
        .insert(address.clone(), UserId::new(record.upload_user_id.as_str()));
    let Some(role) = BlobRole::from_token(&record.blob_role) else {
        tracing::warn!(%asset, role = %record.blob_role, "a ledger entry names a role this build does not know");
        return Ok(());
    };
    if context.blobs.stat(&address).await?.is_none() {
        facts.dangling.push(address);
        return Ok(());
    }

    if role == BlobRole::Provenance {
        match manifest::read(context.blobs.as_ref(), &address).await? {
            None => {
                facts.dangling.push(address);
                return Ok(());
            }
            Some(Err(fault)) => {
                quarantine(context, mode, asset, &address, fault, report).await?;
                return Ok(());
            }
            Some(Ok(parsed)) => {
                if let Err(fault) = manifest::check_structure(&parsed) {
                    quarantine(context, mode, asset, &address, fault, report).await?;
                    return Ok(());
                }
                if parsed.core.file_id.to_string() != asset.as_str() {
                    report.foreign_manifests.push((asset.clone(), address));
                    return Ok(());
                }
                let signed = Signed {
                    address: &address,
                    manifest: &parsed,
                    ledger_seq: record.ledger_seq,
                    recorded_at: &record.received_at,
                };
                if !replay.device_check(asset, &signed, facts, report) {
                    return Ok(());
                }
                if matches!(record.resolution, Resolution::Indexed { .. }) {
                    facts.settle(parsed.core.prior_provenance_hash);
                }
                supersede(facts, &address);
                facts.renamed(&parsed.core);
                facts.made(replay.owner, record, &parsed.core);
                facts.head = Some((address.clone(), record.manifest_sha256, parsed.core));
            }
        }
    }

    // The provenance role holds one address: a later custody entry for it is a replace, which
    // re-points it. Every original and metadata blob custody was taken of is kept until the row
    // is assembled, where the one the chain head names is the one it holds: a blob no manifest
    // names was refused live, and a replace's member whose manifest never landed was not applied.
    if role == BlobRole::Provenance {
        facts.blobs.retain(|(held, _), _| *held != role);
    }
    facts.blobs.insert(
        (role, address.as_str().to_owned()),
        BlobRef {
            role,
            address,
            size: record.size,
        },
    );
    Ok(())
}

/// Move the current head into the superseded chain when `address` replaces it.
///
/// The rule [`crate::index`] applies on a re-point: a superseded manifest stays referenced, so
/// the chain the scrub walks and the takedown rebuttal rests on survive a rebuild.
fn supersede(facts: &mut Accumulated, address: &ContentAddress) {
    if let Some((previous, _, _)) = &facts.head
        && previous != address
        && !facts.superseded.contains(previous)
    {
        facts.superseded.push(previous.clone());
    }
}

/// Point a singular `role` at `address`, as a lifecycle op does, at the size the store holds it
/// at (#1128).
///
/// A lifecycle op's ledger entry carries no size, so the store is the replay's witness: the op
/// stored these bytes before it was applied, and their length is what the index recorded. A
/// blob the store does not hold is still pointed at — the row the index held did — at size `0`,
/// and the caller reports it as dangling rather than dropping the reference.
async fn repoint(
    context: &RebuildContext,
    facts: &mut Accumulated,
    role: BlobRole,
    address: &ContentAddress,
) -> Result<bool, RebuildError> {
    let stat = context.blobs.stat(address).await?;
    facts.blobs.retain(|(held, _), _| *held != role);
    facts.blobs.insert(
        (role, address.as_str().to_owned()),
        BlobRef {
            role,
            address: address.clone(),
            size: stat.as_ref().map_or(0, |stat| stat.size),
        },
    );
    Ok(stat.is_some())
}

/// Fold one lifecycle op into its asset's facts.
///
/// An op whose position was recorded is applied as the index applied it. An op with no recorded
/// position was refused by the index, or the process stopped before the second entry: the
/// replay re-runs invariant 17 (the manifest must chain onto the head the replay has reached),
/// applies it when it passes, and cannot prove its number. Invariant 18 is album-wide and is not
/// re-run; an op it refused and that still chains is replayed, and the epoch moves for it. Of
/// the retention window only the purge is re-run: a restore after a confirmed purge was refused
/// ([`crate::index::restore_refusal`]) and is not replayed.
async fn apply_lifecycle(
    replay: &Replay<'_>,
    asset: &AssetId,
    op: &replay::Lifecycle,
    facts: &mut Accumulated,
    report: &mut OwnerReport,
    named: &mut BTreeSet<ContentAddress>,
) -> Result<(), RebuildError> {
    let (context, mode) = (replay.context, replay.mode);
    // A retention purge (#767) carries no manifest: the server initiates it under the signed
    // `retention_until`. It drops the tombstone's references and keeps the row, as the index's
    // purge does, and only once a `purged` entry confirmed the index applied it (#811): the
    // purge entry precedes the index's re-check, which may have refused it for an op the ledger
    // holds *after* it, so the replayed state at this position cannot say. An unconfirmed purge
    // — refused, or applied with its confirmation lost — keeps the references; at worst they
    // name blobs GC has since swept, which step 4 reports rather than loses.
    //
    // A confirmed purge applies here, at its own position, not at its confirmation's: an op
    // ledgered between the two re-adds what it adds, so the replay never drops a reference the
    // live row holds.
    if op.action == PURGE {
        if !op.confirmed {
            tracing::debug!(%asset, ledger_seq = op.ledger_seq, "an unconfirmed purge keeps the asset's references");
            return Ok(());
        }
        // The index purges only what is in its trash. A restore nothing recorded was refused, then.
        if facts.state != Some(AssetState::Tombstoned)
            && let Some(at) = facts
                .unproven
                .iter()
                .rposition(|before| before.running().is_some())
        {
            facts.undo(at);
        }
        if facts.state == Some(AssetState::Tombstoned) || facts.head.is_none() {
            facts.unproven.clear();
            facts.blobs.clear();
            facts.superseded.clear();
            facts.dangling.clear();
            facts.purged = true;
        }
        return Ok(());
    }
    let Some(manifest_hash) = op.manifest_hash else {
        return Ok(());
    };
    let Ok(address) = ContentAddress::parse(&manifest_hash.to_hex()) else {
        return Ok(());
    };
    named.insert(address.clone());
    // An op on an asset whose create the replay never reached is one the index answered
    // `NotFound`: there is no row for it to change.
    let Some((head_address, head_hash, _)) = &facts.head else {
        return Ok(());
    };
    // The same op twice — a client retry the index answered as a replay — applies once.
    if *head_address == address {
        // Unless nothing says that the first try was applied: then this one may be, and it was
        // received later. The later end of the two is never before the one the index holds.
        if let Some(before) = facts.unproven.last()
            && op.action == OpAction::Delete.as_str()
        {
            let running = before.running();
            let (_, _, core) = facts.head.as_ref().expect("read above");
            let retried = deadline_of(replay.owner, op, facts, running, core);
            let held = facts.retention_until.flatten();
            facts.retention_until = Some(later(held, retried));
        }
        if let Some(seq) = op.sync_seq {
            facts.unproven.clear();
            facts.prove(seq, op.album_seq);
        }
        return Ok(());
    }
    let head_hash = *head_hash;
    let parsed = match manifest::read(context.blobs.as_ref(), &address).await? {
        None => {
            facts.dangling.push(address);
            return Ok(());
        }
        Some(Err(fault)) => {
            quarantine(context, mode, asset, &address, fault, report).await?;
            return Ok(());
        }
        Some(Ok(parsed)) => parsed,
    };
    if let Err(fault) = manifest::check_structure(&parsed) {
        quarantine(context, mode, asset, &address, fault, report).await?;
        return Ok(());
    }
    if parsed.core.file_id.to_string() != asset.as_str() {
        report.foreign_manifests.push((asset.clone(), address));
        return Ok(());
    }
    let prior = parsed.core.prior_provenance_hash;
    let unresolved = facts.unresolved;
    if let Some(seq) = op.sync_seq {
        // The index applied this one, so what it chains onto was the head: the unrecorded ops
        // replayed since were refused, and those before it were not.
        facts.settle(prior);
        facts.prove(seq, op.album_seq);
    } else {
        if prior != head_hash {
            // Either this one was applied or the one replayed in its place, and nothing says
            // which. If a delete is among them, it must not end earlier than the live row's may.
            if let Some(at) = facts.doubted_over(prior)
                && let Some(held) = facts.running()
            {
                let running = facts.unproven[at].running();
                let other = if op.action == OpAction::Delete.as_str() {
                    deadline_of(replay.owner, op, facts, running, &parsed.core)
                } else if op.action == OpAction::TrashRestore.as_str() {
                    None
                } else {
                    running.flatten()
                };
                facts.retention_until = Some(later(held, other));
            }
            tracing::debug!(%asset, action = %op.action, "an unrecorded op does not chain; the index refused it");
            return Ok(());
        }
        // A restore after a confirmed purge is one the index refused (#871): replaying it would
        // revive a tombstone whose references are gone. Only the purge is re-run, not the
        // clock half of the window: an entry's `recorded_at` is the op's `at` on the ops route
        // but the re-announce time on a re-announced chain, so judging a restore by it could
        // drop one the index applied — and a tombstone the rebuild wrongly keeps is purged.
        // A refused restore with no purge behind it is replayed as invariant 18's refusals
        // are: the bytes are still held, and the epoch moves for it.
        if op.action == OpAction::TrashRestore.as_str() && facts.purged {
            tracing::debug!(%asset, "an unrecorded restore follows a confirmed purge; the index refused it");
            return Ok(());
        }
        facts.unresolved = true;
    }
    // After the chain check: an unrecorded op that does not chain was refused by the index,
    // and says nothing about the asset.
    let signed = Signed {
        address: &address,
        manifest: &parsed,
        ledger_seq: op.ledger_seq,
        recorded_at: &op.recorded_at,
    };
    if !replay.device_check(asset, &signed, facts, report) {
        return Ok(());
    }

    if op.sync_seq.is_none() {
        facts.doubt(unresolved);
    }
    supersede(facts, &address);
    // Read as a manifest above, so the store holds it; a blob gone between the two reads is
    // dangling all the same.
    if !repoint(context, facts, BlobRole::Provenance, &address).await? {
        facts.dangling.push(address.clone());
    }
    if let Ok(at) = op.recorded_at.parse::<Timestamp>() {
        facts.updated_at = Some(at);
    }
    if op.action == OpAction::MetadataUpdate.as_str()
        && let Some(metadata) = parsed.core.metadata_blob_hash
        && let Ok(metadata) = ContentAddress::parse(&metadata.to_hex())
    {
        named.insert(metadata.clone());
        facts.renamed(&parsed.core);
        if !repoint(context, facts, BlobRole::Metadata, &metadata).await? {
            facts.dangling.push(metadata);
        }
    }
    if op.action == OpAction::Delete.as_str() {
        let running = facts.running();
        facts.retention_until = Some(deadline_of(replay.owner, op, facts, running, &parsed.core));
        facts.state = Some(AssetState::Tombstoned);
    } else if op.action == OpAction::TrashRestore.as_str() {
        facts.state = Some(AssetState::Visible);
        facts.retention_until = Some(None);
    }
    facts.head = Some((address, Some(manifest_hash), parsed.core));
    Ok(())
}

/// The later of two ends of a window, `None` being never.
fn later(a: Option<Timestamp>, b: Option<Timestamp>) -> Option<Timestamp> {
    a.zip(b).map(|(a, b)| a.max(b))
}

/// The deadline a replayed `delete` leaves on its asset, by the rule the index applied it under
/// ([`crate::index::retention`]).
fn deadline_of(
    owner: &OwnerId,
    op: &replay::Lifecycle,
    facts: &Accumulated,
    running: Option<Option<Timestamp>>,
    delete: &ManifestCore,
) -> Option<Timestamp> {
    let (Some(terms), Ok(at)) = (&op.terms, op.recorded_at.parse::<Timestamp>()) else {
        return delete.retention_until.as_deref()?.parse().ok();
    };
    let asked = delete.retention_window();
    terms.deadline(
        owner,
        facts.created_by.as_ref(),
        running,
        asked.map(|asked| crate::store::deadline(at, asked)),
        at,
    )
}

/// Record a provenance blob that is not a usable manifest, and under `--apply` move it to
/// `quarantine/` — unless a row still references it, which is the scrub's to report rather than
/// the rebuild's to break, or a newer client wrote it, which is not damage at all.
async fn quarantine(
    context: &RebuildContext,
    mode: Mode,
    asset: &AssetId,
    address: &ContentAddress,
    fault: ManifestFault,
    report: &mut OwnerReport,
) -> Result<(), RebuildError> {
    report
        .unusable_manifests
        .push((asset.clone(), address.clone(), fault));
    if mode == Mode::DryRun || matches!(fault, ManifestFault::NewerVersion(_)) {
        return Ok(());
    }
    if context.index.reference_count(address).await? > 0 {
        tracing::warn!(%asset, %address, %fault, "a malformed manifest is still referenced; left in place");
        return Ok(());
    }
    let moved = context
        .blobs
        .quarantine(
            address,
            QuarantineReason {
                code: error_codes::UPLOAD_ENVELOPE_REJECTED.to_owned(),
                detail: format!("index rebuild: {fault}"),
                at: context.clock.now(),
            },
        )
        .await?;
    tracing::warn!(%asset, %address, %fault, moved, "quarantined a manifest the rebuild could not use");
    Ok(())
}

/// The row an asset's accumulated facts imply, or `None` when its index tier never landed and
/// it is not a tombstone.
fn assemble(
    owner: &OwnerId,
    asset: &AssetId,
    facts: &Accumulated,
    hold: Option<ServingHold>,
) -> Option<AssetRow> {
    let (_, chain_head, core) = facts.head.as_ref()?;
    let first = facts.first.as_ref().unwrap_or(core);
    let blobs: Vec<BlobRef> = facts
        .blobs
        .values()
        .filter(|blob| facts.named.admit(blob.role, &blob.address))
        .cloned()
        .collect();
    let row = AssetRow {
        asset_id: asset.clone(),
        owner_id: owner.clone(),
        album_id: AlbumId::new(first.album_id.to_string()),
        protocol_version: first.protocol_version.clone(),
        crypto_suite_id: first.crypto_suite_id,
        created_by: facts.created_by.clone(),
        state: facts.state.unwrap_or(AssetState::Visible),
        blobs,
        first_seq: facts.proven.iter().copied().min(),
        sync_seq: facts.proven.iter().copied().max(),
        album_first_seq: facts.proven_album.iter().copied().min(),
        album_seq: facts.proven_album.iter().copied().max(),
        chain_head: *chain_head,
        amk_version: u64::from(core.amk_version.0),
        named: Some(facts.named.clone()),
        superseded: facts.superseded.clone(),
        hold,
        retention_until: facts.retention_until.flatten(),
        created_at: facts.created_at.unwrap_or(Timestamp::UNIX_EPOCH),
        updated_at: facts.updated_at.unwrap_or(Timestamp::UNIX_EPOCH),
    };
    // A purged tombstone holds no blobs and is still a row: the deletion has to reach a client
    // that has not synced since.
    (row.is_publishable() || row.state == AssetState::Tombstoned).then_some(row)
}

/// Step 3 for one row: compare it with the index, or restore it.
async fn compare_or_restore(
    context: &RebuildContext,
    mode: Mode,
    row: AssetRow,
    facts: &Accumulated,
    report: &mut OwnerReport,
) -> Result<(), RebuildError> {
    let asset = row.asset_id.clone();
    let held = row.hold.is_some();
    let existing = match context.index.read(&asset).await? {
        Some(existing) => Some(existing),
        None if mode == Mode::DryRun => None,
        None => {
            // The process whose crash the rebuild follows may have renamed a blob into place and
            // never flushed it. One that is missing is reported as dangling already.
            for address in row
                .blobs
                .iter()
                .map(|blob| &blob.address)
                .chain(&row.superseded)
            {
                context.blobs.claim(address).await?;
            }
            match context.index.restore(row.clone()).await? {
                RestoreOutcome::Restored => {
                    charge(context, &row, facts).await?;
                    None
                }
                // A finalization landed between the read and the restore.
                RestoreOutcome::Present(existing) => Some(*existing),
                // A rebuild names no authority: the ledger's own checks are what admit its rows.
                RestoreOutcome::Unauthorized(fault) => {
                    return Err(StoreError::Rejected {
                        store: "asset-index",
                        detail: format!("a rebuild's restore was refused: {fault:?}"),
                    }
                    .into());
                }
            }
        }
    };
    match existing {
        None => {
            if held {
                tracing::warn!(%asset, "a restored asset is still held by its owner's moderation record");
                report.held.push(asset.clone());
            }
            report.restored.push(asset);
        }
        Some(existing) => {
            if held && existing.hold.is_none() {
                tracing::warn!(%asset, "an asset is served although its owner's moderation record still holds it");
                report.hold_lost.push(asset.clone());
            }
            let facts = differences(&existing, &row);
            if facts.is_empty() {
                report.agreed.push(asset);
            } else {
                report.differs.push(RowDifference { asset, facts });
            }
        }
    }
    Ok(())
}

/// Re-attribute a restored row's blobs to the accounts the ledger names.
///
/// Quota is charged by content address, once: an address already attributed is a no-op, so a
/// second rebuild, or a quota ledger restored from the same backup, is not charged twice.
async fn charge(
    context: &RebuildContext,
    row: &AssetRow,
    facts: &Accumulated,
) -> Result<(), RebuildError> {
    let now = context.clock.now();
    for blob in &row.blobs {
        let Some(user) = facts.uploaders.get(&blob.address) else {
            continue;
        };
        context
            .quotas
            .charge(
                user,
                &blob.address,
                blob.size,
                now,
                QuotaLimits::unlimited(),
            )
            .await?;
    }
    Ok(())
}

/// The facts on which `held` and `rebuilt` disagree, by name.
///
/// Only facts a rebuild can reconstruct: a serving hold, a retention floor set by an unledgered
/// delete, and the superseded chain of unledgered lifecycle writes are the backup's alone, and
/// comparing them would report every such row as a disagreement.
pub fn differences(held: &AssetRow, rebuilt: &AssetRow) -> Vec<&'static str> {
    let mut facts = Vec::new();
    if held.owner_id != rebuilt.owner_id {
        facts.push("owner_id");
    }
    if held.album_id != rebuilt.album_id {
        facts.push("album_id");
    }
    if held.protocol_version != rebuilt.protocol_version {
        facts.push("protocol_version");
    }
    if held.crypto_suite_id != rebuilt.crypto_suite_id {
        facts.push("crypto_suite_id");
    }
    // A rebuilt row with no number is one the ledger could not number, which says nothing about
    // the held row's; a numbered rebuilt row says the asset was published.
    if held.sync_seq.is_none() && rebuilt.sync_seq.is_some() {
        facts.push("sync_seq");
    }
    let addresses = |row: &AssetRow| -> BTreeSet<(BlobRole, String)> {
        row.blobs
            .iter()
            .map(|blob| (blob.role, blob.address.as_str().to_owned()))
            .collect()
    };
    if !addresses(rebuilt).is_subset(&addresses(held)) {
        facts.push("blobs");
    }
    facts
}

/// Blobs no verified ledger entry names and no row references.
async fn orphans(
    context: &RebuildContext,
    named: &BTreeSet<ContentAddress>,
) -> Result<Vec<ContentAddress>, RebuildError> {
    let mut found = Vec::new();
    let mut after = None;
    loop {
        let page = context.blobs.enumerate(after.as_ref(), 256).await?;
        for entry in &page.entries {
            if !named.contains(&entry.address)
                && context.index.reference_count(&entry.address).await? == 0
            {
                found.push(entry.address.clone());
            }
        }
        match page.next {
            Some(next) => after = Some(next),
            None => return Ok(found),
        }
    }
}

#[cfg(test)]
mod tests;

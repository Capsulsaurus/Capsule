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
//! the head reached). Invariant 18 is album-wide and is not re-run.
//!
//! # What the rebuilt row equals
//!
//! The row after the last write the index is known to have taken: the highest number the ledger
//! recorded decides the head, and the records the head follows decide the rest (`order`). Writes
//! without a number go on from there when they chain, and the owner moves epoch for them. Nothing is
//! released: every record of a write the index took, and every record of a checkpoint's run, stays
//! referenced while the store has it.
//!
//! [Server Filesystem § Rebuild]: https://github.com/Capsulsaurus/Capsule/blob/master/capsule-docs/src/content/docs/design/filesystem/server.md#rebuild
//! [Server Filesystem § Sync Epoch and Client Re-Announce]: https://github.com/Capsulsaurus/Capsule/blob/master/capsule-docs/src/content/docs/design/filesystem/server.md#sync-epoch-and-client-re-announce

mod order;
pub mod sizes;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::provenance::{Action, AssetManifest, ManifestCore};
use capsule_i18n::error_codes;
use jiff::Timestamp;

use self::order::{Answer, Decided, Entries, Entry};
use super::directory::{DirectoryFault, DirectoryHistory, Position, Refusal};
use super::manifest::{self, ManifestFault};
use super::replay::{self, Custody, LedgerKeys, PurgeProof, Resolution};
use super::{ChainFault, LedgerEntry, LedgerError, LedgerEvent, OwnerLedger};
use crate::attestation::{ReceiptLog, filable};
use crate::blob::{BlobError, BlobStore, ContentAddress, QuarantineReason};
use crate::gc::Mode;
use crate::index::{
    AssetIndex, AssetRow, AssetState, BlobRef, NamedBlobs, OpAction, RestoreOutcome, ServingHold,
};
use crate::moderation::{ModerationStore, standing_holds};
use crate::quota::{PulledDrift, QuotaLimits, QuotaStore};
use crate::store::{AlbumId, AssetId, BlobRole, Clock, OwnerId, StoreError, UserId};
use crate::upload::checkpoint;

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

/// One asset's facts, accumulated over its ledger entries in ledger order.
#[derive(Debug, Default)]
struct Accumulated {
    /// The blobs of every role but provenance, with the last ledger position that names each. The
    /// row holds those its head names.
    blobs: BTreeMap<(BlobRole, String), (u64, BlobRef)>,
    /// The account each address's storage is attributed to, from its latest custody entry.
    uploaders: BTreeMap<ContentAddress, UserId>,
    /// The provenance records, which decide the row.
    entries: Entries,
    /// Addresses the ledger names that the store does not hold, by ledger position.
    dangling: Vec<(u64, ContentAddress)>,
    /// Each number the ledger recorded, by the ledger position of the answer that gave it.
    numbers: Vec<(u64, u64)>,
    /// The album positions recorded beside them. Zero is none: a replay of an op applied before
    /// albums had positions.
    album_numbers: Vec<(u64, u64)>,
    /// The addresses the ledger says a row of the asset referenced: custody the index did not refuse,
    /// and the ops it answered.
    referenced: BTreeSet<ContentAddress>,
    /// The addresses of each op without an answer, by its record.
    offered: BTreeMap<Hash32, BTreeSet<ContentAddress>>,
    /// Whether a custody entry has no answer from the index.
    unresolved: bool,
    created_at: Option<Timestamp>,
    updated_at: Option<Timestamp>,
}

impl Accumulated {
    /// Record the numbers that `answer` gave.
    fn numbered(&mut self, answer: Answer, album_seq: Option<u64>) {
        let seq = answer.seq;
        self.numbers
            .extend(answer.number.map(|number| (seq, number)));
        let album = album_seq.filter(|number| *number > 0);
        self.album_numbers.extend(album.map(|number| (seq, number)));
        self.entries.numbered(answer);
    }

    /// Note that the op of the record `key` has the row reference `address`.
    fn brought_by(&mut self, key: Hash32, is_answered: bool, address: ContentAddress) {
        if is_answered {
            self.referenced.insert(address);
        } else {
            self.offered.entry(key).or_default().insert(address);
        }
    }

    /// Every address a row of the asset referenced, given what the entries decide. An op that nothing
    /// says was taken is left out: the index may have refused it, and its writer chose the names.
    fn had(&self, row: Option<&Decided<'_>>) -> BTreeSet<ContentAddress> {
        let offered = self.offered.iter();
        let taken = offered.filter(|(key, _)| row.is_some_and(|row| row.took(key)));
        let taken = taken.flat_map(|(_, addresses)| addresses);
        self.referenced.iter().chain(taken).cloned().collect()
    }

    /// What the store lacks of what the row names, but for the records the index let go of and
    /// what a purge ended.
    fn missing(&self, row: Option<&Decided<'_>>) -> Vec<ContentAddress> {
        let purged = row.map_or(self.entries.purge, |row| row.purged);
        let kept = |seq: u64| purged.is_none_or(|purge| seq > purge);
        let named = row.into_iter().flat_map(|row| &row.below);
        let lacked = named.filter_map(|entry| Some((entry.seq, entry.lacks.as_ref()?)));
        let held = self.dangling.iter().map(|(seq, address)| (*seq, address));
        held.chain(lacked)
            .filter(|(seq, address)| kept(*seq) && !row.is_some_and(|row| row.released(address)))
            .map(|(_, address)| address.clone())
            .collect()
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
    let mut had: Vec<(AssetId, BTreeSet<ContentAddress>)> = Vec::new();
    for asset in order {
        let Some(mut facts) = assets.remove(&asset) else {
            continue;
        };
        let mut covered = facts.entries.covered(chain.signed as u64);
        facts.entries.close();
        let replayed = facts.entries.decide();
        let covered = covered.as_mut().and_then(|covered| {
            covered.close();
            covered.decide()
        });
        had.push((asset.clone(), facts.had(replayed.as_ref())));
        // An entry no signature covers may be forged, so it takes nothing from the photo.
        let kept = covered.filter(|covered| {
            let trashes = |replayed: &Decided<'_>| replayed.takes_from(covered, owner);
            replayed.as_ref().is_some_and(trashes)
                || loses(owner, &asset, &facts, replayed.as_ref(), covered)
        });
        // The records of those entries stay referenced all the same. `superseded` leaves out one that
        // no directory vouches for, and keeps what it follows.
        let (decided, others) = match kept {
            Some(kept) => {
                tracing::warn!(%owner, %asset, "entries that no signature covers would take a photo away; they are not followed");
                report.epoch_bump_needed = true;
                disregard(verified, chain.signed, &asset, &mut report.unvouched);
                let unverified = replayed.as_ref().map_or_else(Vec::new, Decided::refused);
                let (unverified, known) = (unverified.into_iter(), kept.refused());
                let unverified = unverified.filter(|refused| !known.contains(refused));
                report
                    .unverified_manifests
                    .extend(unverified.map(|(address, refusal)| (asset.clone(), address, refusal)));
                let mut others = match &replayed {
                    Some(replayed) => replayed.roots(),
                    None => facts.entries.stored(),
                };
                others.retain(|entry| kept.keeps(entry.seq));
                (Some(kept), others)
            }
            None => (replayed, Vec::new()),
        };
        report.dangling.extend(
            facts
                .missing(decided.as_ref())
                .into_iter()
                .map(|address| (asset.clone(), address)),
        );
        let refused = decided.as_ref().map_or_else(Vec::new, Decided::refused);
        if !refused.is_empty() {
            for (address, refusal) in refused {
                report
                    .unverified_manifests
                    .push((asset.clone(), address, refusal));
            }
            // Not restored, and never compared: the ledger cannot vouch for the row. Where the
            // index lacks it, the owner moves epoch so the clients holding the manifest
            // re-announce it, and the server verifies it against the live directory.
            if context.index.read(&asset).await?.is_none() {
                report.epoch_bump_needed = true;
            }
            continue;
        }
        let row = match &decided {
            Some(decided) => {
                let superseded =
                    superseded(context, &asset, &facts, decided, &others, named).await?;
                assemble(
                    owner,
                    &asset,
                    &facts,
                    decided,
                    superseded,
                    holds.get(&asset).copied(),
                )
            }
            None => None,
        };
        let Some(row) = row else {
            if decided
                .map_or(facts.entries.purge, |row| row.purged)
                .is_some()
            {
                report.purged.push(asset);
            } else {
                report.incomplete.push(asset);
            }
            continue;
        };
        if facts.unresolved || decided.is_some_and(|row| row.unanswered) || row.position().is_none()
        {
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

    if mode == Mode::Apply {
        for (asset, had) in had {
            remember_let_go(context, &asset, had).await?;
        }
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

/// Whether the row that `covered` decides is lost, or its original or metadata is, when every entry
/// decides it instead, as `replayed`: they decide none, or one that is not restored because a device
/// signature is not vouched for, or one at a record that names a blob the store lacks. Nothing would
/// then reference what the photo has, and its bytes would be collected.
fn loses(
    owner: &OwnerId,
    asset: &AssetId,
    facts: &Accumulated,
    replayed: Option<&Decided<'_>>,
    covered: &Decided<'_>,
) -> bool {
    let row = |decided: &Decided<'_>| {
        let is_verified = decided.refused().is_empty();
        let row = is_verified.then(|| assemble(owner, asset, facts, decided, Vec::new(), None));
        row.flatten()
    };
    let Some(before) = row(covered) else {
        return false;
    };
    // An upload's record may name metadata that never landed. An op's is pointed at all the same.
    let has_metadata = |decided: &Decided<'_>, row: &AssetRow| {
        row.address_for(BlobRole::Metadata).is_some() && !decided.lacks_metadata()
    };
    let after = replayed.and_then(|replayed| Some((replayed, row(replayed)?)));
    after.is_none_or(|(replayed, after)| {
        before.original_held() && !after.original_held()
            || has_metadata(covered, &before) && !has_metadata(replayed, &after)
    })
}

/// Report the entries of `asset` after the first `signed` of `verified` as not replayed.
fn disregard(
    verified: &[LedgerEntry],
    signed: usize,
    asset: &AssetId,
    unvouched: &mut [replay::Unvouched],
) {
    for entry in unvouched {
        let mut held = verified[signed..].iter();
        let held = held.find(|held| held.core.seq == entry.ledger_seq);
        let is_of = held.is_some_and(|held| match &held.core.event {
            LedgerEvent::Custody { asset_id, .. }
            | LedgerEvent::Indexed { asset_id, .. }
            | LedgerEvent::Refused { asset_id, .. }
            | LedgerEvent::Lifecycle { asset_id, .. } => asset_id == asset.as_str(),
            LedgerEvent::Directory { .. }
            | LedgerEvent::Receipt { .. }
            | LedgerEvent::Checkpoint => false,
        });
        entry.applied &= !is_of;
    }
}

/// Remember what the row of `asset` referenced once, `had`, and does not now.
///
/// The writes that dropped it are not run again, and the index that remembered them is the one that
/// was lost. A share link that came back with a database backup may name such an address as its own
/// record, and would serve it as long as the bytes are here (#1792).
async fn remember_let_go(
    context: &RebuildContext,
    asset: &AssetId,
    mut had: BTreeSet<ContentAddress>,
) -> Result<(), RebuildError> {
    if let Some(row) = context.index.read(asset).await? {
        for held in row.references() {
            had.remove(held);
        }
    }
    context.index.record_let_go(&had).await?;
    tracing::debug!(%asset, addresses = had.len(), "remembered what an asset let go");
    Ok(())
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
    /// Why the directory in force at `signed`'s position does not vouch for its device signature,
    /// or `None` when it does. An asset with such a record in its chain is not restored.
    fn device_check(&self, asset: &AssetId, signed: &Signed<'_>) -> Option<Refusal> {
        let at = Position {
            owner: self.owner,
            seq: signed.ledger_seq,
            recorded_at: signed.recorded_at.parse::<Timestamp>().ok(),
        };
        match self.directories.verify(signed.manifest, at) {
            Ok(()) => None,
            Err(refusal) => {
                tracing::warn!(
                    owner = %self.owner,
                    %asset,
                    address = %signed.address,
                    ledger_seq = signed.ledger_seq,
                    %refusal,
                    "a replayed manifest's device signature is not vouched for"
                );
                Some(refusal)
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
    take_custody(replay, asset, record, facts, report, named).await?;
    if let Some(answer) = answer_to(record) {
        facts
            .entries
            .answered(record.content_hash, record.ledger_seq, answer);
    } else if record.resolution == Resolution::Unresolved {
        facts
            .entries
            .left_open(record.content_hash, record.ledger_seq);
    }
    Ok(())
}

/// The index's answer to custody, when the ledger has one.
fn answer_to(record: &Custody) -> Option<Answer> {
    let Resolution::Indexed { sync_seq, .. } = record.resolution else {
        return None;
    };
    Some(Answer {
        seq: record.resolved_at.unwrap_or(record.ledger_seq),
        number: sync_seq,
    })
}

/// Record custody of one blob, whatever the index answered.
async fn take_custody(
    replay: &Replay<'_>,
    asset: &AssetId,
    record: &Custody,
    facts: &mut Accumulated,
    report: &mut OwnerReport,
    named: &mut BTreeSet<ContentAddress>,
) -> Result<(), RebuildError> {
    let (context, mode) = (replay.context, replay.mode);
    let answer = answer_to(record);
    if let (Some(answer), Resolution::Indexed { album_seq, .. }) = (answer, &record.resolution) {
        facts.numbered(answer, *album_seq);
    }
    facts.unresolved |= record.resolution == Resolution::Unresolved;
    let blob = record.content_hash;
    facts
        .entries
        .brought(&record.upload_id, blob, record.ledger_seq);
    let at = record.received_at.parse::<Timestamp>().ok();
    facts.created_at = facts.created_at.or(at);
    facts.updated_at = at.or(facts.updated_at);

    let Ok(address) = ContentAddress::parse(&record.content_hash.to_hex()) else {
        return Ok(());
    };
    named.insert(address.clone());
    facts.referenced.insert(address.clone());
    facts
        .uploaders
        .insert(address.clone(), UserId::new(record.upload_user_id.as_str()));
    let Some(role) = BlobRole::from_token(&record.blob_role) else {
        tracing::warn!(%asset, role = %record.blob_role, "a ledger entry names a role this build does not know");
        return Ok(());
    };
    let lost = |address: ContentAddress| Entry {
        answer,
        upload: Some(record.upload_id.clone()),
        maker: maker_of(replay.owner, record, None),
        hash: record.manifest_sha256,
        ..entry_of(record.ledger_seq, record.content_hash, address, None)
    };
    if context.blobs.stat(&address).await?.is_none() {
        if role == BlobRole::Provenance {
            facts.entries.push(lost(address.clone()));
        }
        facts.dangling.push((record.ledger_seq, address));
        return Ok(());
    }

    if role == BlobRole::Provenance {
        match manifest::read(context.blobs.as_ref(), &address).await? {
            None => {
                facts.entries.push(lost(address.clone()));
                facts.dangling.push((record.ledger_seq, address));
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
                let refusal = replay.device_check(asset, &signed);
                let core = parsed.core;
                let maker = maker_of(replay.owner, record, Some(&core));
                let original = matches!(core.action, Action::Create | Action::Replace)
                    .then_some(core.ciphertext_hash);
                let entry = Entry {
                    answer,
                    upload: Some(record.upload_id.clone()),
                    hash: record.manifest_sha256,
                    size: record.size,
                    names: NamedBlobs {
                        original: original.and_then(address_of),
                        metadata: core.metadata_blob_hash.and_then(address_of),
                    },
                    state: moved_to(&core),
                    maker,
                    refusal,
                    ..entry_of(record.ledger_seq, record.content_hash, address, Some(core))
                };
                push(context, asset, facts, entry).await?;
            }
        }
        return Ok(());
    }

    // Every original and metadata blob custody was taken of is kept until the row is assembled,
    // where the one the chain head names is the one it holds: a blob no manifest names was refused
    // live, and a replace's member whose manifest never landed was not applied.
    facts.blobs.insert(
        (role, address.as_str().to_owned()),
        (
            record.ledger_seq,
            BlobRef {
                role,
                address,
                size: record.size,
            },
        ),
    );
    Ok(())
}

/// The account that made the asset, when `record` is of the create it starts at, or may be of one that
/// is lost.
///
/// The account that uploaded it, which the server authenticated, and not the one the manifest names. A
/// re-announced one was only ever read, so it makes nobody but the owner the creator.
fn maker_of(owner: &OwnerId, record: &Custody, core: Option<&ManifestCore>) -> Option<UserId> {
    match core {
        Some(core) if !core.action.is_create() => None,
        Some(core) if record.reannounced => {
            let named = core.created_by_user.to_string();
            (named == owner.as_str()).then(|| UserId::new(named))
        }
        None if record.reannounced => None,
        _ => Some(UserId::new(record.upload_user_id.as_str())),
    }
}

/// Where a record that custody was taken of leaves the asset, when it says so by itself. One other
/// than a create came with a row that was announced again.
fn moved_to(core: &ManifestCore) -> Option<(AssetState, Option<Timestamp>)> {
    match core.action {
        Action::Create | Action::TrashRestore => Some((AssetState::Visible, None)),
        Action::Delete => Some((AssetState::Tombstoned, floor_of(core))),
        _ => (core.checkpoint.as_ref()).map(|_| (AssetState::Visible, None)),
    }
}

/// The retention floor a delete signs, which is the row's where the ledger does not say what the
/// window was judged with.
fn floor_of(core: &ManifestCore) -> Option<Timestamp> {
    core.retention_until.as_deref()?.parse().ok()
}

/// The address of the blob `hash` names.
fn address_of(hash: Hash32) -> Option<ContentAddress> {
    ContentAddress::parse(&hash.to_hex()).ok()
}

/// The entry at `seq` of the record at `address`, which carries `core` unless it is lost, with what the record does by
/// itself: a checkpoint leaves the asset live, whether or not the records it stands for are still
/// here. The caller adds what the ledger says.
fn entry_of(seq: u64, key: Hash32, address: ContentAddress, core: Option<ManifestCore>) -> Entry {
    Entry {
        seq,
        answer: None,
        upload: None,
        key,
        address,
        hash: Some(key),
        size: 0,
        names: NamedBlobs::default(),
        state: core
            .as_ref()
            .and_then(|core| core.checkpoint.as_ref())
            .map(|_| (AssetState::Visible, None)),
        terms: None,
        asked: None,
        maker: None,
        lacks: None,
        linked: true,
        refusal: None,
        at: None,
        anew: false,
        core,
    }
}

/// Add `entry` to the asset's. The ops route ledgers no checkpoint that leaves out a record its run
/// links to, so one without an answer is not followed on its own word.
async fn push(
    context: &RebuildContext,
    asset: &AssetId,
    facts: &mut Accumulated,
    mut entry: Entry,
) -> Result<(), RebuildError> {
    if let Some(run) = entry
        .core
        .as_ref()
        .and_then(|core| core.checkpoint.as_ref())
        && entry.answer.is_none()
    {
        entry.linked = checkpoint::is_linked(context.blobs.as_ref(), asset, run).await?;
    }
    facts.entries.push(entry);
    Ok(())
}

/// The records before the head that the rebuilt row references, those of its chain oldest first and
/// then what `others` go back through.
///
/// A rebuild releases nothing, because the ledger holds no holds and an older index may have come
/// back: every record of a write the index took, every one those follow, and every one a checkpoint
/// stands for is kept while the store has it. One too many is stored until the asset's next
/// checkpoint or its purge. One too few breaks a chain for good. Only what `others` alone go back
/// through is left out where no directory vouches for it.
async fn superseded(
    context: &RebuildContext,
    asset: &AssetId,
    facts: &Accumulated,
    row: &Decided<'_>,
    others: &[&Entry],
    named: &mut BTreeSet<ContentAddress>,
) -> Result<Vec<ContentAddress>, RebuildError> {
    let head = row.head().key;
    let own = row.roots().into_iter().map(|root| (root, false));
    let roots = others.iter().map(|root| (*root, true)).chain(own);
    let is_left_out =
        |key: &Hash32, is_other: bool| is_other && facts.entries.refusal(key).is_some();
    if row.purged.is_some() {
        // Only what was written after the purge: it ended the rest. A checkpoint written since brings
        // back the records of its run that the store still has.
        let mut kept: Vec<ContentAddress> = Vec::new();
        for (root, is_other) in roots {
            let run = root.core.as_ref().and_then(|it| it.checkpoint.as_ref());
            for hash in run.into_iter().flat_map(|run| &run.replaced) {
                if !is_left_out(hash, is_other)
                    && let Some(address) = address_of(*hash)
                    && context.blobs.stat(&address).await?.is_some()
                {
                    named.insert(address.clone());
                    kept.push(address);
                }
            }
            if !is_left_out(&root.key, is_other) {
                kept.push(root.address.clone());
            }
        }
        let mut seen = BTreeSet::from([row.head().address.clone()]);
        kept.retain(|address| seen.insert(address.clone()));
        return Ok(kept);
    }
    let mut kept: Vec<ContentAddress> = Vec::new();
    let mut seen: BTreeSet<Hash32> = BTreeSet::new();
    // The head's own chain first, and `others` once all that the row holds in its own right is seen.
    for (root, is_other) in roots.rev() {
        let mut chain: Vec<ContentAddress> = Vec::new();
        let mut open = vec![root.key];
        while let Some(key) = open.pop() {
            if !seen.insert(key) {
                continue;
            }
            let Some(address) = address_of(key) else {
                continue;
            };
            let core = match facts.entries.record(&key) {
                Some(entry) => match &entry.core {
                    Some(core) => core.clone(),
                    None => continue,
                },
                None => match checkpoint::record_at(&*context.blobs, asset, &address).await? {
                    Some(manifest) => manifest.core,
                    None => continue,
                },
            };
            // What a record that is left out follows is still looked at.
            if key != head && !is_left_out(&key, is_other) {
                named.insert(address.clone());
                chain.push(address);
            }
            // Newest first: the last one opened is the next one read.
            open.extend(core.predecessors());
        }
        chain.reverse();
        kept.extend(chain);
    }
    Ok(kept)
}

/// The size the store holds a lifecycle op's blob at, or `None` when it lacks it (#1128).
///
/// A lifecycle op's ledger entry carries no size, so the store is the replay's witness: the op
/// stored these bytes before it was applied, and their length is what the index recorded. A blob
/// the store does not hold is still pointed at, as the row the index held did, at size `0`, and is
/// reported as dangling rather than dropped.
async fn size_of(
    context: &RebuildContext,
    address: &ContentAddress,
) -> Result<Option<u64>, RebuildError> {
    Ok(context.blobs.stat(address).await?.map(|stat| stat.size))
}

/// Fold one lifecycle op into its asset's facts.
///
/// An op whose position was recorded was applied, and its number orders it. An op with no recorded
/// position was refused by the index, or the process stopped before the second entry: invariant 17
/// is re-run on it, and its number cannot be proved ([`Entries::decide`]). Invariant 18 is
/// album-wide and is not re-run; an op it refused and that still chains is replayed, and the epoch
/// moves for it. Of the retention window only the purge is re-run: a restore after a confirmed purge
/// was refused ([`crate::index::restore_refusal`]) and is not replayed. The clock half is not,
/// because an entry's `recorded_at` is the op's `at` on the ops route but the re-announce time on a
/// re-announced chain, so judging a restore by it could drop one the index applied.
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
    // A confirmed purge applies at its own position, not at its confirmation's: an op ledgered
    // between the two re-adds what it adds, so the replay never drops a reference the live row
    // holds. It ends nothing of a row that was announced again, or brought back older, after it.
    if op.action == PURGE {
        if !op.confirmed {
            tracing::debug!(%asset, ledger_seq = op.ledger_seq, "an unconfirmed purge keeps the asset's references");
        }
        let at = op.recorded_at.parse::<Timestamp>().ok();
        facts.entries.purge(op.ledger_seq, at, op.confirmed);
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
    if facts.entries.is_empty() {
        return Ok(());
    }
    let answer = op.sync_seq.map(|number| Answer {
        seq: op.answered_at.unwrap_or(op.ledger_seq),
        number: Some(number),
    });
    if let Some(answer) = answer {
        facts.numbered(answer, op.album_seq);
    }
    facts.brought_by(manifest_hash, answer.is_some(), address.clone());
    let parsed = match manifest::read(context.blobs.as_ref(), &address).await? {
        None => {
            // Its action is in the ledger, so a delete whose record a purge let go of still says
            // where the asset was.
            let state = if op.action == OpAction::Delete.as_str() {
                Some((AssetState::Tombstoned, None))
            } else if op.action == OpAction::TrashRestore.as_str() {
                Some((AssetState::Visible, None))
            } else {
                None
            };
            facts.entries.push(Entry {
                answer,
                state,
                terms: op.terms.clone(),
                at: op.recorded_at.parse::<Timestamp>().ok(),
                ..entry_of(op.ledger_seq, manifest_hash, address.clone(), None)
            });
            facts.dangling.push((op.ledger_seq, address));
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
    let refusal = replay.device_check(
        asset,
        &Signed {
            address: &address,
            manifest: &parsed,
            ledger_seq: op.ledger_seq,
            recorded_at: &op.recorded_at,
        },
    );
    // Read as a manifest above, so the store holds it; a blob gone between the two reads is
    // dangling all the same.
    let size = size_of(context, &address).await?;
    if size.is_none() {
        facts.dangling.push((op.ledger_seq, address.clone()));
    }
    let metadata = parsed.core.metadata_blob_hash.and_then(address_of);
    let until = floor_of(&parsed.core);
    let mut entry = Entry {
        answer,
        terms: op.terms.clone(),
        asked: parsed.core.retention_window(),
        size: size.unwrap_or(0),
        refusal,
        at: op.recorded_at.parse::<Timestamp>().ok(),
        ..entry_of(op.ledger_seq, manifest_hash, address, Some(parsed.core))
    };
    if op.action == OpAction::MetadataUpdate.as_str()
        && let Some(metadata) = metadata
    {
        named.insert(metadata.clone());
        facts.brought_by(manifest_hash, answer.is_some(), metadata.clone());
        let size = size_of(context, &metadata).await?;
        if size.is_none() {
            entry.lacks = Some(metadata.clone());
        }
        let blob = BlobRef {
            role: BlobRole::Metadata,
            address: metadata.clone(),
            size: size.unwrap_or(0),
        };
        facts.blobs.insert(
            (BlobRole::Metadata, metadata.as_str().to_owned()),
            (op.ledger_seq, blob),
        );
        entry.names.metadata = Some(metadata);
    }
    if op.action == OpAction::Delete.as_str() {
        entry.state = Some((AssetState::Tombstoned, until));
    } else if op.action == OpAction::TrashRestore.as_str() {
        entry.state = Some((AssetState::Visible, None));
    }
    push(context, asset, facts, entry).await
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
    decided: &Decided<'_>,
    superseded: Vec<ContentAddress>,
    hold: Option<ServingHold>,
) -> Option<AssetRow> {
    let head = decided.head();
    let first = facts.entries.first()?;
    // Not there once a purge has emptied the row.
    let roots = decided.roots();
    let holds_head = roots.last().is_some_and(|last| last.key == head.key);
    let provenance = holds_head.then(|| BlobRef {
        role: BlobRole::Provenance,
        address: head.address.clone(),
        size: head.size,
    });
    let names = decided.names();
    let mut blobs: Vec<BlobRef> = facts
        .blobs
        .values()
        .filter(|(seq, blob)| decided.keeps(*seq) && names.admit(blob.role, &blob.address))
        .map(|(_, blob)| blob.clone())
        .chain(provenance)
        .collect();
    blobs.sort();
    let (state, retention_until) = decided.state(owner);
    let earliest = |numbers: &[(u64, u64)]| numbers.iter().map(|(_, number)| *number).min();
    let row = AssetRow {
        asset_id: asset.clone(),
        owner_id: owner.clone(),
        album_id: AlbumId::new(first.album_id.to_string()),
        protocol_version: first.protocol_version.clone(),
        crypto_suite_id: first.crypto_suite_id,
        created_by: decided.made_by().cloned(),
        state,
        blobs,
        first_seq: earliest(&facts.numbers),
        sync_seq: decided.number(&facts.numbers),
        album_first_seq: earliest(&facts.album_numbers),
        album_seq: decided.number(&facts.album_numbers),
        chain_head: head.hash,
        amk_version: u64::from(decided.core()?.amk_version.0),
        named: Some(names),
        superseded,
        hold,
        retention_until,
        created_at: facts.created_at.unwrap_or(Timestamp::UNIX_EPOCH),
        updated_at: facts
            .updated_at
            .max(decided.below.iter().find_map(|entry| entry.at))
            .unwrap_or(Timestamp::UNIX_EPOCH),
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

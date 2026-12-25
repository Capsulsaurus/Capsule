//! The server-side integrity scrub: it checks, classifies, and acts on two findings only.
//!
//! # Why it repairs nothing else
//!
//! The scrub exists to catch the case where the index and the blob store have drifted, and the
//! only honest thing it can do about most discrepancies is **name them**. It does not adjudicate
//! which side is wrong, because misassigned fault is how a "repair" deletes the last good copy.
//!
//! A blob whose bytes are not its address's is different: the address itself says which side is
//! wrong, and only a client can put it right. So the scrub quarantines it and records it as lost,
//! as it records a blob a row names and the store does not hold ([`crate::loss`], #1370). Neither
//! drops a row or a byte. A receipt that an unbroken owner ledger lacks is the other: with the
//! attestation key it is appended there, which only adds ([`crate::attestation::fill`]).
//!
//! Every other repair stays with the path that owns it: [`crate::gc`] for orphans, an index
//! rebuild for a lost index and for a drifted pulled quota total, an operator for quarantines.
//!
//! # What it checks, and what it cannot
//!
//! | Check | Status |
//! | --- | --- |
//! | 1. Row → blob presence, with the `awaiting-original` carve-out | done |
//! | 2. Blob → row presence (orphans) | done |
//! | 3. Byte integrity, re-hashing from the device under [`Depth::Deep`] | done |
//! | 4. Chain ⇄ index: the chain walks back to a `create` | done |
//! | 5. Mirrored-fact agreement | done |
//! | 6. Ledger ⇄ index: each owner ledger verifies, and each entry has its row | done |
//! | 7. Debris and quarantine inventory | done |
//! | 8. Quota ledger: each stored pulled total equals its derivation | done |
//! | 9. Receipts ⇄ ledger: each receipt is in its owner's ledger, in one unbroken chain | done |
//!
//! Checks 4 and 5 decode manifests, and they do it through [`crate::ledger::manifest`], the
//! server's one manifest parser, shared with the index rebuild and fuzzed. The write path never
//! decodes one. Check 6 reads the owner ledgers through [`crate::ledger::replay`], the pairing
//! rebuild replays from, so the two agree about which writes a ledger records. Check 8 asks the
//! quota ledger its own audit ([`QuotaStore::pulled_drift`]), the one the rebuild's reconcile
//! repairs, so the scrub reports exactly what `rebuild --apply` would rebuild (#1183).
//!
//! # The report is the product
//!
//! Per-class counts, every finding carrying both sides' evidence, and zero findings on a clean
//! store. An operator alerts on the count; a human reads the findings. A scrub that returned a
//! boolean would be a scrub nobody could act on.

use std::collections::BTreeSet;
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};

use crate::attestation::{AttestationContext, ReceiptLog, fill};
use crate::blob::{BlobStore, ContentAddress, Recheck};
use crate::gc::References;
use crate::index::{AssetIndex, AssetState, is_purged};
use crate::ledger::manifest::ManifestFault;
use crate::ledger::replay::{self, LedgerKeys, Resolution};
use crate::ledger::{ChainFault, OwnerLedger};
use crate::quota::{PulledDrift, QuotaStore};
use crate::store::{AssetId, BlobRole, Clock, OwnerId, StoreError, UserId};

pub mod position;

use self::position::{DeepPosition, ScrubPositions};

/// How long a round over the whole store may take.
///
/// A blob is read again at most two rounds after it was last read, when one round ran ahead of
/// its pace and the next kept to it. Two of these are inside the 30 days the design promises.
const ROUND: SignedDuration = SignedDuration::from_hours(14 * 24);

/// How often a deep pass runs at least. A pass covers what is due before the next one.
const PASS_INTERVAL: SignedDuration = SignedDuration::from_hours(24);

/// How much work a pass may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    /// Structural only: presence, orphans, inventory. Cheap enough to run often.
    Structural,
    /// Also re-hash every blob's bytes — the bit-rot check.
    ///
    /// Heavy I/O by definition, so it carries a byte budget rather than running to completion:
    /// a scrub that saturates the disk is a scrub an operator turns off.
    Deep {
        /// The most bytes this pass will read. Blobs past it are left for the next run.
        budget: u64,
    },
}

/// One thing the scrub found.
///
/// Every variant carries both sides' evidence, because a report that says "inconsistent" tells
/// an operator to go looking rather than telling them where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// A committed row references a blob the store does not hold.
    ///
    /// The loud integrity error. Never auto-resolved: erasing the row would destroy the only
    /// record that the asset should exist.
    DanglingReference {
        /// The asset that references it.
        asset: AssetId,
        /// The role it holds the address under.
        role: BlobRole,
        /// The address that is missing.
        address: ContentAddress,
    },
    /// A blob under `blobs/` that no committed row references and no live share link serves.
    ///
    /// Reported for the collector, never removed here — see [`crate::gc`]. A blob a live link
    /// names is not one: the collector keeps it (#653), so reporting it would be a finding no
    /// path will ever resolve.
    Orphan {
        /// The unreferenced address.
        address: ContentAddress,
    },
    /// A blob's bytes do not hash to its own name. Bit rot.
    ByteMismatch {
        /// The address the blob is stored under.
        address: ContentAddress,
        /// What its bytes actually hash to.
        found: String,
    },
    /// The device could not read a blob's bytes. It is in quarantine and recorded as lost.
    BlobUnreadable {
        /// Where the blob was.
        address: ContentAddress,
        /// What the device said.
        detail: String,
    },
    /// A blob an asset names was lost in an earlier pass, or by a read, and no client has
    /// uploaded it again.
    BlobLost {
        /// The blob.
        address: ContentAddress,
        /// When it was found lost.
        since: Timestamp,
    },
    /// An asset's chain head names a provenance blob the store does not hold.
    ///
    /// The weaker half of the envelope-chain check — see the module docs.
    ChainHeadUnresolvable {
        /// The asset.
        asset: AssetId,
        /// The provenance address its chain head should resolve to, if it holds one at all.
        provenance: Option<ContentAddress>,
    },
    /// Something under the blob root that is not a blob.
    Debris {
        /// Its path, relative to the store root.
        path: String,
    },
    /// A blob held out of the store for an operator.
    ///
    /// Not a fault the scrub found — it is a fault somebody already found — but unresolved
    /// forensics that accumulate silently are their own problem.
    Quarantined {
        /// The address being held.
        address: ContentAddress,
        /// The `error.*` code naming what failed.
        code: String,
    },
    /// An asset's provenance blob is not a manifest this server can read.
    ///
    /// Reported rather than treated as agreement. The provenance blob is deliberately
    /// server-visible signed CBOR — it carries no plaintext secrets by construction — so a blob
    /// under that role that does not decode is the store holding something that is not what the
    /// index says it is.
    ManifestUnreadable {
        /// The asset.
        asset: AssetId,
        /// The address the row points at.
        address: ContentAddress,
    },
    /// An asset's provenance chain does not walk back to a `create`.
    ///
    /// Check 4. The manifest at `broken_at` names a `prior_provenance_hash` the server does not
    /// hold, or the chain reaches a manifest that is not a `create` and has no predecessor at
    /// all. Either is a fork or a gap in the record the server would answer a takedown claim
    /// with — which is exactly the thing worth knowing before the claim arrives.
    ChainBroken {
        /// The asset.
        asset: AssetId,
        /// The manifest whose predecessor could not be resolved.
        broken_at: ContentAddress,
        /// The predecessor it named, or `None` when a non-`create` named none at all.
        expected_prior: Option<String>,
    },
    /// A fact Postgres mirrors out of the signed manifest disagrees with the manifest.
    ///
    /// Check 5. Both sides' values, because a report saying "they disagree" tells an operator to
    /// go looking rather than telling them what to look at — and the scrub deliberately does not
    /// adjudicate which side is wrong.
    MirroredFactMismatch {
        /// The asset.
        asset: AssetId,
        /// Which mirrored fact.
        fact: &'static str,
        /// What the index holds.
        index: String,
        /// What the signed manifest says.
        manifest: String,
    },
    /// An owner ledger whose chain does not verify to its end (check 6).
    ///
    /// Everything after `verified` entries is untrusted however well it decodes, which is why
    /// the entry check below reads only the verified prefix. A rebuild stops this owner's replay
    /// at the same place and bumps the owner's sync epoch.
    LedgerBroken {
        /// The owner whose ledger it is.
        owner: OwnerId,
        /// How many entries, from the first, verify.
        verified: usize,
        /// Why verification stopped.
        fault: ChainFault,
    },
    /// A write the owner ledger records and the index has no row for (check 6).
    ///
    /// The custody entry is not refused, so the server took custody of a blob for this asset;
    /// a missing row is what a rebuild replays. Reported once per asset, at its first entry.
    LedgerEntryUnindexed {
        /// The owner whose ledger records it.
        owner: OwnerId,
        /// The custody entry's position in that ledger.
        ledger_seq: u64,
        /// The asset the entry names.
        asset: AssetId,
    },
    /// A custody receipt that is neither in the database nor in the owner ledger (check 9).
    ///
    /// Evidence that is gone. A client that kept its copy still holds it.
    ReceiptLost {
        /// Whose receipt it was.
        owner: OwnerId,
        /// Its position in its chain.
        receipt_seq: u64,
        /// The asset it covered.
        asset: AssetId,
    },
    /// A custody receipt only the database holds, on a host that cannot append it to the owner
    /// ledger (check 9).
    ReceiptUnledgered {
        /// Whose receipt it is.
        owner: OwnerId,
        /// Its position in its chain.
        receipt_seq: u64,
        /// The asset it covers.
        asset: AssetId,
    },
    /// A position of an owner's receipt chain that is missing, or that does not name its
    /// predecessor (check 9).
    ReceiptChainBroken {
        /// Whose chain it is.
        owner: OwnerId,
        /// The first position after the break.
        receipt_seq: u64,
    },
    /// A staged upload with no live session behind it.
    StaleStage {
        /// The upload the stage belongs to.
        upload: crate::store::UploadId,
    },
    /// An account whose stored pulled quota total or holdings differ from what its
    /// subscriptions, pulled blobs and attributions derive (check 8, #1183).
    ///
    /// Something wrote the quota tables behind the schema that keeps them (an operator's
    /// `psql`, a `TRUNCATE`, a restore of one table). Unlike the findings above, the derivation
    /// is the authority by definition, so `rebuild --apply` rebuilds it; the scrub still only
    /// names it.
    PulledQuotaDrift {
        /// The account.
        user: UserId,
        /// The pulled total the ledger stores for it.
        stored: u64,
        /// The pulled total its rows derive.
        derived: u64,
        /// Whether its stored holdings differ from the derived ones, whatever the totals say.
        holdings: bool,
    },
}

impl Finding {
    /// The class name an operator counts and alerts on.
    pub fn class(&self) -> &'static str {
        match self {
            Self::DanglingReference { .. } => "dangling_reference",
            Self::Orphan { .. } => "orphan",
            Self::ByteMismatch { .. } => "byte_mismatch",
            Self::BlobUnreadable { .. } => "blob_unreadable",
            Self::BlobLost { .. } => "blob_lost",
            Self::ChainHeadUnresolvable { .. } => "chain_head_unresolvable",
            Self::ManifestUnreadable { .. } => "manifest_unreadable",
            Self::MirroredFactMismatch { .. } => "mirrored_fact_mismatch",
            Self::ChainBroken { .. } => "chain_broken",
            Self::Debris { .. } => "debris",
            Self::Quarantined { .. } => "quarantined",
            Self::LedgerBroken { .. } => "ledger_broken",
            Self::LedgerEntryUnindexed { .. } => "ledger_entry_unindexed",
            Self::ReceiptLost { .. } => "receipt_lost",
            Self::ReceiptUnledgered { .. } => "receipt_unledgered",
            Self::ReceiptChainBroken { .. } => "receipt_chain_broken",
            Self::StaleStage { .. } => "stale_stage",
            Self::PulledQuotaDrift { .. } => "pulled_quota_drift",
        }
    }
}

/// How long after its receipt a finalization has to reach the ledger before check 9 calls the
/// receipt missing.
const RECEIPT_SETTLES: jiff::SignedDuration = jiff::SignedDuration::from_mins(1);

/// What the quarantine holds (#1598).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QuarantineSummary {
    /// How many blobs.
    pub blobs: usize,
    /// Their bytes together.
    pub bytes: u64,
    /// When the oldest was put there.
    pub oldest: Option<Timestamp>,
}

/// What one pass found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScrubReport {
    /// Every finding, in the order the pass produced them.
    pub findings: Vec<Finding>,
    /// How many bytes the deep check actually read.
    pub bytes_hashed: u64,
    /// Whether a deep pass stopped with blobs left to read. The next one goes on from there.
    pub budget_exhausted: bool,
    /// Whether check 6 verified the ledgers' links without their signatures.
    ///
    /// True on a host given no attestation key: links and positions catch a removed, reordered
    /// or torn entry, and only the signatures catch an edit re-linked behind it. Reported so a
    /// clean pass is not read as more than it checked.
    pub ledger_links_only: bool,
    /// How many receipts the ledgers lacked and this pass appended to them (check 9).
    pub receipts_ledgered: usize,
    /// What the quarantine holds, on every run.
    pub quarantine: QuarantineSummary,
}

impl ScrubReport {
    /// Whether nothing was found. A deep pass that stopped at its budget found nothing in what it
    /// read, which is all any one pass says.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.findings.is_empty()
    }

    /// How many findings of `class` this pass produced.
    pub fn count(&self, class: &str) -> usize {
        self.findings
            .iter()
            .filter(|finding| finding.class() == class)
            .count()
    }

    /// The per-class counts, in class order.
    pub fn counts(&self) -> Vec<(&'static str, usize)> {
        let mut classes: Vec<&'static str> = self
            .findings
            .iter()
            .map(Finding::class)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        classes.sort_unstable();
        classes
            .into_iter()
            .map(|class| (class, self.count(class)))
            .collect()
    }
}

/// The scrub's collaborators.
#[derive(Debug, Clone)]
pub struct ScrubContext {
    references: References,
    blobs: Arc<dyn BlobStore>,
    /// What "live" is judged against.
    clock: Arc<dyn Clock>,
    /// Where the deep pass stopped.
    positions: Arc<dyn ScrubPositions>,
    /// The owner ledgers and the keys they verify under, for check 6. `None` skips the check.
    ledger: Option<(Arc<dyn OwnerLedger>, LedgerKeys)>,
    /// The receipt log, for check 9, and what appends a receipt the ledger lacks (#1602).
    receipts: Option<(Arc<dyn ReceiptLog>, Option<AttestationContext>)>,
    /// The quota ledger, for check 8 (#1183). `None` skips the check.
    quotas: Option<Arc<dyn QuotaStore>>,
    /// Whether the pass writes nothing at all.
    read_only: bool,
}

impl ScrubContext {
    /// Assembles the scrub over the stores it compares.
    ///
    /// Takes the same share store the collector reads, so the two agree on what an orphan is:
    /// a blob the collector keeps for a live link is not one the scrub reports for it.
    pub fn new(
        references: References,
        blobs: Arc<dyn BlobStore>,
        clock: Arc<dyn Clock>,
        positions: Arc<dyn ScrubPositions>,
    ) -> Self {
        Self {
            references,
            blobs,
            clock,
            positions,
            ledger: None,
            receipts: None,
            quotas: None,
            read_only: false,
        }
    }

    /// The same checks, writing nothing: no blob is quarantined, no loss is recorded or cleared,
    /// no receipt is appended, and a deep pass starts at the first blob and leaves the scrub's
    /// own position where it is. For `capsule-server doctor`.
    #[must_use]
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        if let Some((_, attestation)) = &mut self.receipts {
            *attestation = None;
        }
        self
    }

    /// The index it compares.
    pub(crate) fn index(&self) -> &dyn AssetIndex {
        self.references.index().as_ref()
    }

    /// The store it compares.
    pub(crate) fn blobs(&self) -> &dyn BlobStore {
        self.blobs.as_ref()
    }

    /// Where the deep pass stopped.
    pub(crate) fn positions(&self) -> &dyn ScrubPositions {
        self.positions.as_ref()
    }

    /// Also run check 6 over `ledger`, verifying under `keys`.
    ///
    /// The same ledger finalization appends to, under the same blob root. `keys` may be empty,
    /// in which case the check verifies links only and the report says so.
    #[must_use]
    pub fn with_ledger(mut self, ledger: Arc<dyn OwnerLedger>, keys: LedgerKeys) -> Self {
        self.ledger = Some((ledger, keys));
        self
    }

    /// Also run check 9 over `receipts`, beside the ledgers of [`Self::with_ledger`].
    ///
    /// `attestation` appends to the ledger what it lacks. A host without the attestation key passes
    /// `None`, and the receipts are reported instead.
    #[must_use]
    pub fn with_receipts(
        mut self,
        receipts: Arc<dyn ReceiptLog>,
        attestation: Option<AttestationContext>,
    ) -> Self {
        self.receipts = Some((receipts, attestation));
        self
    }

    /// Also run check 8 over `quotas`: every account whose stored pulled total drifted from
    /// its derivation (#1183).
    ///
    /// The same ledger the rebuild reconciles, so a drift reported here is one
    /// `rebuild --apply` rebuilds.
    #[must_use]
    pub fn with_quotas(mut self, quotas: Arc<dyn QuotaStore>) -> Self {
        self.quotas = Some(quotas);
        self
    }
}

/// Run one scrub pass.
///
/// It writes only this: a deep pass quarantines a blob whose bytes are not its address's and records
/// where it stopped; a blob that an asset names and the store lacks is recorded as lost, and as
/// repaired once it is back; and with the attestation key, a receipt the owner ledger lacks is
/// appended to it, after which the database drops its copy. No asset row changes. A
/// [`read_only`](ScrubContext::read_only) context writes none of it.
///
/// # Errors
///
/// Propagates the first store failure. A pass that cannot read one of its two sides cannot
/// compare them, and reporting a partial comparison as a clean store would be the worst
/// possible answer.
#[tracing::instrument(skip(context), fields(depth = ?depth))]
pub async fn scrub(context: &ScrubContext, depth: Depth) -> Result<ScrubReport, StoreError> {
    let mut report = ScrubReport::default();

    let lost = losses_are_open(context, &mut report).await?;
    rows_resolve_to_blobs(context, &lost, &mut report).await?;
    mirrored_facts_agree(context, &mut report).await?;
    blobs_are_referenced(context, depth, &mut report).await?;
    ledger_agrees(context, &mut report).await?;
    inventory(context, &mut report).await?;
    quota_agrees(context, &mut report).await?;

    for (class, count) in report.counts() {
        tracing::warn!(class, count, "the integrity scrub found something");
    }
    tracing::info!(
        findings = report.findings.len(),
        bytes_hashed = report.bytes_hashed,
        clean = report.is_clean(),
        "an integrity scrub finished"
    );
    Ok(report)
}

/// Checks 1 and the weaker half of 4: every referenced address is held, and every asset's
/// chain head names a provenance blob that exists.
///
/// One this pass is the first to miss is recorded as lost; one in `lost` was reported as that.
async fn rows_resolve_to_blobs(
    context: &ScrubContext,
    lost: &BTreeSet<ContentAddress>,
    report: &mut ScrubReport,
) -> Result<(), StoreError> {
    let mut after: Option<AssetId> = None;
    loop {
        let rows = context.references.index().rows(after.as_ref(), 256).await?;
        if rows.is_empty() {
            return Ok(());
        }
        for row in &rows {
            // A superseded manifest is a reference like any other, so a missing one is
            // a dangling reference and not an absence to shrug at: it is the server's own
            // evidence about a write it accepted.
            for address in &row.superseded {
                if lost.contains(address) {
                    continue;
                }
                if context
                    .blobs
                    .stat(address)
                    .await
                    .map_err(blob_failure)?
                    .is_none()
                {
                    report.findings.push(Finding::DanglingReference {
                        asset: row.asset_id.clone(),
                        role: BlobRole::Provenance,
                        address: address.clone(),
                    });
                    record_missing(context, address).await?;
                }
            }
            for blob in &row.blobs {
                if lost.contains(&blob.address) {
                    continue;
                }
                let held = context
                    .blobs
                    .stat(&blob.address)
                    .await
                    .map_err(blob_failure)?
                    .is_some();
                if held {
                    continue;
                }
                // The carve-out: a missing original on an asset still awaiting one is expected
                // staged-upload state, not corruption. Note this port cannot actually produce
                // that combination today, so the arm is here because the *contract* has it
                // and a future change to staged uploads must not have to remember to add it.
                if blob.role == BlobRole::Original && !row.original_held() {
                    continue;
                }
                report.findings.push(Finding::DanglingReference {
                    asset: row.asset_id.clone(),
                    role: blob.role,
                    address: blob.address.clone(),
                });
                record_missing(context, &blob.address).await?;
            }

            // A published asset claims a chain head; it must name a provenance blob the store
            // holds. Pending rows are exempt: their bundle has not landed yet. So are purged ones:
            // the chain went with the bytes, and the head stays to say what was deleted.
            if row.state != AssetState::Pending && row.chain_head.is_some() && !is_purged(row) {
                let provenance = row.address_for(BlobRole::Provenance).cloned();
                let resolvable = match &provenance {
                    Some(address) => context
                        .blobs
                        .stat(address)
                        .await
                        .map_err(blob_failure)?
                        .is_some(),
                    None => false,
                };
                if !resolvable {
                    report.findings.push(Finding::ChainHeadUnresolvable {
                        asset: row.asset_id.clone(),
                        provenance,
                    });
                }
            }
        }
        after = rows.last().map(|row| row.asset_id.clone());
    }
}

/// Check 5: the facts the index mirrors out of the signed manifest still agree with it.
///
/// # The decision this change needed, and the answer
///
/// *May the scrub decode signed CBOR?* Yes, and the question turns out to be easier than it
/// looked: the provenance blob is **deliberately server-visible** signed CBOR that carries no
/// plaintext secrets by construction (transfer upload doc, *What Gets Uploaded*). Reading it is not a
/// privacy question at all. What is a real constraint is *how*: it decodes through
/// `capsule_core`'s own `AssetManifest`, never through a shape defined here, because a second
/// implementation of manifest parsing is exactly what sharing `capsule_core::validation` exists
/// to prevent.
///
/// It is also the one place where reading it is clearly *safe*: this check only reads, is off the
/// hot path, and acts on nothing it finds. A hot-path parser would be a second authority on what
/// a manifest says; this is a witness.
///
/// # What is compared, and what is not
///
/// Every fact the index mirrors and can therefore drift from: the asset and album the manifest
/// names, the suite and protocol it was written under, the epoch, and the
/// addresses the manifest commits to for the blobs the index points at. The retention deadline is
/// counted from the receipt, so it is compared by a dry-run rebuild, which has the ledger. `client_version` and
/// `plaintext_size` are *in* the manifest and mirrored **nowhere**, so there is nothing to
/// compare them against — the maintenance doc lists them and this says plainly that it does not
/// check them rather than pretending to.
///
/// # Why check 4 is not here
///
/// The doc's envelope-chain check asks the scrub to walk the chain forward from `create`. This
/// server cannot: it holds **one** manifest per asset, not a sequence. A lifecycle write
/// re-points the provenance role, which leaves the superseded manifest unreferenced and
/// therefore collectable — so the chain the doc assumes is in the blob store is not. That is a
/// finding about the *design*, not about a store, so it is not approximated here.
async fn mirrored_facts_agree(
    context: &ScrubContext,
    report: &mut ScrubReport,
) -> Result<(), StoreError> {
    let mut after: Option<AssetId> = None;
    loop {
        let rows = context.references.index().rows(after.as_ref(), 256).await?;
        if rows.is_empty() {
            return Ok(());
        }
        for row in &rows {
            // A pending row's bundle has not landed; there is nothing to disagree with yet.
            if row.state == AssetState::Pending {
                continue;
            }
            let Some(address) = row.address_for(BlobRole::Provenance).cloned() else {
                // Already reported as an unresolvable chain head by check 1's other half.
                continue;
            };
            let Some(read) = read_manifest(context, &address).await? else {
                // Likewise: a missing provenance blob is a dangling reference, reported there.
                continue;
            };
            let Ok(manifest) = read else {
                report.findings.push(Finding::ManifestUnreadable {
                    asset: row.asset_id.clone(),
                    address,
                });
                continue;
            };
            compare(row, &manifest.core, report);
            chain_walks_back(context, row, &manifest.core, report).await?;
        }
        after = rows.last().map(|row| row.asset_id.clone());
    }
}

/// Check 4: the asset's chain walks back from its head to a `create`.
///
/// # Why this is possible now and was not before
///
/// It asks the scrub to follow `prior_provenance_hash` from the head to the beginning, stepping
/// from a checkpoint to the kept record before the ones it stands for, which
/// needs the server to *hold* every manifest in the chain. A server that held only one would
/// have a lifecycle write re-point the provenance role and leave the manifest it superseded
/// referenced by nothing, so the collector would reclaim it on its ordinary schedule; the chain
/// would not be there to walk, and the scrub could only report the weaker
/// `chain_head_unresolvable`. The index retains the superseded manifests, so the walk works.
///
/// # What it reports and what it does not
///
/// A link whose predecessor the store does not hold, and a non-`create` link that names no
/// predecessor at all. Both are one finding — the walk stops at the first break, because
/// everything past a gap is unreachable rather than wrong, and reporting the remainder would be
/// reporting consequences as causes.
///
/// It deliberately does **not** verify signatures. That is `verify_asset`'s, it is the client's,
/// and it needs keys this server does not have; the scrub's question is whether the *record* is
/// intact, not whether it is authentic.
async fn chain_walks_back(
    context: &ScrubContext,
    row: &crate::index::AssetRow,
    head: &capsule_core::crypto::provenance::ManifestCore,
    report: &mut ScrubReport,
) -> Result<(), StoreError> {
    let mut at = row
        .address_for(BlobRole::Provenance)
        .cloned()
        .expect("the caller resolved the head before calling");
    let mut core = head.clone();
    // A chain cannot be longer than the manifests the asset holds, so this terminates whatever
    // the stored `prior_provenance_hash` values say — including a cycle, which is a corruption a
    // walk written as `while let` would hang on.
    for _ in 0..=row.superseded.len() {
        if core.action.is_create() {
            return Ok(());
        }
        let Some(prior) = core.kept_prior() else {
            report.findings.push(Finding::ChainBroken {
                asset: row.asset_id.clone(),
                broken_at: at,
                expected_prior: None,
            });
            return Ok(());
        };
        let Ok(address) = ContentAddress::parse(&prior.to_hex()) else {
            report.findings.push(Finding::ChainBroken {
                asset: row.asset_id.clone(),
                broken_at: at,
                expected_prior: Some(prior.to_hex()),
            });
            return Ok(());
        };
        // The predecessor has to be one this asset retained, not merely one the store happens to
        // hold: a manifest from another asset's chain resolving here would make a fork look
        // intact.
        let retained = row.superseded.contains(&address);
        let read = if retained {
            read_manifest(context, &address).await?
        } else {
            None
        };
        let Some(read) = read else {
            report.findings.push(Finding::ChainBroken {
                asset: row.asset_id.clone(),
                broken_at: at,
                expected_prior: Some(prior.to_hex()),
            });
            return Ok(());
        };
        let Ok(manifest) = read else {
            report.findings.push(Finding::ManifestUnreadable {
                asset: row.asset_id.clone(),
                address,
            });
            return Ok(());
        };
        at = address;
        core = manifest.core;
    }

    // More links than manifests: the chain loops. Reported at the head, because that is the one
    // link an operator can reason from.
    report.findings.push(Finding::ChainBroken {
        asset: row.asset_id.clone(),
        broken_at: at,
        expected_prior: core.kept_prior().map(|hash| hash.to_hex()),
    });
    Ok(())
}

/// Every mirrored fact, compared field by field.
///
/// Split out so the list of what is checked reads as a list. Each entry is a pair of strings on
/// purpose: the report carries both sides' evidence and adjudicates neither, so rendering them
/// the same way is what keeps a finding readable without knowing the field's type.
fn compare(
    row: &crate::index::AssetRow,
    core: &capsule_core::crypto::provenance::ManifestCore,
    report: &mut ScrubReport,
) {
    let mut mismatch = |fact: &'static str, index: String, manifest: String| {
        if index != manifest {
            report.findings.push(Finding::MirroredFactMismatch {
                asset: row.asset_id.clone(),
                fact,
                index,
                manifest,
            });
        }
    };

    mismatch(
        "file_id",
        row.asset_id.as_str().to_owned(),
        core.file_id.to_string(),
    );
    mismatch(
        "album_id",
        row.album_id.as_str().to_owned(),
        core.album_id.to_string(),
    );
    mismatch(
        "crypto_suite_id",
        row.crypto_suite_id.to_string(),
        core.crypto_suite_id.to_string(),
    );
    mismatch(
        "protocol_version",
        row.protocol_version.clone(),
        core.protocol_version.clone(),
    );
    mismatch(
        "amk_version",
        row.amk_version.to_string(),
        core.amk_version.0.to_string(),
    );
    // Not the retention deadline: it is counted from the receipt, which the manifest does not hold.
    // The ledger does, and a dry-run rebuild compares the two.

    // The addresses the manifest commits to, against the ones the index points at. Only where
    // the manifest carries them: the presence-by-action rule is core's, and an absent optional
    // is an absent claim rather than a claim of absence.
    if let Some(committed) = &core.metadata_blob_hash {
        mismatch(
            "metadata_blob_hash",
            row.address_for(BlobRole::Metadata)
                .map_or_default(|address| address.as_str().to_owned()),
            committed.to_hex(),
        );
    }
    if core.action.is_create() || core.action == capsule_core::crypto::provenance::Action::Replace {
        // The two actions that carry an original. A `create` whose original has not landed yet
        // is the staged-upload carve-out, and holds nothing to compare.
        if let Some(held) = row.address_for(BlobRole::Original) {
            mismatch(
                "ciphertext_hash",
                held.as_str().to_owned(),
                core.ciphertext_hash.to_hex(),
            );
        }
    }
}

/// A blob a row names is not in the store: put it on record as lost.
async fn record_missing(
    context: &ScrubContext,
    address: &ContentAddress,
) -> Result<(), StoreError> {
    if context.read_only {
        return Ok(());
    }
    let index = context.references.index().as_ref();
    crate::loss::missing(index, context.blobs.as_ref(), address, context.clock.now()).await?;
    Ok(())
}

/// Settle the losses on record: report each still open with its age, clear one whose blob is
/// back, and drop one no asset names any more. Answers the ones still open.
async fn losses_are_open(
    context: &ScrubContext,
    report: &mut ScrubReport,
) -> Result<BTreeSet<ContentAddress>, StoreError> {
    let index = context.references.index();
    let mut open = BTreeSet::new();
    for loss in index.losses().await? {
        if loss.repaired_at.is_some() {
            continue;
        }
        let address = &loss.address;
        if context
            .blobs
            .stat(address)
            .await
            .map_err(blob_failure)?
            .is_some()
        {
            // Every write to an address hashed the bytes first, except an operator's, and the
            // deep pass reads those like any other.
            if !context.read_only {
                crate::loss::repaired(index.as_ref(), address, context.clock.now()).await?;
            }
        } else if index.reference_count(address).await? == 0 {
            if !context.read_only {
                index.forget_loss(address).await?;
                tracing::info!(%address, "no asset names a lost blob any more; its record is dropped");
            }
        } else {
            report.findings.push(Finding::BlobLost {
                address: address.clone(),
                since: loss.found_at,
            });
            open.insert(loss.address);
        }
    }
    Ok(open)
}

/// Checks 2 and 3: every blob is named by something, and under a deep pass its bytes are its
/// address's.
async fn blobs_are_referenced(
    context: &ScrubContext,
    depth: Depth,
    report: &mut ScrubReport,
) -> Result<(), StoreError> {
    let now = context.clock.now();
    let position = match depth {
        Depth::Structural => None,
        Depth::Deep { .. } if context.read_only => None,
        Depth::Deep { .. } => Some(context.positions.read().await?.unwrap_or(DeepPosition {
            after: None,
            round_started: now,
        })),
    };
    // What the store holds, and how much of it this round has read.
    let (mut total, mut read) = (0_u64, 0_u64);
    let mut after = None;
    loop {
        let page = context
            .blobs
            .enumerate(after.as_ref(), 256)
            .await
            .map_err(blob_failure)?;
        for entry in &page.entries {
            // The collector's own question, so the scrub calls an orphan only what a collection
            // would mark.
            if context
                .references
                .keeping(&entry.address, now)
                .await?
                .is_none()
            {
                report.findings.push(Finding::Orphan {
                    address: entry.address.clone(),
                });
            }
            total = total.saturating_add(entry.size);
            if let Some(DeepPosition {
                after: Some(at), ..
            }) = &position
                && entry.address <= *at
            {
                read = read.saturating_add(entry.size);
            }
        }
        for path in &page.debris {
            report.findings.push(Finding::Debris { path: path.clone() });
        }
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    if let (Depth::Deep { budget }, Some(position)) = (depth, position) {
        let due = due(total, now.duration_since(position.round_started)).saturating_sub(read);
        if due > budget {
            tracing::warn!(
                budget,
                due,
                total,
                "the deep pass reads past its budget, to read every blob within 30 days"
            );
        }
        read_again(context, position, budget.max(due), report).await?;
    } else if let Depth::Deep { budget } = depth {
        read_from_the_first(context, budget, report).await?;
    }
    Ok(())
}

/// How much of `total` a round that began `elapsed` ago must have read by the end of this pass.
fn due(total: u64, elapsed: SignedDuration) -> u64 {
    let by_next = elapsed
        .checked_add(PASS_INTERVAL)
        .unwrap_or(SignedDuration::MAX)
        .as_secs()
        .clamp(0, ROUND.as_secs());
    let part = u128::from(total) * u128::from(by_next.unsigned_abs());
    u64::try_from(part / u128::from(ROUND.as_secs().unsigned_abs())).unwrap_or(u64::MAX)
}

/// Check 3: read blobs from their device, from where the last pass stopped, until `slice` bytes
/// are read or every blob has been.
///
/// At least one blob is read however large, so one larger than any budget is not skipped for
/// ever: the pass that would exceed its slice leaves it, and the next one begins with it.
async fn read_again(
    context: &ScrubContext,
    mut position: DeepPosition,
    slice: u64,
    report: &mut ScrubReport,
) -> Result<(), StoreError> {
    let index = context.references.index().as_ref();
    let began_at = position.after.clone();
    let mut wrapped = false;
    let mut blobs = 0_usize;
    'pass: loop {
        let page = context
            .blobs
            .enumerate(position.after.as_ref(), 256)
            .await
            .map_err(blob_failure)?;
        for entry in &page.entries {
            if wrapped && began_at.as_ref().is_some_and(|at| entry.address > *at) {
                break 'pass;
            }
            if blobs > 0 && report.bytes_hashed.saturating_add(entry.size) > slice {
                report.budget_exhausted = true;
                break 'pass;
            }
            let now = context.clock.now();
            let found =
                crate::loss::recheck(index, context.blobs.as_ref(), &entry.address, now).await?;
            if found == Recheck::Absent {
                // It went while the pass ran. The next pass over the rows says whether a row
                // still names it.
                continue;
            }
            report.findings.extend(damage(&entry.address, found));
            blobs += 1;
            report.bytes_hashed = report.bytes_hashed.saturating_add(entry.size);
            position.after = Some(entry.address.clone());
        }
        if page.next.is_none() {
            position = DeepPosition {
                after: None,
                round_started: context.clock.now(),
            };
            tracing::info!("the deep scrub read the last blob; a new round begins");
            // From the first blob to the last: everything was read.
            if wrapped || began_at.is_none() {
                break;
            }
            wrapped = true;
        }
        // A pass that dies loses a page of its progress, not all of it.
        context.positions.save(position.clone()).await?;
    }
    context.positions.save(position).await?;
    tracing::info!(
        blobs,
        bytes = report.bytes_hashed,
        slice,
        "a deep pass finished"
    );
    Ok(())
}

/// Check 3 of a pass that writes nothing: read blobs from the first until `budget` bytes are read
/// or every blob has been.
async fn read_from_the_first(
    context: &ScrubContext,
    budget: u64,
    report: &mut ScrubReport,
) -> Result<(), StoreError> {
    let mut after = None;
    loop {
        let page = context
            .blobs
            .enumerate(after.as_ref(), 256)
            .await
            .map_err(blob_failure)?;
        for entry in &page.entries {
            if report.bytes_hashed.saturating_add(entry.size) > budget {
                report.budget_exhausted = true;
                return Ok(());
            }
            let found = context
                .blobs
                .examine(&entry.address)
                .await
                .map_err(blob_failure)?;
            report.findings.extend(damage(&entry.address, found));
            report.bytes_hashed = report.bytes_hashed.saturating_add(entry.size);
        }
        match page.next {
            Some(next) => after = Some(next),
            None => return Ok(()),
        }
    }
}

/// What a blob's re-hash says is wrong with it, if anything.
fn damage(address: &ContentAddress, found: Recheck) -> Option<Finding> {
    let address = address.clone();
    match found {
        Recheck::Intact { .. } | Recheck::Absent => None,
        Recheck::Corrupt { found, .. } => Some(Finding::ByteMismatch { address, found }),
        Recheck::Unreadable { detail } => Some(Finding::BlobUnreadable { address, detail }),
    }
}

/// Check 6: every owner ledger verifies, and every write it records has its row.
///
/// Reads only each ledger's verified prefix: an entry after a break is untrusted, and reporting
/// its missing row would report a consequence as a cause. A custody entry the index refused is
/// not a row the index owes.
async fn ledger_agrees(context: &ScrubContext, report: &mut ScrubReport) -> Result<(), StoreError> {
    let Some((ledger, keys)) = &context.ledger else {
        return Ok(());
    };
    report.ledger_links_only = !keys.checks_signatures();
    let owners = crate::ledger::owners_to_verify(
        ledger.owners().await.map_err(ledger_failure)?,
        context.references.index().anchored_owners().await?,
    );
    let filed = match &context.receipts {
        Some((receipts, _)) => receipts.owners(false).await?,
        None => Vec::new(),
    };
    // An owner with receipts and no ledger directory has lost the ledger that held them.
    let owners: BTreeSet<OwnerId> = owners.into_iter().chain(filed).collect();
    for owner in owners {
        // The head the index recorded: without it a tail cut at an entry boundary reads as a
        // shorter, valid ledger. Read before the scan, so that an append of a running server
        // between the two is not taken for a cut.
        let anchor = context.references.index().ledger_head(&owner).await?;
        let scan = ledger.scan(&owner).await.map_err(ledger_failure)?;
        let chain = keys.verify(&owner, &scan, anchor);
        let intact = chain.fault.is_none();
        if let Some(fault) = chain.fault {
            report.findings.push(Finding::LedgerBroken {
                owner: owner.clone(),
                verified: chain.verified,
                fault,
            });
        }
        receipts_agree(
            context,
            ledger.as_ref(),
            &owner,
            &scan.entries[..chain.verified],
            intact,
            report,
        )
        .await?;
        let mut seen = BTreeSet::new();
        for record in replay::custody(&scan.entries[..chain.verified]) {
            if record.resolution == Resolution::Refused || !seen.insert(record.asset_id.clone()) {
                continue;
            }
            let asset = AssetId::new(record.asset_id.as_str());
            if context.references.index().read(&asset).await?.is_none() {
                report.findings.push(Finding::LedgerEntryUnindexed {
                    owner: owner.clone(),
                    ledger_seq: record.ledger_seq,
                    asset,
                });
            }
        }
    }
    Ok(())
}

/// Check 9: each receipt filed for `owner` is in its ledger, and the owner's own chain is whole.
///
/// The one check that writes to a ledger: with the attestation key, and into an unbroken ledger, it appends a
/// receipt the ledger lacks. That only adds, and it is what lets the database keep no second copy.
async fn receipts_agree(
    context: &ScrubContext,
    ledger: &dyn OwnerLedger,
    owner: &OwnerId,
    entries: &[crate::ledger::LedgerEntry],
    intact: bool,
    report: &mut ScrubReport,
) -> Result<(), StoreError> {
    let Some((receipts, attestation)) = &context.receipts else {
        return Ok(());
    };
    let found = fill::reconcile(
        &fill::Reconciliation {
            receipts: receipts.as_ref(),
            ledger,
            attestation: attestation.as_ref().filter(|_| intact),
            clock: context.clock.as_ref(),
            settled: context.clock.now() - RECEIPT_SETTLES,
        },
        owner,
        entries,
    )
    .await?;
    report.receipts_ledgered += found.appended;
    report
        .findings
        .extend(found.lost.into_iter().map(|receipt| Finding::ReceiptLost {
            owner: owner.clone(),
            receipt_seq: receipt.seq,
            asset: receipt.asset_id,
        }));
    report
        .findings
        .extend(
            found
                .unledgered
                .into_iter()
                .map(|receipt| Finding::ReceiptUnledgered {
                    owner: owner.clone(),
                    receipt_seq: receipt.seq,
                    asset: receipt.asset_id,
                }),
        );
    report.findings.extend(
        found
            .broken
            .into_iter()
            .map(|at| Finding::ReceiptChainBroken {
                owner: owner.clone(),
                receipt_seq: at,
            }),
    );
    Ok(())
}

/// Check 7: what is held for an operator, and what is staged with nothing behind it.
async fn inventory(context: &ScrubContext, report: &mut ScrubReport) -> Result<(), StoreError> {
    // One whose address was repaired waits for its retention to end, and needs nobody.
    let repaired: BTreeSet<ContentAddress> = context
        .references
        .index()
        .losses()
        .await?
        .into_iter()
        .filter(|loss| loss.repaired_at.is_some())
        .map(|loss| loss.address)
        .collect();
    for held in context.blobs.quarantined().await.map_err(blob_failure)? {
        report.quarantine.blobs += 1;
        report.quarantine.bytes = report.quarantine.bytes.saturating_add(held.size);
        let oldest = report.quarantine.oldest.get_or_insert(held.reason.at);
        *oldest = held.reason.at.min(*oldest);
        if repaired.contains(&held.address) {
            continue;
        }
        report.findings.push(Finding::Quarantined {
            address: held.address,
            code: held.reason.code,
        });
    }

    for upload in context.blobs.staged().await.map_err(blob_failure)? {
        if context.references.uploads().read(&upload).await?.is_none() {
            report.findings.push(Finding::StaleStage { upload });
        }
    }
    Ok(())
}

/// Check 8: every stored pulled quota total equals what the account's holdings derive (#1183).
///
/// One audit call, because the comparison is the ledger's: an adapter that derives the total
/// holds no second copy and answers empty, and one that stores it compares the two in one
/// snapshot. Read-only like every other check; the repair is `rebuild --apply`'s.
async fn quota_agrees(context: &ScrubContext, report: &mut ScrubReport) -> Result<(), StoreError> {
    let Some(quotas) = &context.quotas else {
        return Ok(());
    };
    let drift = quotas.pulled_drift().await?;
    tracing::debug!(
        accounts = drift.len(),
        "audited the stored pulled quota totals"
    );
    report.findings.extend(drift.into_iter().map(
        |PulledDrift {
             user,
             stored,
             derived,
             holdings,
         }| Finding::PulledQuotaDrift {
            user,
            stored,
            derived,
            holdings,
        },
    ));
    Ok(())
}

/// Read and decode the manifest at `address` through the server's one parser
/// ([`crate::ledger::manifest`]). `None` when the store does not hold it.
async fn read_manifest(
    context: &ScrubContext,
    address: &ContentAddress,
) -> Result<
    Option<Result<capsule_core::crypto::provenance::AssetManifest, ManifestFault>>,
    StoreError,
> {
    crate::ledger::manifest::read(context.blobs.as_ref(), address)
        .await
        .map_err(blob_failure)
}

/// Map a ledger failure into the store error the scrub propagates.
fn ledger_failure(error: crate::ledger::LedgerError) -> StoreError {
    StoreError::Unavailable {
        store: "ledger",
        detail: error.to_string(),
    }
}

/// Map a blob-store failure into the store error the scrub propagates.
fn blob_failure(error: crate::blob::BlobError) -> StoreError {
    StoreError::Unavailable {
        store: "blobs",
        detail: error.to_string(),
    }
}

#[cfg(test)]
mod tests;

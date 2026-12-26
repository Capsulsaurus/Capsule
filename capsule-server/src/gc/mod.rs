//! Reference-counted garbage collection and the retention purge.
//!
//! Two workers, and a rule they both obey: **a bug here must bias toward keeping bytes.**
//! Every asymmetry below follows from that, and none of them is a matter of taste.
//!
//! # Reference counting is a query, never a counter
//!
//! A blob is collectable when *no asset row references it*, and that is asked of
//! [`AssetIndex::reference_count`] each time rather
//! than tracked in a number somebody has to remember to decrement. A counter is a second copy
//! of a derivable fact, and the failure mode of a counter that drifts low is deleting a live
//! blob — which is the one outcome this module exists to prevent.
//!
//! A **live share link** is the other kind of reference (#653). Its sealed metadata record has no
//! asset row, so the index answers zero for it, and [`crate::share::ShareStore::holds_record`] is
//! asked instead. Nothing else a link names is kept by it, and neither is a record that an asset
//! once referenced: a link keeps no purged bytes (#1372). A link that is revoked or past its expiry
//! holds nothing, so its record falls back to the ordinary mark-then-sweep.
//!
//! A **pulled album's metadata blob** is the third (#1141). The egress pull worker writes each
//! pulled page's metadata blobs into the same blob store and records each job's claim on them
//! (`federation_pulled_metadata_blobs`), and neither the index nor a share link names them. A
//! collector given the claims ([`References::with_held_blobs`]) asks [`HeldBlobs::holds`]
//! for a blob nothing else references, and treats a held blob as live: never marked, never
//! swept, and unmarked if a mark is found on it. The puller puts a blob before its claim
//! commits, so the sweep itself goes through [`HeldBlobs::sweep_unless_held`], which asks again
//! and removes under a per-address exclusion no such commit can be inside of: the removal lands
//! wholly before the commit's put, which then stores the bytes again, or wholly after its
//! claim is visible, which keeps them. A claim that cannot be read fails the pass, so
//! "could not ask" is never read as "unreferenced". A job forgotten (its `federation_pulled_albums`
//! row deleted, cascading to its claims) holds nothing, and its blobs fall back to the ordinary
//! mark-then-sweep.
//!
//! A **guest's drop** waiting for review and an **upload session** that has not ended are the last
//! two (#1366): the bytes of the first wait for a person, and those of the second may be committed
//! and about to be indexed. [`References`] asks all five, for this module and for the scrub.
//!
//! # A write takes the mark away first
//!
//! A write that is about to name an address takes its mark away before it places or looks at the
//! blob ([`ClaimedBlobs`]), and a sweep holds the mark from its last look at the references to the
//! end of the removal ([`CollectionStore::sweep`]). So a sweep is wholly before the write, which
//! then finds nothing there and stores the bytes again, or it does not happen (#1367).
//!
//! A **tombstoned** asset still holds its references. Deleting is not purging: the bytes stay
//! until the retention window the user signed into the delete manifest has passed, which is
//! what makes trash recoverable.
//!
//! # Two phases, and what the grace window is actually for
//!
//! Reaching zero references **marks** a blob; it is swept only after a grace window *and* only
//! after zero is re-confirmed. The window is not politeness — it is what makes the
//! finalization-crash orphan collectable without racing a legitimate late reference. A blob
//! renamed into the store whose index write never landed looks exactly like a blob whose last
//! reference just went away, and the difference only becomes visible by waiting.
//!
//! A reference reappearing during the window **cancels** the mark. That is the retry case: an
//! in-flight finalization or a concurrent merge re-references a blob mid-window, and the mark
//! has to go rather than merely be re-evaluated at sweep time.
//!
//! # A mismatch is never resolved by deletion
//!
//! The two directions are asymmetric because only one risks data loss:
//!
//! - a blob with **no referencing row** is an orphan, and the sweep above reclaims it;
//! - a committed row referencing a blob **missing from the store** is a loud integrity error —
//!   reported, logged, and left alone. Deleting the row would erase the only record that the
//!   asset should exist, which is the data-loss class the integrity principle forbids.
//!
//! # Nothing is collected while an owner ledger does not verify
//!
//! After a database loss the rows come back from the owner ledgers, and a rebuild stops an owner at
//! the first entry that does not verify. The blobs of the rows after it are then unreferenced and
//! healthy, which a reference count cannot tell from an orphan. So a pass first verifies every
//! ledger ([`CollectionContext::with_ledger`]), and while one does not verify it marks and sweeps
//! nothing, in either mode, and names the owner in [`CollectionReport::withheld`]. The whole pass
//! is withheld and not one owner's blobs, because a blob nothing references names no owner. A host
//! that holds no attestation key cannot say that a signed ledger verifies, so it collects nothing
//! either. The housekeeping below still runs.
//!
//! # The retention window is the client's, its start the server's
//!
//! How long a deleted asset is kept is signed into the `delete` manifest. The index counts it
//! from when the server received the delete ([`crate::index::retention`]) and keeps the end on the
//! asset row, and the purge worker reads that rather than a local policy. A tombstone
//! whose row carries **no** retention is never purged: absent is not "immediately", and reading
//! it that way would purge exactly the assets whose delete manifest the server failed to
//! project a field out of.
//!
//! # The marks are durable, because a sweep is a later pass
//!
//! A mark has to outlive the process that wrote it: the sweep happens on a pass after the grace
//! window, and a collector run once per process over a volatile store could only ever mark.
//! [`postgres::PostgresCollection`] is the durable adapter and [`memory::InMemoryCollection`]
//! the deterministic one; [`conformance`] is the suite both pass.
//!
//! # Dry run is the default posture, not a debugging aid
//!
//! Both workers take a [`Mode`], and a [`Mode::DryRun`] pass reports precisely what a real one
//! would do without touching anything. A sweep that looks wrong should be inspectable before it
//! runs, and an operator who cannot preview a destructive batch will eventually run one blind.
//!
//! # The pass also runs the expiring-state housekeeping (#519, ADR-0015)
//!
//! Expired state rows — sessions, upload sessions, ceremonies, counter windows — are invisible
//! to every read the moment they expire, but they occupy the database until something deletes
//! them. `serve` sweeps them on a tick; a collection pass is the server's periodic
//! housekeeping too, so an **applied** pass also runs that sweep and then walks the evictable
//! upload sessions through [`UploadSessionStore::least_recently_progressed`] — see
//! [`ProgressSweep`]. A dry run skips both, because they remove rows, and a dry run removes
//! nothing.
//!
//! # The pass also sweeps expired account activity (#1112)
//!
//! The account activity log deletes an account's expired events when that account records
//! again, so an account that stopped recording keeps them until something sweeps the table
//! (design/activity-log.md, Retention). A collection pass carrying the activity store
//! ([`CollectionContext::with_activity_sweep`]) ends by deleting every event recorded before
//! [`crate::activity::horizon`] of its own clock, in batches of [`ACTIVITY_SWEEP_BATCH`] so no
//! statement holds locks on more rows than that. A dry run counts them instead and deletes
//! nothing; both report the number as [`CollectionReport::expired_activity`]. The sweep reads
//! no blob and no asset row, and deletes nothing but activity events past retention.
//!
//! # A purge is ledgered before it is applied (#767)
//!
//! The owner ledger is never rewritten, so a retention purge appends a purge entry to the
//! asset owner's ledger **before** the index drops the references: a `lifecycle` entry with
//! action [`PURGE_ACTION`], the asset id, and no manifest hash, because the purge is
//! server-initiated under the `retention_until` the user signed into the delete. An asset whose
//! entry cannot be appended is not purged on this pass and is reported as
//! [`PurgeReport::unrecorded`]: a purge the ledger does not hold is a deletion a rebuild from
//! the blob root would never learn of. So an applied purge needs the attestation key that signs
//! the ledger ([`CollectionContext::with_attestation`]); a collector given none refuses to apply
//! one, and a dry run, which writes nothing, needs none.
//!
//! Once the index answers that the purge committed, the worker appends a second `lifecycle`
//! entry, action [`PURGED_ACTION`], for the same asset, naming the purge entry's ledger position
//! (#811). Rebuild empties a tombstone only for a purge so confirmed. An entry whose index call answers that the row is no longer
//! purgeable (restored, re-deleted under a later floor, or gone) is never confirmed, so a
//! rebuild keeps the references the live row kept even when the restore reached the ledger
//! *after* the purge entry but the index *before* the purge. The confirmation is best-effort:
//! a lost one keeps references to blobs this collector may since have swept, which a rebuild
//! reports as dangling or purged rather than losing, the bias the module asks for.
//!
//! # A purge checks its clock first (#1739)
//!
//! Retention ends by the wall clock, and nothing brings back what a clock that jumped forward
//! purged. So a pass compares how far the wall clock moved since the last one with how far the
//! host's time since boot did, and does not run when they disagree: see [`purge_clock`].

use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};

use crate::activity::ActivityStore;
use crate::attestation::AttestationContext;
use crate::blob::{BlobStore, ContentAddress};
use crate::index::{AssetIndex, AssetRow, PurgeOutcome, purge_refusal};
pub use crate::ledger::rebuild::{PURGE as PURGE_ACTION, PURGED as PURGED_ACTION};
use crate::ledger::replay::LedgerKeys;
use crate::ledger::{ChainFault, LedgerEvent, OwnerLedger};
use crate::store::{AssetId, OwnerId, StoreError, StoreFuture, UploadSessionStore};

/// How long a blob must sit at zero references before it is swept.
///
/// Long enough for an in-flight finalization retry to re-reference it, and short enough that an
/// orphan is not held forever. The design's range is 24–72 hours.
pub const DEFAULT_GRACE_WINDOW: SignedDuration = SignedDuration::from_hours(24);

/// The most expired activity events one sweep statement deletes.
///
/// The sweep deletes in batches of this size until a batch comes back short, so a backlog of any
/// size never holds row locks on more than this many events at once, and an append to the same
/// table waits on at most one batch.
pub const ACTIVITY_SWEEP_BATCH: usize = 1_000;

/// Whether a pass may change anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Report what would happen. Nothing is marked, unmarked, swept or purged.
    DryRun,
    /// Carry it out.
    Apply,
}

impl Mode {
    /// Whether this pass writes.
    fn applies(self) -> bool {
        self == Self::Apply
    }
}

/// What one collection pass found.
///
/// Every field is a list rather than a count, because the traceability principle asks for a log
/// naming the blob, and a count tells an operator that something happened without telling them
/// what to look at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CollectionReport {
    /// Blobs that reached zero references in this pass and were marked.
    pub marked: Vec<ContentAddress>,
    /// Blobs whose mark was cancelled because a reference reappeared.
    pub unmarked: Vec<ContentAddress>,
    /// Blobs swept: marked, past the window, and still at zero when re-checked.
    pub swept: Vec<ContentAddress>,
    /// Blobs marked and past the window whose reference count was **not** zero at sweep time.
    ///
    /// Reported separately from [`Self::unmarked`] because it is the case the re-confirmation
    /// exists to catch: a reference that appeared between the mark and the sweep.
    pub reprieved: Vec<ContentAddress>,
    /// Addresses an asset row references that the store does not hold.
    ///
    /// Never deleted, never marked, never counted as collectable. Surfaced for an operator.
    pub dangling: Vec<ContentAddress>,
    /// Bytes credited back by the sweep, per account.
    ///
    /// Reported rather than merely done, because "the trash emptied and my usage did not move"
    /// is exactly the complaint this exists to answer, and an operator needs to be able to say
    /// what the pass gave back and to whom.
    pub credited: Vec<(crate::store::UserId, u64)>,
    /// Account activity events past retention: deleted by an applied pass, counted by a dry run.
    ///
    /// A count rather than a list: the events are the owners' records, and their ids name
    /// nothing an operator acts on. Zero when the collector carries no activity store.
    pub expired_activity: u64,
    /// Quarantined blobs deleted, or that a dry run would delete, because their addresses were
    /// repaired [`quarantine::KEEP_REPAIRED`] ago ([`quarantine`]).
    pub released: Vec<ContentAddress>,
    /// The owner ledgers that do not verify here. While there is one, no blob is marked or swept.
    pub withheld: Vec<Withheld>,
    /// The breaks an operator accepted that a ledger still has. They withhold nothing.
    pub accepted: Vec<Withheld>,
}

/// An operator's acceptance that one owner's ledger verifies no further than its first
/// [`verified`](Self::verified) entries, and that no copy of it does.
///
/// It names the position, so it does not cover a later break: a ledger that then verifies less,
/// or more, withholds the collection again until somebody has looked at it. Written `OWNER@N`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedBreak {
    /// The owner.
    pub owner: OwnerId,
    /// How many entries, from the first, verify.
    pub verified: usize,
}

impl std::fmt::Display for AcceptedBreak {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.owner, self.verified)
    }
}

impl std::str::FromStr for AcceptedBreak {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let malformed = || format!("{text:?} is not OWNER@N, as the collection report writes it");
        let (owner, verified) = text.rsplit_once('@').ok_or_else(malformed)?;
        if owner.is_empty() {
            return Err(malformed());
        }
        Ok(Self {
            owner: OwnerId::new(owner),
            verified: verified.parse().map_err(|_| malformed())?,
        })
    }
}

/// An owner ledger that keeps a pass from collecting anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Withheld {
    /// The owner.
    pub owner: OwnerId,
    /// How many entries, from the first, verify.
    pub verified: usize,
    /// Why the ledger does not verify.
    pub reason: WithheldReason,
}

impl Withheld {
    /// What an operator passes to accept this break, or `None` when it has a repair: a cut or
    /// rewritten ledger is re-anchored by `rebuild`, an entry this build does not know is read by a
    /// newer one, and a missing key is supplied.
    pub fn acceptance(&self) -> Option<AcceptedBreak> {
        match &self.reason {
            WithheldReason::Unchecked
            | WithheldReason::Broken(
                ChainFault::BehindAnchor { .. }
                | ChainFault::AnchorMismatch { .. }
                | ChainFault::Unrecognised { .. },
            ) => None,
            WithheldReason::Broken(_) => Some(AcceptedBreak {
                owner: self.owner.clone(),
                verified: self.verified,
            }),
        }
    }
}

/// Why an owner ledger does not verify on this host.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WithheldReason {
    /// The chain breaks.
    #[error(transparent)]
    Broken(#[from] ChainFault),
    /// The ledger is signed, and this host holds no attestation key to check it with.
    #[error("it is signed, and this host holds no attestation key (ATTESTATION_KEY_SEED)")]
    Unchecked,
}

/// What one purge pass found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PurgeReport {
    /// Assets whose retention window has passed and whose blob references were dropped.
    pub purged: Vec<AssetId>,
    /// Tombstoned assets still inside their retention window.
    ///
    /// Reported so a dry run shows what is *waiting*, which is what an operator asking "why has
    /// this not gone yet" wants to see.
    pub retained: Vec<AssetId>,
    /// Listed tombstones the purge re-check found were no longer tombstones — restored since
    /// the listing — or no longer existed. Nothing was dropped for them.
    ///
    /// Reported rather than only logged, so the report accounts for every row the pass listed:
    /// a listed asset that is in none of the four lists would be one the pass lost track of.
    pub skipped: Vec<AssetId>,
    /// Purgeable assets whose purge entry the owner ledger could not take. Nothing was dropped
    /// for them; the next pass tries again.
    ///
    /// Reported rather than only logged, because a pass that purged nothing for this reason is
    /// a ledger fault an operator has to act on, not a quiet one.
    pub unrecorded: Vec<AssetId>,
}

/// What [`CollectionStore::sweep`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Swept {
    /// The blob is gone.
    Removed,
    /// Something keeps the blob, so its mark was taken away.
    Kept,
    /// The address carries no mark that old: a write claimed it.
    Unmarked,
}

/// Where the collectable marks live.
///
/// A port of its own rather than a field on the blob store, because the mark is the collector's
/// bookkeeping and nothing else writes it — and because putting it on the store would oblige
/// every backend, including a filesystem, to persist a fact that belongs beside the index.
pub trait CollectionStore: std::fmt::Debug + Send + Sync {
    /// Record that `address` reached zero references at `at`. `false` if it was already marked.
    fn mark(&self, address: &ContentAddress, at: Timestamp) -> crate::store::StoreFuture<'_, bool>;

    /// Cancel `address`'s mark. `false` if it was not marked.
    fn unmark<'a>(&'a self, address: &'a ContentAddress) -> crate::store::StoreFuture<'a, bool>;

    /// Remove `address` if its mark is at or before `marked_by` and `keep` still answers `false`.
    ///
    /// The mark is held from before `keep` is asked until `removal` is done, so
    /// [`Self::unmark`] waits for the whole of it, and an address unmarked before this began is
    /// not removed (#1367). The mark goes in every case but an error, which leaves it.
    fn sweep<'a>(
        &'a self,
        address: &'a ContentAddress,
        marked_by: Timestamp,
        keep: StoreFuture<'a, bool>,
        removal: StoreFuture<'a, ()>,
    ) -> StoreFuture<'a, Swept>;

    /// When `address` was marked, if it is.
    ///
    /// Read by the serving path and by storage verification, which is why it is a lookup rather
    /// than only a listing: a blob mid-collection is not retrievable, and both of those have to
    /// be able to say so about one address.
    fn marked_since<'a>(
        &'a self,
        address: &'a ContentAddress,
    ) -> crate::store::StoreFuture<'a, Option<Timestamp>>;

    /// Every marked address, with when it was marked, in address order.
    fn marks(&self) -> crate::store::StoreFuture<'_, Vec<(ContentAddress, Timestamp)>>;
}

/// The upload-progress view's sweep, as an applied collection pass runs it.
///
/// A port of one method rather than the whole [`UploadSessionStore`], because one method is all
/// the collector asks of it — and so a test can assert *that* the pass swept, and when, without
/// standing up an upload-session store to infer it from.
pub trait ProgressSweep: std::fmt::Debug + Send + Sync {
    /// Walk the whole view as of `now`, dropping every member whose session is gone or no
    /// longer evictable, and answer how many evictable sessions remain in it.
    fn sweep_progress(&self, now: Timestamp) -> StoreFuture<'_, usize>;
}

/// Every upload-session store sweeps through its own pressure listing.
///
/// [`UploadSessionStore::least_recently_progressed`] heals each member it walks over, and it
/// walks until it has found `limit` live candidates — so an unbounded limit at a horizon of `now`
/// visits every member that has progressed at all, which is the whole view. The candidates it
/// answers are counted and dropped: this is housekeeping, not eviction.
impl ProgressSweep for Arc<dyn UploadSessionStore> {
    fn sweep_progress(&self, now: Timestamp) -> StoreFuture<'_, usize> {
        Box::pin(async move { Ok(self.least_recently_progressed(now, usize::MAX).await?.len()) })
    }
}

/// The claims pulled albums hold on metadata blobs no asset row names (#1141).
///
/// A reference port of one question rather than the whole pulled-album store, because one
/// question is all the collector and the scrub ask of it, and so a test can make it fail.
/// An implementation only ever *adds* references: answering `true` keeps a blob, and nothing a
/// caller does with the answer deletes anything.
pub trait HeldBlobs: std::fmt::Debug + Send + Sync {
    /// Whether any pulled album holds the blob at `address`.
    ///
    /// # Errors
    ///
    /// A store failure, which the collector treats as fatal to the pass: a claim it could not
    /// read is not a claim it may assume absent.
    fn holds<'a>(&'a self, address: &'a ContentAddress) -> StoreFuture<'a, bool>;

    /// Ask [`Self::holds`] again and, only if nothing holds `address`, run `sweep`, excluding
    /// every commit that would claim `address` from the question until `sweep` has finished.
    /// Answers whether the blob was held, in which case `sweep` never ran.
    ///
    /// The exclusion is what makes the sweep safe against a commit in flight: a puller writes a
    /// metadata blob into the blob store *before* its claim commits, so without it a collector
    /// could read "not held" between that put and that commit and remove bytes the commit is
    /// about to name. Held for one address and one sweep, never across a pass.
    ///
    /// # Errors
    ///
    /// A store failure asking, which leaves `sweep` unrun, or the failure `sweep` returned.
    fn sweep_unless_held<'a>(
        &'a self,
        address: &'a ContentAddress,
        sweep: StoreFuture<'a, ()>,
    ) -> StoreFuture<'a, bool>;
}

/// The collector's collaborators.
#[derive(Debug, Clone)]
pub struct CollectionContext {
    references: References,
    blobs: Arc<dyn BlobStore>,
    marks: Arc<dyn CollectionStore>,
    quotas: Arc<dyn crate::quota::QuotaStore>,
    clock: Arc<dyn crate::store::Clock>,
    grace_window: SignedDuration,
    /// Set by [`Self::with_progress_sweep`]; `None` runs no sweep.
    progress: Option<Arc<dyn ProgressSweep>>,
    /// Set by [`Self::with_attestation`]; `None` refuses an applied purge.
    attestation: Option<AttestationContext>,
    /// Set by [`Self::with_purge_clock`]; `None` refuses an applied purge.
    purge_clock: Option<PurgeClock>,
    /// Set by [`Self::acknowledging`]: the last purge an operator says the clock was changed after.
    acknowledged_purge: Option<Timestamp>,
    /// Set by [`Self::with_activity_sweep`]; `None` sweeps no activity events.
    activity: Option<Arc<dyn ActivityStore>>,
    /// Set by [`Self::with_ledger`]; `None` collects without asking the ledgers.
    ledger: Option<(Arc<dyn OwnerLedger>, LedgerKeys)>,
    /// Set by [`Self::accepting`]: the breaks an operator accepted.
    accepted: Vec<AcceptedBreak>,
}

impl CollectionContext {
    /// Assembles the collector.
    pub fn new(
        references: References,
        blobs: Arc<dyn BlobStore>,
        marks: Arc<dyn CollectionStore>,
        quotas: Arc<dyn crate::quota::QuotaStore>,
        clock: Arc<dyn crate::store::Clock>,
        grace_window: SignedDuration,
    ) -> Self {
        Self {
            references,
            blobs,
            marks,
            quotas,
            clock,
            grace_window,
            progress: None,
            attestation: None,
            purge_clock: None,
            acknowledged_purge: None,
            activity: None,
            ledger: None,
            accepted: Vec::new(),
        }
    }

    /// The same collector, ledgering every purge it applies through `attestation` (#767).
    ///
    /// A builder rather than a constructor argument, because only an applied purge signs
    /// anything: `gc` and a dry-run purge run on a host that holds no attestation key, and
    /// requiring one for them would be a reason to keep the key on a maintenance host.
    #[must_use]
    pub fn with_attestation(mut self, attestation: AttestationContext) -> Self {
        self.attestation = Some(attestation);
        self
    }

    /// The same collector, checking the clock of every purge with `purge_clock` (#1739).
    #[must_use]
    pub fn with_purge_clock(mut self, purge_clock: PurgeClock) -> Self {
        self.purge_clock = Some(purge_clock);
        self
    }

    /// The same collector, purging although the clock was changed since the purge at `last`.
    ///
    /// Any other instant than that of the last purge acknowledges nothing.
    #[must_use]
    pub fn acknowledging(mut self, last: Option<Timestamp>) -> Self {
        self.acknowledged_purge = last;
        self
    }

    /// The same collector, ending every applied pass with `sweep` over the upload-progress view.
    ///
    /// A builder rather than a constructor argument, because the sweep is housekeeping the pass
    /// carries for another store, not a collaborator the collection itself depends on.
    #[must_use]
    pub fn with_progress_sweep(mut self, sweep: Arc<dyn ProgressSweep>) -> Self {
        self.progress = Some(sweep);
        self
    }

    /// The same collector, ending every pass with a sweep of `activity`'s expired events: deleted
    /// by an applied pass, counted by a dry run (#1112).
    ///
    /// A builder for the reason [`Self::with_progress_sweep`] is: the sweep is housekeeping the
    /// pass carries for another store.
    #[must_use]
    pub fn with_activity_sweep(mut self, activity: Arc<dyn ActivityStore>) -> Self {
        self.activity = Some(activity);
        self
    }

    /// The same collector, collecting nothing while a ledger in `ledger` does not verify under
    /// `keys`.
    #[must_use]
    pub fn with_ledger(mut self, ledger: Arc<dyn OwnerLedger>, keys: LedgerKeys) -> Self {
        self.ledger = Some((ledger, keys));
        self
    }

    /// The same collector, collecting in spite of the ledger breaks in `accepted`.
    ///
    /// Every other ledger still has to verify, and so does an accepted one up to its accepted
    /// position.
    #[must_use]
    pub fn accepting(mut self, accepted: Vec<AcceptedBreak>) -> Self {
        self.accepted = accepted;
        self
    }

    /// The index that says what is referenced.
    pub fn index(&self) -> &dyn AssetIndex {
        self.references.index().as_ref()
    }

    /// Where the collectable marks live.
    pub fn marks(&self) -> &dyn CollectionStore {
        self.marks.as_ref()
    }
}

/// Run one collection pass over every blob in the store.
///
/// # Errors
///
/// Propagates the first store failure. A pass that fails part-way has applied whatever it did
/// before the failure, which is safe in both directions: a mark is reversible and a sweep only
/// ever removed a blob that was confirmed unreferenced twice. The upload-progress sweep runs
/// after every blob is decided, so a session store that cannot answer fails the pass without
/// having stopped the collection short. A ledger that cannot be read fails the pass before any
/// blob is decided; one that does not verify is no failure, and withholds the collection.
#[tracing::instrument(skip(context), fields(mode = ?mode))]
pub async fn collect(
    context: &CollectionContext,
    mode: Mode,
) -> Result<CollectionReport, StoreError> {
    let now = context.clock.now();
    let (accepted, withheld) =
        unverified_ledgers(context)
            .await?
            .into_iter()
            .partition(|held: &Withheld| {
                held.acceptance()
                    .is_some_and(|breaks| context.accepted.contains(&breaks))
            });
    let mut report = CollectionReport {
        withheld,
        accepted,
        ..CollectionReport::default()
    };
    for held in &report.accepted {
        tracing::warn!(
            owner = %held.owner,
            verified = held.verified,
            reason = %held.reason,
            "collecting past an owner ledger break an operator accepted"
        );
    }
    if report.withheld.is_empty() {
        visit_every(context, now, mode, &mut report).await?;
    } else {
        tracing::error!(
            ledgers = report.withheld.len(),
            "an owner ledger does not verify, so no blob is marked or swept"
        );
    }

    sweep_progress(context, now, mode).await?;
    report.expired_activity = sweep_activity(context, now, mode).await?;
    report.released = quarantine::release_repaired(context, now, mode).await?;

    tracing::info!(
        marked = report.marked.len(),
        unmarked = report.unmarked.len(),
        swept = report.swept.len(),
        reprieved = report.reprieved.len(),
        dangling = report.dangling.len(),
        withheld = report.withheld.len(),
        accepted = report.accepted.len(),
        expired_activity = report.expired_activity,
        released = report.released.len(),
        "a collection pass finished"
    );
    Ok(report)
}

/// Every owner ledger that does not verify on this host, in owner order.
pub(crate) async fn unverified_ledgers(
    context: &CollectionContext,
) -> Result<Vec<Withheld>, StoreError> {
    let Some((ledger, keys)) = &context.ledger else {
        return Ok(Vec::new());
    };
    let unreadable = |error: crate::ledger::LedgerError| StoreError::Unavailable {
        store: "ledger",
        detail: error.to_string(),
    };
    let index = context.references.index();
    let owners = crate::ledger::owners_to_verify(
        ledger.owners().await.map_err(unreadable)?,
        index.anchored_owners().await?,
    );
    let mut withheld = Vec::new();
    for owner in owners {
        // The anchor first. It follows its entry, so a scan that starts after it was read holds
        // the entry it names, whatever a running server appends meanwhile.
        let anchor = index.ledger_head(&owner).await?;
        let scan = ledger.scan(&owner).await.map_err(unreadable)?;
        let chain = keys.verify(&owner, &scan, anchor);
        let reason = match chain.fault {
            // An append that was interrupted, and acknowledged to nobody: the anchor says that
            // nothing before the tear is missing. The owner's very first append has no anchor
            // yet, and nothing before it.
            Some(ChainFault::TornTail { entries })
                if anchor.map_or(entries == 0, |anchor| {
                    chain.head.is_some_and(|head| head.seq >= anchor.seq)
                }) =>
            {
                None
            }
            Some(fault) => Some(WithheldReason::Broken(fault)),
            None if chain.signed > 0 && !keys.checks_signatures() => {
                Some(WithheldReason::Unchecked)
            }
            None => None,
        };
        if let Some(reason) = reason {
            tracing::error!(%owner, verified = chain.verified, %reason, "an owner ledger does not verify");
            withheld.push(Withheld {
                owner,
                verified: chain.verified,
                reason,
            });
        }
    }
    Ok(withheld)
}

/// Decide every blob the store holds.
async fn visit_every(
    context: &CollectionContext,
    now: Timestamp,
    mode: Mode,
    report: &mut CollectionReport,
) -> Result<(), StoreError> {
    // Every blob the store holds, page by page, so an incident-sized store does not have to fit
    // in memory. The address order is the port's contract, so a pass interrupted by a restart
    // resumes where the walk left off.
    let mut after = None;
    loop {
        let page = context
            .blobs
            .enumerate(after.as_ref(), 256)
            .await
            .map_err(|error| StoreError::Unavailable {
                store: "blobs",
                detail: error.to_string(),
            })?;
        for entry in &page.entries {
            visit(context, &entry.address, now, mode, report).await?;
        }
        for debris in &page.debris {
            tracing::warn!(%debris, "the blob store holds something that is not a blob");
        }
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    Ok(())
}

/// Run the upload-progress sweep, if this collector carries one and the pass applies.
async fn sweep_progress(
    context: &CollectionContext,
    now: Timestamp,
    mode: Mode,
) -> Result<(), StoreError> {
    let Some(progress) = &context.progress else {
        return Ok(());
    };
    if !mode.applies() {
        tracing::debug!("a dry run leaves the upload-progress view unswept");
        return Ok(());
    }
    let evictable = progress.sweep_progress(now).await?;
    tracing::info!(evictable, "swept the upload-progress view");
    Ok(())
}

/// Sweep the activity log's expired events, if this collector carries the store: delete them
/// in batches on an applied pass, count them on a dry run. Answers how many.
///
/// The instant is [`crate::activity::horizon`] of the pass's clock, the same one every read
/// hides events before, so the sweep deletes only what no read could return.
async fn sweep_activity(
    context: &CollectionContext,
    now: Timestamp,
    mode: Mode,
) -> Result<u64, StoreError> {
    let Some(activity) = &context.activity else {
        return Ok(0);
    };
    let before = crate::activity::horizon(now);
    if !mode.applies() {
        let expired = activity.count_expired(before).await?;
        tracing::info!(expired, %before, "a dry run counted the expired activity events");
        return Ok(expired);
    }
    let mut deleted = 0_u64;
    let mut batches = 0_u64;
    loop {
        let batch = activity
            .delete_expired(before, ACTIVITY_SWEEP_BATCH)
            .await?;
        deleted = deleted.saturating_add(batch);
        batches += 1;
        tracing::debug!(batch, deleted, "deleted a batch of expired activity events");
        if batch < u64::try_from(ACTIVITY_SWEEP_BATCH).unwrap_or(u64::MAX) {
            break;
        }
    }
    tracing::info!(deleted, batches, %before, "swept the expired activity events");
    Ok(deleted)
}

/// Whether a pulled album holds `address`, when this collector counts their claims.
pub(crate) async fn held_by(
    held: Option<&Arc<dyn HeldBlobs>>,
    address: &ContentAddress,
) -> Result<bool, StoreError> {
    let Some(held) = held else {
        return Ok(false);
    };
    let holds = held.holds(address).await.inspect_err(|error| {
        tracing::error!(
            %address,
            %error,
            "the pulled-album claims could not be read; the pass stops rather than treat the \
             blob as unreferenced"
        );
    })?;
    tracing::trace!(%address, holds, "asked the pulled-album claims");
    Ok(holds)
}

/// Decide one blob.
async fn visit(
    context: &CollectionContext,
    address: &ContentAddress,
    now: Timestamp,
    mode: Mode,
    report: &mut CollectionReport,
) -> Result<(), StoreError> {
    // An error here fails the pass: a reference that could not be read is never assumed absent.
    let kept = context.references.keeping(address, now).await?;
    let marked_since = context.marks.marked_since(address).await?;

    if let Some(reference) = kept {
        // Live. If it was marked, a reference reappeared during the window and the mark goes.
        if marked_since.is_some() {
            tracing::info!(%address, ?reference, "a mark was cancelled: a reference reappeared");
            if mode.applies() {
                context.marks.unmark(address).await?;
            }
            report.unmarked.push(address.clone());
        }
        return Ok(());
    }

    let Some(since) = marked_since else {
        tracing::info!(%address, "a blob reached zero references and was marked");
        if mode.applies() {
            context.marks.mark(address, now).await?;
        }
        report.marked.push(address.clone());
        return Ok(());
    };

    if now.duration_since(since) <= context.grace_window {
        // Marked and still inside the window. Nothing to do and nothing to report: a blob
        // waiting out its grace is the normal case, not an event.
        return Ok(());
    }

    // Past the window at zero references.
    if mode.applies() {
        match sweep(context, address, since, now).await? {
            Swept::Removed => {
                tracing::info!(%address, marked_since = %since, "swept an unreferenced blob");
            }
            Swept::Kept => {
                tracing::info!(%address, "a mark was cancelled: a reference appeared as the blob was swept");
                report.unmarked.push(address.clone());
                return Ok(());
            }
            Swept::Unmarked => {
                tracing::info!(%address, "a write claimed the blob before it was swept");
                report.unmarked.push(address.clone());
                return Ok(());
            }
        }
        // The credit belongs **here**, to the sweep, and after the removal.
        //
        // After, because crediting bytes that are still on disk would let a failed sweep refund
        // storage the server is still paying for. And to the sweep rather than to the purge,
        // because a purge drops one asset's references while the blob may still have others —
        // two assets sharing a thumbnail, one deleted — so a refund there would give back bytes
        // held for the surviving holder.
        //
        // The ledger names the account, because the collector cannot: attribution is global by
        // content address, so this blob may be charged to somebody with no remaining connection
        // to the asset whose deletion exposed it.
        if let Some((user, size)) = context.quotas.release_attribution(address).await? {
            report.credited.push((user, size));
        }
    }
    report.swept.push(address.clone());
    Ok(())
}
/// Remove `address`, marked at `since`, unless something names it after all.
///
/// The references are asked once more while the mark is held, which keeps out every write of this
/// server ([`ClaimedBlobs`]). A pulled album's commit has an exclusion of its own (#1141), because
/// it commits its claim in the transaction that puts the blob, so its claim is asked last, inside
/// that one.
async fn sweep(
    context: &CollectionContext,
    address: &ContentAddress,
    since: Timestamp,
    now: Timestamp,
) -> Result<Swept, StoreError> {
    let keep: StoreFuture<'_, bool> =
        Box::pin(async move { Ok(context.references.keeping(address, now).await?.is_some()) });
    let pulled = std::sync::atomic::AtomicBool::new(false);
    let claimed = &pulled;
    let removal: StoreFuture<'_, ()> = Box::pin(async move {
        let remove: StoreFuture<'_, ()> = Box::pin(async move {
            context
                .blobs
                .remove(address)
                .await
                .map(drop)
                .map_err(|error| StoreError::Unavailable {
                    store: "blobs",
                    detail: error.to_string(),
                })
        });
        match context.references.pulled() {
            Some(held) => {
                let held = held.sweep_unless_held(address, remove).await?;
                claimed.store(held, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
            None => remove.await,
        }
    });
    let swept = context.marks.sweep(address, since, keep, removal).await?;
    Ok(if pulled.load(std::sync::atomic::Ordering::SeqCst) {
        Swept::Kept
    } else {
        swept
    })
}

/// Report every address an asset references that the store does not hold.
///
/// Separate from [`collect`] because it walks the *index* rather than the store, and because it
/// never changes anything: a dangling reference is an integrity error for an operator, and the
/// one thing that must not happen to it is a repair that deletes the row.
///
/// # Errors
///
/// Propagates the first store failure.
#[tracing::instrument(skip(context))]
pub async fn dangling(
    context: &CollectionContext,
    addresses: &[ContentAddress],
) -> Result<Vec<ContentAddress>, StoreError> {
    let mut found = Vec::new();
    for address in addresses {
        let held = context
            .blobs
            .stat(address)
            .await
            .map_err(|error| StoreError::Unavailable {
                store: "blobs",
                detail: error.to_string(),
            })?
            .is_some();
        if held {
            continue;
        }
        if context.references.index().reference_count(address).await? > 0 {
            tracing::error!(
                %address,
                "a committed row references a blob the store does not hold: integrity error"
            );
            found.push(address.clone());
        }
    }
    Ok(found)
}

/// Run one retention-purge pass.
///
/// Drops the blob references of every tombstoned asset whose signed `retention_until` has
/// passed. The tombstone itself stays: a client that has not synced since the delete still has
/// to learn about it, and removing the row would make the deletion invisible rather than final.
///
/// Each purge is appended to the owner's ledger before the index applies it; see the module
/// docs.
///
/// # Errors
///
/// Propagates the first store failure, and refuses an applied pass on a collector given no
/// [attestation context](CollectionContext::with_attestation) or no
/// [purge clock](CollectionContext::with_purge_clock) before it lists anything. A pass whose clock
/// jumped since the last one, applied or not, is [`PurgeError::ClockJumped`] and purges nothing. A
/// ledger append that fails is not an error: that asset is skipped and reported as
/// [`PurgeReport::unrecorded`].
#[tracing::instrument(skip(context), fields(mode = ?mode))]
pub async fn purge_expired(
    context: &CollectionContext,
    mode: Mode,
    limit: usize,
) -> Result<PurgeReport, PurgeError> {
    let attestation = match (&context.attestation, mode.applies()) {
        (Some(attestation), _) => Some(attestation),
        (None, false) => None,
        (None, true) => {
            tracing::error!(
                "an applied retention purge has no attestation key to ledger its purges with"
            );
            return Err(StoreError::Unavailable {
                store: "ledger",
                detail: "an applied retention purge is signed into the owner ledger, and this \
                         host holds no attestation key (ATTESTATION_KEY_SEED)"
                    .to_owned(),
            }
            .into());
        }
    };
    let now = context.clock.now();
    match &context.purge_clock {
        Some(clock) => {
            clock.admit(now, context.acknowledged_purge, mode).await?;
        }
        None if mode.applies() => {
            tracing::error!("an applied retention purge has nothing to check its clock with");
            return Err(StoreError::Unavailable {
                store: "purge clock",
                detail: "an applied retention purge checks its clock against the last one, and \
                         this collector was given nothing to check it with"
                    .to_owned(),
            }
            .into());
        }
        None => tracing::debug!("a dry run without a purge clock does not check its clock"),
    }
    let mut report = PurgeReport::default();

    for row in context.references.index().tombstoned(limit).await? {
        // The same rule the index re-checks under the row lock. A tombstone with no signed
        // retention is never purged: absent is not "immediately", and reading it that way would
        // purge exactly the assets whose delete manifest the server failed to project a field
        // out of.
        if let Some(refusal) = purge_refusal(&row, now) {
            tracing::debug!(
                asset = %row.asset_id,
                retention_until = ?row.retention_until,
                ?refusal,
                "a listed row is not purgeable yet"
            );
            if refusal == PurgeOutcome::Retained {
                report.retained.push(row.asset_id);
            } else {
                report.skipped.push(row.asset_id);
            }
            continue;
        }
        // A moderation hold does **not** stop the purge, and that is a decision rather than an
        // omission. The retention window is *signed by the user's own delete
        // manifest*, so honoring it is honoring a deletion the user asked for; a server that
        // kept the bytes anyway would be retaining data against an explicit request, which is
        // the promise this whole path exists to keep. The competing reading — that a legal hold
        // is a preservation obligation and must outlast a delete — is a legal question about
        // what a hold obliges an operator to do, not an engineering one, and guessing it in
        // either direction here would be worse than recording that it is open.
        if !mode.applies() {
            tracing::info!(
                asset = %row.asset_id,
                retention_until = ?row.retention_until,
                blobs = row.blobs.len(),
                "a dry run would purge a tombstoned asset's blob references"
            );
            report.purged.push(row.asset_id);
            continue;
        }
        // `None` is refused above for an applied pass; were it reached, it reads as an append
        // that failed, which keeps the bytes.
        let recorded = match attestation {
            Some(attestation) => ledger_purge(attestation, &row, None, now).await,
            None => None,
        };
        let Some(purge_seq) = recorded else {
            report.unrecorded.push(row.asset_id);
            continue;
        };
        // The listing is a snapshot; the index re-checks state and retention under the row
        // lock, because a restore that committed since the listing must keep its bytes. So the
        // purge is logged once the re-check has answered, not before: a line saying "purging"
        // for an asset the re-check then kept would be a false record of a deletion.
        match context.references.index().purge(&row.asset_id, now).await? {
            PurgeOutcome::Purged(_) => {
                tracing::info!(
                    asset = %row.asset_id,
                    retention_until = ?row.retention_until,
                    blobs = row.blobs.len(),
                    "purged a tombstoned asset's blob references"
                );
                // The confirmation rebuild applies the purge on (#811). Losing it is logged
                // and not counted against the pass: the purge stands, and a rebuild that never
                // sees it keeps references rather than dropping them. It names the purge entry
                // it confirms, so a concurrent pass's refused purge of the same asset is never
                // the one confirmed.
                if let Some(attestation) = attestation {
                    ledger_purge(attestation, &row, Some(purge_seq), now).await;
                }
                report.purged.push(row.asset_id);
            }
            PurgeOutcome::Retained => {
                tracing::info!(asset = %row.asset_id, "a tombstone was re-deleted under a later retention floor since it was listed");
                report.retained.push(row.asset_id);
            }
            PurgeOutcome::NotTombstoned => {
                tracing::info!(asset = %row.asset_id, "an asset was restored after it was listed for purge; its bytes are kept");
                report.skipped.push(row.asset_id);
            }
            PurgeOutcome::Unknown => {
                tracing::warn!(asset = %row.asset_id, "a listed tombstone has no row by the time it is purged");
                report.skipped.push(row.asset_id);
            }
        }
    }

    tracing::info!(
        purged = report.purged.len(),
        retained = report.retained.len(),
        skipped = report.skipped.len(),
        unrecorded = report.unrecorded.len(),
        "a retention purge pass finished"
    );
    Ok(report)
}

/// Append one of `row`'s purge entries to its owner's ledger and return its ledger position, or
/// `None` when the ledger could not take it. With `confirms: None` it is the [`PURGE_ACTION`]
/// entry, appended before the index is touched; a failure leaves the asset unpurged for this
/// pass. With `confirms: Some(seq)` it is the [`PURGED_ACTION`] entry confirming the purge
/// entry at `seq`, appended once the index answered that the purge committed.
///
/// Neither carries a manifest hash: the purge is authorised by the retention window the delete
/// manifest signed, and it mints no sequence number. The confirmation carries the
/// purge entry's ledger position in `sync_seq` (see [`crate::ledger::rebuild::PURGED`]). If the
/// index answers that the row is no longer purgeable, no confirmation follows, and rebuild
/// keeps the asset's references.
async fn ledger_purge(
    attestation: &AttestationContext,
    row: &AssetRow,
    confirms: Option<u64>,
    now: Timestamp,
) -> Option<u64> {
    let action = if confirms.is_some() {
        PURGED_ACTION
    } else {
        PURGE_ACTION
    };
    let event = LedgerEvent::Lifecycle {
        terms: None,
        asset_id: row.asset_id.as_str().to_owned(),
        action: action.to_owned(),
        manifest_hash: None,
        sync_seq: confirms,
        album_seq: None,
    };
    match attestation
        .append_to_ledger(&row.owner_id, event, now)
        .await
    {
        Ok(entry) => {
            tracing::debug!(
                asset = %row.asset_id,
                owner = %row.owner_id,
                action,
                ledger_seq = entry.core.seq,
                confirms,
                "ledgered a retention purge entry"
            );
            Some(entry.core.seq)
        }
        Err(error) if confirms.is_none() => {
            tracing::error!(
                %error,
                asset = %row.asset_id,
                owner = %row.owner_id,
                "the owner ledger could not record a retention purge; the asset keeps its \
                 references until a later pass"
            );
            None
        }
        Err(error) => {
            tracing::error!(
                %error,
                asset = %row.asset_id,
                owner = %row.owner_id,
                confirms,
                "the owner ledger could not confirm an applied retention purge; a rebuild will \
                 keep the asset's references and report any blob GC sweeps as dangling"
            );
            None
        }
    }
}

pub mod claimed;
pub mod conformance;
pub mod memory;
pub mod postgres;
pub mod purge_clock;
pub mod quarantine;
pub mod references;

pub use self::claimed::ClaimedBlobs;
pub use self::postgres::PostgresCollection;
pub use self::purge_clock::{PurgeClock, PurgeError};
pub use self::references::{Reference, References};

#[cfg(test)]
mod tests;

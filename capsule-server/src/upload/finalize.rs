//! Finalization — the one place a staged upload becomes a blob.
//!
//! # The order is the contract
//!
//! [Transfer — Upload: Finalization and
//! Integrity](../../../capsule-docs/src/content/docs/design/transfer/upload.md) fixes
//! the order, and this module is those steps in that order:
//!
//! 1. **Claim.** [`claim_finalize`](crate::store::UploadSessionStore::claim_finalize) is a
//!    compare-and-set into
//!    `WaitingForProcessing`, so two racing finalizers cannot both proceed.
//! 2. **Recompute the hash** over the staged bytes and compare it to the declared one.
//! 3. **Re-run the envelope battery**, against the clock and the authority *now* — a device
//!    revoked or an album closed since creation does not slip through. A provenance blob or a
//!    derivative manifest is then admitted only as a manifest its signer signed, under the key the uploader's published
//!    directory holds for that device ([`super::signer`]): the uploader need not be the signer
//!    ([delegation]), so the signature, not the uploader, decides. A blob and the manifest that
//!    names it also agree on the blob's header (`super::header`).
//! 4. **Commit** the stage onto its content address, atomically.
//! 5. **Ledger the custody**: a [`LedgerEvent::Custody`] entry is appended to the owner's
//!    ledger and fsynced, after the blob commit and before anything is indexed.
//! 6. **Record and receipt**, in one transaction that first decides step 3's authority again
//!    under the locks its writers take ([`crate::index::authority`]): the blob is recorded against its asset — where
//!    the asset's next sequence number is minted when the change is one a client can observe
//!    — and the custody receipt, the server's signed admission of what it accepted, is signed
//!    and logged with it.
//! 7. **Ledger the index write**: a [`LedgerEvent::Indexed`] entry carries the sequence number
//!    and the receipt step 6 minted — or, when the index refused the write, a
//!    [`LedgerEvent::Refused`] entry resolves the custody entry so a rebuild does not replay it.
//! 8. **Complete**, or fail the session and drop the staged bytes.
//!
//! # Why the ledger brackets the index
//!
//! The owner ledger is what makes the index rebuildable ([`crate::ledger`]), so the order is
//! the one that never leaves a row without an entry: a ledger append that fails fails the
//! finalization before the index is touched, and a crash between step 5 and step 6 leaves an
//! entry without a row, which rebuild replays. Step 7 cannot come first — the sequence number
//! and the receipt do not exist until step 6 commits — and its failure fails nothing: the row
//! already has its custody entry, the client already has custody, and a rebuild treats a
//! missing step 7 as a sequence it cannot prove. It is logged loudly instead.
//!
//! # Why the receipt is written by the index
//!
//! The contract (invariant 33) is that the index rows and the receipt commit together: never an
//! indexed blob without a receipt, never a receipt without custody. Two calls to two ports can
//! only be ordered, and either order leaves a crash window with one of those states in it. So
//! finalization hands the receipt draft and the attestation key to
//! [`AssetIndex::record_blob_with_receipt`](crate::index::AssetIndex::record_blob_with_receipt)
//! (or [`apply_op_with_receipt`](crate::index::AssetIndex::apply_op_with_receipt) for a
//! `replace`), and the index appends the receipt inside the critical section that writes its
//! rows. A failure anywhere in step 6 leaves neither. See [`crate::attestation`].
//!
//! # Why an index failure fails the whole finalization
//!
//! Step 6 comes after the bytes are committed, so a failure there leaves a blob at its content
//! address that no asset references. That is the *safe* half of the trade and the reason the
//! order is this way round: an unreferenced blob is what refcount GC exists to collect, while
//! an asset row claiming a blob the store does not hold is a dangling reference the feed would
//! serve. So an index that cannot answer marks the session `FailedProcessing` and the client
//! retries — the commit is idempotent, because an identical ciphertext is one object.
//!
//! Completing the session *without* recording would be the worst of the three: the client would
//! be told its upload succeeded, and the asset would never become visible to anything.
//!
//! # Losing the claim is not an error
//!
//! [`FinalizeClaim`] has three answers and this module keeps all three. A caller that loses
//! the race has *not* failed: another finalizer holds the session and is driving it to a
//! terminal state, and the losing caller's own work — its chunk — was accepted. So
//! [`Outcome::AlreadyClaimed`] is a success shape, not a rejection, and the route answers the
//! chunk that triggered it with the same `204` it would have answered anyway. The client
//! learns the terminal outcome from `HEAD` or the session list, which carry a failure's `error.*`
//! code ([`FinalizeFailure::code`]) once it has one. The Salvo server returned
//! `409 finalize_in_progress` here, which told a client its own accepted chunk had failed.
//!
//! # A claim is driven to a terminal state whatever happens to its request
//!
//! That answer is only true if a claim always has a finalizer behind it, and two things can
//! take the finalizer away. Both are closed here rather than left to the 24-hour lifetime cap,
//! because a claimed session is exempt from eviction and refuses every chunk and cancellation:
//! nothing else would ever move it.
//!
//! - **The request goes away.** A client that disconnects drops the request's future, and a
//!   finalization running *inside* that future stops at whatever `await` it had reached — after
//!   the commit and before the index write, typically, which strands the bytes as an orphan and
//!   the session claimed. So no request runs finalization inline, and none waits for it:
//!   [`start`] takes the claim and runs steps 2–8 in a task of their own, and the request answers
//!   `waiting_for_processing` the moment it holds the claim. A request's answer therefore never
//!   depends on the blob's size, and a reverse proxy's read timeout cannot turn a slow re-hash
//!   into a `504` the client replays. The chunk's append and the claim it leads to still run as
//!   one task the route awaits, because a request dropped between an append that completed the
//!   session and the claim would leave a full session nobody finishes.
//! - **The process goes away.** The claim lives in the session store and outlives the process
//!   that took it. [`recover`] drives every claim listed by
//!   [`claimed`](crate::store::UploadSessionStore::claimed) before the listener accepts a
//!   request — so every such claim belongs to a process that is gone — through the same steps.
//!
//! A process can also die *before* the claim: between recording the completing chunk and
//! claiming. The session is then full and unclaimed
//! ([`is_full_and_unclaimed`](crate::store::UploadSessionRecord::is_full_and_unclaimed)), and
//! nothing depends on the client replaying a chunk to finish it. Every request that meets such a
//! session finalizes it as the completing chunk would have — a replay of any of its chunks, the
//! client's duplicate `create`, and its `HEAD`, each through [`start`] — and the next boot
//! finalizes every one left ([`full_unclaimed`], [`finish_unclaimed`]). Each goes through the same
//! claim, so any two of them racing finalize once.
//!
//! A re-driven claim may find its stage already committed: the finalizer died between step 4
//! and step 8. The committed blob is then re-hashed in place of the stage and step 4 is
//! skipped; every later step is idempotent — the custody entry pairs with whichever index write
//! lands (ledger replay), and the index answers a blob it already holds as held rather than
//! twice. A stage and a blob that are both absent stay the inconsistency they were.
//!
//! A finalization can also end in a **running** process without its terminal write, because the
//! session store would not take it. A claimed session never expires
//! ([`expiry_after`](crate::store::upload::expiry_after)), so it waits, and [`super::upkeep`]
//! drives it again through the same [`recover`] until the store answers.
//!
//! There is no claim lease. A lease would let a second finalizer take over a claim whose holder
//! is merely slow, and the slow holder's own terminal write — `FailedProcessing` on a refusal —
//! would then race the taker's `Completed` with nothing to order them. Recovery at boot needs no
//! lease because one process serves a blob root and holds its lock
//! ([`crate::blob::RootLock`]), and the snapshot is taken before that process has claimed
//! anything.
//!
//! # Nothing here produces manifest bytes
//!
//! Finalization stores what the client sent and nothing else. It does not re-serialize the
//! envelope projection into CBOR, does not hash such a re-serialization into an attestation,
//! and does not synthesize a manifest for a feed. The signed manifest is a `provenance` blob
//! that travelled this same path and is held verbatim at its content address.
//!
//! [delegation]: https://github.com/Capsulsaurus/Capsule/blob/master/capsule-docs/src/content/docs/design/peering.md#delegation

use capsule_core::crypto::encryption::HEADER_LEN;
use capsule_core::crypto::hash::{Hash32, Sha256Hasher};
use capsule_core::crypto::receipts::CustodyReceipt;
use capsule_i18n::error_codes;
use tracing::Instrument as _;

use super::envelope::{GateContext, GateReject, ManifestEnvelope, check_finalize};
use super::{AlbumWriteAccess, UploadContext};
use crate::attestation::{AttestationContext, ReceiptDraft};
use crate::blob::{BlobError, ContentAddress, Placement};
use crate::index::authority::{AuthorityFault, WritePrecondition};
use crate::index::{BlobOutcome, BlobRecord, Custody, FeedPosition, NamedBlobs, Receipted};
use crate::ledger::LedgerEvent;
use crate::store::{
    FinalizeClaim, OwnerId, StoreError, UploadId, UploadSessionRecord, UploadSessionStatus,
};

/// How many bytes of the stage are read and hashed at a time.
///
/// 1 MiB: large enough that a gigabyte blob is a thousand round trips through the port rather
/// than a quarter of a million, and small enough that the hash update between two `await`s is
/// a couple of milliseconds of CPU rather than a stalled reactor. The design doc's
/// "hashing runs on a blocking thread pool" describes a synchronous whole-file read; a
/// windowed hash over an async port is the same guarantee — the reactor is never held for the
/// length of a file — expressed in the shape the port has.
const HASH_WINDOW_BYTES: usize = 1024 * 1024;

/// What finalization did.
#[derive(Debug)]
pub enum Outcome {
    /// This caller won the claim and the blob is now at its content address.
    Committed {
        /// Whether the bytes were written or the address was already occupied (deduplication).
        placement: Placement,
        /// The session as it was claimed, for the caller's log line and visibility derivation.
        record: Box<UploadSessionRecord>,
    },
    /// Another caller holds the claim, or the session already reached a terminal state.
    ///
    /// A normal race. See the module docs.
    AlreadyClaimed,
    /// The session was gone by the time the claim was attempted.
    NotFound,
}

/// Why finalization refused, after winning the claim.
///
/// Every variant leaves the session `FailedProcessing` and the staged bytes dropped, which is
/// what makes the state machine's `WaitingForProcessing → FailedProcessing` edge total: a
/// claimed session is always driven to a terminal state.
#[derive(Debug, thiserror::Error)]
pub enum FinalizeFailure {
    /// Invariant 14: the recomputed ciphertext hash is not the declared one.
    #[error("the stored bytes hash to {actual}, not to the declared {expected}")]
    ContentHashMismatch {
        /// What the session declared at creation.
        expected: String,
        /// What the bytes actually hash to.
        actual: String,
    },

    /// Invariant 15: the envelope no longer passes the battery it passed at creation.
    #[error("the manifest envelope did not survive re-validation: {0:?}")]
    EnvelopeRejected(GateReject),

    /// The staged file's length is not the session's received-byte count, or the stage is gone.
    ///
    /// The server's own inconsistency, never the client's fault.
    #[error("the staged upload is {on_disk:?} bytes where the session recorded {expected}")]
    StorageInconsistent {
        /// The session's received-byte count.
        expected: u64,
        /// The stage's length, or `None` when there is no stage at all.
        on_disk: Option<u64>,
    },

    /// A `replace` names a blob the store does not hold yet.
    ///
    /// Transient and the client's to fix: the manifest is the member that applies a replace, so
    /// it is the member that lands last. Retrying the manifest once the rest of the bundle has
    /// committed succeeds.
    #[error("the replace names a {field} blob the store does not hold")]
    ReplaceIncomplete {
        /// Which member is missing.
        field: &'static str,
    },

    /// A `replace` was refused by the index.
    ///
    /// Invariant 17's stale chain, invariant 18's epoch regression, or an asset that is no
    /// longer there. One variant because the client's action is the same for all three — re-read
    /// the asset and rebase — and because distinguishing them tells a caller about state it may
    /// not be entitled to.
    #[error("the replace was refused: {reason}")]
    ReplaceRefused {
        /// What the index decided, for the log line and the English detail.
        reason: &'static str,
    },

    /// The manifest names a second file under an epoch and nonce prefix its asset has already used
    /// (`upload::nonce`). The client's action is its own: seal again under a fresh prefix.
    #[error("the asset has already used this key epoch and nonce prefix for another file")]
    NonceReused,

    /// The bytes could not be made durable: a flush failed, now or earlier in this process.
    #[error("the upload could not be stored durably: {0}")]
    StorageFailed(String),

    /// The blob store has no room to commit the upload. Nothing was committed.
    #[error("there is no space left to store the upload")]
    StorageFull,

    /// A collaborator could not answer.
    #[error("finalization could not be completed: {0}")]
    Unavailable(String),
}

impl FinalizeFailure {
    /// The stable `error.*` code this failure is reported under.
    ///
    /// Recorded on the session when finalization fails it, and read back by `HEAD`
    /// (`X-Capsule-Upload-Error`) and the session list: no request waits on finalization, so
    /// this code is the only way a client learns why its upload was refused.
    pub fn code(&self) -> &'static str {
        match self {
            Self::ContentHashMismatch { .. } => error_codes::UPLOAD_CONTENT_HASH_MISMATCH,
            Self::EnvelopeRejected(_) => error_codes::UPLOAD_ENVELOPE_REJECTED,
            Self::StorageInconsistent { .. } => error_codes::UPLOAD_STORAGE_INCONSISTENT,
            Self::ReplaceIncomplete { .. } => error_codes::UPLOAD_REPLACE_INCOMPLETE,
            Self::ReplaceRefused { .. } => error_codes::UPLOAD_STALE_REVIVAL,
            Self::NonceReused => error_codes::UPLOAD_NONCE_REUSED,
            Self::StorageFailed(_) => error_codes::UPLOAD_STORAGE_FAILED,
            Self::StorageFull => error_codes::UPLOAD_STORAGE_FULL,
            Self::Unavailable(_) => error_codes::UPLOAD_UNAVAILABLE,
        }
    }
}

/// What [`start`] did: whether this caller took the claim and set finalization running.
#[derive(Debug)]
pub enum Started {
    /// This caller won the claim, and finalization is running detached from it.
    ///
    /// The handle is the detached task's, for a caller that wants the outcome — a test, or a
    /// caller with nothing to answer. A request never awaits it: dropping the handle leaves the
    /// task running to `Completed` or `FailedProcessing`.
    Claimed(tokio::task::JoinHandle<Result<Placement, FinalizeFailure>>),
    /// Another caller holds the claim, or the session already reached a terminal state.
    AlreadyClaimed,
    /// The session was gone by the time the claim was attempted.
    NotFound,
}

/// Take the finalize claim for `upload` and run the rest of finalization detached.
///
/// What every request that meets a full session does — the completing chunk, a replay of a full
/// session's chunk, a duplicate `create`, a `HEAD`: the claim is one compare-and-set, so the
/// request answers `waiting_for_processing` as soon as it holds it, and the re-hash, commit, ledger
/// and index steps run in a task of their own. A request's answer therefore never depends on the
/// blob's size (transfer upload design doc, Hostile Clients: no request waits on finalization),
/// and a client that disconnects stops nothing. The client reads the outcome from `HEAD`.
///
/// # Errors
///
/// [`FinalizeFailure::Unavailable`] when the session store could not answer the claim. Nothing
/// was claimed, so the session is still full and unclaimed for the next request to finish.
#[tracing::instrument(skip(context, attestation), fields(upload = %upload))]
pub async fn start(
    context: &UploadContext,
    attestation: &AttestationContext,
    upload: &UploadId,
) -> Result<Started, FinalizeFailure> {
    let driving = super::driving::register(upload);
    let record = match context
        .sessions()
        .claim_finalize(upload)
        .await
        .map_err(unavailable("claim finalization"))?
    {
        FinalizeClaim::Won(record) => record,
        FinalizeClaim::AlreadyClaimed => {
            tracing::info!(%upload, "finalization was already claimed; this caller stands down");
            return Ok(Started::AlreadyClaimed);
        }
        FinalizeClaim::NotFound => {
            tracing::info!(%upload, "finalization found no session to claim");
            return Ok(Started::NotFound);
        }
    };
    tracing::info!(
        %upload,
        size = record.total_size,
        "claimed finalization; running it detached from the request"
    );
    let (context, attestation) = (context.clone(), attestation.clone());
    let task = tokio::spawn(
        async move {
            let _driving = driving;
            let started = std::time::Instant::now();
            let outcome = drive(&context, &attestation, &record).await;
            tracing::info!(
                upload = %record.upload_id,
                elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                completed = outcome.is_ok(),
                "detached finalization reached a terminal state"
            );
            outcome
        }
        .instrument(tracing::Span::current()),
    );
    Ok(Started::Claimed(task))
}

/// Run finalization for `upload`.
///
/// Total over its inputs: every path either commits, hands back one of the two non-winning
/// outcomes, or leaves the session terminal and returns why.
#[tracing::instrument(skip(context), fields(upload = %upload))]
pub async fn finalize(
    context: &UploadContext,
    attestation: &crate::attestation::AttestationContext,
    upload: &UploadId,
) -> Result<Outcome, FinalizeFailure> {
    let _driving = super::driving::register(upload);
    // 1. Claim. Only a `Pending` or `Uploading` session transitions, so the winner is unique
    //    and the loser is told so rather than racing it.
    let record = match context
        .sessions()
        .claim_finalize(upload)
        .await
        .map_err(unavailable("claim finalization"))?
    {
        FinalizeClaim::Won(record) => record,
        FinalizeClaim::AlreadyClaimed => {
            tracing::info!(%upload, "finalization was already claimed; this caller stands down");
            return Ok(Outcome::AlreadyClaimed);
        }
        FinalizeClaim::NotFound => {
            tracing::info!(%upload, "finalization found no session to claim");
            return Ok(Outcome::NotFound);
        }
    };

    let placement = drive(context, attestation, &record).await?;
    Ok(Outcome::Committed { placement, record })
}

/// What [`recover`] did with the claims a dead process left behind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recovery {
    /// The sessions recovery drove to `Completed`.
    pub completed: Vec<UploadId>,
    /// The sessions recovery drove to `FailedProcessing`, or could not finish driving.
    pub failed: Vec<UploadId>,
}

/// Drive every session in `stranded` whose finalizer is gone to a terminal state.
///
/// `stranded` is what [`claimed`](crate::store::UploadSessionStore::claimed) listed: at boot,
/// where the process that claimed them died, and in every [`super::upkeep`] pass, where a
/// finalizer of this process may have ended without its terminal write. One a finalizer of this
/// process is still driving is left to it ([`super::driving`]). Each other is driven through the same
/// steps a live claim runs, so one whose blob that process had already committed resumes at the
/// custody ledger rather than being failed for a missing stage (see the module docs).
///
/// A guest drop's claim in `stranded` is skipped: it is a deposit's, and
/// [`crate::drop::deposit::recover`] drives it.
///
/// Sequential, one claim at a time: recovery runs beside a listener that is already serving,
/// and a boot after a crash is exactly when the stores are least able to absorb a burst.
#[tracing::instrument(skip_all, fields(stranded = stranded.len()))]
pub async fn recover(
    context: &UploadContext,
    attestation: &AttestationContext,
    stranded: Vec<UploadSessionRecord>,
) -> Recovery {
    let mut recovery = Recovery::default();
    for record in stranded {
        let upload = record.upload_id.clone();
        if record.is_guest_drop() {
            // A drop's claim is the deposit's, and the drop surface recovers it: finalizing it
            // here would fail it on its absent envelope and drop the guest's bytes.
            tracing::debug!(%upload, "a stranded drop deposit is not an album finalization");
            continue;
        }
        let _driving = match take_over_stranded(context.sessions(), &upload).await {
            Ok(Some(driving)) => driving,
            Ok(None) => continue,
            Err(error) => {
                tracing::error!(%error, %upload, "could not read a stranded claim again; it is left claimed");
                recovery.failed.push(upload);
                continue;
            }
        };
        tracing::info!(
            %upload,
            asset_id = %record.asset_id,
            "re-driving a finalization claim whose finalizer is gone"
        );
        match drive(context, attestation, &record).await {
            Ok(_) => recovery.completed.push(upload),
            Err(failure) => {
                tracing::warn!(%upload, %failure, "a recovered finalization did not complete");
                recovery.failed.push(upload);
            }
        }
    }
    tracing::info!(
        completed = recovery.completed.len(),
        failed = recovery.failed.len(),
        "recovered the finalization claims a previous process left"
    );
    recovery
}

/// Register as the finisher of `upload`, a session listed as claimed, unless this process already
/// has one or the session has since left its claim.
pub(crate) async fn take_over_stranded(
    sessions: &dyn crate::store::UploadSessionStore,
    upload: &UploadId,
) -> Result<Option<super::driving::Driving>, StoreError> {
    let Some(driving) = super::driving::take_over(upload) else {
        tracing::trace!(%upload, "a claimed session's finisher is still running");
        return Ok(None);
    };
    let claimed = sessions
        .read(upload)
        .await?
        .is_some_and(|record| record.status == UploadSessionStatus::WaitingForProcessing);
    Ok(claimed.then_some(driving))
}

/// Every live session that holds every declared byte and whose finish nobody has claimed —
/// album uploads and guest drops alike, oldest progress first.
///
/// What a process that died between recording a completing chunk and claiming its finish leaves
/// behind. Read at boot, beside [`claimed`](crate::store::UploadSessionStore::claimed): the
/// claimable sessions are exactly the ones
/// [`least_recently_progressed`](crate::store::UploadSessionStore::least_recently_progressed)
/// ranks, so this lists all of them — every progress instant is before the end of time — and
/// keeps the full ones. A session that expires or is discarded between the listing and its read
/// is skipped.
#[tracing::instrument(skip_all)]
pub async fn full_unclaimed(
    sessions: &dyn crate::store::UploadSessionStore,
) -> Result<Vec<UploadSessionRecord>, StoreError> {
    let candidates = sessions
        .least_recently_progressed(jiff::Timestamp::MAX, usize::MAX)
        .await?;
    let mut full = Vec::new();
    for upload in &candidates {
        if let Some(record) = sessions.read(upload).await?
            && record.is_full_and_unclaimed()
        {
            full.push(record);
        }
    }
    tracing::debug!(
        claimable = candidates.len(),
        full = full.len(),
        "listed the full sessions nobody has claimed"
    );
    Ok(full)
}

/// Finalize every album session in `full` — sessions [`full_unclaimed`] listed, whose
/// completing chunk was recorded by a process that died before claiming.
///
/// Each goes through [`finalize`], claim first, so a client's replay, duplicate `create` or
/// `HEAD` that reaches one of them first finalizes it and this caller stands down. A guest drop
/// in `full` is skipped: [`crate::drop::deposit::finish_unclaimed`] deposits it. Sequential, for
/// the reason [`recover`] is.
#[tracing::instrument(skip_all, fields(full = full.len()))]
pub async fn finish_unclaimed(
    context: &UploadContext,
    attestation: &AttestationContext,
    full: Vec<UploadSessionRecord>,
) -> Recovery {
    let mut recovery = Recovery::default();
    for record in full.into_iter().filter(|record| !record.is_guest_drop()) {
        let upload = record.upload_id;
        tracing::info!(
            %upload,
            asset_id = %record.asset_id,
            "finalizing a full session whose completing request never claimed it"
        );
        match finalize(context, attestation, &upload).await {
            Ok(Outcome::Committed { .. }) => recovery.completed.push(upload),
            Ok(outcome @ (Outcome::AlreadyClaimed | Outcome::NotFound)) => {
                tracing::debug!(%upload, ?outcome, "somebody else finished the full session");
            }
            Err(failure) => {
                tracing::warn!(%upload, %failure, "a full, unclaimed session did not finalize");
                recovery.failed.push(upload);
            }
        }
    }
    tracing::info!(
        completed = recovery.completed.len(),
        failed = recovery.failed.len(),
        "finalized the full sessions a previous process left unclaimed"
    );
    recovery
}

/// Steps 2–8 for a session whose claim this caller holds: run them, then leave the session
/// terminal either way.
async fn drive(
    context: &UploadContext,
    attestation: &AttestationContext,
    record: &UploadSessionRecord,
) -> Result<Placement, FinalizeFailure> {
    let upload = &record.upload_id;
    match run_claimed(context, attestation, upload, record).await {
        Ok((placement, minted)) => {
            complete(context, record).await?;
            if let Ok(address) = ContentAddress::parse(&record.expected_hash) {
                super::hand_off::member_held(
                    context,
                    &record.upload_user_id,
                    &record.asset_id,
                    &address,
                )
                .await;
            }
            tracing::info!(
                %upload,
                asset_id = %record.asset_id,
                blob_role = record.blob_role.as_str(),
                placement = ?placement,
                completes_index_tier = super::visibility::completes_index_tier(record.blob_role),
                sync_seq = minted,
                "upload finalized"
            );
            Ok(placement)
        }
        Err(failure) => {
            // A claimed session is never left claimed: the bytes go and the status is terminal,
            // so the receipt a resuming client reads says "failed" rather than "in progress
            // forever".
            fail(context, upload, failure.code()).await;
            tracing::warn!(%upload, code = failure.code(), %failure, "finalization refused the upload");
            Err(failure)
        }
    }
}

/// Where the bytes a claimed session finalizes are read from.
#[derive(Debug, Clone, Copy)]
enum Source<'a> {
    /// The session's own stage: the ordinary case.
    Stage(&'a UploadId),
    /// The blob at the session's content address: the stage was already committed by a
    /// finalizer that was lost before the session reached a terminal state.
    Committed(&'a ContentAddress),
}

/// Find the bytes a claimed session finalizes: its stage, or — when a lost finalizer already
/// committed it — the blob at its address.
///
/// The stage is the truth the session's counter caches, so a stage of the wrong length is a
/// server-side inconsistency and never a reason to commit. An absent stage is the same unless the
/// address already holds exactly the declared number of bytes; whether they are the declared
/// bytes is step 2's question, asked of them as it would be of the stage.
async fn locate<'a>(
    context: &UploadContext,
    upload: &'a UploadId,
    record: &UploadSessionRecord,
    address: &'a ContentAddress,
) -> Result<Source<'a>, FinalizeFailure> {
    let staged = context
        .blobs()
        .staged_len(upload)
        .await
        .map_err(blob_unavailable("measure the staged upload"))?;
    match staged {
        Some(length) if length == record.total_size => return Ok(Source::Stage(upload)),
        Some(length) => {
            return Err(FinalizeFailure::StorageInconsistent {
                expected: record.total_size,
                on_disk: Some(length),
            });
        }
        None => {}
    }
    let committed = context
        .blobs()
        .claim(address)
        .await
        .map_err(not_durable("claim the session's content address"))?;
    match committed {
        Some(stat) if stat.size == record.total_size => {
            tracing::info!(
                %upload,
                %address,
                "the stage was committed before its finalizer was lost; resuming after the commit"
            );
            Ok(Source::Committed(address))
        }
        _ => Err(FinalizeFailure::StorageInconsistent {
            expected: record.total_size,
            on_disk: None,
        }),
    }
}

/// Steps 2–7, for a session this caller has claimed.
async fn run_claimed(
    context: &UploadContext,
    attestation: &crate::attestation::AttestationContext,
    upload: &UploadId,
    record: &UploadSessionRecord,
) -> Result<(Placement, Option<u64>), FinalizeFailure> {
    let address = ContentAddress::parse(&record.expected_hash).map_err(|error| {
        // Unreachable while invariant 3 gates creation: a session's hash is 64 lowercase hex
        // characters or the session was never opened. Kept because "unreachable while an
        // earlier check holds" is exactly the assumption worth a cheap guard.
        FinalizeFailure::Unavailable(format!("the session's hash is not an address: {error}"))
    })?;
    let source = locate(context, upload, record, &address).await?;

    // 2. Invariant 14.
    let digest = recompute_hash(
        context,
        source,
        record.total_size,
        keeps_manifest_bytes(record),
    )
    .await?;
    if digest.address != record.expected_hash {
        return Err(FinalizeFailure::ContentHashMismatch {
            expected: record.expected_hash.clone(),
            actual: digest.address,
        });
    }

    // 3. Invariant 15, against the album, the directory and the clock as they are now.
    let (envelope, mut authority) = revalidate(context, record).await?;

    // 3a. A provenance blob is the signed manifest: admitted only under its signer's key.
    //     What it names is carried to step 6, where the blobs it names are compared with it. A
    //     derivative manifest is held to its own signer, whom step 6 judges again.
    let named = match record.blob_role {
        crate::store::BlobRole::Provenance => {
            Some(verify_signer(context, record, &envelope, digest.kept.as_deref()).await?)
        }
        crate::store::BlobRole::DerivativeManifest => {
            authority.device =
                verify_derivative_signer(context, record, &envelope, digest.kept.as_deref())
                    .await?;
            None
        }
        _ => {
            verify_header(context, record, &envelope, &address, source).await?;
            None
        }
    };

    // 4. The stage becomes a blob. `AlreadyPresent` is a success that wrote nothing: an
    //    identical ciphertext — or an identical signed manifest — is one object, which is the
    //    deduplication the content address exists for. A stage a lost finalizer already
    //    committed is that same answer, reached without a second commit: `locate` flushed it.
    let placement = match source {
        Source::Stage(_) => context
            .blobs()
            .commit(upload, &address)
            .await
            .map_err(not_durable("commit the staged upload"))?,
        Source::Committed(_) => Placement::AlreadyPresent,
    };

    // The asset's chain position, and only for the blob that *is* the manifest. It
    // travels as its own value rather than being read back off the content address, because
    // `prior_provenance_hash` is a SHA-256 by definition while an address is whatever digest the
    // suite chose — equal today, not the same identifier.
    let manifest_sha256 =
        (record.blob_role == crate::store::BlobRole::Provenance).then_some(digest.sha256);

    // 5. The custody entry, durable before the index is touched: a row never exists without one.
    let draft = receipt_draft(context, record, &address, manifest_sha256)?;
    ledger_custody(context, attestation, &record.owner_id, &draft).await?;

    // 6. Record and receipt: the durable half and the signed half, in one transaction. Nothing
    //    before this point is observable to another device.
    let custody = Custody {
        draft: &draft,
        signer: attestation.signer(),
        authority: &authority,
    };
    // A replace is applied by the member that can carry the whole change, and the rest of its
    // bundle deliberately touches the index not at all.
    let written = if envelope.action == "replace" {
        apply_replace(
            context,
            attestation,
            custody,
            record,
            &address,
            manifest_sha256,
            &envelope,
        )
        .await
    } else {
        record_against_asset(
            context,
            custody,
            record,
            &envelope,
            &address,
            manifest_sha256,
            named,
        )
        .await
    };
    let (position, receipt) = match written {
        Ok(written) => written,
        Err(failure) => {
            // 7, refused: resolve the custody entry, so a rebuild does not replay a write the
            // server refused. An outage is not a refusal — whether it committed is unknown — and
            // is left unresolved, which is the crash case.
            if !matches!(failure, FinalizeFailure::Unavailable(_)) {
                ledger_refused(
                    context,
                    attestation,
                    &record.owner_id,
                    &draft,
                    failure.to_string(),
                )
                .await;
            }
            return Err(failure);
        }
    };

    // 7. What the transaction minted, for the rebuild that has to reproduce it.
    ledger_indexed(
        context,
        attestation,
        &record.owner_id,
        &draft,
        position,
        receipt,
    )
    .await;

    // The bytes just hashed are at their address, so if they were lost they no longer are. Not a
    // failure of this upload when it cannot be written: the next scrub finds the blob back.
    if let Err(error) =
        crate::loss::repaired(context.index(), &address, context.clock().now()).await
    {
        tracing::error!(%error, %address, "a repaired blob is still on record as lost");
    }

    Ok((placement, position.map(|position| position.owner)))
}

/// Step 7 for a write the index refused: append a `refused` entry naming the upload.
///
/// Best-effort, as [`ledger_indexed`] is: the finalization has already failed, and a replay of
/// an unresolved custody entry re-runs the checks that refused it.
pub(super) async fn ledger_refused(
    context: &UploadContext,
    attestation: &crate::attestation::AttestationContext,
    owner: &OwnerId,
    draft: &ReceiptDraft,
    reason: String,
) {
    let event = LedgerEvent::Refused {
        upload_id: draft.upload_id.as_str().to_owned(),
        asset_id: draft.asset_id.as_str().to_owned(),
        reason,
    };
    match attestation
        .append_to_ledger(owner, event, context.clock().now())
        .await
    {
        Ok(entry) => tracing::debug!(
            %owner,
            upload = %draft.upload_id,
            ledger_seq = entry.core.seq,
            "ledgered a refused write"
        ),
        Err(error) => tracing::error!(
            %error,
            %owner,
            upload = %draft.upload_id,
            "the owner ledger could not record a refused write; \
             a rebuild will re-run the checks that refused it"
        ),
    }
}

/// Step 5: append the custody entry and wait for it to be durable.
///
/// A failure fails the finalization: the bytes are committed but nothing references them, which
/// is the orphan GC collects, rather than an index row the ledger cannot account for.
pub(super) async fn ledger_custody(
    context: &UploadContext,
    attestation: &crate::attestation::AttestationContext,
    owner: &OwnerId,
    draft: &ReceiptDraft,
) -> Result<(), FinalizeFailure> {
    let event = LedgerEvent::Custody {
        upload_id: draft.upload_id.as_str().to_owned(),
        asset_id: draft.asset_id.as_str().to_owned(),
        blob_role: draft.blob_role.clone(),
        content_hash: draft.ciphertext_hash,
        size: draft.size,
        manifest_sha256: draft.envelope_hash,
        upload_user_id: draft.uploaded_by_user.clone(),
        uploader_device: draft.uploaded_by_device.clone(),
        received_at: draft.received_at.clone(),
        reannounced: false,
    };
    let entry = attestation
        .append_to_ledger(owner, event, context.clock().now())
        .await
        .map_err(|error| {
            tracing::error!(
                %error,
                %owner,
                upload = %draft.upload_id,
                "the owner ledger could not record custody; nothing was indexed"
            );
            FinalizeFailure::Unavailable("could not record custody in the owner ledger".to_owned())
        })?;
    tracing::debug!(
        %owner,
        upload = %draft.upload_id,
        ledger_seq = entry.core.seq,
        "ledgered custody before indexing"
    );
    Ok(())
}

/// Step 7: append what the index transaction minted. Never fails the finalization; see the
/// module docs.
pub(super) async fn ledger_indexed(
    context: &UploadContext,
    attestation: &crate::attestation::AttestationContext,
    owner: &OwnerId,
    draft: &ReceiptDraft,
    position: Option<FeedPosition>,
    receipt: Option<CustodyReceipt>,
) {
    let sync_seq = position.map(|position| position.owner);
    let event = LedgerEvent::Indexed {
        upload_id: draft.upload_id.as_str().to_owned(),
        asset_id: draft.asset_id.as_str().to_owned(),
        sync_seq,
        album_seq: position.map(|position| position.album),
        receipt: receipt.map(Box::new),
    };
    match attestation
        .append_to_ledger(owner, event, context.clock().now())
        .await
    {
        Ok(entry) => tracing::debug!(
            %owner,
            upload = %draft.upload_id,
            ledger_seq = entry.core.seq,
            sync_seq,
            "ledgered the index write"
        ),
        Err(error) => tracing::error!(
            %error,
            %owner,
            upload = %draft.upload_id,
            sync_seq,
            "the owner ledger could not record an index write that committed; \
             a rebuild will not be able to prove this owner's sequence"
        ),
    }
}

/// The receipt the server signs for what it is taking custody of.
///
/// The facts come from what the server *established*, never from the request: the address is the
/// one finalization recomputed over the stored bytes, and the size is the stage's own length.
/// A receipt echoing a client's declaration would attest to the claim rather than to the custody.
fn receipt_draft(
    context: &UploadContext,
    record: &UploadSessionRecord,
    address: &ContentAddress,
    manifest_sha256: Option<Hash32>,
) -> Result<ReceiptDraft, FinalizeFailure> {
    let ciphertext_hash = Hash32::from_hex(address.as_str()).map_err(|_| {
        // Unreachable: the address was just built from a digest this module computed.
        FinalizeFailure::Unavailable("a computed address is not a digest".to_owned())
    })?;
    Ok(ReceiptDraft {
        owner_id: record.owner_id.clone(),
        crypto_suite_id: record.crypto_suite_id,
        protocol_version: record.protocol_version.clone(),
        upload_id: record.upload_id.clone(),
        asset_id: record.asset_id.clone(),
        blob_role: record.blob_role.as_str().to_owned(),
        ciphertext_hash,
        size: record.total_size,
        envelope_hash: manifest_sha256,
        uploaded_by_user: record.upload_user_id.as_str().to_owned(),
        uploaded_by_device: None,
        received_at: context.clock().now().to_string(),
    })
}

/// A custody write that could not complete, named by what was being attempted.
///
/// One answer whether the index or the receipt failed, because they are one transaction: the
/// caller cannot have half of it, so there is no half to name.
fn custody_unavailable<'a>(
    record: &'a UploadSessionRecord,
    doing: &'static str,
) -> impl Fn(StoreError) -> FinalizeFailure + 'a {
    move |error| {
        tracing::error!(
            %error,
            asset = %record.asset_id,
            upload = %record.upload_id,
            operation = doing,
            "the asset index could not record custody; neither the rows nor the receipt committed"
        );
        FinalizeFailure::Unavailable(format!("could not {doing}"))
    }
}

/// Say what custody receipt a finalization's write committed with.
fn log_receipt(record: &UploadSessionRecord, receipt: Option<&CustodyReceipt>) {
    if let Some(receipt) = receipt {
        tracing::info!(
            upload = %record.upload_id,
            asset = %record.asset_id,
            receipt_seq = receipt.core.receipt_seq,
            "custody receipt committed with the write"
        );
    } else {
        tracing::debug!(
            upload = %record.upload_id,
            asset = %record.asset_id,
            "no custody receipt was written: the index refused the write, or the ledger holds an \
             earlier try's"
        );
    }
}

/// Step 6: tell the index the blob landed, with its receipt, and hand back the sequence number it
/// minted and the receipt it issued.
async fn record_against_asset(
    context: &UploadContext,
    custody: Custody<'_>,
    record: &UploadSessionRecord,
    envelope: &ManifestEnvelope,
    address: &ContentAddress,
    manifest_sha256: Option<Hash32>,
    named: Option<NamedBlobs>,
) -> Result<(Option<FeedPosition>, Option<CustodyReceipt>), FinalizeFailure> {
    let Receipted { outcome, receipt } = context
        .index()
        .record_blob_with_receipt(
            &record.asset_id,
            BlobRecord {
                role: record.blob_role,
                address: address.clone(),
                size: record.total_size,
                manifest_sha256,
                // The epoch of the manifest this blob *is*, so only on the provenance member: the
                // other members' envelopes mirror the same manifest, but the row's epoch is a fact
                // of the manifest it publishes, and it lands with that manifest's chain head.
                amk_version: (record.blob_role == crate::store::BlobRole::Provenance)
                    .then_some(u64::from(envelope.amk_version)),
                named,
                finalized_at: context.clock().now(),
            },
            custody,
        )
        .await
        .map_err(custody_unavailable(
            record,
            "record the blob and its receipt against its asset",
        ))?;
    log_receipt(record, receipt.as_ref());

    match outcome {
        BlobOutcome::Recorded { row, minted } => Ok((minted.and(row.position()), receipt)),
        // A retried finalization of a blob already held. Not an error: the asset already says
        // what this finalization was going to make it say.
        BlobOutcome::AlreadyHeld(row) => Ok((row.position(), receipt)),
        // The asset already holds a *different* address under a role that admits one. The
        // envelope contradicts the asset it names, which is exactly invariant 15's shape, so it
        // is answered as an envelope failure rather than as a new status.
        BlobOutcome::Conflict => {
            tracing::info!(
                asset = %record.asset_id,
                role = record.blob_role.as_str(),
                "a finalization tried to re-point a role the asset already holds"
            );
            Err(FinalizeFailure::EnvelopeRejected(
                GateReject::EnvelopeMismatch("blob_role"),
            ))
        }
        // Invariant 18: the manifest was written under an album-key epoch the album has moved
        // past — a removed writer's retired key, or a client that missed an epoch bump. Answered
        // as the gate answers the same predicate (`map_reject`), since the envelope's
        // `amk_version` is what fell short.
        BlobOutcome::AmkRegressed { stored } => {
            tracing::info!(
                asset = %record.asset_id,
                stored,
                submitted = envelope.amk_version,
                "a create was refused: its manifest's album epoch regresses"
            );
            Err(FinalizeFailure::EnvelopeRejected(
                GateReject::EnvelopeMismatch("amk_version"),
            ))
        }
        // The manifest that names this blob, or the blob this manifest names, landed first and
        // is another one.
        BlobOutcome::NotNamed(role) => Err(FinalizeFailure::EnvelopeRejected(
            GateReject::EnvelopeMismatch(match role {
                crate::store::BlobRole::Metadata => "metadata_blob_hash",
                _ => "original_blob_hash",
            }),
        )),
        BlobOutcome::Unauthorized(fault) => Err(unauthorized(record, fault)),
        // The row is gone, or was never reserved. The server's own inconsistency: creation
        // reserves before it opens a session.
        BlobOutcome::NotFound => {
            tracing::error!(
                asset = %record.asset_id,
                "finalization found no asset row for a session that reserved one"
            );
            Err(FinalizeFailure::Unavailable(
                "the asset row this session reserved is gone".to_owned(),
            ))
        }
    }
}

/// Invariant 15's refusal inside the index transaction, under the codes step 3 refuses with.
fn unauthorized(record: &UploadSessionRecord, fault: AuthorityFault) -> FinalizeFailure {
    tracing::info!(
        upload = %record.upload_id,
        asset = %record.asset_id,
        ?fault,
        "a finalization was refused inside its index transaction"
    );
    FinalizeFailure::EnvelopeRejected(match fault {
        AuthorityFault::DeviceNotAuthorized => GateReject::DeviceNotAuthorized,
        AuthorityFault::AlbumNotWritable => GateReject::AlbumPinMismatch,
    })
}

/// Apply one member of a `replace` bundle.
///
/// # Why the manifest is the only member that writes
///
/// A `create` assembles its bundle incrementally: its row is `Pending`, nobody can see it, and
/// no member has to know about another. A `replace` mutates an asset that is **already
/// visible**, so it cannot be assembled the same way — a window in which the new original is
/// referenced by the old manifest is a window in which `verify_asset` fails for every client
/// that fetches the asset, and that is a correctness hole rather than a latency one.
///
/// So a replace is applied as one act, at the moment its provenance blob — the signed manifest —
/// finalizes. The other members commit their bytes into the content-addressed store and record
/// nothing. That makes the manifest the **last** member of a replace bundle to land, which is
/// the one ordering rule this protocol has; the upload protocol's "no wire ordering" promise is
/// about a `create`, whose bundle has nowhere to be half-applied.
///
/// # And why the manifest can name what it commits to
///
/// It could not, until this change. `manifest_envelope.ciphertext_hash` names *the blob this
/// session is uploading*, not the manifest's own — a conflation that is invisible for a create
/// and blocking here, because the provenance session's value is the manifest's own address.
/// `original_blob_hash` is the manifest's commitment under a name that cannot be confused with
/// it, required on a replace and optional otherwise.
///
/// # A bundle whose bytes are not all there is refused, not partially applied
///
/// The named blobs are checked for presence *before* the index is touched. A `replace` that
/// applied with a missing original would leave a visible asset pointing at bytes nobody holds —
/// the dangling reference the integrity scrub exists to report, created on purpose.
async fn apply_replace(
    context: &UploadContext,
    attestation: &crate::attestation::AttestationContext,
    custody: Custody<'_>,
    record: &UploadSessionRecord,
    address: &ContentAddress,
    manifest_sha256: Option<Hash32>,
    envelope: &super::envelope::ManifestEnvelope,
) -> Result<(Option<FeedPosition>, Option<CustodyReceipt>), FinalizeFailure> {
    if record.blob_role != crate::store::BlobRole::Provenance {
        // Bytes committed, index untouched. If the manifest never lands the blob is unreferenced
        // and the collector reclaims it on its ordinary schedule, crediting the quota back
        // — an abandoned replace costs its uploader nothing permanent.
        //
        // The receipt is this finalization's only durable write, so it is atomic on its own:
        // there is no index row for it to be committed apart from. The index writes it all the
        // same, because the authority is decided in that transaction too.
        let receipt = context
            .index()
            .issue_receipt(custody)
            .await
            .map_err(custody_unavailable(record, "issue the custody receipt"))?
            .map_err(|fault| unauthorized(record, fault))?;
        log_receipt(record, receipt.as_ref());
        tracing::debug!(
            asset = %record.asset_id,
            role = record.blob_role.as_str(),
            "a replace's bytes landed; the manifest is what applies them"
        );
        return Ok((None, receipt));
    }

    let manifest_hash = manifest_sha256.ok_or_else(|| {
        // Unreachable: `manifest_sha256` is `Some` for exactly the provenance role.
        FinalizeFailure::Unavailable("a provenance blob has no manifest digest".to_owned())
    })?;

    let original = named_blob(
        context,
        attestation,
        record,
        envelope.original_blob_hash.as_deref(),
        "original",
    )
    .await?;
    let metadata = named_blob(
        context,
        attestation,
        record,
        envelope.metadata_blob_hash.as_deref(),
        "metadata",
    )
    .await?;
    let prior = match &envelope.prior_provenance_hash {
        Some(hex) => Some(Hash32::from_hex(hex).map_err(|_| {
            FinalizeFailure::EnvelopeRejected(GateReject::EnvelopeMismatch("prior_provenance_hash"))
        })?),
        // Refused at the gate (`GateReject::ReplaceDoesNotChain`), so reaching here would mean
        // a session opened before that check existed.
        None => {
            return Err(FinalizeFailure::EnvelopeRejected(
                GateReject::ReplaceDoesNotChain,
            ));
        }
    };

    let Some(album_id) = record.album_id.clone() else {
        return Err(FinalizeFailure::EnvelopeRejected(
            GateReject::EnvelopeMismatch("album_id"),
        ));
    };

    let Receipted { outcome, receipt } = context
        .index()
        .apply_op_with_receipt(
            crate::index::LifecycleOp {
                asset_id: record.asset_id.clone(),
                owner_id: record.owner_id.clone(),
                album_id,
                action: crate::index::OpAction::Replace,
                manifest_hash,
                prior_provenance_hash: prior,
                amk_version: u64::from(envelope.amk_version),
                // The manifest is this session's own blob, measured against the stage's length.
                provenance: crate::index::OpBlob {
                    address: address.clone(),
                    size: record.total_size,
                },
                metadata: Some(metadata),
                original: Some(original),
                releases: None,
                retention_until: None,
                // A replace ends no window, so the album's is not asked for.
                terms: crate::index::DeleteTerms::by_owner(&record.owner_id),
                at: context.clock().now(),
            },
            custody,
        )
        .await
        .map_err(custody_unavailable(
            record,
            "apply the replace and its receipt",
        ))?;
    log_receipt(record, receipt.as_ref());

    match outcome {
        crate::index::OpOutcome::Applied { row, sync_seq } => {
            tracing::info!(asset = %record.asset_id, sync_seq, "a replace superseded an asset");
            Ok((row.position(), receipt))
        }
        // The same manifest finalizing twice — a retried finalization, not a second replace.
        crate::index::OpOutcome::Replayed {
            sync_seq,
            album_seq,
        } => Ok((
            Some(FeedPosition {
                owner: sync_seq,
                album: album_seq,
            }),
            receipt,
        )),
        crate::index::OpOutcome::StaleChain { head } => {
            tracing::info!(
                asset = %record.asset_id,
                stored_head = ?head,
                "a replace was refused: it does not chain onto the stored head"
            );
            Err(FinalizeFailure::ReplaceRefused {
                reason: "the manifest does not follow the asset's current chain head",
            })
        }
        crate::index::OpOutcome::AmkRegressed { stored } => {
            tracing::info!(asset = %record.asset_id, stored, "a replace was refused: epoch regression");
            Err(FinalizeFailure::ReplaceRefused {
                reason: "the album epoch this manifest was written under has been superseded",
            })
        }
        // Only a `trash-restore` is refused for an elapsed window, and a replace is not one;
        // answered as a refusal rather than an unreachable panic all the same.
        crate::index::OpOutcome::RetentionElapsed { .. } => Err(FinalizeFailure::ReplaceRefused {
            reason: "the asset's retention window has closed",
        }),
        crate::index::OpOutcome::Unauthorized(fault) => Err(unauthorized(record, fault)),
        // The asset is gone, or was never this caller's. Creation reserved the row, so this is
        // a race with a delete rather than a server inconsistency.
        crate::index::OpOutcome::NotFound => Err(FinalizeFailure::ReplaceRefused {
            reason: "the asset this manifest replaces is no longer there",
        }),
    }
}

/// The address `hex` names, once its uploader is known to have sent the bytes for this asset
/// ([`super::members`]) and the store confirms they are there. Both refusals are one answer, so a
/// guessed address does not say whether the store holds it.
///
/// The presence check is the point: a replace applies every role at once, so a member whose
/// bytes have not landed would be applied as a dangling reference.
async fn named_blob(
    context: &UploadContext,
    attestation: &crate::attestation::AttestationContext,
    record: &UploadSessionRecord,
    hex: Option<&str>,
    field: &'static str,
) -> Result<crate::index::OpBlob, FinalizeFailure> {
    let Some(hex) = hex else {
        // Refused at the gate; reaching here means a session predates that check.
        return Err(FinalizeFailure::EnvelopeRejected(
            GateReject::ReplaceIncomplete(field),
        ));
    };
    let address = ContentAddress::parse(hex)
        .map_err(|_| FinalizeFailure::EnvelopeRejected(GateReject::EnvelopeMismatch(field)))?;
    let sent = super::members::sent_for_asset(
        context.index(),
        attestation,
        &record.upload_user_id,
        &record.asset_id,
        &address,
    )
    .await
    .map_err(unavailable("read what a replace's uploader sent"))?;
    if !sent {
        return Err(FinalizeFailure::ReplaceIncomplete { field });
    }
    let present = context
        .blobs()
        .claim(&address)
        .await
        .map_err(not_durable("claim a blob a replace names"))?;
    let Some(present) = present else {
        tracing::info!(%address, field, "a replace named a blob the store does not hold");
        return Err(FinalizeFailure::ReplaceIncomplete { field });
    };
    // The member finalized through its own session, which measured these bytes; the store's
    // length is that measurement, read once here because this is the only place the manifest's
    // finalization meets the member (#1128).
    Ok(crate::index::OpBlob {
        address,
        size: present.size,
    })
}

/// What one pass over the staged bytes established.
///
/// Two fields from one hasher, because they are two *identifiers* that happen to share a
/// digest today and must not share a variable: the content address is whatever digest
/// the crypto suite selects, and the chain position is a SHA-256 by definition. The day a suite
/// selects something else, this struct grows a second hasher and every caller keeps compiling —
/// which is the whole reason they are separate here while they are equal.
#[derive(Debug, Clone)]
struct StagedDigest {
    /// The content address, as the wire spells it.
    address: String,
    /// SHA-256 over the same bytes.
    sha256: Hash32,
    /// The bytes themselves, when the caller asked to keep them: a signed manifest's, for the
    /// signer check. Kept from the very windows that were hashed, so the manifest verified is
    /// the manifest committed, with no second read for the store to answer differently.
    kept: Option<Vec<u8>>,
}

/// Recompute the ciphertext hash over the bytes `source` names, window by window, keeping them
/// as well when `keep` is set.
async fn recompute_hash(
    context: &UploadContext,
    source: Source<'_>,
    expected_len: u64,
    keep: bool,
) -> Result<StagedDigest, FinalizeFailure> {
    let mut hasher = Sha256Hasher::new();
    let mut offset = 0_u64;
    let mut kept = keep.then(Vec::new);

    loop {
        let window = match source {
            Source::Stage(upload) => context
                .blobs()
                .read_staged_at(upload, offset, HASH_WINDOW_BYTES)
                .await
                .map_err(blob_unavailable("read the staged upload"))?,
            Source::Committed(address) => context
                .blobs()
                .read_at(address, offset, HASH_WINDOW_BYTES)
                .await
                .map_err(blob_unavailable("read the committed blob"))?,
        }
        .ok_or(FinalizeFailure::StorageInconsistent {
            expected: expected_len,
            on_disk: None,
        })?;
        if window.is_empty() {
            break;
        }
        offset += window.len() as u64;
        let (next, window) = crate::hashing::update(hasher, window).await;
        hasher = next;
        if let Some(kept) = kept.as_mut() {
            kept.extend_from_slice(&window);
        }
    }

    if offset != expected_len {
        return Err(FinalizeFailure::StorageInconsistent {
            expected: expected_len,
            on_disk: Some(offset),
        });
    }

    tracing::debug!(?source, bytes = offset, "recomputed the ciphertext hash");
    let sha256 = hasher.finalize();
    Ok(StagedDigest {
        address: sha256.to_hex(),
        sha256,
        kept,
    })
}

/// Whether finalizing `record` keeps its bytes for the signer check: a signed manifest no larger
/// than the manifest ceiling. A larger one is refused by the check unread.
fn keeps_manifest_bytes(record: &UploadSessionRecord) -> bool {
    matches!(
        record.blob_role,
        crate::store::BlobRole::Provenance | crate::store::BlobRole::DerivativeManifest
    ) && record.total_size <= crate::ledger::manifest::MAX_MANIFEST_BYTES
}

/// Step 3a, for a provenance blob: admit the manifest only as one its signer signed
/// ([`super::signer`]), under the uploader's published directory as it is now.
///
/// Every provenance blob, delegated or not: the server cannot tell an upload by the signing
/// device from one by another device of the account, so it never takes the uploader's word for
/// who signed. A verified manifest is then compared with the headers of the blobs it names and with
/// the nonces its asset has used. Answers with the blobs the manifest names.
async fn verify_signer(
    context: &UploadContext,
    record: &UploadSessionRecord,
    envelope: &ManifestEnvelope,
    bytes: Option<&[u8]>,
) -> Result<NamedBlobs, FinalizeFailure> {
    let directory = context
        .authority()
        .device_directory(&record.upload_user_id)
        .await
        .map_err(|error| FinalizeFailure::Unavailable(error.to_string()))?;
    let checked = match bytes {
        Some(bytes) => super::signer::check_signed_manifest(
            bytes,
            envelope,
            &record.upload_user_id,
            directory.as_ref(),
        ),
        None => Err(super::signer::SignerReject::NotAManifest(
            crate::ledger::manifest::ManifestFault::TooLarge {
                size: record.total_size,
            },
        )),
    };
    match checked {
        Ok(manifest) => {
            tracing::debug!(
                upload = %record.upload_id,
                uploader = %record.upload_user_id,
                signer = %manifest.core.created_by_device,
                "the provenance blob verifies under its signing device's published key"
            );
            let address = |hash: Hash32| {
                ContentAddress::parse(&hash.to_hex()).map_err(|error| {
                    FinalizeFailure::Unavailable(format!("a digest is not an address: {error}"))
                })
            };
            let named = NamedBlobs {
                original: Some(address(manifest.core.ciphertext_hash)?),
                metadata: manifest.core.metadata_blob_hash.map(address).transpose()?,
            };
            for blob in named.original.iter().chain(&named.metadata) {
                // One that has not landed is compared when it does.
                if let Some(first) = super::header::read(context, blob)
                    .await
                    .map_err(blob_unavailable("read a named blob's header"))?
                {
                    super::header::check(&manifest.core, blob, &first)
                        .map_err(FinalizeFailure::EnvelopeRejected)?;
                }
            }
            super::nonce::check(context, &record.asset_id, &manifest.core).await?;
            Ok(named)
        }
        Err(reject) => Err(refuse_signer(record, reject)),
    }
}

/// The refusal of a manifest its signer did not verify for, logged with the reason the wire does
/// not carry.
fn refuse_signer(
    record: &UploadSessionRecord,
    reject: super::signer::SignerReject,
) -> FinalizeFailure {
    tracing::warn!(
        upload = %record.upload_id,
        uploader = %record.upload_user_id,
        role = record.blob_role.as_str(),
        reason = reject.as_str(),
        %reject,
        "a signed manifest was refused: its signer did not verify"
    );
    FinalizeFailure::EnvelopeRejected(reject.gate())
}

/// Step 3a, for a derivative manifest: admit it only as one its generating device signed, for this
/// asset, and compare it with the header of the derivative it names when that landed first. Answers
/// with the device.
async fn verify_derivative_signer(
    context: &UploadContext,
    record: &UploadSessionRecord,
    envelope: &ManifestEnvelope,
    bytes: Option<&[u8]>,
) -> Result<uuid::Uuid, FinalizeFailure> {
    let directory = context
        .authority()
        .device_directory(&record.upload_user_id)
        .await
        .map_err(|error| FinalizeFailure::Unavailable(error.to_string()))?;
    let manifest = bytes
        .ok_or(super::signer::SignerReject::NotAManifest(
            crate::ledger::manifest::ManifestFault::TooLarge {
                size: record.total_size,
            },
        ))
        .and_then(|bytes| {
            super::signer::check_signed_derivative(
                bytes,
                envelope,
                &record.upload_user_id,
                directory.as_ref(),
            )
        })
        .map_err(|reject| refuse_signer(record, reject))?;
    tracing::debug!(
        upload = %record.upload_id,
        uploader = %record.upload_user_id,
        signer = %manifest.core.generated_by_device,
        role = ?manifest.core.role,
        "the derivative manifest verifies under its generating device's published key"
    );
    let derivative = ContentAddress::parse(&manifest.core.ciphertext_hash.to_hex())
        .map_err(|error| FinalizeFailure::Unavailable(format!("not an address: {error}")))?;
    if let Some(first) = super::header::read(context, &derivative)
        .await
        .map_err(blob_unavailable("read a named derivative's header"))?
    {
        super::header::check_derivative(&manifest.core, &derivative, &first)
            .map_err(FinalizeFailure::EnvelopeRejected)?;
    }
    Ok(manifest.core.generated_by_device)
}

/// Step 3a, for a derivative: compare its header with the manifest that names it, when that landed
/// first. The asset's row holds every derivative manifest it was sent, and which of them names this
/// blob is in the manifests alone.
async fn verify_derivative_header(
    context: &UploadContext,
    record: &UploadSessionRecord,
    address: &ContentAddress,
    source: Source<'_>,
) -> Result<(), FinalizeFailure> {
    let row = context
        .index()
        .read(&record.asset_id)
        .await
        .map_err(unavailable("read the asset a derivative finalizes against"))?;
    let held = row.into_iter().flat_map(|row| row.blobs);
    for blob in held.filter(|blob| blob.role == crate::store::BlobRole::DerivativeManifest) {
        let manifest = crate::ledger::manifest::read_derivative(context.blobs(), &blob.address)
            .await
            .map_err(blob_unavailable("read a derivative manifest"))?;
        let Some(Ok(manifest)) = manifest else {
            tracing::error!(asset = %record.asset_id, manifest = %blob.address, "a derivative manifest cannot be read; its blob's header goes unchecked");
            continue;
        };
        if manifest.core.ciphertext_hash.to_hex() == address.as_str() {
            let first = first_bytes(context, source).await?;
            super::header::check_derivative(&manifest.core, address, &first)
                .map_err(FinalizeFailure::EnvelopeRejected)?;
        }
    }
    Ok(())
}

/// The first bytes of what a session finalizes.
async fn first_bytes(
    context: &UploadContext,
    source: Source<'_>,
) -> Result<Vec<u8>, FinalizeFailure> {
    Ok(match source {
        Source::Stage(upload) => context.blobs().read_staged_at(upload, 0, HEADER_LEN).await,
        Source::Committed(address) => super::header::read(context, address).await,
    }
    .map_err(blob_unavailable("read the blob's header"))?
    .unwrap_or_default())
}

/// Step 3a, for an original, a metadata blob or a derivative: compare its header with what the
/// manifest that names it says of it, when that manifest landed first ([`super::header`]).
///
/// A `replace`'s blobs are compared when its manifest finalizes, which is always last: the
/// manifest held until then describes the blobs being replaced.
async fn verify_header(
    context: &UploadContext,
    record: &UploadSessionRecord,
    envelope: &ManifestEnvelope,
    address: &ContentAddress,
    source: Source<'_>,
) -> Result<(), FinalizeFailure> {
    use crate::store::BlobRole;

    if record.blob_role == BlobRole::Derivative {
        return verify_derivative_header(context, record, address, source).await;
    }
    if !matches!(record.blob_role, BlobRole::Original | BlobRole::Metadata)
        || envelope.action == "replace"
    {
        return Ok(());
    }
    let row = context
        .index()
        .read(&record.asset_id)
        .await
        .map_err(unavailable("read the asset a blob finalizes against"))?;
    let Some(held) = row.and_then(|row| {
        row.blobs
            .into_iter()
            .find(|blob| blob.role == BlobRole::Provenance)
    }) else {
        return Ok(());
    };
    let manifest = crate::ledger::manifest::read(context.blobs(), &held.address)
        .await
        .map_err(blob_unavailable("read the asset's manifest"))?;
    let Some(Ok(manifest)) = manifest else {
        tracing::error!(asset = %record.asset_id, manifest = %held.address, "the asset's manifest cannot be read; its blob's header goes unchecked");
        return Ok(());
    };
    let first = first_bytes(context, source).await?;
    super::header::check(&manifest.core, address, &first).map_err(FinalizeFailure::EnvelopeRejected)
}

/// Step 3: the battery, re-run against durable state as it is at this instant. Returns the
/// stored envelope it re-ran, and the authority it passed under, for step 6 to decide again.
async fn revalidate(
    context: &UploadContext,
    record: &UploadSessionRecord,
) -> Result<(ManifestEnvelope, WritePrecondition), FinalizeFailure> {
    let envelope: ManifestEnvelope = serde_json::from_str(&record.manifest_envelope)
        .map_err(|error| FinalizeFailure::Unavailable(format!("stored envelope: {error}")))?;

    let Some(album) = record.album_id.as_ref() else {
        // A session this server opened always names an album (see [`crate::routes::upload`]),
        // so this is a record written by something else.
        return Err(FinalizeFailure::EnvelopeRejected(
            GateReject::AlbumPinMismatch,
        ));
    };

    // Asked for the **uploader**, as creation asked: a member whose write access was withdrawn
    // between creation and finalization is refused here, exactly as a closed album is.
    let access = context
        .authority()
        .album_write_access(&record.upload_user_id, album)
        .await
        .map_err(|error| FinalizeFailure::Unavailable(error.to_string()))?;
    let AlbumWriteAccess::Writable {
        owner_id,
        protocol_pin,
        ..
    } = access
    else {
        // The album closed, or write capability was withdrawn, since creation. The taxonomy
        // answers a finalization-time envelope failure with one code, so this is not a second
        // `album_access_denied`.
        return Err(FinalizeFailure::EnvelopeRejected(
            GateReject::AlbumPinMismatch,
        ));
    };
    if owner_id != record.owner_id {
        // The album changed hands since the session was opened. Not a state this server can
        // produce today, and refused rather than re-filed because the session's namespace is
        // what its reserved asset row was minted under.
        return Err(FinalizeFailure::EnvelopeRejected(
            GateReject::AlbumPinMismatch,
        ));
    }

    let device =
        super::envelope::created_by_device(&envelope).map_err(FinalizeFailure::EnvelopeRejected)?;
    let Some(signer) = context
        .authority()
        .device_in_force(&record.upload_user_id, device)
        .await
        .map_err(|error| FinalizeFailure::Unavailable(error.to_string()))?
    else {
        return Err(FinalizeFailure::EnvelopeRejected(
            GateReject::DeviceNotAuthorized,
        ));
    };

    check_finalize(
        &envelope,
        &GateContext {
            policy: context.policy(),
            album_pin: &protocol_pin,
            signer,
            server_clock: context.clock().now(),
        },
    )
    .map_err(FinalizeFailure::EnvelopeRejected)?;
    let authority = WritePrecondition {
        uploader: record.upload_user_id.clone(),
        device,
        album: album.clone(),
        owner: owner_id,
        protocol_pin,
        owners_delete: false,
    };
    Ok((envelope, authority))
}

/// Step 8, the winning half: the session's quota reservation is settled, then the session is
/// `Completed`.
///
/// The settle comes after the blob commit, so a reservation sweep racing it either finds the
/// blob or is answered by the settle re-charging the bytes ([`super::reservation::settle`]).
/// A settle that found the reservation swept and could not charge the bytes leaves the
/// session claimed, as a status write that fails does: the bytes are committed, so the claim
/// is re-driven ([`recover`]) rather than failed, and `Completed` is written only once the
/// bytes are charged to somebody. A settle the ledger cannot answer at all completes, because
/// the reservation it left is the sweep's to settle.
async fn complete(
    context: &UploadContext,
    record: &UploadSessionRecord,
) -> Result<(), FinalizeFailure> {
    super::reservation::settle(context, record)
        .await
        .map_err(unavailable("settle the quota reservation"))?;
    context
        .sessions()
        .set_status(&record.upload_id, UploadSessionStatus::Completed)
        .await
        .map_err(unavailable("complete the session"))?;
    Ok(())
}

/// Step 8, the losing half: the bytes go, the session is terminal, and its quota reservation
/// goes back.
///
/// Best-effort by construction — it runs *because* something already failed, and a second
/// failure here must not replace the diagnosis the caller is about to return. Every step is
/// logged so an operator sees a stage that outlived its session or a reservation that did.
///
/// The status is written first. A store that would not take it leaves the claim **and** the
/// bytes, so [`super::upkeep`] drives the session again and reaches the same refusal, rather
/// than one about a stage that has gone.
/// The release is [`super::reservation::release`]'s, which keeps the attribution when the
/// bytes did reach the store before a later step failed.
async fn fail(context: &UploadContext, upload: &UploadId, failure_code: &str) {
    let failed = match context
        .sessions()
        .fail_processing(upload, failure_code)
        .await
    {
        Ok(failed) => failed,
        Err(error) => {
            tracing::error!(%upload, %error, "a failed upload's session could not be marked; it stays claimed until it can be");
            return;
        }
    };
    match context.blobs().abandon(upload).await {
        Ok(dropped) => tracing::debug!(%upload, dropped, "dropped the staged bytes"),
        Err(error) => {
            tracing::error!(%upload, %error, "a failed upload's stage could not be dropped");
        }
    }
    if let Some(failed) = failed {
        super::reservation::release_logged(context, &failed).await;
    } else {
        tracing::debug!(%upload, "a failed upload's session was already gone");
    }
}

/// A store failure, named by what was being attempted.
fn unavailable(doing: &'static str) -> impl Fn(StoreError) -> FinalizeFailure {
    move |error| {
        tracing::error!(%error, operation = doing, "the upload session store could not answer");
        FinalizeFailure::Unavailable(format!("could not {doing}"))
    }
}

/// Why a commit, or the claim of a blob already in place, failed. One whose flush failed says so,
/// because the client then re-creates the session instead of waiting for a store that will not
/// recover on its own.
fn not_durable(doing: &'static str) -> impl Fn(BlobError) -> FinalizeFailure {
    move |error| match error {
        BlobError::FlushFailed { .. } | BlobError::Degraded => {
            tracing::error!(%error, operation = doing, "a finalization could not make its blob durable");
            FinalizeFailure::StorageFailed(error.to_string())
        }
        other => blob_unavailable(doing)(other),
    }
}

/// A blob-store failure, named by what was being attempted.
fn blob_unavailable(doing: &'static str) -> impl Fn(BlobError) -> FinalizeFailure {
    move |error| {
        if matches!(error, BlobError::StorageFull { .. }) {
            tracing::warn!(%error, operation = doing, "a finalization found the blob store full");
            return FinalizeFailure::StorageFull;
        }
        tracing::error!(%error, operation = doing, "the blob store could not answer");
        FinalizeFailure::Unavailable(format!("could not {doing}"))
    }
}

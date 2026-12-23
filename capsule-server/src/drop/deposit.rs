//! The deposit: filing a guest drop whose every byte has landed, and driving it to a terminal
//! state whatever happens to the request that started it.
//!
//! # Claimed, as an album finalization is
//!
//! A drop session that holds every declared byte is finished in three steps: its stage is hashed
//! against the address the guest declared and committed there, its held declaration is filed in
//! the owner's inbox, and the session is marked `Completed`. The steps run under the session's finalization claim
//! ([`claim_finalize`](crate::store::UploadSessionStore::claim_finalize)) — the album path's
//! claim, on the same session store — so exactly one caller drives them, and a guest's replay
//! that races the request completing the drop stands down instead of committing twice.
//!
//! # Driven to a terminal state without its request
//!
//! The claim is a promise that the session reaches `Completed` or `FailedProcessing`, and it is
//! kept the way the album path keeps it (`crate::upload::finalize`):
//!
//! - **The request goes away.** The chunk route runs the append and the deposit it triggers as
//!   one task it awaits but does not own, so a guest who disconnects stops neither.
//! - **The request that completed the session never claimed it.** The process died between the
//!   append's record and the claim. The session is full and unclaimed, and the next boot
//!   deposits it ([`finish_unclaimed`]) — or the guest's replay of any of its chunks does first
//!   (`crate::upload::chunk::Accepted::Replayed`).
//! - **The process goes away holding the claim.** [`recover`] drives every drop claim boot lists,
//!   through the same steps, before this process has claimed anything.
//!
//! # Every step resumes
//!
//! A re-driven claim may find any prefix of the steps done. A stage already committed is found
//! at its address instead, re-hashed there, and the commit is skipped. The declaration is moved
//! into the inbox by
//! one store operation ([`DropStore::file`](super::DropStore::file)), so it is either still held
//! — and filed now — or gone because it was filed; it is never taken and lost between the two,
//! which would leave bytes the owner can never decrypt. Only the status write is left, and it is
//! idempotent.
//!
//! # A failure is terminal, and gives the link back
//!
//! A deposit that cannot file the drop leaves the session `FailedProcessing` with the failure's
//! `error.*` code ([`DepositFailure::code`]), drops the stage, and refunds the link the
//! reservation the drop took. The code is what the drop's status probe reports: no request waits
//! on the deposit, so it is the only way the guest learns why their drop was refused — a drop that never landed must not spend
//! a guest's caps. The one exception is the final status write: the drop is already filed, so
//! failing it would tell the guest a lie. That session stays claimed, and the next
//! [`crate::upload::upkeep`] pass finds the drop filed and completes it.

use capsule_core::crypto::hash::Sha256Hasher;
use capsule_i18n::error_codes;

use super::DropContext;
use crate::blob::{BlobError, ContentAddress};
use crate::store::{
    FinalizeClaim, StoreError, UnclaimedFail, UploadId, UploadSessionRecord, UploadSessionStatus,
};
use crate::upload::finalize::Recovery;

/// What a deposit did, when it did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// This caller claimed the session, the drop is in its owner's inbox, and the session is
    /// `Completed`.
    Filed,
    /// Another caller holds the claim and is driving the deposit, or the session already left the
    /// active states. Not a failure: the chunk that triggered this was accepted.
    AlreadyClaimed,
    /// No such session.
    NotFound,
}

/// Why a claimed deposit did not complete.
#[derive(Debug, thiserror::Error)]
pub enum DepositFailure {
    /// The bytes do not hash to the address the guest declared. Nothing is committed.
    #[error("the drop's bytes hash to {actual}, not to the declared {expected}")]
    ContentHashMismatch {
        /// What the guest declared at creation.
        expected: String,
        /// What the bytes actually hash to.
        actual: String,
    },
    /// The stage is not the session's declared length, or neither the stage nor a committed blob
    /// of that length is there. The server's own inconsistency, never the guest's fault.
    #[error("the staged drop is {on_disk:?} bytes where the session recorded {expected}")]
    StorageInconsistent {
        /// The session's declared length.
        expected: u64,
        /// The stage's length, or `None` when there is no stage at all.
        on_disk: Option<u64>,
    },
    /// The bytes could not be made durable: a flush failed, now or earlier in this process.
    #[error("the drop could not be stored durably: {0}")]
    StorageFailed(String),
    /// The blob store has no room to commit the drop. Nothing was committed.
    #[error("there is no space left to store the drop")]
    StorageFull,
    /// A collaborator could not answer.
    #[error("the drop could not be deposited: {0}")]
    Unavailable(String),
}

impl DepositFailure {
    /// The stable `error.*` code this failure is recorded and reported under.
    ///
    /// Recorded on the session when the deposit fails it, and read back by the drop's status
    /// probe (`GET /d/{opaque_id}/{upload_id}`). The two refusals of the bytes reuse the upload
    /// protocol's codes, because they are the upload protocol's finalization failures: a drop is
    /// finalized under the same rule, and a client localizes one code once.
    pub fn code(&self) -> &'static str {
        match self {
            Self::ContentHashMismatch { .. } => error_codes::UPLOAD_CONTENT_HASH_MISMATCH,
            Self::StorageInconsistent { .. } => error_codes::UPLOAD_STORAGE_INCONSISTENT,
            Self::StorageFailed(_) => error_codes::UPLOAD_STORAGE_FAILED,
            Self::StorageFull => error_codes::DROP_STORAGE_FULL,
            Self::Unavailable(_) => error_codes::DROP_UNAVAILABLE,
        }
    }
}

/// Claim `upload`'s deposit and drive it to a terminal state.
///
/// Called for a session that holds every declared byte — by the chunk that completed it, or by a
/// replay on it. Total over its inputs: it files the drop, hands back one of the two non-winning
/// outcomes, or leaves the session terminal and returns why.
#[tracing::instrument(skip(drops), fields(upload = %upload))]
pub async fn deposit(drops: &DropContext, upload: &UploadId) -> Result<Outcome, DepositFailure> {
    let _driving = crate::upload::driving::register(upload);
    let record = match drops
        .sessions()
        .claim_finalize(upload)
        .await
        .map_err(unavailable("claim the deposit"))?
    {
        FinalizeClaim::Won(record) => record,
        FinalizeClaim::AlreadyClaimed => {
            tracing::info!(%upload, "the deposit was already claimed; this caller stands down");
            return Ok(Outcome::AlreadyClaimed);
        }
        FinalizeClaim::NotFound => {
            tracing::info!(%upload, "the deposit found no session to claim");
            return Ok(Outcome::NotFound);
        }
    };
    drive(drops, &record).await?;
    Ok(Outcome::Filed)
}

/// Drive every guest-drop session in `stranded` whose depositor is gone to a terminal state.
///
/// `stranded` is what [`claimed`](crate::store::UploadSessionStore::claimed) listed, at boot and
/// in every [`crate::upload::upkeep`] pass; one a depositor of this process is still driving is
/// left to it. Album sessions in it are skipped: [`crate::upload::finalize::recover`] drives those. Sequential, for the reason the
/// album recovery is.
#[tracing::instrument(skip_all, fields(stranded = stranded.len()))]
pub async fn recover(drops: &DropContext, stranded: Vec<UploadSessionRecord>) -> Recovery {
    let mut recovery = Recovery::default();
    for record in stranded
        .into_iter()
        .filter(UploadSessionRecord::is_guest_drop)
    {
        let upload = record.upload_id.clone();
        let taken = crate::upload::finalize::take_over_stranded(drops.sessions(), &upload).await;
        let _driving = match taken {
            Ok(Some(driving)) => driving,
            Ok(None) => continue,
            Err(error) => {
                tracing::error!(%error, %upload, "could not read a stranded deposit again; it is left claimed");
                recovery.failed.push(upload);
                continue;
            }
        };
        tracing::info!(%upload, "re-driving a drop deposit whose depositor is gone");
        match drive(drops, &record).await {
            Ok(()) => recovery.completed.push(upload),
            Err(failure) => {
                tracing::warn!(%upload, %failure, "a recovered deposit did not complete");
                recovery.failed.push(upload);
            }
        }
    }
    tracing::info!(
        completed = recovery.completed.len(),
        failed = recovery.failed.len(),
        "recovered the drop deposits a previous process left"
    );
    recovery
}

/// Deposit every guest drop in `full` — sessions
/// [`full_unclaimed`](crate::upload::finalize::full_unclaimed) listed, whose completing chunk was
/// recorded by a process that died before claiming the deposit.
///
/// Each goes through [`deposit`], claim first, so a guest's replay that reaches one first files
/// it and this caller stands down. Album sessions in `full` are skipped:
/// [`crate::upload::finalize::finish_unclaimed`] finalizes those. Sequential, for the reason
/// [`recover`] is.
#[tracing::instrument(skip_all, fields(full = full.len()))]
pub async fn finish_unclaimed(drops: &DropContext, full: Vec<UploadSessionRecord>) -> Recovery {
    let mut recovery = Recovery::default();
    for record in full.into_iter().filter(UploadSessionRecord::is_guest_drop) {
        let upload = record.upload_id;
        tracing::info!(%upload, "depositing a full drop whose completing request never claimed it");
        match deposit(drops, &upload).await {
            Ok(Outcome::Filed) => recovery.completed.push(upload),
            Ok(outcome @ (Outcome::AlreadyClaimed | Outcome::NotFound)) => {
                tracing::debug!(%upload, ?outcome, "somebody else finished the full drop");
            }
            Err(failure) => {
                tracing::warn!(%upload, %failure, "a full, unclaimed drop was not deposited");
                recovery.failed.push(upload);
            }
        }
    }
    tracing::info!(
        completed = recovery.completed.len(),
        failed = recovery.failed.len(),
        "deposited the full drops a previous process left unclaimed"
    );
    recovery
}

/// Commit and file a session whose claim this caller holds, then leave it terminal.
async fn drive(drops: &DropContext, record: &UploadSessionRecord) -> Result<(), DepositFailure> {
    let upload = &record.upload_id;
    let address = match commit(drops, record).await {
        Ok(address) => address,
        Err(failure) => {
            fail(drops, upload, failure.code()).await;
            tracing::warn!(%upload, %failure, "the deposit refused the drop");
            return Err(failure);
        }
    };
    match file(drops, record, &address).await {
        Ok(()) => {}
        Err(Unfiled::NotFiled(failure)) => {
            fail(drops, upload, failure.code()).await;
            tracing::warn!(%upload, %failure, "the deposit could not file the drop");
            return Err(failure);
        }
        Err(Unfiled::Unknown(failure)) => {
            // Neither filed nor known not to be: failing it could tell the guest a drop that
            // landed did not, and refund a reservation it spent. The claim stays for the next
            // upkeep pass, which files it or finds it filed.
            tracing::error!(
                %upload,
                %failure,
                "whether the drop was filed is unknown; its claim is left for recovery"
            );
            return Err(failure);
        }
    }
    // Charged to the link's owner since the session was created; the bytes are stored now, so the
    // reservation is settled ([`crate::upload::reservation::settle`]) and the drop's place in the
    // owner's usage stands until the blob is collected.
    crate::upload::reservation::settle(drops.upload(), record)
        .await
        .map_err(unavailable("settle a filed drop's quota reservation"))?;
    // The drop is filed: a status write that fails here leaves the claim for the next upkeep
    // pass, which finds the drop filed and completes it, rather than failing a drop that landed.
    drops
        .sessions()
        .set_status(upload, UploadSessionStatus::Completed)
        .await
        .map_err(unavailable("close a filed drop's session"))?;
    tracing::info!(%upload, size = record.total_size, "a guest drop was deposited");
    Ok(())
}

/// Hash the drop's bytes against its declared address and commit the stage there, unless a lost
/// depositor already did. Returns the address.
async fn commit(
    drops: &DropContext,
    record: &UploadSessionRecord,
) -> Result<ContentAddress, DepositFailure> {
    let upload = &record.upload_id;
    let address = ContentAddress::parse(&record.expected_hash).map_err(|error| {
        // Unreachable while the create's gate holds: a drop's hash is an address or the session
        // was never opened.
        DepositFailure::Unavailable(format!("the session's hash is not an address: {error}"))
    })?;

    let staged = drops
        .blobs()
        .staged_len(upload)
        .await
        .map_err(blob_unavailable("measure the staged drop"))?;
    let source = match staged {
        Some(length) if length == record.total_size => Source::Stage(upload),
        Some(length) => {
            return Err(DepositFailure::StorageInconsistent {
                expected: record.total_size,
                on_disk: Some(length),
            });
        }
        None => {
            let committed = drops
                .blobs()
                .claim(&address)
                .await
                .map_err(not_durable("claim the drop's content address"))?;
            if committed.is_none_or(|stat| stat.size != record.total_size) {
                return Err(DepositFailure::StorageInconsistent {
                    expected: record.total_size,
                    on_disk: None,
                });
            }
            tracing::info!(
                %upload,
                %address,
                "the drop was committed before its depositor was lost; resuming after the commit"
            );
            Source::Committed(&address)
        }
    };

    // The bytes are the bytes the guest declared, or nothing is committed: a content address is
    // shared by every holder of those bytes, so placing other bytes there corrupts every asset
    // that will ever name it, not only this drop (web-upload.md: the hash runs at the drop's
    // finalization, and adoption relies on it).
    let actual = recompute_hash(drops, source, record.total_size).await?;
    if actual != record.expected_hash {
        return Err(DepositFailure::ContentHashMismatch {
            expected: record.expected_hash.clone(),
            actual,
        });
    }
    if let Source::Stage(_) = source {
        drops
            .blobs()
            .commit(upload, &address)
            .await
            .map_err(not_durable("commit the staged drop"))?;
    }
    Ok(address)
}

/// Why the declaration's move into the inbox did not report success.
#[derive(Debug)]
enum Unfiled {
    /// The drop is not in the inbox: the move did not happen.
    NotFiled(DepositFailure),
    /// The store could not say either way.
    Unknown(DepositFailure),
}

/// Move the held declaration into the owner's inbox as the drop at `address`.
///
/// A store error is not proof the move failed: the statement may have committed and only its
/// answer been lost. Failing then would tell the guest a drop that landed did not, and invite a
/// second upload of it, so an error is checked against the inbox before it is believed — the
/// drop id is the session's asset id from creation on.
async fn file(
    drops: &DropContext,
    record: &UploadSessionRecord,
    address: &ContentAddress,
) -> Result<(), Unfiled> {
    let upload = &record.upload_id;
    let error = match drops
        .drops()
        .file(upload, address, drops.clock().now())
        .await
    {
        Ok(Some(_)) => return Ok(()),
        Ok(None) => {
            // Moved in one operation, so a declaration that is gone was filed — by the
            // depositor this claim outlived.
            tracing::info!(%upload, "the drop was filed before its depositor was lost");
            return Ok(());
        }
        Err(error) => error,
    };
    tracing::warn!(
        %upload,
        %error,
        "filing the drop failed; checking whether it landed anyway"
    );
    let failure =
        DepositFailure::Unavailable("could not file the drop in its owner's inbox".into());
    match drops.drops().inbox(&record.upload_user_id).await {
        Ok(inbox)
            if inbox
                .iter()
                .any(|entry| entry.drop_id == record.asset_id.as_str()) =>
        {
            tracing::info!(%upload, "the drop was filed although its store reported a failure");
            Ok(())
        }
        Ok(_) => Err(Unfiled::NotFiled(failure)),
        Err(recheck) => {
            tracing::error!(%upload, error = %recheck, "the inbox could not be re-read");
            Err(Unfiled::Unknown(failure))
        }
    }
}

/// How many bytes one read of the hash takes, so a deposit holds one window and never the drop.
const HASH_WINDOW_BYTES: usize = 1024 * 1024;

/// Where the bytes a claimed deposit files are read from.
#[derive(Debug, Clone, Copy)]
enum Source<'a> {
    /// The session's own stage: the ordinary case.
    Stage(&'a UploadId),
    /// The blob at the drop's content address: a depositor that was lost committed it.
    Committed(&'a ContentAddress),
}

/// The lowercase-hex SHA-256 of the `expected_len` bytes `source` names, read window by window.
async fn recompute_hash(
    drops: &DropContext,
    source: Source<'_>,
    expected_len: u64,
) -> Result<String, DepositFailure> {
    let mut hasher = Sha256Hasher::new();
    let mut offset = 0_u64;
    loop {
        let window = match source {
            Source::Stage(upload) => drops
                .blobs()
                .read_staged_at(upload, offset, HASH_WINDOW_BYTES)
                .await
                .map_err(blob_unavailable("read the staged drop"))?,
            Source::Committed(address) => drops
                .blobs()
                .read_at(address, offset, HASH_WINDOW_BYTES)
                .await
                .map_err(blob_unavailable("read the committed drop"))?,
        }
        .ok_or(DepositFailure::StorageInconsistent {
            expected: expected_len,
            on_disk: None,
        })?;
        if window.is_empty() {
            break;
        }
        offset += window.len() as u64;
        (hasher, _) = crate::hashing::update(hasher, window).await;
    }
    if offset != expected_len {
        return Err(DepositFailure::StorageInconsistent {
            expected: expected_len,
            on_disk: Some(offset),
        });
    }
    tracing::debug!(
        ?source,
        bytes = offset,
        "recomputed a drop's ciphertext hash"
    );
    Ok(hasher.finalize().to_hex())
}

/// Fail a drop session one of its chunks ended: its bytes could not be made durable, or broke its
/// declaration. One whose deposit another chunk already claimed is left to its depositor, which
/// files the drop or fails it.
pub(crate) async fn refused(drops: &DropContext, upload: &UploadId, failure_code: &'static str) {
    // Serialised with admission, so no range is admitted against a session being failed.
    let _turn = crate::upload::chunk::admission_turn(upload).await;
    let failed = match drops.sessions().fail_unclaimed(upload, failure_code).await {
        Ok(UnclaimedFail::Failed(failed)) => Some(failed),
        Ok(UnclaimedFail::Claimed) => {
            tracing::debug!(%upload, failure_code, "a refused chunk's drop is claimed or ended; left it");
            return;
        }
        Ok(UnclaimedFail::NotFound) => None,
        Err(error) => {
            tracing::error!(%upload, %error, "a refused chunk's drop could not be failed; it stays as it was");
            return;
        }
    };
    give_back(drops, upload, failed.as_deref(), failure_code).await;
}

/// Leave a claimed session whose drop was not filed terminal: the stage goes, the link gets its
/// reservation back and the link's owner their quota, and the session is `FailedProcessing`
/// carrying `failure_code`. Each step is logged rather than failed — the caller is already
/// reporting the failure that brought it here. The status is written first: a store that would
/// not take it leaves everything as it was, for the upkeep pass to reach the same refusal.
async fn fail(drops: &DropContext, upload: &UploadId, failure_code: &str) {
    let failed = match drops.sessions().fail_processing(upload, failure_code).await {
        Ok(failed) => failed,
        Err(error) => {
            tracing::error!(%upload, %error, "a failed drop's session could not be marked; it stays claimed until it can be");
            return;
        }
    };
    give_back(drops, upload, failed.as_ref(), failure_code).await;
}

/// Give back what a drop that will not be filed held. `failed` is its session, or `None` when
/// that had already gone. The link comes before the stage: once the stage is gone nothing names
/// the session again.
async fn give_back(
    drops: &DropContext,
    upload: &UploadId,
    failed: Option<&UploadSessionRecord>,
    failure_code: &str,
) {
    crate::upload::reservation::refund_link_logged(drops.drops(), upload).await;
    match drops.blobs().abandon(upload).await {
        Ok(dropped) => tracing::debug!(%upload, dropped, "dropped the staged drop"),
        Err(error) => {
            tracing::error!(%upload, %error, "a failed drop's stage could not be dropped");
        }
    }
    if let Some(failed) = failed {
        tracing::info!(%upload, failure_code, "a drop's deposit was refused");
        // The owner's quota last, once the session is no longer live to hold it.
        crate::upload::reservation::release_logged(drops.upload(), failed).await;
    } else {
        tracing::debug!(%upload, "a failed drop's session was already gone");
    }
}

/// A store failure, named by what was being attempted.
fn unavailable(doing: &'static str) -> impl Fn(StoreError) -> DepositFailure {
    move |error| {
        tracing::error!(%error, operation = doing, "a store could not answer for a deposit");
        DepositFailure::Unavailable(format!("could not {doing}"))
    }
}

/// A commit, or the claim of a blob already in place, that failed: a failed flush says so.
fn not_durable(doing: &'static str) -> impl Fn(BlobError) -> DepositFailure {
    move |error| match error {
        BlobError::FlushFailed { .. } | BlobError::Degraded => {
            tracing::error!(%error, operation = doing, "a deposit could not make its blob durable");
            DepositFailure::StorageFailed(error.to_string())
        }
        other => blob_unavailable(doing)(other),
    }
}

/// A blob-store failure, named by what was being attempted.
fn blob_unavailable(doing: &'static str) -> impl Fn(BlobError) -> DepositFailure {
    move |error| {
        if matches!(error, BlobError::StorageFull { .. }) {
            tracing::warn!(%error, operation = doing, "a deposit found the blob store full");
            return DepositFailure::StorageFull;
        }
        tracing::error!(%error, operation = doing, "the blob store could not answer for a deposit");
        DepositFailure::Unavailable(format!("could not {doing}"))
    }
}

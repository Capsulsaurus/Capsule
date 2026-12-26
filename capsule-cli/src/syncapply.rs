//! Bringing a library up to what a sync verified ([Sync](https://docs/design/sync/)).
//!
//! The local store keeps the verified head of every asset the feed served, and belongs to the
//! machine. A library has its own records. So nothing is marked as applied: after a drain each
//! verified head is compared with the chain the library holds, and what it lacks is fetched by its
//! address and adopted. An entry an earlier sync verified without the library, or before a sync
//! applied anything, is brought in the same way, and an asset that failed is tried again by the next
//! sync.
//!
//! What an asset needs depends on what the library holds:
//!
//! - A head that follows the one held needs its record, and its metadata when it binds any.
//! - Any other needs the records before it too. The library then takes the asset from its `create`,
//!   or fills the gap and makes this device's own edits again on the head.
//! - The original is fetched only once all of that verified, and only when the library does not have
//!   it.
//!
//! One asset's failure is that asset's, and the run goes on. It stops only where the next asset would
//! fail too, when the connection, the sign-in or the disk is at fault.

use capsule_core::crypto::provenance::{Action, ProvenanceRecord};
use capsule_core::crypto::verify_asset::RejectReason;
use capsule_library::lifecycle::{
    Adoption, ClosedEpoch, LifecycleError, QuarantineReason, RemoteHead, SyncApplyOutcome,
    Workspace,
};
use capsule_sdk::fetch::{BlobSource, RangedFetcher};
use capsule_sdk::sync::{HistoryError, MAX_RECORD_BYTES, fetch_history, history_sources};
use serde::Serialize;
use tracing::instrument;

use crate::db::LocalDb;
use crate::peering_state::load_tombstones;
use crate::remote::RemoteError;
use crate::restore::{
    AssetRestoreFailure, MAX_METADATA_BLOB_BYTES, fetch_original, lifecycle_failure, refusal,
};
use crate::syncstore::{self, SyncedHead};

/// What a sync did to the library it was given.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LibrarySync {
    /// Assets brought up to the head the feed serves.
    pub applied: usize,
    /// Originals downloaded for them.
    pub originals: usize,
    /// Those of `applied` where this device's own edits were made again on top of another device's.
    /// `capsule push` sends them.
    pub remade: usize,
    /// Assets that were deleted and purged before the delete reached this library. Nothing is left to
    /// bring in, and they are not asked for again. One the library holds stays: a purge takes back
    /// no live copy.
    pub gone: usize,
    /// Assets that wait for something, by id, with what for.
    pub waiting: Vec<NotApplied>,
    /// Assets that failed, by id, with why. The next sync tries them again.
    pub failed: Vec<NotApplied>,
    /// Assets not tried, because the run stopped at the last one of `failed`.
    pub not_tried: usize,
    /// Closed album epochs whose set of admitted records was put together again.
    pub epochs_rebuilt: usize,
    /// Closed album epochs whose set of admitted records this library does not have and could not
    /// put together from what it holds. It accepts every change of one that is signed.
    pub epochs_unknown: Vec<ClosedEpoch>,
}

/// An asset the library was not brought up to date on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotApplied {
    /// The asset's id.
    pub asset: String,
    /// A stable name for what it waits for or where it stopped. One that waits has
    /// `awaiting_original`, `unknown_album`, `keys_unavailable`, `not_admitted` or `newer_version`.
    /// One that failed has `fetch`, `history`, `diverged`, or a reason `capsule restore` gives.
    pub reason: &'static str,
    /// The server's stable `error.*` code, when it supplied one.
    pub code: Option<String>,
    /// The English detail.
    pub detail: String,
}

impl LibrarySync {
    /// What a person reads after a sync, and a line for each asset of [`waiting`](Self::waiting).
    /// [`failures`](Self::failures) says the rest.
    #[must_use]
    pub fn lines(&self) -> (Vec<String>, Vec<String>) {
        let mut lines = Vec::new();
        if self.applied > 0 {
            lines.push(format!(
                "Library: {} photo(s) brought up to date, {} original(s) downloaded.",
                self.applied, self.originals
            ));
        }
        if self.remade > 0 {
            lines.push(format!(
                "Your own edits of {} photo(s) were made again on top of another device's. Run \
                 `capsule push` to send them.",
                self.remade
            ));
        }
        if self.gone > 0 {
            lines.push(format!(
                "{} photo(s) were deleted and purged elsewhere, and nothing of them is left to bring \
                 in. What this library holds of them stays.",
                self.gone
            ));
        }
        if !self.waiting.is_empty() {
            lines.push(format!(
                "{} photo(s) are not in the library yet; the next sync asks again.",
                self.waiting.len()
            ));
        }
        if !self.epochs_unknown.is_empty() {
            lines.push(format!(
                "This library cannot tell which changes came late in {} earlier key period(s) of its \
                 albums, because some of what was admitted then is gone. It accepts them.",
                self.epochs_unknown.len()
            ));
        }
        (lines, self.waiting.iter().map(NotApplied::line).collect())
    }

    /// The lines for what failed, and none when nothing did.
    #[must_use]
    pub fn failures(&self) -> Vec<String> {
        let mut lines: Vec<String> = self.failed.iter().map(NotApplied::line).collect();
        if self.not_tried > 0 {
            lines.push(format!("  {} photo(s) were not tried.", self.not_tried));
        }
        lines
    }

    /// Why a run with this outcome fails, when it does.
    #[must_use]
    pub fn failed_run_reason(&self) -> Option<String> {
        (!self.failed.is_empty()).then(|| {
            format!(
                "{} photo(s) could not be brought into the library; run `capsule sync` again to \
                 retry",
                self.failed.len() + self.not_tried
            )
        })
    }
}

impl NotApplied {
    fn line(&self) -> String {
        format!("  {}  {}  {}", self.asset, self.reason, self.detail)
    }
}

/// How one asset ended.
enum Step {
    /// The library holds it at the head.
    Applied { original: bool, remade: bool },
    /// The library had it already.
    Held,
    /// It waits for something, by its name, with the detail.
    Waits(&'static str, String),
}

/// Why a chain could not be walked back.
fn history_failure(error: &HistoryError) -> AssetRestoreFailure {
    match error {
        HistoryError::Fetch { source, .. } => AssetRestoreFailure::fetch("earlier records", source),
        other => AssetRestoreFailure::new("history", other.to_string()),
    }
}

/// Bring `library` up to every verified head `db` holds, fetching from `source` what it lacks.
///
/// # Errors
///
/// Only a failure of the store, or of the library's keystore. What goes wrong for one asset is in the
/// answer.
#[instrument(skip_all)]
pub(crate) async fn apply<B: BlobSource + Sync>(
    db: &LocalDb,
    library: &mut Workspace,
    source: &B,
    fetcher: &RangedFetcher,
) -> Result<LibrarySync, RemoteError> {
    // The drain may have settled what a newer version made, or held more of it.
    library.hold_newer(syncstore::newer_assets(db).await?);
    let purged = load_tombstones(db).await?;
    let mut behind = syncstore::synced_heads(db).await?;
    behind.retain(|head| {
        let held = library
            .asset(&head.asset)
            .map(|asset| asset.chain.records());
        let has_it =
            held.is_some_and(|records| records.iter().any(|r| r.record_hash() == head.record));
        let nothing_left =
            head.passed || (held.is_none() && head.deleted && purged.contains(&head.asset));
        !has_it && !nothing_left && library.purge_record(&head.asset).is_none()
    });
    tracing::debug!(assets = behind.len(), "sync: the library lacks these heads");

    let mut summary = LibrarySync::default();
    let assets = behind.len();
    for (at, head) in behind.iter().enumerate() {
        // Boxed: an asset holds a whole fetch, which every caller would otherwise carry inline.
        match Box::pin(apply_one(library, source, fetcher, head)).await {
            Ok(Step::Applied { original, remade }) => {
                summary.applied += 1;
                summary.originals += usize::from(original);
                summary.remade += usize::from(remade);
            }
            Ok(Step::Held) => {}
            Err(failure) if failure.gone && head.deleted => {
                tracing::info!(asset = %head.asset, "sync: an asset was purged before its delete reached this library; it is passed");
                syncstore::pass_head(db, head.record).await?;
                summary.gone += 1;
            }
            Ok(Step::Waits(reason, detail)) => {
                tracing::info!(asset = %head.asset, reason, %detail, "sync: an asset waits outside the library");
                summary.waiting.push(NotApplied {
                    asset: head.asset.to_string(),
                    reason,
                    code: None,
                    detail,
                });
            }
            Err(failure) => {
                tracing::warn!(asset = %head.asset, kind = failure.kind, error = %failure.message, "sync: an asset was not brought into the library");
                summary.failed.push(NotApplied {
                    asset: head.asset.to_string(),
                    reason: failure.kind,
                    code: failure.code,
                    detail: failure.message,
                });
                if failure.for_now {
                    summary.not_tried = assets - at - 1;
                    break;
                }
            }
        }
    }
    let sets = library.rebuild_admitted()?;
    summary.epochs_rebuilt = sets.rebuilt.len();
    summary.epochs_unknown = sets.unknown;
    tracing::info!(
        applied = summary.applied,
        originals = summary.originals,
        remade = summary.remade,
        gone = summary.gone,
        waiting = summary.waiting.len(),
        failed = summary.failed.len(),
        not_tried = summary.not_tried,
        "sync: the library was brought up to the feed"
    );
    Ok(summary)
}

/// Bring one asset of `library` up to `head`.
#[instrument(level = "debug", skip_all, fields(asset = %head.asset))]
async fn apply_one<B: BlobSource + Sync>(
    library: &mut Workspace,
    source: &B,
    fetcher: &RangedFetcher,
    head: &SyncedHead,
) -> Result<Step, AssetRestoreFailure> {
    // Asked first, because nothing that is fetched could be read.
    if !library.has_album(&head.album) {
        let detail = format!("this library holds no keys for album {}", head.album);
        return Ok(Step::Waits("unknown_album", detail));
    }
    if library.is_unread(&head.asset) {
        return Ok(newer(&head.asset));
    }
    let bytes = fetcher
        .fetch_unsized(source, &head.record.to_hex(), MAX_RECORD_BYTES)
        .await
        .map_err(|error| AssetRestoreFailure::fetch("record", &error))?;
    let record = ProvenanceRecord::decode(&bytes)
        .map_err(|error| AssetRestoreFailure::new("quarantined", error.to_string()))?;
    let core = &record.manifest.core;
    let held = library.asset(&head.asset).map(|asset| asset.chain.head());
    let follows = match held {
        Some(held) => held.is_some_and(|held| core.follows(&held)),
        None => core.action == Action::Create,
    };
    let (history, metadata_hash) = if follows {
        (Vec::new(), core.metadata_blob_hash)
    } else {
        let history = fetch_history(fetcher, source, &bytes)
            .await
            .map_err(|error| history_failure(&error))?;
        let sources = history_sources(&bytes, &history).map_err(|error| history_failure(&error))?;
        (history, Some(sources.metadata_blob_hash))
    };
    let metadata = match metadata_hash {
        Some(hash) => fetcher
            .fetch_unsized(source, &hash.to_hex(), MAX_METADATA_BLOB_BYTES)
            .await
            .map_err(|error| AssetRestoreFailure::fetch("metadata blob", &error))?,
        None => Vec::new(),
    };
    let remote = RemoteHead {
        album_id: head.album,
        manifest_cbor: &bytes,
        metadata_blob: &metadata,
        original_ciphertext_hash: core.ciphertext_hash,
        local_chain_head: library
            .head_of_history(&record, &history)
            .or(held.flatten()),
    };

    let answer = library.adopt_remote_history_head(remote, &history);
    let (outcome, adoption) = match answer {
        Ok((_, Some(Adoption::NeedsOriginal))) => {
            if !head.original_held {
                return Ok(awaits_original());
            }
            let size = capsule_core::crypto::encryption::ciphertext_len(core.plaintext_size);
            let fetched = fetch_original(library, source, fetcher, head.asset, remote, size).await;
            let original = match fetched {
                Ok(path) => path,
                Err(failure) if failure.kind == "awaiting_original" => {
                    return Ok(awaits_original());
                }
                Err(failure) => return Err(failure),
            };
            let adopted = library.adopt_remote_history(remote, &history, &original);
            if let Err(error) = std::fs::remove_file(&original) {
                tracing::warn!(path = %original.display(), %error, "sync: a fetched original was not cleaned up");
            }
            match adopted {
                Ok((outcome, adoption)) => {
                    return settled(library, head, &outcome, adoption, true);
                }
                Err(error) => return failed(&head.asset, &error),
            }
        }
        Ok(answered) => answered,
        Err(error) => return failed(&head.asset, &error),
    };
    settled(library, head, &outcome, adoption, false)
}

/// What the library's answer to an adoption says of the asset. `original` says that its original was
/// downloaded.
fn settled(
    library: &Workspace,
    head: &SyncedHead,
    outcome: &SyncApplyOutcome,
    adoption: Option<Adoption>,
    original: bool,
) -> Result<Step, AssetRestoreFailure> {
    match adoption {
        Some(Adoption::Adopted | Adoption::Advanced) => Ok(Step::Applied {
            original,
            remade: false,
        }),
        Some(Adoption::Rebased) => Ok(Step::Applied {
            original,
            remade: true,
        }),
        Some(Adoption::AlreadyHeld) => Ok(Step::Held),
        Some(Adoption::Diverged) if library.newer_assets().contains(&head.asset) => {
            Ok(newer(&head.asset))
        }
        Some(Adoption::Diverged | Adoption::MissingHistory | Adoption::NeedsOriginal) => {
            Err(AssetRestoreFailure::new(
                "diverged",
                "the library holds other records of it than the server, which cannot be put \
                 together; both are kept as they are",
            ))
        }
        None => {
            let failure = refusal(outcome);
            let waits = match outcome {
                SyncApplyOutcome::Pending(_) => true,
                SyncApplyOutcome::Quarantined(QuarantineReason::NewerVersion(_)) => {
                    return Ok(newer(&head.asset));
                }
                SyncApplyOutcome::Quarantined(reason) => matches!(
                    reason,
                    QuarantineReason::UnknownAlbum(_)
                        | QuarantineReason::Rejected(RejectReason::WrongEpoch)
                ),
                SyncApplyOutcome::Applied(_) => false,
            };
            if waits {
                let reason = match failure.kind {
                    "not_admitted" => "not_admitted",
                    _ => "keys_unavailable",
                };
                return Ok(Step::Waits(reason, failure.message));
            }
            Err(failure)
        }
    }
}

/// The wait of an asset whose original is not on the server.
fn awaits_original() -> Step {
    Step::Waits(
        "awaiting_original",
        "the device that has the original has not uploaded it yet".to_owned(),
    )
}

/// The wait of an asset a newer version of Capsule wrote, in the library or in the feed.
fn newer(asset: &uuid::Uuid) -> Step {
    Step::Waits(
        "newer_version",
        format!("a newer version of Capsule wrote asset {asset}; update Capsule"),
    )
}

/// What a failure of the library itself means for the asset.
fn failed(asset: &uuid::Uuid, error: &LifecycleError) -> Result<Step, AssetRestoreFailure> {
    match error {
        LifecycleError::NewerVersion(_) => Ok(newer(asset)),
        error => Err(lifecycle_failure(error)),
    }
}

#[cfg(test)]
mod tests;

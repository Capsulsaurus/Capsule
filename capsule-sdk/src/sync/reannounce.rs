//! Re-announcing held manifests after a sync epoch change (#781).
//!
//! When the feed answers a cursor with `409 error.sync.cursor_stale`
//! ([`SyncError::is_stale_cursor`](super::SyncError::is_stale_cursor)), the server rebuilt this
//! library's index and may have lost rows. The client resyncs from zero, and then every asset it
//! holds that the resynced feed does not list, or lists behind what it holds, deletions
//! included, is **re-announced**: its chain-head provenance
//! record goes to `POST /v1/sync/reannounce`, manifests only, never bytes
//! ([Server Filesystem § Sync Epoch and Client Re-Announce]).
//!
//! Two pieces, so the orchestration is testable without a server:
//!
//! - [`behind`] is the pure walk: the held assets the feed does not list, or lists at a record
//!   the held chain has moved past, in the order held;
//! - [`batches`] cuts them into requests the server accepts, by count and by size;
//! - [`SyncConsumer::reannounce`] sends one batch through the generated operation.
//!
//! [`reannounce_behind`] is the three together. What the server answers is per manifest: a
//! `missing_blobs` answer is the caller's cue to re-upload through the transfer protocol, which
//! is the push path's to do, never this module's.
//!
//! [Server Filesystem § Sync Epoch and Client Re-Announce]: https://docs/design/filesystem/server/#sync-epoch-and-client-re-announce

use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::provenance::ProvenanceRecord;
use capsule_library::lifecycle::{LifecycleError, Workspace};
use tracing::instrument;

use super::{SyncConsumer, SyncError, SyncState, served_head};
use crate::rest;

/// The most manifests one request carries: half the server's per-request ceiling, so a server
/// that lowers it within reason still accepts a full batch.
pub const MAX_BATCH_MANIFESTS: usize = 32;

/// The most manifest bytes one request carries, before base64.
///
/// The route sits behind the server's bounded body cap (one mebibyte); base64 inflates by a
/// third and JSON adds a little, so half of it keeps every batch well under the cap.
pub const MAX_BATCH_BYTES: usize = 512 * 1024;

/// One asset the client holds: its id and its chain head's provenance record, the exact bytes
/// an upload sends as the `provenance` blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldManifest {
    /// The asset id, as the feed spells it.
    pub asset_id: String,
    /// The chain head's provenance record.
    pub manifest: Vec<u8>,
    /// The hashes of the records before the head: the heads a server that is behind would list.
    pub earlier: HashSet<Hash32>,
}

/// What the feed lists for an asset: its chain head, or `None` for an entry serving none.
pub type Listed<S> = HashMap<String, Option<Hash32>, S>;

/// What the server did with one re-announced manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReannounceOutcome {
    /// The server lacked the row, or held it behind this head, and now holds it, published at `sync_seq`.
    Restored {
        /// The position the restored row was published at, when the server reported one.
        sync_seq: Option<u64>,
    },
    /// The server already holds the row.
    AlreadyIndexed,
    /// The server's store lacks these blobs; re-upload them through the transfer protocol.
    MissingBlobs(Vec<String>),
    /// Refused, with the stable `error.sync.reannounce_*` code.
    Refused {
        /// The code the client localizes.
        code: String,
    },
}

/// One manifest's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReannounceResult {
    /// The asset the manifest names, when the server could read one.
    pub asset_id: Option<String>,
    /// What happened.
    pub outcome: ReannounceOutcome,
}

/// What to re-announce, in the order held: the assets `listed` does not name, and those it lists
/// at a record the held chain has moved past.
///
/// A deletion is one of them like any other head. An asset listed at a head the held chain does
/// not contain is one the server holds something newer or other for, and is not the client's to
/// push back.
#[must_use]
pub fn behind<'a, S: std::hash::BuildHasher>(
    held: &'a [HeldManifest],
    listed: &Listed<S>,
) -> Vec<&'a HeldManifest> {
    held.iter()
        .filter(|manifest| match listed.get(&manifest.asset_id) {
            None => true,
            Some(Some(head)) => manifest.earlier.contains(head),
            Some(None) => false,
        })
        .collect()
}

/// Cut `manifests` into requests of at most [`MAX_BATCH_MANIFESTS`] manifests and
/// [`MAX_BATCH_BYTES`] bytes, in order.
///
/// A single manifest larger than the byte budget rides alone: the server answers it (it is far
/// past any real manifest, so the answer is `malformed`), which is better than never sending it.
#[must_use]
pub fn batches<'a>(manifests: &[&'a HeldManifest]) -> Vec<Vec<&'a HeldManifest>> {
    let mut out: Vec<Vec<&HeldManifest>> = Vec::new();
    let mut current: Vec<&HeldManifest> = Vec::new();
    let mut bytes = 0_usize;
    for manifest in manifests {
        let size = manifest.manifest.len();
        if !current.is_empty()
            && (current.len() == MAX_BATCH_MANIFESTS || bytes + size > MAX_BATCH_BYTES)
        {
            out.push(std::mem::take(&mut current));
            bytes = 0;
        }
        bytes += size;
        current.push(manifest);
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

impl SyncConsumer {
    /// Re-announce one batch of manifests: `POST /v1/sync/reannounce`.
    ///
    /// One answer per manifest, in order. Refreshes once on a `401`, as a pull does.
    ///
    /// # Errors
    ///
    /// [`SyncError::Rejected`] with the server's code when it refused the request as a whole
    /// (an empty or oversized batch, a collaborator that could not answer, the protocol gate),
    /// [`SyncError::Transport`] when the request did not complete, and
    /// [`SyncError::MalformedManifest`] when the server answered a different number of results
    /// than manifests sent.
    #[instrument(skip(self, manifests), fields(manifests = manifests.len()))]
    pub async fn reannounce(
        &self,
        manifests: &[&HeldManifest],
    ) -> Result<Vec<ReannounceResult>, SyncError> {
        let body = rest::types::ReannounceRequest {
            manifests: manifests
                .iter()
                .map(|held| BASE64.encode(&held.manifest))
                .collect(),
        };
        let response = match self.call_reannounce(&body).await {
            Ok(response) => response,
            Err(error) if is_unauthenticated(&error) => match &self.auth {
                super::SyncAuth::Session(session) => {
                    tracing::info!("re-announce answered 401; refreshing once and retrying");
                    session.refresh().await?;
                    self.call_reannounce(&body).await.map_err(map_error)?
                }
                // A capability is refused here anyway (re-announce takes a session); its `401` is
                // as final as a static token's.
                super::SyncAuth::Static | super::SyncAuth::Signed { .. } => {
                    return Err(map_error(error));
                }
            },
            Err(error) => return Err(map_error(error)),
        };
        if response.results.len() != manifests.len() {
            return Err(SyncError::MalformedManifest(format!(
                "the server answered {} of {} re-announced manifests",
                response.results.len(),
                manifests.len()
            )));
        }
        Ok(response.results.into_iter().map(decode_result).collect())
    }

    #[allow(
        clippy::result_large_err,
        reason = "the error type is the generated client's"
    )]
    async fn call_reannounce(
        &self,
        body: &rest::types::ReannounceRequest,
    ) -> Result<rest::types::ReannounceResponse, rest::Error<rest::ReannounceManifestsError>> {
        Ok(self
            .client
            .reannounce_manifests(
                rest::ReannounceManifestsParamsRequired {
                    x_capsule_protocol: capsule_core::crypto::primitives::PROTOCOL_VERSION.into(),
                },
                body.clone(),
            )
            .await?
            .into_inner())
    }
}

/// Re-announce every held asset the server lacks or is [`behind`] on, batch by batch, and return each answer
/// paired with the asset the client sent it for.
///
/// # Errors
///
/// The first batch [`SyncConsumer::reannounce`] could not complete. Batches before it were
/// answered and their restores stand; re-running re-announces what is still unlisted, and the
/// server answers a restored asset `already_indexed`.
#[instrument(skip(consumer, held, listed), fields(held = held.len(), listed = listed.len()))]
pub async fn reannounce_behind<S: std::hash::BuildHasher>(
    consumer: &SyncConsumer,
    held: &[HeldManifest],
    listed: &Listed<S>,
) -> Result<Vec<(String, ReannounceResult)>, SyncError> {
    let pending = behind(held, listed);
    tracing::info!(
        behind = pending.len(),
        "re-announcing what the feed does not list or lists behind what is held"
    );
    let mut answers = Vec::with_capacity(pending.len());
    for batch in batches(&pending) {
        let results = consumer.reannounce(&batch).await?;
        answers.extend(batch.iter().map(|held| held.asset_id.clone()).zip(results));
    }
    Ok(answers)
}

/// Every asset `workspace` holds as a re-announcement sends it: its chain-head provenance record,
/// deleted assets included, with the records its chain has moved past.
///
/// The record is the chain head in the canonical CBOR the feed serves back as `manifest_cbor`
/// (the encoding an upload's `provenance` blob uses for the create, [`Workspace::upload_bundle`]),
/// so the server's chain head is its hash. Re-announce sends manifests only, so it never reads
/// an original.
///
/// # Errors
///
/// [`LifecycleError::Cbor`] when a record does not encode, which is a corrupt library.
pub fn held_manifests(workspace: &Workspace) -> Result<Vec<HeldManifest>, LifecycleError> {
    let mut held = Vec::new();
    for asset_id in workspace.asset_ids() {
        let Some(asset) = workspace.asset(&asset_id) else {
            continue;
        };
        let Some((head, before)) = asset.chain.records().split_last() else {
            continue;
        };
        let manifest = capsule_core::cbor::to_canonical_vec(head)
            .map_err(|e| LifecycleError::Cbor(format!("encoding the provenance record: {e}")))?;
        held.push(HeldManifest {
            asset_id: asset_id.to_string(),
            manifest,
            earlier: before.iter().map(ProvenanceRecord::record_hash).collect(),
        });
    }
    Ok(held)
}

/// What the whole feed lists, by asset: a **fresh** drain from the start through a scratch
/// [`SyncState`]. Comparing with the server's truth must neither advance nor depend on the
/// position a client's sync owns.
///
/// # Errors
///
/// The errors of [`SyncConsumer::pull_into`].
#[instrument(skip(consumer))]
pub async fn listed_heads(
    consumer: &SyncConsumer,
    page_size: u32,
) -> Result<Listed<std::hash::RandomState>, SyncError> {
    let mut state = SyncState::new();
    let mut listed = Listed::default();
    loop {
        let page = consumer.pull_into(&mut state, page_size).await?;
        if page.entries.is_empty() {
            return Ok(listed);
        }
        listed.extend(page.entries.iter().map(|entry| {
            (
                String::from_utf8_lossy(&entry.asset_id).into_owned(),
                served_head(entry),
            )
        }));
    }
}

/// Whether the route refused the credential.
fn is_unauthenticated(error: &rest::Error<rest::ReannounceManifestsError>) -> bool {
    matches!(
        error,
        rest::Error::Api(response)
            if matches!(response.inner(), rest::ReannounceManifestsError::Status401(_))
    )
}

/// Map the generated operation's error onto [`SyncError`], keeping the stable code.
fn map_error(error: rest::Error<rest::ReannounceManifestsError>) -> SyncError {
    use rest::ReannounceManifestsError as Refusal;
    match error {
        rest::Error::Api(response) => {
            let (code, message) = match response.into_inner() {
                Refusal::Status400(problem)
                | Refusal::Status401(problem)
                | Refusal::Status403(problem)
                | Refusal::Status408(problem)
                | Refusal::Status413(problem)
                | Refusal::Status415(problem)
                | Refusal::Status422(problem)
                | Refusal::Status425(problem)
                | Refusal::Status426(problem)
                | Refusal::Status503(problem) => (
                    Some(problem.code.clone()),
                    problem.detail.clone().unwrap_or_default(),
                ),
            };
            SyncError::Rejected { code, message }
        }
        other => SyncError::Transport(other.to_string()),
    }
}

/// One wire answer, as the SDK speaks it.
fn decode_result(result: rest::types::ReannounceResult) -> ReannounceResult {
    let outcome = match result.outcome {
        rest::types::ReannounceOutcome::Restored => ReannounceOutcome::Restored {
            sync_seq: result.sync_seq.into_option(),
        },
        rest::types::ReannounceOutcome::AlreadyIndexed => ReannounceOutcome::AlreadyIndexed,
        rest::types::ReannounceOutcome::MissingBlobs => {
            ReannounceOutcome::MissingBlobs(result.missing.into_iter().flatten().collect())
        }
        rest::types::ReannounceOutcome::Refused => ReannounceOutcome::Refused {
            code: result.code.into_option().unwrap_or_default(),
        },
    };
    ReannounceResult {
        asset_id: result.asset_id.into_option(),
        outcome,
    }
}

#[cfg(test)]
mod tests;

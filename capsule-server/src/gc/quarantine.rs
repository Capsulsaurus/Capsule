//! What leaves the quarantine, and when (#1370, #1598).
//!
//! A quarantined blob whose address an upload repaired is worth nothing after a while, so a
//! collection deletes it [`KEEP_REPAIRED`] after the repair. Any other may be the last copy of
//! something, so only an operator deletes it, with [`prune`].

use std::collections::BTreeMap;

use jiff::{SignedDuration, Timestamp};

use super::{CollectionContext, Mode};
use crate::blob::{BlobError, ContentAddress, QuarantinedBlob};
use crate::index::Loss;
use crate::store::StoreError;

/// How long the damaged bytes of a repaired address are kept.
pub const KEEP_REPAIRED: SignedDuration = SignedDuration::from_hours(30 * 24);

/// What a quarantined blob's address is to the server now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// An asset names it and no client has uploaded it again: these may be the only bytes.
    Lost,
    /// A client uploaded it again.
    Repaired,
    /// It is not on record as lost.
    Unrecorded,
}

impl Standing {
    /// The word a report uses.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lost => "lost",
            Self::Repaired => "repaired",
            Self::Unrecorded => "unrecorded",
        }
    }
}

/// What [`prune`] found, and deleted when it applied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    /// The blobs old enough, oldest first.
    pub chosen: Vec<(QuarantinedBlob, Standing)>,
    /// How many younger ones stay.
    pub younger: usize,
}

/// Delete the quarantined bytes of each address repaired [`KEEP_REPAIRED`] ago or longer, and
/// the record of its loss. Answers the addresses, which a dry run only lists.
pub(super) async fn release_repaired(
    context: &CollectionContext,
    now: Timestamp,
    mode: Mode,
) -> Result<Vec<ContentAddress>, StoreError> {
    let held = held(context).await?;
    let mut released = Vec::new();
    for loss in context.index().losses().await? {
        let Some(repaired_at) = loss.repaired_at else {
            continue;
        };
        if now.duration_since(repaired_at) < KEEP_REPAIRED {
            continue;
        }
        let blob = held.get(&loss.address);
        if mode.applies() {
            if blob.is_some() {
                context
                    .blobs
                    .discard_quarantined(&loss.address)
                    .await
                    .map_err(blob_failure)?;
            }
            // Last, so that a pass that dies between the two finds the blob again.
            context.index().forget_loss(&loss.address).await?;
        }
        if blob.is_some() {
            released.push(loss.address);
        }
    }
    Ok(released)
}

/// List the quarantined blobs held for `older_than` or longer, and delete them if `mode` applies.
///
/// # Errors
///
/// A store that cannot answer. The blobs deleted before it failed stay deleted.
#[tracing::instrument(skip(context), fields(mode = ?mode))]
pub async fn prune(
    context: &CollectionContext,
    older_than: SignedDuration,
    mode: Mode,
) -> Result<PruneReport, StoreError> {
    let now = context.clock.now();
    let losses: BTreeMap<ContentAddress, Loss> = context
        .index()
        .losses()
        .await?
        .into_iter()
        .map(|loss| (loss.address.clone(), loss))
        .collect();
    let mut report = PruneReport::default();
    for blob in held(context).await?.into_values() {
        if now.duration_since(blob.reason.at) < older_than {
            report.younger += 1;
            continue;
        }
        let standing = match losses.get(&blob.address) {
            Some(Loss {
                repaired_at: None, ..
            }) => Standing::Lost,
            Some(_) => Standing::Repaired,
            None => Standing::Unrecorded,
        };
        report.chosen.push((blob, standing));
    }
    report.chosen.sort_by_key(|(blob, _)| blob.reason.at);
    if mode.applies() {
        for (blob, standing) in &report.chosen {
            context
                .blobs
                .discard_quarantined(&blob.address)
                .await
                .map_err(blob_failure)?;
            tracing::warn!(
                address = %blob.address,
                standing = standing.as_str(),
                code = %blob.reason.code,
                quarantined_at = %blob.reason.at,
                "an operator deleted a quarantined blob"
            );
        }
    }
    Ok(report)
}

/// The quarantine, by address.
async fn held(
    context: &CollectionContext,
) -> Result<BTreeMap<ContentAddress, QuarantinedBlob>, StoreError> {
    Ok(context
        .blobs
        .quarantined()
        .await
        .map_err(blob_failure)?
        .into_iter()
        .map(|blob| (blob.address.clone(), blob))
        .collect())
}

/// The store could not answer.
fn blob_failure(error: BlobError) -> StoreError {
    StoreError::Unavailable {
        store: "blobs",
        detail: error.to_string(),
    }
}

#[cfg(test)]
mod tests;

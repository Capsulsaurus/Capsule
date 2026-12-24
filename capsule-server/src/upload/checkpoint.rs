//! The checkpoint check: a metadata update may release the records before it only when the
//! asset's owner signed that, over the chain held here ([Provenance — Checkpoints]).
//!
//! Every other lifecycle write is stored unread. This one makes the server let go of signed
//! records, so what it says is taken from the signed bytes and never from the envelope beside them.
//! A checkpoint that does not decode here, because a newer client wrote it, releases nothing.
//!
//! A release cannot be undone, so a record is released only when it was read and judged, and one
//! that cannot be read is kept. It does not refuse the checkpoint: that is already in the chain of
//! the owner's device, which could then never send another edit ([Superseded records]).
//!
//! [Provenance — Checkpoints]: https://github.com/Capsulsaurus/Capsule/blob/master/capsule-docs/src/content/docs/design/cryptography/provenance.md#checkpoints
//! [Superseded records]: https://github.com/Capsulsaurus/Capsule/blob/master/capsule-docs/src/content/docs/design/filesystem/server.md#uniform-opaque-blobs

use std::collections::BTreeSet;

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::provenance::{Action, AssetManifest, Checkpoint};
use capsule_core::crypto::verify_asset::verify_device_signature;

use super::UploadContext;
use crate::blob::{BlobError, BlobStore, ContentAddress};
use crate::index::{AssetRow, AssetState, Released};
use crate::ledger::manifest;
use crate::store::{AssetId, UserId};

/// What a checkpoint asks of a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// It is accepted, and the asset is live after it. Carries the records it releases.
    Releases(Released),
    /// It does not follow the records held here: the client's chain is stale.
    Stale,
    /// It may not release what it names. Carries what is wrong, for the log and the answer.
    Refused(&'static str),
}

/// A collaborator that could not answer.
#[derive(Debug, thiserror::Error)]
#[error("a checkpoint could not be judged: {0}")]
pub struct Unavailable(pub String);

fn address_of(hash: &Hash32) -> Result<ContentAddress, Unavailable> {
    ContentAddress::parse(&hash.to_hex())
        .map_err(|error| Unavailable(format!("a digest is not an address: {error}")))
}

/// One record of a checkpoint's run.
pub(crate) struct Replaced {
    pub(crate) address: ContentAddress,
    /// Whether the row holds it.
    held: bool,
    /// What it says, when the store has it and this build reads it.
    pub(crate) manifest: Option<AssetManifest>,
}

/// The run `checkpoint` stands for, as far as the store still has it, for an asset the index has no
/// row of; or `None` when it ends in the trash.
///
/// # Errors
///
/// [`Unavailable`] when the blob store could not answer.
pub(crate) async fn run_without_a_row(
    upload: &UploadContext,
    asset: &AssetId,
    checkpoint: &Checkpoint,
) -> Result<Option<Vec<Replaced>>, Unavailable> {
    let mut run = Vec::with_capacity(checkpoint.replaced.len());
    for hash in &checkpoint.replaced {
        let address = address_of(hash)?;
        run.push(Replaced {
            manifest: read(upload, asset, &address).await?,
            address,
            held: false,
        });
    }
    Ok((!ends_in_the_trash(false, &run)).then_some(run))
}

/// Judge `checkpoint`, carried by the update `manifest`, against the chain `row` holds. The
/// signature is the caller's to check.
///
/// The chain is followed by the links in the signed records, from the row's head back to the kept
/// record before the run. A record the row lists that is not on that path is not released.
///
/// # Errors
///
/// [`Unavailable`] when the blob store could not answer.
pub async fn judge(
    upload: &UploadContext,
    row: &AssetRow,
    manifest: &AssetManifest,
    checkpoint: &Checkpoint,
) -> Result<Verdict, Unavailable> {
    let Some(head) = row.chain_head.filter(|head| manifest.core.follows(head)) else {
        return Ok(Verdict::Stale);
    };
    let held: BTreeSet<&ContentAddress> = row.chain().collect();
    let mut run = Vec::with_capacity(checkpoint.replaced.len());
    let mut before = checkpoint.after;
    for hash in &checkpoint.replaced {
        let address = address_of(hash)?;
        let record = read(upload, &row.asset_id, &address).await?;
        if let Some(fault) = record.as_ref().and_then(|record| misplaced(record, before)) {
            return Ok(fault);
        }
        before = *hash;
        run.push(Replaced {
            held: *hash == head || held.contains(&address),
            address,
            manifest: record,
        });
    }

    let after = address_of(&checkpoint.after)?;
    let kept = match read(upload, &row.asset_id, &after).await? {
        Some(kept) if kept.core.is_replaceable() => {
            return Ok(Verdict::Refused("it does not follow a record that is kept"));
        }
        kept => kept.is_some() && held.contains(&after),
    };
    let mut missed = Vec::new();
    for record in &run {
        // Claimed, because a row under a hold is about to name it.
        if !record.held
            && record.manifest.is_some()
            && upload
                .blobs()
                .claim(&record.address)
                .await
                .map_err(|error| Unavailable(format!("claim a replaced manifest: {error}")))?
                .is_some()
        {
            missed.push(record.address.clone());
        }
    }
    let create = match row.chain().next() {
        Some(first) => read(upload, &row.asset_id, first).await?,
        None => None,
    }
    .filter(|first| first.core.action == Action::Create);
    if create
        .as_ref()
        .is_some_and(|create| create.core.created_by_user != manifest.core.created_by_user)
    {
        return Ok(Verdict::Refused("only the asset's owner signs one"));
    }
    if ends_in_the_trash(row.state == AssetState::Tombstoned, &run) {
        return Ok(Verdict::Refused("the asset is in the trash"));
    }

    let proven = kept && create.is_some();
    let (released, unjudged): (Vec<Replaced>, Vec<Replaced>) = run
        .into_iter()
        .filter(|record| record.held)
        .partition(|record| proven && record.manifest.is_some());
    if !unjudged.is_empty() {
        tracing::warn!(
            asset = %row.asset_id,
            kept = unjudged.len(),
            "a checkpoint stands for records that could not be judged; they are kept"
        );
    }
    Ok(Verdict::Releases(Released {
        onto: head,
        records: released.into_iter().map(|record| record.address).collect(),
        missed,
    }))
}

/// What is wrong with `record` where a run lists it after the record `before`.
fn misplaced(record: &AssetManifest, before: Hash32) -> Option<Verdict> {
    if !record.core.is_replaceable() {
        Some(Verdict::Refused("it names a record that is kept"))
    } else if record.core.prior_provenance_hash != Some(before) {
        Some(Verdict::Stale)
    } else {
        None
    }
}

/// Whether the run of `checkpoint` is linked as it lists it, as far as `blobs` has its records:
/// the part of [`judge`] that needs no row, for a replay that has to tell whether the index can
/// have taken it.
///
/// # Errors
///
/// [`BlobError`] when the blob store could not answer.
pub(crate) async fn is_linked(
    blobs: &dyn BlobStore,
    asset: &AssetId,
    checkpoint: &Checkpoint,
) -> Result<bool, BlobError> {
    let mut before = checkpoint.after;
    for hash in &checkpoint.replaced {
        if let Ok(address) = ContentAddress::parse(&hash.to_hex())
            && let Some(record) = record_at(blobs, asset, &address).await?
            && misplaced(&record, before).is_some()
        {
            return Ok(false);
        }
        before = *hash;
    }
    Ok(true)
}

/// Whether the asset is in the trash after the whole run, as far as that can be known.
///
/// The row may be behind, at a delete whose restore comes later in the run, so its own state
/// answers only for a run with nothing unknown after what the row holds. Where a record is neither
/// held nor readable the owner's signature answers: nobody makes a checkpoint of a trashed asset.
fn ends_in_the_trash(row_is_trashed: bool, run: &[Replaced]) -> bool {
    for record in run.iter().rev() {
        match record
            .manifest
            .as_ref()
            .map(|manifest| manifest.core.action)
        {
            Some(Action::Delete) => return true,
            Some(Action::TrashRestore) => return false,
            Some(_) => {}
            // The row was moved by it, and nothing since has changed the state.
            None => return record.held && row_is_trashed,
        }
    }
    row_is_trashed
}

/// Whether a device its `created_by_user` published signed `manifest`.
///
/// # Errors
///
/// [`Unavailable`] when the write authority could not answer.
pub async fn is_signed(
    upload: &UploadContext,
    manifest: &AssetManifest,
) -> Result<bool, Unavailable> {
    let user = UserId::new(manifest.core.created_by_user.to_string());
    let directory = upload
        .authority()
        .device_directory(&user)
        .await
        .map_err(|error| Unavailable(error.to_string()))?;
    Ok(directory.is_some_and(|directory| verify_device_signature(manifest, &directory).is_ok()))
}

/// The manifest of `asset` at `address`, or `None` when there is none there that this build
/// can read.
async fn read(
    upload: &UploadContext,
    asset: &AssetId,
    address: &ContentAddress,
) -> Result<Option<AssetManifest>, Unavailable> {
    record_at(upload.blobs(), asset, address)
        .await
        .map_err(|error| Unavailable(format!("read a held manifest: {error}")))
}

/// [`read`], from the store alone.
pub(crate) async fn record_at(
    blobs: &dyn BlobStore,
    asset: &AssetId,
    address: &ContentAddress,
) -> Result<Option<AssetManifest>, BlobError> {
    Ok(manifest::read(blobs, address)
        .await?
        .and_then(Result::ok)
        .filter(|manifest| manifest.core.file_id.to_string() == asset.as_str()))
}

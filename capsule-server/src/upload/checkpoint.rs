//! The checkpoint check: a metadata update may release the records before it only when the
//! asset's owner signed that, for exactly the records held here ([Provenance — Checkpoints]).
//!
//! Every other lifecycle write is stored unread. This one makes the server let go of signed
//! records, so what it says is taken from the signed bytes and never from the envelope beside them.
//! A record that does not decode here, because a newer client wrote it, releases nothing.
//!
//! [Provenance — Checkpoints]: https://github.com/Capsulsaurus/Capsule/blob/master/capsule-docs/src/content/docs/design/cryptography/provenance.md#checkpoints

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::provenance::{Action, AssetManifest, Checkpoint};
use capsule_core::crypto::verify_asset::verify_device_signature;

use super::UploadContext;
use crate::blob::ContentAddress;
use crate::index::{AssetRow, Released};
use crate::ledger::manifest;
use crate::store::UserId;

/// What a checkpoint asks of a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The records it releases, for the index to find where they were read.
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

/// Judge `checkpoint`, carried by the update `manifest`, against the records `row` holds. The
/// signature is the caller's to check.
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
    let chain: Vec<&ContentAddress> = row.chain().collect();
    let after = address_of(&checkpoint.after)?;
    let Some(at) = chain.iter().rposition(|held| **held == after) else {
        return Ok(Verdict::Stale);
    };
    let run = &chain[at + 1..];
    let replaced = checkpoint
        .replaced
        .iter()
        .map(address_of)
        .collect::<Result<Vec<_>, _>>()?;
    if run.len() > replaced.len()
        || run
            .iter()
            .zip(&replaced)
            .any(|(held, named)| *held != named)
    {
        return Ok(Verdict::Stale);
    }

    let (Some(create), Some(kept)) = (
        read(upload, chain[0]).await?,
        read(upload, chain[at]).await?,
    ) else {
        return Ok(Verdict::Refused("the record it follows cannot be read"));
    };
    if create.core.action != Action::Create
        || create.core.created_by_user != manifest.core.created_by_user
    {
        return Ok(Verdict::Refused("only the asset's owner signs one"));
    }
    if kept.core.is_replaceable() {
        return Ok(Verdict::Refused("it does not follow a record that is kept"));
    }
    let mut records = Vec::with_capacity(run.len());
    for held in run {
        match read(upload, held).await? {
            Some(record) if record.core.is_replaceable() => records.push(record),
            _ => return Ok(Verdict::Refused("it names a record that is kept")),
        }
    }
    let trash = |record: &&AssetManifest| {
        matches!(record.core.action, Action::Delete | Action::TrashRestore)
    };
    if records
        .iter()
        .rev()
        .find(trash)
        .is_some_and(|last| last.core.action == Action::Delete)
    {
        return Ok(Verdict::Refused("the asset is in the trash"));
    }
    Ok(Verdict::Releases(Released {
        after,
        records: run.iter().map(|held| (*held).clone()).collect(),
    }))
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

/// The manifest at `address`, or `None` when it is gone or this build cannot read it.
async fn read(
    upload: &UploadContext,
    address: &ContentAddress,
) -> Result<Option<AssetManifest>, Unavailable> {
    let read = manifest::read(upload.blobs(), address)
        .await
        .map_err(|error| Unavailable(format!("read a held manifest: {error}")))?;
    Ok(read.and_then(Result::ok))
}

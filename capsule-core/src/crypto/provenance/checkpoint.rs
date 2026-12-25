//! The checkpoint: a signed list of the records a chain no longer needs a server to keep
//! (SSoT: [Cryptography — Provenance § Checkpoints]).
//!
//! It is a field of a `metadata-update` and not an action of its own. The update seals the live
//! metadata again, so the newest sidecar stays bound to a record that is kept, and a reader older
//! than the field reads an ordinary edit.
//!
//! [Cryptography — Provenance § Checkpoints]: https://docs/design/cryptography/provenance/#checkpoints

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::action::Action;
use super::continuity::MAX_HISTORY_RECORDS;
use super::record::{ChainError, ProvenanceChain, ProvenanceRecord};
use crate::crypto::hash::Hash32;

/// How many records a chain gathers since the last kept one before its owner's client replaces them.
pub const CHECKPOINT_AFTER: usize = 64;

/// The run of records a checkpoint stands for.
///
/// It holds these two keys and no other: a reader refuses a third, so what is added later goes
/// beside it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    /// The kept record before the run: the create, a replace, or the checkpoint before this one.
    pub after: Hash32,
    /// The record hashes of the run, oldest first. The last is the record this one follows.
    pub replaced: Vec<Hash32>,
}

impl Checkpoint {
    /// Whether it is one a record following `prior` can carry: a run that ends there, names no
    /// record twice, and is no longer than a chain a reader walks.
    pub(super) fn well_formed(&self, prior: Option<Hash32>) -> bool {
        let named: BTreeSet<&[u8; 32]> = self
            .replaced
            .iter()
            .chain([&self.after])
            .map(Hash32::as_bytes)
            .collect();
        self.replaced.len() <= MAX_HISTORY_RECORDS
            && self.replaced.last() == prior.as_ref()
            && prior.is_some()
            && named.len() == self.replaced.len() + 1
    }
}

impl ProvenanceRecord {
    /// Whether a checkpoint may stand for this record: an edit, a delete or a restore. The create,
    /// a replace and a checkpoint are kept for good, and so is an action added later.
    #[must_use]
    pub fn is_replaceable(&self) -> bool {
        self.manifest.core.is_replaceable()
    }
}

impl super::ManifestCore {
    /// [`ProvenanceRecord::is_replaceable`], of the manifest in it.
    #[must_use]
    pub fn is_replaceable(&self) -> bool {
        self.checkpoint.is_none()
            && matches!(
                self.action,
                Action::MetadataUpdate | Action::Delete | Action::TrashRestore
            )
    }

    /// Whether the record with this manifest comes after the record `head` in its chain, as far as
    /// it says itself: it names it as the one before, or its checkpoint stands for it.
    #[must_use]
    pub fn follows(&self, head: &Hash32) -> bool {
        self.predecessors().any(|earlier| earlier == *head)
    }

    /// The records this manifest names as earlier ones of its chain.
    pub fn predecessors(&self) -> impl Iterator<Item = Hash32> {
        let checkpoint = self.checkpoint.as_ref();
        checkpoint
            .map(|checkpoint| checkpoint.after)
            .into_iter()
            .chain(
                checkpoint
                    .into_iter()
                    .flat_map(|checkpoint| checkpoint.replaced.iter().copied()),
            )
            .chain(self.prior_provenance_hash)
    }

    /// The record before this one that a server still keeps, which is where a walk back goes on:
    /// the one before the run a checkpoint stands for, or simply the one before.
    #[must_use]
    pub fn kept_prior(&self) -> Option<Hash32> {
        self.checkpoint
            .as_ref()
            .map_or(self.prior_provenance_hash, |checkpoint| {
                Some(checkpoint.after)
            })
    }
}

impl ProvenanceChain {
    /// The checkpoint the next edit of this chain carries when `user` signs it, or `None` while
    /// none is due.
    ///
    /// Only the account that created the asset makes one, and never while the asset is in the
    /// trash: the delete it would stand for still has a window that somebody has to read.
    #[must_use]
    pub fn due_checkpoint(&self, user: Uuid) -> Option<Checkpoint> {
        let records = self.records();
        let owner = records.first()?.manifest.core.created_by_user;
        let kept = records
            .iter()
            .rposition(|record| !record.is_replaceable())?;
        let run = &records[kept + 1..];
        let due = owner == user
            && (CHECKPOINT_AFTER + 1..=MAX_HISTORY_RECORDS).contains(&run.len())
            && trashed_by(records).is_none();
        due.then(|| Checkpoint {
            after: records[kept].record_hash(),
            replaced: run.iter().map(ProvenanceRecord::record_hash).collect(),
        })
    }
}

/// Whether the asset is in the trash after `records`, oldest first, and the delete that put it
/// there. A checkpoint is only made of an asset that is not, so it answers for the records it
/// stands for, whether or not they are among these.
#[must_use]
pub fn trashed_by(records: &[ProvenanceRecord]) -> Option<&ProvenanceRecord> {
    records
        .iter()
        .rev()
        .find(|record| {
            let core = &record.manifest.core;
            core.checkpoint.is_some()
                || matches!(core.action, Action::Delete | Action::TrashRestore)
        })
        .filter(|record| record.manifest.core.action == Action::Delete)
}

/// Judge `checkpoint`, carried by `record`, against the records held before it, and answer how many
/// records of the chain come before it, held or not.
///
/// The held records after [`Checkpoint::after`] have to be the start of the run, in its order. A
/// reader that holds them all so checks the whole list; one that holds some of them checks those,
/// and a held record the list leaves out is refused.
pub(super) fn judge(
    checkpoint: &Checkpoint,
    record: &ProvenanceRecord,
    before: &[ProvenanceRecord],
    depths: &[u64],
) -> Result<u64, ChainError> {
    let core = &record.manifest.core;
    let owner = before.first().map(|r| r.manifest.core.created_by_user);
    if core.action != Action::MetadataUpdate
        || owner != Some(core.created_by_user)
        || !checkpoint.well_formed(record.prior_provenance_hash)
    {
        return Err(ChainError::BadCheckpoint);
    }
    let kept = before
        .iter()
        .rposition(|held| held.record_hash() == checkpoint.after)
        .ok_or(ChainError::BrokenLink)?;
    let run = &before[kept + 1..];
    if run.len() > checkpoint.replaced.len()
        || run
            .iter()
            .zip(&checkpoint.replaced)
            .any(|(held, named)| held.record_hash() != *named)
    {
        return Err(ChainError::BrokenLink);
    }
    let whole = run.len() == checkpoint.replaced.len();
    if before[kept].is_replaceable()
        || !run.iter().all(ProvenanceRecord::is_replaceable)
        || (whole && trashed_by(before).is_some())
    {
        return Err(ChainError::BadCheckpoint);
    }
    Ok(depths[kept] + checkpoint.replaced.len() as u64)
}

#[cfg(test)]
mod tests;

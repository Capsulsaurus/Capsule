//! The chain a replay has reached, and the others the ledger leaves possible.
//!
//! The ledger holds a write before the index answers, so an entry with no recorded position may be
//! one the index refused, one it never saw, or one it took. The replay follows the first that chains
//! and keeps the rest. A write with a recorded position settles it: the index took that write, so it
//! had what the write says it follows, and any other branch was never in the row.
//!
//! What a rebuilt row holds is therefore read back from its head along what each record follows, and
//! never gathered in ledger order. Nothing here reads a store.

use std::collections::BTreeSet;

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::provenance::{Checkpoint, ManifestCore};
use jiff::Timestamp;

use crate::blob::ContentAddress;
use crate::index::{AssetState, NamedBlobs};
use crate::ledger::directory::Refusal;

/// What the ledger and the store say of whether the index took a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Taken {
    /// It did: the entry has a position.
    Yes,
    /// Nothing says. The first such write that chains leads.
    Unknown,
    /// Nothing says, and it reads as one the index refused. It never leads, but a later write that
    /// the index did take can turn out to follow it.
    Unlikely,
}

/// What one record does to the row that takes it.
#[derive(Debug, Clone)]
pub(super) struct Record {
    pub(super) address: ContentAddress,
    /// The chain-head hash, when the ledger recorded one.
    pub(super) hash: Option<Hash32>,
    pub(super) size: u64,
    pub(super) amk_version: u64,
    /// The original and the metadata blob the row is pointed at, each when this record moves it.
    pub(super) names: NamedBlobs,
    /// The state it leaves the asset in with its retention floor, when it moves that.
    pub(super) state: Option<(AssetState, Option<Timestamp>)>,
    pub(super) checkpoint: Option<Checkpoint>,
    /// Blobs it names that the store does not hold.
    pub(super) dangling: Vec<ContentAddress>,
    /// Why its device signature is not vouched for.
    pub(super) refusal: Option<Refusal>,
    /// When the server took it, for a lifecycle write.
    pub(super) at: Option<Timestamp>,
}

/// The row after one record.
#[derive(Debug)]
pub(super) struct Step {
    parent: Option<usize>,
    pub(super) address: ContentAddress,
    pub(super) hash: Option<Hash32>,
    pub(super) size: u64,
    pub(super) amk_version: u64,
    pub(super) names: NamedBlobs,
    pub(super) state: Option<(AssetState, Option<Timestamp>)>,
    pub(super) checkpoint: Option<Checkpoint>,
    pub(super) dangling: Vec<ContentAddress>,
    pub(super) refusal: Option<Refusal>,
    pub(super) at: Option<Timestamp>,
    /// Whether a record up to here has no recorded position.
    pub(super) unresolved: bool,
    /// Whether a purge emptied the row here, so that it references nothing up to this step.
    emptied: bool,
    /// Whether the index is known to have taken the record.
    settled: bool,
}

/// The records of one asset, as a tree of what follows what.
#[derive(Debug, Default)]
pub(super) struct Lineage {
    steps: Vec<Step>,
    /// The head the replay has reached.
    at: Option<usize>,
    /// Every step the live row may be at: the last settled one and those tried since, oldest first.
    open: Vec<usize>,
    /// What the checkpoints the index is known to have taken stand for.
    released: BTreeSet<Hash32>,
}

impl Lineage {
    /// The head the replay has reached.
    pub(super) fn head(&self) -> Option<&Step> {
        self.at.map(|at| &self.steps[at])
    }

    /// Whether the index is known to have taken a checkpoint that stands for `address`.
    pub(super) fn released(&self, address: &ContentAddress) -> bool {
        Hash32::from_hex(address.as_str()).is_ok_and(|hash| self.released.contains(&hash))
    }

    /// The records of the head's chain that the row references, oldest first and the head last.
    pub(super) fn chain(&self) -> Vec<&Step> {
        let mut chain: Vec<&Step> = self
            .at
            .into_iter()
            .flat_map(|at| self.back_from(at))
            .map(|at| &self.steps[at])
            .take_while(|step| !step.emptied)
            .collect();
        chain.reverse();
        chain
    }

    /// The records of the head's chain that no directory vouches for, oldest first.
    pub(super) fn refused(&self) -> Vec<(ContentAddress, Refusal)> {
        let mut refused: Vec<_> = self
            .at
            .into_iter()
            .flat_map(|at| self.back_from(at))
            .filter_map(|at| {
                let step = &self.steps[at];
                Some((step.address.clone(), step.refusal?))
            })
            .collect();
        refused.reverse();
        refused
    }

    /// `from` and every step before it in its chain, newest first.
    fn back_from(&self, from: usize) -> impl Iterator<Item = usize> {
        std::iter::successors(Some(from), |at| self.steps[*at].parent)
    }

    fn holds(&self, from: usize, hash: &Hash32) -> bool {
        self.back_from(from)
            .any(|at| self.steps[at].hash.as_ref() == Some(hash))
    }

    /// Whether `hash` is a write already replayed, so that it is not applied again.
    ///
    /// `proven` says that the index answered this entry with a position. It then holds the record,
    /// and the chains without it are ruled out.
    pub(super) fn repeats(&mut self, hash: &Hash32, proven: bool) -> bool {
        let Some(at) = self.at else { return false };
        if !proven {
            let tried = |step: &usize| self.steps[*step].hash.as_ref() == Some(hash);
            return self.holds(at, hash) || self.open.iter().any(tried);
        }
        let holding: Vec<usize> = self
            .open
            .iter()
            .copied()
            .filter(|step| self.holds(*step, hash))
            .collect();
        let Some(newest) = holding.last().copied() else {
            return self.released.contains(hash);
        };
        if !holding.contains(&at) {
            self.at = Some(newest);
        }
        self.open = holding;
        true
    }

    /// The step a write carrying `core` goes on from, or `None` when the index refused it because
    /// it follows nothing the row can have been at.
    ///
    /// A `proven` write was not refused. Where what it follows is unknown, because a record between
    /// was not usable, it goes on from the head, and not from a checkpoint that stands for the
    /// write itself: that one was not in the row when the index took this.
    pub(super) fn parent(&self, core: &ManifestCore, hash: &Hash32, proven: bool) -> Option<usize> {
        let head = self.at?;
        let follows = |at: &usize| {
            let before = self.steps[*at].hash.as_ref();
            before.is_some_and(|before| core.follows(before))
        };
        if follows(&head) {
            return Some(head);
        }
        if let Some(at) = self.open.iter().rev().copied().find(follows) {
            return Some(at);
        }
        let replaced = self
            .back_from(head)
            .take_while(|at| !self.steps[*at].settled)
            .filter_map(|at| self.steps[at].checkpoint.as_ref())
            .any(|checkpoint| checkpoint.replaced.contains(hash));
        let base = self.open.first().copied().filter(|_| replaced);
        proven.then_some(base.unwrap_or(head))
    }

    /// The head, as the step a record goes on from.
    pub(super) fn reached(&self) -> Option<usize> {
        self.at
    }

    /// Add `record` after `parent`. It becomes the head when the index took it, or may have and it
    /// follows the head.
    pub(super) fn take(&mut self, parent: Option<usize>, record: Record, taken: Taken) {
        let before = parent.map(|parent| &self.steps[parent]);
        let mut names = before.map_or_else(NamedBlobs::default, |step| step.names.clone());
        names.original = record.names.original.or(names.original);
        names.metadata = record.names.metadata.or(names.metadata);
        let step = Step {
            parent,
            state: record.state.or(before.and_then(|step| step.state)),
            at: record.at.or(before.and_then(|step| step.at)),
            unresolved: taken != Taken::Yes || before.is_some_and(|step| step.unresolved),
            address: record.address,
            hash: record.hash,
            size: record.size,
            amk_version: record.amk_version,
            names,
            checkpoint: record.checkpoint,
            dangling: record.dangling,
            refusal: record.refusal,
            emptied: false,
            settled: false,
        };
        let leads = taken == Taken::Unknown && parent == self.at;
        let added = self.push(step);
        if taken == Taken::Yes {
            self.settle(added);
        } else {
            self.open.push(added);
            if leads {
                self.at = Some(added);
            }
        }
    }

    /// End every reference, as a confirmed retention purge does, and answer whether it did.
    ///
    /// The index purged, so the asset was in the trash: a restore the ledger holds without a
    /// position before this was refused.
    pub(super) fn purge(&mut self) -> bool {
        let trashed = |at: &usize| {
            let state = self.steps[*at].state;
            state.is_some_and(|(state, _)| state == AssetState::Tombstoned)
        };
        let Some(head) = self.at else { return true };
        let candidates = std::iter::once(head).chain(self.open.iter().rev().copied());
        let Some(at) = candidates.into_iter().find(trashed) else {
            return false;
        };
        self.settle(at);
        let step = &self.steps[at];
        let emptied = Step {
            parent: Some(at),
            address: step.address.clone(),
            hash: step.hash,
            size: step.size,
            amk_version: step.amk_version,
            names: step.names.clone(),
            state: step.state,
            checkpoint: None,
            dangling: Vec::new(),
            refusal: None,
            at: step.at,
            unresolved: step.unresolved,
            emptied: true,
            settled: false,
        };
        let added = self.push(emptied);
        self.settle(added);
        true
    }

    fn push(&mut self, step: Step) -> usize {
        self.steps.push(step);
        self.steps.len() - 1
    }

    /// The index is known to have been at `at`: nothing beside its chain was in the row.
    fn settle(&mut self, at: usize) {
        let mut next = Some(at);
        while let Some(step) = next.map(|at| &mut self.steps[at])
            && !step.settled
        {
            step.settled = true;
            let replaced = step.checkpoint.iter().flat_map(|run| &run.replaced);
            self.released.extend(replaced.copied());
            next = step.parent;
        }
        self.at = Some(at);
        self.open = vec![at];
    }
}

#[cfg(test)]
mod tests;

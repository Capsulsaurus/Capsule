//! Making this device's edits again on the record the server accepted (SSoT: [Merge rules —
//! Register order]).
//!
//! Another device's record was accepted where this one signed its own: the feed serves a record
//! that chains onto one held here, but not onto the head. The held chain is cut back to the last
//! record both share, the accepted records follow it, and what this device did since is done
//! again, in new records, on top of them.
//!
//! What this device signed under an epoch that closed before the server was sent it is made again the
//! same way, on the record the server holds ([`Workspace::sign_unsent_again`]).
//!
//! [Merge rules — Register order]: https://docs/design/metadata/merge/#register-order

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::provenance::{Action, ProvenanceChain, ProvenanceRecord};
use capsule_core::sidecar::Fork;
use capsule_core::sidecar::sidecar_v1::SidecarV1;
use jiff::Timestamp;
use uuid::Uuid;

use super::provenance::Deletion;
use super::sync_apply::{Adoption, RemoteAssetFacts, RemoteHead, SyncApplyOutcome, too_deep};
use super::{LifecycleError, Result, SealedMetadata, StackPlacement, Workspace, asset_is_deleted};

/// The asset at the accepted record, and what this device had done apart from it.
struct Accepted {
    chain: ProvenanceChain,
    sidecar: SidecarV1,
    fork: Fork,
    /// Whether this device had signed any record past the last shared one.
    had_own: bool,
    /// This device's last delete or restore past the last shared record.
    trashing: Option<(Action, Option<Deletion>)>,
}

impl Workspace {
    /// Place `accepted`, verified records that follow one another and end at the one of `facts`,
    /// onto the held chain of their asset, at the record the first of them names. This device's
    /// own records past that point are replaced: the edits in them are merged into the accepted
    /// sidecar and signed again, and a delete or restore is signed again where it still changes
    /// anything. [`Adoption::Diverged`], with nothing written, where that cannot be done.
    #[tracing::instrument(level = "debug", skip_all, fields(asset_id = %facts.asset_id, records = accepted.len()))]
    pub(super) fn rebase_held(
        &mut self,
        accepted: Vec<ProvenanceRecord>,
        facts: &RemoteAssetFacts,
        metadata_blob: &[u8],
    ) -> Result<Adoption> {
        let Some(accepted) = self.accepted_onto_held(accepted, facts, metadata_blob)? else {
            return Ok(Adoption::Diverged);
        };
        self.keep_create_metadata_blob(&facts.asset_id)?;
        let before = self.assets[&facts.asset_id].clone();
        let rebased = self.make_again(accepted, facts, metadata_blob);
        if rebased.is_err() {
            tracing::warn!("rebase: a write failed; the held state stands");
            self.assets.insert(facts.asset_id, before);
            return rebased;
        }
        self.withdraw_replaced(&facts.asset_id, before.chain.records())?;
        rebased
    }

    /// Sign this device's records of `asset_id` past `server_head` again under the album's current
    /// epoch, when one of them was signed under an epoch that closed since. A server takes nothing
    /// below an album's newest epoch, and another device would hold it for the user, so what the
    /// server was never sent goes to it as the author's word of today. The edits become one record,
    /// and a delete or restore another. Answers how many records were signed.
    ///
    /// Nothing is signed for an asset this library no longer holds, a head its chain does not hold,
    /// a record of another device or that replaces the original, or an album this device cannot
    /// write to. The chain stands then.
    ///
    /// # Errors
    ///
    /// The failure of the signature or the write. The held chain stands then too.
    #[tracing::instrument(skip(self))]
    pub fn sign_unsent_again(&mut self, asset_id: &Uuid, server_head: Hash32) -> Result<usize> {
        let Some(asset) = self.assets.get(asset_id) else {
            return Ok(0);
        };
        let records = asset.chain.records();
        let Some(position) = records
            .iter()
            .position(|record| record.record_hash() == server_head)
        else {
            return Ok(0);
        };
        let (kept, unsent) = records.split_at(position + 1);
        let album = self.album(&asset.album_id)?;
        let epoch = album.current_epoch;
        if unsent
            .iter()
            .all(|record| record.manifest.core.amk_version.0 >= epoch)
        {
            return Ok(0);
        }
        if !self.are_own_edits(unsent) || album.write_tier_signer().is_err() {
            tracing::warn!(
                epoch,
                "records of a closed epoch cannot be signed again here; they stand"
            );
            return Ok(0);
        }
        let chain = ProvenanceChain::of(kept.iter().cloned())
            .map_err(|e| LifecycleError::Cbor(format!("chain: {e}")))?;
        let edited = unsent
            .iter()
            .any(|record| record.manifest.core.action == Action::MetadataUpdate)
            .then(|| asset.sidecar.sealed_after(chain.depth()));
        // The server counts a delete's window from its receipt, so the delete asks for as long as it
        // did, and not for what is left of it.
        let window = unsent
            .iter()
            .rev()
            .find_map(|record| record.manifest.core.retention_window());
        let mut trashing = last_trashing(unsent);
        if let Some((_, Some(deletion))) = &mut trashing
            && let Some(until) = window.and_then(|w| Timestamp::now().checked_add(w).ok())
        {
            deletion.until = until.to_string();
        }
        let before = asset.clone();
        self.assets.change(asset_id, |asset| asset.chain = chain);
        match self.sign_on_head(asset_id, edited, trashing) {
            Ok(signed) => {
                tracing::info!(
                    epoch,
                    replaced = before.chain.records().len() - position - 1,
                    signed,
                    "records of a closed epoch signed again under the current one"
                );
                self.withdraw_replaced(asset_id, before.chain.records())?;
                Ok(signed)
            }
            Err(error) => {
                tracing::warn!(%error, "signing again failed; the held chain stands");
                self.assets.insert(*asset_id, before);
                Err(error)
            }
        }
    }

    /// Whether every one of `records` is an edit, delete or restore this device signed.
    fn are_own_edits(&self, records: &[ProvenanceRecord]) -> bool {
        records.iter().all(|record| {
            let core = &record.manifest.core;
            core.created_by_device == self.account.device.device_id
                && matches!(
                    core.action,
                    Action::MetadataUpdate | Action::Delete | Action::TrashRestore
                )
        })
    }

    /// Everything [`rebase_held`](Self::rebase_held) needs, checked and without a write; `None`
    /// where the records cannot be placed.
    fn accepted_onto_held(
        &self,
        accepted: Vec<ProvenanceRecord>,
        facts: &RemoteAssetFacts,
        metadata_blob: &[u8],
    ) -> Result<Option<Accepted>> {
        let held = &self.assets[&facts.asset_id];
        let device = self.account.device.device_id;
        let refused = |why: &str| {
            tracing::warn!(why, "rebase: the held chain stands");
            Ok(None)
        };
        let first = accepted.first().map(|record| &record.manifest.core);
        let records = held.chain.records();
        let Some(shared) = records
            .iter()
            .rposition(|r| first.is_some_and(|first| first.follows(&r.record_hash())))
            .map(|position| position + 1)
        else {
            return refused("the record names a prior this device does not hold");
        };
        let (kept, own) = records.split_at(shared);
        if !self.are_own_edits(own) {
            return refused("a held record it would replace is not an edit of this device");
        }
        let held_original = records.last().map(|r| r.manifest.core.ciphertext_hash);
        if held.album_id != facts.album_id || held_original != Some(facts.ciphertext_hash) {
            return refused("the album or the original is another");
        }

        let chain = match ProvenanceChain::of(kept.iter().cloned().chain(accepted)) {
            Ok(chain) => chain,
            Err(error) => {
                return refused(&format!("the accepted records do not follow it: {error}"));
            }
        };
        // The accepted sidecar: the entry's, or the live one an earlier record binds.
        let Some((position, binding)) = chain
            .records()
            .iter()
            .enumerate()
            .rev()
            .find(|(_, r)| r.manifest.core.action.binds_metadata_blob())
        else {
            return refused("no accepted record binds a metadata blob");
        };
        let sidecar =
            match self.open_sidecar(&facts.album_id, &binding.manifest.core, metadata_blob)? {
                Ok(sidecar) => sidecar,
                Err(outcome) => {
                    tracing::warn!(?outcome, "rebase: the accepted metadata does not open");
                    return refused("the accepted metadata is not here");
                }
            };
        let depth = chain.depth_of(position).unwrap_or(0);
        if too_deep(&sidecar, depth).is_some() {
            return refused("the accepted metadata is deeper than its record");
        }
        let trashing = last_trashing(own);
        Ok(Some(Accepted {
            fork: Fork {
                shared: held.chain.depth_of(shared - 1).unwrap_or(0),
                accepted: chain.depth(),
                device,
            },
            had_own: !own.is_empty(),
            chain,
            sidecar,
            trashing,
        }))
    }

    /// Move the held asset to `accepted` and sign what this device did on top of it.
    fn make_again(
        &mut self,
        accepted: Accepted,
        facts: &RemoteAssetFacts,
        metadata_blob: &[u8],
    ) -> Result<Adoption> {
        let asset_id = facts.asset_id;
        let Accepted {
            chain,
            sidecar,
            fork,
            had_own,
            trashing,
        } = accepted;
        let edited = self.assets.change(&asset_id, |asset| {
            let merged = had_own.then(|| sidecar.with_unaccepted(&asset.sidecar, fork));
            let edited = merged.filter(|merged| *merged != sidecar);
            asset.chain = chain;
            asset.metadata_blob = SealedMetadata::new(metadata_blob.to_vec());
            asset.sidecar = sidecar;
            let sidecar = edited.as_ref().unwrap_or(&asset.sidecar);
            if let Some(membership) = sidecar.stack_membership.get() {
                asset.stack = membership.as_ref().map(StackPlacement::from_membership);
            }
            edited
        });
        let edited = edited.ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;

        let signed = self.sign_on_head(&asset_id, edited, trashing)?;
        tracing::info!(
            shared = fork.shared,
            accepted = fork.accepted,
            signed,
            "rebase: this device's edits made again on the accepted record"
        );
        Ok(if had_own {
            Adoption::Rebased
        } else {
            Adoption::Advanced
        })
    }

    /// Sign the sidecar `edited` and then `trashing`, where it still changes anything, on the head
    /// `asset_id` has now, and write the asset. Answers how many records that took.
    fn sign_on_head(
        &mut self,
        asset_id: &Uuid,
        edited: Option<SidecarV1>,
        trashing: Option<(Action, Option<Deletion>)>,
    ) -> Result<usize> {
        let mut signed = 0;
        if let Some(edited) = edited {
            let next = self.next_state(asset_id, Action::MetadataUpdate, None, move |s, _| {
                *s = edited;
            })?;
            self.assets.insert(*asset_id, next);
            signed += 1;
        }
        if let Some((action, deletion)) = trashing
            && asset_is_deleted(&self.assets[asset_id]) != (action == Action::Delete)
        {
            let next = self.next_state(asset_id, action, deletion, |_, _| {})?;
            self.assets.insert(*asset_id, next);
            signed += 1;
        }
        // Every record in one write: a crash leaves the held chain, or this one whole.
        self.commit_states(vec![self.assets[asset_id].clone()])?;
        Ok(signed)
    }

    /// [`adopt_remote_history`](Self::adopt_remote_history) of an asset held here whose chain the
    /// entry's `record` does not follow: the records of `history` past the newest one held are
    /// verified, each against the one before it, and placed with `record` behind them.
    pub(super) fn adopt_remote_gap(
        &mut self,
        entry: RemoteHead<'_>,
        facts: Box<RemoteAssetFacts>,
        record: ProvenanceRecord,
        history: &[Vec<u8>],
    ) -> Result<(SyncApplyOutcome, Option<Adoption>)> {
        let diverged = |facts| Ok((SyncApplyOutcome::Applied(facts), Some(Adoption::Diverged)));
        let held: Vec<Hash32> = self.assets[&facts.asset_id]
            .chain
            .records()
            .iter()
            .map(ProvenanceRecord::record_hash)
            .collect();
        // Records are named by the hash of their bytes, so finding the newest one held verifies
        // nothing about the others and needs to: only those after it are used.
        let mut shared = None;
        for (position, bytes) in history.iter().enumerate() {
            if let Ok(record) = ProvenanceRecord::decode(bytes)
                && held.contains(&record.record_hash())
            {
                shared = Some((position, record.record_hash()));
            }
        }
        let Some((position, mut head)) = shared else {
            tracing::warn!("sync-adopt: the fetched history shares no record with the held chain");
            return diverged(facts);
        };
        let mut records = Vec::with_capacity(history.len() - position);
        for bytes in &history[position + 1..] {
            let record = match self.check_record(entry.album_id, bytes, None, Some(head))? {
                Ok(record) => record,
                Err(refused) => return Ok((refused, None)),
            };
            if record.asset_id != facts.asset_id {
                tracing::warn!(stray = %record.asset_id, "sync-adopt: the fetched history names another asset");
                return diverged(facts);
            }
            head = record.record_hash();
            records.push(record);
        }
        if !record.manifest.core.follows(&head) {
            tracing::warn!("sync-adopt: the entry does not follow the fetched history");
            return diverged(facts);
        }
        records.push(record);
        let adoption = self.rebase_held(records, &facts, entry.metadata_blob)?;
        Ok((SyncApplyOutcome::Applied(facts), Some(adoption)))
    }
}

/// The last delete or restore in `records`.
fn last_trashing(records: &[ProvenanceRecord]) -> Option<(Action, Option<Deletion>)> {
    records
        .iter()
        .rev()
        .map(|record| &record.manifest.core)
        .find(|core| matches!(core.action, Action::Delete | Action::TrashRestore))
        .map(|core| {
            let deletion = core.retention_until.clone().map(|until| Deletion {
                until,
                departed: core.departed,
            });
            (core.action, deletion)
        })
}

#[cfg(test)]
pub(super) mod tests;

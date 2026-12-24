//! Making this device's edits again on the record the server accepted (SSoT: [Merge rules —
//! Register order]).
//!
//! Another device's record was accepted where this one signed its own: the feed serves a record
//! that chains onto one held here, but not onto the head. The held chain is cut back to the last
//! record both share, the accepted records follow it, and what this device did since is done
//! again, in new records, on top of them.
//!
//! [Merge rules — Register order]: https://docs/design/metadata/merge/#register-order

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::provenance::{Action, ProvenanceChain, ProvenanceRecord};
use capsule_core::sidecar::Fork;
use capsule_core::sidecar::sidecar_v1::SidecarV1;

use super::entries::has_departed;
use super::provenance::Deletion;
use super::sync_apply::{Adoption, RemoteAssetFacts, RemoteHead, SyncApplyOutcome, too_deep};
use super::{LifecycleError, Result, StackPlacement, Workspace, asset_is_deleted};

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
        }
        rebased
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
        let base = accepted.first().and_then(|r| r.prior_provenance_hash);
        let records = held.chain.records();
        let Some(shared) = records
            .iter()
            .position(|r| Some(r.record_hash()) == base)
            .map(|position| position + 1)
        else {
            return refused("the record names a prior this device does not hold");
        };
        let (kept, own) = records.split_at(shared);
        let replaceable = own.iter().all(|r| {
            let core = &r.manifest.core;
            core.created_by_device == device
                && matches!(
                    core.action,
                    Action::MetadataUpdate | Action::Delete | Action::TrashRestore
                )
        });
        if !replaceable {
            return refused("a held record it would replace is not an edit of this device");
        }
        let held_original = records.last().map(|r| r.manifest.core.ciphertext_hash);
        if held.album_id != facts.album_id || held_original != Some(facts.ciphertext_hash) {
            return refused("the album or the original is another");
        }

        let mut chain = ProvenanceChain::new();
        for record in kept.iter().cloned().chain(accepted) {
            chain
                .append(record)
                .map_err(|e| LifecycleError::Cbor(format!("accepted chain: {e}")))?;
        }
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
        if too_deep(&sidecar, position as u64 + 1).is_some() {
            return refused("the accepted metadata is deeper than its record");
        }
        let trashing = own
            .iter()
            .rev()
            .map(|r| &r.manifest.core)
            .find(|core| matches!(core.action, Action::Delete | Action::TrashRestore))
            .map(|core| {
                let deletion = core.retention_until.clone().map(|until| Deletion {
                    until,
                    departed: core.departed,
                });
                (core.action, deletion)
            });
        Ok(Some(Accepted {
            fork: Fork {
                shared: shared as u64,
                accepted: chain.records().len() as u64,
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
        // What the entry a departed photo went to has already: all this device held if it signed the
        // departure, and else what the device that did had.
        let held = &self.assets[&asset_id];
        let given = if has_departed(held) {
            held.sidecar.clone()
        } else {
            sidecar.clone()
        };
        let asset = self
            .assets
            .get_mut(&asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        let merged = had_own.then(|| sidecar.with_unaccepted(&asset.sidecar, fork));
        let edited = merged.filter(|merged| *merged != sidecar);
        asset.chain = chain;
        asset.metadata_blob = metadata_blob.to_vec();
        asset.sidecar = sidecar;
        if let Some(membership) = edited
            .as_ref()
            .unwrap_or(&asset.sidecar)
            .stack_membership
            .get()
        {
            asset.stack = membership.as_ref().map(StackPlacement::from_membership);
        }

        let mut signed = 0u8;
        if let Some(edited) = edited {
            let next = self.next_state(&asset_id, Action::MetadataUpdate, None, move |s, _| {
                *s = edited;
            })?;
            self.assets.insert(asset_id, next);
            signed += 1;
        }
        if let Some((action, deletion)) = trashing
            && asset_is_deleted(&self.assets[&asset_id]) != (action == Action::Delete)
        {
            let next = self.next_state(&asset_id, action, deletion, |_, _| {})?;
            self.assets.insert(asset_id, next);
            signed += 1;
        }
        // Every record in one write: a crash leaves the held chain, or this one whole.
        let rebased = self.assets[&asset_id].clone();
        let taken = if has_departed(&rebased) {
            self.taken_from(&given, &rebased)?
        } else {
            None
        };
        self.write_states(std::iter::once(rebased).chain(taken).collect())?;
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
        if record.prior_provenance_hash != Some(head) {
            tracing::warn!("sync-adopt: the entry does not follow the fetched history");
            return diverged(facts);
        }
        records.push(record);
        let adoption = self.rebase_held(records, &facts, entry.metadata_blob)?;
        Ok((SyncApplyOutcome::Applied(facts), Some(adoption)))
    }
}

#[cfg(test)]
mod tests;

//! Taking what is written on an entry that left its album to the entry its photo went to (owner:
//! [Organization — Albums], A7 and A8).
//!
//! A move copies what the user wrote and then ends the old entry. Whatever is written on the old
//! entry after the copy, here while the move was cut off or on another device that had not heard
//! of it, would stay on an asset the trash does not show and the retention window ends.
//!
//! So whenever a write or an adoption changes either of the two, the one the departure names takes
//! what it has not had, in the same commit. What that is follows from the two states
//! ([`SidecarV1::take_from`]), so nothing is remembered between the steps: a device that lacks the
//! new entry does nothing until it has it, and doing it twice, or on two devices, writes the same.
//!
//! [Organization — Albums]: https://docs/design/organization/#albums
//! [`SidecarV1::take_from`]: capsule_core::sidecar::SidecarV1::take_from

use std::collections::BTreeMap;

use capsule_core::crypto::provenance::Action;
use capsule_core::sidecar::link;
use uuid::Uuid;

use super::super::{AssetState, Result, Workspace, asset_is_deleted};

/// The link to the entry the photo of `asset` went to, when that is why it is in the trash.
pub(in crate::lifecycle) fn went_to(asset: &AssetState) -> Option<Uuid> {
    if !asset_is_deleted(asset) {
        return None;
    }
    let records = asset.chain.records().iter().rev();
    records
        .map(|record| &record.manifest.core)
        .find(|core| core.action == Action::Delete)?
        .departed
}

/// Whether `asset`'s metadata was written after the delete that put it in the trash.
fn edited_since(asset: &AssetState) -> bool {
    let records = asset.chain.records().iter().rev();
    records
        .map(|record| record.manifest.core.action)
        .take_while(|action| *action != Action::Delete)
        .any(Action::binds_metadata_blob)
}

impl Workspace {
    /// The entry the photo of the departed `asset` went to, when this device has it.
    pub(in crate::lifecycle) fn heir(&self, asset: &AssetState) -> Option<Uuid> {
        let to = went_to(asset)?;
        self.photo_entries(&asset.asset_id)
            .iter()
            .map(|entry| entry.asset_id)
            .find(|entry| link(&asset.asset_id, entry) == to)
    }

    /// Whether the departed `asset_id` holds an edit that this device has no entry to take to.
    pub(in crate::lifecycle) fn holds_a_waiting_edit(&self, asset_id: &Uuid) -> bool {
        self.assets.get(asset_id).is_some_and(|asset| {
            went_to(asset).is_some() && edited_since(asset) && self.heir(asset).is_none()
        })
    }

    /// `next`, the states about to be written, with every state that has to be written along: that
    /// of each entry a photo went to, once it has what `next` leaves on the one it departed from.
    /// What is held is as it was.
    pub(in crate::lifecycle) fn with_heirs(
        &mut self,
        next: Vec<AssetState>,
    ) -> Result<Vec<AssetState>> {
        let mut held = BTreeMap::new();
        let mut order = Vec::with_capacity(next.len());
        for asset in next {
            let id = asset.asset_id;
            order.push(id);
            if let Some(before) = self.assets.insert(id, asset) {
                held.entry(id).or_insert(before);
            }
        }
        let taken = self.hand_over(&mut order, &mut held);
        let next = order.iter().map(|id| self.assets[id].clone()).collect();
        self.assets.extend(held);
        taken.map(|()| next)
    }

    /// Bring every heir of the assets in `changed` up to them, in what is held. An heir that takes
    /// anything joins `changed`, and its state from before goes to `held`.
    fn hand_over(
        &mut self,
        changed: &mut Vec<Uuid>,
        held: &mut BTreeMap<Uuid, AssetState>,
    ) -> Result<()> {
        let mut at = 0;
        // An heir may have departed too, so what it takes goes on to its own.
        let mut queue = changed.clone();
        while let Some(id) = queue.get(at).copied() {
            at += 1;
            let mut pairs = Vec::new();
            if let Some(heir) = self.heir(&self.assets[&id]) {
                pairs.push((id, heir));
            }
            if let Some(from) = &self.assets[&id].sidecar.copied_from {
                let link = from.link;
                let sources = self.photo_entries(&id).into_iter().filter(|entry| {
                    entry.trashed && went_to(&self.assets[&entry.asset_id]) == Some(link)
                });
                pairs.extend(sources.map(|source| (source.asset_id, id)));
            }
            for (source, heir) in pairs {
                let Some(next) = self.taking(&source, &heir)? else {
                    continue;
                };
                if let Some(before) = self.assets.insert(heir, next) {
                    held.entry(heir).or_insert(before);
                }
                if !changed.contains(&heir) {
                    changed.push(heir);
                }
                queue.push(heir);
            }
        }
        Ok(())
    }

    /// `heir` once it has taken from `source` what it has not had, or `None` when that is nothing
    /// or this device cannot write it, and one that can will.
    fn taking(&mut self, source: &Uuid, heir: &Uuid) -> Result<Option<AssetState>> {
        let (entry, from) = (&self.assets[heir], &self.assets[source].sidecar);
        let depth = entry.chain.depth() + 1;
        let mut sidecar = entry.sidecar.clone();
        if !sidecar.take_from(from, depth) {
            return Ok(None);
        }
        let writes = |album| {
            self.album(album)
                .is_ok_and(|album| album.write_tier_signer().is_ok())
        };
        if self.ensure_replaceable(heir).is_err() || !writes(&entry.album_id) {
            tracing::warn!(%source, %heir, "an edit waits on an entry that left its album: this device cannot write the one it goes to");
            return Ok(None);
        }
        tracing::info!(%source, %heir, "an edit made on an entry that left its album goes to the one its photo went to");
        self.next_state(heir, Action::MetadataUpdate, None, move |held, _| {
            *held = sidecar;
        })
        .map(Some)
    }

    /// After `asset_id` was adopted: write what it has to take, or what it brings to another.
    pub(in crate::lifecycle) fn settle_adopted(&mut self, asset_id: &Uuid) -> Result<()> {
        let Some(asset) = self.assets.get(asset_id).cloned() else {
            return Ok(());
        };
        let mut next = self.with_heirs(vec![asset])?;
        next.retain(|asset| self.assets[&asset.asset_id].chain.head() != asset.chain.head());
        if !next.is_empty() {
            self.write_states(next)?;
        }
        if self.holds_a_waiting_edit(asset_id) {
            tracing::warn!(%asset_id, "an entry that left its album was edited, and the entry its photo went to is not here yet; the trash shows it until then");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

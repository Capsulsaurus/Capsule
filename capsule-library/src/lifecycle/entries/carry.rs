//! Taking the edits made on an entry that left its album to the photo's entry elsewhere (owner:
//! [Organization — Albums], A7).
//!
//! A move copies what the user wrote and then ends the old entry. Whatever is written on the old
//! entry after the copy, here while the move was cut off or on another device that had not heard
//! of it, would stay on an asset the trash does not show and the retention window ends. So every
//! write that leaves such an edit there writes it on the other entry too, in the same commit.
//!
//! What is new is told by comparing with what the other entry was given, and never by a clock. A
//! field the user has since changed on the other entry as well keeps that value: the one from the
//! old entry goes into its log of displaced writes, a rating is the higher of the two.
//!
//! [Organization — Albums]: https://docs/design/organization/#albums

use std::collections::BTreeSet;

use capsule_core::cbor::{OpenValue, to_canonical_vec};
use capsule_core::crypto::hash::hash_bytes;
use capsule_core::crypto::provenance::Action;
use capsule_core::metadata::crdt::{AddId, Lww, LwwLatest, OrSet, Stamp};
use capsule_core::sidecar::{Region, Regions, SidecarV1, live_region, write_region};
use serde::Serialize;
use uuid::Uuid;

use super::super::{AssetState, Result, Workspace, asset_is_deleted};

/// Whether `asset` is in the trash because its photo moved to another album.
pub(in crate::lifecycle) fn has_departed(asset: &AssetState) -> bool {
    asset_is_deleted(asset)
        && asset
            .chain
            .records()
            .iter()
            .rev()
            .map(|record| &record.manifest.core)
            .find(|core| core.action == Action::Delete)
            .is_some_and(|core| core.departed)
}

/// Whether `asset`'s metadata was written after it left its album.
fn edited_since_it_left(asset: &AssetState) -> bool {
    let records = asset.chain.records();
    has_departed(asset)
        && records
            .iter()
            .rev()
            .take_while(|record| record.manifest.core.action != Action::Delete)
            .any(|record| record.manifest.core.action.binds_metadata_blob())
}

impl Workspace {
    /// The entry that takes what was written on the departed `asset`: the photo's newest one that
    /// is in an album and that this device can write. The departure does not say where the photo
    /// went, and the entry a move makes is the newest there is.
    fn taker(&self, asset: &Uuid) -> Option<Uuid> {
        let taker = self
            .photo_entries(asset)
            .into_iter()
            .rev()
            .find(|entry| {
                !entry.trashed
                    && entry.asset_id != *asset
                    && !self.keeps_newer_files(&entry.asset_id)
                    && self
                        .album(&entry.album_id)
                        .is_ok_and(|album| album.write_tier_signer().is_ok())
            })
            .map(|entry| entry.asset_id);
        if taker.is_none() {
            tracing::warn!(%asset, "an entry that left its album was edited, and no other entry here takes the edit");
        }
        taker
    }

    /// `next`, with the state of every entry that has to take an edit `next` makes on one that
    /// left its album.
    pub(in crate::lifecycle) fn with_takers(
        &mut self,
        mut next: Vec<AssetState>,
    ) -> Result<Vec<AssetState>> {
        let edited: Vec<(SidecarV1, AssetState)> = next
            .iter()
            .filter(|asset| has_departed(asset))
            .filter_map(|asset| {
                let held = self.assets.get(&asset.asset_id)?;
                let changed = has_departed(held) && held.sidecar != asset.sidecar;
                changed.then(|| (held.sidecar.clone(), asset.clone()))
            })
            .collect();
        for (before, asset) in edited {
            let taken = self.taken_from(&before, &asset)?;
            // One bulk change of both entries has written it on both.
            next.extend(taken.filter(|taken| next.iter().all(|a| a.asset_id != taken.asset_id)));
        }
        Ok(next)
    }

    /// The state of the entry that takes what the departed `asset` says and `before` did not, or
    /// `None` when there is none or it has it all.
    pub(in crate::lifecycle) fn taken_from(
        &mut self,
        before: &SidecarV1,
        asset: &AssetState,
    ) -> Result<Option<AssetState>> {
        let Some(taker) = self.taker(&asset.asset_id) else {
            return Ok(None);
        };
        self.carry(Some(before), &asset.sidecar, &taker)
    }

    /// The state of `entry` once it has what was written on `source` since the entry was made
    /// from it, or `None` when it has it all.
    pub(super) fn carry_since_made(
        &mut self,
        source: &SidecarV1,
        entry: &Uuid,
    ) -> Result<Option<AssetState>> {
        let made_with = self.made_with(entry)?;
        self.carry(made_with.as_ref(), source, entry)
    }

    /// Take to the newly adopted `entry` what was written on the entry it replaces after that one
    /// left its album, before this device had anywhere to put it.
    pub(in crate::lifecycle) fn take_what_waited(&mut self, entry: &Uuid) -> Result<()> {
        let others: Vec<_> = self
            .photo_entries(entry)
            .into_iter()
            .filter(|other| other.asset_id != *entry)
            .collect();
        let waiting: Vec<AssetState> = others
            .iter()
            .map(|other| &self.assets[&other.asset_id])
            .filter(|asset| edited_since_it_left(asset))
            .cloned()
            .collect();
        if others.iter().any(|other| !other.trashed) || asset_is_deleted(&self.assets[entry]) {
            return Ok(());
        }
        for asset in waiting {
            if self.taker(&asset.asset_id) == Some(*entry)
                && let Some(next) = self.carry_since_made(&asset.sidecar, entry)?
            {
                self.commit_states(vec![next])?;
            }
        }
        Ok(())
    }

    /// The metadata `asset_id` was made with, where this device still holds it.
    fn made_with(&self, asset_id: &Uuid) -> Result<Option<SidecarV1>> {
        let asset = &self.assets[asset_id];
        let [create, later @ ..] = asset.chain.records() else {
            return Ok(None);
        };
        if later.is_empty() {
            return Ok(Some(asset.sidecar.clone()));
        }
        let kept = std::fs::read(self.create_metadata_blob_path_of(asset)).ok();
        let kept = kept.as_deref().unwrap_or(&asset.metadata_blob);
        Ok(self
            .open_sidecar(&asset.album_id, &create.manifest.core, kept)?
            .inspect_err(|_| {
                tracing::debug!(%asset_id, "what the entry was made with is not here");
            })
            .ok())
    }

    /// `entry` with what `edited` says and `before` did not. Without `before`, what `edited` says
    /// and the entry never did.
    fn carry(
        &mut self,
        before: Option<&SidecarV1>,
        edited: &SidecarV1,
        entry: &Uuid,
    ) -> Result<Option<AssetState>> {
        let stamp = self.next_stamp(entry)?;
        let own = self.assets[entry].sidecar.clone();
        let mut out = own.clone();
        macro_rules! registers {
            ($($field:ident),+) => {
                $(register(&mut out.$field, before.map(|b| &b.$field), &edited.$field, &stamp);)+
            };
        }
        registers!(capture_timestamp_user, caption, cull, hidden, gps_user);
        rating(
            &mut out.rating,
            before.map(|b| &b.rating),
            &edited.rating,
            &stamp,
        );
        let mut issue = || self.counter.issue();
        set(
            &mut out.tags_user,
            before.map(|b| &b.tags_user),
            &edited.tags_user,
            &mut issue,
        );
        set(
            &mut out.tags_ai,
            before.map(|b| &b.tags_ai),
            &edited.tags_ai,
            &mut issue,
        );
        regions(
            &mut out.regions,
            before.map(|b| &b.regions),
            &edited.regions,
            (entry, &stamp),
            &mut issue,
        );
        if out == own {
            return Ok(None);
        }
        tracing::info!(%entry, "an edit made on an entry that left its album goes to this one");
        self.next_state(entry, Action::MetadataUpdate, None, move |sidecar, _| {
            *sidecar = out;
        })
        .map(Some)
    }
}

/// Whether the entry's value was never changed on it, so a newer one from the other entry stands.
fn untouched<T: PartialEq>(own: Option<&T>, before: Option<Option<&T>>, deepest: u64) -> bool {
    deepest <= 1 || before.is_some_and(|before| before == own)
}

fn register<T>(own: &mut Lww<T>, before: Option<&Lww<T>>, edited: &Lww<T>, stamp: &Stamp)
where
    T: Clone + PartialEq + Serialize + OpenValue,
{
    let Some(value) = edited.get() else { return };
    let known = match before {
        Some(before) => before.get() == Some(value),
        None => own.writes().any(|write| write.value == *value),
    };
    if known || own.get() == Some(value) {
        return;
    }
    let mut stamp = stamp.clone();
    if !untouched(own.get(), before.map(Lww::get), own.deepest()) {
        // Under the entry's own value, where the log offers it back.
        stamp.depth = own.current.as_ref().map_or(1, |write| write.depth - 1);
    }
    own.set(value.clone(), stamp);
}

fn rating(
    own: &mut LwwLatest<u8>,
    before: Option<&LwwLatest<u8>>,
    edited: &LwwLatest<u8>,
    stamp: &Stamp,
) {
    let Some(stars) = edited.get() else { return };
    let known = before.is_some_and(|before| before.get() == Some(stars));
    if !known
        && own.get() != Some(stars)
        && (untouched(own.get(), before.map(LwwLatest::get), own.deepest())
            || own.get().is_none_or(|own| stars > own))
    {
        own.set(*stars, stamp.clone());
    }
}

fn set<T: Ord + Clone>(
    own: &mut OrSet<T>,
    before: Option<&OrSet<T>>,
    edited: &OrSet<T>,
    issue: &mut impl FnMut() -> AddId,
) {
    let (now, had) = (edited.value(), own.value());
    let before = before.map_or_default(OrSet::value);
    for (id, gone) in own.entries() {
        if before.contains(&gone) && !now.contains(&gone) {
            own.remove(id).expect("the set holds what it lists");
        }
    }
    for added in now {
        if !before.contains(&added) && !had.contains(&added) {
            own.add(added, issue());
        }
    }
}

/// What a region says, whatever its id is.
pub(in crate::lifecycle) fn said(region: &Region) -> (Vec<u8>, BTreeSet<String>) {
    let shape = to_canonical_vec(&region.shape).expect("a region shape serializes");
    (shape, region.labels.value())
}

fn regions(
    own: &mut Regions,
    before: Option<&Regions>,
    edited: &Regions,
    (entry, stamp): (&Uuid, &Stamp),
    issue: &mut impl FnMut() -> AddId,
) {
    let all = |regions: &Regions| -> Vec<_> {
        let live = regions.values().filter_map(live_region);
        live.map(said).collect()
    };
    let (now, had) = (all(edited), all(own));
    let before = before.map_or_default(all);
    for register in own.values_mut() {
        let gone = live_region(register).map(said);
        if gone.is_some_and(|gone| before.contains(&gone) && !now.contains(&gone)) {
            write_region(register, None, stamp.clone());
        }
    }
    for (id, register) in edited {
        let Some(region) = live_region(register) else {
            continue;
        };
        let says = said(region);
        if before.contains(&says) || had.contains(&says) {
            continue;
        }
        // Two devices may both take one region here, and it is one region: the id is what each
        // of them derives from the entry, the region and what it says.
        let says = to_canonical_vec(&says).expect("shapes and labels serialize");
        let name = [id.as_bytes().as_slice(), &hash_bytes(&says).0].concat();
        let mut taken = Region {
            labels: OrSet::new(),
            ..region.clone()
        };
        for label in region.labels.value() {
            taken.labels.add(label, issue());
        }
        own.entry(Uuid::new_v5(entry, &name)).or_insert_with(|| {
            let mut register = Lww::new();
            write_region(&mut register, Some(taken), stamp.clone());
            register
        });
    }
}

#[cfg(test)]
mod tests;

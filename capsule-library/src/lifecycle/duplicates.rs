//! Removing copies of one file from the library (owner: [Maintenance — Deduplication]).
//!
//! A file imported twice is stored twice: each original is sealed under a key of its own. Its
//! copies are found by the digest of the plaintext, and the user names the one to keep. That one
//! takes what they wrote on the others, gets an entry in every album the others were in, and the
//! others go to the trash. Entries that share one stored original are no duplicates
//! ([Organization — Several Albums]).
//!
//! [Maintenance — Deduplication]: https://docs/design/filesystem/maintenance/#deduplication
//! [Organization — Several Albums]: https://docs/design/organization/#several-albums

use std::collections::{BTreeMap, BTreeSet};

use capsule_core::cbor::to_canonical_vec;
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::provenance::Action;
use capsule_core::metadata::crdt::Lww;
use capsule_core::sidecar::sidecar_v1::CullFlag;
use capsule_core::sidecar::{Region, SidecarV1, live_region};
use uuid::Uuid;

use super::{AssetState, LifecycleError, PhotoEntry, Result, Workspace, asset_is_deleted};

/// The copies of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateGroup {
    /// The plaintext digest they share.
    pub digest: Hash32,
    /// Every entry of the photo that is not in the trash, the oldest first.
    pub entries: Vec<PhotoEntry>,
    /// How many originals they take on disk and on the server.
    pub originals: usize,
}

/// What [`Workspace::merge_duplicates`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergedDuplicates {
    /// The entries made so that the photo stays in every album its duplicates were in.
    pub added: Vec<PhotoEntry>,
    /// The duplicates that went to the trash.
    pub removed: Vec<Uuid>,
    /// Those of them on which the user wrote something that no kept entry says. It is only on the
    /// duplicate, and gone once that is purged.
    pub not_taken: Vec<NotTaken>,
}

/// A removed duplicate, and what was written on it and not taken, because the kept photo says
/// something else there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotTaken {
    /// The duplicate.
    pub asset_id: Uuid,
    /// What of it was not taken, never empty: the caption, the place or the regions, of which a
    /// photo has one value or one arrangement, so that it cannot have both.
    pub fields: Vec<TextField>,
}

/// A field the user writes, in which one entry of a photo can say what another does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextField {
    /// The caption.
    Caption,
    /// The place the user set.
    Place,
    /// The marked regions and their labels.
    Regions,
    /// The labels.
    Labels,
    /// The rating.
    Rating,
    /// The corrected capture time.
    CaptureTime,
    /// The mark as a keeper or a reject.
    Cull,
    /// That the photo is hidden.
    Hidden,
}

impl TextField {
    /// The name it is reported under.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Caption => "caption",
            Self::Place => "place",
            Self::Regions => "regions",
            Self::Labels => "labels",
            Self::Rating => "rating",
            Self::CaptureTime => "capture_time",
            Self::Cull => "cull",
            Self::Hidden => "hidden",
        }
    }
}

impl Workspace {
    /// Every photo of which more than one original is stored, or that one album has twice.
    #[must_use]
    pub fn duplicates(&self) -> Vec<DuplicateGroup> {
        let mut by_digest: BTreeMap<Hash32, Vec<&AssetState>> = BTreeMap::new();
        for asset in self
            .assets
            .values()
            .filter(|asset| !asset_is_deleted(asset) && self.photo_of(&asset.asset_id).is_none())
        {
            let same = by_digest.entry(asset.sidecar.hash).or_default();
            same.push(asset);
        }
        let mut groups: Vec<DuplicateGroup> = by_digest
            .into_iter()
            .filter_map(|(digest, mut assets)| {
                let originals: BTreeSet<Hash32> = assets.iter().map(|a| original_of(a)).collect();
                let albums: BTreeSet<Uuid> = assets.iter().map(|asset| asset.album_id).collect();
                if originals.len() == 1 && albums.len() == assets.len() {
                    return None;
                }
                assets.sort_unstable_by_key(|asset| asset.asset_id);
                Some(DuplicateGroup {
                    digest,
                    entries: assets.iter().map(|asset| entry_of(asset)).collect(),
                    originals: originals.len(),
                })
            })
            .collect();
        groups.sort_unstable_by_key(|group| group.entries[0].asset_id);
        groups
    }

    /// Keep `keep` and remove its duplicates `remove`, or all of them when it names none.
    ///
    /// `keep` takes the labels of the duplicates, their highest rating and earliest capture time,
    /// and a caption, place or regions where it has none. It gets an entry in every album they are
    /// in, and the files attached to them that it has not got. What was written on one and not taken
    /// is named ([`MergedDuplicates::not_taken`]). Then each goes to the trash by a signed `delete`, so it can be restored. The deletes
    /// come last, so a run that was cut off leaves too much and never too little, and asked again
    /// it finishes.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotADuplicate`] for an asset that is no duplicate of `keep`, and those of
    /// [`add_to_album`](Self::add_to_album). What can be refused is refused before anything is
    /// written.
    #[tracing::instrument(skip(self, retain_days), fields(keep = %keep))]
    pub fn merge_duplicates(
        &mut self,
        keep: &Uuid,
        remove: &[Uuid],
        retain_days: impl Into<Option<i64>>,
    ) -> Result<MergedDuplicates> {
        let retain_days = retain_days.into();
        self.ensure_editable(keep)?;
        let kept = self.held(keep)?;
        if asset_is_deleted(kept) {
            return Err(LifecycleError::InTrash(*keep));
        }
        let (original, album) = (original_of(kept), kept.album_id);
        self.album(&album)?.write_tier_signer()?;
        let duplicates: Vec<PhotoEntry> = self
            .photo_entries(keep)
            .into_iter()
            .filter(|entry| entry.asset_id != *keep && !entry.trashed)
            .filter(|entry| {
                entry.album_id == album || original_of(&self.assets[&entry.asset_id]) != original
            })
            .filter(|entry| remove.is_empty() || remove.contains(&entry.asset_id))
            .collect();
        for named in remove {
            if !duplicates.iter().any(|entry| entry.asset_id == *named) {
                self.held(named)?;
                return Err(LifecycleError::NotADuplicate {
                    asset_id: *named,
                    of: *keep,
                });
            }
        }
        for entry in &duplicates {
            self.ensure_editable(&entry.asset_id)?;
            self.album(&entry.album_id)?.write_tier_signer()?;
            if entry.album_id != album && !self.media_path(self.held(keep)?).is_file() {
                return Err(LifecycleError::OriginalNotHere(*keep));
            }
        }

        for entry in &duplicates {
            let wrote = self.held(&entry.asset_id)?.sidecar.clone();
            self.take_what_was_written(keep, &wrote)?;
        }
        let mut done = MergedDuplicates::default();
        for entry in &duplicates {
            let album_id = entry.album_id;
            if album_id != album {
                let held = self.photo_entries(keep).into_iter().find(|held| {
                    held.album_id == album_id
                        && !held.trashed
                        && original_of(&self.assets[&held.asset_id]) == original
                });
                if let Some(held) = held {
                    let wrote = self.held(&entry.asset_id)?.sidecar.clone();
                    self.take_what_was_written(&held.asset_id, &wrote)?;
                } else {
                    done.added.push(PhotoEntry {
                        asset_id: self.new_entry(keep, album_id)?,
                        album_id,
                        trashed: false,
                    });
                }
            }
        }
        for entry in &duplicates {
            // Against the kept entry in the album of the duplicate, whose photo it stands for.
            let kept = self.photo_entries(keep).into_iter().find(|held| {
                held.album_id == entry.album_id
                    && !held.trashed
                    && !duplicates.iter().any(|gone| gone.asset_id == held.asset_id)
            });
            let kept = kept.map_or(*keep, |kept| kept.asset_id);
            self.hand_attached(&entry.asset_id, &kept)?;
            let fields = not_said(
                &self.held(&kept)?.sidecar,
                &self.held(&entry.asset_id)?.sidecar,
            );
            if !fields.is_empty() {
                tracing::info!(duplicate = %entry.asset_id, ?fields, "a duplicate says something the kept photo does not");
                done.not_taken.push(NotTaken {
                    asset_id: entry.asset_id,
                    fields,
                });
            }
        }
        for entry in &duplicates {
            self.soft_delete(&entry.asset_id, retain_days)?;
            done.removed.push(entry.asset_id);
        }
        tracing::info!(
            removed = done.removed.len(),
            added = done.added.len(),
            "duplicates removed; the photo is in every album it was in"
        );
        Ok(done)
    }

    fn held(&self, asset_id: &Uuid) -> Result<&AssetState> {
        self.assets
            .get(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))
    }

    /// Write on `asset_id` what `from` has and it lacks. Nothing is signed when that is nothing.
    fn take_what_was_written(&mut self, asset_id: &Uuid, from: &SidecarV1) -> Result<()> {
        let own = self.held(asset_id)?.sidecar.clone();
        let own_tags = own.tags_user.value();
        let tags: Vec<_> = from
            .tags_user
            .value()
            .into_iter()
            .filter(|tag| !own_tags.contains(tag))
            .map(|tag| (tag, self.counter.issue()))
            .collect();
        let rating = from
            .rating
            .get()
            .copied()
            .filter(|stars| own.rating.get().is_none_or(|own| stars > own));
        // A time the user wrote is better than any a file holds, however early that one is.
        let corrected = |sidecar: &SidecarV1| sidecar.capture_timestamp_user.get().is_some();
        let earlier = match (corrected(&own), corrected(from)) {
            (true, false) => false,
            (false, true) => true,
            // A date that only stands in for one is never written as a correction.
            _ if from.stand_in_date().is_some() => false,
            // One whose source nobody recorded may be no better, so only an earlier one counts.
            _ if own.stand_in_date().is_some() && from.capture_source.is_some() => true,
            _ => match (own.effective_capture_time(), from.effective_capture_time()) {
                (Some(own), Some(from)) => from.order() < own.order(),
                (own, from) => own.is_none() && from.is_some(),
            },
        };
        let caption = lacking(&own.caption, &from.caption, String::is_empty);
        let gps = lacking(&own.gps_user, &from.gps_user, Option::is_none);
        let regions = if own
            .regions
            .values()
            .any(|region| live_region(region).is_some())
        {
            BTreeMap::new()
        } else {
            let stamp = self.next_stamp(asset_id)?;
            self.regions_anew(from, &stamp)
        };
        if tags.is_empty()
            && rating.is_none()
            && !earlier
            && caption.is_none()
            && gps.is_none()
            && regions.is_empty()
        {
            return Ok(());
        }
        let time = earlier.then(|| from.effective_capture_timestamp().to_owned());
        let stamp = self.next_stamp(asset_id)?;
        self.append_lifecycle(asset_id, Action::MetadataUpdate, None, move |sidecar, _| {
            for (tag, add_id) in tags {
                sidecar.tags_user.add(tag, add_id);
            }
            if let Some(stars) = rating {
                sidecar.rating.set(stars, stamp.clone());
            }
            if let Some(time) = time {
                sidecar.capture_timestamp_user.set(time, stamp.clone());
            }
            if let Some(caption) = caption {
                sidecar.caption.set(caption, stamp.clone());
            }
            if let Some(gps) = gps {
                sidecar.gps_user.set(gps, stamp);
            }
            sidecar.regions.extend(regions);
        })
    }
}

/// What a region says, whatever its id is.
fn said(region: &Region) -> (Vec<u8>, BTreeSet<String>) {
    let shape = to_canonical_vec(&region.shape).expect("a region shape serializes");
    (shape, region.labels.value())
}

/// Every field in which the user wrote something on `gone` that `kept` does not say, where nothing
/// of `gone` was taken.
pub(super) fn left_behind(kept: &SidecarV1, gone: &SidecarV1) -> Vec<TextField> {
    let mut fields = not_said(kept, gone);
    if !gone.tags_user.value().is_subset(&kept.tags_user.value()) {
        fields.push(TextField::Labels);
    }
    let stars = |sidecar: &SidecarV1| sidecar.rating.get().copied().unwrap_or_default();
    if stars(gone) > 0 && stars(gone) != stars(kept) {
        fields.push(TextField::Rating);
    }
    let corrected = gone.capture_timestamp_user.get();
    if corrected.is_some() && corrected != kept.capture_timestamp_user.get() {
        fields.push(TextField::CaptureTime);
    }
    let cull = |sidecar: &SidecarV1| sidecar.cull.get().copied().unwrap_or_default();
    if cull(gone) != CullFlag::Neutral && cull(gone) != cull(kept) {
        fields.push(TextField::Cull);
    }
    let hidden = |sidecar: &SidecarV1| sidecar.hidden.get().copied().unwrap_or_default();
    if hidden(gone) && !hidden(kept) {
        fields.push(TextField::Hidden);
    }
    fields
}

/// The caption, the place and the regions the user wrote on `gone` that `kept` does not say.
fn not_said(kept: &SidecarV1, gone: &SidecarV1) -> Vec<TextField> {
    let marked = |sidecar: &SidecarV1| -> Vec<_> {
        let live = sidecar.regions.values().filter_map(live_region);
        live.map(said).collect()
    };
    let caption = gone.caption.get().filter(|caption| !caption.is_empty());
    let place = gone.gps_user.get().filter(|place| place.is_some());
    let kept_regions = marked(kept);
    let mut fields = Vec::new();
    if caption.is_some() && caption != kept.caption.get() {
        fields.push(TextField::Caption);
    }
    if place.is_some() && place != kept.gps_user.get() {
        fields.push(TextField::Place);
    }
    if marked(gone).iter().any(|said| !kept_regions.contains(said)) {
        fields.push(TextField::Regions);
    }
    fields
}

/// `from`'s value, when `own` has none and `from` has one.
fn lacking<T>(own: &Lww<T>, from: &Lww<T>, is_none: impl Fn(&T) -> bool) -> Option<T>
where
    T: Clone + PartialEq + serde::Serialize + capsule_core::cbor::OpenValue,
{
    let written = |register: &Lww<T>| register.get().filter(|value| !is_none(value)).cloned();
    match written(own) {
        Some(_) => None,
        None => written(from),
    }
}

/// The address of the original `asset` names.
fn original_of(asset: &AssetState) -> Hash32 {
    let head = asset.chain.records().last();
    let head = head.expect("provenance chain is never empty");
    head.manifest.core.ciphertext_hash
}

fn entry_of(asset: &AssetState) -> PhotoEntry {
    PhotoEntry {
        asset_id: asset.asset_id,
        album_id: asset.album_id,
        trashed: false,
    }
}

#[cfg(test)]
mod tests;

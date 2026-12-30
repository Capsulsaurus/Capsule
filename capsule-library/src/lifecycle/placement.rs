//! Which folder the files of an asset belong in, and the assets whose files are not there
//! (design/filesystem/client, L19).
//!
//! The month folder of an asset is fixed when its files are first written, and a later correction of
//! its capture date moves nothing. Every write goes to that folder. Where somebody moved the files, a
//! write would make a second set of them, and a purge would leave the original where it is, so the
//! asset is shown and read from where it is, and nothing of it is written.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use capsule_core::cbor::CanonicalError;
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::receipts::CustodyReceipt;
use capsule_core::domain::CaptureTime;
use capsule_core::sidecar::SidecarV1;
use uuid::Uuid;
use walkdir::WalkDir;

use super::integrity::is_in_side_folder;
use super::open::month_dir_timestamp;
use super::original_names::OriginalNames;
use super::{AssetState, CREATE_METADATA_DIR, LifecycleError, Result, Workspace, media_dir};
use crate::bounded::read_whole;
use crate::library::media_name::{MediaName, Record, classify_path};
use crate::library::paths::recorded_path_within;
use crate::library::receipts::read_receipts;

/// Where the files of an asset are that are not in their folder, or not only there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Displaced {
    /// The folder the asset was opened from.
    pub(super) at: PathBuf,
    /// The folder it belongs in.
    pub(super) belongs: PathBuf,
    /// The other folders with a set of its files.
    others: BTreeSet<PathBuf>,
}

impl Displaced {
    fn is_home(&self) -> bool {
        self.at == self.belongs
    }
}

/// Whether `dir` is `media/{YYYY}/{YYYY-MM}` of the library at `root`.
pub(super) fn is_month_folder(root: &Path, dir: &Path) -> bool {
    media_dir(root, month_dir_timestamp(dir)) == dir
}

/// The month folder of the capture time `sidecar` signs, or `None` when that is no time.
pub(super) fn month_folder_of(root: &Path, sidecar: &SidecarV1) -> Option<PathBuf> {
    let time = sidecar.capture_timestamp.parse::<CaptureTime>().ok()?;
    Some(media_dir(root, time.order().as_second()))
}

impl Workspace {
    /// The folder the files of `asset` are in.
    pub(super) fn dir_of(&self, asset: &AssetState) -> PathBuf {
        self.displaced.get(&asset.asset_id).map_or_else(
            || media_dir(&self.root, asset.capture_utc),
            |found| found.at.clone(),
        )
    }

    /// The custody receipts kept beside the chain of `asset`.
    pub(super) fn receipts_of(
        &self,
        asset: &AssetState,
    ) -> std::result::Result<Vec<CustodyReceipt>, CanonicalError> {
        read_receipts(&Record::Receipts.path_in(&self.dir_of(asset), &asset.asset_id))
    }

    /// The folder the files of `asset` belong in.
    pub(super) fn home_folder(&self, asset: &AssetState) -> PathBuf {
        self.displaced.get(&asset.asset_id).map_or_else(
            || media_dir(&self.root, asset.capture_utc),
            |found| found.belongs.clone(),
        )
    }

    /// Whether the files of `asset_id` are where the library keeps them, and nowhere else.
    pub(super) fn is_in_place(&self, asset_id: &Uuid) -> bool {
        !self.displaced.contains_key(asset_id)
    }

    /// Refuse to write or remove files of an asset that are not in the folder they belong in, or that
    /// are in several. A lookup in what [`open`](Self::open) found.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::FilesElsewhere`] and [`LifecycleError::FilesTwice`], which name the folders.
    pub fn ensure_in_place(&self, asset_id: &Uuid) -> Result<()> {
        let Some(found) = self.displaced.get(asset_id) else {
            return Ok(());
        };
        tracing::warn!(%asset_id, at = %found.at.display(), belongs = %found.belongs.display(), others = found.others.len(), "lifecycle: this asset's files are not in place; the write is refused");
        Err(if found.others.is_empty() {
            LifecycleError::FilesElsewhere {
                asset_id: *asset_id,
                at: found.at.clone(),
                belongs: found.belongs.clone(),
            }
        } else {
            let folders = std::iter::once(&found.at).chain(&found.others);
            LifecycleError::FilesTwice {
                asset_id: *asset_id,
                folders: folders
                    .map(|dir| dir.display().to_string())
                    .collect::<Vec<_>>()
                    .join(" and in "),
            }
        })
    }

    /// Hold `asset`, which was read from `dir`. Of two sets of one asset the one in its own folder is
    /// held, and otherwise the one with the longer chain, in whatever order they are found.
    pub(super) fn hold_restored(
        &mut self,
        mut asset: AssetState,
        dir: &Path,
        names: &OriginalNames,
    ) {
        let asset_id = asset.asset_id;
        let belongs = self.home_of(dir, &asset, names);
        let is_home = belongs == dir;
        if is_home && media_dir(&self.root, asset.capture_utc) != dir {
            tracing::debug!(%asset_id, sidecar_capture = %asset.sidecar.capture_timestamp, dir = %dir.display(), "the capture date was corrected; the files stay in their folder");
            asset.capture_utc = month_dir_timestamp(dir);
        }
        if let Some(held) = self.assets.get(&asset_id)
            && self.dir_of(held) != dir
        {
            let is_held_home = self.displaced.get(&asset_id).is_none_or(Displaced::is_home);
            let goes_first = if is_home == is_held_home {
                asset.chain.records().len() > held.chain.records().len()
            } else {
                is_home
            };
            if !goes_first {
                return;
            }
        }
        if is_home {
            self.displaced.remove(&asset_id);
        } else {
            tracing::debug!(%asset_id, at = %dir.display(), belongs = %belongs.display(), "workspace open: the files of this asset are in another folder; it can be read and not changed");
            self.displaced.insert(
                asset_id,
                Displaced {
                    at: dir.to_path_buf(),
                    belongs,
                    others: BTreeSet::new(),
                },
            );
        }
        self.assets.insert(asset_id, asset);
    }

    /// Take note of the folders of `sets` that hold files of an asset beside those it was opened from.
    pub(super) fn note_other_sets(
        &mut self,
        sets: BTreeMap<Uuid, BTreeSet<PathBuf>>,
        names: &OriginalNames,
    ) {
        for (asset_id, mut others) in sets {
            let Some(asset) = self.assets.get(&asset_id) else {
                continue;
            };
            let at = self.dir_of(asset);
            others.remove(&at);
            if others.is_empty() {
                continue;
            }
            let found = self.displaced.entry(asset_id).or_insert_with(|| Displaced {
                belongs: at.clone(),
                at,
                others: BTreeSet::new(),
            });
            found.others.append(&mut others);
        }
        self.settle_entries();
        let entries: Vec<Uuid> = self
            .assets
            .values()
            .filter(|asset| asset.sidecar.copied_from.is_some())
            .map(|asset| asset.asset_id)
            .collect();
        self.settle_apart(&entries, names);
        if !self.displaced.is_empty() {
            tracing::warn!(
                assets = self.displaced.len(),
                "workspace open: files of some assets are not in the folder they belong in; those can \
                 be read and not changed"
            );
        }
    }

    /// The folder the files of `asset`, which are in `dir`, belong in.
    ///
    /// The capture time its sidecar signs names it, or the index does, which has the original there.
    /// Neither may: a later record, or the photo that an entry in another album was made from, can
    /// have another time than the import, a restore files an asset by its latest one, and the index
    /// can be lost. Then a month's folder that has all of the files is as good as any, because what is
    /// written goes to it too. All of that is looked at only for an asset whose folder is not that of
    /// its capture time.
    pub(super) fn home_of(&self, dir: &Path, asset: &AssetState, names: &OriginalNames) -> PathBuf {
        let signed = month_folder_of(&self.root, &asset.sidecar);
        if signed.as_deref() == Some(dir) {
            return dir.to_path_buf();
        }
        let is_month = is_month_folder(&self.root, dir);
        let filed = self.filed_in(&asset.asset_id);
        if is_month && filed.as_deref() == Some(dir) {
            return dir.to_path_buf();
        }
        let is_entry_of_another = asset.sidecar.copied_from.is_some();
        let sealed = asset
            .chain
            .records()
            .iter()
            .filter(|record| record.manifest.core.metadata_blob_hash.is_some())
            .count();
        if sealed <= 1
            && !is_entry_of_another
            && let Some(signed) = signed
        {
            return signed;
        }
        // An entry's own first record has the time of the photo it was made from, as that was then.
        let created = if is_entry_of_another {
            None
        } else {
            let near = [Some(dir), signed.as_deref(), filed.as_deref()];
            self.created_in(near.into_iter().flatten(), asset)
        };
        // The import and the metadata of now name one month: the date was not corrected, whatever else
        // was written, and it tells the folder as for a photo that was never edited.
        if let (Some(created), Some(signed)) = (&created, &signed)
            && created == signed
        {
            return signed.clone();
        }
        if is_month {
            let has_original = |dir: &Path| names.ending(dir, &asset.asset_id).is_some();
            if has_original(dir) {
                // The index may be older than the files. Where it has a second original, that decides.
                if !filed.as_deref().is_some_and(has_original) {
                    return dir.to_path_buf();
                }
            } else {
                // Its original beside no record of it: the set was taken apart.
                let near = [filed.as_ref(), created.as_ref(), signed.as_ref()];
                if let Some(apart) = near.into_iter().flatten().find(|dir| has_original(dir)) {
                    return apart.clone();
                }
                if filed.is_none() {
                    return dir.to_path_buf();
                }
            }
            if created.as_deref() == Some(dir) {
                return dir.to_path_buf();
            }
        }
        filed
            .or(created)
            .or(signed)
            .unwrap_or_else(|| self.root.join("media"))
    }

    /// Whether nothing but its records says that `dir` is the folder of `asset`, an entry made from the
    /// photo of another: its original is not there, and neither its capture time nor the index names
    /// that folder.
    fn may_be_apart(&self, dir: &Path, asset: &AssetState, names: &OriginalNames) -> bool {
        asset.sidecar.copied_from.is_some()
            && month_folder_of(&self.root, &asset.sidecar).as_deref() != Some(dir)
            && self.filed_in(&asset.asset_id).is_none()
            && names.ending(dir, &asset.asset_id).is_none()
    }

    /// Whether the original of `asset`, whose records are in `dir`, is known to lie in another folder.
    /// Reads names only, and those of all of `media/` where [`home_of`](Self::home_of) had to guess.
    pub(super) fn is_apart(&self, dir: &Path, asset: &AssetState, names: &OriginalNames) -> bool {
        self.may_be_apart(dir, asset, names)
            && !self
                .folders_of_originals(&HashSet::from([asset.asset_id]))
                .is_empty()
    }

    /// The folder under `media/` that has an original of each of `wanted` that has one.
    fn folders_of_originals(&self, wanted: &HashSet<Uuid>) -> HashMap<Uuid, PathBuf> {
        WalkDir::new(self.root.join("media"))
            .into_iter()
            .filter_map(std::result::Result::ok)
            .filter(|entry| !entry.file_type().is_dir() && !is_in_side_folder(entry.path()))
            .filter_map(|entry| match classify_path(entry.path())? {
                (id, MediaName::Original(_)) if wanted.contains(&id) => {
                    Some((id, entry.path().parent()?.to_path_buf()))
                }
                _ => None,
            })
            .collect()
    }

    /// Mark every entry of `ids` as displaced whose original lies in another folder than its records,
    /// where only the records said which is its own. One that has no original on this device stays as it
    /// is.
    pub(super) fn settle_apart(&mut self, ids: &[Uuid], names: &OriginalNames) {
        let mut apart: HashMap<Uuid, PathBuf> = HashMap::new();
        let mut unknown = HashSet::new();
        let doubtful: Vec<(&AssetState, PathBuf)> = ids
            .iter()
            .filter(|id| self.is_in_place(id))
            .filter_map(|id| self.assets.get(id))
            .map(|asset| (asset, self.dir_of(asset)))
            .filter(|(asset, dir)| self.may_be_apart(dir, asset, names))
            .collect();
        if doubtful.is_empty() {
            return;
        }
        let photos = self.assets_by_photo(doubtful.iter().map(|(asset, _)| asset.sidecar.hash));
        for (asset, dir) in doubtful {
            // It was filed with the photo it was made from.
            let source = photos[&asset.sidecar.hash]
                .iter()
                .find(|other| asset.sidecar.is_copy_of(other))
                .map(|source| self.dir_of(&self.assets[source]));
            match source {
                Some(with) if with == dir => {}
                Some(with) if names.ending(&with, &asset.asset_id).is_some() => {
                    apart.insert(asset.asset_id, with);
                }
                _ => {
                    unknown.insert(asset.asset_id);
                }
            }
        }
        if !unknown.is_empty() {
            tracing::debug!(
                entries = unknown.len(),
                "workspace open: looking for the originals of entries that have none beside them"
            );
            apart.extend(self.folders_of_originals(&unknown));
        }
        for (asset_id, belongs) in apart {
            let at = self.dir_of(&self.assets[&asset_id]);
            tracing::warn!(%asset_id, at = %at.display(), belongs = %belongs.display(), "workspace open: the original of this entry is in another folder than its records; it can be read and not changed");
            let others = BTreeSet::new();
            self.displaced.insert(
                asset_id,
                Displaced {
                    at,
                    belongs,
                    others,
                },
            );
        }
    }

    /// The assets with the bytes of each of `hashes`.
    fn assets_by_photo(&self, hashes: impl Iterator<Item = Hash32>) -> HashMap<Hash32, Vec<Uuid>> {
        let mut photos: HashMap<Hash32, Vec<Uuid>> =
            hashes.map(|hash| (hash, Vec::new())).collect();
        if photos.is_empty() {
            return photos;
        }
        for asset in self.assets.values() {
            if let Some(same) = photos.get_mut(&asset.sidecar.hash) {
                same.push(asset.asset_id);
            }
        }
        photos
    }

    /// The photo that `entry` was made from in the end, by way of other entries or not, as far as
    /// `same`, the assets with its bytes, has them. An asset that is no entry is its own.
    fn first_of<'a>(&'a self, entry: &'a AssetState, same: &[Uuid]) -> &'a AssetState {
        let mut first = entry;
        // An entry may have been made from an entry. No chain of them is longer than their number.
        for _ in same {
            match same.iter().find(|of| first.sidecar.is_copy_of(of)) {
                Some(source) => first = &self.assets[source],
                None => break,
            }
        }
        first
    }

    /// The folder that each asset in place in one of `dirs` goes to when that folder is moved: its own,
    /// where its date, the index or its import names it. Others are accepted there only because all of
    /// their files are, and go where the index, the import or the photo they were made from says.
    pub(super) fn where_neighbours_go(&self, dirs: &HashSet<PathBuf>) -> Vec<(PathBuf, PathBuf)> {
        let mut gone = Vec::new();
        let mut entries = Vec::new();
        for asset in self.assets.values() {
            let dir = self.dir_of(asset);
            if !dirs.contains(&dir) || self.home_folder(asset) != dir {
                continue;
            }
            match self.goes_to(&dir, asset) {
                Some(to) => gone.push((dir, to)),
                None => entries.push((asset, dir)),
            }
        }
        if !entries.is_empty() {
            let photos = self.assets_by_photo(entries.iter().map(|(asset, _)| asset.sidecar.hash));
            for (asset, dir) in entries {
                let first = self.first_of(asset, &photos[&asset.sidecar.hash]);
                let to = if self.is_in_place(&first.asset_id) {
                    self.goes_to(&self.dir_of(first), first)
                } else {
                    Some(self.home_folder(first))
                };
                gone.push((dir.clone(), to.unwrap_or(dir)));
            }
        }
        gone
    }

    /// Those of `assets` whose files are in their folder, where its date, the index or its import names
    /// that folder, or does so for the photo that an entry was made from and is filed with. The others
    /// are displaced, or accepted only because all of their files are there.
    pub(super) fn with_told_folder<'a>(&self, assets: Vec<&'a AssetState>) -> Vec<&'a AssetState> {
        let is_told = |asset: &AssetState| {
            self.is_in_place(&asset.asset_id) && self.names(&self.dir_of(asset), asset)
        };
        let (mut told, others): (Vec<_>, Vec<_>) =
            assets.into_iter().partition(|asset| is_told(asset));
        let entries: Vec<_> = others
            .into_iter()
            .filter(|asset| asset.sidecar.copied_from.is_some())
            .filter(|asset| self.is_in_place(&asset.asset_id))
            .collect();
        let photos = self.assets_by_photo(entries.iter().map(|asset| asset.sidecar.hash));
        told.extend(entries.into_iter().filter(|entry| {
            let first = self.first_of(entry, &photos[&entry.sidecar.hash]);
            self.dir_of(first) == self.dir_of(entry) && is_told(first)
        }));
        told
    }

    /// Whether `asset` is one of [`with_told_folder`](Self::with_told_folder).
    pub(super) fn folder_is_told(&self, asset: &AssetState) -> bool {
        !self.with_told_folder(vec![asset]).is_empty()
    }

    /// Whether the date of `asset`, the index or its import names the folder `dir`.
    fn names(&self, dir: &Path, asset: &AssetState) -> bool {
        month_folder_of(&self.root, &asset.sidecar).as_deref() == Some(dir)
            || self.filed_in(&asset.asset_id).as_deref() == Some(dir)
            || (asset.sidecar.copied_from.is_none()
                && self.created_in(std::iter::once(dir), asset).as_deref() == Some(dir))
    }

    /// The folder that what is known of `asset` names, `dir` before any other. `None` for an entry that
    /// only the photo it was made from can tell of.
    fn goes_to(&self, dir: &Path, asset: &AssetState) -> Option<PathBuf> {
        if self.names(dir, asset) {
            return Some(dir.to_path_buf());
        }
        let filed = self.filed_in(&asset.asset_id);
        if asset.sidecar.copied_from.is_some() {
            return filed;
        }
        let signed = month_folder_of(&self.root, &asset.sidecar);
        let near = [Some(dir), signed.as_deref(), filed.as_deref()];
        let created = self.created_in(near.into_iter().flatten(), asset);
        Some(filed.or(created).unwrap_or_else(|| dir.to_path_buf()))
    }

    /// Send every displaced entry that the index does not have to the folder of the photo it was made
    /// from. It was filed there, and its own capture time does not say so.
    fn settle_entries(&mut self) {
        let lost: Vec<(Uuid, Hash32)> = self
            .displaced
            .keys()
            .filter_map(|id| self.assets.get(id))
            .filter(|asset| asset.sidecar.copied_from.is_some())
            .filter(|asset| self.filed_in(&asset.asset_id).is_none())
            .map(|asset| (asset.asset_id, asset.sidecar.hash))
            .collect();
        if lost.is_empty() {
            return;
        }
        let photos = self.assets_by_photo(lost.iter().map(|(_, hash)| *hash));
        for (id, hash) in lost {
            let first = self.first_of(&self.assets[&id], &photos[&hash]);
            let belongs = self.home_folder(first);
            if first.asset_id != id
                && let Some(found) = self.displaced.get_mut(&id)
            {
                found.belongs = belongs;
            }
        }
    }

    /// The month's folder the index has the original of `asset_id` in.
    fn filed_in(&self, asset_id: &Uuid) -> Option<PathBuf> {
        let rows = self
            .library
            .db
            .representations_for(&asset_id.to_string())
            .ok()?;
        let row = rows.into_iter().find(|row| row.tier == "original")?;
        let path = recorded_path_within(&self.root, Path::new(&row.path))?;
        let dir = path.parent()?;
        is_month_folder(&self.root, dir).then(|| dir.to_path_buf())
    }

    /// The month folder of the capture time `asset` was created with, by the sealed metadata that its
    /// first edit kept in one of the folders `near`.
    fn created_in<'a>(
        &self,
        near: impl Iterator<Item = &'a Path>,
        asset: &AssetState,
    ) -> Option<PathBuf> {
        let create = asset.chain.records().get(..1)?;
        near.filter_map(|dir| {
            let dir = dir.join(CREATE_METADATA_DIR);
            read_whole(&Record::CreateMetadata.path_in(&dir, &asset.asset_id)).ok()
        })
        .find_map(|blob| {
            self.open_sealed_sidecar(
                asset.asset_id,
                create[0].manifest.core.album_id,
                create,
                &blob,
                &self.directory,
            )
            .ok()
        })
        .and_then(|sidecar| month_folder_of(&self.root, &sidecar))
    }
}

#[cfg(test)]
mod tests;

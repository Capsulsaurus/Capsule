//! Sidecar files that are attached to their photo (owner: [Organization — Attached Files]).
//!
//! An attached file is an asset like any other: its bytes and its name are kept, signed, sealed,
//! uploaded and backed up as those of a photo are. What makes it one is a register in its own signed
//! sidecar that names the photo's asset. It is not shown for itself while the library has that
//! photo, and it goes where the photo goes. Nothing here reads what is in it.
//!
//! Files of one name on one photo are versions of one file, and the one imported last is the
//! current one. The others are kept.
//!
//! [Organization — Attached Files]: https://docs/design/organization/#attached-files

use std::collections::{BTreeMap, BTreeSet, HashMap};

use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::crypto::provenance::Action;
use capsule_core::metadata::crdt::Lww;
use capsule_core::sidecar::{Attachment, link};
use jiff::Timestamp;
use uuid::Uuid;

use super::organize::TrashEntry;
use super::provenance::Deletion;
use super::{AssetState, LifecycleError, Result, Workspace, asset_is_deleted};

/// A file attached to a photo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedFile {
    /// The file's own asset.
    pub asset_id: Uuid,
    /// The name it was imported under.
    pub name: Option<String>,
    /// Whether it is the newest of the photo's files of that name.
    pub current: bool,
}

/// A file that did not go where its photo went, to the trash or back from it, because it could not be
/// written then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftBehind {
    /// The file's own asset.
    pub asset_id: Uuid,
    /// The photo it is attached to.
    pub photo: Uuid,
    /// The name it was imported under.
    pub name: Option<String>,
    /// Whether it is the file that is in the trash, and the photo that is not.
    pub in_trash: bool,
    /// Why it cannot follow.
    pub reason: String,
}

/// One stay of an asset in the trash.
struct Stay {
    /// When the delete was signed.
    from: Timestamp,
    /// When the restore was, and whether this device signed it. `None` while it lasts.
    until: Option<(Timestamp, bool)>,
    /// Whether this device signed the delete.
    ours: bool,
    /// The link to the entry the photo went to in another album.
    departed: Option<Uuid>,
    /// The end of the retention window.
    window: Option<String>,
}

/// Every stay of `asset` in the trash, the oldest first.
fn stays(asset: &AssetState, device: &Uuid) -> Vec<Stay> {
    let mut stays: Vec<Stay> = Vec::new();
    for record in asset.chain.records() {
        let core = &record.manifest.core;
        let (at, ours) = (
            core.timestamp.parse().unwrap_or(Timestamp::UNIX_EPOCH),
            core.created_by_device == *device,
        );
        match core.action {
            Action::Delete => {
                // One signed over another, as an early purge does, is the same stay, which began when
                // the first was signed.
                if stays.last().is_some_and(|last| last.until.is_none()) {
                    continue;
                }
                stays.push(Stay {
                    from: at,
                    until: None,
                    ours,
                    departed: core.departed,
                    window: core.retention_until.clone(),
                });
            }
            Action::TrashRestore => {
                if let Some(last) = stays.last_mut().filter(|last| last.until.is_none()) {
                    last.until = Some((at, ours));
                }
            }
            _ => {}
        }
    }
    stays
}

/// A photo whose files are to be where it is.
struct Turn {
    /// Whether the photo is in the trash.
    trashed: bool,
    /// Whether that is what is being written now, and not what was written before.
    now: bool,
    /// Its stays in the trash, never empty.
    stays: Vec<Stay>,
}

impl Turn {
    /// `asset` as it is, or as it is about to be when `now`. `None` when it was never in the trash.
    fn of(asset: &AssetState, now: bool, device: &Uuid) -> Option<Self> {
        let stays = stays(asset, device);
        (!stays.is_empty()).then(|| Self {
            trashed: asset_is_deleted(asset),
            now,
            stays,
        })
    }

    /// Whether `file` is not where the photo is and should be. What another device did to the photo is
    /// that device's to do to the file too, and its records of it may be on their way.
    fn wants(&self, file: &AssetState) -> bool {
        let last = self.stays.len() - 1;
        if self.trashed {
            let stay = &self.stays[last];
            let brought_back = || {
                file.chain.records().iter().any(|record| {
                    let core = &record.manifest.core;
                    core.action == Action::TrashRestore
                        && core
                            .timestamp
                            .parse()
                            .is_ok_and(|at: Timestamp| at >= stay.from)
                })
            };
            return !asset_is_deleted(file)
                && (self.now || (stay.ours && age(file).0 <= stay.from && !brought_back()));
        }
        let Some((deleted, to, _)) = last_delete(file).filter(|_| asset_is_deleted(file)) else {
            return false;
        };
        self.stays.iter().enumerate().any(|(at, stay)| {
            deleted >= stay.from
                && to.is_some() == stay.departed.is_some()
                && ((self.now && at == last)
                    || (stay.until).is_some_and(|(until, ours)| ours && deleted <= until))
        })
    }
}

/// When `asset` was imported, and its id for two imported at once.
fn age(asset: &AssetState) -> (Timestamp, Uuid) {
    let imported = asset.sidecar.import_timestamp.parse();
    (imported.unwrap_or(Timestamp::UNIX_EPOCH), asset.asset_id)
}

/// The last `delete` of `asset`: when it was signed, the link to the entry the photo went to in
/// another album, and the end of its retention window.
fn last_delete(asset: &AssetState) -> Option<(Timestamp, Option<Uuid>, Option<String>)> {
    let records = asset.chain.records().iter().rev();
    let core = records
        .map(|record| &record.manifest.core)
        .find(|core| core.action == Action::Delete)?;
    let at = core.timestamp.parse().unwrap_or(Timestamp::UNIX_EPOCH);
    Some((at, core.departed, core.retention_until.clone()))
}

impl Workspace {
    /// The photo `asset_id` is attached to, when the library has it, in the trash or not. An asset
    /// with one is not shown for itself.
    #[must_use]
    pub fn photo_of(&self, asset_id: &Uuid) -> Option<Uuid> {
        self.photo_of_asset(self.assets.get(asset_id)?)
    }

    /// As the catalog's views judge it. A photo that is itself attached to something is none, so
    /// that no two files can keep each other out of sight.
    fn photo_of_asset(&self, asset: &AssetState) -> Option<Uuid> {
        let photo = self.assets.get(&asset.sidecar.photo()?)?;
        photo.sidecar.photo().is_none().then_some(photo.asset_id)
    }

    /// Whether `asset_id` is hidden, or the photo it is attached to is.
    pub(crate) fn is_hidden_with_photo(&self, asset_id: &Uuid) -> bool {
        let hidden = |id: &Uuid| self.is_hidden(id);
        hidden(asset_id) || self.photo_of(asset_id).as_ref().is_some_and(hidden)
    }

    /// The files attached to the photo `asset_id` that are not in the trash, by name and then the
    /// newest first.
    #[must_use]
    pub fn attached_files(&self, asset_id: &Uuid) -> Vec<AttachedFile> {
        let files = self.attached_by_photo(&BTreeSet::from([*asset_id]));
        let files = files.into_values().flatten().collect();
        self.in_versions(files)
    }

    /// The files of one photo among `files` as [`attached_files`](Self::attached_files) answers them.
    pub(crate) fn in_versions(&self, mut files: Vec<Uuid>) -> Vec<AttachedFile> {
        files.retain(|id| !asset_is_deleted(&self.assets[id]));
        let folded = |id: &Uuid| {
            let name = self.assets[id].sidecar.original_filename.as_deref();
            name.unwrap_or_default().to_lowercase()
        };
        files.sort_by_cached_key(|id| (folded(id), std::cmp::Reverse(age(&self.assets[id]))));
        let mut above: Option<String> = None;
        files
            .into_iter()
            .map(|id| {
                let name = folded(&id);
                let current = name.is_empty() || above.as_ref() != Some(&name);
                above = Some(name);
                AttachedFile {
                    asset_id: id,
                    name: self.assets[&id].sidecar.original_filename.clone(),
                    current,
                }
            })
            .collect()
    }

    /// The files attached to each of `photos`, those in the trash too, in id order.
    pub(crate) fn attached_by_photo(&self, photos: &BTreeSet<Uuid>) -> HashMap<Uuid, Vec<Uuid>> {
        let mut found: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
        for asset in self.assets.values() {
            if let Some(photo) = self.photo_of_asset(asset).filter(|id| photos.contains(id)) {
                found.entry(photo).or_default().push(asset.asset_id);
            }
        }
        for files in found.values_mut() {
            files.sort_unstable();
        }
        found
    }

    /// What tells the photo of `asset` from others with the same bytes: for an attached file, the
    /// photo it is attached to, since editors write equal files for many photos.
    pub(super) fn photo_identity(&self, asset: &AssetState) -> (Hash32, Option<Hash32>) {
        let of = asset.sidecar.photo().map(|photo| {
            let held = self.assets.get(&photo);
            held.map_or_else(|| hash_bytes(photo.as_bytes()), |photo| photo.sidecar.hash)
        });
        (asset.sidecar.hash, of)
    }

    /// Attach the file `asset_id` to `photo`, or, with `None`, let it stand for itself again: one
    /// signed `metadata-update`.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] for an unknown asset, and [`LifecycleError::NotAttachable`] when
    /// the two are in different albums, or when `photo` is the file itself or an attached file, or
    /// the file has files of its own. A refusal writes nothing.
    #[tracing::instrument(skip(self), fields(asset_id = %asset_id, photo = ?photo))]
    pub fn set_attachment(&mut self, asset_id: &Uuid, photo: Option<Uuid>) -> Result<()> {
        if let Some(photo) = photo {
            self.check_attachable(asset_id, &photo)?;
        }
        let stamp = self.next_stamp(asset_id)?;
        self.append_lifecycle(asset_id, Action::MetadataUpdate, None, move |sidecar, _| {
            sidecar.attached_to.set(photo.map(Attachment::to), stamp);
        })?;
        tracing::info!("a file's photo was set");
        Ok(())
    }

    fn check_attachable(&self, asset_id: &Uuid, photo: &Uuid) -> Result<()> {
        let held = |id: &Uuid| {
            let asset = self.assets.get(id);
            asset.ok_or_else(|| LifecycleError::NotFound(format!("asset {id}")))
        };
        let (file, of) = (held(asset_id)?, held(photo)?);
        let has_files = || {
            let files = self.attached_by_photo(&BTreeSet::from([*asset_id]));
            !files.is_empty()
        };
        if asset_id == photo
            || file.album_id != of.album_id
            || of.sidecar.photo().is_some()
            || has_files()
        {
            return Err(LifecycleError::NotAttachable {
                asset_id: *asset_id,
                photo: *photo,
            });
        }
        Ok(())
    }

    /// The register an attached file's create starts with.
    pub(super) fn attached_register(&self, photo: Option<Uuid>) -> Lww<Option<Attachment>> {
        let mut register = Lww::new();
        if let Some(photo) = photo {
            register.set(Some(Attachment::to(photo)), self.document_stamp(1));
        }
        register
    }

    /// `next`, the states about to be written, with those of the files that go with a photo in it:
    /// a photo that goes to the trash takes its files along, and one that comes back brings those
    /// that went with it. A file that was deleted before its photo stays in the trash.
    ///
    /// A file this device cannot write stays where it is, and [`left_behind`](Self::left_behind)
    /// names it. The next write of the photo takes it along, whatever that writes.
    pub(super) fn with_attached(&mut self, mut next: Vec<AssetState>) -> Result<Vec<AssetState>> {
        let device = self.account.device.device_id;
        let mut turns = BTreeMap::new();
        for asset in &next {
            let Some(held) = self.assets.get(&asset.asset_id) else {
                continue;
            };
            let now = asset_is_deleted(asset) != asset_is_deleted(held);
            turns.extend(Turn::of(asset, now, &device).map(|turn| (asset.asset_id, turn)));
        }
        let written: BTreeSet<Uuid> = next.iter().map(|asset| asset.asset_id).collect();
        next.extend(self.followers(&turns, &written)?);
        Ok(next)
    }

    /// The states that bring the files of the photos `turns` to where those are, without the files that
    /// cannot be written here and those `written` anyway.
    fn followers(
        &mut self,
        turns: &BTreeMap<Uuid, Turn>,
        written: &BTreeSet<Uuid>,
    ) -> Result<Vec<AssetState>> {
        let mut next = Vec::new();
        for (photo, id) in self.astray(turns) {
            if written.contains(&id) {
                continue;
            }
            if let Err(error) = self.ensure_writable(&id) {
                tracing::warn!(%photo, file = %id, %error, "a file cannot follow its photo here; it stays");
                continue;
            }
            let turn = &turns[&photo];
            let stay = turn.stays.last().expect("a photo that was in the trash");
            next.push(if turn.trashed {
                // To the copy that the move made of it, as the photo to its own.
                // A photo added to a third album has a copy of the file there too.
                let copy = stay.departed.and_then(|to| {
                    let there = |asset: &&AssetState| {
                        let photo_there = asset.sidecar.photo();
                        photo_there.is_some_and(|entry| link(&photo, &entry) == to)
                    };
                    let mut all = self.assets.values();
                    let copy = all.find(|asset| asset.sidecar.is_copy_of(&id) && there(asset))?;
                    Some(link(&id, &copy.asset_id))
                });
                let deletion = Deletion {
                    until: stay.window.clone().unwrap_or_default(),
                    departed: copy,
                };
                self.next_state(&id, Action::Delete, Some(deletion), |_, _| {})?
            } else {
                let entry = self.trash_entry(&id);
                if !turn.now && !entry.is_some_and(|entry| entry.is_restorable_at(Timestamp::now()))
                {
                    tracing::warn!(%photo, file = %id, "a file's time in the trash is over; it stays");
                    continue;
                }
                self.next_state(&id, Action::TrashRestore, None, |_, _| {})?
            });
            tracing::debug!(%photo, file = %id, trashed = turn.trashed, "a file follows its photo");
        }
        Ok(next)
    }

    /// Each photo of `turns` with each file of it that is not where the photo is and should be.
    fn astray(&self, turns: &BTreeMap<Uuid, Turn>) -> Vec<(Uuid, Uuid)> {
        // Most photos were never in the trash, and looking for files goes through the library.
        if turns.is_empty() {
            return Vec::new();
        }
        let files = self.attached_by_photo(&turns.keys().copied().collect());
        let files = files.into_iter().flat_map(|(photo, files)| {
            let of = files.into_iter().map(move |id| (photo, id));
            of.filter(|(photo, id)| turns[photo].wants(&self.assets[id]))
        });
        let mut files: Vec<(Uuid, Uuid)> = files.collect();
        files.sort_unstable();
        files
    }

    /// The files of `photos` that did not go where their photo went, to the trash or back, when this
    /// device moved it. Asked after each such change: the change itself does not fail for them.
    ///
    /// A file in the trash is purged once its time is over. The next write of the photo takes it along,
    /// and so does [`bring_left_behind`](Self::bring_left_behind).
    #[must_use]
    pub fn left_behind(&self, photos: &[Uuid]) -> Vec<LeftBehind> {
        let left = self.astray(&self.turns_as_they_are(photos)).into_iter();
        left.map(|(photo, asset_id)| {
            let entry = self.trash_entry(&asset_id);
            let is_over = |entry: &TrashEntry| !entry.is_restorable_at(Timestamp::now());
            LeftBehind {
                asset_id,
                photo,
                name: self.assets[&asset_id].sidecar.original_filename.clone(),
                in_trash: entry.is_some(),
                reason: if let Err(error) = self.ensure_writable(&asset_id) {
                    error.to_string()
                } else if entry.as_ref().is_some_and(is_over) {
                    "its time in the trash is over".to_owned()
                } else {
                    "it could not be written at that time, and can be now".to_owned()
                },
            }
        })
        .collect()
    }

    fn turns_as_they_are(&self, photos: &[Uuid]) -> BTreeMap<Uuid, Turn> {
        let device = self.account.device.device_id;
        let held = photos.iter().filter_map(|id| self.assets.get(id));
        held.filter_map(|asset| Some((asset.asset_id, Turn::of(asset, false, &device)?)))
            .collect()
    }

    /// Bring the files that `photo` [left behind](Self::left_behind) to where it is, and say whether
    /// there were any. Those that still cannot be written stay. Nothing is signed on the photo.
    ///
    /// # Errors
    ///
    /// Those of a write, which changes nothing then.
    #[tracing::instrument(skip(self), fields(photo = %photo))]
    pub fn bring_left_behind(&mut self, photo: &Uuid) -> Result<bool> {
        let turns = self.turns_as_they_are(&[*photo]);
        if self.astray(&turns).is_empty() {
            return Ok(false);
        }
        let next = self.followers(&turns, &BTreeSet::new())?;
        if !next.is_empty() {
            let files = next.len();
            let next = self.with_heirs(next)?;
            self.write_states(next)?;
            tracing::info!(files, "files that were left behind are with their photo");
        }
        Ok(true)
    }

    /// Give `entry`, the entry of a photo in another album, a copy of each file attached to
    /// `asset_id` that it has not got.
    pub(super) fn carry_attached(&mut self, asset_id: &Uuid, entry: &Uuid) -> Result<()> {
        if asset_id == entry {
            return Ok(());
        }
        let album_id = self.assets[entry].album_id;
        let has = self.attached_files(entry);
        let has: BTreeSet<Hash32> = has
            .iter()
            .map(|file| self.assets[&file.asset_id].sidecar.hash)
            .collect();
        // The oldest first, so that the ids of the copies are in the order of the versions.
        let mut files = self.attached_files(asset_id);
        files.sort_by_key(|file| age(&self.assets[&file.asset_id]));
        for file in files {
            if !has.contains(&self.assets[&file.asset_id].sidecar.hash) {
                self.new_entry_on(&file.asset_id, album_id, Some(*entry))?;
            }
        }
        Ok(())
    }

    /// Give `to` the files attached to `from`, in the same album, that it has not got.
    pub(super) fn hand_attached(&mut self, from: &Uuid, to: &Uuid) -> Result<()> {
        let hashes = |ws: &Self, id: &Uuid| -> Vec<(Uuid, Hash32)> {
            let files = ws.attached_files(id).into_iter();
            files
                .map(|file| (file.asset_id, ws.assets[&file.asset_id].sidecar.hash))
                .collect()
        };
        let has: BTreeSet<Hash32> = hashes(self, to).into_iter().map(|(_, hash)| hash).collect();
        for (file, hash) in hashes(self, from) {
            if !has.contains(&hash) {
                self.set_attachment(&file, Some(*to))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

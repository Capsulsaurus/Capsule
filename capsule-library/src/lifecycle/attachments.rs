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

use super::entries::went_to;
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
    /// Whether it is the file that is in the trash, and the photo that is not. It does not expire then.
    pub in_trash: bool,
    /// Why it cannot follow.
    pub reason: String,
}

/// What brings a file that was left behind to its photo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    /// It goes to the trash, or comes back from it, itself.
    Follow,
    /// A copy, since its time in the trash is over.
    CopyExpired,
    /// A copy, since the photo is in another album now.
    CopyMoved,
}

/// A file that was left behind.
struct Behind {
    /// The photo as it is now, not the entry of it that the file is attached to when it was moved.
    photo: Uuid,
    file: Uuid,
    way: Way,
}

/// What [`Workspace::look_behind`] finds.
struct Found {
    /// What was left behind, and what brings it back.
    missed: Vec<Behind>,
    /// Each photo with each file that it has a copy of without [the mark](Workspace::mark_copied) that
    /// says so.
    unmarked: Vec<(Uuid, Uuid)>,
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

    /// Whether the photo comes out of the trash now and `file` went there with it, so that what lets the
    /// photo come back lets the file too. One from an earlier stay has a time of its own.
    fn brings(&self, file: &AssetState) -> bool {
        let last = &self.stays[self.stays.len() - 1];
        self.now && !self.trashed && last_delete(file).is_some_and(|(at, ..)| at >= last.from)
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

    /// Whether `asset_id` is hidden ([`Workspace::is_hidden`]), or the photo it is attached to. What
    /// leaves the library asks this.
    #[must_use]
    pub fn is_hidden_with_photo(&self, asset_id: &Uuid) -> bool {
        let photo = self.photo_of(asset_id);
        self.is_hidden(asset_id) || photo.is_some_and(|photo| self.is_hidden(&photo))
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
                if !turn.brings(&self.assets[&id])
                    && !entry.is_some_and(|entry| entry.is_restorable_at(Timestamp::now()))
                {
                    tracing::debug!(%photo, file = %id, "a file's time in the trash is over; the photo gets a copy");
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
    /// device moved it, and those that a living photo left in the trash of an album it was in before.
    /// Asked after each such change: the change itself does not fail for them.
    ///
    /// The next write of the photo takes such a file along, and so does
    /// [`bring_left_behind`](Self::bring_left_behind). One that is in the trash does not expire
    /// meanwhile ([`expired_trash`](Self::expired_trash)).
    #[must_use]
    pub fn left_behind(&self, photos: &[Uuid]) -> Vec<LeftBehind> {
        let left = self.behind(photos).into_iter();
        left.map(|Behind { photo, file, way }| LeftBehind {
            asset_id: file,
            photo,
            name: self.assets[&file].sidecar.original_filename.clone(),
            in_trash: self.is_trashed(&file),
            reason: match way {
                Way::CopyMoved => "the photo went to another album without it".to_owned(),
                Way::CopyExpired => "its time in the trash is over".to_owned(),
                Way::Follow => match self.ensure_writable(&file) {
                    Err(error) => error.to_string(),
                    Ok(()) => "it could not be written at that time, and can be now".to_owned(),
                },
            },
        })
        .collect()
    }

    /// What of `photos` was left behind, and what brings it back.
    fn behind(&self, photos: &[Uuid]) -> Vec<Behind> {
        self.look_behind(photos, false).missed
    }

    /// What of `photos` was left behind, and what of it they have a copy of. With `as_restored` it is
    /// what those of them that are in the trash would miss if they came back now.
    fn look_behind(&self, photos: &[Uuid], as_restored: bool) -> Found {
        let now = Timestamp::now();
        let is_over = |file: &Uuid| {
            let entry = self.trash_entry(file);
            entry.is_some_and(|entry| !entry.is_restorable_at(now))
        };
        let mut turns = self.turns_as_they_are(photos);
        if as_restored {
            for turn in turns.values_mut().filter(|turn| turn.trashed) {
                (turn.trashed, turn.now) = (false, true);
            }
        }
        let mut missed: Vec<Behind> = self
            .astray(&turns)
            .into_iter()
            .map(|(photo, file)| Behind {
                photo,
                file,
                way: if !turns[&photo].brings(&self.assets[&file]) && is_over(&file) {
                    Way::CopyExpired
                } else {
                    Way::Follow
                },
            })
            .collect();

        // What the photo left in the trash of an album before it was moved from there, by this device
        // or by one that could not know of it.
        let device = self.account.device.device_id;
        let (mut turns, mut now_in) = (BTreeMap::new(), BTreeMap::new());
        let is_out = |id: &&Uuid| as_restored || !self.is_trashed(id);
        for photo in photos.iter().filter(is_out) {
            for source in self.departed_into(photo) {
                let mut stays = stays(&self.assets[&source], &device);
                // The last is the departure.
                stays.pop();
                if !stays.is_empty() {
                    let (trashed, now) = (false, false);
                    turns.insert(
                        source,
                        Turn {
                            trashed,
                            now,
                            stays,
                        },
                    );
                    now_in.insert(source, *photo);
                }
            }
        }
        missed.extend(
            self.astray(&turns)
                .into_iter()
                .map(|(source, file)| Behind {
                    photo: now_in[&source],
                    file,
                    way: Way::CopyMoved,
                }),
        );

        // One that the photo has a copy of, in the trash or not, is not missed any more, and neither is
        // one whose copy is gone for good.
        let mut unmarked = Vec::new();
        if missed.iter().any(|file| file.way != Way::Follow) {
            let photos = missed.iter().map(|file| file.photo).collect();
            let has = self.attached_by_photo(&photos);
            missed.retain(|Behind { photo, file, way }| {
                if *way == Way::Follow {
                    return true;
                }
                if self.had_copy(photo, file) {
                    return false;
                }
                let hash = self.assets[file].sidecar.hash;
                let is_copy = |id: &Uuid| id != file && self.assets[id].sidecar.hash == hash;
                let is_there = has.get(photo).is_some_and(|has| has.iter().any(is_copy));
                if is_there {
                    unmarked.push((*photo, *file));
                }
                !is_there
            });
        }
        Found { missed, unmarked }
    }

    /// Whether `photo` is [marked](Self::mark_copied) as having got a copy of `file`.
    fn is_marked(&self, photo: &Uuid, file: &Uuid) -> bool {
        let marks = &self.assets[photo].sidecar.copied_files;
        marks.contains(&link(file, photo))
    }

    /// Whether `photo` got a copy of `file`, here or in an album it was in before. A copy that did not
    /// come along from there, and was not deleted there either, does not count.
    fn had_copy(&self, photo: &Uuid, file: &Uuid) -> bool {
        let hash = self.assets[file].sidecar.hash;
        let stayed = |entry: &Uuid| {
            let files = self.attached_files(entry);
            files
                .iter()
                .any(|file| self.assets[&file.asset_id].sidecar.hash == hash)
        };
        self.is_marked(photo, file)
            || self
                .departed_into(photo)
                .iter()
                .any(|entry| self.is_marked(entry, file) && !stayed(entry))
    }

    /// The assets in the trash that moves ended and that became the living `entry`, over any number of
    /// albums.
    fn departed_into(&self, entry: &Uuid) -> Vec<Uuid> {
        let mut found: Vec<Uuid> = Vec::new();
        let mut queue = vec![*entry];
        while let Some(id) = queue.pop() {
            let from = self.assets.get(&id).map(|asset| &asset.sidecar.copied_from);
            let Some(Some(from)) = from else {
                continue;
            };
            for other in self.photo_entries(&id) {
                let source = other.asset_id;
                if went_to(&self.assets[&source]) == Some(from.link) && !found.contains(&source) {
                    found.push(source);
                    queue.push(source);
                }
            }
        }
        found
    }

    /// Those of the `expired` trash entries that a photo misses, or would miss if it came back from the
    /// trash, with every entry that the photo departed from since. They wait in the trash, because
    /// without one of them nothing would lead from the file to the photo. A photo that is itself among
    /// the `expired` keeps nothing.
    pub(super) fn still_missed(&self, expired: &[Uuid]) -> BTreeSet<Uuid> {
        let over: BTreeSet<&Uuid> = expired.iter().collect();
        // Where the photo of each is now.
        let mut photos = BTreeSet::new();
        for id in expired {
            let mut at = Some(self.photo_of(id).unwrap_or(*id));
            let mut seen = BTreeSet::new();
            while let Some(photo) = at.filter(|photo| seen.insert(*photo)) {
                at = self.heir(&self.assets[&photo]);
                if at.is_none() && !(self.is_trashed(&photo) && over.contains(&photo)) {
                    photos.insert(photo);
                }
            }
        }
        let photos: Vec<Uuid> = photos.into_iter().collect();
        let mut kept = BTreeSet::new();
        for Behind { file, .. } in self.look_behind(&photos, true).missed {
            kept.insert(file);
            // Each entry on the way is the only thing that says where the photo went next.
            let mut at = self.photo_of(&file);
            while let Some(photo) = at.filter(|id| self.is_trashed(id) && kept.insert(*id)) {
                at = self.heir(&self.assets[&photo]);
            }
        }
        kept
    }

    fn turns_as_they_are(&self, photos: &[Uuid]) -> BTreeMap<Uuid, Turn> {
        let device = self.account.device.device_id;
        let held = photos.iter().filter_map(|id| self.assets.get(id));
        held.filter_map(|asset| Some((asset.asset_id, Turn::of(asset, false, &device)?)))
            .collect()
    }

    /// Bring the files that `photo` [left behind](Self::left_behind) to where it is, and say whether
    /// there were any. Those that still cannot be written stay. Nothing is signed on the photo but that
    /// it got a copy of a file.
    ///
    /// # Errors
    ///
    /// Those of a write. What was not brought by then stays left behind.
    #[tracing::instrument(skip(self), fields(photo = %photo))]
    pub fn bring_left_behind(&mut self, photo: &Uuid) -> Result<bool> {
        let behind = self.behind(&[*photo]);
        if behind.is_empty() {
            return Ok(false);
        }
        if behind.iter().any(|file| file.way == Way::Follow) {
            let turns = self.turns_as_they_are(&[*photo]);
            let next = self.followers(&turns, &BTreeSet::new())?;
            if !next.is_empty() {
                let files = next.len();
                let next = self.with_heirs(next)?;
                self.write_states(next)?;
                tracing::info!(files, "files that were left behind are with their photo");
            }
        }
        self.copy_left_behind(&[*photo])?;
        Ok(true)
    }

    /// Give each of `photos` its own copy of the files that it left behind and that cannot come back
    /// themselves: their time in the trash is over, or they are in the trash of another album.
    ///
    /// The photo is then marked as having got it. So is one of `photos`, or the photo of a file among
    /// them, that has a copy and no mark, because an earlier write was cut off or an earlier version
    /// made the copy.
    pub(super) fn copy_left_behind(&mut self, photos: &[Uuid]) -> Result<()> {
        let asked: BTreeSet<Uuid> = photos.iter().copied().collect();
        let of = |id: &Uuid| self.photo_of(id).unwrap_or(*id);
        let owners: BTreeSet<Uuid> = asked.iter().map(of).collect();
        let owners: Vec<Uuid> = owners.into_iter().collect();
        let Found { missed, unmarked } = self.look_behind(&owners, false);
        let mut copied: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
        for (photo, file) in unmarked {
            copied.entry(photo).or_default().push(file);
        }
        let mut done = Ok(());
        for Behind { photo, file, way } in missed {
            if way == Way::Follow || !asked.contains(&photo) {
                continue;
            }
            done = self.copy_to(&file, &photo);
            if done.is_err() {
                break;
            }
            copied.entry(photo).or_default().push(file);
        }
        for (photo, files) in copied {
            self.mark_copied(&photo, &files);
        }
        done
    }

    /// Sign on `photo` that it got a copy of each of `files`, so that a copy the user deletes is not
    /// made again once its purge left nothing that tells of it.
    ///
    /// The copies come first: one without its mark is at worst made twice. So a failure is logged, and
    /// the next write of the photo or of the copy tries again.
    fn mark_copied(&mut self, photo: &Uuid, files: &[Uuid]) {
        let marks: Vec<Uuid> = files.iter().map(|file| link(file, photo)).collect();
        let next = self.next_state(photo, Action::MetadataUpdate, None, move |sidecar, _| {
            sidecar.copied_files.extend(marks);
        });
        let written = next
            .and_then(|next| self.with_heirs(vec![next]))
            .and_then(|next| self.write_states(next));
        match written {
            Ok(()) => {
                tracing::debug!(%photo, ?files, "the photo is marked as having copies of files");
            }
            Err(error) => {
                tracing::warn!(%photo, ?files, %error, "a photo could not be marked as having copies of files");
            }
        }
    }

    /// Make a copy of the attached `file` for `photo`, in its album.
    fn copy_to(&mut self, file: &Uuid, photo: &Uuid) -> Result<()> {
        let album_id = self.assets[photo].album_id;
        let copy = self.new_entry_on(file, album_id, Some(*photo))?;
        tracing::info!(%photo, %file, %copy, "a file that was left in the trash has a copy with its photo");
        Ok(())
    }

    /// Give `to`, a living photo, a copy of each file that `from` left in the trash and that `to` has
    /// not got.
    ///
    /// # Errors
    ///
    /// A copy could not be made, and `to` is not the entry `from` goes to. Nothing would tell of the file
    /// once `from` is in the trash. The entry it goes to has the file named for it instead.
    fn copy_missed(&mut self, from: &Uuid, to: &Uuid) -> Result<()> {
        let is_told_of = self.assets[to].sidecar.is_copy_of(from);
        let (mut copied, mut done) = (Vec::new(), Ok(()));
        for Behind { file, .. } in self.behind(&[*from]) {
            if !self.is_trashed(&file) || self.is_marked(to, &file) {
                continue;
            }
            let has = self.attached_by_photo(&BTreeSet::from([*to]));
            let hash = self.assets[&file].sidecar.hash;
            let is_there = |id: &Uuid| self.assets[id].sidecar.hash == hash;
            if !has.values().flatten().any(is_there) {
                match self.copy_to(&file, to) {
                    Ok(()) => {}
                    Err(error) if is_told_of => {
                        tracing::warn!(%file, photo = %to, %error, "a file that was left in the trash could not be copied; it waits there");
                        continue;
                    }
                    Err(error) => {
                        done = Err(error);
                        break;
                    }
                }
            }
            copied.push(file);
        }
        if !copied.is_empty() {
            self.mark_copied(to, &copied);
        }
        done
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
        self.copy_missed(asset_id, entry)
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
        self.copy_missed(from, to)
    }
}

#[cfg(test)]
mod tests;

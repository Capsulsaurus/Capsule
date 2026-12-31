//! Lost originals that are only somewhere else: under another name in the library, or on another
//! disk (design/filesystem/maintenance, Repair).
//!
//! What identifies an original is its signed size and digest, never its name. A file is hashed only
//! when a lost original has its size. In the library the file itself is renamed to where it belongs,
//! and nothing that is there is replaced. From anywhere else it is copied and only read.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::{fs, io};

use capsule_core::crypto::hash::Hash32;
use jiff::Timestamp;
use serde::Serialize;
use uuid::Uuid;
use walkdir::WalkDir;

use super::{
    Damage, Finding, Found, IntegrityReport, Look, OriginalState, hash_file, io as io_error, look,
};
use crate::import::relocate::{Identity, rename_in};
use crate::library::derivative_root::{DerivativeName, DerivativeRoot, classify_derivative};
use crate::library::media_name::{MediaName, classify_path, unfinished_original};
use crate::lifecycle::import::{create_dir_durable, sync_dir_entries};
use crate::lifecycle::open::is_foreign;
use crate::lifecycle::organize::trash::may_be_purged_at;
use crate::lifecycle::{AssetState, CREATE_METADATA_DIR, LifecycleError, Result, Workspace};

/// A file under `media/` that belongs to nothing in the library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stray {
    /// The file.
    pub path: PathBuf,
    /// Its size in bytes.
    pub bytes: u64,
}

/// Lost originals and the files of this library that hold them, as
/// [`Workspace::locate_originals`] read them.
#[derive(Debug, Default)]
pub struct Located(Vec<LocatedOriginal>);

#[derive(Debug)]
struct LocatedOriginal {
    asset_id: Uuid,
    path: PathBuf,
    /// Where the file was when it was read. It is at `path` once the originals before it were returned.
    seen_at: PathBuf,
    /// The file as it was read, to be renamed. `None` for the original of another asset with the same
    /// bytes, which is copied.
    identity: Option<Identity>,
}

/// What [`Workspace::copy_originals_from`] did.
#[derive(Debug, Default)]
pub struct CopiedOriginals {
    /// Each original that was found, the file that held it, and whether it is in the library now.
    pub found: BTreeMap<Uuid, (PathBuf, Result<()>)>,
    /// How many files and folders could not be read.
    pub unread: usize,
}

/// The originals that are looked for, by what tells them apart.
#[derive(Default)]
struct Wanted(HashMap<u64, HashMap<Hash32, Vec<Uuid>>>);

impl Wanted {
    fn add(&mut self, asset: &AssetState) {
        let Some(size) = signed_size(asset) else {
            return;
        };
        self.0
            .entry(size)
            .or_default()
            .entry(asset.sidecar.hash)
            .or_default()
            .push(asset.asset_id);
    }

    /// The digest of the file at `path` when it is one that is looked for. A file of a size that
    /// none has is not read.
    fn digest_of(&self, path: &Path, size: u64) -> io::Result<Option<Hash32>> {
        let Some(digests) = self.0.get(&size) else {
            return Ok(None);
        };
        let digest = hash_file(path)?;
        Ok(digests.contains_key(&digest).then_some(digest))
    }

    fn assets(&self, size: u64, digest: &Hash32) -> Vec<Uuid> {
        let digests = self.0.get(&size);
        digests
            .and_then(|digests| digests.get(digest))
            .cloned()
            .unwrap_or_default()
    }

    /// No longer look for `asset_id`.
    fn settle(&mut self, size: u64, digest: &Hash32, asset_id: Uuid) {
        let Some(digests) = self.0.get_mut(&size) else {
            return;
        };
        if let Some(assets) = digests.get_mut(digest) {
            assets.retain(|wanted| *wanted != asset_id);
            if assets.is_empty() {
                digests.remove(digest);
            }
        }
        if digests.is_empty() {
            self.0.remove(&size);
        }
    }
}

/// The size of the original, which its chain signs.
pub(super) fn signed_size(asset: &AssetState) -> Option<u64> {
    let head = asset.chain.records().last()?;
    Some(head.manifest.core.plaintext_size)
}

/// Whether `path` is in the folder the library makes in a month's folder for more files of its assets.
pub(in crate::lifecycle) fn is_in_side_folder(path: &Path) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .is_some_and(|dir| dir == CREATE_METADATA_DIR)
}

/// The files of a walk under `media/` that may belong to nothing.
#[derive(Default)]
pub(super) struct Unclaimed {
    strays: Vec<Stray>,
    /// Files with the name of an asset that is not open in their folder. Whether they belong to it is
    /// known once all of `media/` was seen.
    named: Vec<Named>,
}

struct Named {
    id: Uuid,
    /// Whether it is about the asset, by its name or folder, and so cannot be an original.
    is_about: bool,
    stray: Stray,
}

impl Unclaimed {
    /// Look at one file, and keep it unless it plainly belongs to an asset of `workspace`.
    pub(super) fn look_at(&mut self, workspace: &Workspace, entry: &walkdir::DirEntry) {
        let stray = Stray {
            path: entry.path().to_path_buf(),
            bytes: 0,
        };
        let Some((id, name)) = classify_path(entry.path()) else {
            self.strays.push(sized(stray, entry));
            return;
        };
        // What a write left, which a later open removes, unless it may be the lost original under
        // another name.
        let is_leftover = name == MediaName::Unfinished
            && !(unfinished_original(entry.path()).is_some()
                && workspace.may_be_original_of(&id, entry));
        if is_leftover || workspace.purged.contains_key(&id) || workspace.keeps_newer_files(&id) {
            return;
        }
        // Another program may write `{id}.xmp` beside a photo, and that is the photo's.
        let is_about = is_in_side_folder(entry.path())
            || match name {
                MediaName::Record(_) => true,
                MediaName::Original(_) | MediaName::Unknown => is_foreign(entry.path()),
                MediaName::Unfinished => false,
            };
        if let Some(asset) = workspace.assets.get(&id)
            && (is_about || entry.path() == workspace.media_path(asset))
        {
            return;
        }
        self.named.push(Named {
            id,
            is_about,
            stray: sized(stray, entry),
        });
    }

    /// The files that belong to nothing, by path. `found` is where the records of each asset are, and
    /// `findings` what was already said of a file.
    ///
    /// No record of a known asset is one, wherever it lies, and neither is an original that lies with
    /// records of its asset. One that lies alone in another folder is, so that it can be found.
    pub(super) fn settle(
        self,
        workspace: &Workspace,
        found: &Found,
        findings: &[Finding],
    ) -> Vec<Stray> {
        let reported: HashSet<&Path> = findings
            .iter()
            .filter(|finding| finding.damage == Damage::OriginalWithoutRecord)
            .map(|finding| finding.path.as_path())
            .collect();
        let mut strays = self.strays;
        strays.extend(self.named.into_iter().filter_map(|named| {
            let Named {
                id,
                is_about,
                stray,
            } = named;
            let of_one = || {
                found
                    .range((id, PathBuf::new())..)
                    .take_while(|((other, _), _)| *other == id)
            };
            let recorded: Vec<&Path> = of_one()
                .filter(|(_, files)| files.has_record())
                .map(|((_, dir), _)| dir.as_path())
                .collect();
            let opened_in = workspace
                .assets
                .get(&id)
                .map(|asset| workspace.dir_of(asset));
            let dir = stray.path.parent()?;
            let is_known = opened_in.is_some() || of_one().any(|(_, files)| files.names_asset());
            let belongs = if is_known {
                is_about || (recorded.contains(&dir) && opened_in.as_deref() != Some(dir))
            } else {
                reported.contains(stray.path.as_path())
            };
            (!belongs).then_some(stray)
        }));
        strays.sort_by(|a, b| a.path.cmp(&b.path));
        strays
    }
}

fn sized(stray: Stray, entry: &walkdir::DirEntry) -> Stray {
    Stray {
        bytes: entry.metadata().map_or(0, |meta| meta.len()),
        ..stray
    }
}

/// Whether the folder `from` is the library at `root`, lies in it or holds it, whatever links they are
/// named through. A search for lost originals in there would find the library's own.
///
/// # Errors
///
/// One of them could not be looked at.
pub fn overlaps_library(root: &Path, from: &Path) -> io::Result<bool> {
    let from = fs::canonicalize(from)?;
    // `media/` may be a link to another disk, and so may the derivatives.
    for own in [
        root.to_path_buf(),
        root.join("media"),
        DerivativeRoot::of_library(root).path().to_path_buf(),
        root.join(".library"),
    ] {
        let own = match fs::canonicalize(own) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            own => own?,
        };
        if own.starts_with(&from) || from.starts_with(&own) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_not_there(error: &walkdir::Error) -> bool {
    let kind = error.io_error().map(io::Error::kind);
    kind == Some(io::ErrorKind::NotFound)
}

impl Workspace {
    /// Add the files in the tree of the derivatives that belong to nothing here: to no asset, or to one
    /// that keeps its pictures in another folder. The pictures of a purged photo are told apart. A tree that cannot be listed has none to show, and
    /// is no damage: [`derivative_gaps`](Self::derivative_gaps) counts what it lacks.
    pub(super) fn find_stray_derivatives(&self, found: &Found, report: &mut IntegrityReport) {
        let with_more = Self::with_more_than_a_chain(found);
        let is_gone =
            |id: &Uuid| report.unread.is_empty() && self.is_purged(id) && !with_more.contains(id);
        let (mut strays, mut purged) = (Vec::new(), Vec::new());
        let root = walkdir::WalkDir::new(self.derivatives.path()).min_depth(1);
        for entry in root.sort_by_file_name() {
            let entry = match entry {
                Ok(entry) => entry,
                // Made on the first write, so a library may have none.
                Err(error) if is_not_there(&error) => continue,
                Err(error) => {
                    tracing::warn!(%error, "integrity: a part of the derivatives could not be read");
                    continue;
                }
            };
            if entry.file_type().is_dir() {
                continue;
            }
            let named = entry.file_name().to_str().and_then(classify_derivative);
            let belongs = named.is_some_and(|(id, name)| {
                name == DerivativeName::Unfinished
                    || self.keeps_newer_files(&id)
                    || self.assets.get(&id).is_some_and(|asset| {
                        let home = self.home_folder(asset);
                        entry.path().parent() == Some(&self.pictures_dir(&home))
                    })
            });
            if !belongs {
                let path = entry.path().to_path_buf();
                let stray = sized(Stray { path, bytes: 0 }, &entry);
                if named.is_some_and(|(id, _)| is_gone(&id)) {
                    purged.push(stray);
                } else {
                    strays.push(stray);
                }
            }
        }
        report.strays.extend(strays);
        report.purged_pictures = purged;
    }

    /// Whether `asset_id` was purged, and nothing of it is held here. A photo in the trash that lost all
    /// its files but the chain looks like a purged one, but its window is open or the index still has it.
    /// A picture goes by this answer, so where the index does not say, it was not purged.
    fn is_purged(&self, asset_id: &Uuid) -> bool {
        let chain = self.purged.get(asset_id);
        chain.is_some_and(|chain| may_be_purged_at(chain, Timestamp::now()))
            && !self.assets.contains_key(asset_id)
            && !self.keeps_newer_files(asset_id)
            && self.is_indexed_unpurged(asset_id) == Some(false)
    }

    /// The assets that have more records under `media/` than the one chain a purge leaves. Such a photo
    /// may be a held one whose records cannot be read. One with an original never counts as purged.
    fn with_more_than_a_chain(found: &Found) -> HashSet<Uuid> {
        let mut chains = HashSet::new();
        let mut with_more = HashSet::new();
        for ((id, _), files) in found {
            if files.sidecar || files.metadata || !chains.insert(*id) {
                with_more.insert(*id);
            }
        }
        with_more
    }

    /// Remove the pictures of purged photos that `report` names, as the purge would have if it had
    /// seen them. Returns the files removed; one that cannot be removed is logged and left.
    #[tracing::instrument(skip_all, fields(root = %self.root.display()))]
    pub fn remove_purged_pictures(&self, report: &IntegrityReport) -> Vec<PathBuf> {
        let mut removed = Vec::new();
        for picture in &report.purged_pictures {
            let name = picture.path.file_name().and_then(|name| name.to_str());
            // Looked at again: a repair since then may have brought a photo back.
            let is_gone = name
                .and_then(classify_derivative)
                .is_some_and(|(id, _)| self.is_purged(&id));
            if !is_gone {
                continue;
            }
            match fs::remove_file(&picture.path) {
                Ok(()) => removed.push(picture.path.clone()),
                Err(error) => {
                    tracing::warn!(path = %picture.path.display(), %error, "integrity: a picture of a purged photo could not be removed");
                }
            }
        }
        tracing::info!(
            removed = removed.len(),
            "integrity: removed pictures of purged photos"
        );
        removed
    }

    /// Whether the original of `asset_id` is not in its place, and the file `entry` has its size.
    fn may_be_original_of(&self, asset_id: &Uuid, entry: &walkdir::DirEntry) -> bool {
        self.assets.get(asset_id).is_some_and(|asset| {
            matches!(look(&self.media_path(asset)), Look::Absent)
                && entry
                    .metadata()
                    .is_ok_and(|meta| signed_size(asset) == Some(meta.len()))
        })
    }

    /// Look for the lost and damaged originals of `report` in the library itself: among the files
    /// that belong to nothing, the originals that are damaged, because two may be swapped, and the
    /// quarantine, where a repair that was cut may have left one. Then a sound original of another
    /// asset that has the same bytes will do, to copy.
    ///
    /// Reads only. Each finding whose original is found gets its [`found_at`](Finding::found_at),
    /// and that file is no longer reported as one that belongs to nothing.
    #[tracing::instrument(skip_all, fields(root = %self.root.display()))]
    pub fn locate_originals(&self, report: &mut IntegrityReport) -> Located {
        let mut wanted = Wanted::default();
        for finding in report.findings.iter().filter(|f| f.damage.is_original()) {
            if let Some(asset) = self.assets.get(&finding.asset_id) {
                wanted.add(asset);
            }
        }
        let mut located = Located::default();
        if wanted.0.is_empty() {
            return located;
        }
        let of = |damage: Damage| {
            report
                .findings
                .iter()
                .filter(move |finding| finding.damage == damage)
                .map(|finding| finding.path.clone())
        };
        let held = self.quarantined().into_iter().map(|held| held.file);
        let candidates: Vec<PathBuf> = report
            .strays
            .iter()
            .map(|stray| stray.path.clone())
            // Those may be on another disk, from where nothing is renamed.
            .filter(|path| !path.starts_with(self.derivatives.path()))
            .chain(of(Damage::OriginalWithoutRecord))
            .chain(of(Damage::OriginalCorrupt))
            .chain(held)
            .collect();
        for path in candidates {
            if wanted.0.is_empty() {
                break;
            }
            // A link is not followed: what it leads to is not the library's to rename.
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let digest = match wanted.digest_of(&path, meta.len()) {
                Ok(Some(digest)) => digest,
                Ok(None) => continue,
                Err(error) => {
                    tracing::error!(path = %path.display(), %error, "integrity: a file that may be a lost original could not be read");
                    report.unread.push(path);
                    continue;
                }
            };
            // One file is one original, so of several that want it one gets it.
            let Some(asset_id) = wanted.assets(meta.len(), &digest).first().copied() else {
                continue;
            };
            wanted.settle(meta.len(), &digest, asset_id);
            tracing::info!(%asset_id, path = %path.display(), "integrity: a lost original is here under another name");
            located.0.push(LocatedOriginal {
                asset_id,
                seen_at: path.clone(),
                path,
                identity: Some(Identity::of(&meta)),
            });
        }
        self.locate_twins(&wanted, &mut located);
        let places: HashMap<Uuid, &Path> = located
            .0
            .iter()
            .map(|found| (found.asset_id, found.seen_at.as_path()))
            .collect();
        for finding in report
            .findings
            .iter_mut()
            .filter(|f| f.damage.is_original())
        {
            finding.found_at = places
                .get(&finding.asset_id)
                .map(|path| (*path).to_path_buf());
        }
        let taken: HashSet<&Path> = places.into_values().collect();
        report
            .strays
            .retain(|stray| !taken.contains(stray.path.as_path()));
        report.findings.retain(|finding| {
            finding.damage != Damage::OriginalWithoutRecord
                || !taken.contains(finding.path.as_path())
        });
        located
    }

    /// For each original still in `wanted`, take that of another asset with the same bytes: one that
    /// is about to be put back, or one that is sound.
    fn locate_twins(&self, wanted: &Wanted, located: &mut Located) {
        if wanted.0.is_empty() {
            return;
        }
        // Where the file will be, and where it is.
        let mut twins: HashMap<Hash32, (PathBuf, PathBuf)> = HashMap::new();
        for found in &located.0 {
            if let Some(asset) = self.assets.get(&found.asset_id) {
                let places = (self.media_path(asset), found.seen_at.clone());
                twins.insert(asset.sidecar.hash, places);
            }
        }
        for asset in self.assets.values() {
            let digest = asset.sidecar.hash;
            let is_wanted = signed_size(asset)
                .and_then(|size| wanted.0.get(&size))
                .and_then(|digests| digests.get(&digest))
                .is_some_and(|assets| !assets.contains(&asset.asset_id));
            if is_wanted
                && !twins.contains_key(&digest)
                && matches!(self.original_state(asset), OriginalState::Sound)
            {
                let path = self.media_path(asset);
                twins.insert(digest, (path.clone(), path));
            }
        }
        for (digest, assets) in wanted.0.values().flatten() {
            let Some((path, seen_at)) = twins.get(digest) else {
                continue;
            };
            for asset_id in assets {
                tracing::info!(%asset_id, path = %seen_at.display(), "integrity: another photo has the bytes of a lost original");
                located.0.push(LocatedOriginal {
                    asset_id: *asset_id,
                    path: path.clone(),
                    seen_at: seen_at.clone(),
                    identity: None,
                });
            }
        }
    }

    /// Rename each original of `located` to where it belongs. What is there goes to quarantine
    /// first, and when that is itself an original of `located`, it is taken from there. The answer
    /// holds what became of each.
    ///
    /// A run that is cut leaves every file whole, under its old name, its right one or in
    /// quarantine, and the next one looks in all three.
    #[tracing::instrument(skip_all, fields(root = %self.root.display()))]
    pub fn return_originals(&self, located: Located) -> BTreeMap<Uuid, Result<()>> {
        let mut moved = HashMap::new();
        // A copy may be of one that is only now put back, so those come first.
        let (renames, copies): (Vec<_>, Vec<_>) =
            (located.0.into_iter()).partition(|found| found.identity.is_some());
        let mut returned = BTreeMap::new();
        for found in renames {
            let outcome = self.return_original(&found, &mut moved);
            returned.insert(found.asset_id, outcome);
        }
        for found in copies {
            let outcome = self.put_back_original(&found.asset_id, &found.path);
            returned.insert(found.asset_id, outcome.map(|_| ()));
        }
        returned
    }

    fn return_original(
        &self,
        found: &LocatedOriginal,
        moved: &mut HashMap<PathBuf, PathBuf>,
    ) -> Result<()> {
        let asset_id = found.asset_id;
        let asset = self
            .assets
            .get(&asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        self.ensure_in_place(&asset_id)?;
        let signed = asset.sidecar.hash;
        let target = self.media_path(asset);
        let state = self.original_state(asset);
        if matches!(state, OriginalState::Sound) {
            return Ok(());
        }
        let from = moved.get(&found.path).unwrap_or(&found.path).clone();
        let meta = fs::symlink_metadata(&from).map_err(|e| io_error("look at", &from, &e))?;
        // It was hashed just now. Only one that was written to since is read again.
        let is_unwritten = cfg!(unix)
            && (found.identity.as_ref())
                .is_some_and(|read| read.is_unwritten(&Identity::of(&meta)));
        if !meta.is_file() {
            return Err(LifecycleError::OriginalMismatch(asset_id));
        }
        if !is_unwritten && hash_file(&from).map_err(|e| io_error("read", &from, &e))? != signed {
            return Err(LifecycleError::OriginalMismatch(asset_id));
        }
        let owner = self
            .recorded_owner(&asset_id)
            .unwrap_or_else(|| self.owner_once_fetched(asset));
        // Whoever gave it this name may not have flushed it.
        fs::File::open(&from)
            .and_then(|file| file.sync_all())
            .map_err(|e| io_error("fsync", &from, &e))?;
        if let Some(held) = self.clear_place(asset, &state)? {
            moved.insert(target.clone(), held);
        }
        let dir = self.dir_of(asset);
        create_dir_durable(&dir)?;
        rename_in(&from, &target).map_err(|e| io_error("rename", &from, &e))?;
        sync_dir_entries(&dir)?;
        if let Some(left) = from.parent() {
            sync_dir_entries(left)?;
        }
        self.index_original_representation(
            asset,
            usize::try_from(meta.len()).unwrap_or(usize::MAX),
            owner,
        )?;
        tracing::info!(%asset_id, from = %from.display(), to = %target.display(), "integrity: an original is back under its own name");
        Ok(())
    }

    /// Look for the originals of `wanted` in the folder `from`, whatever they are called there, and
    /// copy each one in through [`put_back_original`](Self::put_back_original)'s own steps: verified,
    /// a damaged one in quarantine first. The folder is only read, and links in it are not followed.
    ///
    /// A copy that fails is tried again with the next file that holds the same original.
    #[tracing::instrument(skip(self, wanted), fields(root = %self.root.display(), wanted = wanted.len()))]
    pub fn copy_originals_from(&self, from: &Path, wanted: &BTreeSet<Uuid>) -> CopiedOriginals {
        let mut copied = CopiedOriginals::default();
        let mut left = Wanted::default();
        for asset in wanted.iter().filter_map(|id| self.assets.get(id)) {
            left.add(asset);
        }
        for entry in WalkDir::new(from) {
            if left.0.is_empty() {
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(%error, "integrity: a part of the folder could not be read");
                    copied.unread += 1;
                    continue;
                }
            };
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let read = entry.metadata().map_err(io::Error::from).and_then(|meta| {
                let size = meta.len();
                Ok((size, left.digest_of(path, size)?))
            });
            let (size, digest) = match read {
                Ok((size, Some(digest))) => (size, digest),
                Ok((_, None)) => continue,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "integrity: a file that may be a lost original could not be read");
                    copied.unread += 1;
                    continue;
                }
            };
            for asset_id in left.assets(size, &digest) {
                let Some(asset) = self.assets.get(&asset_id) else {
                    continue;
                };
                let placed = match self.original_state(asset) {
                    OriginalState::Sound => Ok(()),
                    state => self.place_verified(asset, path, &state).map(|_| ()),
                };
                match &placed {
                    // It was written to since it was read.
                    Err(LifecycleError::OriginalMismatch(_)) => {
                        copied.unread += 1;
                        continue;
                    }
                    Ok(()) => {
                        tracing::info!(%asset_id, from = %path.display(), "integrity: a lost original was copied in");
                        left.settle(size, &digest, asset_id);
                    }
                    Err(error) => {
                        tracing::error!(%asset_id, from = %path.display(), %error, "integrity: a lost original was found and could not be copied in");
                    }
                }
                // Of several failures the first says what is wrong.
                let is_news = placed.is_ok() || !copied.found.contains_key(&asset_id);
                if is_news {
                    copied.found.insert(asset_id, (path.to_path_buf(), placed));
                }
            }
        }
        tracing::info!(
            found = copied.found.len(),
            unread = copied.unread,
            "integrity: the folder was searched"
        );
        copied
    }
}

#[cfg(test)]
mod tests;

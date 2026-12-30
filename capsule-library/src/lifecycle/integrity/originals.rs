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
use serde::Serialize;
use uuid::Uuid;
use walkdir::WalkDir;

use super::{Damage, Files, Finding, IntegrityReport, hash_file, io as io_error};
use crate::import::relocate::{Identity, rename_in};
use crate::library::paths::{SIBLING_LOG_SUFFIXES, is_sidecar_file_name};
use crate::lifecycle::import::{create_dir_durable, sync_dir_entries};
use crate::lifecycle::open::is_foreign;
use crate::lifecycle::{
    AssetState, CREATE_METADATA_DIR, LifecycleError, Result, Workspace, media_dir,
};

/// How deep below `media/` the files of an asset are: year, month, file.
pub(super) const FILE_DEPTH: usize = 3;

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
    identity: Identity,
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

/// The id `stem` spells the way the library names its files, and no other spelling.
pub(super) fn named_id(stem: &str) -> Option<Uuid> {
    let id = Uuid::parse_str(stem).ok()?;
    (id.simple().to_string() == stem).then_some(id)
}

/// The sealed metadata's ending, after the id.
pub(super) const METADATA_ENDING: &str = "metadata.bin";

/// Whether `name` is that of a record the library writes beside an original.
fn is_record(name: &str) -> bool {
    is_sidecar_file_name(name)
        || SIBLING_LOG_SUFFIXES
            .iter()
            .any(|suffix| name.ends_with(suffix))
        || name.ends_with(&format!(".{METADATA_ENDING}"))
}

/// The files of a walk under `media/` that may belong to nothing.
#[derive(Default)]
pub(super) struct Unclaimed {
    strays: Vec<Stray>,
    /// Files in a folder with the name of an asset that is not open there. Whether they belong to it
    /// is known once the whole folder was seen.
    named: Vec<(Uuid, Stray)>,
}

impl Unclaimed {
    /// Look at one file, and keep it unless it plainly belongs to an asset of `workspace`.
    pub(super) fn look_at(&mut self, workspace: &Workspace, entry: &walkdir::DirEntry) {
        let name = entry.file_name().to_string_lossy();
        let stray = || Stray {
            path: entry.path().to_path_buf(),
            bytes: entry.metadata().map_or(0, |meta| meta.len()),
        };
        let dir = entry.path().parent().unwrap_or(&workspace.root);
        let Some((id, rest)) = name
            .split_once('.')
            .and_then(|(stem, rest)| Some((named_id(stem)?, rest)))
        else {
            self.strays.push(stray());
            return;
        };
        if entry.depth() != FILE_DEPTH {
            let is_kept = entry.depth() == FILE_DEPTH + 1
                && dir
                    .file_name()
                    .is_some_and(|dir| dir == "derivatives" || dir == CREATE_METADATA_DIR);
            if !is_kept {
                self.strays.push(stray());
            }
            return;
        }
        // What a write left, which a later open removes; `{id}.tmp` is an original.
        let is_leftover = Path::new(rest).extension().is_some_and(|ext| ext == "tmp");
        if is_leftover || workspace.purged.contains_key(&id) || workspace.keeps_newer_files(&id) {
            return;
        }
        match workspace.assets.get(&id) {
            Some(asset) if media_dir(&workspace.root, asset.capture_utc) == dir => {
                // Another program may write `{id}.xmp` beside a photo, and that is the photo's.
                let is_its_own = is_record(&name)
                    || is_foreign(rest)
                    || entry.path() == workspace.media_path(asset);
                if !is_its_own {
                    self.strays.push(stray());
                }
            }
            _ => self.named.push((id, stray())),
        }
    }

    /// The files that belong to nothing, by path. `found` is what each folder holds of each asset,
    /// and `findings` what was already said of a file.
    pub(super) fn settle(
        self,
        found: &BTreeMap<(PathBuf, Uuid), Files>,
        findings: &[Finding],
    ) -> Vec<Stray> {
        let reported: HashSet<&Path> = findings
            .iter()
            .filter(|finding| finding.damage == Damage::OriginalWithoutRecord)
            .map(|finding| finding.path.as_path())
            .collect();
        let mut strays = self.strays;
        strays.extend(self.named.into_iter().filter_map(|(id, stray)| {
            let dir = stray.path.parent()?.to_path_buf();
            let has_record = found
                .get(&(dir, id))
                .is_some_and(|files| files.sidecar || files.chain);
            (!has_record && !reported.contains(stray.path.as_path())).then_some(stray)
        }));
        strays.sort_by(|a, b| a.path.cmp(&b.path));
        strays
    }
}

impl Workspace {
    /// Look for the lost and damaged originals of `report` in the library itself: among the files
    /// that belong to nothing, the originals that are damaged, because two may be swapped, and the
    /// quarantine, where a repair that was cut may have left one.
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
        let candidates = report
            .strays
            .iter()
            .map(|stray| stray.path.clone())
            .chain(of(Damage::OriginalWithoutRecord))
            .chain(of(Damage::OriginalCorrupt))
            .chain(held);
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
                    tracing::warn!(path = %path.display(), %error, "integrity: a file that may be a lost original could not be read");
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
                path,
                identity: Identity::of(&meta),
            });
        }
        let places: HashMap<Uuid, &Path> = located
            .0
            .iter()
            .map(|found| (found.asset_id, found.path.as_path()))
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

    /// Rename each original of `located` to where it belongs. What is there goes to quarantine
    /// first, and when that is itself an original of `located`, it is taken from there. The answer
    /// holds what became of each.
    ///
    /// A run that is cut leaves every file whole, under its old name, its right one or in
    /// quarantine, and the next one looks in all three.
    #[tracing::instrument(skip_all, fields(root = %self.root.display()))]
    pub fn return_originals(&self, located: Located) -> BTreeMap<Uuid, Result<()>> {
        let mut moved = HashMap::new();
        located
            .0
            .into_iter()
            .map(|found| (found.asset_id, self.return_original(&found, &mut moved)))
            .collect()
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
        let signed = asset.sidecar.hash;
        let target = self.media_path(asset);
        if self.has_sound_original(asset) {
            return Ok(());
        }
        let from = moved.get(&found.path).unwrap_or(&found.path).clone();
        let meta = fs::symlink_metadata(&from).map_err(|e| io_error("look at", &from, &e))?;
        // It was hashed just now. Only one that was written to since is read again.
        let is_unwritten = cfg!(unix) && found.identity.is_unwritten(&Identity::of(&meta));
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
        if fs::symlink_metadata(&target).is_ok() {
            let held = self.quarantine(&target, asset_id, Damage::OriginalCorrupt)?;
            moved.insert(target.clone(), held);
        }
        let dir = media_dir(&self.root, asset.capture_utc);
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
                let placed = if self.has_sound_original(asset) {
                    Ok(())
                } else {
                    self.place_verified(asset, path).map(|_| ())
                };
                match &placed {
                    Ok(()) => {
                        tracing::info!(%asset_id, from = %path.display(), "integrity: a lost original was copied in");
                        left.settle(size, &digest, asset_id);
                    }
                    Err(error) => {
                        tracing::error!(%asset_id, from = %path.display(), %error, "integrity: a lost original was found and could not be copied in");
                    }
                }
                copied.found.insert(asset_id, (path.to_path_buf(), placed));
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

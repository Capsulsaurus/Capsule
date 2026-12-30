//! Local integrity: find what is damaged in this library, set irreplaceable bytes aside, and put
//! back what can be (design/filesystem/maintenance, Self-Validation and Repair).
//!
//! [`Workspace::check`] reads and changes nothing. Everything that changes a file looks at that
//! file again first and leaves one that is sound, so a report that has aged, or an index that is
//! behind, never costs healthy data. What fails validation is moved to `.library/quarantine/`
//! before anything takes its place, and only [`Workspace::discard_quarantined`], which a person
//! asks for, removes it.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use capsule_core::cbor;
use capsule_core::crypto::hash::{self, Hash32};
use capsule_core::crypto::provenance::{ProvenanceRecord, sealing_manifest};
use capsule_core::doctor::Code;
use capsule_core::sidecar::{SIDECAR_SCHEMA_V1, SidecarV1};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use walkdir::WalkDir;

use super::import::{create_dir_durable, sync_dir_entries};
use super::newer::newer_files;
use super::open::{original_extension, read_chain, signed_original_extension};
use super::{AssetState, LifecycleError, Result, Workspace, media_dir, now_rfc3339};
use crate::bounded::read_whole;
use crate::library::load_receipts;
use crate::library::media_name::{MediaName, Record, asset_named, classify_path, original_name};
use crate::utils::paths::write_durable;

/// The one version of a quarantine note this build writes and reads.
const NOTE_VERSION: u16 = 1;
const NOTE_FILE: &str = "reason.cbor";

fn quarantine_dir(root: &Path) -> PathBuf {
    root.join(".library").join("quarantine")
}

/// What is wrong with one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Damage {
    /// An original with neither a sidecar nor a chain.
    OriginalWithoutRecord,
    /// The sidecar of a chained asset is missing or does not decode.
    SidecarUnreadable,
    /// The sidecar names another asset, its signature does not verify, or the chain beside it
    /// seals another version.
    SidecarRefused,
    /// A sidecar with no chain beside it. It is reported and never touched.
    ChainMissing,
    /// The chain does not decode, or does not walk from its `create`.
    ChainUnreadable,
    /// A record of the chain does not verify.
    ChainRefused,
    /// The original's bytes are not the ones its sidecar signs.
    OriginalCorrupt,
    /// The original should be on this device and is not.
    OriginalMissing,
}

impl Damage {
    /// Its row in the table of findings, which says who acts on it and how.
    #[must_use]
    pub const fn code(self) -> Code {
        match self {
            Self::OriginalWithoutRecord => Code::OriginalWithoutRecord,
            Self::SidecarUnreadable => Code::SidecarUnreadable,
            Self::SidecarRefused => Code::SidecarRefused,
            Self::ChainMissing => Code::ChainMissing,
            Self::ChainUnreadable => Code::ChainUnreadable,
            Self::ChainRefused => Code::ChainRefused,
            Self::OriginalCorrupt => Code::OriginalCorrupt,
            Self::OriginalMissing => Code::OriginalMissing,
        }
    }
}

/// One damaged file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// The asset, by its files' name.
    pub asset_id: Uuid,
    /// The damaged file, or where the missing one belongs.
    pub path: PathBuf,
    /// What is wrong.
    pub damage: Damage,
    /// For an original: whether this library holds the server's receipt for the asset. Without
    /// one, this may have been the only copy.
    pub server_copy: bool,
}

/// What [`Workspace::check`] looked at and found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntegrityReport {
    /// Assets whose files were looked at.
    pub assets: usize,
    /// Originals whose bytes were hashed.
    pub originals_hashed: usize,
    /// Whether the byte budget left an original unhashed.
    pub cut_short: bool,
    /// Every damaged file, by asset.
    pub findings: Vec<Finding>,
}

/// Why a file is in quarantine, and where it was.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Note {
    version: u16,
    asset_id: Uuid,
    /// The file's place under the library, one component each.
    origin: Vec<String>,
    damage: Damage,
    at: String,
}

/// One file held in quarantine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Quarantined {
    /// Names the entry, for [`Workspace::discard_quarantined`].
    pub id: Uuid,
    /// The asset the file was named for.
    pub asset_id: Uuid,
    /// The held file, its bytes as they were.
    pub file: PathBuf,
    /// Where it was.
    pub origin: PathBuf,
    /// What was wrong with it.
    pub damage: Damage,
    /// When it was set aside, RFC 3339.
    pub at: String,
}

/// The files under `media/` named for one asset.
#[derive(Default)]
struct Files {
    sidecar: bool,
    chain: bool,
}

fn io(what: &str, path: &Path, error: &std::io::Error) -> LifecycleError {
    LifecycleError::Io(format!("{what} {}: {error}", path.display()))
}

fn hash_file(path: &Path) -> std::io::Result<Hash32> {
    fs::File::open(path).and_then(hash::hash_reader)
}

impl Workspace {
    /// Check every asset's files: its sidecar decodes, names it and is signed, its chain
    /// verifies record by record, nothing lies about without a record, and no original this
    /// device should hold is missing. With `content`, hash each original here against the digest
    /// its sidecar signs, which reads every byte of the library.
    pub fn check(&self, content: bool) -> IntegrityReport {
        self.check_within(content.then_some(u64::MAX))
    }

    /// [`check`](Self::check), hashing at most `budget` bytes of originals, or none without one. An
    /// original that would exceed it is passed over, and the report says that it was cut short.
    #[tracing::instrument(skip(self), fields(root = %self.root.display()))]
    pub fn check_within(&self, budget: Option<u64>) -> IntegrityReport {
        let mut left = budget;
        let mut report = IntegrityReport::default();
        let mut found: BTreeMap<(PathBuf, Uuid), Files> = BTreeMap::new();
        for entry in WalkDir::new(self.root.join("media"))
            .min_depth(3)
            .max_depth(3)
            .into_iter()
            .filter_map(std::result::Result::ok)
            .filter(|entry| entry.file_type().is_file())
        {
            let (Some((id, name)), Some(dir)) =
                (classify_path(entry.path()), entry.path().parent())
            else {
                continue;
            };
            let files = found.entry((dir.to_path_buf(), id)).or_default();
            files.sidecar |= name == MediaName::Record(Record::Sidecar);
            files.chain |= name == MediaName::Record(Record::Chain);
        }
        for ((dir, id), files) in &found {
            if self.purged.contains_key(id) {
                continue;
            }
            // What a newer version wrote reads as nothing here, and is no damage. Read from the
            // files, not from what `open` found: they may have been damaged since.
            if !self.assets.contains_key(id)
                && let Some(newer) = newer_files(dir, id)
            {
                tracing::debug!(asset_id = %id, %newer, "integrity: a newer version wrote it; not judged");
                continue;
            }
            let held = self
                .assets
                .get(id)
                .filter(|asset| media_dir(&self.root, asset.capture_utc) == *dir);
            let Some(damage) = (match held {
                Some(asset) => self.record_damage(asset),
                None => self.unheld_damage(dir, id, files),
            }) else {
                continue;
            };
            let file = match damage {
                Damage::OriginalWithoutRecord => original_extension(dir, id)
                    .map_or_else(String::new, |ext| original_name(id, &ext)),
                Damage::ChainUnreadable | Damage::ChainRefused => Record::Chain.file_name(id),
                _ => Record::Sidecar.file_name(id),
            };
            report.findings.push(Finding {
                asset_id: *id,
                path: dir.join(file),
                damage,
                server_copy: held.is_some_and(|asset| self.has_receipt(asset)),
            });
        }
        let mut assets: Vec<&AssetState> = self.assets.values().collect();
        assets.sort_unstable_by_key(|asset| asset.asset_id);
        for asset in assets {
            report.assets += 1;
            let path = self.media_path(asset);
            let damage = if path.is_file() {
                let Some(left) = &mut left else {
                    continue;
                };
                let size = path.metadata().map_or(0, |meta| meta.len());
                let Some(after) = left.checked_sub(size) else {
                    report.cut_short = true;
                    continue;
                };
                *left = after;
                report.originals_hashed += 1;
                match hash_file(&path) {
                    Ok(found) if found == asset.sidecar.hash => continue,
                    _ => Damage::OriginalCorrupt,
                }
            } else if self.should_hold_original(asset) {
                Damage::OriginalMissing
            } else {
                continue;
            };
            report.findings.push(Finding {
                asset_id: asset.asset_id,
                path,
                damage,
                server_copy: self.has_receipt(asset),
            });
        }
        report
            .findings
            .sort_by_key(|finding| (finding.asset_id, finding.damage));
        for finding in &report.findings {
            tracing::warn!(
                asset_id = %finding.asset_id,
                path = %finding.path.display(),
                damage = ?finding.damage,
                server_copy = finding.server_copy,
                "integrity: damaged"
            );
        }
        tracing::info!(
            assets = report.assets,
            hashed = report.originals_hashed,
            damaged = report.findings.len(),
            "integrity: checked"
        );
        report
    }

    /// What is wrong with the signed files of an asset this workspace opened, if anything.
    fn record_damage(&self, asset: &AssetState) -> Option<Damage> {
        // The file is read again: the held state is what it was when the library opened.
        let sidecar = match self.read_sidecar(&self.sidecar_path(asset)) {
            None => return Some(Damage::SidecarUnreadable),
            Some(sidecar) if sidecar.uuid != asset.asset_id || !sidecar.verify(&self.directory) => {
                return Some(Damage::SidecarRefused);
            }
            Some(sidecar) => sidecar,
        };
        let Ok(chain) = read_chain(&self.provenance_path(asset)) else {
            return Some(Damage::ChainUnreadable);
        };
        if !is_sealed_in(&sidecar, chain.records()) {
            return Some(Damage::SidecarRefused);
        }
        self.chain_stands(
            asset.asset_id,
            asset.album_id,
            chain.records(),
            &self.directory,
        )
        .is_err_and(|fault| !fault.pending)
        .then_some(Damage::ChainRefused)
    }

    /// What is wrong with files whose asset this workspace could not open.
    fn unheld_damage(&self, dir: &Path, id: &Uuid, files: &Files) -> Option<Damage> {
        if files.chain {
            if read_chain(&Record::Chain.path_in(dir, id)).is_err() {
                return Some(Damage::ChainUnreadable);
            }
            return Some(match self.read_sidecar(&Record::Sidecar.path_in(dir, id)) {
                None => Damage::SidecarUnreadable,
                Some(_) => Damage::SidecarRefused,
            });
        }
        if files.sidecar {
            return Some(Damage::ChainMissing);
        }
        // Another month's directory may hold the asset's files: those are its record.
        (!self.assets.contains_key(id) && original_extension(dir, id).is_some())
            .then_some(Damage::OriginalWithoutRecord)
    }

    fn read_sidecar(&self, path: &Path) -> Option<SidecarV1> {
        SidecarV1::from_canonical_slice(&read_whole(path).ok()?, SIDECAR_SCHEMA_V1).ok()
    }

    /// Whether the asset's original belongs on this device: the index says this device owns it,
    /// or this device made the asset and holds no receipt for it. Any other absent original was
    /// never fetched, or was evicted.
    fn should_hold_original(&self, asset: &AssetState) -> bool {
        let owned = self
            .library
            .db
            .representations_for(&asset.asset_id.to_string())
            .is_ok_and(|rows| {
                rows.iter()
                    .any(|row| row.tier == "original" && row.is_owned_original)
            });
        owned
            || (asset.sidecar.device_id == self.account.device.device_id
                && !self.has_receipt(asset))
    }

    pub(super) fn has_receipt(&self, asset: &AssetState) -> bool {
        load_receipts(&self.root, &asset.asset_id, Some(asset.capture_utc))
            .is_ok_and(|receipts| !receipts.is_empty())
    }

    /// Repair what this library can by itself: a damaged sidecar is rebuilt from the sealed
    /// metadata its chain commits to, and an original with no record is set aside. `true` when
    /// the finding is settled. A damaged original needs
    /// [`put_back_original`](Self::put_back_original), and a damaged chain is only reported.
    ///
    /// # Errors
    ///
    /// The I/O or index failure that stopped the repair. The damaged file is where it was, or in
    /// quarantine.
    #[tracing::instrument(skip_all, fields(asset_id = %finding.asset_id, damage = ?finding.damage))]
    pub fn repair(&mut self, finding: &Finding) -> Result<bool> {
        if self.keeps_newer_files(&finding.asset_id) {
            tracing::info!(
                "integrity: a newer version wrote this asset; its files stay as they are"
            );
            return Ok(false);
        }
        match finding.damage {
            Damage::OriginalWithoutRecord => {
                let dir = finding.path.parent().unwrap_or(&self.root);
                let recorded = [Record::Sidecar, Record::Chain]
                    .iter()
                    .any(|record| record.path_in(dir, &finding.asset_id).exists());
                if recorded || self.assets.contains_key(&finding.asset_id) {
                    return Ok(false);
                }
                self.quarantine(&finding.path, finding.asset_id, finding.damage)?;
                Ok(true)
            }
            Damage::SidecarUnreadable | Damage::SidecarRefused => self.rebuild_sidecar(finding),
            _ => Ok(false),
        }
    }

    /// Write the sidecar the asset's sealed metadata carries in place of a damaged one.
    fn rebuild_sidecar(&mut self, finding: &Finding) -> Result<bool> {
        let id = finding.asset_id;
        let Some(dir) = finding.path.parent() else {
            return Ok(false);
        };
        let chain_path = Record::Chain.path_in(dir, &id);
        let blob_path = Record::SealedMetadata.path_in(dir, &id);
        let (Ok(chain), Ok(blob)) = (read_chain(&chain_path), read_whole(&blob_path)) else {
            tracing::error!("integrity: no sealed metadata here to rebuild the sidecar from");
            return Ok(false);
        };
        if self.read_sidecar(&finding.path).is_some_and(|held| {
            held.uuid == id && held.verify(&self.directory) && is_sealed_in(&held, chain.records())
        }) {
            return Ok(false);
        }
        let Some(album) = chain.records().last().map(|r| r.manifest.core.album_id) else {
            return Ok(false);
        };
        let sidecar =
            match self.open_sealed_sidecar(id, album, chain.records(), &blob, &self.directory) {
                Ok(sidecar) => sidecar,
                Err(error) => {
                    tracing::error!(%error, "integrity: the sealed metadata does not stand either");
                    return Ok(false);
                }
            };
        if finding.path.exists() {
            self.quarantine(&finding.path, id, finding.damage)?;
        }
        write_durable(&finding.path, &sidecar.to_canonical_vec())
            .map_err(|e| io("write", &finding.path, &e))?;
        let asset = self.restore_one_asset(&chain_path, id)?;
        self.index_asset_row(&asset)?;
        self.assets.insert(id, asset);
        self.unanchored
            .retain(|unanchored| unanchored.path != finding.path);
        tracing::info!("integrity: the sidecar was rebuilt from the sealed metadata");
        Ok(true)
    }

    /// Put the original at `src`, fetched back from the server, in the place of a damaged or
    /// missing one, or back on this device after the cache sweep took it. A damaged file goes to
    /// quarantine first. `false` when the original here is sound after all, which leaves it.
    ///
    /// The original keeps the owner its cache row names. With no row it is this device's own,
    /// which the sweep never takes, when this device made the asset, and otherwise the sweep's to
    /// take again.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] when the workspace does not hold `asset_id`,
    /// [`LifecycleError::OriginalMismatch`] when `src` is not the original the asset's sidecar
    /// signs (nothing has moved), and the I/O or index failure that stopped the write.
    #[tracing::instrument(skip(self, src), fields(%asset_id))]
    pub fn put_back_original(&self, asset_id: &Uuid, src: &Path) -> Result<bool> {
        let asset = self
            .assets
            .get(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        let signed = asset.sidecar.hash;
        let path = self.media_path(asset);
        if path.exists() && hash_file(&path).is_ok_and(|found| found == signed) {
            return Ok(false);
        }
        if hash_file(src).map_err(|e| io("read", src, &e))? != signed {
            return Err(LifecycleError::OriginalMismatch(*asset_id));
        }
        let owner = self
            .recorded_owner(asset_id)
            .unwrap_or_else(|| self.owner_once_fetched(asset));
        if path.exists() {
            self.quarantine(&path, *asset_id, Damage::OriginalCorrupt)?;
        }
        let bytes = self.place_original_from(asset, src, signed)?;
        self.index_original_representation(
            asset,
            usize::try_from(bytes).unwrap_or(usize::MAX),
            owner,
        )?;
        tracing::info!(bytes, ?owner, "integrity: the original was put back");
        Ok(true)
    }

    /// The original of `asset`, which this library does not hold yet, when a file here already is it:
    /// its ending, which can be another than the asset's, and its length. A file that cannot be read
    /// is not known to be it.
    pub(super) fn original_in_place(&self, asset: &AssetState) -> Option<(String, u64)> {
        let dir = media_dir(&self.root, asset.capture_utc);
        let ending = signed_original_extension(&dir, &asset.sidecar)?;
        let path = dir.join(original_name(&asset.asset_id, &ending));
        let is_signed = hash_file(&path).is_ok_and(|found| found == asset.sidecar.hash);
        let length = fs::metadata(&path).ok()?.len();
        is_signed.then_some((ending, length))
    }

    /// Set aside every file that has the name of the original of `asset` and is not it, so that the
    /// signed one can be placed. None is deleted: one may be all that is left of another photo.
    pub(super) fn set_aside_other_originals(&self, asset: &AssetState) -> Result<()> {
        let dir = media_dir(&self.root, asset.capture_utc);
        while let Some(ending) = signed_original_extension(&dir, &asset.sidecar) {
            let path = dir.join(original_name(&asset.asset_id, &ending));
            if hash_file(&path).is_ok_and(|found| found == asset.sidecar.hash) {
                break;
            }
            self.quarantine(&path, asset.asset_id, Damage::OriginalCorrupt)?;
        }
        Ok(())
    }

    /// Move `path` into quarantine with the reason, durably, the reason first.
    fn quarantine(&self, path: &Path, asset_id: Uuid, damage: Damage) -> Result<PathBuf> {
        let entry = quarantine_dir(&self.root).join(Uuid::now_v7().simple().to_string());
        create_dir_durable(&entry)?;
        let origin = path
            .strip_prefix(&self.root)
            .unwrap_or(path)
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect();
        let note = cbor::to_canonical_vec(&Note {
            version: NOTE_VERSION,
            asset_id,
            origin,
            damage,
            at: now_rfc3339(),
        })
        .map_err(|e| LifecycleError::Cbor(e.to_string()))?;
        let note_path = entry.join(NOTE_FILE);
        write_durable(&note_path, &note).map_err(|e| io("write", &note_path, &e))?;
        let held = entry.join(path.file_name().unwrap_or_default());
        fs::rename(path, &held).map_err(|e| io("quarantine", path, &e))?;
        sync_dir_entries(&entry)?;
        if let Some(dir) = path.parent() {
            sync_dir_entries(dir)?;
        }
        tracing::warn!(%asset_id, ?damage, held = %held.display(), "integrity: set aside in quarantine");
        Ok(held)
    }

    /// Every file in quarantine, oldest first.
    pub fn quarantined(&self) -> Vec<Quarantined> {
        let Ok(entries) = fs::read_dir(quarantine_dir(&self.root)) else {
            return Vec::new();
        };
        let mut held: Vec<Quarantined> = entries
            .filter_map(std::result::Result::ok)
            .filter_map(|entry| {
                let id = Uuid::parse_str(entry.file_name().to_str()?).ok()?;
                let read = fs::read(entry.path().join(NOTE_FILE)).ok();
                let note = read.and_then(|bytes| cbor::from_slice::<Note>(&bytes).ok());
                let Some(note) = note.filter(|note| note.version == NOTE_VERSION) else {
                    tracing::warn!(%id, "integrity: a quarantine note cannot be read; its file stays");
                    return None;
                };
                let origin: PathBuf = note.origin.iter().collect();
                let file = entry.path().join(origin.file_name()?);
                // The note lands before the file: one without a file is a move that never ran.
                file.is_file().then_some(Quarantined {
                    id,
                    asset_id: note.asset_id,
                    file,
                    origin,
                    damage: note.damage,
                    at: note.at,
                })
            })
            .collect();
        held.sort_unstable_by_key(|entry| entry.id);
        held
    }

    /// Delete one file from quarantine for good. Only a person asks for this.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] when no entry has this id, or the I/O failure.
    #[tracing::instrument(skip(self))]
    pub fn discard_quarantined(&self, id: &Uuid) -> Result<()> {
        let entry = quarantine_dir(&self.root).join(id.simple().to_string());
        if !entry.is_dir() {
            return Err(LifecycleError::NotFound(format!("quarantine entry {id}")));
        }
        fs::remove_dir_all(&entry).map_err(|e| io("remove", &entry, &e))?;
        tracing::info!("integrity: a quarantined file was discarded on request");
        Ok(())
    }

    /// Delete every cache entry of an asset this library does not know: its rows and its files
    /// under `index/`. An asset with any file under `media/` is known, whether or not it opened,
    /// and nothing under `media/` is touched. Returns how many assets' entries went.
    ///
    /// # Errors
    ///
    /// The index or I/O failure that stopped it.
    #[tracing::instrument(skip(self))]
    pub fn prune_cache_entries(&self) -> Result<usize> {
        let db_error = |e: rusqlite::Error| LifecycleError::Db(e.to_string());
        let mut on_disk: HashSet<Uuid> = HashSet::new();
        for entry in WalkDir::new(self.root.join("media")) {
            // A tree that cannot be listed whole says nothing about what is absent from it.
            let entry = entry.map_err(|e| LifecycleError::Io(e.to_string()))?;
            on_disk.extend(asset_named(entry.path()));
        }
        let mut pruned = 0;
        let cache = self.root.join("index");
        for uuid in self.library.db.represented_assets().map_err(db_error)? {
            let Ok(id) = Uuid::parse_str(&uuid) else {
                continue;
            };
            if on_disk.contains(&id) || self.assets.contains_key(&id) {
                continue;
            }
            for path in self.cache_paths(&id)? {
                if path.starts_with(&cache) && path.is_file() {
                    fs::remove_file(&path).map_err(|e| io("remove", &path, &e))?;
                }
            }
            self.library
                .db
                .remove_representations(&uuid)
                .map_err(db_error)?;
            pruned += 1;
        }
        tracing::info!(pruned, "integrity: cache entries of unknown assets removed");
        Ok(pruned)
    }
}

/// Whether `sidecar` is the version of the metadata the chain `records` seals.
fn is_sealed_in(sidecar: &SidecarV1, records: &[ProvenanceRecord]) -> bool {
    sealing_manifest(records).is_some_and(|sealing| sidecar.is_sealed_by(sealing))
}

#[cfg(test)]
mod tests;

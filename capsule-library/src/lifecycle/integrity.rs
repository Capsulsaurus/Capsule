//! Local integrity: find what is damaged in this library, set irreplaceable bytes aside, and put
//! back what can be (design/filesystem/maintenance, Self-Validation and Repair).
//!
//! [`Workspace::check`] reads and changes nothing. Everything that changes a file looks at that
//! file again first and leaves one that is sound, so a report that has aged, or an index that is
//! behind, never costs healthy data. What fails validation is moved to `.library/quarantine/`
//! before anything takes its place, and only [`Workspace::discard_quarantined`], which a person
//! asks for, removes it. An original that is only somewhere else is found by its digest
//! ([`originals`]).

mod originals;

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use capsule_core::cbor;
use capsule_core::crypto::hash::{self, Hash32};
use capsule_core::crypto::provenance::{ProvenanceRecord, sealing_manifest};
use capsule_core::doctor::Code;
use capsule_core::domain::CaptureTime;
use capsule_core::sidecar::{SIDECAR_SCHEMA_V1, SidecarV1};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use walkdir::WalkDir;

pub use self::originals::{CopiedOriginals, Located, Stray, overlaps_library};
use self::originals::{METADATA_ENDING, Unclaimed, named_id, signed_size};
use super::import::{create_dir_durable, sync_dir_entries};
use super::newer::newer_files;
use super::open::{month_dir_timestamp, original_extension, read_chain};
use super::{AssetState, LifecycleError, Result, Workspace, media_dir, now_rfc3339};
use crate::bounded::read_whole;
use crate::library::load_receipts;
use crate::library::paths::is_sidecar_file_name;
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
    /// The sealed metadata is missing, or is not what the chain commits to. It cannot be sealed
    /// again.
    MetadataLost,
    /// The original's bytes are not the ones its sidecar signs.
    OriginalCorrupt,
    /// The original should be on this device and is not.
    OriginalMissing,
    /// What is at the original's place cannot be read, or is a link or another thing that is no
    /// plain file. Whether the original is sound is not known, so nothing replaces it.
    OriginalUnreadable,
    /// Records of the asset are in a folder where the library does not look for them. A set of files
    /// is never taken apart, so nothing of it is moved.
    Misplaced,
    /// The index knows the asset, and no file under `media/` has its name.
    FilesMissing,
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
            Self::MetadataLost => Code::MetadataLost,
            Self::OriginalCorrupt => Code::OriginalCorrupt,
            Self::OriginalMissing => Code::OriginalMissing,
            Self::OriginalUnreadable => Code::OriginalUnreadable,
            Self::Misplaced => Code::FilesMisplaced,
            Self::FilesMissing => Code::FilesMissing,
        }
    }

    /// Whether what is lost is the original of an asset, which another copy of it repairs.
    #[must_use]
    pub const fn is_original(self) -> bool {
        matches!(self, Self::OriginalCorrupt | Self::OriginalMissing)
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
    /// The name the asset was imported with, where its sidecar can be read.
    pub file_name: Option<String>,
    /// For an original that is in the library under another name: where
    /// ([`Workspace::locate_originals`]). For [`Damage::Misplaced`]: the folder the files are in,
    /// and [`path`](Self::path) is the one they belong in.
    pub found_at: Option<PathBuf>,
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
    /// Every file under `media/` that belongs to nothing, by path. It is no damage, and no repair
    /// touches one that is not a lost original.
    pub strays: Vec<Stray>,
    /// Every folder under `media/` that could not be read, and every file that may be a lost
    /// original and could not. What is in them is not known.
    pub unread: Vec<PathBuf>,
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
    metadata: bool,
}

impl Files {
    /// Whether they show that there is an asset of this id. Sealed metadata alone opens nothing.
    fn names_asset(&self) -> bool {
        self.sidecar || self.chain
    }

    /// Whether they are records that an asset is opened from, which stay together.
    fn has_record(&self) -> bool {
        self.sidecar || self.chain || self.metadata
    }
}

/// The files under `media/` by the asset they are named for and their folder.
type Found = BTreeMap<(Uuid, PathBuf), Files>;

/// What is at the place of an original.
enum OriginalState {
    Absent,
    Sound,
    Changed,
    /// It is not known, for this reason. Nothing may replace it.
    Unknown(String),
}

/// What the file system says of a path, before a byte is read.
enum Look {
    Absent,
    File { size: u64, is_link: bool },
    NoFile(String),
}

fn look(path: &Path) -> Look {
    let is_link = match fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_symlink(),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Look::Absent;
        }
        Err(error) => return Look::NoFile(error.to_string()),
    };
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => Look::File {
            size: meta.len(),
            is_link,
        },
        Ok(_) => Look::NoFile("it is not a plain file".to_owned()),
        Err(error) if is_link => Look::NoFile(format!("it is a link that does not open: {error}")),
        Err(error) => Look::NoFile(error.to_string()),
    }
}

fn io(what: &str, path: &Path, error: &std::io::Error) -> LifecycleError {
    LifecycleError::Io(format!("{what} {}: {error}", path.display()))
}

fn hash_file(path: &Path) -> std::io::Result<Hash32> {
    fs::File::open(path).and_then(hash::hash_reader)
}

impl Workspace {
    /// Check every asset's files: its sidecar decodes, names it and is signed, its chain
    /// verifies record by record, its sealed metadata is what the chain commits to, nothing lies
    /// about without a record, and no original this device should hold is missing or of another size
    /// than the signed one. With `content`, hash each original here against the digest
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
        let mut found = Found::new();
        let mut unclaimed = Unclaimed::default();
        for entry in WalkDir::new(self.root.join("media")).min_depth(1) {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::error!(%error, "integrity: a part of media/ could not be read");
                    let path = error.path().unwrap_or(&self.root);
                    report.unread.push(path.to_path_buf());
                    continue;
                }
            };
            if entry.file_type().is_dir() {
                continue;
            }
            unclaimed.look_at(self, &entry);
            if !entry.file_type().is_file() || originals::is_in_side_folder(entry.path()) {
                continue;
            }
            let name = entry.file_name().to_string_lossy();
            let Some((stem, rest)) = name.split_once('.') else {
                continue;
            };
            let (Some(id), Some(dir)) = (named_id(stem), entry.path().parent()) else {
                continue;
            };
            let files = found.entry((id, dir.to_path_buf())).or_default();
            files.sidecar |= is_sidecar_file_name(&name);
            files.chain |= rest == "provenance.cbor";
            files.metadata |= rest == METADATA_ENDING;
        }
        // Assets whose files are not where they are looked for: of these nothing else is judged.
        let mut displaced = HashSet::new();
        let entries: Vec<_> = found.iter().collect();
        for of_one in entries.chunk_by(|((a, _), _), ((b, _), _)| a == b) {
            let id = of_one[0].0.0;
            if !self.purged.contains_key(&id) && !self.judge_files(id, of_one, &mut report) {
                displaced.insert(id);
            }
        }
        report.strays = unclaimed.settle(self, &found, &report.findings);
        self.find_indexed_without_files(&found, &mut report);
        let mut assets: Vec<&AssetState> = self.assets.values().collect();
        assets.sort_unstable_by_key(|asset| asset.asset_id);
        for asset in assets {
            report.assets += 1;
            if displaced.contains(&asset.asset_id) {
                continue;
            }
            if let Some(damage) = self.original_damage(asset, &mut left, &mut report) {
                report.findings.push(self.finding(
                    asset.asset_id,
                    self.media_path(asset),
                    damage,
                    Some(asset),
                ));
            }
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
            strays = report.strays.len(),
            unread = report.unread.len(),
            "integrity: checked"
        );
        report
    }

    /// Judge the records of asset `id`, which are in the folders of `of_one`. Returns whether they are
    /// where the library looks for them, so that its original can be judged too.
    ///
    /// The unit is the whole set of an asset's files. A set in another folder than a month's, or in
    /// several, is said to be there, and nothing of it is judged as if the rest were lost.
    fn judge_files(
        &self,
        id: Uuid,
        of_one: &[(&(Uuid, PathBuf), &Files)],
        report: &mut IntegrityReport,
    ) -> bool {
        let is_known =
            self.assets.contains_key(&id) || of_one.iter().any(|(_, files)| files.names_asset());
        let recorded: Vec<&PathBuf> = of_one
            .iter()
            .filter(|(_, files)| is_known && files.has_record())
            .map(|((_, dir), _)| dir)
            .collect();
        let opened_in = self
            .assets
            .get(&id)
            .map(|asset| media_dir(&self.root, asset.capture_utc))
            .filter(|dir| recorded.contains(&dir));
        let home = opened_in.or_else(|| match recorded.as_slice() {
            [only] if self.is_month_folder(only) => Some((*only).clone()),
            _ => None,
        });
        if !recorded.is_empty() {
            let belongs = home
                .clone()
                .unwrap_or_else(|| self.month_folder_of(&id, &recorded));
            for dir in recorded.iter().filter(|dir| ***dir != belongs) {
                let mut finding =
                    self.finding(id, belongs.clone(), Damage::Misplaced, self.assets.get(&id));
                finding.found_at = Some((*dir).clone());
                finding.file_name = finding.file_name.or_else(|| self.imported_name(dir, &id));
                report.findings.push(finding);
            }
            if home.is_none() {
                return false;
            }
        }
        for ((_, dir), files) in of_one {
            if home
                .as_ref()
                .map_or_else(|| self.is_month_folder(dir), |home| home == dir)
            {
                self.judge_folder(id, dir, files, report);
            }
        }
        true
    }

    /// Judge the records of asset `id` in the month's folder `dir`.
    fn judge_folder(&self, id: Uuid, dir: &Path, files: &Files, report: &mut IntegrityReport) {
        // What a newer version wrote reads as nothing here, and is no damage. Read from the
        // files, not from what `open` found: they may have been damaged since.
        if !self.assets.contains_key(&id)
            && let Some(newer) = newer_files(dir, &id.simple().to_string())
        {
            tracing::debug!(asset_id = %id, %newer, "integrity: a newer version wrote it; not judged");
            return;
        }
        let held = self
            .assets
            .get(&id)
            .filter(|asset| media_dir(&self.root, asset.capture_utc) == *dir);
        if self.metadata_is_lost(dir, &id, files, held) {
            let path = dir.join(format!("{}.{METADATA_ENDING}", id.simple()));
            report
                .findings
                .push(self.finding(id, path, Damage::MetadataLost, held));
        }
        let damage = match held {
            Some(asset) => self.record_damage(asset),
            None => self.unheld_damage(dir, &id, files),
        };
        let Some(damage) = damage else {
            return;
        };
        let file = match damage {
            Damage::OriginalWithoutRecord => original_extension(dir, &id)
                .map_or_else(String::new, |ext| format!("{}.{ext}", id.simple())),
            Damage::ChainUnreadable | Damage::ChainRefused => {
                format!("{}.provenance.cbor", id.simple())
            }
            _ => format!("{}.cbor", id.simple()),
        };
        report
            .findings
            .push(self.finding(id, dir.join(file), damage, held));
    }

    /// Whether `dir` is `media/{YYYY}/{YYYY-MM}`, where an asset opens whatever its own month is.
    fn is_month_folder(&self, dir: &Path) -> bool {
        media_dir(&self.root, month_dir_timestamp(dir)) == dir
    }

    /// The month's folder the asset `id` belongs in, whose records are in `recorded`: that of its
    /// capture time, or `media/` when no sidecar says it.
    fn month_folder_of(&self, id: &Uuid, recorded: &[&PathBuf]) -> PathBuf {
        recorded
            .iter()
            .find_map(|dir| self.read_sidecar(&dir.join(format!("{}.cbor", id.simple()))))
            .and_then(|sidecar| sidecar.capture_timestamp.parse::<CaptureTime>().ok())
            .map_or_else(
                || self.root.join("media"),
                |time| media_dir(&self.root, time.order().as_second()),
            )
    }

    /// Add every asset the index has and no file under `media/` is named for. Nothing is added where a
    /// folder could not be read, because its files may be in there.
    fn find_indexed_without_files(&self, found: &Found, report: &mut IntegrityReport) {
        if !report.unread.is_empty() {
            return;
        }
        let indexed = match self.library.db.asset_ids() {
            Ok(indexed) => indexed,
            Err(error) => {
                tracing::error!(%error, "integrity: the index could not be read");
                report.unread.push(self.root.join("index"));
                return;
            }
        };
        let named: HashSet<Uuid> = found.keys().map(|(id, _)| *id).collect();
        for id in indexed.iter().filter_map(|id| Uuid::parse_str(id).ok()) {
            if named.contains(&id) || self.assets.contains_key(&id) || self.purged.contains_key(&id)
            {
                continue;
            }
            let media = self.root.join("media");
            report
                .findings
                .push(self.finding(id, media, Damage::FilesMissing, None));
        }
    }

    /// Check the original of one asset, as [`check`](Self::check) does: for one that only opened
    /// once its record was repaired. What it finds is added to `report`.
    pub fn check_original(&self, asset_id: &Uuid, content: bool, report: &mut IntegrityReport) {
        let Some(asset) = self.assets.get(asset_id) else {
            return;
        };
        report.assets += 1;
        let mut left = content.then_some(u64::MAX);
        if let Some(damage) = self.original_damage(asset, &mut left, report) {
            let path = self.media_path(asset);
            let finding = self.finding(*asset_id, path, damage, Some(asset));
            report.findings.push(finding);
        }
    }

    /// The finding of `damage` to the file at `path`, of an asset that is `held` when it opened.
    fn finding(
        &self,
        asset_id: Uuid,
        path: PathBuf,
        damage: Damage,
        held: Option<&AssetState>,
    ) -> Finding {
        let file_name = match held {
            Some(asset) => asset.sidecar.original_filename.clone(),
            None => path
                .parent()
                .and_then(|dir| self.imported_name(dir, &asset_id)),
        };
        Finding {
            asset_id,
            path,
            damage,
            server_copy: held.is_some_and(|asset| self.has_receipt(asset)),
            file_name,
            found_at: None,
        }
    }

    /// The name asset `id` was imported with, by its sidecar in `dir`.
    fn imported_name(&self, dir: &Path, id: &Uuid) -> Option<String> {
        self.read_sidecar(&dir.join(format!("{}.cbor", id.simple())))?
            .original_filename
    }

    /// What is wrong with the original of `asset`, if anything. Its size alone tells some damage; its
    /// bytes are read only where `left` says how many still may be.
    fn original_damage(
        &self,
        asset: &AssetState,
        left: &mut Option<u64>,
        report: &mut IntegrityReport,
    ) -> Option<Damage> {
        let path = self.media_path(asset);
        let (size, is_link) = match look(&path) {
            Look::Absent => {
                return self
                    .should_hold_original(asset)
                    .then_some(Damage::OriginalMissing);
            }
            Look::NoFile(why) => {
                tracing::error!(asset_id = %asset.asset_id, path = %path.display(), why, "integrity: an original cannot be read");
                return Some(Damage::OriginalUnreadable);
            }
            Look::File { size, is_link } => (size, is_link),
        };
        // What a link leads to is not the library's to set aside.
        let changed = if is_link {
            Damage::OriginalUnreadable
        } else {
            Damage::OriginalCorrupt
        };
        if signed_size(asset).is_some_and(|signed| signed != size) {
            return Some(changed);
        }
        let left = left.as_mut()?;
        let Some(after) = left.checked_sub(size) else {
            report.cut_short = true;
            return None;
        };
        *left = after;
        report.originals_hashed += 1;
        match hash_file(&path) {
            Ok(found) if found == asset.sidecar.hash => None,
            Ok(_) => Some(changed),
            Err(error) => {
                tracing::error!(asset_id = %asset.asset_id, path = %path.display(), %error, "integrity: an original cannot be read");
                Some(Damage::OriginalUnreadable)
            }
        }
    }

    /// Whether the sealed metadata that belongs beside a chain or a sidecar is missing, or not what
    /// the chain of the asset, when it is `held`, commits to.
    fn metadata_is_lost(
        &self,
        dir: &Path,
        id: &Uuid,
        files: &Files,
        held: Option<&AssetState>,
    ) -> bool {
        if !files.metadata {
            return files.sidecar || files.chain;
        }
        let Some(sealing) = held.and_then(|asset| sealing_manifest(asset.chain.records())) else {
            return false;
        };
        let path = dir.join(format!("{}.{METADATA_ENDING}", id.simple()));
        !read_whole(&path)
            .is_ok_and(|blob| Some(hash::hash_bytes(&blob)) == sealing.metadata_blob_hash)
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
        let simple = id.simple();
        if files.chain {
            if read_chain(&dir.join(format!("{simple}.provenance.cbor"))).is_err() {
                return Some(Damage::ChainUnreadable);
            }
            return Some(
                match self.read_sidecar(&dir.join(format!("{simple}.cbor"))) {
                    None => Damage::SidecarUnreadable,
                    Some(_) => Damage::SidecarRefused,
                },
            );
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
                let recorded = ["cbor", "provenance.cbor"].iter().any(|ext| {
                    dir.join(format!("{}.{ext}", finding.asset_id.simple()))
                        .exists()
                });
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
        let chain_path = dir.join(format!("{}.provenance.cbor", id.simple()));
        let blob_path = dir.join(format!("{}.metadata.bin", id.simple()));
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
        let asset = self.restore_one_asset(&chain_path, &id.simple().to_string())?;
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
        let state = self.original_state(asset);
        if matches!(state, OriginalState::Sound) {
            return Ok(false);
        }
        let is_original = match look(src) {
            Look::File { size, .. } if signed_size(asset).is_none_or(|signed| signed == size) => {
                hash_file(src).map_err(|e| io("read", src, &e))? == asset.sidecar.hash
            }
            Look::File { .. } => false,
            Look::Absent => return Err(io("read", src, &ErrorKind::NotFound.into())),
            Look::NoFile(why) => {
                return Err(LifecycleError::Io(format!("read {}: {why}", src.display())));
            }
        };
        if !is_original {
            return Err(LifecycleError::OriginalMismatch(*asset_id));
        }
        self.place_verified(asset, src, &state)
    }

    /// What is at the place of `asset`'s original. It is read only when it has the signed size.
    fn original_state(&self, asset: &AssetState) -> OriginalState {
        let path = self.media_path(asset);
        let (size, is_link) = match look(&path) {
            Look::Absent => return OriginalState::Absent,
            Look::NoFile(why) => return OriginalState::Unknown(why),
            Look::File { size, is_link } => (size, is_link),
        };
        let is_sound = if signed_size(asset).is_some_and(|signed| signed != size) {
            false
        } else {
            match hash_file(&path) {
                Ok(found) => found == asset.sidecar.hash,
                Err(error) => return OriginalState::Unknown(error.to_string()),
            }
        };
        match (is_sound, is_link) {
            (true, _) => OriginalState::Sound,
            (false, true) => OriginalState::Unknown("it is a link to another file".to_owned()),
            (false, false) => OriginalState::Changed,
        }
    }

    /// Set aside what is at the place of `asset`'s original, which is in `state`, and return where it
    /// is now.
    ///
    /// # Errors
    ///
    /// Nothing was moved: what is there could not be read, or a newer version wrote it, or the move
    /// failed.
    fn clear_place(&self, asset: &AssetState, state: &OriginalState) -> Result<Option<PathBuf>> {
        let path = self.media_path(asset);
        match state {
            OriginalState::Absent => Ok(None),
            OriginalState::Changed | OriginalState::Sound => {
                self.ensure_replaceable(&asset.asset_id)?;
                self.quarantine(&path, asset.asset_id, Damage::OriginalCorrupt)
                    .map(Some)
            }
            OriginalState::Unknown(why) => Err(LifecycleError::Io(format!(
                "{} is in the way and was left: {why}",
                path.display()
            ))),
        }
    }

    /// Clear the place of `asset`'s original, which is in `state` and not sound, and copy `src` there,
    /// which the caller has just hashed. The copy is hashed too, before it gets its name.
    fn place_verified(
        &self,
        asset: &AssetState,
        src: &Path,
        state: &OriginalState,
    ) -> Result<bool> {
        let (asset_id, signed) = (&asset.asset_id, asset.sidecar.hash);
        let owner = self
            .recorded_owner(asset_id)
            .unwrap_or_else(|| self.owner_once_fetched(asset));
        self.clear_place(asset, state)?;
        let bytes = self.place_original_from(asset, src, signed)?;
        self.index_original_representation(
            asset,
            usize::try_from(bytes).unwrap_or(usize::MAX),
            owner,
        )?;
        tracing::info!(%asset_id, bytes, ?owner, "integrity: the original was put back");
        Ok(true)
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
            let name = entry.file_name().to_string_lossy();
            on_disk.extend(name.split('.').next().and_then(|s| Uuid::parse_str(s).ok()));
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

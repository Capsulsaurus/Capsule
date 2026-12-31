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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use capsule_core::cbor;
use capsule_core::crypto::hash::{self, Hash32};
use capsule_core::crypto::provenance::{ProvenanceRecord, sealing_manifest};
use capsule_core::doctor::Code;
use capsule_core::sidecar::{SIDECAR_SCHEMA_V1, SidecarV1};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use walkdir::WalkDir;

pub(super) use self::originals::is_in_side_folder;
pub use self::originals::{CopiedOriginals, Located, Stray, overlaps_library};
use self::originals::{Unclaimed, signed_size};
use super::import::{create_dir_durable, sync_dir_entries};
use super::newer::newer_files;
use super::open::{read_chain, signed_original_extension};
use super::organize::trash::{purges_begun, was_never_purged};
use super::original_names::OriginalNames;
use super::placement::{is_month_folder, month_folder_of};
use super::record_files::Records;
use super::{AssetState, LifecycleError, Result, Workspace, now_rfc3339};
use crate::bounded::read_whole;
use crate::library::media_name::{MediaName, Record, asset_named, classify_path, original_name};
use crate::library::receipts::read_receipts;
use crate::progress::{Amount, Phase, Progress};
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
    /// A record of the asset is there and cannot be read, or is a link or another thing that is no
    /// plain file. Whether it is sound is not known, so it stays.
    RecordUnreadable,
    /// Records of the asset are in a folder where the library does not look for them. A set of files
    /// is never taken apart, so nothing of it is moved.
    Misplaced,
    /// The same record of the asset is in several folders. One set may be newer, so neither may be
    /// moved onto the other.
    FilesTwice,
    /// The index knows the asset, and `media/` has neither its sidecar nor its chain, nor its original in
    /// its place. A lesser file, such as its sealed metadata, may be left.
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
            Self::RecordUnreadable => Code::RecordUnreadable,
            Self::Misplaced => Code::FilesMisplaced,
            Self::FilesTwice => Code::FilesTwice,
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
    /// ([`Workspace::locate_originals`]). For [`Damage::Misplaced`] and [`Damage::FilesTwice`]: the
    /// folder the files are in, and [`path`](Self::path) is the one they belong in.
    pub found_at: Option<PathBuf>,
    /// For the same two: the records that are in [`found_at`](Self::found_at), by file name. A whole
    /// set has a sidecar, a chain and sealed metadata.
    pub records: Vec<String>,
    /// For [`Damage::FilesTwice`]: the folder whose chain is the longest, or, where only the sealed
    /// metadata is there twice, the one with the file the chain commits to. `None` when that is not
    /// one of them, or cannot be read.
    pub longer_history: Option<PathBuf>,
    /// For the same two: whether [`found_at`](Self::found_at) has files of other photos that belong
    /// there, or in a third folder. It must not be moved as a whole then.
    pub shares_folder: bool,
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
    /// Every file under `media/` and then `derivatives/` that belongs to nothing, by path. It is no damage, and no repair
    /// touches one that is not a lost original.
    pub strays: Vec<Stray>,
    /// The pictures under `derivatives/` of photos that were purged, by path. They are not in `strays`.
    pub purged_pictures: Vec<Stray>,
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

    /// Whether both have the same kind of record, so that one would replace the other.
    fn meets(&self, other: &Self) -> bool {
        (self.sidecar && other.sidecar)
            || (self.chain && other.chain)
            || (self.metadata && other.metadata)
    }

    fn names(&self, id: &Uuid) -> Vec<String> {
        [
            (self.sidecar, Record::Sidecar),
            (self.chain, Record::Chain),
            (self.metadata, Record::SealedMetadata),
        ]
        .into_iter()
        .filter(|(is_there, _)| *is_there)
        .map(|(_, record)| record.file_name(id))
        .collect()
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

/// What the library has of the original of an asset, as far as one look tells: by its size, and not by
/// its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HeldOriginal {
    /// It is there, in the signed size.
    Here,
    /// It is not on this device and does not have to be, because the server has it.
    Away,
    /// It is not there, or what is there has another size.
    Lost,
    /// It is not there, and the asset did not open although there are records of it.
    Unopened,
    /// Nothing is left that a file could be compared with.
    Gone,
    /// It could not be looked at, for this reason.
    Unknown(String),
}

/// The assets with a file under `media/` that did not open: whether the original of each is there. Or
/// why they could not be listed.
#[derive(Debug)]
pub(crate) struct Unopened(std::result::Result<BTreeMap<Uuid, bool>, String>);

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

/// `damage` to the record at `path`, unless it is there and cannot be read: then nothing says that it
/// is damaged.
fn unless_unread(path: &Path, damage: Damage) -> Damage {
    let why = match look(path) {
        Look::Absent => return damage,
        Look::NoFile(why) => why,
        Look::File { .. } => match read_whole(path) {
            Err(error) if error.kind() != ErrorKind::FileTooLarge => error.to_string(),
            _ => return damage,
        },
    };
    tracing::error!(path = %path.display(), why, "integrity: a record cannot be read");
    Damage::RecordUnreadable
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
        self.check_watched(content, &Progress::default())
    }

    /// [`check`](Self::check), which tells `progress` how far it is.
    pub fn check_watched(&self, content: bool, progress: &Progress) -> IntegrityReport {
        self.check_all(content.then_some(u64::MAX), progress)
    }

    /// [`check`](Self::check), hashing at most `budget` bytes of originals, or none without one. An
    /// original that would exceed it is passed over, and the report says that it was cut short.
    pub fn check_within(&self, budget: Option<u64>) -> IntegrityReport {
        self.check_all(budget, &Progress::default())
    }

    #[tracing::instrument(skip(self, progress), fields(root = %self.root.display()))]
    fn check_all(&self, budget: Option<u64>, progress: &Progress) -> IntegrityReport {
        progress.begin(Phase::Listing, None);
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
            progress.at(entry.path());
            progress.done(1, 0);
            unclaimed.look_at(self, &entry);
            // A link to a record counts: the library opens an asset through one.
            let may_be_record = entry.file_type().is_file() || entry.file_type().is_symlink();
            if !may_be_record || is_in_side_folder(entry.path()) {
                continue;
            }
            let (Some((id, name)), Some(dir)) =
                (classify_path(entry.path()), entry.path().parent())
            else {
                continue;
            };
            let files = found.entry((id, dir.to_path_buf())).or_default();
            files.sidecar |= name == MediaName::Record(Record::Sidecar);
            files.chain |= name == MediaName::Record(Record::Chain);
            files.metadata |= name == MediaName::Record(Record::SealedMetadata);
        }
        // Assets whose files are not where they are looked for: of these nothing else is judged.
        let mut displaced = HashSet::new();
        // A check changes no file.
        let names = OriginalNames::default();
        let entries: Vec<_> = found.iter().collect();
        progress.begin(Phase::Records, Some(Amount::of_files(entries.len())));
        for of_one in entries.chunk_by(|((a, _), _), ((b, _), _)| a == b) {
            let id = of_one[0].0.0;
            progress.at(&of_one[0].0.1);
            let is_tombstone = self.is_tombstone(&id, of_one);
            if !is_tombstone && !self.judge_files(id, of_one, &names, &mut report) {
                displaced.insert(id);
            }
            progress.done(of_one.len() as u64, 0);
        }
        self.note_shared_folders(&mut report);
        report.strays = unclaimed.settle(self, &found, &report.findings);
        self.find_stray_derivatives(&found, &mut report);
        self.find_indexed_without_files(&found, &mut report);
        let mut assets: Vec<&AssetState> = self.assets.values().collect();
        assets.sort_unstable_by_key(|asset| asset.asset_id);
        let to_read = |asset: &AssetState| match budget {
            Some(_) => signed_size(asset).unwrap_or(0),
            None => 0,
        };
        let total = Amount {
            files: assets.len() as u64,
            bytes: assets.iter().map(|asset| to_read(asset)).sum(),
        };
        progress.begin(Phase::Originals, Some(total));
        for asset in assets {
            report.assets += 1;
            let path = self.media_path(asset);
            progress.at(&path);
            let damage = (!displaced.contains(&asset.asset_id))
                .then(|| self.original_damage(asset, &mut left, progress, &mut report));
            progress.done(1, to_read(asset));
            if let Some(damage) = damage.flatten() {
                let finding = self.finding(asset.asset_id, path, damage, Some(asset));
                report.findings.push(finding);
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

    /// Whether the files `of_one` of the asset `id` are what a purge leaves. An open takes every chain
    /// that ends in a delete and has neither a sidecar nor an original for that. A photo in the trash
    /// that lost both looks the same, but its window is open, or its sealed metadata or its row in the
    /// index is there, which a purge removes. An index that was deleted and made again has no such row.
    fn is_tombstone(&self, id: &Uuid, of_one: &[(&(Uuid, PathBuf), &Files)]) -> bool {
        let Some(chain) = self
            .purged
            .get(id)
            .filter(|_| !self.assets.contains_key(id))
        else {
            return false;
        };
        let has_metadata = of_one.iter().any(|(_, files)| files.metadata);
        !was_never_purged(chain, Timestamp::now())
            && !has_metadata
            && self.is_indexed_unpurged(id) != Some(true)
    }

    /// Whether the index has the asset `id` and no purge of it was begun: one that was cut may have left
    /// the row, and the next open finishes it. `None` when that cannot be told.
    fn is_indexed_unpurged(&self, id: &Uuid) -> Option<bool> {
        let row = self.library.db.find_by_uuid(&id.to_string());
        let row = row.inspect_err(|error| tracing::warn!(%error, asset_id = %id, "integrity: the index does not say whether it has the asset"));
        if row.ok()?.is_none() {
            return Some(false);
        }
        Some(!purges_begun(&self.root)?.contains(id))
    }

    /// Judge the records of asset `id`, which are in the folders of `of_one`. Returns whether they are
    /// where the library looks for them, so that its original can be judged too.
    ///
    /// The unit is the whole set of an asset's files. A set in another folder than its own, or in
    /// several, is said to be there, and nothing of it is judged as if the rest were lost.
    fn judge_files(
        &self,
        id: Uuid,
        of_one: &[(&(Uuid, PathBuf), &Files)],
        names: &OriginalNames,
        report: &mut IntegrityReport,
    ) -> bool {
        let held = self.assets.get(&id);
        let is_known = held.is_some() || of_one.iter().any(|(_, files)| files.names_asset());
        let recorded: Vec<(&PathBuf, &Files)> = of_one
            .iter()
            .filter(|(_, files)| is_known && files.has_record())
            .map(|((_, dir), files)| (dir, *files))
            .collect();
        if recorded.is_empty() {
            for ((_, dir), files) in of_one {
                if is_month_folder(&self.root, dir) {
                    self.judge_folder(id, dir, files, names, report);
                }
            }
            return true;
        }
        // Sealed metadata by itself, beside a set that has its own, is no second set.
        let (sets, spares): (Vec<_>, Vec<_>) =
            (recorded.iter().copied()).partition(|(_, files)| files.names_asset());
        if !spares.is_empty() && sets.iter().any(|(_, files)| files.metadata) {
            let is_in_place = self.judge_sets(id, &sets, names, report);
            self.judge_spares(id, &sets, &spares, report);
            return is_in_place;
        }
        self.judge_sets(id, &recorded, names, report)
    }

    /// Judge the sets of records of asset `id`, which are in the folders of `recorded`, as
    /// [`judge_files`](Self::judge_files) does.
    fn judge_sets(
        &self,
        id: Uuid,
        recorded: &[(&PathBuf, &Files)],
        names: &OriginalNames,
        report: &mut IntegrityReport,
    ) -> bool {
        let held = self.assets.get(&id);
        let belongs = match (held, recorded) {
            (Some(asset), _) => self.home_folder(asset),
            (None, [(only, _)]) if is_month_folder(&self.root, only) => (*only).clone(),
            (None, _) => self.folder_by_sidecar(&id, recorded),
        };
        if let [(only, files)] = recorded
            && **only == belongs
        {
            self.judge_folder(id, only, files, names, report);
            return true;
        }
        let longer = self.longest_chain(&id, recorded);
        for (dir, files) in recorded.iter().filter(|(dir, _)| **dir != belongs) {
            let is_twice = recorded
                .iter()
                .any(|(other, of)| other != dir && of.meets(files));
            let damage = if is_twice {
                Damage::FilesTwice
            } else {
                Damage::Misplaced
            };
            let mut finding = self.finding(id, belongs.clone(), damage, held);
            finding.found_at = Some((*dir).clone());
            finding.records = files.names(&id);
            finding.longer_history = longer.clone().filter(|_| is_twice);
            finding.file_name = finding.file_name.or_else(|| self.imported_name(dir, &id));
            report.findings.push(finding);
        }
        false
    }

    /// Report each lone sealed metadata file of `spares` beside the one of `sets`, and which to keep:
    /// the one the chain commits to.
    fn judge_spares(
        &self,
        id: Uuid,
        sets: &[(&PathBuf, &Files)],
        spares: &[(&PathBuf, &Files)],
        report: &mut IntegrityReport,
    ) {
        let held = self.assets.get(&id);
        let home = held.map(|asset| self.home_folder(asset));
        let with_metadata = || sets.iter().filter(|(_, files)| files.metadata);
        let Some((own, _)) = with_metadata()
            .find(|(dir, _)| Some(*dir) == home.as_ref())
            .or_else(|| with_metadata().next())
        else {
            return;
        };
        let read = held
            .is_none()
            .then(|| read_chain(&Record::Chain.path_in(own, &id)).ok())
            .flatten();
        let committed = held
            .map(|asset| &asset.chain)
            .or(read.as_ref())
            .and_then(|chain| sealing_manifest(chain.records()))
            .and_then(|sealing| sealing.metadata_blob_hash);
        let is_right = |dir: &Path| {
            committed.is_some()
                && read_whole(&Record::SealedMetadata.path_in(dir, &id))
                    .is_ok_and(|blob| Some(hash::hash_bytes(&blob)) == committed)
        };
        let is_own_right = is_right(own);
        for (dir, files) in spares {
            let right = if is_own_right {
                Some(*own)
            } else {
                Some(*dir).filter(|dir| is_right(dir))
            };
            if right == Some(*dir) {
                // It is not lost: this finding says where it is.
                let lost = Record::SealedMetadata.path_in(own, &id);
                report
                    .findings
                    .retain(|found| found.damage != Damage::MetadataLost || found.path != lost);
            }
            let mut finding = self.finding(id, (*own).clone(), Damage::FilesTwice, held);
            finding.found_at = Some((*dir).clone());
            finding.records = files.names(&id);
            finding.longer_history = right.cloned();
            finding.file_name = finding.file_name.or_else(|| self.imported_name(own, &id));
            report.findings.push(finding);
        }
    }

    /// Mark the findings whose folder has files of other photos that do not go where theirs do.
    fn note_shared_folders(&self, report: &mut IntegrityReport) {
        let mut targets: HashMap<PathBuf, HashSet<PathBuf>> = HashMap::new();
        for finding in &report.findings {
            if let (Damage::Misplaced | Damage::FilesTwice, Some(at)) =
                (finding.damage, &finding.found_at)
            {
                let of_one = targets.entry(at.clone()).or_default();
                of_one.insert(finding.path.clone());
            }
        }
        if targets.is_empty() {
            return;
        }
        for (dir, to) in self.where_neighbours_go(&targets.keys().cloned().collect()) {
            targets.entry(dir).or_default().insert(to);
        }
        for finding in &mut report.findings {
            finding.shares_folder =
                matches!(finding.damage, Damage::Misplaced | Damage::FilesTwice)
                    && (finding.found_at.as_ref())
                        .and_then(|at| targets.get(at))
                        .is_some_and(|of_one| of_one.len() > 1);
        }
    }

    /// The folder of `recorded` whose chain of the asset `id` is longer than that of any other.
    fn longest_chain(&self, id: &Uuid, recorded: &[(&PathBuf, &Files)]) -> Option<PathBuf> {
        let mut lengths: Vec<(usize, &PathBuf)> = recorded
            .iter()
            .filter(|(_, files)| files.chain)
            .filter_map(|(dir, _)| {
                Some((
                    read_chain(&Record::Chain.path_in(dir, id))
                        .ok()?
                        .records()
                        .len(),
                    *dir,
                ))
            })
            .collect();
        lengths.sort_unstable_by(|a, b| b.cmp(a));
        match lengths.as_slice() {
            [(longest, dir), (next, _), ..] if longest > next => Some((*dir).clone()),
            _ => None,
        }
    }

    /// Judge the records of asset `id` in the month's folder `dir`.
    fn judge_folder(
        &self,
        id: Uuid,
        dir: &Path,
        files: &Files,
        names: &OriginalNames,
        report: &mut IntegrityReport,
    ) {
        // What a newer version wrote reads as nothing here, and is no damage. Read from the
        // files, not from what `open` found: they may have been damaged since.
        if !self.assets.contains_key(&id)
            && let Some(newer) = newer_files(dir, &id)
        {
            tracing::debug!(asset_id = %id, %newer, "integrity: a newer version wrote it; not judged");
            return;
        }
        let held = self
            .assets
            .get(&id)
            .filter(|asset| self.dir_of(asset) == *dir);
        // An asset whose sealed metadata cannot be read does not open, whatever its other files are.
        let metadata = Record::SealedMetadata.path_in(dir, &id);
        if held.is_none()
            && files.metadata
            && files.names_asset()
            && unless_unread(&metadata, Damage::MetadataLost) == Damage::RecordUnreadable
        {
            let finding = self.finding(id, metadata, Damage::RecordUnreadable, held);
            report.findings.push(finding);
            return;
        }
        if self.metadata_is_lost(dir, &id, files, held) {
            let damage = unless_unread(&metadata, Damage::MetadataLost);
            report
                .findings
                .push(self.finding(id, metadata, damage, held));
        }
        let damage = match held {
            Some(asset) => self.record_damage(asset),
            None => self.unheld_damage(dir, &id, files, names),
        };
        if let Some((damage, file)) = damage {
            report.findings.push(self.finding(id, file, damage, held));
        }
        if held.is_none() && self.has_lost_its_original(dir, &id, files, names) {
            let place = dir.join(id.simple().to_string());
            let finding = self.finding(id, place, Damage::OriginalMissing, held);
            report.findings.push(finding);
        }
    }

    /// Whether the asset `id`, which did not open and has records in `dir`, has no original there and
    /// this device should hold it, as [`should_hold_original`](Self::should_hold_original) says of one
    /// that did.
    fn has_lost_its_original(
        &self,
        dir: &Path,
        id: &Uuid,
        files: &Files,
        names: &OriginalNames,
    ) -> bool {
        if self.assets.contains_key(id) || !files.names_asset() || names.ending(dir, id).is_some() {
            return false;
        }
        let is_made_here = || {
            let chain = read_chain(&Record::Chain.path_in(dir, id)).ok();
            let by_chain = chain.and_then(|chain| {
                let created = chain.records().first()?;
                Some(created.manifest.core.created_by_device)
            });
            let sidecar = || self.read_sidecar(&Record::Sidecar.path_in(dir, id));
            by_chain.or_else(|| sidecar().map(|sidecar| sidecar.device_id))
                == Some(self.account.device.device_id)
        };
        let has_receipt = || {
            read_receipts(&Record::Receipts.path_in(dir, id))
                .is_ok_and(|receipts| !receipts.is_empty())
        };
        self.owns_original(id) || (is_made_here() && !has_receipt())
    }

    /// The folder the asset `id`, which did not open and whose records are in `recorded`, belongs in:
    /// that of its capture time, or `media/` when no sidecar says it.
    fn folder_by_sidecar(&self, id: &Uuid, recorded: &[(&PathBuf, &Files)]) -> PathBuf {
        recorded
            .iter()
            .find_map(|(dir, _)| self.read_sidecar(&Record::Sidecar.path_in(dir, id)))
            .and_then(|sidecar| month_folder_of(&self.root, &sidecar))
            .unwrap_or_else(|| self.root.join("media"))
    }

    /// Add every asset the index has that no sidecar and no chain under `media/` is named for, and of which
    /// nothing was reported yet. A lesser file that is left, such as its sealed metadata, opens nothing. Nothing is added where a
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
        let named: HashSet<Uuid> = (found.iter())
            .filter(|(_, files)| files.names_asset())
            .map(|((id, _), _)| *id)
            .chain(report.findings.iter().map(|finding| finding.asset_id))
            .collect();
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
        // Said while the asset did not open, when nothing told what its original is.
        report
            .findings
            .retain(|found| found.asset_id != *asset_id || found.damage != Damage::OriginalMissing);
        let mut left = content.then_some(u64::MAX);
        if let Some(damage) = self.original_damage(asset, &mut left, &Progress::default(), report) {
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
            records: Vec::new(),
            longer_history: None,
            shares_folder: false,
        }
    }

    /// The name asset `id` was imported with, by its sidecar in `dir`.
    /// Look at the original of the asset `id`. `unopened` is asked only for one that did not open.
    pub(crate) fn held_original<'u>(
        &self,
        id: &Uuid,
        unopened: impl FnOnce() -> &'u Unopened,
    ) -> HeldOriginal {
        let Some(asset) = self.assets.get(id) else {
            return match &unopened().0 {
                Err(why) => HeldOriginal::Unknown(why.clone()),
                Ok(files) => match files.get(id) {
                    Some(true) => HeldOriginal::Here,
                    Some(false) if !self.purged.contains_key(id) => HeldOriginal::Unopened,
                    _ => HeldOriginal::Gone,
                },
            };
        };
        match look(&self.media_path(asset)) {
            Look::Absent if self.should_hold_original(asset) => HeldOriginal::Lost,
            Look::Absent => HeldOriginal::Away,
            Look::NoFile(why) => HeldOriginal::Unknown(why),
            Look::File { size, .. } if signed_size(asset).is_some_and(|signed| signed != size) => {
                HeldOriginal::Lost
            }
            Look::File { .. } => HeldOriginal::Here,
        }
    }

    /// List the files under `media/` of the assets that did not open.
    pub(crate) fn list_unopened(&self) -> Unopened {
        let mut files = BTreeMap::new();
        for entry in WalkDir::new(self.root.join("media")).min_depth(1) {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::error!(%error, "integrity: a part of media/ could not be read");
                    return Unopened(Err(error.to_string()));
                }
            };
            if entry.file_type().is_dir() {
                continue;
            }
            let Some((id, name)) = classify_path(entry.path()) else {
                continue;
            };
            let has_original = match name {
                MediaName::Original(_) => true,
                // Sealed metadata alone opens nothing.
                MediaName::Record(Record::Sidecar | Record::Chain) => false,
                _ => continue,
            };
            if !self.assets.contains_key(&id) {
                *files.entry(id).or_default() |= has_original;
            }
        }
        tracing::info!(
            unopened = files.len(),
            "integrity: listed the files of assets that did not open"
        );
        Unopened(Ok(files))
    }

    fn imported_name(&self, dir: &Path, id: &Uuid) -> Option<String> {
        self.read_sidecar(&Record::Sidecar.path_in(dir, id))?
            .original_filename
    }

    /// What is wrong with the original of `asset`, if anything. Its size alone tells some damage; its
    /// bytes are read only where `left` says how many still may be.
    fn original_damage(
        &self,
        asset: &AssetState,
        left: &mut Option<u64>,
        progress: &Progress,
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
        let read = fs::File::open(&path);
        match read.and_then(|file| hash::hash_reader(progress.reading(file))) {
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
        let path = Record::SealedMetadata.path_in(dir, id);
        !read_whole(&path)
            .is_ok_and(|blob| Some(hash::hash_bytes(&blob)) == sealing.metadata_blob_hash)
    }

    /// What is wrong with the signed files of an asset this workspace opened, if anything, and which
    /// file.
    fn record_damage(&self, asset: &AssetState) -> Option<(Damage, PathBuf)> {
        // The file is read again: the held state is what it was when the library opened.
        let path = self.sidecar_path(asset);
        let sidecar = match self.read_sidecar(&path) {
            None => {
                let damage = unless_unread(&path, Damage::SidecarUnreadable);
                return Some((damage, path));
            }
            Some(sidecar) if sidecar.uuid != asset.asset_id || !sidecar.verify(&self.directory) => {
                return Some((Damage::SidecarRefused, path));
            }
            Some(sidecar) => sidecar,
        };
        let chain_path = self.provenance_path(asset);
        let Ok(chain) = read_chain(&chain_path) else {
            let damage = unless_unread(&chain_path, Damage::ChainUnreadable);
            return Some((damage, chain_path));
        };
        if !is_sealed_in(&sidecar, chain.records()) {
            return Some((Damage::SidecarRefused, path));
        }
        self.chain_stands(
            asset.asset_id,
            asset.album_id,
            chain.records(),
            &self.directory,
        )
        .is_err_and(|fault| !fault.pending)
        .then_some((Damage::ChainRefused, chain_path))
    }

    /// What is wrong with files whose asset this workspace could not open, and which file.
    fn unheld_damage(
        &self,
        dir: &Path,
        id: &Uuid,
        files: &Files,
        names: &OriginalNames,
    ) -> Option<(Damage, PathBuf)> {
        let path = Record::Sidecar.path_in(dir, id);
        if files.chain {
            let chain_path = Record::Chain.path_in(dir, id);
            if read_chain(&chain_path).is_err() {
                let damage = unless_unread(&chain_path, Damage::ChainUnreadable);
                return Some((damage, chain_path));
            }
            let damage = match self.read_sidecar(&path) {
                None => unless_unread(&path, Damage::SidecarUnreadable),
                Some(_) => Damage::SidecarRefused,
            };
            return Some((damage, path));
        }
        if files.sidecar {
            return Some((Damage::ChainMissing, Record::Chain.path_in(dir, id)));
        }
        // Another month's directory may hold the asset's files: those are its record.
        if self.assets.contains_key(id) {
            return None;
        }
        let ext = names.ending(dir, id)?;
        Some((
            Damage::OriginalWithoutRecord,
            dir.join(original_name(id, &ext)),
        ))
    }

    fn read_sidecar(&self, path: &Path) -> Option<SidecarV1> {
        SidecarV1::from_canonical_slice(&read_whole(path).ok()?, SIDECAR_SCHEMA_V1).ok()
    }

    /// Whether the asset's original belongs on this device: the index says this device owns it,
    /// or this device made the asset and holds no receipt for it. Any other absent original was
    /// never fetched, or was evicted.
    fn should_hold_original(&self, asset: &AssetState) -> bool {
        self.owns_original(&asset.asset_id)
            || (asset.sidecar.device_id == self.account.device.device_id
                && !self.has_receipt(asset))
    }

    /// Whether the index says that this device owns the original of `id`.
    fn owns_original(&self, id: &Uuid) -> bool {
        let rows = self.library.db.representations_for(&id.to_string());
        rows.is_ok_and(|rows| {
            rows.iter()
                .any(|row| row.tier == "original" && row.is_owned_original)
        })
    }

    pub(super) fn has_receipt(&self, asset: &AssetState) -> bool {
        self.receipts_of(asset)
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
        if unless_unread(&finding.path, finding.damage) == Damage::RecordUnreadable {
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
        self.ensure_in_place(&id)?;
        if finding.path.exists() {
            self.quarantine(&finding.path, id, finding.damage)?;
        }
        write_durable(&finding.path, &sidecar.to_canonical_vec())
            .map_err(|e| io("write", &finding.path, &e))?;
        let names = OriginalNames::default();
        let asset = self.restore_one_asset(dir, id, &Records::read(dir, &id), &names)?;
        self.index_asset_row(&asset)?;
        self.hold_restored(asset, dir, &names);
        self.purged.remove(&id);
        self.settle_apart(&[id], &names);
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

    /// The original of `asset`, which this library does not hold yet, when a file here already is it:
    /// its ending, which can be another than the asset's, and its length. A file that cannot be read
    /// is not known to be it.
    pub(super) fn original_in_place(&self, asset: &AssetState) -> Option<(String, u64)> {
        let dir = self.dir_of(asset);
        let ending = signed_original_extension(&dir, &asset.sidecar)?;
        let path = dir.join(original_name(&asset.asset_id, &ending));
        let is_signed = hash_file(&path).is_ok_and(|found| found == asset.sidecar.hash);
        let length = fs::metadata(&path).ok()?.len();
        is_signed.then_some((ending, length))
    }

    /// Set aside every file that has the name of the original of `asset` and is not it, so that the
    /// signed one can be placed. None is deleted: one may be all that is left of another photo.
    pub(super) fn set_aside_other_originals(&self, asset: &AssetState) -> Result<()> {
        let dir = self.dir_of(asset);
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

//! What an import would do to each file, with nothing imported.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use capsule_core::media::whole::{Judgement, Verdict};
use capsule_core::sidecar::{CaptureSource, CullFlag};
use capsule_library::import::{
    CopyOf, FileForecast, ImportExecutionSummary, ImportOutcome, PlanCounts, Recognised, Suspect,
};
use serde::Serialize;

use super::folders::{Filed, FolderReport};
use super::{FileImportStatus, extension, file_outcome, is_unrecognised};

/// What one file would become.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DryRunStatus {
    /// It would be imported.
    WouldImport,
    /// It would not, for the reason an import reports by the same name.
    #[serde(untagged)]
    Not(FileImportStatus),
}

/// One source file's line of the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DryRunFile {
    /// The source path.
    pub path: String,
    /// What it would become.
    pub status: DryRunStatus,
    /// For a duplicate, the asset that holds the file already.
    pub asset_id: Option<String>,
    /// For a file that would be imported, its size.
    pub bytes: Option<u64>,
    /// For a file that would be imported, what its capture time would be taken from, as an import
    /// reports it.
    pub capture_source: Option<CaptureSource>,
    /// For a file that would be imported, whether its previews wait for a codec.
    pub derivatives_deferred: Option<bool>,
    /// For a file that `--relocate` would leave where it is, why, in the word the import says.
    pub left_because: Option<&'static str>,
    /// For one that would not, why.
    pub error: Option<String>,
    /// For a file that would be imported and goes with no photo, what it was recognised as, with no
    /// pixel decoded.
    pub recognised: Option<Recognised>,
    /// For a photo or video that would be imported and has something odd or was not checked, whether
    /// it is whole. `null` for one that was checked and has nothing odd.
    pub verdict: Option<FileVerdict>,
    /// What the verdict goes by.
    pub verdict_reason: Option<String>,
    /// For a damaged file, the whole file of the import that it is a copy of.
    pub damaged_copy_of: Option<String>,
    /// For a damaged file, the asset with the whole file that it is a copy of.
    pub damaged_copy_of_asset: Option<String>,
}

/// Whether a file is whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileVerdict {
    /// It is, and may have bytes after its end, as phones and cameras write them.
    Sound,
    /// It could not be checked for damage, so it may be damaged.
    NotChecked,
    /// It is odd, as some sound files are too.
    CannotTell,
    /// Its container proves that it is not.
    Damaged,
}

impl From<Verdict> for FileVerdict {
    fn from(verdict: Verdict) -> Self {
        match verdict {
            Verdict::Sound => Self::Sound,
            Verdict::NotChecked => Self::NotChecked,
            Verdict::CannotTell => Self::CannotTell,
            Verdict::Damaged => Self::Damaged,
        }
    }
}

/// How many files would be imported of one extension or folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Tally {
    /// The extension in lower case, empty for files without one, or the folder.
    pub name: String,
    /// The files that would be imported.
    pub files: usize,
    /// Their size.
    pub bytes: u64,
}

/// What an import would do. A count that [`ImportReport`](super::ImportReport) has too has the
/// same name and is the same number, except that a file can turn out not to decode only when it is
/// decoded.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DryRunReport {
    /// Always true, so that this document is not taken for an import's.
    pub dry_run: bool,
    /// Always true: to say this, the dry run read the source, and the import reads it again.
    pub read_apart_from_import: bool,
    /// Candidates the scan found (a RAW+JPEG pair is one candidate of two files).
    pub candidates: usize,
    /// Source files the scan found.
    pub files: usize,
    /// Candidates the plan chose to import.
    pub planned: usize,
    /// Source bytes the plan chose to import.
    pub planned_bytes: u64,
    /// Files that would be imported: `imported` in the report of the import.
    pub would_import: usize,
    /// Files the library already holds outside its trash, or that the source holds twice.
    pub duplicates: usize,
    /// Files the library has only in its trash. They would stay where they are.
    pub duplicates_in_trash: usize,
    /// Files whose copy would become the original that the library has lost.
    pub originals_put_back: usize,
    /// Photos among those to import that the library has lost with all their files, so that they would
    /// be new ones.
    pub lost_photos_imported: usize,
    /// Files that could not be read, and those whose original the library lost and cannot take from
    /// them.
    pub errors: usize,
    /// Files `--relocate` could not move, which would stay where they are and not be imported.
    pub left_in_place: usize,
    /// Files with no bytes, or with only zero bytes, which are probably failed copies. They would stay
    /// where they are.
    pub empty: usize,
    /// Sidecars that would stay beside such a file, because they belong to it.
    pub beside_empty: usize,
    /// Files with no bytes that are no photo or video by their name. They would stay where they are.
    pub other_empty: usize,
    /// Photos and videos that are damaged. They would stay where they are, unless `--include-damaged`
    /// takes them.
    pub damaged: usize,
    /// Those of them that would be imported all the same.
    pub damaged_included: usize,
    /// Sidecars that would stay beside a damaged file, because they belong to it.
    pub beside_damaged: usize,
    /// Those of them of which no whole copy was found.
    pub damaged_without_copy: usize,
    /// Photos and videos of which it cannot be told whether they are damaged.
    pub cannot_tell: usize,
    /// Photos and videos that would be imported and could not be checked for damage.
    pub not_checked: usize,
    /// How many of them have each ending, in lower case.
    pub not_checked_kinds: BTreeMap<String, usize>,
    /// Exporter metadata sidecars that describe no file of the export.
    pub sidecars_without_pair: usize,
    /// Files `--exclude` leaves out. `files` does not count them.
    pub excluded: usize,
    /// Symbolic links to folders, which are not followed.
    pub links_not_followed: usize,
    /// Files that would be imported in a format this build has no codec for.
    pub derivatives_deferred: usize,
    /// Files that would be imported and are taken for no picture or video, sidecars of a photo apart.
    pub unrecognised: usize,
    /// Files that would be imported and that nothing says the capture time of, so that they would be
    /// dated by their file.
    pub dated_by_filesystem: usize,
    /// Files that would be imported and have no usable date either, so that they would get the time
    /// of the import.
    pub undated: usize,
    /// The files that would be imported by extension, the most bytes first.
    pub by_extension: Vec<Tally>,
    /// The same by the folder they are in.
    pub by_folder: Vec<Tally>,
    /// Which album each folder would go into, with `--folders-as-albums`.
    pub folder_albums: Option<FolderReport>,
    /// The culling flag of every file that would be imported.
    pub flag: CullFlag,
    /// One entry per source file, sorted by path.
    pub outcomes: Vec<DryRunFile>,
}

impl DryRunReport {
    /// The report of `forecast`, for a plan of `counts` over `candidates` candidates of `files`
    /// files.
    #[must_use]
    pub fn new(
        candidates: usize,
        files: usize,
        counts: &PlanCounts,
        forecast: Vec<(PathBuf, FileForecast)>,
    ) -> Self {
        let mut report = Self {
            dry_run: true,
            read_apart_from_import: true,
            candidates,
            files,
            planned: counts.to_import,
            planned_bytes: counts.total_size,
            lost_photos_imported: counts.lost_before,
            ..Self::default()
        };
        let mut by_extension = BTreeMap::new();
        let mut by_folder = BTreeMap::new();
        let mut skipped = ImportExecutionSummary::default();
        for (path, file) in forecast {
            report.outcomes.push(match file {
                FileForecast::Import {
                    bytes,
                    capture_source,
                    previews_deferred,
                    recognised,
                } => {
                    report.unrecognised += usize::from(is_unrecognised(recognised));
                    report.would_import += 1;
                    let from = |source| usize::from(capture_source == Some(source));
                    report.dated_by_filesystem += from(CaptureSource::Filesystem);
                    report.undated += from(CaptureSource::ImportClock);
                    report.derivatives_deferred += usize::from(previews_deferred);
                    let extension = path.extension().unwrap_or_default();
                    let folder = path.parent().unwrap_or_else(|| Path::new(""));
                    add(
                        &mut by_extension,
                        extension.to_string_lossy().to_lowercase(),
                        bytes,
                    );
                    add(&mut by_folder, folder.display().to_string(), bytes);
                    DryRunFile {
                        path: path.display().to_string(),
                        status: DryRunStatus::WouldImport,
                        asset_id: None,
                        bytes: Some(bytes),
                        capture_source,
                        derivatives_deferred: Some(previews_deferred),
                        left_because: None,
                        error: None,
                        recognised,
                        verdict: None,
                        verdict_reason: None,
                        damaged_copy_of: None,
                        damaged_copy_of_asset: None,
                    }
                }
                FileForecast::Skip(outcome) => {
                    let line = file_outcome(&path, &outcome);
                    skipped.outcomes.push((path, outcome));
                    DryRunFile {
                        path: line.path,
                        status: DryRunStatus::Not(line.status),
                        asset_id: line.asset_id,
                        bytes: None,
                        capture_source: None,
                        derivatives_deferred: None,
                        left_because: line.left_because,
                        error: line.error,
                        recognised: None,
                        verdict: None,
                        verdict_reason: None,
                        damaged_copy_of: None,
                        damaged_copy_of_asset: None,
                    }
                }
            });
        }
        report.outcomes.sort_by(|a, b| a.path.cmp(&b.path));
        report.duplicates = skipped.duplicate_count();
        report.duplicates_in_trash = skipped.in_trash_count();
        report.originals_put_back = skipped.put_back_count();
        report.errors = skipped.error_count();
        report.left_in_place = skipped.left_in_place_count();
        report.empty = skipped.empty_count();
        report.beside_empty = skipped.beside_empty_count();
        report.other_empty = skipped.other_empty_count();
        report.damaged = skipped.damaged_count();
        report.beside_damaged = skipped.beside_damaged_count();
        report.sidecars_without_pair = skipped.sidecar_without_pair_count();
        report.excluded = skipped.excluded_count();
        report.links_not_followed = skipped.link_not_followed_count();
        report.by_extension = largest_first(by_extension);
        report.by_folder = largest_first(by_folder);
        report
    }

    /// Say which of the files that would be imported, or stay because of it, are not plainly sound.
    pub fn judge(&mut self, suspects: &BTreeMap<PathBuf, Suspect>) {
        let by_path: BTreeMap<String, &Suspect> = suspects
            .iter()
            .map(|(path, suspect)| (path.display().to_string(), suspect))
            .collect();
        for file in &mut self.outcomes {
            let suspect = by_path.get(&file.path);
            let is_included = file.status == DryRunStatus::WouldImport;
            let is_left = file.status == DryRunStatus::Not(FileImportStatus::Damaged);
            let Some(suspect) = suspect.filter(|_| is_included || is_left) else {
                continue;
            };
            let verdict = suspect.judgement.verdict().into();
            file.verdict = Some(verdict);
            file.verdict_reason = match &suspect.judgement {
                Judgement::Sound | Judgement::NotChecked => None,
                Judgement::Noted(note) => Some(note.to_string()),
                Judgement::Damaged(damage) => Some(damage.to_string()),
            };
            match &suspect.copy_of {
                Some(CopyOf::Asset(id)) => file.damaged_copy_of_asset = Some(id.clone()),
                Some(CopyOf::File(path)) => file.damaged_copy_of = Some(path.display().to_string()),
                None => {}
            }
            self.cannot_tell += usize::from(verdict == FileVerdict::CannotTell);
            if verdict == FileVerdict::NotChecked {
                self.not_checked += 1;
                let kind = extension(&file.path);
                *self.not_checked_kinds.entry(kind).or_insert(0) += 1;
            }
            if verdict == FileVerdict::Damaged {
                self.damaged += usize::from(is_included);
                self.damaged_included += usize::from(is_included);
                self.damaged_without_copy += usize::from(suspect.copy_of.is_none());
            }
        }
    }
}

fn add(tallies: &mut BTreeMap<String, Tally>, name: String, bytes: u64) {
    let tally = tallies.entry(name).or_default();
    tally.files += 1;
    tally.bytes += bytes;
}

fn largest_first(tallies: BTreeMap<String, Tally>) -> Vec<Tally> {
    let named = tallies
        .into_iter()
        .map(|(name, tally)| Tally { name, ..tally });
    let mut tallies: Vec<Tally> = named.collect();
    // Stable, so that equal sizes stay in the order of their names.
    tallies.sort_by_key(|tally| std::cmp::Reverse(tally.bytes));
    tallies
}

/// What would become of `file`, as far as its album goes.
#[must_use]
pub fn filed(file: &FileForecast) -> Option<Filed> {
    match file {
        FileForecast::Import { .. } => Some(Filed::Imported),
        FileForecast::Skip(ImportOutcome::DuplicateSkipped { existing_uuid }) => {
            existing_uuid.parse().ok().map(Filed::HeldBy)
        }
        FileForecast::Skip(ImportOutcome::OriginalPutBack { asset_id }) => {
            Some(Filed::HeldBy(*asset_id))
        }
        FileForecast::Skip(ImportOutcome::CopySkipped { of }) => {
            Some(Filed::CopyOf(of.display().to_string()))
        }
        FileForecast::Skip(_) => None,
    }
}

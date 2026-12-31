//! `capsule import --dry-run`: the source read and the plan of an import, and what executing it
//! would do to each file, with nothing imported. The Linux app shows the same report.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use capsule_core::media::whole::{Judgement, Verdict};
use capsule_core::sidecar::{CaptureSource, CullFlag};
use capsule_library::db::DatabaseDriver;
use capsule_library::import::{
    CopyOf, DefaultAlbumContext, Exclusions, FileForecast, ForeignExports, ForesightError,
    ImportConfig, ImportExecutionSummary, ImportOutcome, ImportRecords, KnownSources, PlanCounts,
    Recognised, Suspect, foresee, foresee_relocation, plan_by_reading, plan_relocation,
};
use capsule_library::library::{Library, open_library};
use capsule_library::lifecycle::{LifecycleError, Workspace};
use colored::Colorize as _;
use eyre::{Result, eyre};
use serde::Serialize;
use uuid::Uuid;

use super::facts::Facts;
use super::folders::{AlbumRef, Filed, FolderReport, map_folders};
use super::{FileImportStatus, file_outcome};
use crate::cli::{ImportProviderArg, ProgressArg};
use crate::failure::{failed, usage};
use crate::human_bytes;
use crate::import_stop::ImportStopper;
use crate::inspect::is_unrecognised;
use crate::output::{finish, say_block, tell};
use crate::progress::Shown;

/// Where a dry run lists every file that would not be imported.
const ABOVE: &str = "each is listed above";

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
    /// Its kind is not checked for damage, so it may be damaged.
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
    /// Photos and videos that would be imported and are of a kind that is not checked for damage.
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
                let kind = crate::inspect::extension(&file.path);
                *self.not_checked_kinds.entry(kind).or_insert(0) += 1;
            }
            if verdict == FileVerdict::Damaged {
                self.damaged += usize::from(is_included);
                self.damaged_included += usize::from(is_included);
                self.damaged_without_copy += usize::from(suspect.copy_of.is_none());
            }
        }
    }

    /// The files that are not plainly sound: first the damaged ones without a whole copy, which are
    /// the ones to look at before a source is cleared.
    fn render_verdicts(&self, out: &mut String) {
        let copy = |file: &DryRunFile| {
            let asset = file.damaged_copy_of_asset.as_deref();
            super::whole_copy(file.damaged_copy_of.as_deref(), asset)
        };
        let damaged = |file: &&DryRunFile| file.verdict == Some(FileVerdict::Damaged);
        let files = || self.outcomes.iter();
        let alone: Vec<_> = files()
            .filter(damaged)
            .filter(|f| copy(f).is_none())
            .collect();
        let copied: Vec<_> = files()
            .filter(damaged)
            .filter(|f| copy(f).is_some())
            .collect();
        let unsure: Vec<_> = files()
            .filter(|file| file.verdict == Some(FileVerdict::CannotTell))
            .collect();
        for (title, files) in [
            (super::DAMAGED_ALONE, alone),
            (super::DAMAGED_COPIED, copied),
            (
                "Perhaps damaged. Some sound files are like this too:",
                unsure,
            ),
        ] {
            if files.is_empty() {
                continue;
            }
            let _ = writeln!(out, "{title}");
            for file in files {
                let why = file.verdict_reason.as_deref().unwrap_or_default();
                let _ = write!(out, "- {} ({why}", file.path);
                if let Some(copy) = copy(file) {
                    let _ = write!(out, "; the whole copy is {copy}");
                }
                out.push_str(")\n");
            }
        }
    }

    /// What would be done in numbers, one on each line.
    fn summary(&self) -> Vec<String> {
        let mut facts = Facts::default();
        let size = human_bytes(self.planned_bytes);
        facts.total(
            self.would_import,
            &format!("file ({size}) would be imported"),
            &format!("files ({size}) would be imported"),
        );
        facts.plain(
            self.duplicates,
            "is a byte-for-byte copy of a file in the library or earlier in this import, and would \
             stay where it is",
            "are byte-for-byte copies of a file in the library or earlier in this import, and \
             would stay where they are",
        );
        facts.plain(
            self.originals_put_back,
            "original that the library has lost would be put back from a file here",
            "originals that the library has lost would be put back from files here",
        );
        facts.plain(
            self.lost_photos_imported,
            "photo that the library has lost would come in as a new one, without the album, the \
             edits and the rating it had",
            "photos that the library has lost would come in as new ones, without the albums, the \
             edits and the ratings they had",
        );
        facts.plain(
            self.excluded,
            "is left out by --exclude",
            "are left out by --exclude",
        );
        facts.plain(
            self.derivatives_deferred,
            "would have no previews, because nothing here reads its format",
            "would have no previews, because nothing here reads their format",
        );
        super::say_unrecognised(&mut facts, self.unrecognised);
        super::say_not_checked(&mut facts, &self.not_checked_kinds);
        let judged = |verdict: FileVerdict| {
            let files = self.outcomes.iter();
            files
                .filter(move |file| file.verdict == Some(verdict))
                .map(|file| file.path.as_str())
        };
        let at = |status: FileImportStatus| {
            let files = self.outcomes.iter();
            files
                .filter(move |file| file.status == DryRunStatus::Not(status))
                .map(|file| file.path.as_str())
        };
        facts.attention(
            self.errors,
            "cannot be read or imported",
            "cannot be read or imported",
        );
        let unread = [
            FileImportStatus::Failed,
            FileImportStatus::OriginalLost,
            FileImportStatus::NotPutBack,
        ];
        facts.named(unread.into_iter().flat_map(&at), ABOVE);
        facts.attention(
            self.duplicates_in_trash,
            "has its copy in the library's trash, which goes when the trash is emptied; it would not \
             be imported and would stay where it is",
            "have their copies in the library's trash, which go when the trash is emptied; they would \
             not be imported and would stay where they are",
        );
        facts.named(at(FileImportStatus::DuplicateInTrash), ABOVE);
        super::say_empty(
            &mut facts,
            self.empty,
            self.beside_empty,
            self.other_empty,
            at(FileImportStatus::Empty),
            ABOVE,
        );
        super::say_damaged(
            &mut facts,
            self.damaged - self.damaged_included,
            self.beside_damaged,
            at(FileImportStatus::Damaged),
            ABOVE,
        );
        facts.attention(
            self.damaged_included,
            "is damaged, is listed above, and would be imported as it is",
            "are damaged, are listed above, and would be imported as they are",
        );
        facts.named(judged(FileVerdict::Damaged), ABOVE);
        facts.attention(
            self.cannot_tell,
            "is perhaps damaged and is listed above",
            "are perhaps damaged and are listed above",
        );
        facts.named(judged(FileVerdict::CannotTell), ABOVE);
        facts.attention(
            self.left_in_place,
            "cannot be moved in place and would stay where it is",
            "cannot be moved in place and would stay where they are",
        );
        facts.named(at(FileImportStatus::LeftInPlace), ABOVE);
        super::say_set_aside(
            &mut facts,
            self.sidecars_without_pair,
            self.links_not_followed,
        );
        facts.attention(
            self.dated_by_filesystem,
            "does not say when it was taken and would be dated by its file",
            "do not say when they were taken and would be dated by their file",
        );
        facts.attention(
            self.undated,
            "has no usable date and would get the time of the import",
            "have no usable date and would get the time of the import",
        );
        let mut lines = vec!["This was a dry run, and nothing was imported:".to_owned()];
        lines.extend(facts.lines(true));
        match self.flag {
            CullFlag::Neutral => {}
            CullFlag::Pick => lines.push("Each new file would be marked pick.".to_owned()),
            CullFlag::Reject => lines.push("Each new file would be marked reject.".to_owned()),
        }
        lines.push(
            "The dry run read the source by itself, and the import reads it again.".to_owned(),
        );
        lines
    }

    /// The report as lines: each file that would not be imported, then the totals.
    fn render(&self) -> String {
        let mut out = String::new();
        for file in &self.outcomes {
            let why = match file.status {
                // Those are listed below, with their whole copies.
                DryRunStatus::WouldImport | DryRunStatus::Not(FileImportStatus::Damaged) => {
                    continue;
                }
                DryRunStatus::Not(FileImportStatus::Duplicate) if file.error.is_none() => {
                    super::HELD
                }
                DryRunStatus::Not(FileImportStatus::Duplicate) => "a copy",
                DryRunStatus::Not(FileImportStatus::OriginalPutBack) => {
                    "the library has lost its original of this photo, and this file would put it back"
                }
                DryRunStatus::Not(FileImportStatus::Excluded) => "left out by --exclude",
                DryRunStatus::Not(FileImportStatus::Failed) => "unreadable",
                DryRunStatus::Not(
                    FileImportStatus::LeftInPlace
                    | FileImportStatus::DuplicateInTrash
                    | FileImportStatus::Empty
                    | FileImportStatus::BesideEmpty
                    | FileImportStatus::BesideDamaged
                    | FileImportStatus::OtherEmpty,
                ) => "would stay where it is",
                DryRunStatus::Not(_) => "not imported",
            };
            let _ = write!(out, "- {} ({why}", file.path);
            if let Some(error) = &file.error {
                let _ = write!(out, ": {error}");
            }
            out.push_str(")\n");
        }
        self.render_verdicts(&mut out);
        let recognised = self.outcomes.iter();
        let recognised = recognised.filter_map(|file| Some((file.path.as_str(), file.recognised?)));
        out.push_str(&crate::inspect::without_previews(recognised));
        for (title, tallies) in [
            ("By extension:", &self.by_extension),
            ("By folder:", &self.by_folder),
        ] {
            if tallies.is_empty() {
                continue;
            }
            let _ = writeln!(out, "{title}");
            for tally in tallies {
                let name = match tally.name.as_str() {
                    "" => "(none)",
                    name => name,
                };
                let size = human_bytes(tally.bytes);
                let _ = writeln!(out, "  {name}: {} file(s), {size}", tally.files);
            }
        }
        for line in self.folder_albums.iter().flat_map(FolderReport::lines) {
            let _ = writeln!(out, "{line}");
        }
        for line in self.summary() {
            let _ = writeln!(out, "{line}");
        }
        out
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

/// What `capsule import --dry-run` was asked.
#[derive(Debug)]
pub(crate) struct Request {
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) provider: Option<ImportProviderArg>,
    pub(crate) foreign: ForeignExports,
    pub(crate) exclusions: Exclusions,
    pub(crate) library: PathBuf,
    pub(crate) album: Option<Uuid>,
    pub(crate) folders_as_albums: bool,
    pub(crate) flag: CullFlag,
    pub(crate) r#move: bool,
    pub(crate) relocate: bool,
    pub(crate) force: bool,
    pub(crate) skip_unchanged: bool,
    pub(crate) include_damaged: bool,
    pub(crate) no_previews: bool,
    pub(crate) passphrase_stdin: bool,
    pub(crate) progress: ProgressArg,
    pub(crate) json: bool,
}

/// Stands for the default album of a library with no account yet, whose id is derived from the
/// account. It is never reported.
const NO_ID_YET: Uuid = Uuid::nil();

/// The library a dry run compares with.
enum Opened {
    /// One that has been used.
    Used(Box<Workspace>),
    /// One that has no account yet and so holds nothing. The first command that opens it whole
    /// gives it one, under the passphrase it is handed, which is not for a dry run to do.
    New(Box<Library>),
}

impl Opened {
    fn open(root: &Path, passphrase_stdin: bool) -> Result<Self> {
        let failed_to_open = |e: &LifecycleError| {
            let why = crate::describe_open_error(e);
            failed(e, format!("Failed to open the library: {why}"))
        };
        if !Workspace::has_account(root).map_err(|e| failed_to_open(&e))? {
            let library = open_library(root).map_err(|e| failed_to_open(&e.into()))?;
            tracing::debug!("import dry run: the library has no account yet; none is made");
            return Ok(Self::New(Box::new(library)));
        }
        let unlock = crate::unlock::unlock(root, passphrase_stdin)?;
        let ws = crate::open_as_it_is(root, unlock.credential()).map_err(|e| failed_to_open(&e))?;
        crate::warn_unanchored(&ws);
        Ok(Self::Used(Box::new(ws)))
    }

    fn db(&self) -> &DatabaseDriver {
        match self {
            Self::Used(ws) => ws.db(),
            Self::New(library) => &library.db,
        }
    }

    /// Whether an import could go into `album`. The derived default album is made by the first
    /// import that needs it.
    fn takes(&self, album: &Uuid) -> bool {
        match self {
            Self::Used(ws) => ws.has_album(album) || ws.default_album_id() == *album,
            Self::New(_) => false,
        }
    }

    /// Every album an import would find: the derived default album is made before it plans.
    fn albums(&self) -> Vec<(Uuid, String)> {
        let Self::Used(ws) = self else {
            return vec![(NO_ID_YET, crate::DEFAULT_ALBUM_NAME.to_owned())];
        };
        let mut albums = ws.albums();
        let default = ws.default_album_id();
        if !ws.has_album(&default) {
            albums.push((default, crate::DEFAULT_ALBUM_NAME.to_owned()));
        }
        albums
    }

    /// Where a file goes that no folder gives an album, when the user picked `pick`.
    fn destination(&self, pick: Option<Uuid>) -> DefaultAlbumContext {
        let context = DefaultAlbumContext {
            explicit_pick: pick,
            ..DefaultAlbumContext::default()
        };
        match self {
            Self::Used(ws) => ws.default_albums(&context),
            Self::New(_) => context,
        }
    }

    /// The albums the photo of `asset` is in.
    fn albums_of(&self, asset: &Uuid) -> Vec<Uuid> {
        match self {
            Self::Used(ws) => ws.photo_albums(asset),
            Self::New(_) => Vec::new(),
        }
    }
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

/// Run `capsule import --dry-run`.
///
/// # Errors
///
/// What stops an import before its first file: the library cannot be opened or has no such album,
/// or the sources cannot be read or planned.
#[tracing::instrument(skip_all, fields(sources = request.paths.len(), provider = ?request.provider))]
pub(crate) fn run(request: Request) -> Result<()> {
    let library = Opened::open(&request.library, request.passphrase_stdin)?;
    if let Some(album) = request.album.filter(|album| !library.takes(album)) {
        return Err(usage(format!("This library has no album {album}.")));
    }
    ImportStopper::default().listen(request.json);
    let shown = Shown::begin(request.progress);
    let (scan, source) = crate::read_import_source(
        request.provider,
        request.foreign,
        &request.paths,
        &request.library,
        &request.exclusions,
        !request.json,
        shown.progress(),
    )?;
    let albums = library.albums();
    let folders = map_folders(request.folders_as_albums, &scan, &request.paths, &albums)?;
    let config = ImportConfig {
        folders,
        cull: request.flag,
        album: library.destination(request.album),
        import_mode: crate::import_mode(request.r#move, request.relocate),
        previews: crate::when_previews(request.no_previews),
        force_reimport_duplicates: request.force,
        include_damaged: request.include_damaged,
        known: if request.skip_unchanged {
            ImportRecords::of(&request.library)
                .known_sources()
                .map_err(|e| eyre!("Reading the record of earlier imports failed: {e}"))?
        } else {
            KnownSources::default()
        },
        progress: shown.progress().clone(),
        ..ImportConfig::default()
    };
    let relocates_into = request.relocate.then_some(&*request.library);
    let mut plan = match relocates_into {
        Some(root) => plan_relocation(&scan, library.db(), &config, &source, root),
        None => plan_by_reading(&scan, library.db(), &config, &source),
    }
    .map_err(|e| eyre!("Planning the import failed: {e}"))?;
    if let Opened::Used(ws) = &library {
        plan.look_for_whole_copies(ws)
            .map_err(|e| eyre!("Looking for whole copies in the library failed: {e}"))?;
        plan.look_at_held(ws)
            .map_err(|e| eyre!("Looking for the originals of copies failed: {e}"))?;
    }
    let tight = plan
        .attach_streaming_recommendation(&request.library, crate::import_stream::HEADROOM_MARGIN)
        .map_err(|e| eyre!("Reading the library volume's free space failed: {e}"))?;
    if tight && !request.relocate && plan.counts.to_import > 0 {
        tell(crate::stream_offer_line().yellow());
    }
    let forecast = match relocates_into {
        Some(root) => foresee_relocation(&plan, &source, root, shown.progress()),
        None => foresee(&plan, &source, shown.progress()).map_err(ForesightError::from),
    }
    .map_err(|e| eyre!("Looking at the files failed: {e}"))?;
    drop(shown);
    let folder_albums = config.folders.as_ref().map(|folders| {
        let id = match &library {
            Opened::Used(_) => plan.album.as_ref().map(|album| album.album_id),
            Opened::New(_) => Some(NO_ID_YET),
        };
        let name = albums.iter().find(|(held, _)| Some(*held) == id);
        let loose = AlbumRef {
            id,
            name: name
                .map_or(crate::DEFAULT_ALBUM_NAME, |(_, name)| name)
                .to_owned(),
        };
        let files = forecast
            .iter()
            .filter_map(|(path, file)| Some((path.display().to_string(), filed(file)?)));
        let mut report = FolderReport::new(
            folders,
            &plan,
            &loose,
            files,
            |_| None,
            |asset| library.albums_of(asset),
        );
        let no_id_yet = NO_ID_YET.to_string();
        for line in &mut report.folders {
            line.album_id.take_if(|id| *id == no_id_yet);
        }
        report
    });
    let mut report = DryRunReport::new(
        scan.candidates.len(),
        scan.total_files(),
        &plan.counts,
        forecast,
    );
    report.judge(&plan.suspects);
    report.folder_albums = folder_albums;
    report.flag = request.flag;
    tracing::info!(
        would_import = report.would_import,
        duplicates = report.duplicates,
        errors = report.errors,
        empty = report.empty,
        excluded = report.excluded,
        "import dry run: finished"
    );
    finish(request.json, &report, |report| {
        say_block(report.render());
    })
}

#[cfg(test)]
mod tests;

//! `capsule import --dry-run`: the source read and the plan of an import, and what executing it
//! would do to each file, with nothing imported. The Linux app shows the same report.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

pub use capsule_app::import_report::dry_run::{
    DryRunFile, DryRunReport, DryRunStatus, FileVerdict, Tally, filed,
};
use capsule_core::sidecar::CullFlag;
use capsule_library::db::DatabaseDriver;
use capsule_library::import::{
    DefaultAlbumContext, Exclusions, ForeignExports, ForesightError, ImportConfig, ImportRecords,
    KnownSources, foresee, foresee_relocation, plan_by_reading, plan_relocation,
};
use capsule_library::library::{Library, open_library};
use capsule_library::lifecycle::{LifecycleError, Workspace};
use colored::Colorize as _;
use eyre::{Result, eyre};
use uuid::Uuid;

use super::FileImportStatus;
use super::facts::Facts;
use super::folders::{AlbumRef, FolderLines as _, FolderReport, map_folders};
use crate::cli::{ImportProviderArg, ProgressArg};
use crate::failure::{failed, usage};
use crate::human_bytes;
use crate::import_stop::ImportStopper;
use crate::output::{finish, say_block, tell};
use crate::progress::Shown;

/// Where a dry run lists every file that would not be imported.
const ABOVE: &str = "each is listed above";

/// A [`DryRunReport`] in words.
trait Worded {
    /// The files that are not plainly sound: first the damaged ones without a whole copy.
    fn render_verdicts(&self, out: &mut String);

    /// What would be done in numbers, one on each line.
    fn summary(&self) -> Vec<String>;

    /// The report as lines: each file that would not be imported, then the totals.
    fn render(&self) -> String;
}

impl Worded for DryRunReport {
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

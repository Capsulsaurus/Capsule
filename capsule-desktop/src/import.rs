//! An import from the app: what is asked for, the dry run that shows what it would do, and how far it
//! is.
//!
//! The import itself is the session's ([`Session::import`]), so that the library can be looked
//! through and culled meanwhile. The dry run reads the sources on a thread of its own, and asks the
//! library at its start, for the originals of duplicates and of damaged files, and at its end. It gives
//! the report of `capsule import --dry-run`.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use capsule_app::session::{Ended, Import, ImportFailure, Session, all_there};
use capsule_cli::import_report::FileImportStatus;
use capsule_cli::import_report::dry_run::{DryRunReport, DryRunStatus, FileVerdict, Tally, filed};
use capsule_cli::import_report::folders::{AlbumRef, FolderReport};
use capsule_core::media::whole::Judgement;
use capsule_core::sidecar::CullFlag;
use capsule_library::db::DatabaseDriver;
use capsule_library::import::{
    BadPattern, CancellationToken, CopyOf, DefaultAlbumContext, Exclusions, ExportFound,
    FileForecast, FolderAlbums, ForeignExports, ImportActionPlan, ImportConfig, ImportRecords,
    KnownSources, ReadingStopped, SourceMetadataIndex, Suspect, foresee, literally,
    plan_by_reading_while, scan_paths_watched,
};
use capsule_library::lifecycle::Workspace;
use capsule_library::progress::{Amount, Pace, Phase, Progress, Snapshot};
use uuid::Uuid;

/// What the user asks for, as `capsule import` has it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Request {
    /// The folders.
    pub sources: Vec<PathBuf>,
    /// The patterns of what to leave out of them (`--exclude`).
    pub left_out: Vec<String>,
    /// Whether each folder right below a source becomes an album (`--folders-as-albums`).
    pub folders_as_albums: bool,
    /// The flag of what is new (`--flag`).
    pub flag: CullFlag,
    /// Whether another service's export is read as ordinary files (`--as-files`).
    pub as_files: bool,
    /// Whether files that an earlier run recorded are not read again (`--skip-unchanged`).
    pub skip_unchanged: bool,
    /// Whether damaged files are imported too (`--include-damaged`).
    pub include_damaged: bool,
}

impl Request {
    /// The import that does this.
    ///
    /// # Errors
    ///
    /// The first pattern that is none.
    pub fn to_import(&self) -> Result<Import, BadPattern> {
        Ok(Import {
            sources: self.sources.clone(),
            exclusions: Exclusions::new(&self.left_out)?,
            foreign: if self.as_files {
                ForeignExports::AsFiles
            } else {
                ForeignExports::Refuse
            },
            album: None,
            folders_as_albums: self.folders_as_albums,
            skip_unchanged: self.skip_unchanged,
            config: ImportConfig {
                cull: self.flag,
                include_damaged: self.include_damaged,
                ..ImportConfig::default()
            },
        })
    }

    /// Leave out what `pattern` matches too. One that is there already is not added again.
    ///
    /// # Errors
    ///
    /// It is no pattern.
    pub fn leave_out(&mut self, pattern: String) -> Result<(), BadPattern> {
        Exclusions::new(&[&pattern])?;
        if !self.left_out.contains(&pattern) {
            self.left_out.push(pattern);
        }
        Ok(())
    }

    /// Leave out every folder and archive of `found`, but no record among other files. One that is a source itself is taken off the sources.
    pub fn leave_out_export(&mut self, found: &ExportFound) {
        for export in &found.exports {
            if self.sources.contains(&export.path) {
                self.sources.retain(|source| *source != export.path);
                continue;
            }
            if export
                .pattern()
                .is_none_or(|pattern| self.leave_out(pattern).is_err())
            {
                // The next check or import finds it again and says so.
                tracing::warn!(path = %export.path.display(), "no pattern leaves this out");
            }
        }
    }
}

/// The pattern of every file with this extension. `None` for the files without one, which no pattern
/// tells apart.
#[must_use]
pub fn pattern_of_type(extension: &str) -> Option<String> {
    let is_known = !extension.is_empty() && !extension.contains(char::REPLACEMENT_CHARACTER);
    is_known.then(|| format!("*.{}", literally(extension)))
}

/// Whether a file with `status` is listed after a check, as it is after the import: one that would not
/// come in although it was asked for, or that leaves the library without its photo. A damaged file is in
/// [`Doubtful`] in place of this.
#[must_use]
pub const fn needs_attention(status: DryRunStatus) -> bool {
    matches!(
        status,
        DryRunStatus::Not(
            FileImportStatus::Failed
                | FileImportStatus::OriginalLost
                | FileImportStatus::Empty
                | FileImportStatus::BesideEmpty
                | FileImportStatus::OtherEmpty
                | FileImportStatus::BesideDamaged
        )
    )
}

/// A file that is not plainly sound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Doubt {
    /// Where it is.
    pub path: String,
    /// What it is thought to be damaged by.
    pub why: String,
    /// The whole file that it is a damaged copy of, if one was found.
    pub whole: Option<Whole>,
}

/// Where the whole copy of a damaged file is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Whole {
    /// It is a photo or video of the library.
    InLibrary,
    /// It is the file at this path, among those that were asked for.
    At(String),
}

/// The files that are not plainly sound, each kind by path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Doubtful {
    /// Damaged, and no whole copy was found: what to look at before a source is cleared.
    pub alone: Vec<Doubt>,
    /// Damaged, and there is a whole copy.
    pub copied: Vec<Doubt>,
    /// Perhaps damaged. Some sound files are like this too.
    pub perhaps: Vec<Doubt>,
}

impl Doubtful {
    /// Those that a check found.
    #[must_use]
    pub fn of_check(report: &DryRunReport) -> Self {
        let mut all = Self::default();
        for file in &report.outcomes {
            let in_library = file.damaged_copy_of_asset.as_ref();
            let whole = in_library.map(|_| Whole::InLibrary);
            let doubt = Doubt {
                path: file.path.clone(),
                why: file.verdict_reason.clone().unwrap_or_default(),
                whole: whole.or_else(|| file.damaged_copy_of.clone().map(Whole::At)),
            };
            match file.verdict {
                Some(FileVerdict::Damaged) => all.add_damaged(doubt),
                Some(FileVerdict::CannotTell) => all.perhaps.push(doubt),
                // Those that were not checked are counted by their kinds.
                Some(FileVerdict::Sound | FileVerdict::NotChecked) | None => {}
            }
        }
        all
    }

    /// The damaged files that an import left.
    #[must_use]
    pub fn of_import(damaged: &BTreeMap<PathBuf, Suspect>) -> Self {
        let mut all = Self::default();
        for (path, suspect) in damaged {
            if let Judgement::Damaged(damage) = suspect.judgement {
                all.add_damaged(Doubt {
                    path: path.display().to_string(),
                    why: damage.to_string(),
                    whole: suspect.copy_of.as_ref().map(|copy| match copy {
                        CopyOf::Asset(_) => Whole::InLibrary,
                        CopyOf::File(path) => Whole::At(path.display().to_string()),
                    }),
                });
            }
        }
        all
    }

    fn add_damaged(&mut self, doubt: Doubt) {
        if doubt.whole.is_some() {
            self.copied.push(doubt);
        } else {
            self.alone.push(doubt);
        }
    }
}

/// The folders of `report`, each with the files of all folders in it too: what the pattern of that
/// folder leaves out. The most bytes come first.
#[must_use]
pub fn whole_folders(report: &DryRunReport) -> Vec<Tally> {
    let places = report.by_folder.iter().enumerate();
    let places: HashMap<&Path, usize> = places
        .map(|(at, tally)| (Path::new(&tally.name), at))
        .collect();
    let mut whole = report.by_folder.clone();
    for tally in &report.by_folder {
        // Without the folder itself, which has its own files already.
        for around in Path::new(&tally.name).ancestors().skip(1) {
            if let Some(at) = places.get(around) {
                whole[*at].files += tally.files;
                whole[*at].bytes += tally.bytes;
            }
        }
    }
    whole.sort_by(|a, b| (Reverse(a.bytes), &a.name).cmp(&(Reverse(b.bytes), &b.name)));
    whole
}

/// What `draw` makes of the first `most` of `items`, and how many more there are. Those are only
/// counted: a collection has thousands, and each would be several widgets.
pub fn draw_first<T, R>(
    most: usize,
    mut items: impl Iterator<Item = T>,
    draw: impl FnMut(T) -> R,
) -> (Vec<R>, usize) {
    let drawn = items.by_ref().take(most).map(draw).collect();
    (drawn, items.count())
}

// ── The dry run ──────────────────────────────────────────────────────────────

/// What a dry run found.
#[derive(Debug)]
pub struct Checked {
    /// What an import would do.
    pub report: DryRunReport,
    /// What was read for it, so that the next dry run need not read it again.
    pub known: KnownSources,
}

/// What a dry run found, or nothing if it was stopped.
pub type End = Result<Option<Box<Checked>>, ImportFailure>;

/// What a dry run has to know of the library before it reads.
struct Look {
    index: DatabaseDriver,
    records: ImportRecords,
    albums: Vec<(Uuid, String)>,
    destination: DefaultAlbumContext,
}

/// Say what an import of `request` would do, and write nothing. It reads every file whole, except
/// those in `known`, which hours can pass over; `stop` ends it before the next file, and while the
/// folders are listed only after that. `progress` says how far it is. `tell` gets the end of it on another
/// thread, and nothing once the library is closed.
///
/// # Errors
///
/// The library is closed.
pub fn check(
    session: &Arc<Session>,
    request: Request,
    known: KnownSources,
    stop: CancellationToken,
    progress: Progress,
    tell: impl Fn(End) + Send + Sync + 'static,
) -> Result<(), Ended> {
    // Not a handle: the library can be closed meanwhile.
    let library = Arc::downgrade(session);
    let tell = Arc::new(tell);
    session.run(move |ws| {
        let index = match ws.index_reader() {
            Ok(index) => index,
            Err(error) => {
                tell(Err(ImportFailure::Other(error.to_string())));
                return;
            }
        };
        let look = Look {
            index,
            records: ImportRecords::of(ws.root()),
            albums: ws.albums(),
            destination: ws.default_albums(&DefaultAlbumContext::default()),
        };
        let teller = Arc::clone(&tell);
        let work = move || {
            // Nothing it had is used after a crash.
            let foretell = || foretell(&library, &request, known, look, &stop, &progress);
            let foretold = catch_unwind(AssertUnwindSafe(foretell)).unwrap_or_else(|_| {
                tracing::error!("a dry run crashed");
                let crashed = "the check crashed".to_owned();
                Some(Err(ImportFailure::Other(crashed)))
            });
            match foretold {
                Some(Ok(Some((mut read, forecast)))) => {
                    name_whole_copies(&library, &mut read.plan.suspects, &stop, &progress);
                    if stop.is_cancelled() {
                        tell(Ok(None));
                    } else {
                        finish(&library, read, forecast, tell);
                    }
                }
                Some(Ok(None)) => tell(Ok(None)),
                Some(Err(failure)) => tell(Err(failure)),
                None => tracing::debug!("the library was closed during a dry run"),
            }
        };
        let thread = thread::Builder::new().name("capsule-import-check".to_owned());
        if let Err(error) = thread.spawn(work) {
            teller(Err(ImportFailure::Other(error.to_string())));
        }
    })
}

/// What was read of the sources.
struct Read {
    plan: ImportActionPlan,
    source: SourceMetadataIndex,
    folders: Option<FolderAlbums>,
    albums: Vec<(Uuid, String)>,
    candidates: usize,
    files: usize,
    flag: CullFlag,
}

/// What becomes of each file.
type Forecast = Vec<(PathBuf, FileForecast)>;

/// The steps of `capsule import --dry-run`: the files are foretold only once the library has looked at
/// the originals of its duplicates, because that decides which of them come in. `None` when the library
/// was closed, and nothing in it when it was stopped.
fn foretell(
    library: &Weak<Session>,
    request: &Request,
    known: KnownSources,
    look: Look,
    stop: &CancellationToken,
    progress: &Progress,
) -> Option<Result<Option<(Read, Forecast)>, ImportFailure>> {
    let mut read = match read(request, known, look, stop, progress) {
        Ok(Some(read)) => read,
        Ok(None) => return Some(Ok(None)),
        Err(failure) => return Some(Err(failure)),
    };
    read.plan = match look_at_originals(library, read.plan)? {
        Ok(plan) => plan,
        Err(failure) => return Some(Err(failure)),
    };
    if stop.is_cancelled() {
        return Some(Ok(None));
    }
    let forecast = foresee(&read.plan, &read.source, progress);
    Some(match forecast {
        Ok(_) if stop.is_cancelled() => Ok(None),
        Ok(forecast) => Ok(Some((read, forecast))),
        Err(gone) => Err(ImportFailure::SourceGone(gone)),
    })
}

/// Have the library look at the originals that `plan` takes files for copies of. `None` when it was
/// closed.
fn look_at_originals(
    library: &Weak<Session>,
    mut plan: ImportActionPlan,
) -> Option<Result<ImportActionPlan, ImportFailure>> {
    let (tell, told) = mpsc::channel();
    let look = move |ws: &mut Workspace| {
        let looked = plan.look_at_held(ws).map(|()| plan);
        // The check may have crashed.
        let _ = tell.send(looked);
    };
    // No handle is held during the wait: the library can be closed meanwhile.
    library.upgrade()?.run(look).ok()?;
    let looked = told.recv().ok()?;
    Some(looked.map_err(|error| {
        tracing::warn!(%error, "a dry run could not look for the originals of copies");
        // What is left of the plan does not say what becomes of each file.
        ImportFailure::Other(error.to_string())
    }))
}

/// Read the sources, and plan their import by what the index says. `None` when it was stopped.
#[tracing::instrument(skip_all, fields(sources = request.sources.len()))]
fn read(
    request: &Request,
    known: KnownSources,
    look: Look,
    stop: &CancellationToken,
    progress: &Progress,
) -> Result<Option<Read>, ImportFailure> {
    let import = request
        .to_import()
        .map_err(|error| ImportFailure::Other(error.to_string()))?;
    all_there(&import.sources).map_err(ImportFailure::SourceGone)?;
    let (scan, source) = scan_paths_watched(
        &import.sources,
        &import.exclusions,
        import.foreign,
        progress,
    )?;
    let folders = if request.folders_as_albums {
        let folders = FolderAlbums::new(&scan, &import.sources, &look.albums)?;
        Some(folders)
    } else {
        None
    };
    let known = if request.skip_unchanged {
        let recorded = look.records.known_sources();
        let recorded = recorded.map_err(|error| ImportFailure::Other(error.to_string()))?;
        recorded.with(&known)
    } else {
        known
    };
    let config = ImportConfig {
        album: look.destination,
        folders,
        known,
        progress: progress.clone(),
        ..import.config
    };
    let go_on = |_| !stop.is_cancelled();
    let plan = match plan_by_reading_while(&scan, &look.index, &config, &source, go_on) {
        Ok(plan) => plan,
        Err(error) if error.is::<ReadingStopped>() => {
            tracing::info!("a dry run was stopped");
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    Ok(Some(Read {
        plan,
        source,
        folders: config.folders,
        albums: look.albums,
        candidates: scan.candidates.len(),
        files: scan.total_files(),
        flag: request.flag,
    }))
}

/// Have the library look for what each damaged file is a copy of. It answers others between two of them,
/// because files are compared for it. Without an answer a file is listed as one without a whole copy of
/// the library, also where the check has named one: only its record was seen so far.
fn name_whole_copies(
    library: &Weak<Session>,
    suspects: &mut BTreeMap<PathBuf, Suspect>,
    stop: &CancellationToken,
    progress: &Progress,
) {
    let damaged = suspects
        .iter_mut()
        .filter(|(_, suspect)| matches!(suspect.judgement, Judgement::Damaged(_)));
    let damaged: Vec<_> = damaged.collect();
    if damaged.is_empty() {
        return;
    }
    tracing::debug!(
        files = damaged.len(),
        "looking for whole copies of damaged files"
    );
    let total = Amount::of_files(damaged.len());
    progress.begin(Phase::Originals, Some(total));
    let asked: Vec<_> = damaged
        .into_iter()
        .map(|(path, suspect)| {
            let as_it_was = suspect.clone();
            suspect.copy_of.take_if(|of| matches!(of, CopyOf::Asset(_)));
            (path, suspect, as_it_was)
        })
        .collect();
    for (path, suspect, mut looked) in asked {
        if stop.is_cancelled() {
            return;
        }
        let (tell, told) = mpsc::channel();
        let at = path.clone();
        let look = move |ws: &mut Workspace| {
            let result = looked.look_for_whole_copy(&at, ws).map(|()| looked);
            // The check may have crashed.
            let _ = tell.send(result);
        };
        // No handle is held during the wait: the library can be closed meanwhile.
        let asked = library.upgrade().map(|session| session.run(look));
        if !matches!(asked, Some(Ok(()))) {
            return;
        }
        match told.recv() {
            Ok(Ok(looked)) => *suspect = looked,
            Ok(Err(error)) => {
                tracing::warn!(path = %path.display(), %error, "a check could not look for a whole copy");
            }
            // The library was closed.
            Err(mpsc::RecvError) => return,
        }
        progress.done(1, 0);
    }
}

/// Ask the library which albums its duplicates are in, and tell the report.
fn finish(
    library: &Weak<Session>,
    read: Read,
    forecast: Forecast,
    tell: Arc<impl Fn(End) + Send + Sync + 'static>,
) {
    if let Some(session) = library.upgrade() {
        // An ended session has nobody who waits.
        let _ = session.run(move |ws| {
            let checked = report(read, forecast, ws);
            tell(Ok(Some(Box::new(checked))));
        });
    }
}

fn report(read: Read, forecast: Forecast, ws: &Workspace) -> Checked {
    let Read {
        plan,
        source: _,
        folders,
        albums,
        candidates,
        files,
        flag,
    } = read;
    let folder_albums = folders.map(|folders| {
        let id = plan.album.as_ref().map(|album| album.album_id);
        let name = albums.into_iter().find(|(held, _)| Some(*held) == id);
        let loose = AlbumRef {
            id,
            name: name.map_or_default(|(_, name)| name),
        };
        let filed = forecast
            .iter()
            .filter_map(|(path, file)| Some((path.display().to_string(), filed(file)?)));
        let of = |asset: &Uuid| ws.photo_albums(asset);
        FolderReport::new(&folders, &plan, &loose, filed, |_| None, of)
    });
    let mut report = DryRunReport::new(candidates, files, &plan.counts, forecast);
    report.judge(&plan.suspects);
    report.folder_albums = folder_albums;
    report.flag = flag;
    tracing::info!(
        would_import = report.would_import,
        duplicates = report.duplicates,
        duplicates_in_trash = report.duplicates_in_trash,
        errors = report.errors,
        damaged = report.damaged,
        "a dry run is over"
    );
    Checked {
        report,
        known: KnownSources::read_by(&plan),
    }
}

// ── How far it is ────────────────────────────────────────────────────────────

/// Somebody who looks at a check or an import now and then, to say how far it is.
#[derive(Debug, Default)]
pub struct Watch {
    /// What the work tells. A clone is given to it.
    pub progress: Progress,
    pace: Pace,
}

/// How far a check or an import is at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Far {
    /// What it does and how much of that is done.
    pub now: Snapshot,
    /// The bytes of a second.
    pub rate: Option<u64>,
    /// How long the rest of what it does now takes.
    pub left: Option<Duration>,
}

impl Watch {
    /// How far it is at `now`. `None` before it began.
    pub fn look(&mut self, now: Instant) -> Option<Far> {
        let snapshot = self.progress.snapshot()?;
        self.pace.see(&snapshot, now);
        Some(Far {
            rate: self.pace.bytes_per_second(&snapshot, now),
            left: self.pace.left(&snapshot, now),
            now: snapshot,
        })
    }
}

impl Far {
    /// The share that is done, from 0 to 1: by bytes, because a video is thousands of photos long, and
    /// by files where their size says nothing. `None` while nobody knows how much there is.
    #[must_use]
    pub fn share(&self) -> Option<f64> {
        let (done, total) = (self.now.done, self.now.total?);
        Some(match total {
            Amount { bytes: 0, files } => share(done.files, files),
            Amount { bytes, .. } => share(done.bytes, bytes),
        })
    }
}

/// `done` of `total`, from 0 to 1.
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    reason = "a bar is some thousand pixels long"
)]
pub fn share(done: u64, total: u64) -> f64 {
    if total == 0 {
        return 0.0;
    }
    (done as f64 / total as f64).min(1.0)
}

#[cfg(test)]
mod tests;

//! An import from the app: what is asked for, the dry run that shows what it would do, and how far it
//! is.
//!
//! The import itself is the session's ([`Session::import`]), so that the library can be looked
//! through and culled meanwhile. The dry run reads the sources on a thread of its own, and asks the
//! library only at its start and at its end. It gives the report of `capsule import --dry-run`.

use std::cmp::Reverse;
use std::collections::{HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

use capsule_app::session::{Ended, Import, ImportFailure, Session, all_there};
use capsule_cli::import_report::dry_run::{DryRunReport, Tally, filed};
use capsule_cli::import_report::folders::{AlbumRef, FolderReport};
use capsule_core::sidecar::CullFlag;
use capsule_library::db::DatabaseDriver;
use capsule_library::import::{
    BadPattern, CancellationToken, DefaultAlbumContext, Exclusions, ExportFound, FileForecast,
    FolderAlbums, ForeignExports, ImportActionPlan, ImportConfig, ImportOutcome,
    ImportProgressEvent, ImportRecords, KnownSources, ReadSoFar, ReadingStopped, foresee,
    literally, plan_by_reading_while, scan_paths_with_records,
};
use capsule_library::lifecycle::Workspace;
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

/// What a dry run tells.
#[derive(Debug)]
pub enum Told {
    /// How far it is.
    Reading(ReadSoFar),
    /// It is over, and gives nothing if it was stopped.
    Done(Result<Option<Box<Checked>>, ImportFailure>),
}

/// What a dry run has to know of the library before it reads.
struct Look {
    index: DatabaseDriver,
    records: ImportRecords,
    albums: Vec<(Uuid, String)>,
    destination: DefaultAlbumContext,
}

/// Say what an import of `request` would do, and write nothing. It reads every file whole, except
/// those in `known`, which hours can pass over; `stop` ends it before the next file. `tell` is called
/// on other threads, and not at all once the library is closed.
///
/// # Errors
///
/// The library is closed.
pub fn check(
    session: &Arc<Session>,
    request: Request,
    known: KnownSources,
    stop: CancellationToken,
    tell: impl Fn(Told) + Send + Sync + 'static,
) -> Result<(), Ended> {
    // Not a handle: the library can be closed meanwhile.
    let library = Arc::downgrade(session);
    let tell = Arc::new(tell);
    session.run(move |ws| {
        let index = match ws.index_reader() {
            Ok(index) => index,
            Err(error) => {
                tell(Told::Done(Err(ImportFailure::Other(error.to_string()))));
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
            let on_read = |far| tell(Told::Reading(far));
            // Nothing it had is used after a crash.
            let read = || read(&request, known, look, &stop, on_read);
            let read = catch_unwind(AssertUnwindSafe(read)).unwrap_or_else(|_| {
                tracing::error!("a dry run crashed");
                Err(ImportFailure::Other("the check crashed".to_owned()))
            });
            match read {
                Ok(Some(foretold)) => finish(&library, foretold, tell),
                Ok(None) => tell(Told::Done(Ok(None))),
                Err(failure) => tell(Told::Done(Err(failure))),
            }
        };
        let thread = thread::Builder::new().name("capsule-import-check".to_owned());
        if let Err(error) = thread.spawn(work) {
            teller(Told::Done(Err(ImportFailure::Other(error.to_string()))));
        }
    })
}

/// What was read of the sources, before the library is asked where its duplicates are.
struct Foretold {
    plan: ImportActionPlan,
    folders: Option<FolderAlbums>,
    albums: Vec<(Uuid, String)>,
    forecast: Vec<(PathBuf, FileForecast)>,
    candidates: usize,
    files: usize,
    flag: CullFlag,
}

/// The steps of `capsule import --dry-run`. `None` when it was stopped.
#[tracing::instrument(skip_all, fields(sources = request.sources.len()))]
fn read(
    request: &Request,
    known: KnownSources,
    look: Look,
    stop: &CancellationToken,
    on_read: impl Fn(ReadSoFar),
) -> Result<Option<Foretold>, ImportFailure> {
    let import = request
        .to_import()
        .map_err(|error| ImportFailure::Other(error.to_string()))?;
    all_there(&import.sources).map_err(ImportFailure::SourceGone)?;
    let (scan, source) =
        scan_paths_with_records(&import.sources, &import.exclusions, import.foreign)?;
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
        ..import.config
    };
    let go_on = |far| {
        on_read(far);
        !stop.is_cancelled()
    };
    let plan = match plan_by_reading_while(&scan, &look.index, &config, &source, go_on) {
        Ok(plan) => plan,
        Err(error) if error.is::<ReadingStopped>() => {
            tracing::info!("a dry run was stopped");
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    let forecast = foresee(
        &plan,
        &source,
        &capsule_library::progress::Progress::default(),
    )
    .map_err(ImportFailure::SourceGone)?;
    if stop.is_cancelled() {
        return Ok(None);
    }
    Ok(Some(Foretold {
        plan,
        folders: config.folders,
        albums: look.albums,
        forecast,
        candidates: scan.candidates.len(),
        files: scan.total_files(),
        flag: request.flag,
    }))
}

/// Ask the library which albums its duplicates are in, and tell the report.
fn finish(
    library: &Weak<Session>,
    foretold: Foretold,
    tell: Arc<impl Fn(Told) + Send + Sync + 'static>,
) {
    if let Some(session) = library.upgrade() {
        // An ended session has nobody who waits.
        let _ = session.run(move |ws| {
            let checked = report(foretold, ws);
            tell(Told::Done(Ok(Some(Box::new(checked)))));
        });
    }
}

fn report(foretold: Foretold, ws: &Workspace) -> Checked {
    let Foretold {
        mut plan,
        folders,
        albums,
        mut forecast,
        candidates,
        files,
        flag,
    } = foretold;
    if let Err(error) = plan.look_at_held(ws) {
        tracing::warn!(%error, "a dry run could not look for the originals of copies");
    }
    for (path, file) in &mut forecast {
        if let Some(found) = plan.lost.get(path) {
            *file = FileForecast::Skip(found.clone());
        }
    }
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
    report.folder_albums = folder_albums;
    report.flag = flag;
    tracing::info!(
        would_import = report.would_import,
        duplicates = report.duplicates,
        errors = report.errors,
        "a dry run is over"
    );
    Checked {
        report,
        known: KnownSources::read_by(&plan),
    }
}

// ── How far an import is ─────────────────────────────────────────────────────

/// How far back the rate looks. Files differ in size and photos are decoded, so a short look jumps.
const WINDOW: Duration = Duration::from_secs(60);

/// How long an import runs before it is guessed how long it takes.
const WARM_UP: Duration = Duration::from_secs(5);

/// How far an import is, and how fast. The time left goes by bytes, because each file is read whole
/// and a video is thousands of photos long.
#[derive(Debug, Clone, Default)]
pub struct Progress {
    /// The files that are done, whatever became of them.
    pub files: u64,
    /// All there are.
    pub total_files: u64,
    /// The size of those that are done.
    pub bytes: u64,
    /// The size of all.
    pub total_bytes: u64,
    /// How many were imported.
    pub imported: usize,
    /// How many could not be.
    pub failed: usize,
    /// How many bytes were done at a time, a second apart or more. The first is the last one before
    /// the window, so that there is a rate while one large file is imported.
    marks: VecDeque<(Instant, u64)>,
}

impl Progress {
    /// Take in what the import told at `now`.
    pub fn hear(&mut self, event: &ImportProgressEvent, now: Instant) {
        match event {
            ImportProgressEvent::ImportStarted {
                total_files,
                total_bytes,
                ..
            } => {
                (self.total_files, self.total_bytes) = (*total_files, *total_bytes);
                self.marks = VecDeque::from([(now, 0)]);
            }
            ImportProgressEvent::CandidateCompleted {
                bytes, outcomes, ..
            } => {
                self.files += outcomes.len() as u64;
                self.bytes += bytes;
                for (_, outcome) in outcomes {
                    match outcome {
                        ImportOutcome::Imported { .. } => self.imported += 1,
                        ImportOutcome::CorruptUnreadable(_)
                        | ImportOutcome::ChangedSincePlan
                        | ImportOutcome::OriginalLost { .. }
                        | ImportOutcome::PermissionDenied(_) => self.failed += 1,
                        _ => {}
                    }
                }
                self.mark(now);
            }
            _ => {}
        }
    }

    fn mark(&mut self, now: Instant) {
        let is_due = |(at, _): &(Instant, u64)| now.duration_since(*at) >= Duration::from_secs(1);
        if self.marks.back().is_none_or(is_due) {
            self.marks.push_back((now, self.bytes));
        }
        while let Some((second, _)) = self.marks.get(1)
            && now.duration_since(*second) >= WINDOW
        {
            self.marks.pop_front();
        }
    }

    /// The bytes of a second, as of the last minute. `None` while there is too little to go by.
    #[must_use]
    pub fn rate(&self, now: Instant) -> Option<u64> {
        let (from, had) = self.marks.front()?;
        let took = now.duration_since(*from);
        if took < WARM_UP {
            return None;
        }
        let done = u128::from(self.bytes - had) * 1000 / took.as_millis();
        u64::try_from(done).ok().filter(|rate| *rate > 0)
    }

    /// How long the rest takes at that rate.
    #[must_use]
    pub fn left(&self, now: Instant) -> Option<Duration> {
        let rest = self.total_bytes.saturating_sub(self.bytes);
        Some(Duration::from_secs(rest / self.rate(now)?))
    }

    /// The share that is done, from 0 to 1.
    #[must_use]
    pub fn share(&self) -> f64 {
        share(self.bytes, self.total_bytes)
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

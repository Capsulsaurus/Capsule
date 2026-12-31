//! The one owner of an open library.
//!
//! A [`Workspace`] cannot be shared between threads, and the library's lock admits one process. So a
//! [`Session`] gives it to a thread of its own, which does what it is asked in the order it was
//! asked, and answers with an [`Event`]. A caller never waits for the disk.
//!
//! [`Event::Saved`] is sent when the flags are durable and not before: a client that shows a flag as
//! saved on it is right after a crash too. [`Event::NotSaved`] tells what is on disk as well, because
//! a write that fails may have changed some of the flags.
//!
//! An import runs in the same session. It is planned on a third thread, over a reader of its own,
//! and between two files it lets the session do what was asked meanwhile. A flag then waits for one
//! file at most. A run of an edit folder ([`edit_folder`]) does the same, and the
//! two take turns. The missing pictures are made in the same way, and give way to either.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use capsule_core::sidecar::CullFlag;
use capsule_library::import::{
    CancellationToken, DefaultAlbumContext, Exclusions, ExportFound, FolderAlbumError,
    FolderAlbums, ForeignExports, ImportActionPlan, ImportConfig, ImportExecutionSummary,
    ImportProgressEvent, ImportRecords, Interlude, NotEnoughSpace, PlanCounts, SourceGone,
    SourceMetadataIndex, execute_beside, plan, scan_paths_watched,
};
use capsule_library::library::LibraryGone;
use capsule_library::lifecycle::{
    BULK_CAP, LifecycleError, MissingDerivatives, MissingEvent, Workspace,
};
use thiserror::Error;
use uuid::Uuid;

use crate::cull::Refused;
use crate::edit_folder::{self, Company};
use crate::pass::{Give, Grade, Stored, Undo, Verdict};

/// Why a write was not made.
#[derive(Debug, Error)]
pub enum WriteError {
    /// More photos than one word of the user may change. Ask, and send it again as confirmed.
    #[error("{changes} photos would change, more than {BULK_CAP}")]
    OverCap {
        /// How many.
        changes: usize,
    },
    /// The library refused it.
    #[error(transparent)]
    Library(#[from] LifecycleError),
}

/// The session's thread has ended, so nothing it is asked will happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("the library session has ended")]
pub struct Ended;

/// Why an import, a run of an edit folder or the making of pictures did not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ImportRefused {
    /// One of them is running.
    #[error("an import, an edit folder or the making of pictures is at work already")]
    Running,
    /// The session is over.
    #[error(transparent)]
    Ended(#[from] Ended),
}

/// Files to import.
#[derive(Debug, Clone, Default)]
pub struct Import {
    /// The files and folders to read.
    pub sources: Vec<PathBuf>,
    /// What to leave out of them.
    pub exclusions: Exclusions,
    /// Whether another service's export among them is refused or read as ordinary files.
    pub foreign: ForeignExports,
    /// The album to put them in, or `None` for the one the owner's settings give.
    pub album: Option<Uuid>,
    /// Whether each folder right below a source gives its files the album of its name.
    pub folders_as_albums: bool,
    /// Whether a file whose size and time are as an earlier run recorded them is taken to have the
    /// bytes it had then, instead of being read again.
    pub skip_unchanged: bool,
    /// How. Its `album`, `folders` and `known` are filled in from the library. A move leaves the
    /// sources where they are: releasing them is a step of its own, after the server has the files.
    pub config: ImportConfig,
}

/// Why an import ended without a summary. Nothing was imported, unless the library's disk failed or
/// filled up on the way, or it is `Other`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ImportFailure {
    /// A source went away while it was looked through.
    #[error(transparent)]
    SourceGone(SourceGone),
    /// The files are sure not to fit.
    #[error(transparent)]
    NoSpace(NotEnoughSpace),
    /// The library's disk does not take writes any more.
    #[error(transparent)]
    LibraryGone(LibraryGone),
    /// The sources hold an export of another service, which has to be read as one or be said to be
    /// ordinary files.
    #[error(transparent)]
    Export(ExportFound),
    /// A folder has no one album.
    #[error(transparent)]
    Folder(Arc<FolderAlbumError>),
    /// Anything else, in English.
    #[error("{0}")]
    Other(String),
}

impl ImportFailure {
    /// Whether the same import goes on once the disk it names is back or has room.
    #[must_use]
    pub const fn can_go_on(&self) -> bool {
        matches!(
            self,
            Self::SourceGone(_) | Self::NoSpace(_) | Self::LibraryGone(_)
        )
    }
}

impl From<Box<dyn std::error::Error + Send + Sync>> for ImportFailure {
    fn from(error: Box<dyn std::error::Error + Send + Sync>) -> Self {
        if let Some(gone) = error.downcast_ref::<SourceGone>() {
            Self::SourceGone(gone.clone())
        } else if let Some(space) = error.downcast_ref::<NotEnoughSpace>() {
            Self::NoSpace(*space)
        } else if let Some(gone) = error.downcast_ref::<LibraryGone>() {
            Self::LibraryGone(gone.clone())
        } else if let Some(found) = error.downcast_ref::<ExportFound>() {
            Self::Export(found.clone())
        } else {
            Self::Other(error.to_string())
        }
    }
}

impl From<FolderAlbumError> for ImportFailure {
    fn from(error: FolderAlbumError) -> Self {
        Self::Folder(Arc::new(error))
    }
}

/// What a session has to tell. Sent from its thread, in the order things happened.
#[derive(Debug)]
pub enum Event {
    /// A verdict or an undo is on disk.
    Saved {
        /// Its serial.
        serial: u64,
        /// What is on disk now of every photo it was about: the members of a stack that the pass never
        /// loaded, and those that could not be changed, included.
        stored: Vec<Stored>,
        /// Photos this device may not change.
        refused: Vec<Refused>,
    },
    /// The write of a verdict or an undo stopped. A flag may be on disk all the same: one of a batch
    /// before the one that failed, or one whose photo was written and only the index was not.
    NotSaved {
        /// Its serial.
        serial: u64,
        /// What is on disk now of every photo it was about. Empty when it was refused before
        /// anything was written.
        stored: Vec<Stored>,
        /// What stopped it.
        error: WriteError,
    },
    /// A sweep is over.
    Swept {
        /// The photos that are in the trash now.
        ids: Vec<Uuid>,
        /// Photos this device may not change, and files that did not go with their photo.
        refused: Vec<Refused>,
        /// What stopped it before the end.
        error: Option<WriteError>,
    },
    /// The files of an import were found, and none is read yet. This counts all of them as to be
    /// imported: a duplicate shows when the import comes to it.
    ImportPlanned(PlanCounts),
    /// How far the import is.
    ImportProgress(ImportProgressEvent),
    /// The import is over, and another can start.
    ImportFinished {
        /// What became of each file, or why it stopped.
        outcome: Result<ImportExecutionSummary, ImportFailure>,
        /// Whether it was cancelled. What it imported before stays.
        cancelled: bool,
    },
    /// Of an edit folder.
    EditFolder(edit_folder::Told),
    /// How far the making of missing pictures is.
    PicturesProgress(MissingEvent),
    /// The making of missing pictures is over, and another job can start.
    PicturesMade {
        /// What was made and what was not, or what stopped it. What was made before stays.
        outcome: Result<MissingDerivatives, LifecycleError>,
        /// Whether it was cancelled.
        cancelled: bool,
    },
    /// The session is over and the library closed. The last event, sent after a crash of the thread
    /// too: a write without an outcome by now was not reported saved.
    Ended,
}

type Task = Box<dyn FnOnce(&mut Workspace) + Send>;

enum Job {
    Flag { verdict: Verdict, confirmed: bool },
    Undo(Undo),
    Sweep(Sweep),
    Run(Task),
    Import(Box<Import>, CancellationToken),
    Planned(Box<Result<Planned, ImportFailure>>, CancellationToken),
    EditFolder(edit_folder::Run, CancellationToken),
    MakePictures(WantedFirst, NoteSent, CancellationToken),
    Close,
}

/// Says which photos somebody waits for, the most urgent first.
type WantedFirst = Box<dyn Fn() -> Vec<Uuid> + Send>;

/// Tells the library which photos were sent.
type NoteSent = Box<dyn FnOnce(&Workspace) + Send>;

impl Job {
    /// Whether it lets others use the library meanwhile, and so cannot be done within another such.
    const fn is_run(&self) -> bool {
        matches!(
            self,
            Self::Import(..) | Self::Planned(..) | Self::EditFolder(..) | Self::MakePictures(..)
        )
    }
}

/// Rejects to move to the trash.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sweep {
    /// The photos. One that is no reject any more by the time it is done stays.
    pub ids: Vec<Uuid>,
    /// For how many days, or `None` for each album's own.
    pub retain_days: Option<i64>,
    /// Whether the user agreed to more than [`BULK_CAP`].
    pub confirmed: bool,
}

struct Planned {
    plan: ImportActionPlan,
    /// What the sidecars of a Capsule export among the sources say of the files beside them.
    source: SourceMetadataIndex,
    config: ImportConfig,
}

/// The token of the import or the edit folder that runs, or that of the making of pictures.
type Running = Arc<Mutex<Option<CancellationToken>>>;

fn lock(running: &Running) -> MutexGuard<'_, Option<CancellationToken>> {
    // The value is one word, whole whatever thread died.
    running.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An open library, and the thread that owns it.
///
/// Dropping it cancels an import, a run of an edit folder or the making of pictures, writes what was asked before, and waits for that.
pub struct Session {
    jobs: Sender<Job>,
    running: Running,
    /// Gives way to what is in `running`, and so has a place of its own.
    pictures: Running,
    /// How many photos that lack a picture were found and are not done.
    pictures_left: Arc<AtomicUsize>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("busy", &lock(&self.running).is_some())
            .finish_non_exhaustive()
    }
}

impl Session {
    /// Hand `workspace` to a thread of its own. `on_event` is called there, so it should pass the
    /// event on and return.
    ///
    /// # Errors
    ///
    /// The system gave no thread.
    pub fn start(
        workspace: Workspace,
        on_event: impl Fn(Event) + Send + 'static,
    ) -> std::io::Result<Self> {
        Self::start_capped(workspace, BULK_CAP, on_event)
    }

    /// [`start`](Self::start) with another number than [`BULK_CAP`], for a test with few photos.
    fn start_capped(
        workspace: Workspace,
        cap: usize,
        on_event: impl Fn(Event) + Send + 'static,
    ) -> std::io::Result<Self> {
        let (jobs, inbox) = channel();
        let (running, pictures) = (Running::default(), Running::default());
        let pictures_left = Arc::new(AtomicUsize::new(0));
        let worker = Worker {
            planner: jobs.clone(),
            running: Arc::clone(&running),
            pictures: Arc::clone(&pictures),
            pictures_left: Arc::clone(&pictures_left),
            desk: Desk {
                inbox,
                queue: VecDeque::new(),
                written: HashMap::new(),
                cap,
                closing: false,
            },
            emit: Box::new(on_event),
        };
        let thread = thread::Builder::new()
            .name("capsule-library".to_owned())
            .spawn(move || worker.run(workspace))?;
        Ok(Self {
            jobs,
            running,
            pictures,
            pictures_left,
            thread: Some(thread),
        })
    }

    fn send(&self, job: Job) -> Result<(), Ended> {
        self.jobs.send(job).map_err(|_| Ended)
    }

    /// Write a verdict. A stack is flagged whole but for its members that are hidden or in the trash,
    /// as `capsule cull` does it. Stars are given to the targets alone. `confirmed` is the user's word for more than [`BULK_CAP`] photos.
    ///
    /// # Errors
    ///
    /// [`Ended`].
    pub fn flag(&self, verdict: Verdict, confirmed: bool) -> Result<(), Ended> {
        self.send(Job::Flag { verdict, confirmed })
    }

    /// Put back the flags or the stars a verdict replaced. One that was changed since is left alone.
    ///
    /// # Errors
    ///
    /// [`Ended`].
    pub fn undo(&self, undo: Undo) -> Result<(), Ended> {
        self.send(Job::Undo(undo))
    }

    /// Move rejects to the trash.
    ///
    /// # Errors
    ///
    /// [`Ended`].
    pub fn sweep(&self, sweep: Sweep) -> Result<(), Ended> {
        self.send(Job::Sweep(sweep))
    }

    /// Do anything else with the library, in turn: read a catalogue, collect the sources of a
    /// preview. The answer goes wherever `task` sends it.
    ///
    /// # Errors
    ///
    /// [`Ended`].
    pub fn run(&self, task: impl FnOnce(&mut Workspace) + Send + 'static) -> Result<(), Ended> {
        self.send(Job::Run(Box::new(task)))
    }

    /// Import files while the session goes on. One import at a time; the token cancels it.
    ///
    /// # Errors
    ///
    /// [`ImportRefused`].
    pub fn import(&self, import: Import) -> Result<CancellationToken, ImportRefused> {
        self.begin(|token| Job::Import(Box::new(import), token))
    }

    /// Send photos to an edit folder, or collect from one, while the session goes on. One run at a
    /// time, and none during an import; the token stops it.
    ///
    /// # Errors
    ///
    /// [`ImportRefused`].
    pub fn edit_folder(&self, run: edit_folder::Run) -> Result<CancellationToken, ImportRefused> {
        self.begin(|token| Job::EditFolder(run, token))
    }

    /// Make the thumbnails and previews the library does not have, as `capsule library previews`
    /// does, while the session goes on. `first` says every few photos which somebody waits for, the
    /// most urgent first. `note_sent` tells the library which photos have left it by what is known
    /// outside of it ([`Workspace::note_sent`]), before anything is looked at: a second chain of
    /// manifests for one of them would be refused by everyone who has the first. Not beside an import
    /// or an edit folder, and one that is begun meanwhile stops it. The token does too.
    ///
    /// # Errors
    ///
    /// [`ImportRefused`].
    pub fn make_pictures(
        &self,
        first: impl Fn() -> Vec<Uuid> + Send + 'static,
        note_sent: impl FnOnce(&Workspace) + Send + 'static,
    ) -> Result<CancellationToken, ImportRefused> {
        let running = lock(&self.running);
        let mut pictures = lock(&self.pictures);
        if running.is_some() || pictures.is_some() {
            return Err(ImportRefused::Running);
        }
        let token = CancellationToken::new();
        let (first, note_sent) = (Box::new(first), Box::new(note_sent));
        self.send(Job::MakePictures(first, note_sent, token.clone()))?;
        *pictures = Some(token.clone());
        Ok(token)
    }

    /// Whether a photo without a picture may be read just now, which can take a moment to end.
    #[must_use]
    pub fn is_reading_for_pictures(&self) -> bool {
        self.pictures_left.load(Ordering::Relaxed) > 0
    }

    fn begin(
        &self,
        job: impl FnOnce(CancellationToken) -> Job,
    ) -> Result<CancellationToken, ImportRefused> {
        let mut running = lock(&self.running);
        if running.is_some() {
            return Err(ImportRefused::Running);
        }
        let token = CancellationToken::new();
        self.send(job(token.clone()))?;
        *running = Some(token.clone());
        if let Some(pictures) = lock(&self.pictures).as_ref() {
            tracing::debug!("session: the making of pictures gives way");
            pictures.cancel();
        }
        Ok(token)
    }

    /// End the session: what dropping it does, by name.
    pub fn close(self) {
        drop(self);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        for running in [&self.running, &self.pictures] {
            if let Some(token) = lock(running).as_ref() {
                token.cancel();
            }
        }
        // It ended by itself otherwise.
        let _ = self.send(Job::Close);
        if let Some(thread) = self.thread.take() {
            // The last handle was dropped by an event handler: the thread cannot wait for itself.
            if thread.thread().id() != thread::current().id() && thread.join().is_err() {
                tracing::error!("session: the library thread panicked");
            }
        }
    }
}

type Emit = dyn Fn(Event) + Send;

struct Worker {
    /// Where the planning thread sends its plan.
    planner: Sender<Job>,
    running: Running,
    pictures: Running,
    pictures_left: Arc<AtomicUsize>,
    desk: Desk,
    emit: Box<Emit>,
}

/// What was asked, and what is remembered to undo it.
struct Desk {
    inbox: Receiver<Job>,
    /// Taken from the inbox and not done yet.
    queue: VecDeque<Job>,
    /// What each verdict changed, by its serial.
    written: HashMap<u64, Vec<Stored>>,
    /// How many photos may change without a word from the user.
    cap: usize,
    closing: bool,
}

/// How many photos are left to make pictures of. None once the session is over, however it ends.
struct Left(Arc<AtomicUsize>);

impl Drop for Left {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Relaxed);
    }
}

/// Says that the session is over, however it ends.
struct Farewell(Box<Emit>);

impl Drop for Farewell {
    fn drop(&mut self) {
        tracing::info!("session: ended");
        (self.0)(Event::Ended);
    }
}

impl Worker {
    fn run(self, workspace: Workspace) {
        let Self {
            planner,
            running,
            pictures,
            pictures_left,
            mut desk,
            emit,
        } = self;
        let farewell = Farewell(emit);
        let emit = &*farewell.0;
        // Before `farewell` speaks: whoever hears it asks whether a photo is still being read.
        let pictures_left = Left(pictures_left);
        // After `farewell`, so the library is closed when that speaks.
        let mut ws = workspace;
        tracing::info!(library = %ws.root().display(), "session: started");
        while !desk.closing {
            let Some(job) = desk.next() else { break };
            match job {
                Job::Import(import, token) => {
                    if let Err(reason) = start_planning(&ws, *import, &token, &planner) {
                        finish_import(&running, emit, Err(reason), &token);
                    }
                }
                Job::Planned(planned, token) => {
                    let outcome = (*planned)
                        .and_then(|planned| import(&mut ws, &planned, &token, &mut desk, emit));
                    finish_import(&running, emit, outcome, &token);
                }
                Job::EditFolder(run, token) => {
                    let tell = |far| emit(Event::EditFolder(edit_folder::Told::Far(far)));
                    let mut beside = Beside {
                        desk: &mut desk,
                        emit,
                    };
                    let done = edit_folder::execute(&mut ws, &run, &token, &mut beside, &tell);
                    if let Err(error) = &done {
                        tracing::error!(%error, "session: the edit folder failed");
                    }
                    // Before the event, so that a client that hears it can start the next.
                    lock(&running).take();
                    emit(Event::EditFolder(edit_folder::Told::Done(done)));
                }
                Job::MakePictures(first, note_sent, token) => {
                    note_sent(&ws);
                    let mut beside = Beside {
                        desk: &mut desk,
                        emit,
                    };
                    let tell = |far| {
                        match far {
                            MissingEvent::Found(found) => {
                                pictures_left.0.store(found, Ordering::Relaxed);
                            }
                            MissingEvent::Done(_) => {
                                pictures_left.0.fetch_sub(1, Ordering::Relaxed);
                            }
                        }
                        emit(Event::PicturesProgress(far));
                    };
                    let outcome = ws.make_missing_beside(&mut beside, &first, &token, tell);
                    if let Err(error) = &outcome {
                        tracing::error!(%error, "session: the missing pictures were not made");
                    }
                    // Before the event, so that a client that hears it can start the next.
                    pictures_left.0.store(0, Ordering::Relaxed);
                    lock(&pictures).take();
                    emit(Event::PicturesMade {
                        outcome,
                        cancelled: token.is_cancelled(),
                    });
                }
                job => desk.serve(job, &mut ws, emit),
            }
        }
        // An import that is still planning: its plan will find nobody.
        let planning = lock(&running).take();
        if let Some(token) = planning {
            emit(Event::ImportFinished {
                outcome: Ok(ImportExecutionSummary::default()),
                cancelled: token.is_cancelled(),
            });
        }
    }
}

/// Look whether every one of `sources` is there, which can take a while on a network share. The scan
/// takes one that is not for a file that cannot be read, and the import would be over with nothing
/// imported and nothing to go on with.
///
/// # Errors
///
/// The first that is not.
pub fn all_there(sources: &[PathBuf]) -> Result<(), SourceGone> {
    for source in sources {
        if let Err(error) = std::fs::metadata(source)
            // It is there, whoever may read it.
            && error.kind() != ErrorKind::PermissionDenied
        {
            tracing::error!(source = %source.display(), %error, "import: a source is not there");
            return Err(SourceGone(source.clone(), None));
        }
    }
    Ok(())
}

/// Read and plan the files on a thread of their own: it hashes every one of them, which takes hours
/// for a large collection.
fn start_planning(
    ws: &Workspace,
    import: Import,
    token: &CancellationToken,
    planner: &Sender<Job>,
) -> Result<(), ImportFailure> {
    let Import {
        sources,
        exclusions,
        foreign,
        album,
        folders_as_albums,
        skip_unchanged,
        mut config,
    } = import;
    config.album = ws.default_albums(&DefaultAlbumContext {
        explicit_pick: album,
        ..DefaultAlbumContext::default()
    });
    let albums = ws.albums();
    let records = ImportRecords::of(ws.root());
    let other = |error: &dyn std::error::Error| ImportFailure::Other(error.to_string());
    let index = ws.index_reader().map_err(|error| other(&error))?;
    tracing::info!(
        sources = sources.len(),
        folders_as_albums,
        skip_unchanged,
        "session: import planning"
    );
    plan_apart(token, planner, move || {
        all_there(&sources).map_err(ImportFailure::SourceGone)?;
        let (scan, source) = scan_paths_watched(&sources, &exclusions, foreign, &config.progress)?;
        tracing::info!(
            candidates = scan.candidates.len(),
            covered_files = source.len(),
            "session: import scanned"
        );
        if folders_as_albums {
            config.folders = Some(FolderAlbums::new(&scan, &sources, &albums)?);
        }
        if skip_unchanged {
            config.known = records.known_sources().map_err(|error| other(&error))?;
        }
        let plan = plan(&scan, &index, &config)?;
        Ok(Planned {
            plan,
            source,
            config,
        })
    })
}

/// Run `read` on a thread of its own and send the session what it gives. A crash of it is sent as an
/// error: without an answer the import would count as running for as long as the session lives.
fn plan_apart(
    token: &CancellationToken,
    planner: &Sender<Job>,
    read: impl FnOnce() -> Result<Planned, ImportFailure> + Send + 'static,
) -> Result<(), ImportFailure> {
    let (planner, token) = (planner.clone(), token.clone());
    let work = move || {
        // Nothing `read` had is used after a crash.
        let planned = catch_unwind(AssertUnwindSafe(read)).unwrap_or_else(|_| {
            tracing::error!("session: the planning of an import crashed");
            let crashed = "the planning of the import crashed".to_owned();
            Err(ImportFailure::Other(crashed))
        });
        // The session may be over.
        let _ = planner.send(Job::Planned(Box::new(planned), token));
    };
    let thread = thread::Builder::new().name("capsule-import-plan".to_owned());
    let started = thread.spawn(work);
    started.map_err(|error| ImportFailure::Other(error.to_string()))?;
    Ok(())
}

fn import(
    ws: &mut Workspace,
    planned: &Planned,
    token: &CancellationToken,
    desk: &mut Desk,
    emit: &Emit,
) -> Result<ImportExecutionSummary, ImportFailure> {
    if token.is_cancelled() {
        return Ok(ImportExecutionSummary::default());
    }
    emit(Event::ImportPlanned(planned.plan.counts.clone()));
    let summary = execute_beside(
        &planned.plan,
        ws,
        &planned.config,
        &planned.source,
        |progress| emit(Event::ImportProgress(progress)),
        token,
        &mut Beside { desk, emit },
    )?;
    Ok(summary)
}

fn finish_import(
    running: &Running,
    emit: &Emit,
    outcome: Result<ImportExecutionSummary, ImportFailure>,
    token: &CancellationToken,
) {
    match &outcome {
        Ok(summary) => {
            tracing::info!(imported = summary.imported_count(), "session: import over");
        }
        Err(error) => tracing::error!(%error, "session: import failed"),
    }
    // Before the event, so that a client that hears it can start the next.
    lock(running).take();
    emit(Event::ImportFinished {
        outcome,
        cancelled: token.is_cancelled(),
    });
}

/// The desk, served between the files of an import or of an edit folder.
struct Beside<'a> {
    desk: &'a mut Desk,
    emit: &'a Emit,
}

impl Interlude for Beside<'_> {
    fn waiting(&mut self) -> bool {
        self.desk.collect();
        !self.desk.closing && self.desk.queue.front().is_some_and(|job| !job.is_run())
    }

    fn serve(&mut self, workspace: &mut Workspace) {
        while !self.desk.closing
            && let Some(job) = self.desk.queue.pop_front_if(|job| !job.is_run())
        {
            self.desk.serve(job, workspace, self.emit);
        }
    }
}

impl Company for Beside<'_> {
    fn pass_time(&mut self, workspace: &mut Workspace, time: Duration, stop: &CancellationToken) {
        /// How long a stop can go unnoticed.
        const LOOK: Duration = Duration::from_millis(100);
        let began = Instant::now();
        while let Some(left) = time.checked_sub(began.elapsed())
            && !left.is_zero()
            && !stop.is_cancelled()
            && !self.desk.closing
        {
            match self.desk.inbox.recv_timeout(left.min(LOOK)) {
                Ok(job) => {
                    self.desk.queue.push_back(job);
                    self.serve(workspace);
                }
                Err(RecvTimeoutError::Timeout) => {}
                // Nobody is left to ask for anything, or to hear of this.
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

impl Desk {
    /// The next job, waiting for one.
    fn next(&mut self) -> Option<Job> {
        self.queue.pop_front().or_else(|| self.inbox.recv().ok())
    }

    /// Take in what was asked, without waiting.
    fn collect(&mut self) {
        self.queue.extend(self.inbox.try_iter());
    }

    fn cap_if(&self, confirmed: bool) -> usize {
        if confirmed { usize::MAX } else { self.cap }
    }

    fn serve(&mut self, job: Job, ws: &mut Workspace, emit: &Emit) {
        match job {
            Job::Flag { verdict, confirmed } => {
                let outcome = decide(ws, &verdict, self.cap_if(confirmed));
                // Of a write that failed too: what it changed is there to be undone.
                let stored = match &outcome {
                    Ok((stored, _)) => stored,
                    Err(stopped) => &stopped.stored,
                };
                let changed = stored.iter().filter(|photo| photo.is_changed());
                self.written
                    .insert(verdict.serial, changed.copied().collect());
                report(verdict.serial, outcome, emit);
            }
            Job::Undo(undo) => {
                // A verdict that was never written left nothing to put back.
                let written = self.written.get(&undo.of).map_or(&[][..], Vec::as_slice);
                let outcome = put_back(ws, &undo, written);
                // One that left a photo out can be asked for again.
                if matches!(&outcome, Ok((_, refused)) if refused.is_empty()) {
                    self.written.remove(&undo.of);
                }
                report(undo.serial, outcome, emit);
            }
            Job::Sweep(asked) => emit(sweep(ws, &asked, self.cap_if(asked.confirmed))),
            Job::Run(task) => task(ws),
            Job::Close => self.closing = true,
            // `Worker::run` takes all of them, and `Beside` leaves them to it.
            Job::Import(..) | Job::Planned(..) | Job::EditFolder(..) | Job::MakePictures(..) => {
                tracing::error!("session: a run inside another was left out");
            }
        }
    }
}

type Outcome = Result<(Vec<Stored>, Vec<Refused>), Stopped>;

/// A write that failed, and the flags on disk after it.
struct Stopped {
    error: WriteError,
    stored: Vec<Stored>,
}

impl<E: Into<WriteError>> From<E> for Stopped {
    /// Refused before anything was written.
    fn from(error: E) -> Self {
        Self {
            error: error.into(),
            stored: Vec::new(),
        }
    }
}

fn report(serial: u64, outcome: Outcome, emit: &Emit) {
    emit(match outcome {
        Ok((stored, refused)) => {
            tracing::info!(
                serial,
                photos = stored.len(),
                refused = refused.len(),
                "session: decision saved"
            );
            Event::Saved {
                serial,
                stored,
                refused,
            }
        }
        Err(Stopped { error, stored }) => {
            let changed = stored.iter().filter(|photo| photo.is_changed());
            tracing::warn!(serial, changed = changed.count(), %error, "session: decision not saved");
            Event::NotSaved {
                serial,
                stored,
                error,
            }
        }
    });
}

/// Refuse more `changes` than `cap`.
fn within_cap(changes: usize, cap: usize) -> Result<(), WriteError> {
    if changes > cap {
        return Err(WriteError::OverCap { changes });
    }
    Ok(())
}

/// What to write: flags, stars, or both.
#[derive(Default)]
struct Change {
    flags: BTreeMap<Uuid, CullFlag>,
    stars: BTreeMap<Uuid, u8>,
}

impl Change {
    fn len(&self) -> usize {
        self.flags.len() + self.stars.len()
    }
}

/// What the photo has on disk.
fn grade(ws: &Workspace, id: &Uuid) -> Grade {
    let stars = ws.asset(id).and_then(|a| a.sidecar.rating.get().copied());
    Grade {
        flag: ws.cull_flag(id),
        stars: stars.unwrap_or_default(),
    }
}

/// Write `change`, and tell what is on disk then of its photos and of `about`, also when the write
/// fails.
fn write(
    ws: &mut Workspace,
    change: &Change,
    about: impl IntoIterator<Item = Uuid>,
) -> Result<Vec<Stored>, Stopped> {
    let written = change.flags.keys().chain(change.stars.keys()).copied();
    let about: BTreeSet<Uuid> = about.into_iter().chain(written).collect();
    let before: Vec<(Uuid, Grade)> = about.into_iter().map(|id| (id, grade(ws, &id))).collect();
    let mut done = Ok(());
    if !change.flags.is_empty() {
        done = ws.write_cull(&change.flags, |_| {});
    }
    if done.is_ok() && !change.stars.is_empty() {
        done = ws.write_ratings(&change.stars, |_| {});
    }
    // The workspace holds what is on disk: it takes a photo over once its files are written, and
    // before the index is, which may fail.
    let now = before.into_iter().map(|(asset_id, before)| Stored {
        asset_id,
        before,
        now: grade(ws, &asset_id),
    });
    let stored = now.collect();
    match done {
        Ok(()) => Ok(stored),
        Err(error) => Err(Stopped {
            error: error.into(),
            stored,
        }),
    }
}

fn decide(ws: &mut Workspace, verdict: &Verdict, cap: usize) -> Outcome {
    if let Some(id) = verdict.targets.iter().find(|id| ws.asset(id).is_none()) {
        return Err(LifecycleError::NotFound(format!("asset {id}")).into());
    }
    let stacks: HashSet<Uuid> = verdict.stacks.iter().copied().collect();
    let is_whole = |id: &Uuid| {
        let asset = ws.asset(id);
        let stack = asset.and_then(|asset| asset.sidecar.stack_membership.get()?.as_ref());
        stack.is_some_and(|stack| stacks.contains(&stack.stack_id))
    };
    // Those apart are flagged without the rest of a stack that is open.
    let (whole, apart): (Vec<Uuid>, Vec<Uuid>) =
        verdict.targets.iter().partition(|id| is_whole(id));
    let differs = |id: &Uuid| {
        let has = grade(ws, id);
        !ws.is_trashed(id) && has.with(verdict.give) != has
    };
    let apart = apart.into_iter().filter(differs);
    let (mut ids, mut refused) = ws.split_editable(apart);
    let mut change = Change::default();
    match verdict.give {
        Give::Flag(flag) => {
            if !whole.is_empty() {
                let plan = ws.plan_cull(&whole, &BTreeSet::new(), flag, true)?;
                ids.extend(plan.changes.iter().map(|change| change.asset_id));
                refused.extend(plan.uneditable);
            }
            change.flags = ids.into_iter().map(|id| (id, flag)).collect();
        }
        Give::Stars(stars) => change.stars = ids.into_iter().map(|id| (id, stars)).collect(),
    }
    within_cap(change.len(), cap)?;
    let refused: Vec<Refused> = refused.into_iter().map(Refused::from).collect();
    let refused_ids = refused.iter().map(|photo| photo.asset_id);
    let about = verdict.targets.iter().copied().chain(refused_ids);
    let stored = write(ws, &change, about)?;
    Ok((stored, refused))
}

fn put_back(ws: &mut Workspace, undo: &Undo, written: &[Stored]) -> Outcome {
    let live = written.iter().filter(|p| !ws.is_trashed(&p.asset_id));
    let (editable, refused) = ws.split_editable(live.map(|photo| photo.asset_id));
    let editable: BTreeSet<Uuid> = editable.into_iter().collect();
    let mut change = Change::default();
    for Stored {
        asset_id: id,
        before,
        now,
    } in written.iter().filter(|p| editable.contains(&p.asset_id))
    {
        let has = grade(ws, id);
        if before.flag != now.flag && has.flag == now.flag {
            change.flags.insert(*id, before.flag);
        }
        if before.stars != now.stars && has.stars == now.stars {
            change.stars.insert(*id, before.stars);
        }
    }
    let all = written.iter().map(|photo| photo.asset_id);
    let stored = write(ws, &change, undo.targets.iter().copied().chain(all))?;
    Ok((stored, refused.into_iter().map(Refused::from).collect()))
}

fn sweep(ws: &mut Workspace, asked: &Sweep, cap: usize) -> Event {
    let rejects = asked
        .ids
        .iter()
        .copied()
        .filter(|id| ws.cull_flag(id) == CullFlag::Reject && !ws.is_trashed(id));
    let rejects: BTreeSet<Uuid> = rejects.collect();
    let (rejects, refused) = ws.split_editable(rejects);
    let done = within_cap(rejects.len(), cap).and_then(|()| {
        ws.sweep(&rejects, asked.retain_days, |_| {})
            .map_err(WriteError::from)
    });
    // Asked of the workspace, because a batch that failed at the index is in the trash all the same.
    let mut ids = rejects;
    ids.retain(|id| ws.is_trashed(id));
    if let Err(error) = &done {
        tracing::warn!(swept = ids.len(), %error, "session: the sweep stopped");
    }
    let left = ws.left_behind(&ids).into_iter().map(Refused::from);
    let refused: Vec<Refused> = refused.into_iter().map(Refused::from).chain(left).collect();
    tracing::info!(swept = ids.len(), refused = refused.len(), "session: swept");
    Event::Swept {
        ids,
        refused,
        error: done.err(),
    }
}

#[cfg(test)]
mod tests;

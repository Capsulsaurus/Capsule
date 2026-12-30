//! An edit folder from an app: photos are sent to it, and what another program made there is
//! collected.
//!
//! What is written and what is matched is `capsule-library`'s ([`capsule_library::export::edit`]), as
//! for `capsule edit-folder`. A [`Session`] runs it beside the user's work. [`EditFolder`] is what an
//! app shows of it, as a value: which folder, how far a run is, and what the last one did.
//!
//! The rules are in [Export — Edit Folder](https://docs/design/export/#edit-folder).

use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

use capsule_library::export::edit::{
    Attend, Collected, EditError, Far as Collecting, Kind, Order, Sent, UnmatchedReason,
};
use capsule_library::export::{Event as Export, OriginalsHere, RefusalReason, Selection};
use capsule_library::import::{CancellationToken, Interlude};
use capsule_library::library::tmp_path;
use capsule_library::lifecycle::{Places, Workspace};
use capsule_library::places::Languages;
use directories::ProjectDirs;
use thiserror::Error;
use uuid::Uuid;

use crate::session::{ImportRefused, Session};

/// How long a collect watches for files that are still written.
pub const SETTLE: Duration = Duration::from_secs(3);

/// What to do with an edit folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Task {
    /// Send these photos, and no other of their stacks.
    Send(Vec<Uuid>),
    /// Say what a collect would take, and take nothing.
    Check,
    /// Take what came back.
    Collect,
}

/// Which of them it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    /// [`Task::Send`].
    Send,
    /// [`Task::Check`].
    Check,
    /// [`Task::Collect`].
    Collect,
}

impl Task {
    /// Which it is.
    #[must_use]
    pub const fn which(&self) -> Which {
        match self {
            Self::Send(_) => Which::Send,
            Self::Check => Which::Check,
            Self::Collect => Which::Collect,
        }
    }
}

/// A task, and the folder it is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// The edit folder.
    pub folder: PathBuf,
    /// What to do.
    pub task: Task,
    /// How long to watch for files that are still written.
    pub settle: Duration,
}

/// How far a run is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Far {
    /// The files that are done with.
    pub files: u64,
    /// All of them.
    pub total_files: u64,
    /// The bytes that are done with.
    pub bytes: u64,
    /// All of them.
    pub total_bytes: u64,
}

/// What a session tells of a run.
#[derive(Debug)]
pub enum Told {
    /// How far it is.
    Far(Far),
    /// It is over, and another can start.
    Done(Result<Report, EditError>),
}

// ── What a run did ───────────────────────────────────────────────────────────

/// Something a report counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tally {
    /// Files written to the folder.
    Sent,
    /// Photos that were in the folder before.
    AlreadyThere,
    /// Finished pictures.
    Pictures,
    /// Photos that came back with other bytes, kept beside the original.
    Changed,
    /// Files attached to a photo.
    Attached,
    /// Files that are as they were.
    Unchanged,
    /// Files that the library had already.
    AlreadyHeld,
    /// Files that the user deleted from the library for good, which do not come back.
    Deleted,
    /// What was asked for and was not done.
    Left,
}

/// A file that was collected, or would be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Taken {
    /// Its path in the folder.
    pub path: String,
    /// What it is.
    pub kind: Kind,
    /// The name of the photo it is of.
    pub photo: String,
}

/// Why something was left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// It is still written. The next collect takes it.
    Unfinished,
    /// It belongs to no photo.
    Unmatched(UnmatchedReason),
    /// The photo may not leave.
    Refused(RefusalReason),
    /// It could not be copied or read, for this reason in English.
    Failed(String),
    /// A file attached to a photo has other bytes in the folder than in the library, and stays.
    Differs,
}

/// A file or a photo that was left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Left {
    /// Its path in the folder, or the photo's name.
    pub name: String,
    /// Why.
    pub why: Why,
}

/// What a run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// Which it was.
    pub which: Which,
    /// Whether it was not stopped. The same task goes on with one that was.
    pub is_finished: bool,
    /// How much there is of each thing, without what there is none of.
    pub counts: Vec<(Tally, usize)>,
    /// What came back.
    pub taken: Vec<Taken>,
    /// What was left.
    pub left: Vec<Left>,
}

impl Report {
    /// Whether the library has something now that it did not have before.
    #[must_use]
    pub fn has_new(&self) -> bool {
        self.which == Which::Collect && !self.taken.is_empty()
    }

    fn new(
        which: Which,
        is_finished: bool,
        counts: impl IntoIterator<Item = (Tally, usize)>,
        taken: Vec<Taken>,
        left: Vec<Left>,
    ) -> Self {
        let counts = counts.into_iter().chain([(Tally::Left, left.len())]);
        Self {
            which,
            is_finished,
            counts: counts.filter(|(_, count)| *count > 0).collect(),
            taken,
            left,
        }
    }

    fn of_sent(ws: &Workspace, sent: Sent) -> Self {
        let refused = sent.refused.into_iter().map(|refusal| Left {
            name: name_of(ws, &refusal.asset),
            why: Why::Refused(refusal.reason),
        });
        let failed = sent.failed.into_iter().map(|failure| Left {
            name: name_of(ws, &failure.asset),
            why: Why::Failed(failure.reason),
        });
        let differing = sent.differing.into_iter().map(|name| Left {
            name,
            why: Why::Differs,
        });
        let left = refused.chain(failed).chain(differing).collect();
        let counts = [
            (Tally::Sent, sent.written.len()),
            (Tally::AlreadyThere, sent.already_there),
        ];
        Self::new(Which::Send, sent.finished, counts, Vec::new(), left)
    }

    fn of_collected(ws: &Workspace, collected: Collected) -> Self {
        let which = if collected.dry_run {
            Which::Check
        } else {
            Which::Collect
        };
        let taken: Vec<Taken> = collected
            .collected
            .into_iter()
            .map(|file| Taken {
                path: file.path,
                kind: file.kind,
                photo: name_of(ws, &file.photo),
            })
            .collect();
        let of = |kind| taken.iter().filter(|file| file.kind == kind).count();
        let counts = [
            (Tally::Pictures, of(Kind::Picture)),
            (Tally::Changed, of(Kind::ChangedPhoto)),
            (Tally::Attached, of(Kind::Attached)),
            (Tally::Unchanged, collected.unchanged),
            (Tally::AlreadyHeld, collected.already_held),
            (Tally::Deleted, collected.deleted.len()),
        ];
        let unfinished = collected.unfinished.into_iter().map(|name| Left {
            name,
            why: Why::Unfinished,
        });
        let unmatched = collected.unmatched.into_iter().map(|file| Left {
            name: file.path,
            why: Why::Unmatched(file.reason),
        });
        let failed = collected.failed.into_iter().map(|file| Left {
            name: file.path,
            why: Why::Failed(file.reason),
        });
        let left = unfinished.chain(unmatched).chain(failed).collect();
        Self::new(which, collected.finished, counts, taken, left)
    }
}

/// What the user calls the photo: the name it was imported with.
fn name_of(ws: &Workspace, asset: &Uuid) -> String {
    let name = ws
        .asset(asset)
        .and_then(|asset| asset.sidecar.original_filename.clone());
    name.unwrap_or_else(|| asset.to_string())
}

// ── The run, on the session's thread ─────────────────────────────────────────

/// The rest of the session's work, which goes on during a run.
pub(crate) trait Company: Interlude {
    /// Do that work for `time`, or until `stop`.
    fn pass_time(&mut self, workspace: &mut Workspace, time: Duration, stop: &CancellationToken);
}

/// Do what `run` asks for. `tell` hears how far it is.
#[tracing::instrument(skip_all, fields(which = ?run.task.which()))]
pub(crate) fn execute(
    ws: &mut Workspace,
    run: &Run,
    stop: &CancellationToken,
    company: &mut dyn Company,
    tell: &dyn Fn(Far),
) -> Result<Report, EditError> {
    match &run.task {
        Task::Send(photos) => {
            let sent = send(ws, &run.folder, photos, stop, company, tell)?;
            Ok(Report::of_sent(ws, sent))
        }
        task => {
            let mut attendant = Attendant {
                settle: run.settle,
                stop,
                company,
                tell,
            };
            let is_check = *task == Task::Check;
            let collected = ws.collect_edits_beside(&run.folder, is_check, &mut attendant)?;
            Ok(Report::of_collected(ws, collected))
        }
    }
}

fn send(
    ws: &mut Workspace,
    folder: &Path,
    photos: &[Uuid],
    stop: &CancellationToken,
    company: &mut dyn Company,
    tell: &dyn Fn(Far),
) -> Result<Sent, EditError> {
    let order = Order {
        selection: Selection::Assets(photos.to_vec()),
        include_hidden: false,
        dry_run: false,
    };
    // The photos are named one by one, so no place is searched for.
    let languages = Languages::new::<&str>([]);
    let languages = languages.map_err(|error| EditError::Folder(io::Error::other(error)))?;
    let places = Places {
        finder: &(),
        languages: &languages,
    };
    let mut far = Far::default();
    let mut hear = |event: Export<'_>| {
        match event {
            Export::Planned { files, bytes, .. } => {
                (far.total_files, far.total_bytes) = (files as u64, bytes);
            }
            Export::Bytes { written } => far.bytes = written,
            Export::EntryFinished { .. } => far.files += 1,
            _ => {}
        }
        tell(far);
        go_on(stop)
    };
    let company: &mut dyn Interlude = company;
    ws.send_to_edit_beside(
        order,
        folder,
        places,
        &mut OriginalsHere,
        &mut hear,
        company,
    )
}

fn go_on(stop: &CancellationToken) -> ControlFlow<()> {
    if stop.is_cancelled() {
        ControlFlow::Break(())
    } else {
        ControlFlow::Continue(())
    }
}

struct Attendant<'a> {
    settle: Duration,
    stop: &'a CancellationToken,
    company: &'a mut dyn Company,
    tell: &'a dyn Fn(Far),
}

impl Attend for Attendant<'_> {
    fn settle(&mut self, workspace: &mut Workspace) {
        self.company.pass_time(workspace, self.settle, self.stop);
    }

    fn between(&mut self, workspace: &mut Workspace, far: Collecting) -> ControlFlow<()> {
        (self.tell)(Far {
            files: far.files as u64,
            total_files: far.total_files as u64,
            bytes: far.bytes,
            total_bytes: far.total_bytes,
        });
        if self.company.waiting() {
            self.company.serve(workspace);
        }
        go_on(self.stop)
    }
}

// ── What an app shows ────────────────────────────────────────────────────────

/// Which edit folder each library had last. It is this computer's, so it lies with the settings of the
/// user and not in the library.
#[derive(Debug, Clone)]
pub struct Memory {
    file: PathBuf,
}

impl Memory {
    /// One that is kept in `file`.
    #[must_use]
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self { file: file.into() }
    }

    /// The one of this user, or `None` on a system that has no place for settings.
    #[must_use]
    pub fn of_this_user() -> Option<Self> {
        let dirs = ProjectDirs::from("com", "Capsule", "Capsule CLI")?;
        Some(Self::new(dirs.config_dir().join("edit-folders.json")))
    }

    fn all(&self) -> BTreeMap<PathBuf, PathBuf> {
        match fs::read(&self.file) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                tracing::warn!(%error, "the noted edit folders cannot be read");
                BTreeMap::new()
            }),
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    tracing::warn!(%error, "the noted edit folders cannot be read");
                }
                BTreeMap::new()
            }
        }
    }

    fn keep(&self, library: &Path, folder: &Path) -> io::Result<()> {
        let mut all = self.all();
        all.insert(library.to_owned(), folder.to_owned());
        let bytes = serde_json::to_vec_pretty(&all)?;
        if let Some(dir) = self.file.parent() {
            fs::create_dir_all(dir)?;
        }
        let temporary = tmp_path(&self.file);
        fs::write(&temporary, bytes)?;
        fs::rename(&temporary, &self.file)
    }
}

/// Why a run did not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum Refused {
    /// No folder is chosen.
    #[error("no edit folder is chosen")]
    NoFolder,
    /// There is no photo to send.
    #[error("there is no photo to send")]
    NoPhoto,
    /// The session does something else, or is over.
    #[error(transparent)]
    Session(#[from] ImportRefused),
}

#[derive(Debug)]
struct Running {
    which: Which,
    stop: CancellationToken,
    far: Far,
}

/// The edit folder of an open library, as an app shows it.
#[derive(Debug)]
pub struct EditFolder {
    library: PathBuf,
    memory: Option<Memory>,
    folder: Option<PathBuf>,
    running: Option<Running>,
    last: Option<Result<Report, EditError>>,
    may_have_new: bool,
}

impl EditFolder {
    /// The one of the library at `library`, with the folder that `memory` has for it.
    #[must_use]
    pub fn new(library: &Path, memory: Option<Memory>) -> Self {
        // One library, whatever way it was reached.
        let library = library
            .canonicalize()
            .unwrap_or_else(|_| library.to_owned());
        let folder = memory.as_ref().and_then(|m| m.all().remove(&library));
        Self {
            library,
            memory,
            folder,
            running: None,
            last: None,
            may_have_new: false,
        }
    }

    /// The folder that is used.
    #[must_use]
    pub fn folder(&self) -> Option<&Path> {
        self.folder.as_deref()
    }

    /// Use `folder` from now on, and the next time the library is open too.
    pub fn choose(&mut self, folder: PathBuf) {
        if let Some(memory) = &self.memory
            && let Err(error) = memory.keep(&self.library, &folder)
        {
            // It is asked for again the next time, and nothing else is lost.
            tracing::warn!(%error, "the edit folder is not noted");
        }
        self.folder = Some(folder);
        self.last = None;
    }

    /// Have `session` do `task`. [`hear`](Self::hear) takes what it tells of it.
    ///
    /// # Errors
    ///
    /// [`Refused`].
    pub fn begin(&mut self, session: &Session, task: Task) -> Result<(), Refused> {
        let folder = self.folder.clone().ok_or(Refused::NoFolder)?;
        if matches!(&task, Task::Send(photos) if photos.is_empty()) {
            return Err(Refused::NoPhoto);
        }
        let which = task.which();
        let stop = session.edit_folder(Run {
            folder,
            task,
            settle: SETTLE,
        })?;
        self.last = None;
        self.running = Some(Running {
            which,
            stop,
            far: Far::default(),
        });
        Ok(())
    }

    /// Take in what the session told.
    pub fn hear(&mut self, told: Told) {
        match told {
            Told::Far(far) => {
                if let Some(running) = &mut self.running {
                    running.far = far;
                }
            }
            Told::Done(outcome) => {
                let which = self.running.take().map(|running| running.which);
                self.may_have_new = match &outcome {
                    Ok(report) => report.has_new(),
                    // Refused before anything was looked at.
                    Err(
                        EditError::NoRecord(_)
                        | EditError::BadRecord(_)
                        | EditError::InLibrary(_)
                        | EditError::Occupied(_),
                    ) => false,
                    // The pictures go in one after the other, and what fails can come after them.
                    Err(_) => which == Some(Which::Collect),
                };
                self.last = Some(outcome);
            }
        }
    }

    /// Whether the last run brought the library something new, or may have before it failed.
    #[must_use]
    pub const fn may_have_new(&self) -> bool {
        self.may_have_new
    }

    /// The session is over, so nothing more is told.
    pub fn lose_session(&mut self) {
        if let Some(running) = self.running.take() {
            self.may_have_new = running.which == Which::Collect;
            let error = io::Error::other("the library stopped working");
            self.last = Some(Err(EditError::Folder(error)));
        }
    }

    /// Stop what runs. A photo that is being copied is dropped, and a file that is being collected is
    /// collected first.
    pub fn stop(&self) {
        if let Some(running) = &self.running {
            running.stop.cancel();
        }
    }

    /// What runs, and how far it is.
    #[must_use]
    pub fn running(&self) -> Option<(Which, Far)> {
        let running = self.running.as_ref()?;
        Some((running.which, running.far))
    }

    /// Whether what runs was told to stop.
    #[must_use]
    pub fn is_stopping(&self) -> bool {
        let running = self.running.as_ref();
        running.is_some_and(|running| running.stop.is_cancelled())
    }

    /// What the last run did, or why it did not. `None` before the first, and while one runs.
    #[must_use]
    pub const fn last(&self) -> Option<&Result<Report, EditError>> {
        self.last.as_ref()
    }
}

#[cfg(test)]
mod tests;

//! Executing a plan (rules T1 to T4, M1 to M3 and R1 to R11).
//!
//! A file counts only once its bytes match the digest its asset was signed with, and it is out of
//! reach until then: in a folder under a temporary name, in an archive inside a part that has one.
//! An archive cannot take an entry back, so when one fails the part is written again without it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write as _};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use capsule_core::media::{StillFormat, render_still};
use jiff::Timestamp;
use jiff::tz::Offset;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::archive::{Archive, Digesting, Meta};
use super::document::{self, MANIFEST_FORMAT, Stripped};
use super::job::{FinishedPart, Job, Written};
use super::names::{MANIFEST, SUMS, local_time};
use super::options::Container;
use super::place::{begin, digest, discard, move_to_free_name, starts_with, step};
use super::plan::{Entry, Part, Plan, Refusal, RefusalReason, Renamed, Role};
use crate::decoder::SystemDecoder;
use crate::lifecycle::{AssetState, LifecycleError, Workspace};

/// How often at most a caller hears of bytes.
const BYTES_EVERY: Duration = Duration::from_millis(100);

/// An original, ready to be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Original {
    /// The library's own file.
    Here(PathBuf),
    /// A verified copy made for this export, which is removed once it is used.
    Fetched(PathBuf),
}

/// Why there is no original.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoOriginal {
    /// This one cannot be had, for the reason the report says. The export goes on without it.
    Asset(String),
    /// None can be had for now: the connection or the disk is at fault, and not the asset. The
    /// export stops and can be resumed.
    ForNow(String),
}

/// Where originals come from.
pub trait Originals {
    /// The original of `asset`, or why there is none. It is asked for again when an archive is
    /// written again.
    ///
    /// # Errors
    ///
    /// [`NoOriginal`].
    fn original(&mut self, workspace: &Workspace, asset: &Uuid) -> Result<Original, NoOriginal>;
}

/// The originals this device holds.
#[derive(Debug, Clone, Copy, Default)]
pub struct OriginalsHere;

impl Originals for OriginalsHere {
    fn original(&mut self, workspace: &Workspace, asset: &Uuid) -> Result<Original, NoOriginal> {
        workspace
            .original_path(asset)
            .filter(|_| workspace.has_original(asset))
            .map(Original::Here)
            .ok_or_else(|| NoOriginal::Asset("its original is not on this device".to_owned()))
    }
}

/// An asset that is not in the export although the plan had it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    /// The asset.
    pub asset: Uuid,
    /// Why.
    pub reason: String,
}

/// What happens during a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event<'a> {
    /// The run starts.
    Planned {
        /// The job.
        job: Uuid,
        /// How many files.
        files: usize,
        /// How many archives, or 1 for a folder.
        parts: usize,
        /// About how many bytes.
        bytes: u64,
    },
    /// A file is next.
    EntryStarted {
        /// Its path.
        path: &'a str,
    },
    /// Bytes were written; not said for each.
    Bytes {
        /// All of them so far.
        written: u64,
    },
    /// A file is done with.
    EntryFinished {
        /// Its path.
        path: &'a str,
        /// Why it is left out, if it is.
        failure: Option<&'a str>,
    },
    /// An archive is finished.
    PartFinished {
        /// Its file name.
        name: &'a str,
        /// Its size in bytes.
        bytes: u64,
        /// Its SHA-256.
        sha256: &'a str,
    },
    /// Everything is written.
    Finished {
        /// How many files.
        files: usize,
    },
}

/// A finished archive, as the report lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PartReport {
    /// Its file name.
    pub name: String,
    /// Its size.
    pub bytes: u64,
    /// Its SHA-256.
    pub sha256: String,
}

/// What a run did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExportReport {
    /// The job.
    pub job: Uuid,
    /// Where it wrote.
    pub destination: PathBuf,
    /// Whether it ran to its end. One that was stopped can be resumed.
    pub finished: bool,
    /// How many files of photos and their sidecars are written.
    pub files: usize,
    /// The archives.
    pub parts: Vec<PartReport>,
    /// How many files lack each thing that was stripped.
    pub stripped: BTreeMap<Stripped, usize>,
    /// What the reader of the search that chose the photos has to know: a part of it that matched
    /// nothing or was read as something else, and a scan that stopped early.
    pub search_remarks: Vec<String>,
    /// The originals that have another name than the one they were imported with.
    pub renamed: Vec<Renamed>,
    /// For how many photos Capsule's own XMP has a name that no other program looks for, because the
    /// user's files have the usual ones ([`Plan::xmp_aside`]).
    pub xmp_aside: usize,
    /// How many originals hold the place their camera wrote into them.
    pub with_embedded_location: usize,
    /// How many videos may hold one too, which nothing looked for.
    pub videos_unexamined: usize,
    /// What was left out from the start.
    pub refused: Vec<Refusal>,
    /// What went wrong on the way.
    pub failed: Vec<Failure>,
}

impl ExportReport {
    /// Whether everything asked for is there.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.finished && self.refused.is_empty() && self.failed.is_empty()
    }
}

/// Why a run ended early. The job is kept and can be resumed, except where noted.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// No file is in the plan. No job is kept.
    #[error("there is nothing to export")]
    Nothing,
    /// The destination has a file in it that the export would write over. A job that was running
    /// already is kept, and goes on once the file is out of the way.
    #[error("{0} is in the way; an export never writes over a file")]
    Occupied(PathBuf),
    /// The destination cannot be written.
    #[error("the destination cannot be written: {0}")]
    Destination(#[source] io::Error),
    /// Originals cannot be had for now.
    #[error("an original could not be fetched: {0}")]
    Unreachable(String),
    /// The library cannot keep the job.
    #[error("the export job cannot be kept: {0}")]
    Job(#[source] io::Error),
    /// The library could not be read.
    #[error(transparent)]
    Library(#[from] LifecycleError),
}

/// Why a file is not written.
enum Fault {
    /// Its asset's own fault. The bytes of it that are out already cannot be taken back.
    Asset(Failure),
    Destination(io::Error),
    Occupied(PathBuf),
    Unreachable(String),
    Job(io::Error),
    Stopped,
}

/// The file a job writes before it has its name.
fn partial(plan: &Plan) -> PathBuf {
    plan.destination
        .join(format!(".capsule-export-{}.partial", plan.id))
}

pub(super) fn remove_partial(plan: &Plan) {
    if let Err(error) = discard(&partial(plan)) {
        tracing::warn!(%error, "export: the unfinished file was not removed");
    }
}

/// The bytes of one file, before they are written.
enum Body {
    File(File, u64),
    Bytes(io::Cursor<Vec<u8>>),
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::File(file, _) => file.read(buf),
            Self::Bytes(bytes) => bytes.read(buf),
        }
    }
}

/// A file ready to be written.
struct Ready {
    body: Body,
    /// The digest an original must have.
    signed: Option<[u8; 32]>,
    /// The copy to remove afterwards.
    fetched: Option<PathBuf>,
    modified: Option<Timestamp>,
    local: Option<jiff::civil::DateTime>,
    head: Option<String>,
    stripped: Vec<Stripped>,
}

impl Drop for Ready {
    fn drop(&mut self) {
        if let Some(path) = &self.fetched
            && let Err(error) = fs::remove_file(path)
        {
            tracing::warn!(%error, "export: a fetched original was not removed");
        }
    }
}

/// What reads a body while it is written, and knows why the reading stopped.
struct Watched<'a, 'b> {
    body: &'a mut Body,
    digest: Sha256,
    length: u64,
    ended: bool,
    failed: Option<io::Error>,
    progress: &'a mut Progress<'b>,
}

impl Read for Watched<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.body.read(buf) {
            Ok(read) => {
                self.ended = read == 0 && !buf.is_empty();
                self.digest.update(&buf[..read]);
                self.length += read as u64;
                self.progress.wrote(read as u64);
                if self.progress.stopped {
                    return Err(io::Error::other("the export was stopped"));
                }
                Ok(read)
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Err(error),
            Err(error) => {
                let told = io::Error::new(error.kind(), "the source cannot be read");
                self.failed = Some(error);
                Err(told)
            }
        }
    }
}

/// Tells the caller, and hears when it wants to stop.
struct Progress<'a> {
    tell: &'a mut dyn FnMut(Event<'_>) -> ControlFlow<()>,
    written: u64,
    told: Instant,
    stopped: bool,
}

impl Progress<'_> {
    fn say(&mut self, event: Event<'_>) {
        if (self.tell)(event).is_break() {
            self.stopped = true;
        }
    }

    fn wrote(&mut self, bytes: u64) {
        self.written += bytes;
        if self.told.elapsed() >= BYTES_EVERY {
            self.told = Instant::now();
            self.say(Event::Bytes {
                written: self.written,
            });
        }
    }
}

/// `capsule-export.json`.
#[derive(Serialize)]
struct Manifest<'a> {
    format: &'static str,
    created: Timestamp,
    options: serde_json::Value,
    part: usize,
    parts: usize,
    entries: &'a [Written],
}

/// The manifest and the checksums of `entries`.
fn closing(plan: &Plan, at: usize, entries: &[Written]) -> [(&'static str, Vec<u8>); 2] {
    let mut options = serde_json::to_value(&plan.options).expect("options have string keys");
    if let Some(options) = options.as_object_mut() {
        // What was searched for, and that some of it was hidden, is no recipient's business.
        options.remove("selection");
        options.remove("include_hidden");
    }
    let manifest = Manifest {
        format: MANIFEST_FORMAT,
        created: plan.created,
        options,
        part: at + 1,
        parts: plan.parts.len(),
        entries,
    };
    let mut manifest = serde_json::to_vec_pretty(&manifest).expect("the manifest has string keys");
    manifest.push(b'\n');
    let mut sums = String::new();
    for entry in entries {
        let _ = writeln!(sums, "{}  {}", entry.sha256, entry.path);
    }
    let digest: [u8; 32] = Sha256::digest(&manifest).into();
    let _ = writeln!(sums, "{}  {MANIFEST}", hex::encode(digest));
    [(MANIFEST, manifest), (SUMS, sums.into_bytes())]
}

struct Run<'a, 'b> {
    workspace: &'a Workspace,
    plan: &'a Plan,
    originals: &'a mut dyn Originals,
    progress: Progress<'b>,
    failed: Vec<Failure>,
}

impl Workspace {
    /// Execute `plan`, or go on with it where an earlier run stopped. `on_event` hears of the
    /// progress and stops the run by breaking.
    ///
    /// # Errors
    ///
    /// [`RunError`]. What goes wrong for one asset is in the report instead.
    #[tracing::instrument(skip_all, fields(job = %plan.id))]
    pub fn export(
        &self,
        plan: &Plan,
        originals: &mut dyn Originals,
        on_event: &mut dyn FnMut(Event<'_>) -> ControlFlow<()>,
    ) -> Result<ExportReport, RunError> {
        if plan.entries().next().is_none() {
            return Err(RunError::Nothing);
        }
        if !Job::exists(self.root(), plan.id) {
            check_destination(plan)?;
        }
        fs::create_dir_all(&plan.destination).map_err(RunError::Destination)?;
        let mut job = Job::open(self.root(), plan).map_err(RunError::Job)?;
        // A run that was killed leaves one, and it can be another name of a finished file.
        discard(&partial(plan)).map_err(RunError::Destination)?;
        let mut run = Run {
            workspace: self,
            plan,
            originals,
            progress: Progress {
                tell: on_event,
                written: 0,
                told: Instant::now(),
                stopped: false,
            },
            failed: Vec::new(),
        };
        run.progress.say(Event::Planned {
            job: plan.id,
            files: plan.entries().count(),
            parts: plan.parts.len(),
            bytes: plan.parts.iter().map(Part::bytes).sum(),
        });
        let mut report = ExportReport {
            job: plan.id,
            destination: plan.destination.clone(),
            finished: false,
            files: 0,
            parts: Vec::new(),
            stripped: BTreeMap::new(),
            search_remarks: plan.search_remarks.clone(),
            renamed: plan.renamed.clone(),
            xmp_aside: plan.xmp_aside(),
            with_embedded_location: plan.with_embedded_location,
            videos_unexamined: plan.videos_unexamined,
            refused: plan.refused.clone(),
            failed: Vec::new(),
        };
        let outcome = match plan.options.container {
            Container::Folder => run.folder(&mut job, &mut report),
            _ => run.archives(&mut job, &mut report),
        };
        report.failed.append(&mut run.failed);
        match outcome {
            Ok(()) => {
                job.remove().map_err(RunError::Job)?;
                report.finished = true;
                run.progress.say(Event::Finished {
                    files: report.files,
                });
            }
            Err(fault) => {
                remove_partial(plan);
                match fault {
                    Fault::Stopped => {}
                    Fault::Destination(error) => return Err(RunError::Destination(error)),
                    Fault::Occupied(path) => return Err(RunError::Occupied(path)),
                    Fault::Unreachable(reason) => return Err(RunError::Unreachable(reason)),
                    Fault::Job(error) => return Err(RunError::Job(error)),
                    Fault::Asset(failure) => report.failed.push(failure),
                }
            }
        }
        tracing::info!(
            finished = report.finished,
            files = report.files,
            failed = report.failed.len(),
            "export: ended"
        );
        Ok(report)
    }
}

/// Writes the files of a plan of one part that its folder does not have, one with each
/// [`step`](Self::step). No job is kept: the next run looks at the folder again, and one that was cut
/// off leaves whole files and one temporary.
pub(super) struct Missing {
    /// The files that were written.
    pub written: Vec<Written>,
    pub failed: Vec<Failure>,
    /// How many files are done with.
    at: usize,
    /// The assets of the files that failed.
    left_out: BTreeSet<Uuid>,
    bytes: u64,
    told: Instant,
    is_stopped: bool,
}

impl Missing {
    /// Begin with `plan`, and tell how much there is.
    pub(super) fn start(
        plan: &Plan,
        on_event: &mut dyn FnMut(Event<'_>) -> ControlFlow<()>,
    ) -> Result<Self, RunError> {
        discard(&partial(plan)).map_err(RunError::Destination)?;
        let planned = Event::Planned {
            job: plan.id,
            files: plan.entries().count(),
            parts: plan.parts.len(),
            bytes: plan.parts.iter().map(Part::bytes).sum(),
        };
        Ok(Self {
            written: Vec::new(),
            failed: Vec::new(),
            at: 0,
            left_out: BTreeSet::new(),
            bytes: 0,
            told: Instant::now(),
            is_stopped: on_event(planned).is_break(),
        })
    }

    /// The file that is next, or `None` at the end and once the run is stopped.
    pub(super) fn next<'p>(&self, plan: &'p Plan) -> Option<&'p Entry> {
        let entries = &plan.parts.first()?.entries;
        entries.get(self.at).filter(|_| !self.is_stopped)
    }

    /// Whether every file is done with.
    pub(super) fn is_finished(&self, plan: &Plan) -> bool {
        self.at == plan.entries().count()
    }

    /// Write the next file. False when there is none.
    pub(super) fn step(
        &mut self,
        workspace: &Workspace,
        plan: &Plan,
        originals: &mut dyn Originals,
        on_event: &mut dyn FnMut(Event<'_>) -> ControlFlow<()>,
    ) -> Result<bool, RunError> {
        let Some(entry) = self.next(plan) else {
            return Ok(false);
        };
        self.at += 1;
        let path = plan.destination.join(&entry.path);
        if self.left_out.contains(&entry.asset) || path.symlink_metadata().is_ok() {
            return Ok(true);
        }
        let mut run = Run {
            workspace,
            plan,
            originals,
            progress: Progress {
                tell: on_event,
                written: self.bytes,
                told: self.told,
                stopped: false,
            },
            failed: Vec::new(),
        };
        let done = run.missing(entry, &path);
        (self.bytes, self.told, self.is_stopped) = (
            run.progress.written,
            run.progress.told,
            run.progress.stopped,
        );
        match done {
            Ok(written) => self.written.push(written),
            Err(fault) => {
                remove_partial(plan);
                match fault {
                    Fault::Stopped => self.at -= 1,
                    Fault::Asset(failure) => {
                        self.left_out.insert(entry.asset);
                        self.failed.push(failure);
                    }
                    Fault::Destination(error) => return Err(RunError::Destination(error)),
                    Fault::Occupied(path) => return Err(RunError::Occupied(path)),
                    Fault::Unreachable(reason) => return Err(RunError::Unreachable(reason)),
                    Fault::Job(error) => return Err(RunError::Job(error)),
                }
            }
        }
        Ok(true)
    }
}

/// Refuse to start where files would be written over.
fn check_destination(plan: &Plan) -> Result<(), RunError> {
    let mut listed = match fs::read_dir(&plan.destination) {
        Ok(listed) => listed,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(RunError::Destination(error)),
    };
    if plan.options.container == Container::Folder
        && let Some(entry) = listed.next()
    {
        let entry = entry.map_err(RunError::Destination)?;
        return Err(RunError::Occupied(entry.path()));
    }
    let names = plan.parts.iter().filter_map(|part| part.name.as_ref());
    for path in names.map(|name| plan.destination.join(name)) {
        if path.symlink_metadata().is_ok() {
            return Err(RunError::Occupied(path));
        }
    }
    Ok(())
}

impl Run<'_, '_> {
    /// The asset as it is now, which may be newer than the plan.
    fn asset(&self, entry: &Entry) -> Result<&AssetState, Fault> {
        let asset = self
            .workspace
            .asset(&entry.asset)
            .filter(|_| !self.workspace.is_trashed(&entry.asset))
            .ok_or_else(|| fault(entry, "it was deleted after the export was planned"))?;
        if self.workspace.is_hidden_with_photo(&entry.asset) && !self.plan.options.include_hidden {
            return Err(fault(entry, "it was hidden after the export was planned"));
        }
        Ok(asset)
    }

    /// Everything about `entry` that can fail before a byte of it is written.
    fn prepare(&mut self, entry: &Entry) -> Result<Ready, Fault> {
        let asset = self.asset(entry)?;
        let options = &self.plan.options;
        let (copy, stripped) = document::strip(&asset.sidecar, options);
        let mut ready = Ready {
            body: Body::Bytes(io::Cursor::default()),
            signed: None,
            fetched: None,
            modified: copy.effective_capture_time().map(|time| time.order()),
            local: local_time(&copy),
            head: asset.chain.head().map(|head| head.to_string()),
            stripped,
        };
        let bytes = match entry.role {
            Role::Xmp => document::xmp(&copy, options.location),
            Role::Json => {
                let albums = self.workspace.exported_albums(&asset.asset_id, options);
                document::json(&copy, albums, options.location)
            }
            Role::Original | Role::Rendition => {
                let (ext, signed) = (asset.ext.clone(), *asset.sidecar.hash.as_bytes());
                let found = self
                    .originals
                    .original(self.workspace, &entry.asset)
                    .map_err(|none| match none {
                        NoOriginal::Asset(reason) => fault(entry, reason),
                        NoOriginal::ForNow(reason) => Fault::Unreachable(reason),
                    })?;
                let path = match found {
                    Original::Here(path) => path,
                    Original::Fetched(path) => {
                        ready.fetched = Some(path.clone());
                        path
                    }
                };
                let unreadable = |error: io::Error| fault(entry, format!("{error}"));
                if entry.role == Role::Original {
                    let file = File::open(&path).map_err(unreadable)?;
                    let size = file.metadata().map_err(unreadable)?.len();
                    ready.body = Body::File(file, size);
                    ready.signed = Some(signed);
                    return Ok(ready);
                }
                let original = fs::read(&path).map_err(unreadable)?;
                if <[u8; 32]>::from(Sha256::digest(&original)) != signed {
                    return Err(fault(entry, CORRUPT));
                }
                // The plan went by the type that was recorded, and may be another version's.
                let still = StillFormat::detect(&original, &ext);
                let asset = self.asset(entry)?;
                if still.is_some_and(|still| asset.is_withheld(still)) {
                    tracing::info!(
                        asset = %entry.asset,
                        "export: a guest's file is not given to the platform's decoder"
                    );
                    return Err(fault(entry, RefusalReason::FromGuest.to_string()));
                }
                let format = options.kind.format(options.quality);
                let format = format.ok_or_else(|| fault(entry, "it has no format"))?;
                render_still(&SystemDecoder, &original, &ext, format, options.size.into())
                    .map_err(|error| fault(entry, error.to_string()))?
            }
        };
        ready.body = Body::Bytes(io::Cursor::new(bytes));
        Ok(ready)
    }

    /// Hand the bytes of `entry` to `write`, and say what was written.
    fn write(
        &mut self,
        entry: &Entry,
        mut ready: Ready,
        write: impl FnOnce(Meta<'_>, &mut dyn Read) -> io::Result<()>,
    ) -> Result<Written, Fault> {
        let size = match &ready.body {
            Body::File(_, size) => *size,
            Body::Bytes(bytes) => bytes.get_ref().len() as u64,
        };
        let meta = Meta {
            path: &entry.path,
            size,
            modified: ready.modified,
            local: ready.local,
            is_text: matches!(entry.role, Role::Xmp | Role::Json),
        };
        let mut watched = Watched {
            body: &mut ready.body,
            digest: Sha256::new(),
            length: 0,
            ended: false,
            failed: None,
            progress: &mut self.progress,
        };
        let outcome = write(meta, &mut watched);
        let Watched {
            digest,
            length,
            ended,
            failed,
            ..
        } = watched;
        if self.progress.stopped {
            return Err(Fault::Stopped);
        }
        if let Some(error) = failed {
            return Err(fault(entry, error.to_string()));
        }
        let digest: [u8; 32] = digest.finalize().into();
        if ended && ready.signed.is_some_and(|signed| signed != digest) {
            return Err(fault(entry, CORRUPT));
        }
        outcome.map_err(Fault::Destination)?;
        Ok(Written {
            path: entry.path.clone(),
            asset_id: entry.asset,
            role: entry.role,
            size: length,
            sha256: hex::encode(digest),
            provenance_head: ready.head.take(),
            stripped: std::mem::take(&mut ready.stripped),
        })
    }

    fn finished(&mut self, entry: &Entry, failure: Option<&Failure>) {
        if let Some(failure) = failure {
            tracing::warn!(asset = %failure.asset, "export: an asset is left out");
        }
        self.progress.say(Event::EntryFinished {
            path: &entry.path,
            failure: failure.map(|failure| failure.reason.as_str()),
        });
    }

    /// Write `entry` to `path`, where nothing is.
    fn missing(&mut self, entry: &Entry, path: &Path) -> Result<Written, Fault> {
        let temporary = partial(self.plan);
        self.progress.say(Event::EntryStarted { path: &entry.path });
        let written = self.prepare(entry).and_then(|ready| {
            self.write(entry, ready, |meta, from| {
                fill(&temporary, meta.modified, |file| {
                    io::copy(from, file).map(drop)
                })
            })
        });
        if let Err(Fault::Asset(failure)) = &written {
            self.finished(entry, Some(failure));
        }
        let written = written?;
        match move_to_free_name(&temporary, path) {
            Ok(()) => {}
            // Somebody put a file there meanwhile. It stays.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Err(Fault::Occupied(path.to_owned()));
            }
            Err(error) => return Err(Fault::Destination(error)),
        }
        self.finished(entry, None);
        Ok(written)
    }

    fn folder(&mut self, job: &mut Job, report: &mut ExportReport) -> Result<(), Fault> {
        let plan = self.plan;
        let root = &plan.destination;
        let mut left_out = BTreeSet::new();
        for entry in plan.entries() {
            if self.progress.stopped {
                return Err(Fault::Stopped);
            }
            let path = root.join(&entry.path);
            let done = job.files.get(&entry.path);
            if done.is_some_and(|done| path.metadata().is_ok_and(|meta| meta.len() == done.size)) {
                continue;
            }
            job.files.remove(&entry.path);
            if left_out.contains(&entry.asset) {
                continue;
            }
            self.progress.say(Event::EntryStarted { path: &entry.path });
            let temporary = partial(plan);
            let written = self.prepare(entry).and_then(|ready| {
                self.write(entry, ready, |meta, from| {
                    fill(&temporary, meta.modified, |file| {
                        io::copy(from, file).map(drop)
                    })
                })
            });
            // Only now is it known to be the photo that was signed.
            let written = written.and_then(|written| {
                name(job, &temporary, &entry.path, &written.sha256)?;
                Ok(written)
            });
            match written {
                Ok(written) => {
                    job.file_done(written).map_err(Fault::Job)?;
                    self.finished(entry, None);
                }
                Err(Fault::Asset(failure)) => {
                    self.finished(entry, Some(&failure));
                    left_out.insert(entry.asset);
                    self.failed.push(failure);
                }
                Err(fault) => return Err(fault),
            }
        }
        let entries: Vec<Written> = plan
            .entries()
            .filter_map(|entry| job.files.get(&entry.path).cloned())
            .collect();
        count(&entries, &mut report.stripped);
        report.files = entries.len();
        for (last, bytes) in closing(plan, 0, &entries) {
            let temporary = partial(plan);
            fill(&temporary, Some(plan.created), |file| {
                file.write_all(&bytes)
            })
            .map_err(Fault::Destination)?;
            let sha256 = hex::encode(Sha256::digest(&bytes));
            name(job, &temporary, last, &sha256)?;
        }
        Ok(())
    }

    fn archives(&mut self, job: &mut Job, report: &mut ExportReport) -> Result<(), Fault> {
        let plan = self.plan;
        for (at, part) in plan.parts.iter().enumerate() {
            let Some(name) = &part.name else {
                continue;
            };
            let path = plan.destination.join(name);
            let kept = job
                .parts
                .get(&at)
                .filter(|done| path.metadata().is_ok_and(|meta| meta.len() == done.size));
            let done = if let Some(done) = kept.cloned() {
                done
            } else {
                let mut left_out = BTreeMap::new();
                let done = loop {
                    // What could not be taken back is known now, and is not begun again.
                    match self.archive(job, at, part, name, &mut left_out) {
                        Err(Fault::Asset(failure)) => {
                            left_out.insert(failure.asset, failure);
                        }
                        other => break other?,
                    }
                };
                job.part_done(at, &done).map_err(Fault::Job)?;
                self.progress.say(Event::PartFinished {
                    name,
                    bytes: done.size,
                    sha256: &done.sha256,
                });
                done
            };
            report.files += done.files;
            for (what, count) in done.stripped {
                *report.stripped.entry(what).or_default() += count;
            }
            report.failed.extend(done.failed);
            report.parts.push(PartReport {
                name: name.clone(),
                bytes: done.size,
                sha256: done.sha256,
            });
        }
        Ok(())
    }

    /// Write one archive without the assets in `left_out`, to which it adds those that fail
    /// before any of their bytes are written.
    fn archive(
        &mut self,
        job: &mut Job,
        at: usize,
        part: &Part,
        called: &str,
        left_out: &mut BTreeMap<Uuid, Failure>,
    ) -> Result<FinishedPart, Fault> {
        let plan = self.plan;
        let temporary = partial(plan);
        let file = begin(&temporary).map_err(Fault::Destination)?;
        let to = Digesting::new(BufWriter::new(file));
        let mut archive = match plan.options.container {
            Container::Tar => Archive::tar(to),
            Container::Tgz => Archive::tgz(to),
            _ => Archive::zip(to),
        };
        let mut entries = Vec::new();
        for entry in &part.entries {
            if self.progress.stopped {
                return Err(Fault::Stopped);
            }
            if left_out.contains_key(&entry.asset) {
                continue;
            }
            self.progress.say(Event::EntryStarted { path: &entry.path });
            let ready = match self.prepare(entry) {
                Ok(ready) => ready,
                Err(Fault::Asset(failure)) => {
                    self.finished(entry, Some(&failure));
                    left_out.insert(entry.asset, failure);
                    continue;
                }
                Err(fault) => return Err(fault),
            };
            match self.write(entry, ready, |meta, from| archive.append(meta, from)) {
                Ok(written) => entries.push(written),
                Err(fault) => {
                    if let Fault::Asset(failure) = &fault {
                        self.finished(entry, Some(failure));
                    }
                    return Err(fault);
                }
            }
            self.finished(entry, None);
        }
        for (name, bytes) in closing(plan, at, &entries) {
            let meta = Meta {
                path: name,
                size: bytes.len() as u64,
                modified: Some(plan.created),
                local: Some(Offset::UTC.to_datetime(plan.created)),
                is_text: true,
            };
            archive
                .append(meta, &mut bytes.as_slice())
                .map_err(Fault::Destination)?;
        }
        let (to, size, digest) = archive.finish().map_err(Fault::Destination)?.finish();
        let file = to
            .into_inner()
            .map_err(|error| Fault::Destination(error.into_error()))?;
        file.sync_all().map_err(Fault::Destination)?;
        drop(file);
        let sha256 = hex::encode(digest);
        name(job, &temporary, called, &sha256)?;
        let mut stripped = BTreeMap::new();
        count(&entries, &mut stripped);
        Ok(FinishedPart {
            size,
            sha256,
            files: entries.len(),
            stripped,
            failed: left_out.values().cloned().collect(),
        })
    }
}

const CORRUPT: &str =
    "its original is not the one that was signed; 'capsule library check' says more";

fn fault(entry: &Entry, reason: impl Into<String>) -> Fault {
    Fault::Asset(Failure {
        asset: entry.asset,
        reason: reason.into(),
    })
}

fn count(entries: &[Written], stripped: &mut BTreeMap<Stripped, usize>) {
    for what in entries.iter().flat_map(|entry| &entry.stripped) {
        *stripped.entry(*what).or_default() += 1;
    }
}

fn system_time(at: Timestamp) -> SystemTime {
    let since = Duration::from_secs(at.as_second().unsigned_abs());
    if at.as_second() < 0 {
        SystemTime::UNIX_EPOCH - since
    } else {
        SystemTime::UNIX_EPOCH + since
    }
}

/// Write a file under a temporary name.
fn fill(
    temporary: &Path,
    modified: Option<Timestamp>,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let mut file = begin(temporary)?;
    write(&mut file)?;
    if let Some(modified) = modified
        && let Err(error) = file.set_modified(system_time(modified))
    {
        tracing::debug!(%error, "export: the destination keeps no such time");
    }
    file.sync_all()
}

/// Give the whole file at `temporary` its own name, which nothing else may have: not a file the
/// user put there while the export was stopped, nor another export's.
///
/// A run that was killed can leave a file there that is the export's own and not in the journal
/// as finished. That is one with the digest the journal announced, or one whose every byte is the
/// start of the new one. It is replaced.
fn name(job: &mut Job, temporary: &Path, name: &str, sha256: &str) -> Result<(), Fault> {
    let path = &job.destination.join(name);
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder).map_err(Fault::Destination)?;
    }
    step();
    let announced = job.announce(name, sha256).map_err(Fault::Job)?;
    step();
    match move_to_free_name(temporary, path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        ended => {
            step();
            return ended.map_err(Fault::Destination);
        }
    }
    let there = fs::symlink_metadata(path).map_err(Fault::Destination)?;
    let own = there.is_file()
        && (starts_with(temporary, path).map_err(Fault::Destination)?
            || (!announced.is_empty()
                && announced.contains(&digest(path).map_err(Fault::Destination)?)));
    if !own {
        tracing::warn!("export: a file that is not the export's is in the way");
        return Err(Fault::Occupied(path.clone()));
    }
    fs::remove_file(path).map_err(Fault::Destination)?;
    step();
    move_to_free_name(temporary, path).map_err(|error| match error.kind() {
        io::ErrorKind::AlreadyExists => Fault::Occupied(path.clone()),
        _ => Fault::Destination(error),
    })?;
    step();
    Ok(())
}

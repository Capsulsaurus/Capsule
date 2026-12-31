//! The record of each import run: which source path became which asset (SSoT:
//! import/pipeline § Import Record).
//!
//! A run is one file, `.library/imports/{run id}.jsonl`, with one JSON object per line. It is
//! written as the import goes. A file to be imported gets its line, flushed to disk, **before** its
//! import starts, under the id its asset will have; what became of it is a second line. So a run
//! that is killed leaves at most one question for each such line, and [`settle`] answers it from the
//! library at the next open.
//!
//! The paths can name people. Nothing here is uploaded.
//!
//! A purge of an asset leaves its lines (SSoT: organization/deletion, rule P8): they say what the run
//! did, and a lookup adds that the asset is gone.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead as _, BufReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use capsule_core::crypto::hash::Hash32;
use capsule_core::domain::{ImportMode, MemberRole, StackType};
use capsule_core::import::scan::ImportCandidate;
use capsule_core::media::whole::Damage;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::import::archive::SourceStat;
use crate::import::empty::waits_for_a_whole_one;
use crate::import::planner::ImportActionPlan;
use crate::import::progress::ImportOutcome;
use crate::import::relocate::LeftInPlace;
use crate::import::relocate::steps::{Fault, Step, fails, reach};
use crate::import::suspects::Looked;
use crate::utils::paths::{sync_dir, tmp_path, write_durable};

/// The directory of the records, relative to the library root.
pub(crate) const RECORDS_DIR: &str = ".library/imports";

const EXTENSION: &str = "jsonl";

/// What the report of a run ends with. It is for people: nothing reads it but to print it again.
const REPORT_EXTENSION: &str = "report.txt";

/// The version of the line format of a run that copies.
const FORMAT: u32 = 1;

/// That of a run that relocates. Until it is settled its record is all that says where an original in
/// the library came from, and a version of Capsule that knows only [`FORMAT`] would settle it without
/// putting the file back. It leaves a record of this format alone.
const RELOCATING_FORMAT: u32 = 2;

/// The latest version this build reads. A file of a later one is listed as unread and never written
/// to.
const NEWEST_FORMAT: u32 = RELOCATING_FORMAT;

/// More than the longest `ended` line, which holds a timestamp and a word.
const TAIL: u64 = 256;

/// What became of one source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordedOutcome {
    /// It became the asset named.
    Imported,
    /// The asset named already had its bytes, or got them from an earlier file of the run.
    Duplicate,
    /// It could not be read or committed.
    Failed,
    /// An exporter's metadata sidecar that describes no file.
    SidecarWithoutPair,
    /// The run was told to leave it out.
    Excluded,
    /// It is a symbolic link to a folder, and nothing behind it was looked at.
    LinkNotFollowed,
    /// A relocating run could not take it, and it stays where it is.
    LeftInPlace,
    /// The run was stopped during its import, and the library does not have it.
    Interrupted,
    /// Its import has begun and not ended.
    Pending,
    /// A name a later version of Capsule wrote.
    #[serde(other)]
    Unknown,
}

impl RecordedOutcome {
    /// The name in the record and in `--json`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Imported => "imported",
            Self::Duplicate => "duplicate",
            Self::Failed => "failed",
            Self::SidecarWithoutPair => "sidecar_without_pair",
            Self::Excluded => "excluded",
            Self::LinkNotFollowed => "link_not_followed",
            Self::LeftInPlace => "left_in_place",
            Self::Interrupted => "interrupted",
            Self::Pending => "pending",
            Self::Unknown => "unknown",
        }
    }
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    /// It went through every file of its plan.
    Completed,
    /// It stopped early by itself: it was cancelled, or a streaming import paused.
    Stopped,
    /// It was killed, or failed. The next open found that out and settled its last files.
    Interrupted,
    /// It has not ended.
    Running,
}

impl RunState {
    /// The name in the record and in `--json`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Stopped => "stopped",
            Self::Interrupted => "interrupted",
            Self::Running => "running",
        }
    }
}

/// A path as a line holds it: text, and beside it the bytes when the text cannot give them back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PathText {
    path: String,
    /// The path's bytes in hexadecimal, for one that is not valid UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path_hex: Option<String>,
}

impl PathText {
    fn of(path: &Path) -> Self {
        Self {
            path: path.to_string_lossy().into_owned(),
            path_hex: raw_hex(path),
        }
    }

    fn to_path(&self) -> PathBuf {
        self.path_hex
            .as_deref()
            .and_then(from_raw_hex)
            .unwrap_or_else(|| PathBuf::from(&self.path))
    }
}

#[cfg(unix)]
fn raw_hex(path: &Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt as _;
    path.to_str()
        .is_none()
        .then(|| hex::encode(path.as_os_str().as_bytes()))
}

#[cfg(unix)]
fn from_raw_hex(text: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;
    let bytes = hex::decode(text).ok()?;
    Some(std::ffi::OsString::from_vec(bytes).into())
}

/// Only Unix gives out a path's bytes. Elsewhere the text stands for the path.
#[cfg(not(unix))]
fn raw_hex(_path: &Path) -> Option<String> {
    None
}

#[cfg(not(unix))]
fn from_raw_hex(_text: &str) -> Option<PathBuf> {
    None
}

/// A source file as a line holds it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SourceText {
    #[serde(flatten)]
    path: PathText,
    size: Option<u64>,
    modified: Option<Timestamp>,
}

impl SourceText {
    fn of(path: &Path, stat: Option<SourceStat>) -> Self {
        Self {
            path: PathText::of(&absolute(path)),
            size: stat.map(|s| s.len),
            modified: stat.and_then(modified),
        }
    }
}

/// The files that are imported as one photo, as a line holds them. A relocating run has renamed the
/// first of them away when it is cut before the last, so the next scan does not find them together.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct GroupText {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stack_type: Option<StackType>,
    members: Vec<MemberText>,
}

/// One file of a [`GroupText`].
#[derive(Debug, Clone, Serialize, Deserialize)]
struct MemberText {
    #[serde(flatten)]
    source: SourceText,
    role: MemberRole,
    /// The asset it became in an earlier run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asset_id: Option<Uuid>,
}

impl GroupText {
    /// The files of `candidate`, if it has several, with what was `seen` of each and the asset an
    /// earlier run made of it.
    pub(crate) fn of(
        candidate: &ImportCandidate,
        seen: impl Fn(&Path) -> SeenSource,
        asset: impl Fn(&Path) -> Option<Uuid>,
    ) -> Option<Self> {
        let members = candidate.members.iter().map(|(path, role)| MemberText {
            source: SourceText::of(path, seen(path).stat),
            role: *role,
            asset_id: asset(path),
        });
        (candidate.members.len() > 1).then(|| Self {
            stack_type: candidate.stack_type,
            members: members.collect(),
        })
    }
}

/// One line of a record.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Line {
    /// The first line.
    Run {
        format: u32,
        run_id: Uuid,
        started_at: Timestamp,
        mode: ImportMode,
    },
    /// A file whose outcome was known without importing it.
    File {
        #[serde(flatten)]
        source: SourceText,
        outcome: RecordedOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        asset_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
        /// The other file it is a second copy of, where the asset was not known yet.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        copy_of: Option<PathText>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// A file whose import begins, as the asset with this id.
    Importing {
        #[serde(flatten)]
        source: SourceText,
        asset_id: Uuid,
        /// The files it is imported with, in a run that relocates.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<GroupText>,
    },
    /// What became of the file last `importing` under this id.
    Settled {
        asset_id: Uuid,
        outcome: RecordedOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The last line.
    Ended { at: Timestamp, state: RunState },
}

/// What an import saw of a source file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeenSource {
    /// Taken before its bytes were read, so a later change shows.
    pub(crate) stat: Option<SourceStat>,
    /// The hash of its bytes, where they were read or known.
    pub(crate) hash: Option<Hash32>,
    /// Whether it has bytes and each of them is zero. Only known where they were read.
    pub(crate) only_zeros: bool,
    /// What proves that it is damaged, where the run is to leave such files.
    pub(crate) damage: Option<Damage>,
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn modified(stat: SourceStat) -> Option<Timestamp> {
    Timestamp::try_from(stat.modified?).ok()
}

// ── Writing ──────────────────────────────────────────────────────────────────

/// The record of the run in progress.
pub(crate) struct RunRecorder {
    file: File,
    run_id: Uuid,
    /// The last write failed and may have left half a line.
    torn: bool,
    /// What became of a file could not be written, or is not known to be on disk.
    unsettled: bool,
    relocates: bool,
}

impl RunRecorder {
    pub(crate) const fn run_id(&self) -> Uuid {
        self.run_id
    }

    /// Start the record of a new run.
    ///
    /// # Errors
    ///
    /// The file cannot be made. The run must not begin then.
    pub(crate) fn start(root: &Path, mode: ImportMode) -> io::Result<Self> {
        let dir = root.join(RECORDS_DIR);
        if !dir.is_dir() {
            // A library from before the records.
            fs::create_dir_all(&dir)?;
            dir.parent().map_or(Ok(()), sync_dir)?;
        }
        let run_id = Uuid::now_v7();
        let path = record_path(root, run_id);
        let relocates = mode == ImportMode::Relocate;
        let first = Line::Run {
            format: if relocates { RELOCATING_FORMAT } else { FORMAT },
            run_id,
            started_at: Timestamp::now(),
            mode,
        };
        write_durable(&path, &encode(&first)?)?;
        let file = OpenOptions::new().append(true).open(&path)?;
        tracing::info!(%run_id, "import record: run started");
        Ok(Self {
            file,
            run_id,
            torn: false,
            unsettled: false,
            relocates,
        })
    }

    /// Say that the import of `path` begins, as `asset_id`. On disk when this returns.
    ///
    /// # Errors
    ///
    /// The line could not be written. The file must not be imported then, or a kill would leave an
    /// asset whose source nothing names. That it failed is recorded, if anything can be.
    pub(crate) fn importing(
        &mut self,
        path: &Path,
        seen: SeenSource,
        asset_id: Uuid,
        group: Option<GroupText>,
    ) -> io::Result<()> {
        let source = SourceText::of(path, seen.stat);
        let line = Line::Importing {
            source: source.clone(),
            asset_id,
            group,
        };
        if let Err(error) = self.append(&line) {
            self.note(&Line::File {
                source,
                outcome: RecordedOutcome::Failed,
                asset_id: None,
                sha256: None,
                copy_of: None,
                reason: Some(error.to_string()),
            });
            return Err(error);
        }
        let flushed = if self.relocates {
            reach(Step::Record)
        } else {
            Ok(())
        };
        flushed
            .and_then(|()| self.file.sync_data())
            .inspect_err(|error| self.failed(asset_id, error.to_string()))
    }

    /// Say that the file last begun as `asset_id` is in the library, with these bytes.
    pub(crate) fn imported(&mut self, asset_id: Uuid, hash: Option<Hash32>) {
        self.note(&Line::Settled {
            asset_id,
            outcome: RecordedOutcome::Imported,
            sha256: hash.map(|h| h.to_hex()),
            reason: None,
        });
    }

    /// Say that the import of the file last begun as `asset_id` failed.
    pub(crate) fn failed(&mut self, asset_id: Uuid, reason: String) {
        self.note(&Line::Settled {
            asset_id,
            outcome: RecordedOutcome::Failed,
            sha256: None,
            reason: Some(reason),
        });
    }

    /// Say that the file last begun as `asset_id` cannot be relocated and is where it was.
    pub(crate) fn left(&mut self, asset_id: Uuid, reason: LeftInPlace) {
        self.note(&Line::Settled {
            asset_id,
            outcome: RecordedOutcome::LeftInPlace,
            sha256: None,
            reason: Some(reason.to_string()),
        });
    }

    /// Say nothing of the file last begun, because where it is, or whether it is in the library, is not
    /// settled: the record stays open, and the next open finds out.
    pub(crate) fn leave_open(&mut self) {
        self.unsettled = true;
    }

    /// Record a file that was not imported, and why.
    pub(crate) fn skipped(&mut self, path: &Path, seen: SeenSource, outcome: &ImportOutcome) {
        let mut asset_id = None;
        let mut copy_of = None;
        let mut reason = None;
        let outcome = match outcome {
            ImportOutcome::DuplicateSkipped { existing_uuid } => {
                asset_id = Uuid::parse_str(existing_uuid).ok();
                RecordedOutcome::Duplicate
            }
            // The library has the bytes now, or has them in its trash. Readers of this format know no
            // other word for it.
            ImportOutcome::OriginalPutBack { asset_id: id }
            | ImportOutcome::DuplicateInTrash { asset_id: id } => {
                asset_id = Some(*id);
                RecordedOutcome::Duplicate
            }
            ImportOutcome::OriginalLost {
                asset_id: id, why, ..
            } => {
                asset_id = Some(*id);
                reason = Some(why.clone());
                RecordedOutcome::Failed
            }
            ImportOutcome::CopySkipped { of } => {
                copy_of = Some(PathText::of(&absolute(of)));
                RecordedOutcome::Duplicate
            }
            ImportOutcome::SidecarWithoutPair { .. } => RecordedOutcome::SidecarWithoutPair,
            ImportOutcome::Excluded => RecordedOutcome::Excluded,
            ImportOutcome::LinkNotFollowed => RecordedOutcome::LinkNotFollowed,
            ImportOutcome::CorruptUnreadable(why) | ImportOutcome::PermissionDenied(why) => {
                reason = Some(why.clone());
                RecordedOutcome::Failed
            }
            ImportOutcome::LeftInPlace(why) => {
                reason = Some(why.to_string());
                RecordedOutcome::LeftInPlace
            }
            // Readers of this format know no word of its own for these two.
            ImportOutcome::Empty(why) => {
                reason = Some(why.to_string());
                RecordedOutcome::LeftInPlace
            }
            ImportOutcome::Damaged(why) => {
                reason = Some(why.to_string());
                RecordedOutcome::LeftInPlace
            }
            ImportOutcome::NotPutBack(stranded) => {
                reason = Some(stranded.why.clone());
                RecordedOutcome::Failed
            }
            ImportOutcome::ChangedSincePlan
            | ImportOutcome::PartialStackImported { .. }
            | ImportOutcome::LivePhotoWithoutPair => RecordedOutcome::Failed,
            ImportOutcome::Imported { asset_id: id, .. } => {
                asset_id = Some(*id);
                RecordedOutcome::Imported
            }
        };
        self.note(&Line::File {
            source: SourceText::of(path, seen.stat),
            outcome,
            asset_id,
            sha256: seen.hash.map(|h| h.to_hex()),
            copy_of,
            reason,
        });
    }

    /// Close the record.
    ///
    /// Where what became of a file could not be written it stays open, so that the next open
    /// settles that file from the library.
    pub(crate) fn end(mut self, state: RunState) {
        if self.unsettled {
            tracing::warn!(run_id = %self.run_id, "import record: left for the next open to settle");
            return;
        }
        self.note(&Line::Ended {
            at: Timestamp::now(),
            state,
        });
        if let Err(error) = self.file.sync_all() {
            tracing::warn!(run_id = %self.run_id, %error, "import record: the end of the run was not flushed");
        }
        tracing::info!(run_id = %self.run_id, state = state.as_str(), "import record: run ended");
    }

    /// Append a line the import does not depend on. What a missing one leaves open for a file that
    /// was imported, the next open settles.
    fn note(&mut self, line: &Line) {
        if let Err(error) = self.append(line) {
            tracing::error!(run_id = %self.run_id, %error, "import record: a line was not written");
            self.unsettled |= matches!(line, Line::Settled { .. });
        }
    }

    fn append(&mut self, line: &Line) -> io::Result<()> {
        if self.relocates {
            let is_first = matches!(line, Line::Importing { .. });
            reach(if is_first { Step::Record } else { Step::Settle })?;
        }
        let mut bytes = encode(line)?;
        if self.torn {
            bytes.insert(0, b'\n');
        }
        #[cfg(test)]
        if tests::write_fails() {
            // Half a line, as a full disk leaves it. The disk itself is not at fault here.
            self.file.write_all(&bytes[..bytes.len() / 2])?;
            self.torn = true;
            return Err(io::Error::other("the test fails this line"));
        }
        let written = self.file.write_all(&bytes);
        self.torn = written.is_err();
        written
    }
}

fn encode(line: &Line) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(line)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn record_path(root: &Path, run_id: Uuid) -> PathBuf {
    root.join(RECORDS_DIR).join(format!("{run_id}.{EXTENSION}"))
}

// ── Reading ──────────────────────────────────────────────────────────────────

/// One source file of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedFile {
    /// Where it was, as an absolute path. No link in it is followed.
    pub path: PathBuf,
    /// Its size when the run looked at it.
    pub size: Option<u64>,
    /// Its modification time then.
    pub modified: Option<Timestamp>,
    /// The SHA-256 of its bytes, where the run knew it.
    pub sha256: Option<String>,
    /// What became of it.
    pub outcome: RecordedOutcome,
    /// The asset that has its bytes.
    pub asset_id: Option<Uuid>,
    /// Why it failed.
    pub reason: Option<String>,
}

/// One run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedRun {
    /// Its id. The ids of later runs sort after it.
    pub run_id: Uuid,
    /// When it began.
    pub started_at: Timestamp,
    /// When it ended, or was found to have been interrupted.
    pub ended_at: Option<Timestamp>,
    /// How it ended.
    pub state: RunState,
    /// Whether it was to copy or to move.
    pub mode: ImportMode,
    /// Its files, in the order it came to them.
    pub files: Vec<RecordedFile>,
    /// Lines that could not be read. A power cut can leave one.
    pub damaged_lines: usize,
}

impl RecordedRun {
    /// How many files had each outcome.
    #[must_use]
    pub fn counts(&self) -> BTreeMap<RecordedOutcome, usize> {
        let mut counts = BTreeMap::new();
        for file in &self.files {
            *counts.entry(file.outcome).or_insert(0) += 1;
        }
        counts
    }
}

/// Why a record was not read.
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    /// The file or the directory could not be read.
    #[error("{0}")]
    Io(#[from] io::Error),
    /// A later version of Capsule wrote it.
    #[error("a newer version of Capsule wrote it (format {0})")]
    Newer(u32),
    /// Its first line does not say what run it is of.
    #[error("its first line is damaged")]
    Damaged,
}

/// The records of the library at a root.
#[derive(Debug, Clone)]
pub struct ImportRecords {
    root: PathBuf,
}

impl ImportRecords {
    /// The records of the library at `root`.
    #[must_use]
    pub fn of(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }

    /// The ids of every run, oldest first.
    ///
    /// # Errors
    ///
    /// The directory cannot be read. One that is not there holds no run.
    pub fn run_ids(&self) -> io::Result<Vec<Uuid>> {
        let entries = match fs::read_dir(self.root.join(RECORDS_DIR)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == EXTENSION)
                && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
                && let Ok(id) = Uuid::parse_str(stem)
            {
                ids.push(id);
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    /// Where the report of the run `run_id` is kept.
    #[must_use]
    pub fn report_path(&self, run_id: Uuid) -> PathBuf {
        let dir = self.root.join(RECORDS_DIR);
        dir.join(format!("{run_id}.{REPORT_EXTENSION}"))
    }

    /// Keep `text` as the report of the run `run_id`, and return where.
    ///
    /// # Errors
    ///
    /// The file cannot be written. The record of the run does not depend on it.
    pub fn keep_report(&self, run_id: Uuid, text: &str) -> io::Result<PathBuf> {
        let path = self.report_path(run_id);
        write_durable(&path, text.as_bytes()).inspect_err(|_| {
            // A full disk is a common reason, and this half file would take the last room of it.
            let _ = fs::remove_file(tmp_path(&path));
        })?;
        tracing::debug!(%run_id, bytes = text.len(), "import record: the report is kept");
        Ok(path)
    }

    /// The report of the run `run_id`, or `None` when none was kept.
    ///
    /// # Errors
    ///
    /// The file cannot be read.
    pub fn report(&self, run_id: Uuid) -> io::Result<Option<String>> {
        match fs::read_to_string(self.report_path(run_id)) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The run `run_id`.
    ///
    /// # Errors
    ///
    /// [`RecordError`]. A run there is no record of is an [`io::ErrorKind::NotFound`].
    pub fn run(&self, run_id: Uuid) -> Result<RecordedRun, RecordError> {
        read_run(&record_path(&self.root, run_id))
    }

    /// What the records say of unchanged sources, for
    /// [`ImportConfig::known`](crate::import::ImportConfig::known). A record that cannot be read is
    /// logged and adds nothing, so its files are hashed.
    ///
    /// # Errors
    ///
    /// The directory cannot be read.
    pub fn known_sources(&self) -> io::Result<KnownSources> {
        let mut known = HashMap::new();
        for run_id in self.run_ids()? {
            let run = match self.run(run_id) {
                Ok(run) => run,
                Err(error) => {
                    tracing::warn!(%run_id, %error, "import record: a run was not read; its files are hashed again");
                    continue;
                }
            };
            for file in run.files {
                let held = matches!(
                    file.outcome,
                    RecordedOutcome::Imported | RecordedOutcome::Duplicate
                );
                if held
                    && let Some(hash) = file.sha256.and_then(|h| Hash32::from_hex(&h).ok())
                    && let (Some(size), Some(modified)) = (file.size, file.modified)
                {
                    known.insert(file.path, (size, modified, Looked::known(hash)));
                }
            }
        }
        tracing::info!(files = known.len(), "import record: known sources read");
        Ok(KnownSources(Arc::new(known)))
    }
}

/// A group of files that a relocating run took, or a part of it.
#[derive(Debug, Clone)]
pub(crate) struct RecordedGroup {
    pub(crate) stack_type: Option<StackType>,
    pub(crate) members: Vec<RecordedMember>,
}

/// One file of a [`RecordedGroup`].
#[derive(Debug, Clone)]
pub(crate) struct RecordedMember {
    /// Where it is, or was before it was relocated.
    pub(crate) path: PathBuf,
    pub(crate) role: MemberRole,
    size: Option<u64>,
    modified: Option<Timestamp>,
    /// The asset it is now.
    pub(crate) asset_id: Option<Uuid>,
    /// The run left it because it is damaged or has only zero bytes.
    waits: bool,
}

impl RecordedMember {
    fn of(member: &MemberText) -> Self {
        Self {
            path: member.source.path.to_path(),
            role: member.role,
            size: member.source.size,
            modified: member.source.modified,
            asset_id: member.asset_id,
            waits: false,
        }
    }

    /// Whether the file at its path, of which `stat` is known, is still the one the run looked at. A
    /// sidecar goes by its name alone, because an editor may have written to it since, and so does an
    /// empty or damaged file, which the run left for a whole one to replace.
    pub(crate) fn is_still(&self, stat: Option<SourceStat>) -> bool {
        self.role == MemberRole::Sidecar
            || self.size == Some(0)
            || self.waits
            || stat
                .is_some_and(|stat| Some(stat.len) == self.size && modified(stat) == self.modified)
    }
}

/// `path` as the records hold it.
pub(crate) fn recorded_path(path: &Path) -> PathBuf {
    absolute(path)
}

impl RecordedGroup {
    /// Whether the run took one file and not another.
    pub(crate) fn is_parted(&self) -> bool {
        let taken = |member: &RecordedMember| member.asset_id.is_some();
        self.members.iter().any(taken) && !self.members.iter().all(taken)
    }
}

impl ImportRecords {
    /// The groups of files that relocating runs took, oldest first. Only such a run records them.
    ///
    /// # Errors
    ///
    /// The directory cannot be read. A record that cannot be read is logged and adds nothing.
    pub(crate) fn groups(&self) -> io::Result<Vec<RecordedGroup>> {
        let mut groups = Vec::new();
        for run_id in self.run_ids()? {
            match groups_of(&record_path(&self.root, run_id)) {
                Ok(found) => groups.extend(found),
                Err(error) => {
                    tracing::warn!(%run_id, %error, "import record: a run was not read; what it took of a group is not joined");
                }
            }
        }
        Ok(groups)
    }
}

/// What a check needs of all import records, read once.
#[derive(Debug)]
pub struct ReadRecords {
    /// The groups that relocating runs took, oldest first.
    pub(crate) groups: Vec<RecordedGroup>,
    /// Every asset that a record names, or why that cannot be told: a record, or a line of one, could
    /// not be read.
    pub(crate) assets: Result<HashSet<Uuid>, String>,
}

impl ImportRecords {
    /// Read every record for a check of the library.
    #[must_use]
    pub fn read(&self) -> ReadRecords {
        let mut read = ReadRecords {
            groups: Vec::new(),
            assets: Ok(HashSet::new()),
        };
        let runs = match self.run_ids() {
            Ok(runs) => runs,
            Err(error) => {
                read.assets = Err(format!("the import records: {error}"));
                return read;
            }
        };
        for run_id in runs {
            let mut groups = Groups::default();
            let run = read_run_with(&record_path(&self.root, run_id), &mut groups);
            let named = match run {
                Ok(run) => {
                    if run.mode == ImportMode::Relocate {
                        read.groups.append(&mut groups.found);
                    }
                    let damaged = run.damaged_lines;
                    let ids = run.files.into_iter().filter_map(|file| file.asset_id);
                    (damaged == 0)
                        .then_some(ids)
                        .ok_or_else(|| format!("{damaged} line(s) are damaged"))
                }
                Err(error) => {
                    tracing::warn!(%run_id, %error, "import record: a run was not read");
                    Err(error.to_string())
                }
            };
            match (named, &mut read.assets) {
                (Ok(ids), Ok(assets)) => assets.extend(ids),
                (Err(why), Ok(_)) => read.assets = Err(format!("import record {run_id}: {why}")),
                (_, Err(_)) => {}
            }
        }
        read
    }
}

/// The groups of one run, as its lines tell of them.
#[derive(Default)]
struct Groups {
    found: Vec<RecordedGroup>,
    /// The groups by their first file.
    known: HashMap<PathBuf, usize>,
    /// Each file last begun, by its asset.
    begun: HashMap<Uuid, (usize, PathBuf)>,
    /// The files that wait for a whole one. Their lines come before that of their group.
    waiting: HashSet<PathBuf>,
}

impl Groups {
    fn see(&mut self, line: &Line) {
        match line {
            Line::File {
                source,
                outcome: RecordedOutcome::LeftInPlace,
                reason: Some(reason),
                ..
            } if waits_for_a_whole_one(reason) => {
                self.waiting.insert(source.path.to_path());
            }
            Line::Importing {
                source,
                asset_id,
                group: Some(group),
            } => {
                let mut members: Vec<RecordedMember> =
                    group.members.iter().map(RecordedMember::of).collect();
                for member in &mut members {
                    member.waits = self.waiting.contains(&member.path);
                }
                let Some(first) = members.first().map(|member| member.path.clone()) else {
                    return;
                };
                let at = *self.known.entry(first).or_insert_with(|| {
                    self.found.push(RecordedGroup {
                        stack_type: group.stack_type,
                        members,
                    });
                    self.found.len() - 1
                });
                self.begun.insert(*asset_id, (at, source.path.to_path()));
            }
            Line::Settled {
                asset_id,
                outcome: RecordedOutcome::Imported,
                ..
            } => {
                if let Some((at, path)) = self.begun.remove(asset_id) {
                    let members = self.found[at].members.iter_mut();
                    for member in members.filter(|member| member.path == path) {
                        member.asset_id = Some(*asset_id);
                    }
                }
            }
            _ => {}
        }
    }
}

fn groups_of(path: &Path) -> Result<Vec<RecordedGroup>, RecordError> {
    let mut lines = BufReader::new(File::open(path)?).split(b'\n');
    if read_header(&lines.next().transpose()?.unwrap_or_default())?.mode != ImportMode::Relocate {
        return Ok(Vec::new());
    }
    let mut groups = Groups::default();
    for raw in lines {
        if let Ok(line) = serde_json::from_slice(&raw?) {
            groups.see(&line);
        }
    }
    Ok(groups.found)
}

/// Source files earlier runs read, by path, with the hash of the bytes they had, and what a dry run
/// told of them.
#[derive(Debug, Clone, Default)]
pub struct KnownSources(Arc<HashMap<PathBuf, (u64, Timestamp, Looked)>>);

impl KnownSources {
    /// The files that `plan` read whole, by [`plan_by_reading`](crate::import::plan_by_reading).
    /// With them a dry run that is made again, with other exclusions, reads only what it has not
    /// read before. They are not for an import.
    #[must_use]
    pub fn read_by(plan: &ImportActionPlan) -> Self {
        let read = plan.looked.iter().filter_map(|(path, looked)| {
            let stat = plan.seen(path).stat?;
            Some((absolute(path), (stat.len, modified(stat)?, looked.clone())))
        });
        Self(Arc::new(read.collect()))
    }

    /// These files and those of `newer`, which is believed where both have a path.
    #[must_use]
    pub fn with(self, newer: &Self) -> Self {
        if newer.0.is_empty() {
            return self;
        }
        let mut known = Arc::unwrap_or_clone(self.0);
        known.extend(
            newer
                .0
                .iter()
                .map(|(path, file)| (path.clone(), file.clone())),
        );
        Self(Arc::new(known))
    }

    /// The hash of the file at `path`, if a run read it when it had this size and modification
    /// time. Bytes that changed while both stayed the same are not noticed.
    pub(crate) fn hash_of(&self, path: &Path, stat: Option<SourceStat>) -> Option<Hash32> {
        self.looked_at(path, stat).map(|looked| looked.hash)
    }

    /// What was told of the file at `path`, under the same condition. The record of an import has
    /// only its hash.
    pub(crate) fn looked_at(&self, path: &Path, stat: Option<SourceStat>) -> Option<&Looked> {
        if self.0.is_empty() {
            return None;
        }
        let (stat, (size, at, looked)) = (stat?, self.0.get(&absolute(path))?);
        (stat.len == *size && modified(stat)? == *at).then_some(looked)
    }
}

/// Read one record whole.
fn read_run(path: &Path) -> Result<RecordedRun, RecordError> {
    read_run_with(path, &mut Groups::default())
}

/// The run of the record at `path`, whose lines `groups` sees too.
fn read_run_with(path: &Path, groups: &mut Groups) -> Result<RecordedRun, RecordError> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut raw = Vec::new();
    reader.read_until(b'\n', &mut raw)?;
    let mut run = read_header(&raw)?;
    // Where the file last begun under each id is, until it is settled.
    let mut open: HashMap<Uuid, usize> = HashMap::new();
    let mut copies: Vec<(usize, PathBuf)> = Vec::new();
    loop {
        raw.clear();
        if reader.read_until(b'\n', &mut raw)? == 0 {
            break;
        }
        if raw.trim_ascii().is_empty() {
            continue;
        }
        let line = serde_json::from_slice(&raw);
        if let Ok(line) = &line {
            groups.see(line);
        }
        match line {
            Ok(Line::File {
                source,
                outcome,
                asset_id,
                sha256,
                copy_of,
                reason,
            }) => {
                if let Some(of) = copy_of {
                    copies.push((run.files.len(), of.to_path()));
                }
                run.files
                    .push(recorded(&source, outcome, asset_id, sha256, reason));
            }
            Ok(Line::Importing {
                source, asset_id, ..
            }) => {
                open.insert(asset_id, run.files.len());
                run.files.push(recorded(
                    &source,
                    RecordedOutcome::Pending,
                    None,
                    None,
                    None,
                ));
            }
            Ok(Line::Settled {
                asset_id,
                outcome,
                sha256,
                reason,
            }) => {
                let Some(file) = open.remove(&asset_id).map(|at| &mut run.files[at]) else {
                    run.damaged_lines += 1;
                    continue;
                };
                file.outcome = outcome;
                file.asset_id = (outcome == RecordedOutcome::Imported).then_some(asset_id);
                file.sha256 = sha256;
                file.reason = reason;
            }
            Ok(Line::Ended { at, state }) => {
                run.ended_at = Some(at);
                run.state = state;
            }
            Ok(Line::Run { .. }) | Err(_) => run.damaged_lines += 1,
        }
    }
    if !copies.is_empty() {
        let held: HashMap<PathBuf, Uuid> = run
            .files
            .iter()
            .filter_map(|file| Some((file.path.clone(), file.asset_id?)))
            .collect();
        for (at, of) in copies {
            run.files[at].asset_id = held.get(&of).copied();
        }
    }
    if run.damaged_lines > 0 {
        tracing::warn!(run_id = %run.run_id, lines = run.damaged_lines, "import record: lines could not be read");
    }
    Ok(run)
}

fn recorded(
    source: &SourceText,
    outcome: RecordedOutcome,
    asset_id: Option<Uuid>,
    sha256: Option<String>,
    reason: Option<String>,
) -> RecordedFile {
    RecordedFile {
        path: source.path.to_path(),
        size: source.size,
        modified: source.modified,
        sha256,
        outcome,
        asset_id,
        reason,
    }
}

/// The run a first line begins. The format is read by itself first, because a later one may change
/// everything else.
fn read_header(raw: &[u8]) -> Result<RecordedRun, RecordError> {
    #[derive(Deserialize)]
    struct Version {
        format: u32,
    }
    let version: Version = serde_json::from_slice(raw).map_err(|_| RecordError::Damaged)?;
    if version.format > NEWEST_FORMAT {
        return Err(RecordError::Newer(version.format));
    }
    match serde_json::from_slice(raw) {
        Ok(Line::Run {
            run_id,
            started_at,
            mode,
            ..
        }) => Ok(RecordedRun {
            run_id,
            started_at,
            ended_at: None,
            state: RunState::Running,
            mode,
            files: Vec::new(),
            damaged_lines: 0,
        }),
        _ => Err(RecordError::Damaged),
    }
}

// ── Settling ─────────────────────────────────────────────────────────────────

/// Close every record whose run was killed, making it agree with the library: a file whose import
/// had begun is recorded as imported if `held` gives the hash of the asset it was to become, and as
/// interrupted if not.
///
/// The runs in `unfinished` are left open: a file of theirs is neither in the library nor back at its
/// source path yet.
///
/// The caller holds the library's lock, so no run is in progress. A record that ended is known by
/// its last line and not read further. One that cannot be settled is logged and left for the next
/// open.
#[tracing::instrument(skip_all, fields(root = %root.display()))]
pub(crate) fn settle(
    root: &Path,
    unfinished: &HashSet<Uuid>,
    held: impl Fn(&Uuid) -> Option<Hash32>,
) {
    let records = ImportRecords::of(root);
    let run_ids = match records.run_ids() {
        Ok(run_ids) => run_ids,
        Err(error) => {
            tracing::warn!(%error, "import record: the runs could not be listed; none is settled");
            return;
        }
    };
    for run_id in run_ids.into_iter().filter(|id| !unfinished.contains(id)) {
        match settle_run(&record_path(root, run_id), &held) {
            Ok(None) => {}
            Ok(Some((imported, interrupted))) => tracing::info!(
                %run_id,
                imported,
                interrupted,
                "import record: a run that was interrupted is settled"
            ),
            Err(error) => {
                tracing::warn!(%run_id, %error, "import record: a run could not be settled");
            }
        }
    }
}

/// Settle one record, if it did not end: how many files were found imported, and how many not.
fn settle_run(
    path: &Path,
    held: &impl Fn(&Uuid) -> Option<Hash32>,
) -> Result<Option<(usize, usize)>, RecordError> {
    let mut file = OpenOptions::new().read(true).append(true).open(path)?;
    let whole = match last_line(&mut file)? {
        (Some(Line::Ended { .. }), _) => return Ok(None),
        (_, whole) => whole,
    };

    file.seek(SeekFrom::Start(0))?;
    let mut lines = BufReader::new(&file).split(b'\n');
    read_header(&lines.next().transpose()?.unwrap_or_default())?;
    let mut begun = Vec::new();
    let mut settled = HashSet::new();
    for raw in lines {
        match serde_json::from_slice(&raw?) {
            Ok(Line::Importing { asset_id, .. }) => begun.push(asset_id),
            Ok(Line::Settled { asset_id, .. }) => {
                settled.insert(asset_id);
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    if !whole {
        // End the half line, so that the next one is read.
        out.push(b'\n');
    }
    let (mut imported, mut interrupted) = (0, 0);
    for asset_id in begun.into_iter().filter(|id| !settled.contains(id)) {
        let hash = held(&asset_id);
        let outcome = if hash.is_some() {
            imported += 1;
            RecordedOutcome::Imported
        } else {
            interrupted += 1;
            RecordedOutcome::Interrupted
        };
        out.extend(encode(&Line::Settled {
            asset_id,
            outcome,
            sha256: hash.map(|h| h.to_hex()),
            reason: None,
        })?);
    }
    out.extend(encode(&Line::Ended {
        at: Timestamp::now(),
        state: RunState::Interrupted,
    })?);
    file.write_all(&out)?;
    file.sync_all()?;
    Ok(Some((imported, interrupted)))
}

/// A file whose relocation began and was not settled.
#[derive(Debug, Clone)]
pub(crate) struct UnfinishedRelocation {
    pub(crate) run_id: Uuid,
    /// The asset it was to become.
    pub(crate) asset_id: Uuid,
    /// Where it was.
    pub(crate) source: PathBuf,
}

/// Every file of a relocating run in the library at `root` whose import began and of which no line
/// says how it ended, and the relocating runs that could not be read to their end.
///
/// # Errors
///
/// The records could not be listed. What is unfinished is not known then, so no record may be settled.
///
/// The caller holds the library's lock, so no run is in progress.
pub(crate) fn unfinished_relocations(
    root: &Path,
) -> io::Result<(Vec<UnfinishedRelocation>, Vec<Uuid>)> {
    let records = ImportRecords::of(root);
    let (mut files, mut unread) = (Vec::new(), Vec::new());
    fails(Fault::Listing)?;
    for run_id in records.run_ids()? {
        match unfinished_of(&record_path(root, run_id), run_id) {
            Ok(found) => files.extend(found),
            // As `settle` leaves it alone too.
            Err(RecordError::Newer(_) | RecordError::Damaged) => {}
            Err(RecordError::Io(error)) => {
                tracing::error!(%run_id, %error, "import record: a run was not read; its originals are looked at at the next open");
                unread.push(run_id);
            }
        }
    }
    Ok((files, unread))
}

fn unfinished_of(path: &Path, run_id: Uuid) -> Result<Vec<UnfinishedRelocation>, RecordError> {
    let mut file = File::open(path)?;
    if let (Some(Line::Ended { .. }), _) = last_line(&mut file)? {
        return Ok(Vec::new());
    }
    file.seek(SeekFrom::Start(0))?;
    let mut lines = BufReader::new(file).split(b'\n');
    if read_header(&lines.next().transpose()?.unwrap_or_default())?.mode != ImportMode::Relocate {
        return Ok(Vec::new());
    }
    let mut begun = Vec::new();
    let mut settled = HashSet::new();
    for raw in lines {
        match serde_json::from_slice(&raw?) {
            Ok(Line::Importing {
                source, asset_id, ..
            }) => begun.push(UnfinishedRelocation {
                run_id,
                asset_id,
                source: source.path.to_path(),
            }),
            Ok(Line::Settled { asset_id, .. }) => {
                settled.insert(asset_id);
            }
            _ => {}
        }
    }
    begun.retain(|file| !settled.contains(&file.asset_id));
    Ok(begun)
}

/// The last line of `file`, if it reads and is short, and whether the file ends with a whole line.
fn last_line(file: &mut File) -> io::Result<(Option<Line>, bool)> {
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL)))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    let Some(body) = tail.strip_suffix(b"\n") else {
        return Ok((None, false));
    };
    let last = body.rsplit(|byte| *byte == b'\n').next().unwrap_or(body);
    Ok((serde_json::from_slice(last).ok(), true))
}

#[cfg(test)]
pub(crate) mod tests;

//! An export that can be cut off: its plan and what it has finished, kept in the library until it
//! ends (rules R1 to R3).

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::document::Stripped;
use super::plan::{Plan, Role};
use super::run::Failure;
use crate::lifecycle::{LifecycleError, Workspace};

const PLAN: &str = "plan.json";
const JOURNAL: &str = "journal.jsonl";

/// A file that is written, as the manifest lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Written {
    pub path: String,
    pub asset_id: Uuid,
    pub role: Role,
    pub size: u64,
    pub sha256: String,
    /// The newest record of the asset's history when it was written.
    pub provenance_head: Option<String>,
    pub stripped: Vec<Stripped>,
}

/// A finished archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FinishedPart {
    pub size: u64,
    pub sha256: String,
    pub files: usize,
    pub stripped: BTreeMap<Stripped, usize>,
    pub failed: Vec<Failure>,
}

/// One line of the journal.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Line {
    File(Written),
    Part { at: usize, part: FinishedPart },
}

/// A job as a list shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JobSummary {
    /// The job.
    pub id: Uuid,
    /// When it was planned.
    pub created: Timestamp,
    /// Where it writes.
    pub destination: PathBuf,
    /// How many files it writes.
    pub files: usize,
    /// How many of them are finished.
    pub finished: usize,
}

/// What a journal says is finished.
#[derive(Debug, Default)]
struct Finished {
    files: BTreeMap<String, Written>,
    parts: BTreeMap<usize, FinishedPart>,
    /// How many bytes of the journal are whole lines. The last line may be cut off, and what it
    /// was about is written again.
    whole: u64,
    /// How many whole lines this version cannot read.
    unknown: usize,
}

impl Finished {
    fn read(journal: &Path) -> io::Result<Self> {
        let mut found = Self::default();
        let mut lines = match File::open(journal) {
            Ok(file) => BufReader::new(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(found),
            Err(error) => return Err(error),
        };
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = lines.read_until(b'\n', &mut line)?;
            let Some(whole) = line.strip_suffix(b"\n") else {
                return Ok(found);
            };
            found.whole += read as u64;
            match serde_json::from_slice(whole) {
                Ok(Line::File(written)) => {
                    found.files.insert(written.path.clone(), written);
                }
                Ok(Line::Part { at, part }) => {
                    found.parts.insert(at, part);
                }
                Err(error) => {
                    tracing::warn!(%error, "export: a journal entry is not known to this version");
                    found.unknown += 1;
                }
            }
        }
    }
}

/// A job's directory, and what its journal says is finished.
#[derive(Debug)]
pub(super) struct Job {
    directory: PathBuf,
    journal: File,
    /// Files in a folder, by path.
    pub files: BTreeMap<String, Written>,
    /// Archives, by their place in the plan.
    pub parts: BTreeMap<usize, FinishedPart>,
}

fn jobs(root: &Path) -> PathBuf {
    root.join(".library").join("exports")
}

impl Job {
    /// Whether the library keeps this job already.
    pub(super) fn exists(root: &Path, id: Uuid) -> bool {
        jobs(root).join(id.to_string()).join(PLAN).is_file()
    }

    /// Keep `plan`, or go on with it when it is kept already.
    pub(super) fn open(root: &Path, plan: &Plan) -> io::Result<Self> {
        let directory = jobs(root).join(plan.id.to_string());
        fs::create_dir_all(&directory)?;
        let kept = directory.join(PLAN);
        if !kept.is_file() {
            let new = directory.join("plan.json.new");
            let mut file = File::create(&new)?;
            file.write_all(&serde_json::to_vec(plan)?)?;
            file.sync_all()?;
            fs::rename(new, kept)?;
        }
        let path = directory.join(JOURNAL);
        let Finished {
            files,
            parts,
            whole,
            unknown,
        } = Finished::read(&path)?;
        if unknown > 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "its journal has entries this version does not know; go on with the version that \
                 wrote them",
            ));
        }
        let journal = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        journal.set_len(whole)?;
        drop(journal);
        let journal = OpenOptions::new().append(true).open(&path)?;
        Ok(Self {
            directory,
            journal,
            files,
            parts,
        })
    }

    fn append(&mut self, line: &Line) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(line)?;
        bytes.push(b'\n');
        self.journal.write_all(&bytes)?;
        self.journal.sync_data()
    }

    pub(super) fn file_done(&mut self, written: Written) -> io::Result<()> {
        let path = written.path.clone();
        let line = Line::File(written);
        self.append(&line)?;
        if let Line::File(written) = line {
            self.files.insert(path, written);
        }
        Ok(())
    }

    pub(super) fn part_done(&mut self, at: usize, part: &FinishedPart) -> io::Result<()> {
        self.append(&Line::Part {
            at,
            part: part.clone(),
        })?;
        self.parts.insert(at, part.clone());
        Ok(())
    }

    /// Forget the job.
    pub(super) fn remove(self) -> io::Result<()> {
        drop(self.journal);
        remove(&self.directory)
    }
}

fn remove(directory: &Path) -> io::Result<()> {
    // The plan first: a directory without one is no job.
    for name in [PLAN, JOURNAL] {
        match fs::remove_file(directory.join(name)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    fs::remove_dir(directory)
}

fn failed(error: &io::Error) -> LifecycleError {
    LifecycleError::Io(format!("export job: {error}"))
}

impl Workspace {
    /// The plan of an export that has not ended.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] when there is no such job, [`LifecycleError::Io`] when it
    /// cannot be read.
    pub fn export_plan(&self, job: &Uuid) -> Result<Plan, LifecycleError> {
        let path = jobs(self.root()).join(job.to_string()).join(PLAN);
        let bytes = fs::read(path).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => LifecycleError::NotFound(format!("export job {job}")),
            _ => failed(&error),
        })?;
        serde_json::from_slice(&bytes).map_err(|error| failed(&error.into()))
    }

    /// The exports that were cut off, oldest first.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Io`] when they cannot be read.
    pub fn export_jobs(&self) -> Result<Vec<JobSummary>, LifecycleError> {
        let listed = match fs::read_dir(jobs(self.root())) {
            Ok(listed) => listed,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(failed(&error)),
        };
        let mut found = Vec::new();
        for entry in listed {
            let name = entry.map_err(|error| failed(&error))?.file_name();
            let id = name.to_str().and_then(|name| name.parse().ok());
            let Some(id) = id.filter(|id| Job::exists(self.root(), *id)) else {
                continue;
            };
            let plan = self.export_plan(&id)?;
            let journal = jobs(self.root()).join(id.to_string()).join(JOURNAL);
            let job = Finished::read(&journal).map_err(|error| failed(&error))?;
            let in_parts: usize = job
                .parts
                .keys()
                .filter_map(|at| Some(plan.parts.get(*at)?.entries.len()))
                .sum();
            found.push(JobSummary {
                id,
                created: plan.created,
                files: plan.entries().count(),
                finished: job.files.len() + in_parts,
                destination: plan.destination,
            });
        }
        found.sort_by_key(|job| job.id);
        Ok(found)
    }

    /// Give an export up. What it finished stays where it was written.
    ///
    /// # Errors
    ///
    /// As [`export_plan`](Self::export_plan).
    pub fn cancel_export(&self, job: &Uuid) -> Result<(), LifecycleError> {
        let plan = self.export_plan(job)?;
        super::run::remove_partial(&plan);
        remove(&jobs(self.root()).join(job.to_string())).map_err(|error| failed(&error))?;
        tracing::info!(%job, "export: cancelled");
        Ok(())
    }
}

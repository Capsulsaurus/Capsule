//! An edit folder: photos sent out for another program, and what comes back (SSoT: design/export §
//! Edit Folder).
//!
//! [`Workspace::send_to_edit`] writes photos into a folder under the names an archive export gives
//! them. [`Workspace::collect_edits`] brings back what a program made there. Between the two stands
//! [`RECORD`], a file in the folder that says which asset each file is of. It is the only memory:
//! the library keeps nothing of an edit folder, so the folder can be renamed, moved or deleted.
//!
//! Neither writes over a file or deletes one. Both look at the folder as it is, so a run that was
//! cut off is finished by the same command.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Write as _};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::document;
use super::names::{self, Taken, Target};
use super::options::{Container, ExportOptions, Folders, Selection, Sidecars};
use super::plan::{Entry, Part, Place, PlanError, Refusal, Renamed, Role};
use super::run::{self, Event, Failure, Originals, RunError};
use crate::import::scanner::is_os_folder_metadata;
use crate::lifecycle::{LifecycleError, Places, Workspace};

mod collect;
mod whole;

pub use self::collect::{Brought, Collected, FailedFile, Kind, Unmatched, UnmatchedReason};

/// The file that says which asset each file of the folder is of.
pub const RECORD: &str = "capsule-edit.json";
/// Its `format`, which is its first key.
const FORMAT: &str = "capsule-edit-folder/v1";
/// What the format of every version starts with.
pub(crate) const FORMAT_FAMILY: &str = "capsule-edit-folder/";
/// The record while it is written.
const RECORD_TEMPORARY: &str = ".capsule-edit.json.tmp";

/// Why nothing was sent or collected.
#[derive(Debug, thiserror::Error)]
pub enum EditError {
    /// The folder has files and no record, so it is not known what they are.
    #[error(
        "{0} is in the folder, which is not an edit folder; choose one that is empty or does not \
         exist"
    )]
    Occupied(PathBuf),
    /// There is no record to match files by.
    #[error("{0} is not an edit folder: it has no {RECORD}")]
    NoRecord(PathBuf),
    /// The record is there and cannot be used.
    #[error("{RECORD} cannot be read: {0}")]
    BadRecord(String),
    /// A program that works there would change the library.
    #[error("{0} is inside the library; choose a folder outside it")]
    InLibrary(PathBuf),
    /// The folder could not be read or written.
    #[error("the edit folder cannot be used: {0}")]
    Folder(#[source] io::Error),
    /// The photos could not be planned.
    #[error(transparent)]
    Plan(#[from] PlanError),
    /// The files could not be written.
    #[error(transparent)]
    Run(#[from] RunError),
    /// The library could not be read.
    #[error(transparent)]
    Library(#[from] LifecycleError),
}

/// What a file of the folder is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum What {
    /// A photo that was sent.
    Photo,
    /// The metadata Capsule wrote beside one. The asset is the photo.
    Xmp,
    /// A file that is attached to its photo in the library.
    Attached,
    /// A picture that was collected.
    Result,
}

/// A file as the file system shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Seen {
    size: u64,
    modified: Option<Timestamp>,
}

impl Seen {
    fn of(meta: &fs::Metadata) -> Self {
        let modified = meta.modified().ok();
        Self {
            size: meta.len(),
            modified: modified.and_then(|at| Timestamp::try_from(at).ok()),
        }
    }
}

/// What the record says of one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Filed {
    asset: Uuid,
    what: What,
    /// The bytes that were written there, or that were collected from there last.
    sha256: String,
    /// How the file looked then, which spares reading a large picture again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seen: Option<Seen>,
}

/// [`RECORD`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    format: String,
    /// Of the folder, whatever it is called.
    id: Uuid,
    /// By path from the folder, with `/` between folders.
    files: BTreeMap<String, Filed>,
}

impl Record {
    fn new() -> Self {
        Self {
            format: FORMAT.to_owned(),
            id: Uuid::now_v7(),
            files: BTreeMap::new(),
        }
    }

    /// The record of `folder`, or `None` where there is none.
    fn read(folder: &Path) -> Result<Option<Self>, EditError> {
        /// What every version has.
        #[derive(Deserialize)]
        struct Head {
            format: String,
        }

        let path = folder.join(RECORD);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Err(EditError::BadRecord("it is no plain file".to_owned())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(EditError::Folder(error)),
        }
        let open = || File::open(&path).map(BufReader::new);
        let bad = |error: serde_json::Error| EditError::BadRecord(error.to_string());
        let head: Head =
            serde_json::from_reader(open().map_err(EditError::Folder)?).map_err(bad)?;
        if head.format != FORMAT {
            return Err(EditError::BadRecord(format!(
                "its format is {}, which this version does not know",
                head.format
            )));
        }
        serde_json::from_reader(open().map_err(EditError::Folder)?)
            .map(Some)
            .map_err(bad)
    }

    /// Put the record in the place of the one that is there, in one step.
    fn write(&self, folder: &Path) -> Result<(), EditError> {
        let temporary = folder.join(RECORD_TEMPORARY);
        let mut bytes = serde_json::to_vec_pretty(self).expect("the record has string keys");
        bytes.push(b'\n');
        let written = File::create(&temporary)
            .and_then(|mut file| file.write_all(&bytes).and_then(|()| file.sync_all()))
            .and_then(|()| fs::rename(&temporary, folder.join(RECORD)));
        written.map_err(EditError::Folder)?;
        tracing::debug!(files = self.files.len(), "edit folder: record written");
        Ok(())
    }
}

/// Whether `name` is one plain name, so that nothing is written outside the folder whatever the
/// record says. Other computers can write to it.
fn is_plain(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\'])
}

/// Whether a file is none of the user's: hidden, or written by an operating system for itself.
fn is_not_the_users(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    name.starts_with('.') || is_os_folder_metadata(path)
}

/// What to send, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Order {
    /// Which photos.
    pub selection: Selection,
    /// Hidden ones too.
    pub include_hidden: bool,
    /// Say what would be written and write nothing.
    pub dry_run: bool,
}

/// What a send did, or would do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Sent {
    /// The edit folder.
    pub folder: PathBuf,
    /// Whether nothing was written because that was asked for.
    pub dry_run: bool,
    /// Whether it ran to its end. The same command goes on with one that was stopped.
    pub finished: bool,
    /// The files that were written, by their names in the folder.
    pub written: Vec<String>,
    /// Their size in bytes, as planned.
    pub bytes: u64,
    /// How many of the photos were in the folder before.
    pub already_there: usize,
    /// The photos that have another name there than the one they were imported with.
    pub renamed: Vec<Renamed>,
    /// What the reader of the search has to know.
    pub search_remarks: Vec<String>,
    /// What was asked for and may not leave.
    pub refused: Vec<Refusal>,
    /// What could not be written.
    pub failed: Vec<Failure>,
}

impl Sent {
    /// Whether everything asked for is in the folder.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.finished && self.refused.is_empty() && self.failed.is_empty()
    }
}

/// The options of an archive export into one folder, with the metadata as XMP alone: the JSON is for
/// Capsule, which has the record here.
fn options(selection: Selection, include_hidden: bool) -> ExportOptions {
    let mut options = ExportOptions::archive(selection);
    options.include_hidden = include_hidden;
    options.container = Container::Folder;
    options.folders = Folders::None;
    options.sidecars = Sidecars {
        xmp: true,
        json: false,
    };
    options
}

impl Workspace {
    /// Copy the photos of `order` into the edit folder `folder`, each with its attached files and an
    /// XMP. What is there stays as it is, a photo that was sent before included.
    ///
    /// # Errors
    ///
    /// [`EditError`]. What goes wrong for one photo is in the report instead.
    #[tracing::instrument(skip_all, fields(dry_run = order.dry_run))]
    pub fn send_to_edit(
        &self,
        order: Order,
        folder: &Path,
        places: Places<'_>,
        originals: &mut dyn Originals,
        on_event: &mut dyn FnMut(Event<'_>) -> ControlFlow<()>,
    ) -> Result<Sent, EditError> {
        let Order {
            selection,
            include_hidden,
            dry_run,
        } = order;
        self.check_outside(folder)?;
        let listed = names_in(folder)?;
        let mut record = match Record::read(folder)? {
            Some(record) => record,
            None => match listed.iter().find(|path| !is_not_the_users(path)) {
                Some(path) => return Err(EditError::Occupied(path.clone())),
                None => Record::new(),
            },
        };

        let mut taken = Taken::default();
        taken.file(RECORD);
        for path in &listed {
            taken.file(&path.file_name().unwrap_or_default().to_string_lossy());
        }
        for path in record.files.keys() {
            taken.file(path);
        }
        let is_picture = |filed: &&Filed| matches!(filed.what, What::Photo | What::Result);
        let there = record.files.values().filter(is_picture);
        let place = Place {
            // Another computer opens the folder, so its names are those every system takes.
            target: Target::Portable,
            taken,
            there: there.map(|filed| filed.asset).collect(),
        };
        let options = options(selection, include_hidden);
        let (mut plan, sent) = self.plan_in(options, folder.to_owned(), places, place)?;
        plan.id = record.id;
        let mut entries = self.not_there(&record, &sent, &plan.options, folder);
        // A run that was cut off is no more than photos that are not there yet.
        for entry in &entries {
            if entry.role == Role::Xmp {
                let sha256 = self.sha256_of(entry, &plan.options);
                if let Some(filed) = record.files.get_mut(&entry.path) {
                    filed.sha256 = sha256;
                }
            }
        }
        for entry in plan.parts.iter().flat_map(|part| &part.entries) {
            let filed = Filed {
                asset: entry.asset,
                what: match entry.role {
                    Role::Xmp | Role::Json => What::Xmp,
                    _ if self.photo_of(&entry.asset).is_some() => What::Attached,
                    _ => What::Photo,
                },
                sha256: self.sha256_of(entry, &plan.options),
                seen: None,
            };
            record.files.insert(entry.path.clone(), filed);
        }
        entries.extend(plan.parts.drain(..).flat_map(|part| part.entries));
        plan.parts = vec![Part {
            name: None,
            entries,
        }];

        let mut report = Sent {
            folder: folder.to_owned(),
            dry_run,
            finished: true,
            written: Vec::new(),
            bytes: plan.parts[0].bytes(),
            already_there: sent.len(),
            renamed: plan.renamed.clone(),
            search_remarks: plan.search_remarks.clone(),
            refused: plan.refused.clone(),
            failed: Vec::new(),
        };
        if dry_run || plan.parts[0].entries.is_empty() {
            report.written = plan.entries().map(|entry| entry.path.clone()).collect();
            return Ok(report);
        }

        fs::create_dir_all(folder).map_err(EditError::Folder)?;
        // Before the files, so that none is ever there that the record does not name.
        record.write(folder)?;
        let done = run::write_missing(self, &plan, originals, on_event)?;
        for written in &done.written {
            if let Some(filed) = record.files.get_mut(&written.path) {
                let meta = fs::symlink_metadata(folder.join(&written.path));
                filed.seen = meta.ok().map(|meta| Seen::of(&meta));
                filed.sha256.clone_from(&written.sha256);
            }
        }
        record.write(folder)?;
        report.written = done.written.into_iter().map(|file| file.path).collect();
        report.failed = done.failed;
        report.finished = done.finished;
        tracing::info!(
            written = report.written.len(),
            already_there = report.already_there,
            refused = report.refused.len(),
            failed = report.failed.len(),
            finished = report.finished,
            "edit folder: sent"
        );
        Ok(report)
    }

    /// Refuse a folder in the library.
    fn check_outside(&self, folder: &Path) -> Result<(), EditError> {
        let whole = std::path::absolute(folder).map_err(EditError::Folder)?;
        let real = whole.ancestors().find_map(|path| path.canonicalize().ok());
        let root = self.root().canonicalize().map_err(EditError::Folder)?;
        if real.is_some_and(|real| real.starts_with(&root)) {
            return Err(EditError::InLibrary(folder.to_owned()));
        }
        Ok(())
    }

    /// The files of the photos `sent` that the record names and the folder does not have.
    fn not_there(
        &self,
        record: &Record,
        sent: &[Uuid],
        options: &ExportOptions,
        folder: &Path,
    ) -> Vec<Entry> {
        let sent: BTreeSet<Uuid> = sent.iter().copied().collect();
        let mut entries = Vec::new();
        for (path, filed) in &record.files {
            let photo = self.photo_of(&filed.asset).unwrap_or(filed.asset);
            let role = match filed.what {
                What::Photo | What::Attached => Role::Original,
                What::Xmp => Role::Xmp,
                // It is the editor's file, and the library has it.
                What::Result => continue,
            };
            let is_there = || folder.join(path).symlink_metadata().is_ok();
            let Some(asset) = self.asset(&filed.asset).filter(|_| sent.contains(&photo)) else {
                continue;
            };
            if !is_plain(path) || is_there() {
                continue;
            }
            let size = match role {
                Role::Xmp => {
                    let (copy, _) = document::strip(&asset.sidecar, options);
                    document::xmp(&copy, options.location).len() as u64
                }
                _ => asset
                    .chain
                    .records()
                    .first()
                    .map_or(0, |create| create.manifest.core.plaintext_size),
            };
            entries.push(Entry {
                path: path.clone(),
                asset: filed.asset,
                role,
                size,
                remote: !self.has_original(&filed.asset),
            });
        }
        // A photo goes before what is written of it.
        entries.sort_by_key(|entry| entry.role != Role::Original);
        entries
    }

    /// The digest of the bytes that `entry` is written with.
    fn sha256_of(&self, entry: &Entry, options: &ExportOptions) -> String {
        let Some(asset) = self.asset(&entry.asset) else {
            return String::new();
        };
        if entry.role == Role::Original {
            return asset.sidecar.hash.to_hex();
        }
        let (copy, _) = document::strip(&asset.sidecar, options);
        let bytes = document::xmp(&copy, options.location);
        capsule_core::crypto::hash::hash_bytes(&bytes).to_hex()
    }
}

/// Every name directly in `folder`, none where it does not exist.
fn names_in(folder: &Path) -> Result<Vec<PathBuf>, EditError> {
    let listed = match fs::read_dir(folder) {
        Ok(listed) => listed,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(EditError::Folder(error)),
    };
    listed
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<_>>()
        .map_err(EditError::Folder)
}

/// `name` as two names are compared, whatever wrote them.
fn key(name: &str) -> String {
    names::key(name)
}

#[cfg(test)]
mod tests;

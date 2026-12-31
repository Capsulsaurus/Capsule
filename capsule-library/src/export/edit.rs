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

use capsule_core::import::group::{may_be_sidecar, photo_of_sidecar};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::document;
use super::names::{self, Taken, Target};
use super::options::{Container, ExportOptions, Folders, Selection, Sidecars};
use super::place::{begin, digest};
use super::plan::{Entry, Part, Place, Plan, PlanError, Refusal, Renamed, Role, stem_of};
use super::run::{Event, Failure, Missing, Originals, RunError};
use crate::import::Interlude;
use crate::import::scanner::is_os_folder_metadata;
use crate::lifecycle::{AttachedFile, LifecycleError, Places, Workspace};

mod collect;
mod whole;

pub use self::collect::{
    Attend, Brought, Collected, FailedFile, Far, Kind, Unmatched, UnmatchedReason,
};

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
    /// Of a photo that was sent and came back with other bytes, the asset those are. `asset` goes on
    /// naming the photo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    came_back: Option<Uuid>,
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
        // Always a new file. Another computer can have put a link there, and what that leads to is not
        // to be written over.
        let written = begin(&temporary)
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
    /// The files attached to one of those photos whose copy in the folder is not what the library has
    /// now. It stays as it is, and a collect takes one that was changed there.
    pub differing: Vec<String>,
    /// The photos that have another name there than the one they were imported with.
    pub renamed: Vec<Renamed>,
    /// For how many photos the XMP that this send writes has a name that no other program looks for,
    /// because the user's files have the usual ones.
    pub xmp_aside: usize,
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

/// A send that is under way.
struct Sending {
    plan: Plan,
    record: Record,
    report: Sent,
    /// Writes the files. `None` when there is nothing to write.
    missing: Option<Missing>,
}

impl Sending {
    /// Write the next file. False when there is none, or the run was stopped.
    fn step(
        &mut self,
        workspace: &Workspace,
        originals: &mut dyn Originals,
        on_event: &mut dyn FnMut(Event<'_>) -> ControlFlow<()>,
    ) -> Result<bool, EditError> {
        let Some(missing) = &mut self.missing else {
            return Ok(false);
        };
        if let Some(entry) = missing.next(&self.plan).filter(|e| e.role == Role::Xmp) {
            // The photo can have got a star since the plan. Noted first, or a run that is cut off
            // after the file leaves one that looks like the work of another program.
            let sha256 = workspace.sha256_of(entry, &self.plan.options);
            if let Some(filed) = self.record.files.get_mut(&entry.path)
                && filed.sha256 != sha256
            {
                filed.sha256 = sha256;
                self.record.write(&self.plan.destination)?;
            }
        }
        Ok(missing.step(workspace, &self.plan, originals, on_event)?)
    }

    /// Note how the files look, and report.
    fn end(
        self,
        on_event: &mut dyn FnMut(Event<'_>) -> ControlFlow<()>,
    ) -> Result<Sent, EditError> {
        let Self {
            plan,
            mut record,
            mut report,
            missing,
        } = self;
        let Some(done) = missing else {
            report.written = plan.entries().map(|entry| entry.path.clone()).collect();
            return Ok(report);
        };
        for written in &done.written {
            if let Some(filed) = record.files.get_mut(&written.path) {
                let meta = fs::symlink_metadata(plan.destination.join(&written.path));
                filed.seen = meta.ok().map(|meta| Seen::of(&meta));
                filed.sha256.clone_from(&written.sha256);
            }
        }
        record.write(&plan.destination)?;
        report.finished = done.is_finished(&plan);
        if report.finished {
            // It is over, so there is nothing left to stop.
            let _ = on_event(Event::Finished {
                files: done.written.len(),
            });
        }
        report.written = done.written.into_iter().map(|file| file.path).collect();
        report.failed = done.failed;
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
        let mut sending = self.begin_sending(order, folder, places, on_event)?;
        while sending.step(self, originals, on_event)? {}
        sending.end(on_event)
    }

    /// [`send_to_edit`](Self::send_to_edit), letting `interlude` use the workspace between two files.
    /// A file is written with what the library has when its turn comes.
    ///
    /// # Errors
    ///
    /// As [`send_to_edit`](Self::send_to_edit).
    #[tracing::instrument(skip_all, fields(dry_run = order.dry_run))]
    pub fn send_to_edit_beside(
        &mut self,
        order: Order,
        folder: &Path,
        places: Places<'_>,
        originals: &mut dyn Originals,
        on_event: &mut dyn FnMut(Event<'_>) -> ControlFlow<()>,
        interlude: &mut dyn Interlude,
    ) -> Result<Sent, EditError> {
        let mut sending = self.begin_sending(order, folder, places, on_event)?;
        while sending.step(self, originals, on_event)? {
            if interlude.waiting() {
                interlude.serve(self);
            }
        }
        sending.end(on_event)
    }

    /// Plan a send, and note in the folder what it writes.
    fn begin_sending(
        &self,
        order: Order,
        folder: &Path,
        places: Places<'_>,
        on_event: &mut dyn FnMut(Event<'_>) -> ControlFlow<()>,
    ) -> Result<Sending, EditError> {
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

        let is_picture = |filed: &&Filed| matches!(filed.what, What::Photo | What::Result);
        let mut taken = Taken::default();
        taken.file(RECORD);
        for path in &listed {
            taken.file(&path.file_name().unwrap_or_default().to_string_lossy());
        }
        for path in record.files.keys() {
            taken.file(path);
        }
        // What is made of a photo gets a name that begins with the photo's, so none may begin with
        // that of two.
        let in_folder = listed.iter().filter_map(|path| path.file_name());
        let recorded = record.files.iter().filter(|(_, filed)| is_picture(filed));
        let pictures = in_folder
            .map(Path::new)
            .chain(recorded.map(|(path, _)| Path::new(path)));
        for picture in pictures.filter(|path| !may_be_sidecar(path)) {
            taken.stem(&stem_of(picture));
        }
        let there = record
            .files
            .values()
            .filter(|filed| filed.what != What::Xmp);
        let place = Place {
            // Another computer opens the folder, so its names are those every system takes.
            target: Target::Portable,
            taken,
            there: there.map(|filed| filed.asset).collect(),
            one_stem_each: true,
        };
        let options = options(selection, include_hidden);
        let (mut plan, sent) = self.plan_in(options, folder.to_owned(), places, place)?;
        plan.id = record.id;
        let mut entries = self.not_there(&record, &sent, &plan.options, folder);
        let (attached, differing) = self.attached_since(&record, &sent, &listed);
        entries.extend(attached);
        // A photo goes before what is written of it.
        entries.sort_by_key(|entry| entry.role != Role::Original);
        entries.extend(plan.parts.drain(..).flat_map(|part| part.entries));
        // A run that was cut off is no more than photos that are not there yet.
        for entry in &entries {
            let filed = Filed {
                asset: entry.asset,
                what: match entry.role {
                    Role::Xmp | Role::Json => What::Xmp,
                    _ if self.photo_of(&entry.asset).is_some() => What::Attached,
                    _ => What::Photo,
                },
                sha256: self.sha256_of(entry, &plan.options),
                seen: None,
                came_back: None,
            };
            record.files.insert(entry.path.clone(), filed);
        }
        plan.parts = vec![Part {
            name: None,
            entries,
        }];

        let report = Sent {
            folder: folder.to_owned(),
            dry_run,
            finished: true,
            written: Vec::new(),
            bytes: plan.parts[0].bytes(),
            already_there: sent.len(),
            differing,
            renamed: plan.renamed.clone(),
            xmp_aside: plan.xmp_aside(),
            search_remarks: plan.search_remarks.clone(),
            refused: plan.refused.clone(),
            failed: Vec::new(),
        };
        let missing = if dry_run || plan.parts[0].entries.is_empty() {
            None
        } else {
            fs::create_dir_all(folder).map_err(EditError::Folder)?;
            // Before the files, so that none is ever there that the record does not name.
            record.write(folder)?;
            Some(Missing::start(&plan, on_event)?)
        };
        Ok(Sending {
            plan,
            record,
            report,
            missing,
        })
    }

    /// The photos of the edit folder `folder` that nothing came back for yet: no finished picture
    /// that is stacked with them, and no change of the photo itself. One in the trash is not among
    /// them.
    ///
    /// # Errors
    ///
    /// The folder or its record cannot be read.
    pub fn out_for_editing(&self, folder: &Path) -> Result<Vec<Uuid>, EditError> {
        let record = Record::read(folder)?.ok_or_else(|| EditError::NoRecord(folder.to_owned()))?;
        let results = record.files.values();
        let results = results.filter(|filed| filed.what == What::Result);
        let done: BTreeSet<Uuid> = results
            .filter_map(|filed| self.stack_of(&filed.asset))
            .collect();
        let is_out = |filed: &&Filed| {
            let asset = self.asset(&filed.asset);
            filed.what == What::Photo
                && !self.is_trashed(&filed.asset)
                && asset.is_some_and(|asset| asset.sidecar.hash.to_hex() == filed.sha256)
                && self
                    .stack_of(&filed.asset)
                    .is_none_or(|stack| !done.contains(&stack))
        };
        let out: BTreeSet<Uuid> = record
            .files
            .values()
            .filter(is_out)
            .map(|filed| filed.asset)
            .collect();
        Ok(out.into_iter().collect())
    }

    /// The stack that `asset` is in.
    fn stack_of(&self, asset: &Uuid) -> Option<Uuid> {
        let register = self.asset(asset)?.sidecar.stack_membership.get()?;
        register.as_ref().map(|member| member.stack_id)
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
            let role = match filed.what {
                What::Photo | What::Attached => Role::Original,
                What::Xmp => Role::Xmp,
                // It is the editor's file, and the library has it.
                What::Result => continue,
            };
            let is_there = || folder.join(path).symlink_metadata().is_ok();
            // A file attached to a photo is one of these only where it was asked for by itself.
            let asked_for = sent.contains(&filed.asset);
            let Some(asset) = self.asset(&filed.asset).filter(|_| asked_for) else {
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
        entries
    }

    /// The current version of each file attached to the photos `sent` that the folder does not have,
    /// under the name the photo's name there gives it. With them come the names in the folder that
    /// have other bytes than the library has now. What is in the folder is never written over.
    fn attached_since(
        &self,
        record: &Record,
        sent: &[Uuid],
        listed: &[PathBuf],
    ) -> (Vec<Entry>, Vec<String>) {
        let wanted: BTreeSet<Uuid> = sent.iter().copied().collect();
        let listed: BTreeMap<String, &PathBuf> = listed
            .iter()
            .map(|path| {
                let name = path.file_name().unwrap_or_default();
                (key(&name.to_string_lossy()), path)
            })
            .collect();
        let (mut photos, mut attached) = (BTreeMap::new(), BTreeMap::new());
        for (path, filed) in record.files.iter().filter(|(path, _)| is_plain(path)) {
            match filed.what {
                // The name it was sent under, and not that of a result.
                What::Photo => drop(photos.insert(filed.asset, path)),
                What::Result => drop(photos.entry(filed.asset).or_insert(path)),
                What::Attached => drop(attached.insert(filed.asset, path)),
                What::Xmp => {}
            }
        }
        let pictures: Vec<PathBuf> = record
            .files
            .iter()
            .filter(|(_, filed)| matches!(filed.what, What::Photo | What::Result))
            .map(|(path, _)| PathBuf::from(path))
            .collect();
        // The names that are given. One of an asset that this library does not have is free.
        let mut given: BTreeSet<String> = record
            .files
            .iter()
            .filter(|(_, filed)| self.asset(&filed.asset).is_some())
            .map(|(path, _)| key(path))
            .collect();
        let (mut entries, mut differing) = (Vec::new(), Vec::new());
        for (photo, files) in self.attached_by_photo(&wanted) {
            let (Some(beside), Some(asset)) = (photos.get(&photo), self.asset(&photo)) else {
                continue;
            };
            let versions = self.in_versions(files);
            for file in versions.iter().filter(|file| file.current) {
                let Some(held) = self.asset(&file.asset_id) else {
                    continue;
                };
                let same = |one: &&AttachedFile| {
                    one.name.as_deref().map(key) == file.name.as_deref().map(key)
                };
                let mut before = versions.iter().filter(same);
                let recorded = before.find_map(|one| attached.get(&one.asset_id));
                let name = recorded.map_or_else(
                    || {
                        let imported = asset.sidecar.original_filename.as_deref();
                        let own = file.name.as_deref().unwrap_or_default();
                        name_beside(own, beside, imported, &pictures, &given)
                    },
                    |path| (*path).clone(),
                );
                given.insert(key(&name));
                if let Some(path) = listed.get(&key(&name)) {
                    // Not followed where it is a link, which is never the library's copy.
                    let is_file = path.symlink_metadata().is_ok_and(|meta| meta.is_file());
                    let there = if is_file { digest(path).ok() } else { None };
                    if there != Some(held.sidecar.hash.to_hex()) {
                        differing.push(name);
                    }
                    continue;
                }
                let recorded = held.chain.records().first();
                entries.push(Entry {
                    path: name,
                    asset: file.asset_id,
                    role: Role::Original,
                    size: recorded.map_or(0, |create| create.manifest.core.plaintext_size),
                    remote: !self.has_original(&file.asset_id),
                });
            }
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        differing.sort_unstable();
        (entries, differing)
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

/// The name of the attached file `own` beside its photo, which was `imported` and is `beside` in the
/// folder with its `pictures`: its own where the photo has its own, and else after the photo's name
/// there. It is none that is `given`.
fn name_beside(
    own: &str,
    beside: &str,
    imported: Option<&str>,
    pictures: &[PathBuf],
    given: &BTreeSet<String>,
) -> String {
    let named = collect::attached_name(own, imported.unwrap_or(beside), Some(beside));
    let is_of_photo =
        |name: &String| photo_of_sidecar(name.as_ref(), pictures) == Some(&PathBuf::from(beside));
    let named = Some(named).filter(|name| Target::Portable.holds(name) && is_of_photo(name));
    let suffix = Path::new(own).extension().unwrap_or_default();
    let suffix = suffix.to_string_lossy();
    let numbered = (2..).map(|n| format!("{beside}.{n}.{suffix}"));
    named
        .into_iter()
        .chain([format!("{beside}.{suffix}")])
        .chain(numbered)
        .find(|name| !given.contains(&key(name)))
        .expect("the numbers do not end")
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

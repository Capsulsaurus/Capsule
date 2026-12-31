//! Bringing back what a program made in an edit folder (rules E5 to E10).
//!
//! Every file is judged by its bytes against the record and against the library, so a run that was
//! cut off leaves nothing that the next one would do twice. The record is written last.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use capsule_core::crypto::hash::Hash32;
use capsule_core::domain::ImportMode;
use capsule_core::import::group::{RAW_EXTS, is_video, may_be_sidecar, photo_of_sidecar};
use serde::Serialize;
use unicode_normalization::UnicodeNormalization as _;
use uuid::Uuid;

use super::whole::is_whole;
use super::{EditError, Filed, RECORD, Record, Seen, What, is_not_the_users, key};
use crate::exif::ResolvedCapture;
use crate::import::executor::stack_with;
use crate::import::record::{RunRecorder, RunState, SeenSource};
use crate::import::staging::{Kept, ReadError, StagedSource, Staging};
use crate::lifecycle::{
    LifecycleError, SidecarEnrichment, SignedImportOptions, Workspace, watched_from_now,
};

/// What came back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A new picture, which goes into the stack of its photo.
    Picture,
    /// A photo that was sent and has other bytes now. The original stays, and this goes into its
    /// stack.
    ChangedPhoto,
    /// A file attached to its photo, new or as a newer version.
    Attached,
}

/// A file that was collected, or would be.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Brought {
    /// Its path in the folder.
    pub path: String,
    /// What it is.
    pub kind: Kind,
    /// The photo it is of.
    pub photo: Uuid,
    /// The asset it is in the library. `None` in a dry run.
    pub asset: Option<Uuid>,
    /// Whether it is in one stack with its photo. A photo and a picture that are in two stacks
    /// already stay there. Always `true` for an attached file, which is in none.
    pub stacked: bool,
}

/// Why a file is not collected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnmatchedReason {
    /// No photo of the folder has a name that this one starts with.
    NoPhoto,
    /// More than one has, and nothing tells them apart.
    SeveralPhotos,
    /// The photo is in the trash or not in this library.
    PhotoGone,
    /// The library has this very picture in the trash.
    InTrash,
    /// Its name is not Unicode.
    Name,
    /// It is a link, which is not followed, or something else that is no plain file.
    NotAFile,
}

impl std::fmt::Display for UnmatchedReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoPhoto => "no photo of this folder has such a name",
            Self::SeveralPhotos => "several photos of this folder have such a name",
            Self::PhotoGone => "its photo is in the trash or not in this library",
            Self::InTrash => "the same picture is in the trash",
            Self::Name => "its name is not Unicode",
            Self::NotAFile => "it is a link or something else that is no plain file",
        })
    }
}

/// A file that stays where it is and is in no library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unmatched {
    /// Its path in the folder.
    pub path: String,
    /// Why.
    pub reason: UnmatchedReason,
}

/// A file that could not be read or imported, or that was imported and could not be put into the stack
/// of its photo. The next collect tries again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FailedFile {
    /// Its path in the folder.
    pub path: String,
    /// The asset it is in the library, where only the stack is missing.
    pub asset: Option<Uuid>,
    /// Why.
    pub reason: String,
}

/// What a collect did, or would do.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct Collected {
    /// The edit folder.
    pub folder: PathBuf,
    /// Whether nothing was written because that was asked for.
    pub dry_run: bool,
    /// Whether it ran to its end. The next collect goes on with one that was stopped.
    pub finished: bool,
    /// The files that are in the library now and were not before.
    pub collected: Vec<Brought>,
    /// How many files are as they were sent or collected.
    pub unchanged: usize,
    /// How many files the library had already, although the folder did not say so, or it had them
    /// without the stack of their photo, which they are in now.
    pub already_held: usize,
    /// The files that are as they were sent or collected, and that the user has deleted here for good
    /// since. They are not collected again.
    pub deleted: Vec<String>,
    /// The files that are still written. The next collect takes them.
    pub unfinished: Vec<String>,
    /// The files that belong to no photo.
    pub unmatched: Vec<Unmatched>,
    /// The files that could not be taken, or not be put with their photo.
    pub failed: Vec<FailedFile>,
}

impl Collected {
    /// Whether everything in the folder is in the library, each edit with its photo.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.finished
            && self.unfinished.is_empty()
            && self.unmatched.is_empty()
            && self.failed.is_empty()
    }
}

/// How far a collect is, by the files that are not as they were.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Far {
    /// The files that are done with.
    pub files: usize,
    /// All of them.
    pub total_files: usize,
    /// The size of those that are done with.
    pub bytes: u64,
    /// The size of all.
    pub total_bytes: u64,
}

/// Who is there while a collect runs. The collect holds the [`Workspace`], so a client that goes on
/// using it does so here, where no file is half done.
pub trait Attend {
    /// Wait for a moment. A file that changes meanwhile is still written. Called at most once, and
    /// not when no file looks new.
    fn settle(&mut self, workspace: &mut Workspace);

    /// Hear how far it is, before each file and after the last. A break stops the collect, and what
    /// was collected stays.
    fn between(&mut self, workspace: &mut Workspace, far: Far) -> ControlFlow<()>;
}

/// Nobody, but for a wait.
struct Alone<'a>(&'a dyn Fn());

impl Attend for Alone<'_> {
    fn settle(&mut self, _: &mut Workspace) {
        (self.0)();
    }

    fn between(&mut self, _: &mut Workspace, _: Far) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }
}

/// A file that is not known to be unchanged.
struct Found {
    /// From the folder, with `/` between folders.
    path: String,
    full: PathBuf,
    seen: Seen,
}

impl Found {
    fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

/// A photo of the folder, for a new file to be matched with.
struct Photo {
    /// Its name and its stem, as names are compared.
    whole: String,
    stem: String,
    ext: String,
    asset: Uuid,
}

/// Which photo `name` was made of: the one with the longest stem that `name` starts with, up to its
/// end or a character that is neither a letter nor a digit. So `IMG_1_DxO.jpg` is of `IMG_1.nef` and
/// not of `IMG_10.nef`. Of photos that share a stem it is the one whose whole name `name` starts
/// with, else one of the same kind, a video or a picture. Where those are one stack it is the RAW, and
/// where they are not, nothing tells them apart.
fn photo_of(
    name: &str,
    photos: &[Photo],
    are_one: impl Fn(&Uuid, &Uuid) -> bool,
) -> Result<Uuid, UnmatchedReason> {
    let name = key(name);
    let (stem, ext) = name.rsplit_once('.').unwrap_or((&name, ""));
    let starts = |photo: &&Photo| {
        let after = stem.strip_prefix(photo.stem.as_str());
        after.is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
    };
    let rank = |photo: &Photo| {
        (
            Reverse(photo.stem.len()),
            !name.starts_with(&photo.whole),
            is_video(&photo.ext) != is_video(ext),
        )
    };
    let first = photos.iter().filter(starts).map(rank).min();
    let first = first.ok_or(UnmatchedReason::NoPhoto)?;
    let equal = photos.iter().filter(starts);
    let equal: Vec<&Photo> = equal.filter(|photo| rank(photo) == first).collect();
    let is_raw = |photo: &&&Photo| RAW_EXTS.contains(&photo.ext.as_str());
    let best = equal.iter().find(is_raw).unwrap_or(&equal[0]);
    if equal
        .iter()
        .any(|other| !are_one(&other.asset, &best.asset))
    {
        return Err(UnmatchedReason::SeveralPhotos);
    }
    Ok(best.asset)
}

/// The name a file attached to a photo has in the library, where the photo is `imported` and in the
/// folder `photo`. The two differ where two photos had one name.
pub(super) fn attached_name(file: &str, photo: &str, imported: Option<&str>) -> String {
    let (file, photo): (String, String) = (file.nfc().collect(), photo.nfc().collect());
    let stem = |name: &str| match name.rfind('.') {
        Some(at) if at > 0 => name[..at].to_owned(),
        _ => name.to_owned(),
    };
    let Some(imported) = imported else {
        return file;
    };
    let after = |start: &str| {
        let (head, rest) = file.split_at_checked(start.len())?;
        (head.to_lowercase() == start.to_lowercase() && rest.starts_with('.')).then_some(rest)
    };
    if let Some(rest) = after(&photo) {
        format!("{imported}{rest}")
    } else if let Some(rest) = after(&stem(&photo)) {
        format!("{}{rest}", stem(imported))
    } else {
        file
    }
}

/// Whether `name` is one that programs give a file while they write it.
fn has_temporary_name(name: &str) -> bool {
    let name = name.to_lowercase();
    let endings = ["~", ".part", ".partial", ".tmp", ".crdownload"];
    endings.iter().any(|ending| name.ends_with(ending))
}

impl Workspace {
    /// Take what a program made in the edit folder `folder` into the library. A picture goes into
    /// the stack of the photo it was made of, and a changed or new sidecar is attached to its photo.
    /// Nothing in the folder is changed but its record.
    ///
    /// `settle` waits for a moment, once: a file that changes meanwhile is still written. With
    /// `dry_run` nothing is written.
    ///
    /// # Errors
    ///
    /// [`EditError`]. What goes wrong for one file is in the report instead.
    pub fn collect_edits(
        &mut self,
        folder: &Path,
        dry_run: bool,
        settle: &dyn Fn(),
    ) -> Result<Collected, EditError> {
        self.collect_edits_beside(folder, dry_run, &mut Alone(settle))
    }

    /// [`collect_edits`](Self::collect_edits) with somebody there, who waits, hears how far it is and
    /// can stop it.
    ///
    /// # Errors
    ///
    /// As [`collect_edits`](Self::collect_edits).
    #[tracing::instrument(skip_all, fields(dry_run))]
    pub fn collect_edits_beside(
        &mut self,
        folder: &Path,
        dry_run: bool,
        attendant: &mut dyn Attend,
    ) -> Result<Collected, EditError> {
        let record = Record::read(folder)?;
        if !dry_run {
            // What an earlier collect stored may be in the record, and is then not looked at again.
            self.settle_index();
        }
        let mut run = Collecting {
            record: record.ok_or_else(|| EditError::NoRecord(folder.to_owned()))?,
            report: Collected {
                folder: folder.to_owned(),
                dry_run,
                ..Collected::default()
            },
            workspace: self,
            imports: None,
            paths: BTreeMap::new(),
            not_stacked: Vec::new(),
        };
        let before = run.record.clone();
        let mut found = run.changed(folder)?;
        // A sidecar is read each time, and need not be waited for when it looks as it did.
        let looks_new = |file: &Found| {
            let filed = run.filed(&file.path);
            filed.is_none_or(|(_, filed)| filed.seen != Some(file.seen))
        };
        if found.iter().any(looks_new) {
            attendant.settle(run.workspace);
        }
        // The pictures first, since a program writes sidecars for what it made too.
        found.sort_by_key(|file| may_be_sidecar(Path::new(file.name())));
        let mut far = Far {
            total_files: found.len(),
            total_bytes: found.iter().map(|file| file.seen.size).sum(),
            ..Far::default()
        };
        let mut said = attendant.between(run.workspace, far);
        for file in &found {
            if said.is_break() {
                break;
            }
            run.take(file);
            far.files += 1;
            far.bytes += file.seen.size;
            said = attendant.between(run.workspace, far);
        }
        run.report.finished = far.files == far.total_files;
        let Collecting {
            mut record,
            report,
            imports,
            not_stacked,
            ..
        } = run;
        if let Some(imports) = imports {
            imports.end(if report.finished {
                RunState::Completed
            } else {
                RunState::Stopped
            });
        }
        // Collected is what is with its photo too, so the next collect takes these again.
        for (path, filed) in not_stacked.into_iter().rev() {
            match filed {
                Some(filed) => record.files.insert(path, filed),
                None => record.files.remove(&path),
            };
        }
        if !dry_run && record != before {
            record.write(folder)?;
        }
        tracing::info!(
            collected = report.collected.len(),
            finished = report.finished,
            unchanged = report.unchanged,
            already_held = report.already_held,
            deleted = report.deleted.len(),
            unfinished = report.unfinished.len(),
            unmatched = report.unmatched.len(),
            failed = report.failed.len(),
            "edit folder: collected"
        );
        Ok(report)
    }
}

struct Collecting<'a> {
    workspace: &'a mut Workspace,
    record: Record,
    report: Collected,
    /// The import record of this collect, once it has a file to import.
    imports: Option<RunRecorder>,
    /// The files that are in the folder, by their names as names are compared.
    paths: BTreeMap<String, BTreeSet<String>>,
    /// The files whose stack could not be written, and what the record said of each before. This run
    /// has them in its record, so that their sidecars find them.
    not_stacked: Vec<(String, Option<Filed>)>,
}

impl Collecting<'_> {
    /// Every file of the folder but those that look as they did when they were last read.
    fn changed(&mut self, folder: &Path) -> Result<Vec<Found>, EditError> {
        let walk = walkdir::WalkDir::new(folder)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|entry| entry.depth() == 0 || !is_not_the_users(entry.path()));
        let mut found = Vec::new();
        for entry in walk {
            let entry = entry.map_err(|error| EditError::Folder(error.into()))?;
            if entry.file_type().is_dir() {
                continue;
            }
            let below = entry.path().strip_prefix(folder).unwrap_or(entry.path());
            let parts: Option<Vec<&str>> = below.iter().map(std::ffi::OsStr::to_str).collect();
            let Some(parts) = parts else {
                self.report.unmatched.push(Unmatched {
                    path: below.to_string_lossy().into_owned(),
                    reason: UnmatchedReason::Name,
                });
                continue;
            };
            let path = parts.join("/");
            if path == RECORD {
                continue;
            }
            if !entry.file_type().is_file() {
                tracing::debug!(path, "edit folder: what is no plain file is left there");
                self.report.unmatched.push(Unmatched {
                    path,
                    reason: UnmatchedReason::NotAFile,
                });
                continue;
            }
            let meta = entry
                .metadata()
                .map_err(|error| EditError::Folder(error.into()))?;
            let of_name = self.paths.entry(key(&path)).or_default();
            of_name.insert(path.clone());
            found.push(Found {
                path,
                full: entry.path().to_owned(),
                seen: Seen::of(&meta),
            });
        }
        // Once every name is known.
        let (mut unchanged, mut deleted) = (0, Vec::new());
        found.retain(|file| {
            // A small file is always read, so that no change of a sidecar is missed.
            let filed = self.filed(&file.path).map(|(_, filed)| filed);
            let the_same = filed.filter(|filed| {
                matches!(filed.what, What::Photo | What::Result) && filed.seen == Some(file.seen)
            });
            let Some(filed) = the_same else {
                return true;
            };
            if self.has(&filed) {
                let is_done = self.lacks_its_stack(file, &filed).is_none();
                unchanged += usize::from(is_done);
                return !is_done;
            }
            let was_deleted = self.was_deleted(&filed);
            if was_deleted {
                deleted.push(file.path.clone());
            }
            !was_deleted
        });
        self.report.unchanged = unchanged;
        self.report.deleted = deleted;
        Ok(found)
    }

    /// Whether this library has what the record says of a file. The record can be of another library,
    /// or this one restored from before the file was collected.
    fn has(&self, filed: &Filed) -> bool {
        let Some(asset) = self.workspace.asset(&filed.asset) else {
            return false;
        };
        let is_it = asset.sidecar.hash.to_hex() == filed.sha256;
        match filed.what {
            // Capsule wrote it, and nothing in it is to be collected.
            What::Xmp => true,
            What::Attached => is_it && self.workspace.photo_of(&filed.asset).is_some(),
            What::Result => is_it,
            // One that came back with other bytes is an asset beside the photo.
            What::Photo => is_it || matches!(self.held(&filed.sha256, &filed.asset), Ok(Some(_))),
        }
    }

    /// The photo and the edit that the record names for `file`, where the edit was never put into a
    /// stack. Its write was refused, and an earlier version noted the file as collected all the same.
    /// An edit that a person took out of a stack says so itself, and is none.
    fn lacks_its_stack(&self, file: &Found, filed: &Filed) -> Option<(Uuid, Uuid)> {
        let ws = &self.workspace;
        let was_never_stacked = |id: &Uuid| {
            let asset = ws.asset(id)?;
            let was_not = asset.sidecar.stack_membership.get().is_none();
            (was_not && ws.stack_of(id).is_none()).then_some(asset.album_id)
        };
        let (photo, edit) = match filed.what {
            What::Photo => {
                let photo = ws.asset(&filed.asset)?;
                if photo.sidecar.hash.to_hex() == filed.sha256 {
                    return None;
                }
                let edit = filed.came_back.or_else(|| {
                    let held = self.held(&filed.sha256, &filed.asset).ok()?;
                    held.map(|(edit, _)| edit)
                })?;
                was_never_stacked(&edit)?;
                (filed.asset, edit)
            }
            What::Result => {
                was_never_stacked(&filed.asset)?;
                let photo = photo_of(file.name(), &self.photos(), |a, b| self.are_one(a, b));
                (photo.ok()?, filed.asset)
            }
            What::Attached | What::Xmp => return None,
        };
        let (photo, edit) = (self.live(&photo)?, self.live(&edit)?);
        let album = ws.asset(&photo)?.album_id;
        (photo != edit && was_never_stacked(&edit) == Some(album)).then_some((photo, edit))
    }

    /// Whether what the record says of a file was here and was deleted for good, itself, the photo it
    /// was attached to, or what a sent photo came back as. A library restored from before it had the file does not know that.
    fn was_deleted(&self, filed: &Filed) -> bool {
        let is_purged = |id: &Uuid| self.workspace.purge_record(id).is_some();
        let asset = self.workspace.asset(&filed.asset);
        let photo = asset.and_then(|asset| asset.sidecar.photo());
        let others = [photo, filed.came_back];
        is_purged(&filed.asset) || others.iter().flatten().any(is_purged)
    }

    /// What the record says of the file at `path`, and how it spells it. A computer can give a
    /// name back with its accents or its case written in another way, but where the folder has two
    /// such names they are two files.
    fn filed(&self, path: &str) -> Option<(String, Filed)> {
        let exact = self.record.files.get_key_value(path);
        exact
            .or_else(|| {
                let wanted = key(path);
                self.paths.get(&wanted).filter(|there| there.len() == 1)?;
                self.record
                    .files
                    .iter()
                    .find(|(path, _)| key(path) == wanted)
            })
            .map(|(path, filed)| (path.clone(), filed.clone()))
    }

    fn unmatched(&mut self, file: &Found, reason: UnmatchedReason) {
        tracing::debug!(
            path = file.path,
            ?reason,
            "edit folder: a file is left there"
        );
        self.report.unmatched.push(Unmatched {
            path: file.path.clone(),
            reason,
        });
    }

    fn unfinished(&mut self, file: &Found) {
        tracing::debug!(path = file.path, "edit folder: a file is still written");
        self.report.unfinished.push(file.path.clone());
    }

    fn failed(&mut self, file: &Found, reason: &dyn std::fmt::Display) {
        tracing::warn!(path = file.path, %reason, "edit folder: a file was not collected");
        self.report.failed.push(FailedFile {
            path: file.path.clone(),
            asset: None,
            reason: reason.to_string(),
        });
    }

    /// `asset` is in the library and shows beside its photo, not with it.
    fn not_stacked(&mut self, file: &Found, asset: Uuid, reason: &LifecycleError) {
        tracing::warn!(path = file.path, %asset, %reason, "edit folder: a file was not put with its photo");
        self.report.failed.push(FailedFile {
            path: file.path.clone(),
            asset: Some(asset),
            reason: format!(
                "it is in the library, but could not be put with its photo ({reason}). The next \
                 collect tries again"
            ),
        });
    }

    fn take(&mut self, file: &Found) {
        let now = std::fs::symlink_metadata(&file.full);
        if !now.is_ok_and(|meta| meta.is_file() && Seen::of(&meta) == file.seen) {
            return self.unfinished(file);
        }
        // A picture that was sent is most often as it was, so it is copied only once it is not.
        let filed = self.filed(&file.path);
        let known = filed.as_ref();
        let known = known.filter(|(_, filed)| self.has(filed) || self.was_deleted(filed));
        // A program can begin with an empty file, and give it its name before it is whole.
        let is_begun = file.seen.size == 0 || has_temporary_name(file.name());
        if known.is_none() && is_begun {
            return self.unfinished(file);
        }
        let staging = Staging::of(self.workspace.root());
        let mut read = staging.read(&file.full, known.is_none() && !self.report.dry_run);
        if let (Some((path, filed)), Ok(source)) = (known, &read) {
            if source.hash.to_hex() == filed.sha256 {
                let (path, mut filed) = (path.clone(), filed.clone());
                if self.has(&filed) {
                    if let Some((photo, edit)) = self.lacks_its_stack(file, &filed) {
                        if !self.report.dry_run
                            && let Err(error) = self.put_with(&photo, &edit)
                        {
                            return self.not_stacked(file, edit, &error);
                        }
                        self.report.already_held += 1;
                    } else {
                        self.report.unchanged += 1;
                    }
                } else {
                    tracing::debug!(path, "edit folder: a file was deleted here");
                    self.report.deleted.push(file.path.clone());
                }
                filed.seen = Some(file.seen);
                self.record.files.insert(path, filed);
                return;
            }
            if is_begun {
                return self.unfinished(file);
            }
            if !self.report.dry_run {
                read = staging.read(&file.full, true);
            }
        }
        let source = match read {
            Ok(source) => source,
            Err(ReadError::Changed) => return self.unfinished(file),
            Err(error) => return self.failed(file, &error),
        };
        if may_be_sidecar(Path::new(file.name())) {
            self.take_attached(file, source, filed);
        } else {
            self.take_picture(file, source, filed);
        }
    }

    /// Say in the record what the file is now.
    fn file(&mut self, path: String, file: &Found, asset: Uuid, what: What, hash: Hash32) {
        let filed = Filed {
            asset,
            what,
            sha256: hash.to_hex(),
            seen: Some(file.seen),
            came_back: None,
        };
        self.record.files.insert(path, filed);
    }

    /// Say in the record that the photo `photo`, which was sent, came back as `asset`. Its name still
    /// says which photo it is.
    fn file_changed(
        &mut self,
        path: String,
        file: &Found,
        photo: Uuid,
        asset: Option<Uuid>,
        hash: Hash32,
    ) {
        let filed = Filed {
            asset: photo,
            what: What::Photo,
            sha256: hash.to_hex(),
            seen: Some(file.seen),
            came_back: asset.filter(|asset| *asset != photo),
        };
        self.record.files.insert(path, filed);
    }

    /// The live photo `asset`, or `None` when it is in the trash or not in this library.
    fn live(&self, asset: &Uuid) -> Option<Uuid> {
        let held = self.workspace.asset(asset)?;
        (!self.workspace.is_trashed(asset)).then_some(held.asset_id)
    }

    fn take_picture(&mut self, file: &Found, source: StagedSource, filed: Option<(String, Filed)>) {
        let looked_at = match &source.copy {
            Ok(kept) => Kept::path(kept),
            Err(_) => &file.full,
        };
        match is_whole(looked_at) {
            Ok(true) => {}
            Ok(false) => return self.unfinished(file),
            Err(error) => return self.failed(file, &error),
        }
        let path = filed
            .as_ref()
            .map_or_else(|| file.path.clone(), |(path, _)| path.clone());
        // The photo by the record, for one that was sent, and else by the name.
        let sent = filed.filter(|(_, filed)| filed.what == What::Photo);
        let photo = match &sent {
            Some((_, filed)) => filed.asset,
            None => match photo_of(file.name(), &self.photos(), |a, b| {
                // Where the library has neither, which of the two it was says nothing more.
                self.are_one(a, b) || (self.live(a).is_none() && self.live(b).is_none())
            }) {
                Ok(photo) => photo,
                Err(reason) => return self.unmatched(file, reason),
            },
        };
        let Some(photo) = self.live(&photo) else {
            return self.unmatched(file, UnmatchedReason::PhotoGone);
        };
        let held = match self.held(&source.hash.to_hex(), &photo) {
            Ok(held) => held,
            Err(error) => return self.failed(file, &error),
        };
        if let Some((_, true)) = held {
            return self.unmatched(file, UnmatchedReason::InTrash);
        }
        let kind = if sent.is_some() {
            Kind::ChangedPhoto
        } else {
            Kind::Picture
        };
        let hash = source.hash;
        let known = held.map(|(asset, _)| asset);
        if self.report.dry_run {
            match known {
                Some(_) => self.report.already_held += 1,
                None => self.brought(file, kind, photo, None, true),
            }
            // Not written, but a sidecar of this picture finds it, and a photo is still one.
            return if sent.is_some() {
                self.file_changed(path, file, photo, known, hash);
            } else {
                self.file(path, file, known.unwrap_or(photo), What::Result, hash);
            };
        }
        let asset = match known {
            Some(asset) => asset,
            None => match self.import(file, source, &photo, None) {
                Ok(asset) => asset,
                Err(error) => return self.failed(file, &error),
            },
        };
        // Also for one that is held, since a run can be cut off between the two.
        if let Err(error) = self.put_with(&photo, &asset) {
            self.not_stacked(file, asset, &error);
            let before = self.record.files.get(&path).cloned();
            self.not_stacked.push((path.clone(), before));
        } else if known.is_some() {
            self.report.already_held += 1;
        } else {
            let stacked = self.are_one(&photo, &asset);
            self.brought(file, kind, photo, Some(asset), stacked);
        }
        if sent.is_some() {
            self.file_changed(path, file, photo, Some(asset), hash);
        } else {
            self.file(path, file, asset, What::Result, hash);
        }
    }

    fn take_attached(
        &mut self,
        file: &Found,
        source: StagedSource,
        filed: Option<(String, Filed)>,
    ) {
        let own = filed
            .as_ref()
            .filter(|(_, filed)| filed.what == What::Attached)
            .and_then(|(_, filed)| {
                let photo = self.workspace.photo_of(&filed.asset)?;
                let asset = self.workspace.asset(&filed.asset)?;
                Some((photo, asset.sidecar.original_filename.clone()?))
            });
        let (photo, name) = if let Some(own) = own {
            own
        } else {
            let Some((beside, photo)) = self.photo_beside(&file.path) else {
                return self.unmatched(file, UnmatchedReason::NoPhoto);
            };
            let held = self.workspace.asset(&photo);
            let imported = held.and_then(|photo| photo.sidecar.original_filename.as_deref());
            (photo, attached_name(file.name(), &beside, imported))
        };
        let Some(photo) = self.live(&photo) else {
            return self.unmatched(file, UnmatchedReason::PhotoGone);
        };
        let hash = source.hash;
        let path = filed.map_or_else(|| file.path.clone(), |(path, _)| path);
        let current = self
            .workspace
            .attached_files(&photo)
            .into_iter()
            .find(|held| held.current && held.name.as_deref().map(key) == Some(key(&name)));
        let same = current.filter(|current| {
            let asset = self.workspace.asset(&current.asset_id);
            asset.is_some_and(|asset| asset.sidecar.hash == hash)
        });
        if let Some(same) = same {
            self.report.already_held += 1;
            return self.file(path, file, same.asset_id, What::Attached, hash);
        }
        if self.report.dry_run {
            return self.brought(file, Kind::Attached, photo, None, true);
        }
        match self.import(file, source, &photo, Some(name)) {
            Ok(asset) => {
                self.brought(file, Kind::Attached, photo, Some(asset), true);
                self.file(path, file, asset, What::Attached, hash);
            }
            Err(error) => self.failed(file, &error),
        }
    }

    fn brought(
        &mut self,
        file: &Found,
        kind: Kind,
        photo: Uuid,
        asset: Option<Uuid>,
        stacked: bool,
    ) {
        tracing::debug!(path = file.path, ?kind, %photo, ?asset, stacked, "edit folder: a file came back");
        self.report.collected.push(Brought {
            path: file.path.clone(),
            kind,
            photo,
            asset,
            stacked,
        });
    }

    /// The photos that were sent.
    fn photos(&self) -> Vec<Photo> {
        let sent = self.record.files.iter();
        sent.filter(|(path, filed)| {
            filed.what == What::Photo && !may_be_sidecar(Path::new(path.as_str()))
        })
        .map(|(path, filed)| {
            let whole = key(path);
            let (stem, ext) = whole.rsplit_once('.').unwrap_or((&whole, ""));
            Photo {
                stem: stem.to_owned(),
                ext: ext.to_owned(),
                asset: filed.asset,
                whole: whole.clone(),
            }
        })
        .collect()
    }

    /// The photo or the finished picture that the sidecar at `path` is named after, and its name:
    /// one in the same folder, or a photo that was sent, since some programs keep sidecars apart.
    fn photo_beside(&self, path: &str) -> Option<(String, Uuid)> {
        let name = |path: &str| path.rsplit('/').next().unwrap_or(path).to_owned();
        let pictures = || {
            let all = self.record.files.iter();
            all.filter(|(_, filed)| matches!(filed.what, What::Photo | What::Result))
        };
        // As it is written first, since two names there can differ in their case alone.
        let exact: Vec<PathBuf> = pictures().map(|(path, _)| PathBuf::from(path)).collect();
        let found = photo_of_sidecar(Path::new(path), &exact).and_then(|of| of.to_str());
        if let Some((of, filed)) = found.and_then(|of| self.record.files.get_key_value(of)) {
            return Some((name(of), filed.asset));
        }
        let beside: BTreeMap<PathBuf, &String> = pictures()
            .map(|(path, _)| (PathBuf::from(key(path)), path))
            .collect();
        let sent: BTreeMap<PathBuf, &String> = pictures()
            .filter(|(_, filed)| filed.what == What::Photo)
            .map(|(path, _)| (PathBuf::from(key(path)), path))
            .collect();
        let of = photo_of_sidecar(Path::new(&key(path)), beside.keys())
            .and_then(|found| beside.get(found))
            .or_else(|| {
                let found = photo_of_sidecar(Path::new(&key(&name(path))), sent.keys())?;
                sent.get(found)
            })?;
        Some((name(of), self.record.files.get(*of)?.asset))
    }

    /// Whether two assets are of one stack.
    fn are_one(&self, a: &Uuid, b: &Uuid) -> bool {
        let stack = |id: &Uuid| self.workspace.stack_of(id);
        a == b || (stack(a).is_some() && stack(a) == stack(b))
    }

    /// The asset with these bytes in the album of `photo`, and whether it is in the trash. One that
    /// is not goes first. An asset whose index row was refused is found too.
    fn held(&self, sha256: &str, photo: &Uuid) -> Result<Option<(Uuid, bool)>, LifecycleError> {
        let ws = &self.workspace;
        let album = ws.asset(photo).map(|photo| photo.album_id);
        // The index cannot name these, so every asset is looked at.
        let unindexed = if ws.lacks_rows() {
            ws.asset_ids()
        } else {
            Vec::new()
        };
        let unindexed = unindexed.iter().filter_map(|id| ws.asset(id));
        let unindexed = unindexed.filter(|asset| asset.sidecar.hash.to_hex() == sha256);
        let ids = ws
            .db()
            .ids_by_hash(sha256)
            .map_err(|error| LifecycleError::Db(error.to_string()))?;
        let same = ids.iter().filter_map(|id| ws.asset(&id.parse().ok()?));
        let same = same.chain(unindexed);
        let mut same: Vec<(bool, Uuid)> = same
            .filter(|asset| Some(asset.album_id) == album && asset.sidecar.photo().is_none())
            .map(|asset| (ws.is_trashed(&asset.asset_id), asset.asset_id))
            .collect();
        same.sort_unstable();
        Ok(same.first().map(|(trashed, asset)| (*asset, *trashed)))
    }

    /// Import `source` into the album of `photo`: as a picture, or as the sidecar `attached` of it.
    fn import(
        &mut self,
        file: &Found,
        source: StagedSource,
        photo: &Uuid,
        attached: Option<String>,
    ) -> Result<Uuid, LifecycleError> {
        let of = self
            .workspace
            .asset(photo)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {photo}")))?;
        let album = of.album_id;
        let mut enrichment = SidecarEnrichment {
            original_filename: Some(attached.clone().unwrap_or_else(|| file.name().to_owned())),
            ..SidecarEnrichment::default()
        };
        if attached.is_none() {
            // An editor can leave the time out of what it writes. That of the photo is the same
            // moment, and so is the user's correction of it.
            let recorded = of.sidecar.capture_timestamp.parse().ok();
            enrichment.capture_time = recorded.map(|time| ResolvedCapture { time, tz: None });
            enrichment.capture_time_stand_in = of
                .sidecar
                .capture_source
                .filter(|source| source.is_stand_in());
            let corrected = of.sidecar.capture_timestamp_user.get();
            enrichment.capture_time_user = corrected.and_then(|time| time.parse().ok());
        }
        let options = SignedImportOptions {
            defer_source_release: true,
            attached_to: attached.is_some().then_some(*photo),
            enrichment: Some(enrichment),
            // From the start, or a run that is cut off here shows what the user hid.
            hidden: attached.is_none() && self.workspace.is_hidden(photo),
            ..SignedImportOptions::default()
        };
        // Recorded first, under the id the asset gets, as every import is.
        let seen = SeenSource {
            stat: Some(source.stat),
            hash: Some(source.hash),
            only_zeros: source.only_zeros,
            damage: None,
        };
        let asset_id = Uuid::now_v7();
        let unrecorded = |error| LifecycleError::Io(format!("the import record: {error}"));
        let mut imports = match self.imports.take() {
            Some(imports) => imports,
            None => {
                RunRecorder::start(self.workspace.root(), ImportMode::Copy).map_err(unrecorded)?
            }
        };
        let begun = imports.importing(&file.full, seen, asset_id, None);
        let imports = self.imports.insert(imports);
        begun.map_err(unrecorded)?;
        let read = self
            .workspace
            .read_staged(source, &file.full, watched_from_now(None));
        let imported = self
            .workspace
            .import_read_asset(asset_id, album, &file.full, &options, read, false);
        match &imported {
            Ok(_) => imports.imported(asset_id, seen.hash),
            Err(_) if self.workspace.may_be_kept(&asset_id) => imports.leave_open(),
            Err(error) => imports.failed(asset_id, error.to_string()),
        }
        imported.map(|_| asset_id)
    }

    /// Stack `asset` with its photo, and hide it where the photo is hidden. What a person took apart
    /// stays so.
    fn put_with(&mut self, photo: &Uuid, asset: &Uuid) -> Result<(), LifecycleError> {
        if photo == asset {
            return Ok(());
        }
        if self.workspace.is_hidden(photo) && !self.workspace.is_hidden(asset) {
            self.workspace.set_hidden(asset, true)?;
        }
        let stack = |id: &Uuid| {
            let asset = self.workspace.asset(id);
            asset.and_then(|asset| asset.sidecar.stack_membership.get().cloned())
        };
        if matches!(
            (stack(photo), stack(asset)),
            (_, Some(None)) | (Some(None), Some(Some(_)))
        ) {
            tracing::debug!(%photo, %asset, "edit folder: these two were taken apart, and stay so");
            return Ok(());
        }
        stack_with(self.workspace, *photo, *asset)
            .map_err(|error| LifecycleError::Io(error.to_string()))
    }
}

#[cfg(test)]
mod tests;

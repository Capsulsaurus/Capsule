//! What `capsule import` reports: the run's totals and each file's outcome, as the one JSON
//! document `--json` prints and as the closing line a person reads.
//!
//! The report exists so a gap is never silent (SSoT: thumbnails § Media Is Rawshift's). Every
//! file is kept whatever the build's codecs support, so the interesting number after an import
//! is not "how many were refused" (none are) but **how many arrived without derivatives**, and
//! why: `deferred` is the expected gap a later build backfills (a HEIC, a RAW, a video), while
//! `decode_failed` is a format this build decodes whose bytes did not.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use capsule_core::exif::LeftOut;
use capsule_core::media::whole::Judgement;
use capsule_core::sidecar::CaptureSource;
use capsule_library::import::{
    CopyOf, DamagedFile, EmptyFile, ImportExecutionSummary, ImportOutcome, ImportStop, JoinKind,
    NotEnoughSpace, NotJoined, Suspect, way_past,
};
use capsule_library::lifecycle::{DerivativeStatus, StrandedOriginal};
use serde::Serialize;

use crate::human_bytes;

pub mod dry_run;
pub(crate) mod facts;
pub mod folders;

use self::facts::Facts;
pub(crate) use self::facts::NEEDS_ATTENTION;
use self::folders::{Filed, FolderReport};

/// Where one source file ended up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileImportStatus {
    /// Imported as a signed, encrypted, verifiable original.
    Imported,
    /// The library already holds these bytes, and `asset_id` names the asset that does; or the
    /// source has them twice, and `error` names the file that stands for both.
    Duplicate,
    /// The library has these bytes only in its trash, as the asset that `asset_id` names, and they go
    /// when the trash is emptied. The file stays where it is; `error` says so.
    DuplicateInTrash,
    /// The library knew the photo and had lost its original, which a copy of this file now is.
    /// `asset_id` names the photo.
    OriginalPutBack,
    /// The library knows the photo, has lost its original, and this file did not take its place.
    /// It may be the last copy. `error` says what to do.
    OriginalLost,
    /// The file could not be read or committed; `error` says why.
    Failed,
    /// An exporter's metadata sidecar that describes no file of the export; `error` says so.
    SidecarWithoutPair,
    /// Left out because `--exclude` said so.
    Excluded,
    /// A symbolic link to a folder. Nothing behind it was looked at.
    LinkNotFollowed,
    /// It has no bytes, or only zero bytes, and is probably a failed copy. It stays where it is.
    Empty,
    /// A sidecar of such a file, which stays beside it.
    BesideEmpty,
    /// It has no bytes, and is no photo or video by its name. It stays where it is.
    OtherEmpty,
    /// A photo or video that is damaged. It stays where it is, and `error` says what proves it.
    Damaged,
    /// A sidecar of such a file, which stays beside it.
    BesideDamaged,
    /// `--relocate` could not move it, and it stays where it is, untouched; `error` says why.
    LeftInPlace,
    /// `--relocate` moved it, its import failed, and it could not be moved back. It is whole at the
    /// place in the library that `error` names, and is no photo of the library.
    NotPutBack,
    /// Left out for a reason that is neither a duplicate nor an error.
    Skipped,
}

/// Whether an imported original has its thumbnail and preview yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DerivativeReport {
    /// The derivatives this build can encode were generated.
    Generated,
    /// Nothing here reads the format; generated once something does.
    Deferred,
    /// A format this build decodes, whose bytes did not decode.
    DecodeFailed,
    /// Nothing to derive: a document, a sidecar or an unknown kind of file.
    NotApplicable,
    /// They were made, and at least one could not be written; `pictures_not_written` says why.
    NotWritten,
}

impl From<DerivativeStatus> for DerivativeReport {
    fn from(status: DerivativeStatus) -> Self {
        match status {
            DerivativeStatus::Decoded => Self::Generated,
            DerivativeStatus::DeferredNoCodec => Self::Deferred,
            DerivativeStatus::DecodeFailed => Self::DecodeFailed,
            DerivativeStatus::NotAKnownStill => Self::NotApplicable,
        }
    }
}

/// One source file's line of the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileImportOutcome {
    /// The source path as given on the command line or found under it.
    pub path: String,
    /// Where the file ended up.
    pub status: FileImportStatus,
    /// The asset holding the file: the new one, or the existing one for a duplicate.
    pub asset_id: Option<String>,
    /// For an imported file, whether its derivatives exist yet.
    pub derivatives: Option<DerivativeReport>,
    /// For an imported file, whether it waits for `capsule library previews` to make its preview.
    pub preview_to_make: bool,
    /// For an imported file whose thumbnail or preview could not be written, why.
    /// `capsule library previews` makes them.
    pub pictures_not_written: Option<String>,
    /// For an imported file whose picture was not read, why.
    pub not_decoded: Option<String>,
    /// For an imported file, the `(tier, format)` variants this build cannot encode.
    pub deferred_formats: u32,
    /// What the file, or its export, says and the library did not take: `caption`, `caption_end`,
    /// `keyword`, `rating`, `place` or `xmp`, once for each. The original or the export keeps it.
    pub not_taken: Vec<&'static str>,
    /// The names of the extended attributes of the file that the library's copy does not have, such as
    /// `user.xdg.tags`.
    pub attributes_not_taken: Vec<String>,
    /// For a file that `--relocate` left where it is, why, in one word: `symbolic_link`,
    /// `hard_linked`, `not_a_file`, `other_owner`, `folder_not_writable`, `other_filesystem`,
    /// `other_library`, `never_imported` or `with_primary`.
    pub left_because: Option<&'static str>,
    /// For an imported file, what its capture time was taken from: `embedded`, `exporter`,
    /// `container`, `filesystem` or `import_clock`. Absent for a file attached to a photo.
    pub capture_source: Option<CaptureSource>,
    /// For a failed or skipped file or a second copy, why.
    pub error: Option<String>,
}

/// Why a run ended before the last file of its plan. The same command goes on from there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StoppedEarly {
    /// Ctrl-C.
    Cancelled,
    /// The source was no longer there: a share that was unmounted, or a disk that was pulled.
    SourceGone {
        /// The source.
        path: String,
        /// A file in it whose read failed, at or near the place where the source went away. If each
        /// run ends there, `--exclude` leaves it or its folder out.
        file: Option<String>,
    },
    /// The volume of the library had no room for the next file.
    NoSpace {
        /// The size of that file and those beside it.
        needed: u64,
        /// What was free, as the volume tells it.
        available: u64,
        /// The volume refuses new files although it shows room for them.
        no_more_files: bool,
    },
    /// The library could no longer be read or written: its disk was pulled or has failed.
    LibraryGone {
        /// The library.
        path: String,
    },
}

impl From<&ImportStop> for StoppedEarly {
    fn from(stop: &ImportStop) -> Self {
        match stop {
            ImportStop::NoSpace(space) => Self::NoSpace {
                needed: space.needed,
                available: space.available,
                no_more_files: space.no_more_files,
            },
            ImportStop::Cancelled => Self::Cancelled,
            ImportStop::LibraryGone(gone) => Self::LibraryGone {
                path: gone.0.display().to_string(),
            },
            ImportStop::SourceGone(gone) => Self::SourceGone {
                path: gone.0.display().to_string(),
                file: gone.1.as_ref().map(|file| file.display().to_string()),
            },
        }
    }
}

/// An original that an earlier `--relocate` moved into the library, and that is no photo of it because
/// that run was cut. It could not be moved back when this run opened the library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StrandedFile {
    /// Where it was.
    pub path: String,
    /// Where it is, whole.
    pub library: String,
    /// Why it was not moved back, and what lets the next command do it.
    pub error: String,
}

/// A file that is in the library but could not be put with the photo beside it. It is shown by itself,
/// and the same command tries again, unless the two are in two albums.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotJoinedFile {
    /// The source file.
    pub path: String,
    /// The asset that holds it.
    pub asset_id: String,
    /// What it could not join: `photo` for a sidecar, `stack` for the RAW of a JPEG and the like,
    /// `album` for one of those that is in another album than the file beside it.
    pub kind: &'static str,
    /// Why.
    pub error: String,
}

impl From<&NotJoined> for NotJoinedFile {
    fn from(file: &NotJoined) -> Self {
        Self {
            path: file.path.display().to_string(),
            asset_id: file.asset_id.to_string(),
            kind: match file.kind {
                JoinKind::Photo => "photo",
                JoinKind::Stack => "stack",
                JoinKind::Album => "album",
            },
            error: file.reason.clone(),
        }
    }
}

impl NotJoinedFile {
    /// What a person is told of it.
    pub(crate) fn line(&self) -> String {
        format!(
            "{}: it is in the library as {}, but not with the photo beside it: {}",
            self.path, self.asset_id, self.error
        )
    }
}

/// What is said of files that are not with the photo beside them.
const NOT_JOINED: &str = "file(s) are in the library but could not be put with the photo beside \
     them, so they are shown by themselves; run the same command again to try again";

/// What is said of files that are in another album than the file beside them.
const PARTED: &str = "file(s) are in another album than the file beside them, such as the RAW of a \
     JPEG, so the two are no stack";

/// How many of `files` could not be put with the photo beside them, and how many are in another album.
fn apart(files: &[NotJoinedFile]) -> [(usize, &'static str); 2] {
    let parted = files.iter().filter(|file| file.kind == "album").count();
    [(files.len() - parted, NOT_JOINED), (parted, PARTED)]
}

/// Say how many `files` are not with the photo beside them.
pub(crate) fn say_apart(facts: &mut Facts, files: &[NotJoinedFile]) {
    for (count, what) in apart(files) {
        facts.attention(count, what, what);
    }
}

/// How many files are not with the photo beside them, and what to do.
pub(crate) fn not_joined_sentences(files: &[NotJoinedFile]) -> impl Iterator<Item = String> {
    let apart = apart(files).into_iter().filter(|(count, _)| *count > 0);
    apart.map(|(count, what)| format!("{count} {what}."))
}

/// A damaged file that was not imported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DamagedFileLine {
    /// The source file.
    pub path: String,
    /// What proves that it is damaged.
    pub reason: String,
    /// The whole file of this import that it is a damaged copy of, if one was found.
    pub copy_of: Option<String>,
    /// The same as a photo of the library.
    pub copy_of_asset: Option<String>,
}

impl DamagedFileLine {
    fn has_copy(&self) -> bool {
        self.copy_of.is_some() || self.copy_of_asset.is_some()
    }
}

/// The lines for `damaged`, those without a whole copy first, each sorted by path.
pub(crate) fn damaged_files(damaged: &BTreeMap<PathBuf, Suspect>) -> Vec<DamagedFileLine> {
    let mut lines: Vec<DamagedFileLine> = damaged
        .iter()
        .filter_map(|(path, suspect)| {
            let Judgement::Damaged(damage) = suspect.judgement else {
                return None;
            };
            let (copy_of, copy_of_asset) = match &suspect.copy_of {
                Some(CopyOf::File(path)) => (Some(path.display().to_string()), None),
                Some(CopyOf::Asset(id)) => (None, Some(id.clone())),
                None => (None, None),
            };
            Some(DamagedFileLine {
                path: path.display().to_string(),
                reason: damage.to_string(),
                copy_of,
                copy_of_asset,
            })
        })
        .collect();
    lines.sort_by_key(DamagedFileLine::has_copy);
    lines
}

/// The titles of the two lists of damaged files.
pub(crate) const DAMAGED_ALONE: &str =
    "Damaged, and no whole copy was found, neither here nor by this name in the library:";
pub(crate) const DAMAGED_COPIED: &str = "Damaged, and there is a whole copy:";

/// How a whole copy is named, which is a file or an asset.
pub(crate) fn whole_copy(file: Option<&str>, asset: Option<&str>) -> Option<String> {
    let asset = asset.map(|id| format!("asset {id} in the library"));
    file.map(ToOwned::to_owned).or(asset)
}

/// The damaged files as a person reads them.
pub(crate) fn damaged_lines(files: &[DamagedFileLine]) -> Vec<String> {
    let mut lines = Vec::new();
    for (title, has_copy) in [(DAMAGED_ALONE, false), (DAMAGED_COPIED, true)] {
        let mut files = files
            .iter()
            .filter(|file| file.has_copy() == has_copy)
            .peekable();
        if files.peek().is_some() {
            lines.push(title.to_owned());
        }
        lines.extend(files.map(|file| {
            let copy = whole_copy(file.copy_of.as_deref(), file.copy_of_asset.as_deref());
            let copy = copy.map_or_default(|copy| format!("; the whole copy is {copy}"));
            format!("- {} ({}{copy})", file.path, file.reason)
        }));
    }
    lines
}

/// The outcome of a `capsule import` run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ImportReport {
    /// Candidates the scan found (a RAW+JPEG pair is one candidate of two files).
    pub candidates: usize,
    /// Source files the scan found.
    pub files: usize,
    /// Candidates that were to be imported, because the library did not hold all of their files.
    /// A run that stopped counts those it came to.
    pub planned: usize,
    /// The bytes of the files that were to be imported.
    pub planned_bytes: u64,
    /// Files imported this run.
    pub imported: usize,
    /// Of those, the ones `--relocate` moved into the library. Their sources are gone.
    pub relocated: usize,
    /// Files `--relocate` could not move, which are where they were and not in the library.
    pub left_in_place: usize,
    /// Files the library already held outside its trash, or that the source held twice.
    pub duplicates: usize,
    /// Files the library has only in its trash. They stay where they are and may be the last copies
    /// once the trash is emptied.
    pub duplicates_in_trash: usize,
    /// Files whose copy is now the original that the library had lost.
    pub originals_put_back: usize,
    /// Photos among the imported ones that the library had lost with all their files, so that they are
    /// new ones, without the album, the edits and the rating they had.
    pub lost_photos_imported: usize,
    /// Files that could not be read or committed, and those whose original the library lost and could
    /// not take from them.
    pub errors: usize,
    /// Files with no bytes, or with only zero bytes, which are probably failed copies. They stay where
    /// they are.
    pub empty: usize,
    /// Sidecars that stay beside such a file, because they belong to it.
    pub beside_empty: usize,
    /// Files with no bytes that are no photo or video by their name, such as `.nomedia`. They stay
    /// where they are, and nothing is missing.
    pub other_empty: usize,
    /// Photos and videos that are damaged. They stay where they are.
    pub damaged: usize,
    /// Sidecars that stay beside such a file, because they belong to it.
    pub beside_damaged: usize,
    /// Imported photos and videos that could not be checked for damage. They may be damaged.
    pub not_checked: usize,
    /// How many of them have each ending, in lower case.
    pub not_checked_kinds: BTreeMap<String, usize>,
    /// Exporter metadata sidecars that describe no file of the export. Not errors: no photo is
    /// missing, but a caption, favourite or location reached none.
    pub sidecars_without_pair: usize,
    /// Files `--exclude` left out. `files` does not count them.
    pub excluded: usize,
    /// Symbolic links to folders, which are not followed.
    pub links_not_followed: usize,
    /// Imported files whose derivatives are deferred until something reads their format.
    pub derivatives_deferred: usize,
    /// Imported files that are taken for no picture or video, sidecars of a photo apart.
    pub unrecognised: usize,
    /// Imported files whose preview `capsule library previews` makes.
    pub previews_to_make: usize,
    /// Imported files whose thumbnail or preview could not be written.
    pub pictures_not_written: usize,
    /// Imported files in a decodable format whose bytes did not decode.
    pub derivatives_decode_failed: usize,
    /// `(tier, format)` variants across the run this build cannot encode.
    pub formats_deferred: usize,
    /// Imported files that have a caption, keyword, rating or place that was not all taken.
    pub text_not_taken: usize,
    /// Imported files with an XMP packet that was refused or is in a format it is not read from.
    /// Whether it holds a caption, keyword or rating is not known.
    pub xmp_not_read: usize,
    /// Imported files with extended attributes that the library's copy does not have.
    pub attributes_not_taken: usize,
    /// Imported files that nothing says the capture time of, which are dated by their file. Files
    /// attached to a photo are not counted, here and in `undated`.
    pub dated_by_filesystem: usize,
    /// Imported files that have no usable date either, which got the time of the import.
    pub undated: usize,
    /// Which album each folder went into, for an import with `--folders-as-albums`.
    pub folder_albums: Option<FolderReport>,
    /// Why the run stopped before the last file, if it did.
    pub stopped: Option<StoppedEarly>,
    /// Files a run that stopped did not come to. They are not in `outcomes`.
    pub not_reached: usize,
    /// Files were to be read and each failed as those of a dead disk do.
    pub nothing_read: bool,
    /// The file of the library that keeps this report for people, with every file of the run by name.
    pub report_file: Option<String>,
    /// The originals of earlier imports that are in the library without being photos of it.
    pub stranded: Vec<StrandedFile>,
    /// Files that are in the library but not with the photo beside them. Each is in `outcomes` too.
    pub not_joined: Vec<NotJoinedFile>,
    /// The damaged files, those of which no whole copy was found first. Each is in `outcomes` too.
    pub damaged_files: Vec<DamagedFileLine>,
    /// One entry per source file the run reached, sorted by path.
    pub outcomes: Vec<FileImportOutcome>,
}

impl ImportReport {
    /// The report for a run that scanned `candidates` candidates of `files` files and executed
    /// into `summary`.
    #[must_use]
    pub fn new(candidates: usize, files: usize, summary: &ImportExecutionSummary) -> Self {
        let mut outcomes: Vec<FileImportOutcome> = summary
            .outcomes
            .iter()
            .map(|(path, outcome)| file_outcome(path, outcome))
            .collect();
        // Plan order follows the scanner's grouping, which is not stable between runs; a
        // report that diffs cleanly between two runs over the same tree is sorted.
        outcomes.sort_by(|a, b| a.path.cmp(&b.path));
        let text = TextLeft::of(outcomes.iter().map(|outcome| &outcome.not_taken[..]));
        Self {
            candidates,
            files,
            planned: summary.decided.to_import,
            planned_bytes: summary.decided.total_size,
            imported: summary.imported_count(),
            relocated: 0,
            left_in_place: summary.left_in_place_count(),
            duplicates: summary.duplicate_count(),
            duplicates_in_trash: summary.in_trash_count(),
            originals_put_back: summary.put_back_count(),
            lost_photos_imported: summary.decided.lost_before,
            errors: summary.error_count(),
            empty: summary.empty_count(),
            beside_empty: summary.beside_empty_count(),
            other_empty: summary.other_empty_count(),
            damaged: summary.damaged_count(),
            beside_damaged: summary.beside_damaged_count(),
            damaged_files: damaged_files(&summary.damaged),
            not_checked: summary.not_checked.values().sum(),
            not_checked_kinds: summary.not_checked.clone(),
            sidecars_without_pair: summary.sidecar_without_pair_count(),
            excluded: summary.excluded_count(),
            links_not_followed: summary.link_not_followed_count(),
            derivatives_deferred: summary.deferred_derivative_count(),
            unrecognised: unrecognised(summary),
            previews_to_make: summary.previews_to_make(),
            pictures_not_written: summary.pictures_not_written(),
            derivatives_decode_failed: summary.decode_failed_count(),
            formats_deferred: summary.deferred_format_count(),
            text_not_taken: text.not_taken,
            xmp_not_read: text.not_read,
            attributes_not_taken: summary
                .outcomes
                .iter()
                .filter(|(_, outcome)| {
                    matches!(outcome, ImportOutcome::Imported { attributes, .. } if !attributes.is_empty())
                })
                .count(),
            dated_by_filesystem: summary.dated_by(CaptureSource::Filesystem),
            undated: summary.dated_by(CaptureSource::ImportClock),
            folder_albums: None,
            stopped: summary.stopped.as_ref().map(StoppedEarly::from),
            not_reached: summary.not_reached,
            nothing_read: summary.nothing_read,
            report_file: None,
            stranded: Vec::new(),
            not_joined: summary.not_joined.iter().map(Into::into).collect(),
            outcomes,
        }
    }

    /// The same report for a run that relocated its files.
    #[must_use]
    pub fn relocating(mut self) -> Self {
        self.relocated = self.imported;
        self
    }

    /// The same report, naming what the open of the library could not move back
    /// ([`Workspace::stranded_originals`](capsule_library::lifecycle::Workspace::stranded_originals)).
    #[must_use]
    pub fn with_stranded(mut self, stranded: &[StrandedOriginal]) -> Self {
        let line = |file: &StrandedOriginal| StrandedFile {
            path: file.source.display().to_string(),
            library: file.library.display().to_string(),
            error: format!("{}. {}", file.why, way_back(file)),
        };
        self.stranded = stranded.iter().map(line).collect();
        self
    }

    /// What the run left undone, as a sentence. `None` when every file was imported or held.
    #[must_use]
    pub fn left_undone(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.errors > 0 {
            parts.push(format!("{} file(s) could not be imported.", self.errors));
        }
        if self.nothing_read && self.stopped.is_none() {
            parts.push(NOTHING_READ.to_owned());
        }
        if self.left_in_place > 0 {
            parts.push(format!(
                "{} file(s) could not be moved in place and are where they were.",
                self.left_in_place
            ));
        }
        parts.extend(empty_sentence(self.empty));
        parts.extend(damaged_sentence(self.damaged));
        parts.extend(stranded_sentence(self.stranded.len()));
        parts.extend(not_joined_sentences(&self.not_joined));
        let to_go = self.not_reached;
        match &self.stopped {
            None => {}
            Some(StoppedEarly::Cancelled) => parts.push(format!(
                "The import was stopped with {to_go} file(s) to go; run the same command again to \
                 go on."
            )),
            Some(StoppedEarly::SourceGone { path, file }) => parts.push(format!(
                "The source {path} is no longer there, or its disk can no longer be read, so the \
                 import stopped with {to_go} file(s) to go. Connect it and run the same command \
                 again to go on{}.",
                file.as_deref()
                    .map_or_default(|file| way_past(file.as_ref()))
            )),
            Some(StoppedEarly::LibraryGone { path }) => parts.push(format!(
                "The library {path} can no longer be read or written, so the import stopped with \
                 {to_go} file(s) to go. Connect its disk and run the same command again to go on."
            )),
            Some(StoppedEarly::NoSpace {
                needed,
                available,
                no_more_files,
            }) => parts.push(
                NotEnoughSpace {
                    needed: *needed,
                    available: *available,
                    no_more_files: *no_more_files,
                }
                .refusal()
                .map_or_else(|| format!(
                "The import needs {} and the library's volume has {} free, so it stopped with \
                 {to_go} file(s) to go. Free at least {} more and run the same command again to go \
                 on.",
                human_bytes(*needed),
                human_bytes(*available),
                human_bytes(needed.saturating_sub(*available))
            ), |refusal| format!(
                "The import stopped with {to_go} file(s) to go, because {refusal}. Then run the same \
                 command again to go on."
            ))),
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    }

    /// What became of each file that is imported or a duplicate, for [`FolderReport`].
    pub(crate) fn filed(&self) -> Vec<(String, Filed)> {
        let filed = self.outcomes.iter().filter_map(|line| {
            let filed = match line.status {
                FileImportStatus::Imported => Filed::Imported,
                FileImportStatus::Duplicate | FileImportStatus::OriginalPutBack => {
                    Filed::HeldBy(line.asset_id.as_deref()?.parse().ok()?)
                }
                _ => return None,
            };
            Some((line.path.clone(), filed))
        });
        filed.collect()
    }
}

/// How many files are empty, and that they are not in the library.
pub(crate) fn empty_sentence(count: usize) -> Option<String> {
    (count > 0).then(|| {
        format!("{count} file(s) are empty, probably failed copies, and were not imported.")
    })
}

/// Say how many damaged files were not imported, if there are any.
pub(crate) fn damaged_sentence(count: usize) -> Option<String> {
    (count > 0).then(|| {
        format!(
            "{count} photo(s) or video(s) are damaged and were not imported; '--include-damaged' \
             imports them as they are."
        )
    })
}

/// What is said when files were to be read and none could be.
pub(crate) const NOTHING_READ: &str = "Nothing could be read from the source. Its disk may have \
     failed or be disconnected: connect it again and run the same command again.";

/// Why an exporter's sidecar reached no file.
pub(crate) fn unpaired(ambiguous: bool) -> &'static str {
    if ambiguous {
        "a metadata sidecar that may be of more than one file, or of another export"
    } else {
        "a metadata sidecar with no file to pair"
    }
}

/// Why nothing behind a link was imported.
pub(crate) const LINK_NOT_FOLLOWED: &str =
    "a link to a folder, which is not followed; name the folder itself to import it";

/// Why a file that was edited during the run was not imported.
pub(crate) const CHANGED_SINCE_PLAN: &str =
    "it changed while the import read it; import it again once nothing writes to it";

/// Where a file is that could be moved neither in nor back.
pub(crate) fn not_put_back(stranded: &StrandedOriginal) -> String {
    format!(
        "it was moved to {} and could not be moved back; it is whole there, and the next command \
         that opens the library tries again: {}",
        stranded.library.display(),
        stranded.why
    )
}

/// What lets the next open of the library move an original back.
pub(crate) fn way_back(stranded: &StrandedOriginal) -> String {
    match stranded.source.parent() {
        Some(folder) if !stranded.has_its_folder() => format!(
            "Create the folder {} again, and the next command that opens the library moves the file \
             back.",
            folder.display()
        ),
        _ => "Free its old place and make sure that its folder can be written to, and the next \
              command that opens the library moves the file back."
            .to_owned(),
    }
}

/// What is said of originals that an earlier import left in the library.
const STRANDED: &str = "original(s) that an earlier --relocate moved into the library are not \
     photos of it yet and could not be moved back";

/// How many originals of earlier imports are neither photos of the library nor where they were.
fn stranded_sentence(count: usize) -> Option<String> {
    (count > 0).then(|| format!("{count} {STRANDED}."))
}

/// What is said of a file whose copy is the original that the library had lost.
pub(crate) const PUT_BACK: &str = "the library had lost its original of this photo, which is back \
     from this file";

/// What is said of the file at `path`, whose original the library has lost for the reason `why`.
pub(crate) fn original_lost(path: &Path, why: &str, needs_repair: bool) -> String {
    if !needs_repair {
        return format!("{why}. Keep this file");
    }
    let folder = path.parent().unwrap_or(path);
    format!(
        "{why}. Keep this file, and run: capsule library check --library <LIBRARY> --repair --from {}",
        crate::foreign_export::quoted(folder)
    )
}

/// What the line of a file says whose bytes the library has.
pub(crate) const HELD: &str = "a copy of what the library has";

/// What is said of a file that the library has only in its trash.
pub(crate) const IN_TRASH: &str = "the library's copy of it is in the trash and goes when the trash is \
     emptied. Keep this file, or bring that copy back with 'capsule trash restore'";

/// Say how many files the library has only in its trash, and name `files`.
pub(crate) fn say_in_trash<'p>(
    facts: &mut Facts,
    count: usize,
    files: impl IntoIterator<Item = &'p str>,
    rest_in: &'static str,
) {
    facts.attention(
        count,
        "has its copy in the library's trash, which goes when the trash is emptied; it was not \
         imported and stays where it is",
        "have their copies in the library's trash, which go when the trash is emptied; they were not \
         imported and stay where they are",
    );
    facts.named(files, rest_in);
}

/// Which file of the source a second copy is of.
pub(crate) fn copy_of(of: &Path) -> String {
    format!("the same bytes as {}", of.display())
}

fn file_outcome(path: &Path, outcome: &ImportOutcome) -> FileImportOutcome {
    let mut line = FileImportOutcome {
        path: path.display().to_string(),
        status: FileImportStatus::Skipped,
        asset_id: None,
        derivatives: None,
        preview_to_make: false,
        pictures_not_written: None,
        not_decoded: None,
        deferred_formats: 0,
        not_taken: Vec::new(),
        attributes_not_taken: Vec::new(),
        left_because: None,
        capture_source: None,
        error: None,
    };
    match outcome {
        ImportOutcome::Imported {
            asset_id,
            derivatives,
            deferred_formats,
            preview_to_make,
            pictures_not_written,
            not_decoded,
            left_out,
            capture_source,
            attributes,
        } => {
            line.status = FileImportStatus::Imported;
            line.asset_id = Some(asset_id.to_string());
            line.derivatives = Some(if pictures_not_written.is_some() {
                DerivativeReport::NotWritten
            } else {
                (*derivatives).into()
            });
            line.pictures_not_written.clone_from(pictures_not_written);
            line.not_decoded.clone_from(not_decoded);
            line.preview_to_make = *preview_to_make;
            line.deferred_formats = *deferred_formats;
            line.capture_source = *capture_source;
            line.attributes_not_taken.clone_from(attributes);
            line.not_taken = left_out.iter().map(|what| what.as_str()).collect();
        }
        ImportOutcome::DuplicateSkipped { existing_uuid } => {
            line.status = FileImportStatus::Duplicate;
            line.asset_id = Some(existing_uuid.clone());
        }
        ImportOutcome::DuplicateInTrash { asset_id } => {
            line.status = FileImportStatus::DuplicateInTrash;
            line.asset_id = Some(asset_id.to_string());
            line.error = Some(IN_TRASH.to_owned());
        }
        ImportOutcome::OriginalPutBack { asset_id } => {
            line.status = FileImportStatus::OriginalPutBack;
            line.asset_id = Some(asset_id.to_string());
        }
        ImportOutcome::OriginalLost {
            asset_id,
            why,
            needs_repair,
        } => {
            line.status = FileImportStatus::OriginalLost;
            line.asset_id = Some(asset_id.to_string());
            line.error = Some(original_lost(path, why, *needs_repair));
        }
        ImportOutcome::CopySkipped { of } => {
            line.status = FileImportStatus::Duplicate;
            line.error = Some(copy_of(of));
        }
        ImportOutcome::CorruptUnreadable(reason) | ImportOutcome::PermissionDenied(reason) => {
            line.status = FileImportStatus::Failed;
            line.error = Some(reason.clone());
        }
        ImportOutcome::LeftInPlace(reason) => {
            line.status = FileImportStatus::LeftInPlace;
            line.left_because = Some(reason.code());
            line.error = Some(reason.to_string());
        }
        ImportOutcome::Empty(why) => {
            line.status = match why {
                EmptyFile::NoBytes | EmptyFile::OnlyZeros(_) => FileImportStatus::Empty,
                EmptyFile::Beside(_) => FileImportStatus::BesideEmpty,
                EmptyFile::OtherNoBytes => FileImportStatus::OtherEmpty,
            };
            line.error = Some(why.to_string());
        }
        ImportOutcome::Damaged(why) => {
            line.status = match why {
                DamagedFile::Itself(_) => FileImportStatus::Damaged,
                DamagedFile::Beside(_) => FileImportStatus::BesideDamaged,
            };
            line.error = Some(why.to_string());
        }
        ImportOutcome::NotPutBack(stranded) => {
            line.status = FileImportStatus::NotPutBack;
            line.error = Some(not_put_back(stranded));
        }
        ImportOutcome::ChangedSincePlan => {
            line.status = FileImportStatus::Failed;
            line.error = Some(CHANGED_SINCE_PLAN.to_owned());
        }
        ImportOutcome::PartialStackImported { skipped, .. } => {
            line.error = Some(format!("part of a stack; skipped {}", skipped.join(", ")));
        }
        ImportOutcome::LivePhotoWithoutPair => {
            line.error = Some("a Live Photo half without its pair".to_owned());
        }
        ImportOutcome::SidecarWithoutPair { ambiguous } => {
            line.status = FileImportStatus::SidecarWithoutPair;
            line.error = Some(unpaired(*ambiguous).to_owned());
        }
        ImportOutcome::Excluded => line.status = FileImportStatus::Excluded,
        ImportOutcome::LinkNotFollowed => {
            line.status = FileImportStatus::LinkNotFollowed;
            line.error = Some(LINK_NOT_FOLLOWED.to_owned());
        }
    }
    line
}

/// The summary of a run that a person reads: what was imported, and every reason an imported
/// original is still missing its derivatives, so a library of HEICs or videos never looks like
/// it silently lost its previews.
#[must_use]
pub fn summary_lines(report: &ImportReport) -> Vec<String> {
    summary(report, true)
}

/// [`summary_lines`] in numbers alone, for whoever lists the files below them.
pub(crate) fn totals(report: &ImportReport) -> Vec<String> {
    summary(report, false)
}

fn summary(report: &ImportReport, names: bool) -> Vec<String> {
    let to_go = report.not_reached;
    let head = match &report.stopped {
        None => "Done:".to_owned(),
        Some(StoppedEarly::Cancelled) => format!("Stopped with {to_go} file(s) to go:"),
        Some(StoppedEarly::SourceGone { path, .. }) => format!(
            "Stopped with {to_go} file(s) to go, because {path} is no longer there or cannot be read:"
        ),
        Some(StoppedEarly::LibraryGone { path }) => format!(
            "Stopped with {to_go} file(s) to go, because {path} can no longer be read or written:"
        ),
        Some(StoppedEarly::NoSpace {
            no_more_files: true,
            ..
        }) => format!(
            "Stopped with {to_go} file(s) to go, because the library's volume takes no more files:"
        ),
        Some(StoppedEarly::NoSpace { .. }) => {
            format!("Stopped with {to_go} file(s) to go, because the library's volume is full:")
        }
    };
    // None without `names`.
    let files: &[FileImportOutcome] = if names { &report.outcomes } else { &[] };
    let at = |status: FileImportStatus| {
        let files = files.iter();
        files
            .filter(move |file| file.status == status)
            .map(|file| file.path.as_str())
    };
    let mut facts = Facts::default();
    facts.total(report.imported, "file was imported", "files were imported");
    facts.plain(
        report.relocated,
        "was moved into the library, which now has its only copy on this disk",
        "were moved into the library, which now has their only copy on this disk",
    );
    say_copies(&mut facts, report.duplicates);
    say_put_back(&mut facts, report.originals_put_back);
    say_lost_before(&mut facts, report.lost_photos_imported);
    facts.plain(
        report.excluded,
        "was left out by --exclude",
        "were left out by --exclude",
    );
    facts.plain(
        report.derivatives_deferred,
        "has no previews, because nothing here reads its format",
        "have no previews, because nothing here reads their format",
    );
    say_unrecognised(&mut facts, report.unrecognised);
    say_not_checked(&mut facts, &report.not_checked_kinds);
    // Those that could not be written may lack the thumbnail too, and have a line of their own.
    let left = report.outcomes.iter();
    let left = left.filter(|file| file.preview_to_make && file.pictures_not_written.is_none());
    facts.plain(
        left.count(),
        "has a thumbnail and no preview yet; 'capsule library previews' makes it",
        "have a thumbnail and no preview yet; 'capsule library previews' makes them",
    );
    facts.attention(
        report.errors,
        "could not be read or imported",
        "could not be read or imported",
    );
    let unread = [
        FileImportStatus::Failed,
        FileImportStatus::OriginalLost,
        FileImportStatus::NotPutBack,
    ];
    facts.named(unread.into_iter().flat_map(&at), IN_THE_RECORD);
    say_in_trash(
        &mut facts,
        report.duplicates_in_trash,
        at(FileImportStatus::DuplicateInTrash),
        IN_THE_RECORD,
    );
    say_empty(
        &mut facts,
        report.empty,
        report.beside_empty,
        report.other_empty,
        at(FileImportStatus::Empty),
        IN_THE_RECORD,
    );
    say_damaged(&mut facts, report.damaged, report.beside_damaged, [], "");
    facts.attention(
        report.left_in_place,
        "could not be moved in place and is where it was",
        "could not be moved in place and are where they were",
    );
    facts.named(at(FileImportStatus::LeftInPlace), IN_THE_RECORD);
    facts.attention(report.stranded.len(), STRANDED, STRANDED);
    say_apart(&mut facts, &report.not_joined);
    say_set_aside(
        &mut facts,
        report.sidecars_without_pair,
        report.links_not_followed,
    );
    facts.attention(
        report.pictures_not_written,
        "was imported whole, but its thumbnail or preview could not be written; 'capsule library \
         previews' makes it, and '--json' says why",
        "were imported whole, but their thumbnails or previews could not be written; 'capsule \
         library previews' makes them, and '--json' says why",
    );
    facts.attention(
        report.derivatives_decode_failed,
        "in a supported format did not decode; its original is kept",
        "in a supported format did not decode; their originals are kept",
    );
    let undecoded = files.iter();
    let undecoded =
        undecoded.filter(|file| file.derivatives == Some(DerivativeReport::DecodeFailed));
    let undecoded: Vec<String> = undecoded
        .map(|file| match &file.not_decoded {
            Some(why) => format!("{} ({why})", file.path),
            None => file.path.clone(),
        })
        .collect();
    facts.named(undecoded.iter().map(String::as_str), IN_THE_JSON);
    let text = TextLeft {
        not_taken: report.text_not_taken,
        not_read: report.xmp_not_read,
    };
    text.say(&mut facts);
    say_attributes(&mut facts, report.attributes_not_taken);
    say_stand_in_dates(&mut facts, report.dated_by_filesystem, report.undated);
    let mut lines = vec![head];
    lines.extend(facts.lines(report.stopped.is_none()));
    lines
}

/// The files that `summary` imported and took for no picture or video. A file that goes with a photo
/// has no capture time of its own.
fn unrecognised(summary: &ImportExecutionSummary) -> usize {
    let outcomes = summary.outcomes.iter();
    let unrecognised = outcomes.filter(|(_, outcome)| {
        matches!(
            outcome,
            ImportOutcome::Imported {
                derivatives: DerivativeStatus::NotAKnownStill,
                capture_source: Some(_),
                ..
            }
        )
    });
    unrecognised.count()
}

/// Say how many files are taken for no picture or video.
pub(crate) fn say_unrecognised(facts: &mut Facts, count: usize) {
    facts.plain(
        count,
        "is in no format that Capsule recognises, so it is kept as it is and has no preview",
        "are in no format that Capsule recognises, so they are kept as they are and have no previews",
    );
}

/// The `kinds` of files that were not checked for damage, with their numbers.
#[must_use]
pub fn kinds_not_checked(kinds: &BTreeMap<String, usize>) -> String {
    let kinds: Vec<String> = kinds
        .iter()
        .map(|(kind, files)| format!(".{kind}: {files}"))
        .collect();
    kinds.join(", ")
}

/// Say how many files could not be checked for damage. It is no fault of theirs.
pub(crate) fn say_not_checked(facts: &mut Facts, kinds: &BTreeMap<String, usize>) {
    let named = kinds_not_checked(kinds);
    let more =
        "'capsule inspect --decode' on the source decodes the photos among them and finds more";
    let said = format!("could not be checked for damage ({named}); {more}");
    facts.plain(kinds.values().sum(), &said, &said);
}

/// Say how many originals the library had lost and has again.
pub(crate) fn say_put_back(facts: &mut Facts, count: usize) {
    facts.plain(
        count,
        "original that the library had lost is back, from a file that stays where it is",
        "originals that the library had lost are back, from files that stay where they are",
    );
}

/// Say how many photos came in as new ones because the library had lost all of them.
pub(crate) fn say_lost_before(facts: &mut Facts, count: usize) {
    facts.plain(
        count,
        "photo that the library had lost came in as a new one, without the album, the edits and the \
         rating it had",
        "photos that the library had lost came in as new ones, without the albums, the edits and the \
         ratings they had",
    );
}

/// Say how many files the library or the source has twice.
pub(crate) fn say_copies(facts: &mut Facts, copies: usize) {
    facts.plain(
        copies,
        "is a byte-for-byte copy of a file in the library or earlier in this import, and stays \
         where it is",
        "are byte-for-byte copies of a file in the library or earlier in this import, and stay \
         where they are",
    );
}

/// Where a run lists all its files that were not imported.
pub(crate) const IN_THE_RECORD: &str =
    "'capsule imports list' names this run, and 'capsule imports show' lists its files";

/// Where that is listed which the record does not hold.
const IN_THE_JSON: &str = "'--json' names them all";

/// Say how many files are empty photos and videos, how many belong to one, and how many are `other`
/// empty files, of which nothing is missing. `paths` are the first ones.
pub(crate) fn say_empty<'p>(
    facts: &mut Facts,
    empty: usize,
    beside: usize,
    other: usize,
    paths: impl IntoIterator<Item = &'p str>,
    rest_in: &'static str,
) {
    facts.plain(
        other,
        "is empty (0 bytes) and by its name no photo or video, and stays where it is",
        "are empty (0 bytes) and by their names no photos or videos, and stay where they are",
    );
    facts.attention(
        empty,
        "is empty (0 bytes, or only zero bytes), probably a failed copy, and stays where it is; \
         look for a whole one",
        "are empty (0 bytes, or only zero bytes), probably failed copies, and stay where they are; \
         look for whole ones",
    );
    facts.named(paths, rest_in);
    facts.attention(
        beside,
        "belongs to an empty file and stays beside it",
        "belong to an empty file and stay beside it",
    );
}

/// Say how many files are damaged and how many belong to one.
pub(crate) fn say_damaged<'p>(
    facts: &mut Facts,
    damaged: usize,
    beside: usize,
    paths: impl IntoIterator<Item = &'p str>,
    rest_in: &'static str,
) {
    facts.attention(
        damaged,
        "is damaged, is listed above, and stays where it is; '--include-damaged' imports it as it is",
        "are damaged, are listed above, and stay where they are; '--include-damaged' imports them \
         as they are",
    );
    facts.named(paths, rest_in);
    facts.attention(
        beside,
        "belongs to a damaged file and stays beside it",
        "belong to a damaged file and stay beside it",
    );
}

/// Say what of the source describes nothing or was not looked into.
pub(crate) fn say_set_aside(facts: &mut Facts, unpaired: usize, links: usize) {
    facts.attention(
        unpaired,
        "metadata sidecar has no file to pair with",
        "metadata sidecars have no file to pair with",
    );
    facts.attention(
        links,
        "link to a folder is not followed; name the folder itself to import it",
        "links to folders are not followed; name the folders themselves to import them",
    );
}

/// Say how many files have extended attributes that stayed with their sources.
pub(crate) fn say_attributes(facts: &mut Facts, files: usize) {
    let what = |has: &str| {
        format!(
            "{has} extended attributes, such as a file manager's tags, that the library does not \
             have; '--json' names them"
        )
    };
    facts.attention(files, &what("has"), &what("have"));
}

/// Say how many files have a date that says nothing of when the photo was taken.
pub(crate) fn say_stand_in_dates(facts: &mut Facts, by_file: usize, undated: usize) {
    facts.attention(
        by_file,
        "does not say when it was taken and is dated by its file; 'capsule repair capture-time' \
         lists it",
        "do not say when they were taken and are dated by their file; 'capsule repair \
         capture-time' lists them",
    );
    facts.attention(
        undated,
        "has no usable date and got the time of the import; 'capsule repair capture-time' lists it",
        "have no usable date and got the time of the import; 'capsule repair capture-time' lists \
         them",
    );
}

/// What the line of an imported file says of a date that only stands in for one.
pub(crate) const fn stand_in_note(source: Option<CaptureSource>) -> Option<&'static str> {
    match source {
        Some(CaptureSource::Filesystem) => Some("dated by its file"),
        Some(CaptureSource::ImportClock) => Some("no date; got the time of the import"),
        Some(CaptureSource::Embedded | CaptureSource::Exporter | CaptureSource::Container)
        | None => None,
    }
}

/// How many files carry text of their own that did not reach the library. One can count as both.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TextLeft {
    /// With a caption, keyword, rating or place that was not all taken.
    pub(crate) not_taken: usize,
    /// With an XMP packet that was not read, so nobody knows what is in it.
    pub(crate) not_read: usize,
}

impl TextLeft {
    /// Count the files by what each of them has under `not_taken` in the report.
    pub(crate) fn of<'a>(files: impl Iterator<Item = &'a [&'static str]> + Clone) -> Self {
        let xmp = LeftOut::Xmp.as_str();
        let having = |wanted: &dyn Fn(&str) -> bool| {
            let having = files.clone().filter(|file| file.iter().any(|w| wanted(w)));
            having.count()
        };
        Self {
            not_taken: having(&|what| what != xmp),
            not_read: having(&|what| what == xmp),
        }
    }

    /// Say them.
    pub(crate) fn say(self, facts: &mut Facts) {
        facts.attention(
            self.not_taken,
            "has a caption, keyword, rating or place that was not all taken; its original or its export \
             keeps it",
            "have a caption, keyword, rating or place that was not all taken; their originals or their \
             export keep it",
        );
        facts.attention(
            self.not_read,
            "has XMP metadata that was not read and may hold a caption, keywords or a rating; its \
             original keeps it",
            "have XMP metadata that was not read and may hold a caption, keywords or a rating; \
             their originals keep it",
        );
    }
}

#[cfg(test)]
mod tests;

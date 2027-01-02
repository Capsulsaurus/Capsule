//! What `capsule import` says of its report to a person. The report itself, which `--json` prints,
//! is [`capsule_app::import_report`].

use std::collections::BTreeMap;

pub use capsule_app::import_report::{
    CHANGED_SINCE_PLAN, DamagedFileLine, DerivativeReport, FileImportOutcome, FileImportStatus,
    IN_TRASH, ImportReport, LINK_NOT_FOLLOWED, NotJoinedFile, StoppedEarly, StrandedFile, TextLeft,
    copy_of, damaged_files, kinds_not_checked, not_put_back, original_lost, unpaired,
};
use capsule_core::sidecar::CaptureSource;
use capsule_library::import::{NotEnoughSpace, way_past};

use crate::human_bytes;

pub mod dry_run;
pub(crate) mod facts;
pub mod folders;

use self::facts::Facts;
pub(crate) use self::facts::NEEDS_ATTENTION;

/// What a person is told of a file that is not with the photo beside it.
pub(crate) fn not_joined_line(file: &NotJoinedFile) -> String {
    format!(
        "{}: it is in the library as {}, but not with the photo beside it: {}",
        file.path, file.asset_id, file.error
    )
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

/// What a run left undone, in words.
pub(crate) trait LeftUndone {
    /// What the run left undone, as a sentence. `None` when every file was imported or held.
    fn left_undone(&self) -> Option<String>;
}

impl LeftUndone for ImportReport {
    fn left_undone(&self) -> Option<String> {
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

/// What the line of a file says whose bytes the library has.
pub(crate) const HELD: &str = "a copy of what the library has";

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
    say_text_left(text, &mut facts);
    say_attributes(&mut facts, report.attributes_not_taken);
    say_stand_in_dates(&mut facts, report.dated_by_filesystem, report.undated);
    let mut lines = vec![head];
    lines.extend(facts.lines(report.stopped.is_none()));
    lines
}

/// Say how many files are taken for no picture or video.
pub(crate) fn say_unrecognised(facts: &mut Facts, count: usize) {
    facts.plain(
        count,
        "is in no format that Capsule recognises, so it is kept as it is and has no preview",
        "are in no format that Capsule recognises, so they are kept as they are and have no previews",
    );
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

/// Say how many files carry text of their own that did not reach the library.
pub(crate) fn say_text_left(text: TextLeft, facts: &mut Facts) {
    facts.attention(
        text.not_taken,
        "has a caption, keyword, rating or place that was not all taken; its original or its export \
         keeps it",
        "have a caption, keyword, rating or place that was not all taken; their originals or their \
         export keep it",
    );
    facts.attention(
        text.not_read,
        "has XMP metadata that was not read and may hold a caption, keywords or a rating; its \
         original keeps it",
        "have XMP metadata that was not read and may hold a caption, keywords or a rating; \
         their originals keep it",
    );
}

#[cfg(test)]
mod tests;

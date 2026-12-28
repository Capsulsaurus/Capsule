//! What `capsule import` reports: the run's totals and each file's outcome, as the one JSON
//! document `--json` prints and as the closing line a person reads.
//!
//! The report exists so a gap is never silent (SSoT: thumbnails § Media Is Rawshift's). Every
//! file is kept whatever the build's codecs support, so the interesting number after an import
//! is not "how many were refused" (none are) but **how many arrived without derivatives**, and
//! why: `deferred` is the expected gap a later build backfills (a HEIC, a RAW, a video), while
//! `decode_failed` is a format this build decodes whose bytes did not.

use std::path::Path;

use capsule_core::exif::LeftOut;
use capsule_library::import::{
    ImportActionPlan, ImportExecutionSummary, ImportOutcome, PlanCounts,
};
use capsule_library::lifecycle::DerivativeStatus;
use serde::Serialize;

pub(crate) mod dry_run;
pub mod folders;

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
    /// The file could not be read or committed; `error` says why.
    Failed,
    /// An exporter's metadata sidecar that describes no file of the export; `error` says so.
    SidecarWithoutPair,
    /// Left out because `--exclude` said so.
    Excluded,
    /// A symbolic link to a folder. Nothing behind it was looked at.
    LinkNotFollowed,
    /// Left out for a reason that is neither a duplicate nor an error.
    Skipped,
}

/// Whether an imported original has its thumbnail and preview yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DerivativeReport {
    /// The derivatives this build can encode were generated.
    Generated,
    /// No codec in this build for the format; generated when a later build can.
    Deferred,
    /// A format this build decodes, whose bytes did not decode.
    DecodeFailed,
    /// Nothing to derive: a document, a sidecar or an unknown kind of file.
    NotApplicable,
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
    /// For an imported file, whether it has a thumbnail and waits for `capsule library previews`
    /// to make its preview.
    pub preview_to_make: bool,
    /// For an imported file, the `(tier, format)` variants this build cannot encode.
    pub deferred_formats: u32,
    /// What the file carries and the library did not take: `caption`, `caption_end`, `keyword`,
    /// `rating` or `xmp`, once for each. The original keeps it.
    pub not_taken: Vec<&'static str>,
    /// For a failed or skipped file or a second copy, why.
    pub error: Option<String>,
}

/// The outcome of a `capsule import` run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ImportReport {
    /// Candidates the scan found (a RAW+JPEG pair is one candidate of two files).
    pub candidates: usize,
    /// Source files the scan found.
    pub files: usize,
    /// Candidates the plan chose to import.
    pub planned: usize,
    /// Source bytes the plan chose to import.
    pub planned_bytes: u64,
    /// Files imported this run.
    pub imported: usize,
    /// Files the library already held, or that the source held twice.
    pub duplicates: usize,
    /// Files that could not be read or committed.
    pub errors: usize,
    /// Exporter metadata sidecars that describe no file of the export. Not errors: no photo is
    /// missing, but a caption, favourite or location reached none.
    pub sidecars_without_pair: usize,
    /// Files `--exclude` left out. `files` does not count them.
    pub excluded: usize,
    /// Symbolic links to folders, which are not followed.
    pub links_not_followed: usize,
    /// Imported files whose derivatives are deferred until a build has their codec.
    pub derivatives_deferred: usize,
    /// Imported files with a thumbnail whose preview `capsule library previews` makes.
    pub previews_to_make: usize,
    /// Imported files in a decodable format whose bytes did not decode.
    pub derivatives_decode_failed: usize,
    /// `(tier, format)` variants across the run this build cannot encode.
    pub formats_deferred: usize,
    /// Imported files that carry a caption, keyword or rating that was not all taken.
    pub text_not_taken: usize,
    /// Imported files with an XMP packet that was refused or is in a format it is not read from.
    /// Whether it holds a caption, keyword or rating is not known.
    pub xmp_not_read: usize,
    /// Which album each folder went into, for an import with `--folders-as-albums`.
    pub folder_albums: Option<FolderReport>,
    /// One entry per source file the run reached, sorted by path.
    pub outcomes: Vec<FileImportOutcome>,
}

impl ImportReport {
    /// The report for a run that scanned `candidates` candidates of `files` files, planned
    /// `counts`, and executed into `summary` (empty when nothing was executed).
    #[must_use]
    pub fn new(
        candidates: usize,
        files: usize,
        counts: &PlanCounts,
        summary: &ImportExecutionSummary,
    ) -> Self {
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
            planned: counts.to_import,
            planned_bytes: counts.total_size,
            imported: summary.imported_count(),
            duplicates: summary.duplicate_count(),
            errors: summary.error_count(),
            sidecars_without_pair: summary.sidecar_without_pair_count(),
            excluded: summary.excluded_count(),
            links_not_followed: summary.link_not_followed_count(),
            derivatives_deferred: summary.deferred_derivative_count(),
            previews_to_make: summary.previews_to_make(),
            derivatives_decode_failed: summary.decode_failed_count(),
            formats_deferred: summary.deferred_format_count(),
            text_not_taken: text.not_taken,
            xmp_not_read: text.not_read,
            folder_albums: None,
            outcomes,
        }
    }

    /// What became of each file that is imported or a duplicate, for [`FolderReport`].
    pub(crate) fn filed(&self) -> Vec<(String, Filed)> {
        let filed = self.outcomes.iter().filter_map(|line| {
            let filed = match line.status {
                FileImportStatus::Imported => Filed::Imported,
                FileImportStatus::Duplicate => {
                    Filed::HeldBy(line.asset_id.as_deref()?.parse().ok()?)
                }
                _ => return None,
            };
            Some((line.path.clone(), filed))
        });
        filed.collect()
    }
}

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

/// What was set aside on purpose, as the sentences a person reads.
pub(crate) fn set_aside(excluded: usize, links: usize) -> impl Iterator<Item = String> {
    let excluded = (excluded > 0).then(|| format!("{excluded} left out by --exclude."));
    let links = (links > 0).then(|| format!("{links} link(s) to a folder not followed."));
    excluded.into_iter().chain(links)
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
        deferred_formats: 0,
        not_taken: Vec::new(),
        error: None,
    };
    match outcome {
        ImportOutcome::Imported {
            asset_id,
            derivatives,
            deferred_formats,
            preview_to_make,
            left_out,
        } => {
            line.status = FileImportStatus::Imported;
            line.asset_id = Some(asset_id.to_string());
            line.derivatives = Some((*derivatives).into());
            line.preview_to_make = *preview_to_make;
            line.deferred_formats = *deferred_formats;
            line.not_taken = left_out.iter().map(|what| what.as_str()).collect();
        }
        ImportOutcome::DuplicateSkipped { existing_uuid } => {
            line.status = FileImportStatus::Duplicate;
            line.asset_id = Some(existing_uuid.clone());
        }
        ImportOutcome::CopySkipped { of } => {
            line.status = FileImportStatus::Duplicate;
            line.error = Some(copy_of(of));
        }
        ImportOutcome::CorruptUnreadable(reason) | ImportOutcome::PermissionDenied(reason) => {
            line.status = FileImportStatus::Failed;
            line.error = Some(reason.clone());
        }
        ImportOutcome::CorruptTransfer => {
            line.status = FileImportStatus::Failed;
            line.error = Some("the bytes changed while they were read".to_owned());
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

/// The outcomes a plan decided without executing anything: each file the library already holds,
/// each file it could not read and each exporter sidecar the source read reports, exactly as the executor would have reported them. A run with nothing to
/// import reports from this, so an all-unreadable source still names every file it lost. A copy of
/// a file the plan does import is not here, because its outcome waits for that import.
#[must_use]
pub fn skipped_by_plan(plan: &ImportActionPlan) -> ImportExecutionSummary {
    let noted = plan
        .notes
        .iter()
        .map(|(path, note)| (path.clone(), ImportOutcome::from(note)));
    let outcomes = noted
        .chain(
            plan.actions
                .iter()
                .flat_map(|(candidate, decision)| decision.settled_outcomes(candidate)),
        )
        .collect();
    ImportExecutionSummary { outcomes }
}

/// The closing line of a human-readable run: what was imported, and every reason an imported
/// original is still missing its derivatives, so a library of HEICs or videos never looks like
/// it silently lost its previews.
#[must_use]
pub fn summary_line(report: &ImportReport) -> String {
    let mut parts = vec![format!(
        "Done: {} imported, {} duplicate(s), {} error(s).",
        report.imported, report.duplicates, report.errors
    )];
    if report.sidecars_without_pair > 0 {
        parts.push(format!(
            "{} metadata sidecar(s) with no file to pair.",
            report.sidecars_without_pair
        ));
    }
    parts.extend(set_aside(report.excluded, report.links_not_followed));
    if report.derivatives_deferred > 0 {
        parts.push(format!(
            "{} without previews until a build has their codec.",
            report.derivatives_deferred
        ));
    }
    if report.previews_to_make > 0 {
        parts.push(format!(
            "{} with a thumbnail and no preview yet; 'capsule library previews' makes them.",
            report.previews_to_make
        ));
    }
    if report.derivatives_decode_failed > 0 {
        parts.push(format!(
            "{} in a supported format did not decode; their originals are kept.",
            report.derivatives_decode_failed
        ));
    }
    let text = TextLeft {
        not_taken: report.text_not_taken,
        not_read: report.xmp_not_read,
    };
    parts.extend(text.sentences());
    parts.join(" ")
}

/// How many files carry text of their own that did not reach the library. One can count as both.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TextLeft {
    /// With a caption, keyword or rating that was not all taken.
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

    /// The sentences a person reads about them.
    pub(crate) fn sentences(self) -> impl Iterator<Item = String> {
        let not_taken = (self.not_taken > 0).then(|| {
            format!(
                "{} with a caption, keyword or rating that was not all taken; their originals \
                 keep it.",
                self.not_taken
            )
        });
        let not_read = (self.not_read > 0).then(|| {
            format!(
                "{} with XMP metadata that was not read and may hold a caption, keywords or a \
                 rating; their originals keep it.",
                self.not_read
            )
        });
        not_taken.into_iter().chain(not_read)
    }
}

#[cfg(test)]
mod tests;

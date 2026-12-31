//! `capsule inspect`: which files Capsule makes previews of, which it cannot decode here, and which it
//! does not recognise. The dry run of an import says the same of the files it would take, through
//! [`without_previews`].

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use capsule_core::import::group::is_media;
use capsule_core::import::scan::ScanNote;
use capsule_core::media::whole::Judgement;
use capsule_library::decoder::heic_report;
use capsule_library::import::{
    Decoded, EmptyFile, Exclusions, Found, Inspected, Inspection, Recognised, Support, inspect,
};
use eyre::{Result, eyre};
use serde::Serialize;

use crate::cli::ProgressArg;
use crate::decoders::{HeicDecoder, missing};
use crate::failure::{Failure, usage};
use crate::import_paths::check_sources;
use crate::import_report::dry_run::FileVerdict;
use crate::import_report::kinds_not_checked;
use crate::import_stop::ImportStopper;
use crate::output::{Report, finish, say_block};
use crate::progress::Shown;

/// How many files of a group are named, unless all are asked for.
const NAMED: usize = 5;

/// The media type of a HEIC.
const HEIC: &str = "image/heic";

/// What `capsule inspect` was asked.
#[derive(Debug)]
pub(crate) struct Request {
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) exclude: Vec<String>,
    pub(crate) decode: bool,
    pub(crate) all: bool,
    pub(crate) progress: ProgressArg,
    pub(crate) json: bool,
}

/// What was found of one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    /// It was recognised or not, as `recognised` says.
    LookedAt,
    /// It goes with a photo beside it, as an XMP file does.
    Sidecar,
    /// It has no bytes, or `--decode` found nothing but zeros in it, which `error` says then.
    Empty,
    /// It could not be read; `error` says why.
    Failed,
}

/// Whether a file was really decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum DecodeStatus {
    Decoded,
    /// It is in a variant of its format that nothing here decodes.
    NoDecoder,
    /// Its bytes did not decode.
    Failed,
    /// Nothing here decodes files of its format, so it was not tried.
    NotTried,
}

/// One file's line of the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct FileLine {
    path: String,
    status: Status,
    bytes: Option<u64>,
    /// What it starts like. No pixel was decoded for this.
    recognised: Option<Recognised>,
    /// With `--decode`, what came of decoding it.
    decode: Option<DecodeStatus>,
    /// The width and height it was decoded to.
    dimensions: Option<(u32, u32)>,
    /// With `--decode`, whether it is whole, by the word a dry run says. One that did not decode is
    /// never called sound.
    verdict: Option<FileVerdict>,
    /// What the verdict goes by.
    verdict_reason: Option<String>,
    /// Why it was not read or not decoded, or that it has only zeros.
    error: Option<String>,
}

/// How many files there are of one kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct FormatTally {
    support: Support,
    /// The media type, where there is one.
    format: Option<&'static str>,
    /// For files without one, their extension in lower case, empty for none.
    extension: Option<String>,
    files: usize,
}

/// What `capsule inspect --json` prints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
struct InspectReport {
    /// Whether the files were decoded. If not, each was recognised by its start alone.
    decoded: bool,
    files: usize,
    makes_previews: usize,
    no_decoder: usize,
    name_only: usize,
    unrecognised: usize,
    sidecars: usize,
    empty: usize,
    errors: usize,
    excluded: usize,
    links_not_followed: usize,
    /// Files that are recognised and did not decode, or are in a variant that is not decoded.
    not_decoded: usize,
    damaged: usize,
    cannot_tell: usize,
    /// Files that were read whole and could not be checked for damage. Some of them may have decoded,
    /// which does not show every loss.
    not_checked: usize,
    /// How many of them have each ending, in lower case.
    not_checked_kinds: BTreeMap<String, usize>,
    /// What there is to read a HEIC with, if there are some and nothing here reads them.
    heic: Option<HeicDecoder>,
    by_format: Vec<FormatTally>,
    outcomes: Vec<FileLine>,
}

impl Report for InspectReport {
    /// A file that is not recognised, or does not decode, is an answer. One that was not read is none.
    fn shortfall(&self) -> Option<Failure> {
        (self.errors > 0)
            .then(|| Failure::partial(format!("{} file(s) could not be read.", self.errors)))
    }
}

/// Whether a file that was `recognised` as this is taken for no picture or video.
pub(crate) fn is_unrecognised(recognised: Option<Recognised>) -> bool {
    recognised.is_some_and(|it| it.support == Support::Unrecognised)
}

/// The extension of `path` in lower case.
pub(crate) fn extension(path: &str) -> String {
    let extension = Path::new(path).extension().unwrap_or_default();
    extension.to_string_lossy().to_lowercase()
}

fn line(file: Inspected) -> FileLine {
    let mut line = FileLine {
        path: file.path.display().to_string(),
        status: Status::LookedAt,
        bytes: Some(file.bytes),
        recognised: None,
        decode: None,
        dimensions: None,
        verdict: None,
        verdict_reason: None,
        error: None,
    };
    match file.found {
        Found::Sidecar => line.status = Status::Sidecar,
        Found::Empty => line.status = Status::Empty,
        Found::Zeros(bytes) => {
            line.status = Status::Empty;
            line.error = Some(EmptyFile::OnlyZeros(bytes).to_string());
        }
        Found::Unreadable(error) => {
            line.status = Status::Failed;
            line.bytes = None;
            line.error = Some(error);
        }
        Found::File { recognised, tried } => {
            line.recognised = Some(recognised);
            let Some(tried) = tried else {
                return line;
            };
            line.verdict = Some(tried.judgement.verdict().into());
            line.verdict_reason = match tried.judgement {
                Judgement::Sound | Judgement::NotChecked => None,
                Judgement::Noted(note) => Some(note.to_string()),
                Judgement::Damaged(damage) => Some(damage.to_string()),
            };
            line.decode = Some(match tried.decoded {
                Decoded::Picture(width, height) => {
                    line.dimensions = Some((width, height));
                    if line.verdict == Some(FileVerdict::NotChecked) {
                        let reason = "it decoded, which does not show every loss in this format";
                        line.verdict_reason = Some(reason.to_owned());
                    }
                    DecodeStatus::Decoded
                }
                Decoded::NoDecoder(why) => {
                    line.error = Some(why);
                    DecodeStatus::NoDecoder
                }
                Decoded::Failed(why) => {
                    line.error = Some(why);
                    if matches!(
                        line.verdict,
                        Some(FileVerdict::Sound | FileVerdict::NotChecked)
                    ) {
                        line.verdict = Some(FileVerdict::CannotTell);
                        let reason = "it did not decode, and nothing else says that it is whole";
                        line.verdict_reason = Some(reason.to_owned());
                    }
                    DecodeStatus::Failed
                }
                Decoded::NotTried => DecodeStatus::NotTried,
            });
        }
    }
    line
}

impl InspectReport {
    fn new(inspection: Inspection, decoded: bool) -> Self {
        let outcomes: Vec<FileLine> = inspection.files.into_iter().map(line).collect();
        let count = |is: &dyn Fn(&FileLine) -> bool| outcomes.iter().filter(|f| is(f)).count();
        let supported =
            |support| count(&|file| file.recognised.is_some_and(|it| it.support == support));
        let noted = |note: &ScanNote| inspection.notes.iter().filter(|(_, it)| it == note).count();
        let mut tallies = BTreeMap::new();
        for file in &outcomes {
            let Some(it) = file.recognised else { continue };
            let extension = it.format.is_none().then(|| extension(&file.path));
            *tallies
                .entry((it.support, it.format, extension))
                .or_insert(0) += 1;
        }
        let tally = |((support, format, extension), files)| FormatTally {
            support,
            format,
            extension,
            files,
        };
        let mut by_format: Vec<FormatTally> = tallies.into_iter().map(tally).collect();
        by_format.sort_by_key(|tally| (tally.support, std::cmp::Reverse(tally.files)));
        let not_checked = |file: &&FileLine| file.verdict == Some(FileVerdict::NotChecked);
        let mut not_checked_kinds = BTreeMap::new();
        for file in outcomes.iter().filter(not_checked) {
            *not_checked_kinds.entry(extension(&file.path)).or_insert(0) += 1;
        }
        let mut report = Self {
            decoded,
            files: outcomes.len(),
            makes_previews: supported(Support::MakesPreviews),
            no_decoder: supported(Support::NoDecoder),
            name_only: supported(Support::NameOnly),
            unrecognised: supported(Support::Unrecognised),
            sidecars: count(&|file| file.status == Status::Sidecar),
            empty: count(&|file| file.status == Status::Empty),
            errors: count(&|file| file.status == Status::Failed),
            excluded: noted(&ScanNote::Excluded),
            links_not_followed: noted(&ScanNote::LinkedFolder),
            not_decoded: count(&did_not_decode),
            damaged: count(&|file| file.verdict == Some(FileVerdict::Damaged)),
            cannot_tell: count(&|file| file.verdict == Some(FileVerdict::CannotTell)),
            not_checked: not_checked_kinds.values().sum(),
            not_checked_kinds,
            heic: None,
            by_format,
            outcomes,
        };
        // A folder that could not be listed hides files, so it is a failure as they are.
        for (path, note) in inspection.notes {
            if let ScanNote::UnreadableFolder(why) = note {
                report.errors += 1;
                report.outcomes.push(line(Inspected {
                    path,
                    bytes: 0,
                    found: Found::Unreadable(why),
                }));
            }
        }
        report.outcomes.sort_by(|a, b| a.path.cmp(&b.path));
        report
    }

    fn render(&self, all: bool) -> String {
        let limit = if all { usize::MAX } else { NAMED };
        let mut out = format!("{} file(s) looked at.\n", self.files);
        out.push_str(if self.decoded {
            "Each photo and video was read whole, and the photos were decoded.\n"
        } else {
            "Each was recognised by its start alone and nothing was decoded, so a damaged file or an \
             odd variant of a format does not show. '--decode' decodes them.\n"
        });
        if self.makes_previews > 0 {
            let of_these = |file: &&FileLine| {
                file.recognised
                    .is_some_and(|it| it.support == Support::MakesPreviews)
            };
            let made = self.outcomes.iter().filter(of_these);
            let failed = made.filter(|file| did_not_decode(file)).count();
            let _ = match failed {
                0 => writeln!(out, "Makes previews: {}", self.makes_previews),
                _ => writeln!(
                    out,
                    "In a format that makes previews: {}, of which {failed} did not decode",
                    self.makes_previews
                ),
            };
            let made = self.by_format.iter();
            for tally in made.filter(|tally| tally.support == Support::MakesPreviews) {
                let format = tally.format.unwrap_or_default();
                let _ = writeln!(out, "  {format}: {}", tally.files);
            }
        }
        let recognised = self.outcomes.iter();
        let recognised = recognised.filter_map(|file| Some((file.path.as_str(), file.recognised?)));
        out.push_str(&groups(recognised.clone(), limit));
        if let Some(heic) = &self.heic {
            let _ = writeln!(out, "{}", missing(heic));
        }
        let misnamed = recognised.filter(|(_, it)| it.name_differs);
        let misnamed = misnamed.map(|(path, it)| (path, it.format));
        list(
            &mut out,
            "The name says another format than the start:",
            misnamed,
            limit,
        );
        let files = || self.outcomes.iter();
        let why = |file: &'_ FileLine| (file.path.clone(), file.error.clone());
        let judged = |verdict: FileVerdict| {
            files()
                .filter(move |file| file.verdict == Some(verdict))
                .map(|file| (file.path.clone(), file.verdict_reason.clone()))
        };
        list(
            &mut out,
            "Did not decode:",
            files().filter(|file| did_not_decode(file)).map(why),
            limit,
        );
        list(&mut out, "Damaged:", judged(FileVerdict::Damaged), limit);
        list(
            &mut out,
            "Perhaps damaged. Some sound files are like this too:",
            judged(FileVerdict::CannotTell),
            limit,
        );
        let at = |status: Status| files().filter(move |file| file.status == status);
        list(
            &mut out,
            "Empty:",
            at(Status::Empty).map(|file| {
                let why = file.error.clone();
                (file.path.clone(), why.or(Some("0 bytes".to_owned())))
            }),
            limit,
        );
        list(
            &mut out,
            "Could not be read:",
            at(Status::Failed).map(why),
            limit,
        );
        if self.not_checked > 0 {
            let kinds = kinds_not_checked(&self.not_checked_kinds);
            let _ = writeln!(
                out,
                "{} could not be checked for damage ({kinds}). Those that decoded may have lost \
                 something all the same.",
                self.not_checked
            );
        }
        for (count, what) in [
            (
                self.sidecars,
                "go with a photo beside them, as XMP files do",
            ),
            (self.excluded, "left out by --exclude"),
            (
                self.links_not_followed,
                "links to folders, which are not followed",
            ),
        ] {
            if count > 0 {
                let _ = writeln!(out, "{count} {what}.");
            }
        }
        out
    }
}

fn did_not_decode(file: &FileLine) -> bool {
    matches!(
        file.decode,
        Some(DecodeStatus::NoDecoder | DecodeStatus::Failed)
    )
}

/// Name the first `limit` of `files` under `title`, each with its note, if there are any.
fn list<P: AsRef<str>, N: AsRef<str>>(
    out: &mut String,
    title: &str,
    files: impl Iterator<Item = (P, Option<N>)>,
    limit: usize,
) {
    let mut count = 0;
    for (path, note) in files {
        if count == 0 {
            let _ = writeln!(out, "{title}");
        }
        count += 1;
        if count <= limit {
            let _ = match note {
                Some(note) => writeln!(out, "  {} ({})", path.as_ref(), note.as_ref()),
                None => writeln!(out, "  {}", path.as_ref()),
            };
        }
    }
    more(out, "  ", count, limit);
}

fn more(out: &mut String, indent: &str, count: usize, limit: usize) {
    let rest = count.saturating_sub(limit);
    if rest > 0 {
        let _ = writeln!(
            out,
            "{indent}and {rest} more; 'capsule inspect --all' names them"
        );
    }
}

/// What a dry run says of the files that it `recognised` and that would have no previews: how many
/// there are of each format, and the first of them.
pub(crate) fn without_previews<'p>(
    recognised: impl Iterator<Item = (&'p str, Recognised)>,
) -> String {
    groups(recognised, NAMED)
}

fn groups<'p>(recognised: impl Iterator<Item = (&'p str, Recognised)>, limit: usize) -> String {
    // By what is said of them.
    let mut kinds: BTreeMap<(Support, String), Vec<&str>> = BTreeMap::new();
    for (path, it) in recognised {
        if it.support != Support::MakesPreviews {
            kinds
                .entry((it.support, kind(path, it)))
                .or_default()
                .push(path);
        }
    }
    let mut out = String::new();
    for (support, title) in [
        (Support::NoDecoder, "Known, but nothing here decodes them:"),
        (
            Support::NameOnly,
            "Photos or videos by their name alone. They do not start like one, and may be damaged:",
        ),
        (
            Support::Unrecognised,
            "Not recognised, so without previews:",
        ),
    ] {
        let of_support = kinds.iter().filter(|((it, _), _)| *it == support);
        let mut of_support: Vec<_> = of_support.map(|((_, kind), files)| (kind, files)).collect();
        if of_support.is_empty() {
            continue;
        }
        // A photo that is not recognised matters more than any number of documents.
        of_support.sort_by_key(|(_, files)| {
            let is_photo = is_media(Path::new(files[0]));
            (!is_photo, std::cmp::Reverse(files.len()))
        });
        let count: usize = of_support.iter().map(|(_, files)| files.len()).sum();
        let _ = writeln!(out, "{title} {count}");
        for (kind, files) in of_support {
            let _ = writeln!(out, "  {kind}: {}", files.len());
            for path in files.iter().take(limit) {
                let _ = writeln!(out, "    {path}");
            }
            more(&mut out, "    ", files.len(), limit);
        }
    }
    out
}

/// What kind of file the one at `path` is, in words, with what is missing for it.
fn kind(path: &str, it: Recognised) -> String {
    if it.support != Support::Unrecognised {
        let format = it.format.unwrap_or_default();
        return match it.support {
            Support::NoDecoder if format == HEIC => {
                format!("{format} (no HEVC decoder; 'capsule decoders' says what is missing)")
            }
            Support::NoDecoder if format.starts_with("video/") => {
                format!("{format} (Capsule makes no previews of videos yet)")
            }
            _ => format.to_owned(),
        };
    }
    let mut kind = match extension(path).as_str() {
        "" => "no extension".to_owned(),
        extension => format!(".{extension}"),
    };
    if let Some(format) = it.format {
        let _ = write!(kind, " (starts like {format})");
    } else if is_media(Path::new(path)) {
        kind.push_str(" (by its name a photo or video)");
    }
    kind
}

/// Run `capsule inspect`.
///
/// # Errors
///
/// A pattern that is no glob, a path that is wrong, a source that went away, and the report's own shortfall.
#[tracing::instrument(skip_all, fields(sources = request.paths.len(), decode = request.decode))]
pub(crate) fn run(request: &Request) -> Result<()> {
    let exclusions = Exclusions::new(&request.exclude).map_err(|e| usage(e.to_string()))?;
    check_sources(&request.paths)?;
    ImportStopper::default().listen(request.json);
    let shown = Shown::begin(request.progress);
    let inspection = inspect(
        &request.paths,
        &exclusions,
        request.decode,
        shown.progress(),
    )
    .map_err(|gone| eyre!("Looking at the files failed: {gone}"))?;
    drop(shown);
    let mut report = InspectReport::new(inspection, request.decode);
    let is_undecoded =
        |tally: &FormatTally| (tally.support, tally.format) == (Support::NoDecoder, Some(HEIC));
    if report.by_format.iter().any(is_undecoded) {
        report.heic = heic_report().as_ref().map(Into::into);
    }
    finish(request.json, &report, |report| {
        say_block(report.render(request.all));
    })
}

#[cfg(test)]
mod tests;

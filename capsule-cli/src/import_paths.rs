//! Look at the paths of `capsule import` before anything else, and say of each that is wrong what it
//! was taken as (SSoT: reference/cli § In a script).

use std::fmt::Write as _;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use capsule_library::import::{CannotRelocate, check_relocation};
use capsule_library::library::holds_no_library;
use eyre::Result;
use serde::Serialize;

use crate::failure::{Failure, Kind, usage};

/// What a path was given as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum GivenAs {
    /// A folder or file to import.
    Source,
    /// The library.
    Library,
}

/// What is wrong with a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Problem {
    /// There is nothing at it.
    NotFound,
    /// It may not be looked at.
    NoPermission,
    /// It is there and is no library.
    NotALibrary,
    /// `--relocate`: it is the library, contains it or lies in it.
    OverlapsLibrary,
    /// `--relocate`: it is on another file system than the library.
    OtherFilesystem,
    /// It is neither a file nor a folder.
    NotAFile,
    /// It could not be looked at.
    Unreadable,
}

/// A path that is wrong.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct WrongPath {
    /// As it was given.
    path: String,
    /// The same from the root.
    absolute: String,
    given_as: GivenAs,
    problem: Problem,
    /// Why, in words.
    reason: String,
}

/// What `--json` has under `details`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Details {
    paths: Vec<WrongPath>,
    /// Every folder and file that was given to import.
    sources: Vec<String>,
    /// The library that was given, if the command takes one.
    #[serde(skip_serializing_if = "Option::is_none")]
    library: Option<String>,
    /// What to do next.
    next_step: String,
}

fn text(path: &Path) -> String {
    path.display().to_string()
}

fn quoted(path: &Path) -> String {
    format!("\"{}\"", path.display())
}

impl WrongPath {
    fn new(path: &Path, given_as: GivenAs, problem: Problem, reason: String) -> Self {
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        Self {
            path: text(path),
            absolute: text(&absolute),
            given_as,
            problem,
            reason,
        }
    }

    /// `path`, if nothing can be looked at there, or nothing that can be imported. What only a failing disk or share says is left to the
    /// scan, which tries again.
    fn missing(path: &Path, given_as: GivenAs) -> Option<Self> {
        let error = match std::fs::metadata(path) {
            Ok(meta) if given_as == GivenAs::Source && !meta.is_file() && !meta.is_dir() => {
                let reason = "it is neither a file nor a folder".to_owned();
                return Some(Self::new(path, given_as, Problem::NotAFile, reason));
            }
            Ok(_) => return None,
            Err(error) => error,
        };
        let (problem, reason) = match error.kind() {
            ErrorKind::NotFound if path.is_symlink() => (
                Problem::NotFound,
                "it is a link that leads nowhere".to_owned(),
            ),
            ErrorKind::NotFound => (
                Problem::NotFound,
                "there is nothing at this path".to_owned(),
            ),
            ErrorKind::NotADirectory => (
                Problem::NotFound,
                "a part of this path before the last is a file, not a folder".to_owned(),
            ),
            ErrorKind::PermissionDenied => (
                Problem::NoPermission,
                "you have no permission to look at it".to_owned(),
            ),
            _ => return None,
        };
        Some(Self::new(path, given_as, problem, reason))
    }

    /// The line a person reads.
    fn line(&self) -> String {
        let taken = match self.given_as {
            GivenAs::Source => "a folder or file to import",
            GivenAs::Library => "the library",
        };
        let mut line = format!("  \"{}\" (taken as {taken}): {}", self.path, self.reason);
        if self.absolute != self.path {
            let _ = write!(line, ". In full it is \"{}\"", self.absolute);
        }
        line
    }
}

/// What is most likely to help with `wrong`.
fn next_step(wrong: &[WrongPath], several: bool) -> String {
    let has = |given_as, problem| {
        wrong
            .iter()
            .any(|path| path.given_as == given_as && path.problem == problem)
    };
    let mut steps = Vec::new();
    if has(GivenAs::Source, Problem::NotFound) {
        steps.push(
            "Check the spelling of what to import, and that its disk is connected.".to_owned(),
        );
        if several {
            steps.push("Leave a path out that is not meant to be imported.".to_owned());
        }
    }
    if has(GivenAs::Source, Problem::NotAFile) {
        steps.push("Name a file, or the folder with the photos.".to_owned());
    }
    if has(GivenAs::Source, Problem::NoPermission) || has(GivenAs::Library, Problem::NoPermission) {
        steps.push("Give yourself permission to read the folders on the way to it.".to_owned());
    }
    let library = wrong.iter().find(|path| path.given_as == GivenAs::Library);
    if let Some(library) = library.filter(|path| path.problem != Problem::NoPermission) {
        steps.push(format!(
            "Check --library, or make a new library with `capsule library init {} --name NAME`.",
            capsule_app::import_report::foreign_export::quoted(Path::new(&library.path))
        ));
    }
    if has(GivenAs::Source, Problem::OverlapsLibrary) {
        steps.push("Choose folders to import and a library that are apart.".to_owned());
    }
    if has(GivenAs::Source, Problem::OtherFilesystem) {
        steps.push(
            "Import without --relocate, which copies the files, or use a library on the file system \
             of what is to be imported."
                .to_owned(),
        );
    }
    steps.join(" ")
}

/// Refuse an import of `sources` into `library` if a path of them is wrong, with each that is.
/// `relocates` asks for what `--relocate` needs too.
///
/// # Errors
///
/// A [`Failure`] of the kind [`Kind::Usage`], before anything was opened, asked for or written.
pub(crate) fn check(sources: &[PathBuf], library: &Path, relocates: bool) -> Result<()> {
    let missing = sources
        .iter()
        .filter_map(|source| WrongPath::missing(source, GivenAs::Source));
    let mut wrong: Vec<WrongPath> = missing.collect();
    if let Some(missing) = WrongPath::missing(library, GivenAs::Library) {
        wrong.push(missing);
    } else if holds_no_library(library) {
        let reason = "there is no Capsule library in it".to_owned();
        wrong.push(WrongPath::new(
            library,
            GivenAs::Library,
            Problem::NotALibrary,
            reason,
        ));
    }
    if wrong.is_empty() && relocates {
        for source in sources {
            if let Err(refused) = check_relocation(std::slice::from_ref(source), library) {
                wrong.push(not_relocatable(source, library, refused)?);
            }
        }
    }
    if wrong.is_empty() {
        return Ok(());
    }
    Err(refusal(wrong, sources, Some(library)).into())
}

/// Refuse to look at `sources`, for `capsule inspect`, if one of them is wrong, with each that is.
///
/// # Errors
///
/// A [`Failure`] of the kind [`Kind::Usage`], before any file was looked at.
pub(crate) fn check_sources(sources: &[PathBuf]) -> Result<()> {
    let wrong = sources
        .iter()
        .filter_map(|source| WrongPath::missing(source, GivenAs::Source));
    let wrong: Vec<WrongPath> = wrong.collect();
    if wrong.is_empty() {
        return Ok(());
    }
    Err(refusal(wrong, sources, None).into())
}

/// What is wrong with `source`, of which `refused` says why nothing of it can be relocated.
///
/// # Errors
///
/// It is not the path that is wrong.
fn not_relocatable(source: &Path, library: &Path, refused: CannotRelocate) -> Result<WrongPath> {
    let (problem, reason) = match refused {
        CannotRelocate::Library(_) => (
            Problem::OverlapsLibrary,
            format!(
                "--relocate cannot take it, because it is the library {}, contains it or lies in it",
                quoted(library)
            ),
        ),
        CannotRelocate::OtherFilesystem { .. } => (
            Problem::OtherFilesystem,
            format!(
                "--relocate cannot take it, because it is on another file system or mount than the \
                 library {}, and a file can only be moved in place within one",
                quoted(library)
            ),
        ),
        CannotRelocate::Io { path, error } if path.starts_with(library) => {
            let reason = format!("{} could not be looked at: {error}", quoted(&path));
            let (as_library, problem) = (GivenAs::Library, Problem::Unreadable);
            return Ok(WrongPath::new(library, as_library, problem, reason));
        }
        CannotRelocate::Io { path, error } => (
            Problem::Unreadable,
            format!("{} could not be looked at: {error}", quoted(&path)),
        ),
        other @ (CannotRelocate::Unsupported
        | CannotRelocate::NoSafeRename
        | CannotRelocate::Exporter
        | CannotRelocate::Archive(_)
        | CannotRelocate::Streaming) => return Err(usage(format!("--relocate: {other}."))),
    };
    Ok(WrongPath::new(source, GivenAs::Source, problem, reason))
}

fn refusal(mut wrong: Vec<WrongPath>, sources: &[PathBuf], library: Option<&Path>) -> Failure {
    // A library that cannot be looked at is found once for each source.
    wrong.dedup();
    let several = sources.len() > 1;
    let next_step = next_step(&wrong, several);
    let done = if library.is_some() {
        "imported"
    } else {
        "looked at"
    };
    let mut said = vec![match wrong.len() {
        1 => format!("Nothing was {done}, because a path is wrong:"),
        count => format!("Nothing was {done}, because {count} paths are wrong:"),
    }];
    said.extend(wrong.iter().map(WrongPath::line));
    if several {
        let given: Vec<String> = sources.iter().map(|path| quoted(path)).collect();
        said.push(format!(
            "You gave {} paths to import: {}.",
            given.len(),
            given.join(", ")
        ));
    }
    if !next_step.is_empty() {
        said.push(next_step.clone());
    }
    let details = Details {
        paths: wrong,
        sources: sources.iter().map(|path| text(path)).collect(),
        library: library.map(text),
        next_step,
    };
    Failure::new(Kind::Usage, said.join("\n")).with_details(&details)
}

#[cfg(test)]
mod tests;

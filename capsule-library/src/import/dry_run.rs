//! What executing a plan would do to each file, without doing it (SSoT: import/pipeline § Plan &
//! Confirm).

use std::path::{Path, PathBuf};

use capsule_core::import::scan::ImportCandidate;

use crate::import::enrichment::SourceMetadataIndex;
use crate::import::executor::RunCopies;
use crate::import::planner::{Holder, ImportActionPlan, ImportDecision};
use crate::import::progress::ImportOutcome;
use crate::import::relocate::{CannotRelocate, LeftInPlace, Volume, volume_for};
use crate::import::roots::{SourceGone, unless_gone};
use crate::lifecycle::outlook;

/// What would become of one source file.
#[derive(Debug, Clone)]
pub enum FileForecast {
    /// It would be imported.
    Import {
        /// Its size.
        bytes: u64,
        /// Whether the file or the exporter's record says when it was taken. One without gets the
        /// time of the import.
        dated: bool,
        /// Whether it is in a format this build has no codec for, so that its previews wait for a
        /// later one. Found from the start of the file: a damaged file, or a variant of a format
        /// this build does not decode, only shows when the import decodes it.
        previews_deferred: bool,
    },
    /// It would be reported as this without being imported.
    Skip(ImportOutcome),
}

/// Why it could not be foretold what a relocating import would do.
#[derive(Debug, thiserror::Error)]
pub enum ForesightError {
    /// The source is no longer there.
    #[error(transparent)]
    Gone(#[from] SourceGone),
    /// The import would be refused, because it is to relocate and cannot.
    #[error(transparent)]
    Relocation(#[from] CannotRelocate),
}

/// Why the file at `path` of `candidate` would not be relocated, if so. One that cannot be looked at
/// is told of as unreadable elsewhere.
fn stays(volume: &Volume, candidate: &ImportCandidate, path: &Path) -> Option<LeftInPlace> {
    let with_primary = || volume.leaves(candidate.primary_path());
    volume
        .leaves(path)
        .or_else(|| with_primary().map(|_| LeftInPlace::WithPrimary))
}

/// What [`execute_with_source_metadata`](crate::import::execute_with_source_metadata) would do to
/// each file of `plan`, which [`plan_by_reading`](crate::import::plan_by_reading) made, if no file
/// changes and none fails to be written. It writes nothing. Each
/// file to be imported is opened and its start and its EXIF are read, and no pixel is decoded.
///
/// # Errors
///
/// [`SourceGone`], when a file could not be read and its source is no longer there.
pub fn foresee(
    plan: &ImportActionPlan,
    source: &SourceMetadataIndex,
) -> Result<Vec<(PathBuf, FileForecast)>, SourceGone> {
    forecast(plan, source, None)
}

/// [`foresee`] for an import that relocates into the library at `root`, over a plan that
/// [`plan_relocation`](crate::import::plan_relocation) made. It says of each file that the import
/// would leave where it is that it stays, and why.
///
/// # Errors
///
/// [`ForesightError`].
pub fn foresee_relocation(
    plan: &ImportActionPlan,
    source: &SourceMetadataIndex,
    root: &Path,
) -> Result<Vec<(PathBuf, FileForecast)>, ForesightError> {
    let volume = volume_for(plan, source, root)?;
    Ok(forecast(plan, source, Some(&volume))?)
}

#[tracing::instrument(skip_all, fields(candidates = plan.actions.len(), notes = plan.notes.len()))]
fn forecast(
    plan: &ImportActionPlan,
    source: &SourceMetadataIndex,
    volume: Option<&Volume>,
) -> Result<Vec<(PathBuf, FileForecast)>, SourceGone> {
    let mut decisions = plan.actions.iter().map(|(_, decision)| decision);
    debug_assert!(
        decisions.all(|d| !matches!(d, ImportDecision::Undecided)),
        "only a plan that read the files foretells"
    );
    // Copies share their records, unless each of them is imported.
    let is_copy = |by: &Holder| matches!(by, Holder::EarlierFile { .. });
    let held = || plan.actions.iter().flat_map(|(_, d)| d.held());
    let mut copies = RunCopies::new(plan, source, held().any(|h| is_copy(&h.by)));
    for member in held() {
        if let Holder::EarlierFile { path, hash } = &member.by {
            copies.learn(path, *hash);
            copies.learn(&member.path, *hash);
        }
    }
    let mut files: Vec<(PathBuf, FileForecast)> = plan
        .notes
        .iter()
        .map(|(path, note)| (path.clone(), FileForecast::Skip(note.into())))
        .collect();
    for (candidate, decision) in &plan.actions {
        let settled = decision.settled_outcomes(candidate).into_iter();
        files.extend(settled.map(|(path, outcome)| {
            let unread = matches!(outcome, ImportOutcome::CorruptUnreadable(_));
            let left = volume.filter(|_| unread);
            let left = left.and_then(|volume| stays(volume, candidate, &path));
            let outcome = left.map_or(outcome, ImportOutcome::LeftInPlace);
            (path, FileForecast::Skip(outcome))
        }));
        for held in decision.held() {
            if let Holder::EarlierFile { path: of, .. } = &held.by {
                let outcome = ImportOutcome::CopySkipped { of: of.clone() };
                files.push((held.path.clone(), FileForecast::Skip(outcome)));
            }
        }
        if !decision.imports() {
            continue;
        }
        // The time in the primary file goes for the others of its candidate too.
        let primary = candidate.primary_path();
        let primary_dated = candidate.members.len() > 1
            && copies.embedded_unread()
            && unless_gone(&plan.roots, primary, outlook(primary))?.is_ok_and(|file| file.dated);
        for path in candidate.source_paths.iter().filter(|p| !decision.holds(p)) {
            if let Some(reason) = volume.and_then(|v| stays(v, candidate, path)) {
                let outcome = ImportOutcome::LeftInPlace(reason);
                files.push((path.clone(), FileForecast::Skip(outcome)));
                continue;
            }
            let forecast = match unless_gone(&plan.roots, path, outlook(path))? {
                // It opens, but the plan could not read it to its end.
                Ok(_) if plan.seen(path).hash.is_none() => FileForecast::Skip(
                    ImportOutcome::CorruptUnreadable("it could not be read whole".to_owned()),
                ),
                Ok(file) => FileForecast::Import {
                    bytes: file.bytes,
                    dated: file.dated
                        || primary_dated
                        || copies
                            .folded(path)
                            .is_some_and(|record| record.taken_time.is_some()),
                    previews_deferred: file.previews_deferred,
                },
                Err(error) => {
                    FileForecast::Skip(ImportOutcome::CorruptUnreadable(error.to_string()))
                }
            };
            files.push((path.clone(), forecast));
        }
    }
    tracing::info!(files = files.len(), "import: foretold, and nothing written");
    Ok(files)
}

#[cfg(test)]
mod tests;

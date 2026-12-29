//! What executing a plan would do to each file, without doing it (SSoT: import/pipeline § Plan &
//! Confirm).

use std::path::PathBuf;

use crate::import::enrichment::SourceMetadataIndex;
use crate::import::executor::RunCopies;
use crate::import::planner::{Holder, ImportActionPlan};
use crate::import::progress::ImportOutcome;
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

/// What [`execute_with_source_metadata`](crate::import::execute_with_source_metadata) would do to
/// each file of `plan`, if no file changes and none fails to be written. It writes nothing. Each
/// file to be imported is opened and its start and its EXIF are read, and no pixel is decoded.
///
/// # Errors
///
/// [`SourceGone`], when a file could not be read and its source is no longer there.
#[tracing::instrument(skip_all, fields(candidates = plan.actions.len(), notes = plan.notes.len()))]
pub fn foresee(
    plan: &ImportActionPlan,
    source: &SourceMetadataIndex,
) -> Result<Vec<(PathBuf, FileForecast)>, SourceGone> {
    let copies = RunCopies::new(plan, source);
    let mut files: Vec<(PathBuf, FileForecast)> = plan
        .notes
        .iter()
        .map(|(path, note)| (path.clone(), FileForecast::Skip(note.into())))
        .collect();
    for (candidate, decision) in &plan.actions {
        let settled = decision.settled_outcomes(candidate).into_iter();
        files.extend(settled.map(|(path, outcome)| (path, FileForecast::Skip(outcome))));
        for held in decision.held() {
            if let Holder::EarlierFile { path: of, .. } = &held.by {
                let outcome = ImportOutcome::CopySkipped { of: of.clone() };
                files.push((held.path.clone(), FileForecast::Skip(outcome)));
            }
        }
        if !decision.imports() {
            continue;
        }
        for path in candidate.source_paths.iter().filter(|p| !decision.holds(p)) {
            let forecast = match unless_gone(&plan.roots, path, outlook(path))? {
                // It opens, but the plan could not read it to its end.
                Ok(_) if plan.seen(path).hash.is_none() => FileForecast::Skip(
                    ImportOutcome::CorruptUnreadable("it could not be read whole".to_owned()),
                ),
                Ok(file) => FileForecast::Import {
                    bytes: file.bytes,
                    dated: file.dated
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

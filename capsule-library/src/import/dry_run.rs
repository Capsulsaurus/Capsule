//! What executing a plan would do to each file, without doing it (SSoT: import/pipeline § Plan &
//! Confirm).

use std::path::PathBuf;

use capsule_core::sidecar::CaptureSource;

use crate::import::archive::{FileTimes, SourceFile};
use crate::import::enrichment::SourceMetadataIndex;
use crate::import::executor::{RunCopies, file_date};
use crate::import::planner::{Holder, ImportActionPlan, ImportDecision};
use crate::import::progress::ImportOutcome;
use crate::import::roots::{SourceGone, unless_gone};
use crate::lifecycle::{folded_source, outlook};

/// What would become of one source file.
#[derive(Debug, Clone)]
pub enum FileForecast {
    /// It would be imported.
    Import {
        /// Its size.
        bytes: u64,
        /// What its capture time would be taken from. `None` for a file that would be attached to a
        /// photo.
        capture_source: Option<CaptureSource>,
        /// Whether it is in a format this build has no codec for, so that its previews wait for a
        /// later one. Found from the start of the file: a damaged file, or a variant of a format
        /// this build does not decode, only shows when the import decodes it.
        previews_deferred: bool,
    },
    /// It would be reported as this without being imported.
    Skip(ImportOutcome),
}

/// What [`execute_with_source_metadata`](crate::import::execute_with_source_metadata) would do to
/// each file of `plan`, which [`plan_by_reading`](crate::import::plan_by_reading) made, if no file
/// changes and none fails to be written. It writes nothing. Each
/// file to be imported is opened and its start, its EXIF and the index of a video are read, and no
/// pixel is decoded.
///
/// # Errors
///
/// [`SourceGone`], when a file could not be read and its source is no longer there.
#[tracing::instrument(skip_all, fields(candidates = plan.actions.len(), notes = plan.notes.len()))]
pub fn foresee(
    plan: &ImportActionPlan,
    source: &SourceMetadataIndex,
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
            // Their dates are looked at below, where one is needed.
            copies.learn(path, *hash, FileTimes::default());
            copies.learn(&member.path, *hash, FileTimes::default());
        }
    }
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
        // The time in the primary file goes for the others of its candidate too.
        let primary = candidate.primary_path();
        let (primary_dated, primary_container_dated) =
            if candidate.members.len() > 1 && copies.embedded_unread() {
                unless_gone(&plan.roots, primary, outlook(primary))?
                    .map_or((false, false), |file| (file.dated, file.container_dated))
            } else {
                (false, false)
            };
        for path in candidate.source_paths.iter().filter(|p| !decision.holds(p)) {
            let copy_dated = || -> Result<bool, SourceGone> {
                for copy in copies.copies_of(path) {
                    let times = SourceFile::open(copy).map(|file| file.times());
                    let times = unless_gone(&plan.roots, copy, times)?;
                    if times.is_ok_and(|times| file_date(times).is_some()) {
                        return Ok(true);
                    }
                }
                Ok(false)
            };
            let forecast = match unless_gone(&plan.roots, path, outlook(path))? {
                // It opens, but the plan could not read it to its end.
                Ok(_) if plan.seen(path).hash.is_none() => FileForecast::Skip(
                    ImportOutcome::CorruptUnreadable("it could not be read whole".to_owned()),
                ),
                Ok(file) => FileForecast::Import {
                    bytes: file.bytes,
                    capture_source: if candidate.photo_of(path).is_some() {
                        None
                    } else {
                        let folded = || {
                            let record = copies.folded(path)?;
                            Some(folded_source(
                                &record.taken_time?,
                                record.taken_time_stand_in,
                            ))
                        };
                        Some(if file.dated || primary_dated {
                            CaptureSource::Embedded
                        } else if let Some(source) = folded().filter(|it| !it.is_stand_in()) {
                            source
                        } else if file.container_dated || primary_container_dated {
                            CaptureSource::Container
                        } else if let Some(stand_in) = folded() {
                            stand_in
                        } else if copies.are_staged() {
                            CaptureSource::ImportClock
                        } else if file_date(file.times).is_some() || copy_dated()? {
                            CaptureSource::Filesystem
                        } else {
                            CaptureSource::ImportClock
                        })
                    },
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

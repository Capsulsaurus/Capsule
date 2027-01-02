//! What executing a plan would do to each file, without doing it (SSoT: import/pipeline § Plan &
//! Confirm).

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use capsule_core::import::scan::ImportCandidate;
use capsule_core::sidecar::CaptureSource;

use crate::import::archive::{FileTimes, SourceFile};
use crate::import::enrichment::SourceMetadataIndex;
use crate::import::executor::{RunCopies, file_date};
use crate::import::inspect::Recognised;
use crate::import::planner::{Holder, ImportActionPlan, ImportDecision};
use crate::import::progress::ImportOutcome;
use crate::import::relocate::{CannotRelocate, LeftInPlace, Volume, volume_for};
use crate::import::roots::{SourceGone, unless_gone};
use crate::lifecycle::ahead::{Limits, ahead};
use crate::lifecycle::{FileOutlook, folded_source, outlook};
use crate::progress::{Amount, Phase, Progress};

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
        /// What it was recognised as. `None` for a file that would be attached to a
        /// photo and is no picture itself.
        recognised: Option<Recognised>,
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
/// changes and none fails to be written. It writes nothing. What the plan did not learn of a file to be
/// imported when it read it is read now, on all cores: the start of a file and the index of a video. No
/// pixel is decoded.
///
/// # Errors
///
/// [`SourceGone`], when a file could not be read and its source is no longer there.
pub fn foresee(
    plan: &ImportActionPlan,
    source: &SourceMetadataIndex,
    progress: &Progress,
) -> Result<Vec<(PathBuf, FileForecast)>, SourceGone> {
    forecast(plan, source, None, progress, Limits::default())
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
    progress: &Progress,
) -> Result<Vec<(PathBuf, FileForecast)>, ForesightError> {
    let volume = volume_for(plan, source, root)?;
    let limits = Limits::default();
    Ok(forecast(plan, source, Some(&volume), progress, limits)?)
}

/// What the import can say of each file to be imported, and of the primary file of its candidate where
/// `with_primary`. What the plan did not learn is read within `limits` and taken in the order of the
/// plan. Each file to be imported is told to `progress` once.
struct Outlooks<'p> {
    plan: &'p ImportActionPlan,
    read: HashMap<&'p Path, io::Result<FileOutlook>>,
}

impl<'p> Outlooks<'p> {
    fn read(
        plan: &'p ImportActionPlan,
        volume: Option<&Volume>,
        with_primary: bool,
        progress: &Progress,
        limits: Limits,
    ) -> Result<Self, SourceGone> {
        let mut met = HashSet::new();
        // With whether it is to be imported.
        let mut wanted: Vec<(&Path, bool)> = Vec::new();
        for (candidate, decision) in plan.actions.iter().filter(|(_, d)| d.imports()) {
            let primary = candidate.primary_path();
            let primary = (with_primary && candidate.members.len() > 1).then_some(primary);
            let files = candidate.source_paths.iter().filter(|path| {
                !decision.holds(path) && volume.is_none_or(|v| stays(v, candidate, path).is_none())
            });
            for path in primary.into_iter().chain(files) {
                if known(plan, path).is_none() && met.insert(path.as_path()) {
                    wanted.push((path, !decision.holds(path)));
                }
            }
        }
        tracing::debug!(
            files = wanted.len(),
            "import: looking at files for their dates"
        );
        let read = ahead(
            &wanted,
            limits,
            |(path, _), allowance| outlook(path, allowance),
            |mut results| {
                let files = wanted.iter().enumerate();
                let taken = files.map(|(job, (path, is_imported))| {
                    progress.at(path);
                    // A job that panicked is done again, with nothing beside it.
                    let found = results.take(job).flatten().unwrap_or_else(|| {
                        outlook(path, &()).expect("a file that need not wait is not given up")
                    });
                    let found = unless_gone(&plan.roots, path, found)?;
                    progress.done(u64::from(*is_imported), 0);
                    Ok((*path, found))
                });
                taken.collect::<Result<_, SourceGone>>()
            },
        )?;
        Ok(Self { plan, read })
    }

    /// Of the file at `path`, or why it could not be read.
    fn of(&self, path: &Path) -> Result<FileOutlook, String> {
        if let Some(known) = known(self.plan, path) {
            return Ok(known);
        }
        // One that could not be relocated a moment ago was not looked at.
        let changed = || "it changed during the dry run".to_owned();
        let read = self.read.get(path).ok_or_else(changed)?;
        read.as_ref().copied().map_err(ToString::to_string)
    }
}

/// What the plan learnt of the file at `path` when it read it.
fn known(plan: &ImportActionPlan, path: &Path) -> Option<FileOutlook> {
    plan.looked.get(path)?.outlook
}

#[tracing::instrument(skip_all, fields(candidates = plan.actions.len(), notes = plan.notes.len()))]
pub(super) fn forecast(
    plan: &ImportActionPlan,
    source: &SourceMetadataIndex,
    volume: Option<&Volume>,
    progress: &Progress,
    limits: Limits,
) -> Result<Vec<(PathBuf, FileForecast)>, SourceGone> {
    let imported = plan
        .actions
        .iter()
        .filter(|(_, decision)| decision.imports());
    let files = |(candidate, decision): &(ImportCandidate, ImportDecision)| {
        let paths = candidate.source_paths.iter();
        paths.filter(|path| !decision.holds(path)).count() as u64
    };
    let total = Amount {
        files: imported.map(files).sum(),
        bytes: 0,
    };
    progress.begin(Phase::Dating, Some(total));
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
    files.extend(plan.unfit.iter().map(|(path, outcome)| {
        let outcome = outcome.clone();
        (path.clone(), FileForecast::Skip(outcome))
    }));
    let with_primary = copies.embedded_unread();
    let outlooks = Outlooks::read(plan, volume, with_primary, progress, limits)?;
    for (candidate, decision) in &plan.actions {
        let settled = decision.settled_outcomes(candidate).into_iter();
        files.extend(settled.map(|(path, outcome)| {
            let unread = matches!(outcome, ImportOutcome::CorruptUnreadable(_));
            let left = volume.filter(|_| unread);
            let left = left.and_then(|volume| stays(volume, candidate, &path));
            let outcome = left.map_or(outcome, ImportOutcome::LeftInPlace);
            let outcome = plan.lost.get(&path).cloned().unwrap_or(outcome);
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
        let (primary_dated, primary_container_dated) =
            if candidate.members.len() > 1 && with_primary {
                let primary = outlooks.of(primary);
                primary.map_or((false, false), |file| (file.dated, file.container_dated))
            } else {
                (false, false)
            };
        for path in candidate.source_paths.iter().filter(|p| !decision.holds(p)) {
            if !outlooks.read.contains_key(path.as_path()) {
                progress.done(1, 0);
            }
            if let Some(reason) = volume.and_then(|v| stays(v, candidate, path)) {
                let outcome = ImportOutcome::LeftInPlace(reason);
                files.push((path.clone(), FileForecast::Skip(outcome)));
                continue;
            }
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
            let forecast = match outlooks.of(path) {
                // It opens, but the plan could not read it to its end.
                Ok(_) if plan.seen(path).hash.is_none() => {
                    let reason = plan.unread.get(path).cloned();
                    let reason = reason.unwrap_or_else(|| "it could not be read whole".to_owned());
                    FileForecast::Skip(ImportOutcome::CorruptUnreadable(reason))
                }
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
                    recognised: (candidate.photo_of(path).is_none()
                        || file.recognised.is_taken_for_media())
                    .then_some(file.recognised),
                },
                Err(error) => FileForecast::Skip(ImportOutcome::CorruptUnreadable(error)),
            };
            files.push((path.clone(), forecast));
        }
    }
    tracing::info!(files = files.len(), "import: foretold, and nothing written");
    Ok(files)
}

#[cfg(test)]
mod tests;

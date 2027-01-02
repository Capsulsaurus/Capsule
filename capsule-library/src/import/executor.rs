//! Phase 4 — execute an import plan onto the **signed lifecycle path**.
//!
//! Each `ImportDecision::Import` candidate is imported through
//! [`Workspace::import_asset_with`](crate::lifecycle::Workspace::import_asset_with): every member
//! becomes a signed [`SidecarV1`](capsule_core::sidecar::SidecarV1) + signed manifest +
//! append-only provenance, self-verified through
//! [`verify_asset`](capsule_core::crypto::verify_asset::verify_asset), and — when the still decodes —
//! with a chromahash `lqip` in the sidecar and signed thumbnail derivatives on disk
//! ([`capsule_core::media`]). A format with no
//! codec in this build still imports, as a signed original with the gap recorded rather than
//! hidden.
//!
//! This retired the legacy unsigned `AssetSidecar` write path from the executor; the production
//! write path itself is now gone — no code writes unsigned sidecars anymore. Only the
//! *read* path survives, for the recovery-first index rebuild
//! ([`rebuild_index`](crate::library::rebuild_index)) that still ingests unsigned `.cbor`
//! sidecars left by pre-signed-path libraries. The pure planner (`import::planner`) is unchanged:
//! it still decides *what* to import; the executor decides *how* to commit it.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use capsule_core::crypto::hash::Hash32;
use capsule_core::domain::{CaptureTime, ImportMode, MemberRole, StackType};
use capsule_core::import::default_album::resolve_default_album;
use capsule_core::import::group::stands_at;
use capsule_core::import::scan::ImportCandidate;
use capsule_core::media::StillFormat;
use capsule_core::metadata::AssetType;
use capsule_core::sidecar::SourceTimes;
use capsule_core::sidecar::sidecar_v1::{CullFlag, StackMembership, StackRole};
use jiff::Timestamp;
use uuid::Uuid;

use crate::db::rows::{AssetStackRow, StackMemberRow};
use crate::decoder::SystemDecoder;
use crate::import::archive::FileTimes;
use crate::import::attributes;
use crate::import::empty::{DamagedFile, Filled, without_unfit};
use crate::import::enrichment::{Embedded, SourceMetadataIndex, sidecar_enrichment};
use crate::import::executor_cancellation::CancellationToken;
use crate::import::folders::Destinations;
use crate::import::held::HeldCheck;
use crate::import::importers::ExtractedMetadata;
use crate::import::planner::{
    Decider, Holder, ImportActionPlan, ImportConfig, ImportDecision, identifies_photo, import_size,
};
use crate::import::progress::{
    ImportExecutionSummary, ImportOutcome, ImportProgressEvent, ImportStop, JoinKind, NotJoined,
};
use crate::import::record::{GroupText, RunRecorder, RunState, SeenSource};
use crate::import::rejoin::{Rejoined, join_apart, recorded_groups, rejoin};
use crate::import::relocate::steps::{Step, reach};
use crate::import::relocate::{CannotRelocate, LeftInPlace, volume_for};
use crate::import::roots::SourceGone;
use crate::import::sources::{NotRead, Order, Reader, Sources, Taken, TakenFile, shares_copies};
use crate::import::staging::{Kept, ReadError};
use crate::import::steady::waits_on;
use crate::import::suspects::RunEnd;
use crate::library::volume::{
    Trouble, elsewhere_full, no_more_files, readable, shows_room, trouble_of,
};
use crate::library::{LibraryGone, available_bytes};
use crate::lifecycle::ahead::{Allowance, Limits, ahead};
use crate::lifecycle::{
    AssetState, LifecycleError, Previews, ReadSource, SidecarEnrichment, SignedImportOptions,
    Watched, Workspace, read_failed, scan_embedded,
};
use crate::progress::{Amount, Phase};

pub(crate) type ExecError = Box<dyn std::error::Error + Send + Sync>;

/// Phase 4 — execute the import plan against `workspace`.
///
/// Every `ImportDecision::Import` candidate is committed through the signed lifecycle path; skip
/// decisions are reported verbatim. Assets are written into the album of their folder, where
/// `config.folders` gives it one, and otherwise into the album resolved from
/// `config.album` through [`resolve_default_album`] — the explicit pick, else the owner's
/// `default_album_id` pointer, else the workspace's derived de facto album — which must already
/// exist in the workspace.
///
/// This is a plain filesystem import: no exporter metadata is attached. A third-party import
/// calls [`execute_with_source_metadata`] instead.
pub fn execute(
    plan: &ImportActionPlan,
    workspace: &mut Workspace,
    config: &ImportConfig,
    on_event: impl Fn(ImportProgressEvent),
    cancel: &CancellationToken,
) -> Result<ImportExecutionSummary, ExecError> {
    execute_with_source_metadata(
        plan,
        workspace,
        config,
        &SourceMetadataIndex::empty(),
        on_event,
        cancel,
    )
}

/// [`execute`], with the folded metadata a third-party [source adapter] extracted attached to
/// each file it covers.
///
/// The adapter resolved the [precedence rule] at extraction; the executor is what makes the
/// result *durable* — each member's record is mapped onto sidecar fields by
/// [`sidecar_enrichment`] and written inside the signed sidecar at import, rather than being
/// discarded once the plan was built. A file the index does not cover imports exactly as it
/// does through [`execute`].
///
/// **Catalog batching.** The plan runs in bounded batches (`IMPORT_BATCH_SIZE`, 64 entries),
/// each one catalog transaction with every asset's index write a savepoint inside it. A
/// `CandidateCompleted` event can therefore precede the commit that makes its rows visible
/// to another connection; every batch has committed by the time this returns, which is
/// before any caller can release a Move source.
///
/// [source adapter]: crate::import::SourceAdapter
/// [precedence rule]: https://docs/design/import/pipeline/#third-party-importers
pub fn execute_with_source_metadata(
    plan: &ImportActionPlan,
    workspace: &mut Workspace,
    config: &ImportConfig,
    source: &SourceMetadataIndex,
    on_event: impl Fn(ImportProgressEvent),
    cancel: &CancellationToken,
) -> Result<ImportExecutionSummary, ExecError> {
    execute_batched(
        plan,
        workspace,
        config,
        source,
        on_event,
        cancel,
        IMPORT_BATCH_SIZE,
        Limits::default(),
        &mut (),
    )
}

/// What the owner of the workspace does to it while an import runs, between two candidates.
///
/// The library's lock admits one process and the import holds the [`Workspace`], so a client that
/// goes on editing during an import is served here. No candidate is half done and no catalog
/// transaction is open at that point, so what [`serve`](Self::serve) writes is as durable when it
/// returns as it is without an import.
pub trait Interlude {
    /// Whether there is anything to do now. Asked before each candidate, so it must not block.
    fn waiting(&mut self) -> bool;

    /// Do all of it.
    fn serve(&mut self, workspace: &mut Workspace);
}

/// Nothing to do: an import that nobody shares the workspace with.
impl Interlude for () {
    fn waiting(&mut self) -> bool {
        false
    }

    fn serve(&mut self, _: &mut Workspace) {}
}

/// [`execute_with_source_metadata`], letting `interlude` use the workspace between candidates.
///
/// # Errors
///
/// As [`execute_with_source_metadata`].
pub fn execute_beside(
    plan: &ImportActionPlan,
    workspace: &mut Workspace,
    config: &ImportConfig,
    source: &SourceMetadataIndex,
    on_event: impl Fn(ImportProgressEvent),
    cancel: &CancellationToken,
    interlude: &mut dyn Interlude,
) -> Result<ImportExecutionSummary, ExecError> {
    execute_batched(
        plan,
        workspace,
        config,
        source,
        on_event,
        cancel,
        IMPORT_BATCH_SIZE,
        Limits::default(),
        interlude,
    )
}

/// [`execute_beside`] with the catalog batch size as a parameter, so tests can
/// cross a batch boundary without importing [`IMPORT_BATCH_SIZE`] files.
///
/// A run that the library's volume did not let begin ends with a summary that says so, as one that is
/// stopped by it later does.
#[expect(
    clippy::too_many_arguments,
    reason = "the arguments of the public entry points, and what only tests choose"
)]
pub(crate) fn execute_batched(
    plan: &ImportActionPlan,
    workspace: &mut Workspace,
    config: &ImportConfig,
    source: &SourceMetadataIndex,
    on_event: impl Fn(ImportProgressEvent),
    cancel: &CancellationToken,
    batch_size: usize,
    limits: Limits,
    interlude: &mut dyn Interlude,
) -> Result<ImportExecutionSummary, ExecError> {
    let run = run_batches(
        plan, workspace, config, source, &on_event, cancel, batch_size, limits, interlude,
    );
    run.or_else(|error| {
        let is_told = error.is::<CannotRelocate>()
            || error.is::<NotEnoughSpace>()
            || error.is::<SourceGone>();
        if is_told {
            return Err(error);
        }
        let message = error.to_string();
        let Some(found) = volume_trouble(workspace.root(), &message, 0) else {
            return Err(match elsewhere_full(workspace.root(), &message, 0) {
                Some(told) => told.into(),
                None => error,
            });
        };
        let files = plan.actions.iter().map(|(c, _)| c.source_paths.len());
        let summary = ImportExecutionSummary {
            stopped: Some(found.into()),
            not_reached: files.sum::<usize>() + plan.notes.len() + plan.unfit.len(),
            ..ImportExecutionSummary::default()
        };
        on_event(ImportProgressEvent::ImportCompleted {
            summary: summary.clone(),
        });
        Ok(summary)
    })
}

#[tracing::instrument(
    skip_all,
    fields(
        candidates = plan.actions.len(),
        mode = ?config.import_mode,
        source_metadata = source.len(),
        batch_size,
    )
)]
#[expect(
    clippy::too_many_arguments,
    reason = "the arguments of the public entry points, and what only tests choose"
)]
fn run_batches(
    plan: &ImportActionPlan,
    workspace: &mut Workspace,
    config: &ImportConfig,
    source: &SourceMetadataIndex,
    on_event: impl Fn(ImportProgressEvent),
    cancel: &CancellationToken,
    batch_size: usize,
    limits: Limits,
    interlude: &mut dyn Interlude,
) -> Result<ImportExecutionSummary, ExecError> {
    // The library knows the owner's albums (rules 2 and 3), so bind them here and run the *same* resolution the planner ran — one policy, never two. The plan's
    // recorded `album` is the explainability trail; this is the authoritative destination.
    let resolved = resolve_default_album(&workspace.default_albums(&config.album))
        .map_err(|e| format!("cannot resolve a destination album: {e}"))?;
    tracing::info!(
        album_id = %resolved.album_id,
        rule = resolved.rule.as_str(),
        "import destination resolved"
    );
    let mut destinations = Destinations::new(resolved.album_id, config.folders.as_ref());
    // Refused as a whole before anything is written, whatever the caller looked at before.
    let volume = match config.import_mode {
        ImportMode::Relocate => Some(volume_for(plan, source, workspace.root())?),
        ImportMode::Copy | ImportMode::Move => None,
    };
    let groups = recorded_groups(workspace);
    let (plan, rejoined) = rejoin(plan, workspace, &groups, config.folders.as_ref());
    let plan = plan.as_ref();
    let available = ensure_space(plan, workspace, config)?;
    // What waits in staging must leave most of a small volume to the files that are kept.
    let limits = Limits {
        staging: limits.staging.min(available / 4),
        ..limits
    };

    let total = plan.actions.len() as u64;
    let files = plan.actions.iter().map(|(c, _)| c.source_paths.len());
    let total_files = files.sum::<usize>().saturating_sub(rejoined.len()) as u64;
    let total_bytes = plan.actions.iter().map(|(c, _)| size_in(plan, c)).sum();

    on_event(ImportProgressEvent::ImportStarted {
        total_candidates: total,
        total_files,
        total_bytes,
    });

    let mut record = RunRecorder::start(workspace.root(), config.import_mode)
        .map_err(|e| format!("cannot start the record of this import: {e}"))?;
    let mut stopped: Option<ImportStop> = None;
    crate::import::steady::begin();
    let mut summary = ImportExecutionSummary {
        not_joined: in_catalog_batch(workspace, |workspace| join_apart(workspace, &groups))?,
        run_id: Some(record.run_id()),
        ..ImportExecutionSummary::default()
    };
    drop(groups);
    for (path, note) in &plan.notes {
        let outcome = ImportOutcome::from(note);
        record.skipped(path, plan.seen(path), &outcome);
        on_event(ImportProgressEvent::SourceNoted {
            path: path.clone(),
            outcome: outcome.clone(),
        });
        summary.outcomes.push((path.clone(), outcome));
    }
    for (path, outcome) in record_unfit(&mut record, &plan.unfit, |path| plan.seen(path)) {
        on_event(ImportProgressEvent::SourceNoted {
            path: path.clone(),
            outcome: outcome.clone(),
        });
        summary.outcomes.push((path, outcome));
    }
    let shares = shares_copies(config);
    let progress = &config.progress;
    progress.begin(Phase::Preparing, None);
    let mut copies = RunCopies::new(plan, source, shares);
    let mut decider = Decider::new(config, source)
        .knowing(&rejoined)
        .holding(workspace.settle_index());
    let mut check = HeldCheck::default();
    let mut enriched_candidates = 0u64;
    let batch_size = batch_size.max(1);

    // Every file is copied, hashed, decoded and given its thumbnail ahead of its turn, on all cores.
    // This thread decides and commits them one after the other, in the order of the plan.
    let order = Order::of(plan, shares, limits.staging, cancel).unwrap_or_else(|stop| {
        stopped = Some(stop);
        Order::default()
    });
    let jobs: Vec<(usize, &Path)> = order.jobs.iter().copied().enumerate().collect();
    let reader = Reader::new(workspace, config, volume.as_ref(), plan, &rejoined).dating_by(&order);
    progress.begin(
        Phase::Importing,
        Some(Amount {
            files: total_files,
            bytes: total_bytes,
        }),
    );
    let read = |(job, path): &(usize, &Path), allowance: &dyn Allowance| {
        reader.read_ahead(*job, path, config.previews, allowance)
    };
    ahead(&jobs, limits, read, |results| -> Result<(), ExecError> {
        let mut sources = Sources::new(&reader, &order, &plan.roots, Some(results), limits.staging);
        // The next candidate. A batch ends early when the interlude has something to do.
        let mut next = 0;
        while next < plan.actions.len() && stopped.is_none() {
            if interlude.waiting() {
                tracing::debug!(next, "import: the workspace is lent out between candidates");
                interlude.serve(workspace);
            }
            if cancel.is_cancelled() {
                stopped = Some(ImportStop::Cancelled);
                break;
            }
            let first = next;
            let batch = &plan.actions[first..plan.actions.len().min(first + batch_size)];
            tracing::debug!(
                first_candidate = first,
                candidates = batch.len(),
                "import: catalog batch starting"
            );
            let batch = in_catalog_batch(workspace, |workspace| {
                for (offset, (candidate, _)) in batch.iter().enumerate() {
                    if cancel.is_cancelled() {
                        stopped = Some(ImportStop::Cancelled);
                        return Ok(());
                    }
                    let i = first + offset;
                    if offset > 0 && interlude.waiting() {
                        return Ok(());
                    }

                    let primary_path = candidate.primary_path().clone();
                    progress.at(&primary_path);
                    on_event(ImportProgressEvent::CandidateStarted {
                        index: i as u64,
                        total,
                        primary_path,
                    });

                    let taken = sources.take(i, candidate, &mut copies);
                    let (filled, gone) = filled_of(candidate, taken, &decider, workspace)?;
                    let mut outcomes =
                        record_unfit(&mut record, &filled.unfit, |path| plan.seen(path));
                    if let Some(left) = filled.candidate.as_deref() {
                        let taken = (filled.files, gone);
                        let mut decided =
                            Decided::of(plan, left, taken, &mut decider, &mut check, workspace)?;
                        for (path, _) in &filled.unfit {
                            decided.seen.insert(path.clone(), plan.seen(path));
                        }
                        summary.decided.add(&decided.decision, decided.size);
                        let run = Run {
                            whole: candidate,
                            config,
                            destinations: &mut destinations,
                            copies: &mut copies,
                            record: &mut record,
                            reader: &reader,
                            decider: &mut decider,
                            rejoined: &rejoined,
                            stopped: &mut stopped,
                            not_joined: &mut summary.not_joined,
                        };
                        outcomes.extend(execute_candidate(left, decided, workspace, run)?);
                        // One that turned out to be only copies carried nothing into the library.
                        let imported = outcomes
                            .iter()
                            .any(|(_, o)| matches!(o, ImportOutcome::Imported { .. }));
                        enriched_candidates +=
                            u64::from(imported && copies.folded(left.primary_path()).is_some());
                    }

                    let own = candidate.source_paths.iter();
                    let own = own.filter(|path| rejoined.asset(path).is_none());
                    progress.finished(
                        &candidate.source_paths,
                        own.count() as u64,
                        size_in(plan, candidate),
                    );
                    on_event(ImportProgressEvent::CandidateCompleted {
                        index: i as u64,
                        bytes: size_in(plan, candidate),
                        outcomes: outcomes.clone(),
                    });
                    summary.outcomes.extend(outcomes);
                    next = i + 1;
                    if stopped.is_some() {
                        return Ok(());
                    }
                }
                Ok(())
            });
            if let Err(error) = batch {
                // What was imported is on disk, and the next import or open puts it in the index.
                let found = volume_trouble(workspace.root(), &error.to_string(), 0);
                stopped = Some(found.ok_or(error)?.into());
                break;
            }
        }
        summary.nothing_read = sources.nothing_read();
        Ok(())
    })?;

    summary.decided.lost_before = check.settle(workspace);
    record.end(if stopped.is_none() {
        RunState::Completed
    } else {
        RunState::Stopped
    });
    crate::import::archive::forget();
    if stopped.is_some() {
        let files: usize = plan.actions.iter().map(|(c, _)| c.source_paths.len()).sum();
        let files = files - rejoined.len();
        summary.not_reached =
            (files + plan.notes.len() + plan.unfit.len()).saturating_sub(summary.outcomes.len());
        summary.stopped = stopped;
    }
    let ends = summary.outcomes.iter();
    let ends = ends.filter_map(|(path, outcome)| Some((path.as_path(), run_end(outcome)?)));
    summary.damaged = reader.damaged(workspace, &ends.collect());
    let became = summary.outcomes.iter().filter_map(|(path, outcome)| {
        let became = match outcome {
            ImportOutcome::Imported { asset_id, .. } => (*asset_id, true),
            ImportOutcome::DuplicateSkipped { existing_uuid } => {
                (existing_uuid.parse().ok()?, false)
            }
            ImportOutcome::OriginalPutBack { asset_id } => (*asset_id, false),
            _ => return None,
        };
        Some((path.as_path(), became))
    });
    let apart = in_other_albums(workspace, plan, &copies, &rejoined, &became.collect());
    summary.not_joined.extend(apart);
    let imported = summary.outcomes.iter();
    let imported = imported.filter(|(_, it)| matches!(it, ImportOutcome::Imported { .. }));
    (summary.not_checked, summary.not_checked_files) =
        reader.not_checked(imported.map(|(path, _)| path.as_path()));
    on_event(ImportProgressEvent::ImportCompleted {
        summary: summary.clone(),
    });

    tracing::info!(
        stopped = ?summary.stopped,
        not_reached = summary.not_reached,
        imported = summary.imported_count(),
        duplicates = summary.duplicate_count(),
        errors = summary.error_count(),
        in_trash = summary.in_trash_count(),
        put_back = summary.put_back_count(),
        lost_before = summary.decided.lost_before,
        empty = summary.empty_count(),
        damaged = summary.damaged_count(),
        not_checked = summary.not_checked.values().sum::<usize>(),
        not_joined = summary.not_joined.len(),
        sidecars_without_pair = summary.sidecar_without_pair_count(),
        // Imported, but with no thumbnail/preview: the first is the expected no-codec gap,
        // the second a genuine decode failure of a format we do support.
        derivatives_deferred = summary.deferred_derivative_count(),
        derivatives_decode_failed = summary.decode_failed_count(),
        // How much of this run carried third-party exporter metadata into the signed sidecars; zero
        // for a plain filesystem import.
        enriched_candidates,
        "import: execution complete"
    );
    Ok(summary)
}

/// What a run that relocates leaves free on the library's volume. The originals take no room, but the
/// index and the records do, and a file system that is full to the brim fails in ways of its own.
pub(crate) const RELOCATION_FLOOR: u64 = 256 * 1024 * 1024;

/// What the records and the thumbnail of one file may take: some 40 kB of signed records and 20 kB
/// of thumbnail. A preview comes on top ([`preview_estimate`]). Both count as if they were on the
/// library's volume, where they may not be: that asks for too much room and never for too little.
pub(crate) const RELOCATION_PER_FILE: u64 = 64 * 1024;

/// What a preview of a photo of 9 to 30 megapixels takes on average.
const PREVIEW_ESTIMATE: u64 = 640 * 1024;

/// More than any preview measured took, the largest of which was 1.3 MB.
const PREVIEW_MOST: u64 = 2 << 20;

/// Whether an import makes a preview of the file at `path`, as far as its name says.
fn has_preview(path: &Path, config: &ImportConfig) -> bool {
    let extension = path
        .extension()
        .map(|ext| ext.to_string_lossy().to_lowercase());
    config.previews == Previews::Now
        && extension
            .and_then(|ext| StillFormat::from_extension(&ext))
            .is_some_and(SystemDecoder::reads)
}

/// What the preview of the file at `path` is likely to take. A photo of few pixels has a small one or
/// none, which its own size tells: a preview takes less than an eighth of a camera's JPEG.
fn preview_estimate(path: &Path, len: u64, config: &ImportConfig) -> u64 {
    if has_preview(path, config) {
        (len / 8).min(PREVIEW_ESTIMATE)
    } else {
        0
    }
}

/// The size of the files of `candidate`, as `plan` saw them.
fn size_in(plan: &ImportActionPlan, candidate: &ImportCandidate) -> u64 {
    let stats = candidate.source_paths.iter();
    stats
        .filter_map(|path| Some(plan.seen(path).stat?.len))
        .sum()
}

/// The library's volume does not have room for the files an import would bring in: for all of them,
/// and then nothing was written, or for the next one of a run that stopped there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{}", self.told())]
pub struct NotEnoughSpace {
    /// The size of the files to import, and what their previews are likely to take. Their thumbnails
    /// and records come on top. For files that are moved in place it is the room for what is made
    /// beside them.
    pub needed: u64,
    /// What this user can still write to the volume, as the volume tells it.
    pub available: u64,
    /// The volume refuses new files although it shows room for them, as one without inodes does. To
    /// free the difference does not help then.
    pub no_more_files: bool,
}

impl NotEnoughSpace {
    /// What is wrong with the library's volume that shows room, and what to do.
    #[must_use]
    pub fn refusal(&self) -> Option<String> {
        self.no_more_files.then(|| {
            let what = no_more_files(self.available);
            format!("the library's volume {what}")
        })
    }

    fn told(&self) -> String {
        self.refusal().unwrap_or_else(|| {
            format!(
                "the import needs {} and the library's volume has {} free; free at least {} more, or \
                 import a part of the source",
                readable(self.needed),
                readable(self.available),
                readable(self.needed.saturating_sub(self.available))
            )
        })
    }
}

/// Why an import cannot go on writing to its library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VolumeTrouble {
    Full(NotEnoughSpace),
    Gone(LibraryGone),
}

impl From<VolumeTrouble> for ImportStop {
    fn from(trouble: VolumeTrouble) -> Self {
        match trouble {
            VolumeTrouble::Full(space) => Self::NoSpace(space),
            VolumeTrouble::Gone(gone) => Self::LibraryGone(gone),
        }
    }
}

/// Whether what failed with `message` failed because the volume of the library at `root` is full or
/// gone, so that every file left would fail too. `next` is the size of what was to be written.
pub(crate) fn volume_trouble(root: &Path, message: &str, next: u64) -> Option<VolumeTrouble> {
    Some(match trouble_of(root, message, next)? {
        Trouble::Gone => VolumeTrouble::Gone(LibraryGone(root.to_path_buf())),
        Trouble::Full => VolumeTrouble::Full(shortfall(root, next)),
    })
}

/// What the full volume of the library at `root` lacks for the next `next` bytes.
pub(crate) fn shortfall(root: &Path, next: u64) -> NotEnoughSpace {
    let available = available_bytes(root).unwrap_or(0);
    let needed = if next > available {
        next
    } else {
        // It was a small file that found no room, or a quota or a reserve ended the room before the
        // volume says so.
        let least = RELOCATION_FLOOR.max(available.saturating_add(RELOCATION_PER_FILE));
        next.saturating_add(least)
    };
    let no_more_files = shows_room(root, next);
    tracing::error!(
        needed,
        available,
        no_more_files,
        "import: the library's volume is full"
    );
    NotEnoughSpace {
        needed,
        available,
        no_more_files,
    }
}

/// [`volume_trouble`], for a file that was not imported because of `error`. Not for one that says
/// itself why.
pub(crate) fn trouble_behind(
    error: &LifecycleError,
    root: &Path,
    next: u64,
) -> Option<VolumeTrouble> {
    match error {
        LifecycleError::SourceChanged(_) | LifecycleError::LeftInPlace { .. } => None,
        _ => volume_trouble(root, &error.to_string(), next),
    }
}

/// Refuse a plan whose files do not fit beside what is on the library's volume, before the first is
/// read. Only files that are sure to be new count, since no file was compared yet, each with the
/// likely size of its preview. For the rest the run stops at the first file that does not fit. Returns
/// what is free.
///
/// An original that is relocated needs no room. What is made beside it does, so a stated amount is
/// asked for each file, and the preview.
fn ensure_space(
    plan: &ImportActionPlan,
    workspace: &Workspace,
    config: &ImportConfig,
) -> Result<u64, ExecError> {
    let held = held_sizes(workspace, config);
    let needed = if config.import_mode == ImportMode::Relocate {
        let files = plan.actions.iter().flat_map(|(c, _)| &c.source_paths);
        files.fold(RELOCATION_FLOOR, |sum, path| {
            let len = plan.seen(path).stat.map_or(0, |stat| stat.len);
            sum.saturating_add(RELOCATION_PER_FILE)
                .saturating_add(preview_estimate(path, len, config))
        })
    } else {
        let sure = plan.sure_files(held.as_ref());
        let files = sure.iter().flat_map(|(_, files)| files);
        files.fold(0, |sum: u64, (path, len)| {
            sum.saturating_add(*len)
                .saturating_add(preview_estimate(path, *len, config))
        })
    };
    let available = available_bytes(workspace.root())?;
    tracing::debug!(needed, available, "import: free space looked at");
    if needed > available {
        tracing::error!(needed, available, "import: refused, the files do not fit");
        return Err(NotEnoughSpace {
            needed,
            available,
            no_more_files: false,
        }
        .into());
    }
    Ok(available)
}

/// The sizes of the originals a file may be a copy of. `None` where copies are imported too.
pub(crate) fn held_sizes(workspace: &Workspace, config: &ImportConfig) -> Option<HashSet<u64>> {
    let compares = !config.force_reimport_duplicates;
    compares.then(|| workspace.originals().map(|(_, size)| size).collect())
}

// ── Catalog batching ─────────────────────────────────────────────────────────

/// How many plan entries share one catalog transaction.
///
/// Without batching every imported file cost the catalog its own commits (the asset row, its
/// tags and its original's cache entry), each a WAL append and sync. 64 amortises that to one
/// commit per 64 entries while keeping both costs of a large batch small: the write
/// transaction (and the WAL frames it pins) stays short-lived, and a crash before the commit
/// leaves at most 64 durable bundles without index rows, which the next
/// [`Workspace::open`] re-indexes from their sidecars.
pub(crate) const IMPORT_BATCH_SIZE: usize = 64;

/// Run `body` inside one catalog batch and commit it, **whether or not `body` succeeded**.
///
/// Every asset `body` imports is durable on disk before its index rows are written, and each
/// asset's rows are their own savepoint (so a failed asset rolled back only itself). The
/// rows that did land therefore belong to bundles that exist, and are committed even when
/// `body` ends in an error — rolling them back would leave durable bundles unindexed until the
/// next open. Nothing inside a batch deletes or releases a source: the bulk executor defers
/// every Move release to its caller, which runs only after this commit returned.
fn in_catalog_batch<T>(
    workspace: &mut Workspace,
    body: impl FnOnce(&mut Workspace) -> Result<T, ExecError>,
) -> Result<T, ExecError> {
    workspace.db().begin_batch()?;
    let outcome = body(workspace);
    if let Err(e) = workspace.db().commit_batch() {
        // The bundles are durable; only their rows were lost with the batch, and the next import or
        // `Workspace::open` reconciles them from their sidecars.
        workspace.note_missing_rows();
        tracing::error!(
            error = %e,
            body_failed = outcome.is_err(),
            "import: catalog batch commit failed; its assets are on disk and are re-indexed \
             by the next import or open"
        );
        return Err(e.into());
    }
    outcome
}

// ── Per-member enrichment ────────────────────────────────────────────────────

/// The signed-sidecar enrichment for one member path, with the fold decision logged.
///
/// The single place a [`SourceMetadataIndex`] is turned into a [`SidecarEnrichment`], shared by
/// this executor and the [streaming window](crate::import::streaming) so a *streamed*
/// third-party import writes exactly what a bulk one does. A path the index does not cover, or a record that folds to nothing, yields
/// [`None`] — the untouched write path.
///
/// `primary` is what the primary file of the candidate says of itself, where that goes before the
/// record of `path`, another file of it.
pub(crate) fn member_enrichment(
    copies: &RunCopies<'_>,
    path: &Path,
    primary: Option<&Embedded>,
) -> Option<SidecarEnrichment> {
    copies.folded(path).and_then(|mut folded| {
        if let Some(primary) = primary {
            primary.precede(&mut folded);
        }
        // The fold decision itself, per member, so a surprising capture time or location in
        // a sidecar can be traced back to the side it came from. User content (the
        // description text, the album titles) stays out: sizes and counts are enough.
        tracing::debug!(
            path = %path.display(),
            taken_time = ?folded.taken_time,
            taken_time_source = ?folded.taken_time_source,
            gps_source = ?folded.gps_source,
            description_bytes = folded.description.as_ref().map_or(0, String::len),
            favorite = folded.favorite,
            rating = ?folded.rating,
            albums = folded.albums.len(),
            labels = folded.labels.len(),
            regions = folded.regions.len(),
            "import: exporter metadata folded for member"
        );
        sidecar_enrichment(&folded)
    })
}

/// What a file with these `times` is dated by, where nothing better does.
pub(crate) fn file_date(times: FileTimes) -> Option<CaptureTime> {
    SourceTimes::new(times.modified, times.created, Timestamp::now())?.earliest()
}

/// What identical files of a run share: the asset one of them became, the exporter's records, and the
/// earliest date.
///
/// An export holds a photo once for each album it is in, and only the copy in an album's folder
/// says so. One copy is imported, so it takes what the records of the others add. The bytes of a
/// metadata sidecar do not say which photo it is of, so its record is its own.
pub(crate) struct RunCopies<'a> {
    /// The asset each file became, or the copy imported in its place did.
    assets: HashMap<PathBuf, Uuid>,
    source: &'a SourceMetadataIndex,
    /// The files that share with their copies, with their places in the plan.
    places: HashMap<&'a Path, usize>,
    hashes: HashMap<&'a Path, Hash32>,
    /// What each file was dated when it was read.
    times: HashMap<&'a Path, FileTimes>,
    /// The files with each hash.
    alike: HashMap<Hash32, Vec<&'a Path>>,
}

impl<'a> RunCopies<'a> {
    /// The files of `plan`, none of them read. With `shares`, copies share their records and
    /// dates.
    pub(crate) fn new(
        plan: &'a ImportActionPlan,
        source: &'a SourceMetadataIndex,
        shares: bool,
    ) -> Self {
        let members = plan.actions.iter().flat_map(|(c, _)| &c.members);
        let photos = members.filter(|(_, role)| shares && *role != MemberRole::Sidecar);
        Self {
            assets: HashMap::new(),
            source,
            places: photos.zip(0..).map(|((p, _), at)| (&**p, at)).collect(),
            hashes: HashMap::new(),
            times: HashMap::new(),
            alike: HashMap::new(),
        }
    }

    /// Note that the file at `path` has the bytes of `hash` and was dated `times`.
    pub(crate) fn learn(&mut self, path: &'a Path, hash: Hash32, times: FileTimes) {
        // Empty files are not one photo.
        if self.places.contains_key(path)
            && identifies_photo(MemberRole::Primary, &hash)
            && self.hashes.insert(path, hash).is_none()
        {
            let alike = self.alike.entry(hash).or_default();
            alike.push(path);
            self.times.insert(path, times);
            alike.sort_by_key(|path| self.places[path]);
        }
    }

    /// Note that this run imported the member `path` of a candidate as `asset`. A copy imported in
    /// place of an earlier file stands for that file from here on.
    pub(crate) fn imported(&mut self, decision: &ImportDecision, path: &Path, asset: Uuid) {
        let first = match decision.holder(path) {
            Some(Holder::EarlierFile { path: first, .. }) => first,
            _ => path,
        };
        self.assets.insert(first.to_owned(), asset);
    }

    /// The asset the file `first` became in this run, if its original has the bytes of `hash`.
    fn asset_of(&self, workspace: &Workspace, first: &Path, hash: &Hash32) -> Option<Uuid> {
        let id = *self.assets.get(first)?;
        (workspace.asset(&id)?.sidecar.hash == *hash).then_some(id)
    }

    /// Whether the time and place in the primary file of a candidate go before the records of its
    /// other files.
    pub(crate) fn embedded_unread(&self) -> bool {
        self.source.embedded_unread()
    }

    /// Whether the files of the run are copies its source adapter made.
    pub(crate) fn are_staged(&self) -> bool {
        self.source.staged_copies()
    }

    /// The record of `path`, filled in from those of its copies ([`ExtractedMetadata::fill_from`]).
    pub(crate) fn folded(&self, path: &Path) -> Option<ExtractedMetadata> {
        let mut folded = self.source.get(path).cloned();
        for record in self
            .copies_of(path)
            .filter_map(|copy| self.source.get(copy))
        {
            let Some(own) = &mut folded else {
                folded = Some(record.clone());
                continue;
            };
            own.fill_from(record);
        }
        folded
    }

    /// The bytes of the file at `path`, if it was read and is no sidecar.
    fn hash_of(&self, path: &Path) -> Option<Hash32> {
        self.hashes.get(path).copied()
    }

    /// The files with the bytes of `path`, itself left out.
    pub(crate) fn copies_of(&self, path: &Path) -> impl Iterator<Item = &'a Path> {
        let copies = self.hashes.get(path).and_then(|hash| self.alike.get(hash));
        copies
            .into_iter()
            .flatten()
            .copied()
            .filter(move |copy| *copy != path)
    }

    /// The dates of the file at `path`, whose own are `own`, or those of the copy of it that is dated
    /// earliest. A copy made without its dates only has later ones.
    fn earliest_times(&self, path: &Path, own: FileTimes) -> FileTimes {
        let dated = |times| file_date(times).map(|time| time.order());
        let mut best = (dated(own), own);
        for copy in self.copies_of(path) {
            let times = self.times[copy];
            let order = dated(times);
            if order.is_some() && (best.0.is_none() || order < best.0) {
                tracing::debug!(path = %path.display(), copy = %copy.display(), ?times, "import: a copy is dated earlier");
                best = (order, times);
            }
        }
        best.1
    }

    /// Give `source`, the file at `path`, the dates of its earliest copy, where the date of the file
    /// is all there is to date it by.
    pub(crate) fn date(
        &self,
        path: &Path,
        source: &mut ReadSource,
        enrichment: Option<&SidecarEnrichment>,
    ) {
        let recorded = enrichment.is_some_and(|e| e.capture_time.is_some());
        let says = source.says_when_taken() || source.container_time().is_some();
        if !recorded && !self.are_staged() && !says {
            source.times = self.earliest_times(path, source.times);
        }
    }
}

/// `candidate` without its empty and damaged files, with what was read of the others ([`Sources::take`]).
pub(crate) fn filled_of<'c>(
    candidate: &'c ImportCandidate,
    (taken, gone): (Vec<TakenFile>, Option<ImportStop>),
    decider: &Decider<'_>,
    workspace: &Workspace,
) -> rusqlite::Result<(Filled<'c, TakenFile>, Option<ImportStop>)> {
    if gone.is_some() {
        // The next run takes all of it.
        let filled = Filled {
            candidate: Some(Cow::Borrowed(candidate)),
            files: taken,
            unfit: Vec::new(),
        };
        return Ok((filled, gone));
    }
    let mut held = HashSet::new();
    for seen in taken.iter().flatten().map(Taken::seen) {
        if let Some(hash) = seen.hash.filter(|_| seen.damage.is_some())
            && decider.is_held(hash, workspace.db())?
        {
            held.insert(hash);
        }
    }
    let seen = |taken: &TakenFile| {
        let seen = taken.as_ref().ok()?.seen();
        let damage = seen
            .damage
            .filter(|_| seen.hash.is_none_or(|hash| !held.contains(&hash)));
        Some(SeenSource { damage, ..seen })
    };
    let filled = without_unfit(candidate, taken, seen, |path| decider.is_rejoined(path));
    Ok((filled, gone))
}

/// What `outcome` says of its file for the search of whole copies.
fn run_end(outcome: &ImportOutcome) -> Option<RunEnd> {
    match outcome {
        ImportOutcome::Damaged(DamagedFile::Itself(_)) => Some(RunEnd::Damaged),
        ImportOutcome::Imported { asset_id, .. } | ImportOutcome::OriginalPutBack { asset_id } => {
            Some(RunEnd::In(*asset_id))
        }
        ImportOutcome::DuplicateSkipped { existing_uuid } => {
            existing_uuid.parse().ok().map(RunEnd::In)
        }
        _ => None,
    }
}

/// Record that the `unfit` files are not imported, and tell it.
pub(crate) fn record_unfit(
    record: &mut RunRecorder,
    unfit: &[(PathBuf, ImportOutcome)],
    seen: impl Fn(&Path) -> SeenSource,
) -> Vec<(PathBuf, ImportOutcome)> {
    for (path, outcome) in unfit {
        record.skipped(path, seen(path), outcome);
    }
    unfit.to_vec()
}

// ── Per-candidate execution ──────────────────────────────────────────────────

/// A candidate whose files were read, with what is to become of it. Shared with the
/// [streaming executor](crate::import::streaming).
pub(crate) struct Decided {
    pub(crate) decision: ImportDecision,
    /// How many bytes the decision imports.
    pub(crate) size: u64,
    /// The members that were read, by path.
    taken: HashMap<PathBuf, Taken>,
    /// What each member was when it was read.
    seen: HashMap<PathBuf, SeenSource>,
    /// The members that could not be read, and why.
    unread: HashMap<PathBuf, ReadError>,
    /// The members an earlier run relocated. No outcome is told of them again.
    rejoined: HashSet<PathBuf>,
    /// What became of the members whose photo the library knows and had lost, or has in its trash.
    lost: HashMap<PathBuf, ImportOutcome>,
    /// Why the run ends here, where a disk turned out to be gone. Nothing of the candidate is to be
    /// imported then.
    pub(crate) gone: Option<ImportStop>,
}

impl Decided {
    /// Decide `candidate`, of whose members `taken` came, in their order ([`Sources::take`]). The
    /// original of a photo that the library lost is put back from its copy here.
    pub(crate) fn of(
        plan: &ImportActionPlan,
        candidate: &ImportCandidate,
        (taken, mut gone): (Vec<TakenFile>, Option<ImportStop>),
        decider: &mut Decider<'_>,
        check: &mut HeldCheck,
        workspace: &Workspace,
    ) -> Result<Self, rusqlite::Error> {
        let mut read = HashMap::new();
        let mut seen = HashMap::new();
        let mut unread = HashMap::new();
        let mut hashes = Vec::new();
        for ((path, _), taken) in candidate.members.iter().zip(taken) {
            let saw = taken.as_ref().map(Taken::seen);
            let hash = saw.as_ref().map_err(ToString::to_string);
            hashes.push(hash.and_then(|s| s.hash.ok_or_else(|| "it has no hash".to_owned())));
            seen.insert(path.clone(), saw.unwrap_or_else(|_| plan.seen(path)));
            match taken {
                Ok(taken) => {
                    read.insert(path.clone(), taken);
                }
                Err(error) => {
                    unread.insert(path.clone(), error);
                }
            }
        }
        // One whose source went away is not decided: the next run takes all of it.
        let decision = if gone.is_some() {
            ImportDecision::Undecided
        } else {
            decider.decide(candidate, &hashes, workspace.db())?
        };
        let hash = |path: &Path| seen.get(path).and_then(|seen: &SeenSource| seen.hash);
        let is_rejoined = |path: &Path| decider.is_rejoined(path);
        let (decision, members) = check.look(workspace, candidate, decision, hash, is_rejoined)?;
        let mut lost = HashMap::new();
        for member in members {
            let outcome = member.put_back(workspace);
            // Where the library itself is gone, every original seems to be.
            if let ImportOutcome::OriginalLost { why, .. } = &outcome
                && let Some(trouble) = volume_trouble(workspace.root(), why, 0)
            {
                gone = Some(trouble.into());
                break;
            }
            lost.insert(member.path, outcome);
        }
        Ok(Self {
            size: import_size(candidate, &decision, &seen),
            decision,
            taken: read,
            seen,
            unread,
            rejoined: candidate
                .members
                .iter()
                .filter(|(path, _)| decider.is_rejoined(path))
                .map(|(path, _)| path.clone())
                .collect(),
            lost,
            gone,
        })
    }

    /// What is known without importing anything: what the decision settles, or, where the source is
    /// gone, the files that could not be read for it.
    pub(crate) fn settled(
        &self,
        candidate: &ImportCandidate,
        record: &mut RunRecorder,
    ) -> Vec<(PathBuf, ImportOutcome)> {
        let mut settled = self.decision.settled_outcomes(candidate);
        if self.gone.is_some() {
            settled = Vec::new();
            for (path, _) in &candidate.members {
                if let Some(error) = self.unread.get(path) {
                    let outcome = ImportOutcome::CorruptUnreadable(error.to_string());
                    settled.push((path.clone(), outcome));
                }
            }
        }
        settled.retain(|(path, _)| !self.rejoined.contains(path));
        let primary_left = matches!(
            self.unread.get(candidate.primary_path()),
            Some(ReadError::Left(_))
        );
        for (path, outcome) in &mut settled {
            if let Some(found) = self.lost.get(path) {
                *outcome = found.clone();
            }
            match self.unread.get(path) {
                Some(ReadError::Changed) => *outcome = ImportOutcome::ChangedSincePlan,
                Some(ReadError::Left(reason)) => *outcome = ImportOutcome::LeftInPlace(*reason),
                // A group whose main file stays is not split.
                _ if primary_left && matches!(outcome, ImportOutcome::CorruptUnreadable(_)) => {
                    *outcome = ImportOutcome::LeftInPlace(LeftInPlace::WithPrimary);
                }
                _ => {}
            }
            record.skipped(path, self.seen(path), outcome);
        }
        settled
    }

    pub(crate) fn seen(&self, path: &Path) -> SeenSource {
        self.seen.get(path).copied().unwrap_or_default()
    }

    /// What the primary file says of itself, where `copies` has it go before the records of the
    /// other files of `candidate`. If it cannot be read, none of the files is to be imported, because
    /// a time or a place would be signed that is not theirs.
    pub(crate) fn primary_says(
        &mut self,
        candidate: &ImportCandidate,
        copies: &RunCopies<'_>,
    ) -> Option<Embedded> {
        if candidate.members.len() < 2 || !copies.embedded_unread() {
            return None;
        }
        let path = candidate.primary_path();
        let scanned = |at: &Path, len: u64| {
            let (exif, container_time) = scan_embedded(path, at, len)?;
            Ok::<_, io::Error>(Embedded::of(&exif).with_container_time(container_time))
        };
        let says = match self.taken.get(path)? {
            Taken::Read(_, source) => {
                let container_time = source.container_time().cloned();
                return Some(Embedded::of(source.exif()).with_container_time(container_time));
            }
            Taken::Staged(staged, _) if let Ok(copy) = &staged.copy => {
                scanned(Kept::path(copy), staged.stat.len)
            }
            // Nothing else reads it.
            taken => scanned(path, taken.seen().stat.map_or(0, |stat| stat.len)),
        };
        match says {
            Ok(says) => Some(says),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "import: the time and place in a primary file do not read; nothing of its group is imported");
                let reason = waits_on(path, &error.to_string());
                for (path, _) in self.taken.drain() {
                    self.unread.insert(
                        path,
                        ReadError::Unknown {
                            reason: reason.clone(),
                            hash: None,
                        },
                    );
                }
                None
            }
        }
    }

    /// When the reading of the member at `path` began, where some of it is left to do in its turn.
    /// `None` for one that was read ahead, or could not be.
    pub(crate) fn read_in_turn(&self, path: &Path) -> Option<Watched> {
        if self.unread.contains_key(path) {
            return None;
        }
        match self.taken.get(path) {
            Some(Taken::Read(..)) => None,
            Some(Taken::Staged(staged, watched)) if staged.copy.is_ok() => Some(*watched),
            _ => Some(None),
        }
    }

    /// Take the member at `path` to import it.
    pub(crate) fn source(
        &mut self,
        path: &Path,
        reader: &Reader<'_>,
        workspace: &Workspace,
    ) -> Result<ReadSource, NotRead> {
        if let Some(error) = self.unread.remove(path) {
            return Err(NotRead::Failed(read_failed(path, error)));
        }
        let taken = self.taken.remove(path);
        let taken = taken.unwrap_or_else(|| Taken::Hashed(self.seen(path)));
        reader.finish(workspace, path, taken)
    }
}

/// What one candidate's execution needs of the run it is in.
struct Run<'r, 'p> {
    /// The candidate as it was found, with the empty files that are not imported.
    whole: &'r ImportCandidate,
    config: &'r ImportConfig,
    destinations: &'r mut Destinations<'p>,
    copies: &'r mut RunCopies<'p>,
    record: &'r mut RunRecorder,
    reader: &'r Reader<'r>,
    decider: &'r mut Decider<'p>,
    rejoined: &'r Rejoined,
    /// Set when the run cannot go on after this candidate.
    stopped: &'r mut Option<ImportStop>,
    not_joined: &'r mut Vec<NotJoined>,
}

/// Import every member of `candidate` that is not held through the signed path, then persist its
/// stack grouping (if any), the members already held included. A copy of an earlier file of the
/// plan is held only if that file became an asset with the same bytes, and is imported if not. Move-mode source release and stack placement are handled inside the signed import.
fn execute_candidate(
    candidate: &ImportCandidate,
    mut decided: Decided,
    workspace: &mut Workspace,
    run: Run<'_, '_>,
) -> Result<Vec<(PathBuf, ImportOutcome)>, ExecError> {
    let Run {
        whole,
        config,
        destinations,
        copies,
        record,
        reader,
        decider,
        rejoined,
        stopped,
        not_joined,
    } = run;
    let mut outcomes = decided.settled(candidate, record);
    if let Some(gone) = decided.gone.take() {
        *stopped = Some(gone);
        return Ok(outcomes);
    }
    let decision = &decided.decision.clone();
    if !decision.imports() && !decision.awaits_earlier_file() {
        not_joined.extend(join_again(workspace, candidate, decision)?);
        return Ok(outcomes);
    }
    let relocates = config.import_mode == ImportMode::Relocate;
    let lacking = if relocates {
        below_the_floor(workspace)
    } else {
        previews_do_not_fit(candidate, &decided, workspace, config)
    };
    if let Some(space) = lacking {
        // Before the first file of the group, so that this does not part it.
        *stopped = Some(ImportStop::NoSpace(space));
        return Ok(outcomes);
    }
    let move_source = matches!(config.import_mode, ImportMode::Move);
    // One stack id per multi-file candidate; the primary member stays visible, the rest hidden.
    let stack = new_stack(candidate, decision);
    let primary = decided.primary_says(candidate, copies);

    let mut imported: Vec<(String, MemberRole)> = Vec::new();
    let mut held = HeldAssets::new(decision);

    // The sidecars come after the photos of their candidate, whose assets they are attached to.
    for (seq, (path, role)) in candidate.members.iter().enumerate() {
        let role = role_in_stack(stack.is_some(), *role, &imported);
        match held.find(workspace, copies, decision, path) {
            Held::Library => {
                held.attach(workspace, candidate, path);
                continue;
            }
            Held::Run(asset_id) => {
                held.attach(workspace, candidate, path);
                let outcome = ImportOutcome::DuplicateSkipped {
                    existing_uuid: asset_id.to_string(),
                };
                record.skipped(path, decided.seen(path), &outcome);
                outcomes.push((path.clone(), outcome));
                continue;
            }
            Held::No => {}
        }
        let photo = held.photo_of(workspace, candidate, path);
        let membership = stack_membership(stack, role, seq);
        let other = path != candidate.primary_path();
        let enrichment = member_enrichment(copies, path, primary.as_ref().filter(|_| other));
        // Its reading is announced before it begins, under the id the asset gets.
        let asset_id = Uuid::now_v7();
        let in_turn = decided.read_in_turn(path);
        let is_announced = in_turn.is_some();
        if let Some(began) = in_turn {
            workspace.announce(asset_id, began);
        }
        let read = match decided.source(path, reader, workspace) {
            Err(NotRead::NoSpace(space)) => {
                if is_announced {
                    workspace.give_up(asset_id);
                }
                *stopped = Some(ImportStop::NoSpace(space));
                break;
            }
            Err(NotRead::Failed(error)) => Err(error),
            Ok(mut source) => {
                copies.date(path, &mut source, enrichment.as_ref());
                Ok(source)
            }
        };
        // It was looked at and stays, so no import of it begins.
        if let Err(LifecycleError::LeftInPlace { reason, .. }) = &read {
            if is_announced {
                workspace.give_up(asset_id);
            }
            let outcome = ImportOutcome::LeftInPlace(*reason);
            record.skipped(path, decided.seen(path), &outcome);
            outcomes.push((path.clone(), outcome));
            continue;
        }
        // A Move source is never deleted on the local commit: until the server holds the asset
        // it may be the only other copy (invariant 7). The caller releases it through
        // `Workspace::release_move_source` once the server's custody clears the gate, using the
        // asset id each `Imported` outcome carries.
        let (album_id, new_album) = match photo {
            Some((_, album_id)) => (album_id, None),
            None => match album_of_rejoined(workspace, candidate, rejoined) {
                Some(album_id) => (album_id, None),
                None => destinations.of(candidate),
            },
        };
        let opts = SignedImportOptions {
            move_source,
            defer_source_release: true,
            stack: membership,
            attached_to: photo.map(|(id, _)| id),
            enrichment,
            staged_copy: copies.are_staged(),
            cull: cull_of(config, photo.is_some()),
            hidden: false,
            new_album,
            previews: config.previews,
        };

        // Recorded first, under the id the asset gets, so a kill at any point can be settled.
        let group = if relocates {
            GroupText::of(
                whole,
                |path| decided.seen(path),
                |path| rejoined.asset(path),
            )
        } else {
            None
        };
        if let Err(e) = record.importing(path, decided.seen(path), asset_id, group) {
            tracing::error!(path = %path.display(), error = %e, "import: a file could not be recorded, so it is not imported");
            if is_announced {
                workspace.give_up(asset_id);
            }
            outcomes.push((
                path.clone(),
                ImportOutcome::CorruptUnreadable(unrecorded(workspace.root(), &e)),
            ));
            let next = seen_size(&decided, path);
            if let Some(found) = volume_trouble(workspace.root(), &e.to_string(), next) {
                outcomes.pop();
                *stopped = Some(found.into());
                break;
            }
            continue;
        }

        match workspace.import_read_asset(asset_id, album_id, path, &opts, read, is_announced) {
            Ok(receipt) => {
                let hash = workspace.asset(&asset_id).map(|a| a.sidecar.hash);
                decider.made(asset_id, hash);
                if receipt.flushed {
                    record.imported(asset_id, hash);
                } else {
                    record.leave_open();
                }
                copies.imported(decision, path, receipt.asset_id);
                held.imported(path, receipt.asset_id);
                if role != MemberRole::Sidecar {
                    imported.push((receipt.asset_id.to_string(), role));
                }
                outcomes.push((
                    path.clone(),
                    ImportOutcome::Imported {
                        asset_id: receipt.asset_id,
                        derivatives: receipt.derivatives,
                        deferred_formats: receipt.deferred_formats,
                        preview_to_make: receipt.preview_to_make,
                        pictures_not_written: receipt.pictures_not_written,
                        not_decoded: receipt.not_decoded,
                        left_out: receipt.left_out,
                        capture_source: photo.is_none().then_some(receipt.capture_source),
                        // A relocated file is the source itself. A staged one has no attributes of
                        // anybody's.
                        attributes: if relocates || copies.are_staged() {
                            Vec::new()
                        } else {
                            attributes::names_at(path)
                        },
                    },
                ));
            }
            Err(e) => {
                match &e {
                    // Where the file is, or that it is there for good, is for the next open to settle.
                    LifecycleError::NotPutBack(_)
                    | LifecycleError::OriginalNotSeen { .. }
                    | LifecycleError::PutBackUnfinished { .. } => {
                        record.leave_open();
                    }
                    LifecycleError::LeftInPlace { reason, .. } => record.left(asset_id, *reason),
                    _ if workspace.may_be_kept(&asset_id) => record.leave_open(),
                    _ => record.failed(asset_id, e.to_string()),
                }
                if let Some(asset) = workspace.asset(&asset_id) {
                    // Its files are in the library, so what follows takes it for imported.
                    decider.made(asset_id, Some(asset.sidecar.hash));
                    copies.imported(decision, path, asset_id);
                    held.imported(path, asset_id);
                }
                let next = seen_size(&decided, path);
                *stopped = trouble_behind(&e, workspace.root(), next).map(Into::into);
                // Told once, as why the run stopped. The next run takes the file. Where a file that
                // was moved is, is told all the same.
                let is_moved = matches!(
                    e,
                    LifecycleError::NotPutBack(_)
                        | LifecycleError::OriginalNotSeen { .. }
                        | LifecycleError::PutBackUnfinished { .. }
                );
                if stopped.is_none() || is_moved {
                    outcomes.push((path.clone(), import_error_outcome(workspace.root(), &e)));
                }
                if stopped.is_some() {
                    break;
                }
                // Kept with the place in the stack that it was signed with, so the next file does not
                // get the same one, in its register or in the index.
                if role != MemberRole::Sidecar && workspace.asset(&asset_id).is_some() {
                    imported.push((asset_id.to_string(), role));
                }
            }
        }
    }

    if let Some((stack_id, _)) = stack
        && !imported.is_empty()
    {
        persist_stack(workspace, candidate, &stack_id.to_string(), &imported)?;
    }
    if stack.is_none() {
        join_held_members(workspace, candidate, &mut held, &imported)?;
    }
    not_joined.append(&mut held.not_joined);

    Ok(outcomes)
}

/// The photo files of a run that are in another album than a file beside them, which one stack would
/// have held otherwise. `became` says which asset has the bytes of each file, and whether this run made
/// it. A group of which the run made nothing is not told of again.
///
/// A file that was not imported is known by its bytes, since a copy may stand in for it. One that could
/// not be read is not known, so nobody learns here that a copy of it went into another album.
pub(crate) fn in_other_albums(
    workspace: &Workspace,
    plan: &ImportActionPlan,
    copies: &RunCopies<'_>,
    rejoined: &Rejoined,
    became: &HashMap<&Path, (Uuid, bool)>,
) -> Vec<NotJoined> {
    let made: HashMap<Uuid, Hash32> = became
        .values()
        .filter(|(_, is_made)| *is_made)
        .filter_map(|(id, _)| Some((*id, workspace.asset(id)?.sidecar.hash)))
        .collect();
    let by_hash: HashMap<Hash32, Uuid> = made.iter().map(|(id, hash)| (*hash, *id)).collect();
    let mut told = HashSet::new();
    let mut apart = Vec::new();
    for (candidate, _) in &plan.actions {
        let photos = candidate.members.iter();
        let photos = photos.filter(|(_, role)| *role != MemberRole::Sidecar);
        let photos: Vec<(&Path, Uuid, Uuid)> = photos
            .filter_map(|(path, _)| {
                let id = became.get(&**path).map(|(id, _)| *id);
                let id = id.or_else(|| rejoined.asset(path));
                let id = id.or_else(|| by_hash.get(&copies.hash_of(path)?).copied())?;
                let asset = workspace
                    .asset(&id)
                    .filter(|_| !workspace.is_trashed(&id))?;
                Some((&**path, id, asset.album_id))
            })
            .collect();
        let Some((first, _, album)) = photos.first() else {
            continue;
        };
        if !photos.iter().any(|(_, id, _)| made.contains_key(id)) {
            continue;
        }
        let name = |album: &Uuid| {
            let name = workspace.album_name(album);
            name.map_or_else(|| album.to_string(), |name| format!("{name:?}"))
        };
        for (path, asset_id, other) in &photos {
            if other == album || !told.insert(*asset_id) {
                continue;
            }
            tracing::warn!(path = %path.display(), %asset_id, beside = %first.display(), "import: two files of one photo are in two albums");
            apart.push(NotJoined {
                path: path.to_path_buf(),
                asset_id: *asset_id,
                kind: JoinKind::Album,
                reason: format!(
                    "it is in the album {}, and {} is in the album {}",
                    name(other),
                    first.display(),
                    name(album)
                ),
            });
        }
    }
    apart
}

/// The size of the member `path` when it was read.
pub(crate) fn seen_size(decided: &Decided, path: &Path) -> u64 {
    decided.seen(path).stat.map_or(0, |stat| stat.len)
}

/// What the previews of `candidate` may need and what there is, when that is too little. The copies of
/// its files are in the library's volume by then, so without this the last photos that fit would
/// be stored without their previews. A run that relocates keeps far more than this free.
fn previews_do_not_fit(
    candidate: &ImportCandidate,
    decided: &Decided,
    workspace: &Workspace,
    config: &ImportConfig,
) -> Option<NotEnoughSpace> {
    let paths = candidate.source_paths.iter();
    let needed: u64 = paths
        .filter(|path| !decided.decision.holds(path) && has_preview(path, config))
        .map(|path| seen_size(decided, path).min(PREVIEW_MOST))
        .sum();
    if needed == 0 {
        return None;
    }
    let available = available_bytes(workspace.root()).ok()?;
    (available < needed).then(|| {
        tracing::error!(
            needed,
            available,
            "import: no room for the previews of the next group"
        );
        NotEnoughSpace {
            needed,
            available,
            no_more_files: false,
        }
    })
}

/// What a run that relocates needs and what there is, when that is too little to go on.
fn below_the_floor(workspace: &Workspace) -> Option<NotEnoughSpace> {
    let available = available_bytes(workspace.root()).ok()?;
    (available < RELOCATION_FLOOR).then(|| {
        tracing::error!(available, "import: the library's volume is all but full");
        NotEnoughSpace {
            needed: RELOCATION_FLOOR,
            available,
            no_more_files: false,
        }
    })
}

/// The album of what an earlier run relocated of `candidate`. The rest goes there too, because a
/// stack does not span two albums.
fn album_of_rejoined(
    workspace: &Workspace,
    candidate: &ImportCandidate,
    rejoined: &Rejoined,
) -> Option<Uuid> {
    let mut assets = candidate.members.iter();
    let asset = assets.find_map(|(path, _)| rejoined.asset(path))?;
    Some(workspace.asset(&asset)?.album_id)
}

/// The assets that already hold members of one candidate, as its execution learns of them. Shared
/// with the [streaming executor](crate::import::streaming).
pub(crate) struct HeldAssets {
    by_path: Vec<(PathBuf, String)>,
    /// What the other members became in this run.
    imported: Vec<(PathBuf, Uuid)>,
    /// Those of them that this run imported.
    from_run: Vec<Uuid>,
    /// Those that could not be put with the photo beside them.
    pub(crate) not_joined: Vec<NotJoined>,
}

/// Whether, and since when, a member is held.
pub(crate) enum Held {
    /// The library held it when the plan was made, so the plan has settled it.
    Library,
    /// This run imported the file it is a copy of, as the asset with this id.
    Run(Uuid),
    /// It is to be imported.
    No,
}

impl HeldAssets {
    pub(crate) fn new(decision: &ImportDecision) -> Self {
        let settled = decision.held().iter().filter_map(|h| match &h.by {
            Holder::Asset(id) => Some((h.path.clone(), id.clone())),
            Holder::EarlierFile { .. } => None,
        });
        Self {
            by_path: settled.collect(),
            imported: Vec::new(),
            from_run: Vec::new(),
            not_joined: Vec::new(),
        }
    }

    /// Whether the member `path` is held now.
    ///
    /// A copy of an earlier file is held by the asset that very file became, not by any asset with
    /// the same bytes, because many photos can have equal sidecars. That file's import may have
    /// failed, or it may have changed since the plan. Either way no copy is reported as held while
    /// the library does not have its bytes.
    pub(crate) fn find(
        &mut self,
        workspace: &Workspace,
        copies: &RunCopies<'_>,
        decision: &ImportDecision,
        path: &Path,
    ) -> Held {
        let (earlier, hash) = match decision.holder(path) {
            None => return Held::No,
            Some(Holder::Asset(_)) => return Held::Library,
            Some(Holder::EarlierFile { path, hash }) => (path, hash),
        };
        let Some(asset_id) = copies.asset_of(workspace, earlier, hash) else {
            tracing::info!(
                path = %path.display(),
                earlier = %earlier.display(),
                "import: the copy to be imported was not; importing this one in its place"
            );
            return Held::No;
        };
        tracing::debug!(
            path = %path.display(),
            earlier = %earlier.display(),
            %asset_id,
            "import: a second copy; this run has imported these bytes"
        );
        self.by_path.push((path.to_owned(), asset_id.to_string()));
        self.from_run.push(asset_id);
        Held::Run(asset_id)
    }

    /// Note that this run imported the member `path` as `asset`.
    pub(crate) fn imported(&mut self, path: &Path, asset: Uuid) {
        self.imported.push((path.to_owned(), asset));
    }

    /// Forget the held files without a byte. Nothing says that the one in the library is this one.
    fn leave_out_empty_files(&mut self, workspace: &Workspace) {
        self.by_path.retain(|(_, id)| {
            let asset = id.parse().ok().and_then(|id| workspace.asset(&id));
            asset.is_none_or(|asset| identifies_photo(MemberRole::Primary, &asset.sidecar.hash))
        });
    }

    /// The member that `asset` holds.
    fn path_of(&self, asset: &Uuid) -> Option<&Path> {
        let new = self.imported.iter().find(|(_, id)| id == asset);
        new.map(|(path, _)| path.as_path()).or_else(|| {
            let held = |id: &str| id.parse().is_ok_and(|id: Uuid| id == *asset);
            let (path, _) = self.by_path.iter().find(|(_, id)| held(id))?;
            Some(path)
        })
    }

    fn asset_of(&self, path: &Path) -> Option<Uuid> {
        let new = self.imported.iter().find(|(p, _)| p == path);
        new.map(|(_, id)| *id).or_else(|| {
            let (_, id) = self.by_path.iter().find(|(p, _)| p == path)?;
            id.parse().ok()
        })
    }

    /// The asset of the photo that the sidecar `path` is attached to, and its album. `None` for
    /// another file, and when the photo is not in the library because its import failed: the sidecar
    /// is then imported on its own, and a later run that has the photo attaches it.
    pub(crate) fn photo_of(
        &self,
        workspace: &Workspace,
        candidate: &ImportCandidate,
        path: &Path,
    ) -> Option<(Uuid, Uuid)> {
        let photo = workspace.asset(&self.asset_of(candidate.photo_of(path)?)?)?;
        photo
            .sidecar
            .photo()
            .is_none()
            .then_some((photo.asset_id, photo.album_id))
    }

    /// Attach the held sidecar `path` to its photo, when it was imported before that one and stands
    /// for itself so far. One that cannot be attached stays as it is and is [told of](Self::not_joined).
    pub(crate) fn attach(
        &mut self,
        workspace: &mut Workspace,
        candidate: &ImportCandidate,
        path: &Path,
    ) {
        let Some((photo, _)) = self.photo_of(workspace, candidate, path) else {
            return;
        };
        let Some(asset_id) = self.asset_of(path) else {
            return;
        };
        let stands_alone = |ws: &Workspace| {
            ws.asset(&asset_id)
                .is_some_and(|file| file.sidecar.photo().is_none())
        };
        if !stands_alone(workspace) || workspace.is_trashed(&asset_id) {
            return;
        }
        match workspace.set_attachment(&asset_id, Some(photo)) {
            Ok(()) => {
                tracing::info!(%asset_id, %photo, "import: a file that came before its photo is attached to it");
            }
            // As in two albums, where a file is never attached.
            Err(error @ LifecycleError::NotAttachable { .. }) => {
                tracing::info!(%asset_id, %photo, %error, "import: a file is not of the photo beside it; it stays imported on its own");
            }
            // Its signed files say so, and the next edit, import or open writes the row.
            Err(error) if !stands_alone(workspace) => {
                tracing::warn!(%asset_id, %photo, %error, "import: a file is attached to its photo, and the index did not take it yet");
            }
            Err(error) => {
                tracing::warn!(%asset_id, %photo, %error, "import: a file could not be attached to its photo; it stays imported on its own");
                self.not_joined.push(NotJoined {
                    path: path.to_owned(),
                    asset_id,
                    kind: JoinKind::Photo,
                    reason: error.to_string(),
                });
            }
        }
    }
}

/// Put the files of `candidate` together, all of which the library holds, where an earlier run could
/// not: its files are then assets of their own that were never attached or stacked. What a person took
/// apart stays apart, and so does an empty file, which may be of another photo: its bytes are those of
/// every file that a failed copy left. Returns those that still cannot be.
///
/// # Errors
///
/// The index rows of a stack could not be written.
pub(crate) fn join_again(
    workspace: &mut Workspace,
    candidate: &ImportCandidate,
    decision: &ImportDecision,
) -> Result<Vec<NotJoined>, ExecError> {
    if candidate.members.len() < 2 {
        return Ok(Vec::new());
    }
    let mut held = HeldAssets::new(decision);
    for (path, role) in &candidate.members {
        let was_never_attached = |id: Uuid| {
            let file = workspace.asset(&id);
            file.is_some_and(|file| file.sidecar.attached_to.get().is_none())
        };
        let photo = held.photo_of(workspace, candidate, path);
        if *role == MemberRole::Sidecar
            && photo.is_some_and(|(photo, _)| !workspace.is_trashed(&photo))
            && held.asset_of(path).is_some_and(was_never_attached)
        {
            held.attach(workspace, candidate, path);
        }
    }

    held.leave_out_empty_files(workspace);
    stack_held(workspace, candidate, &mut held)?;
    Ok(held.not_joined)
}

/// Stack the files of `candidate`, all of which the library holds, unless a person took one out of a
/// stack.
///
/// # Errors
///
/// The index rows of a stack could not be written.
fn stack_held(
    workspace: &mut Workspace,
    candidate: &ImportCandidate,
    held: &mut HeldAssets,
) -> Result<(), ExecError> {
    let Some(stack_type) = candidate.stack_type else {
        return Ok(());
    };
    let members: Vec<&AssetState> = candidate
        .members
        .iter()
        .filter(|(_, role)| *role != MemberRole::Sidecar)
        .filter_map(|(path, _)| workspace.asset(&held.asset_of(path)?))
        .filter(|asset| !workspace.is_trashed(&asset.asset_id))
        .collect();
    let membership = |asset: &&AssetState| asset.sidecar.stack_membership.get().cloned();
    let was_taken_out = members.iter().any(|asset| membership(asset) == Some(None));
    if was_taken_out || members.iter().all(|asset| membership(asset).is_some()) {
        return Ok(());
    }
    let albums: std::collections::BTreeSet<Uuid> =
        members.iter().map(|asset| asset.album_id).collect();
    for album_id in albums {
        join_in_album(workspace, candidate, stack_type, held, album_id, &[])?;
    }
    Ok(())
}

/// Stack the files of `candidate`, which a record names as the assets of `decision`. Returns those that
/// could not be.
///
/// # Errors
///
/// The index rows of a stack could not be written.
pub(crate) fn join_as_recorded(
    workspace: &mut Workspace,
    candidate: &ImportCandidate,
    decision: &ImportDecision,
) -> Result<Vec<NotJoined>, ExecError> {
    let mut held = HeldAssets::new(decision);
    stack_held(workspace, candidate, &mut held)?;
    Ok(held.not_joined)
}

/// The culling flag a file starts with. One that is attached to a photo is not culled for itself.
pub(crate) fn cull_of(config: &ImportConfig, attached: bool) -> CullFlag {
    if attached {
        CullFlag::Neutral
    } else {
        config.cull
    }
}

/// The stack an import mints for `candidate`: one per multi-file candidate none of whose members
/// is held. Where some are, the new members import standalone, so each is visible whatever
/// happens next, and [`join_held_members`] stacks them afterwards.
pub(crate) fn new_stack(
    candidate: &ImportCandidate,
    decision: &ImportDecision,
) -> Option<(Uuid, StackType)> {
    candidate
        .stack_type
        .filter(|_| decision.held().is_empty())
        .map(|st| (Uuid::now_v7(), st))
}

/// Put `edited` into the stack of `photo`, or both into a new one that `photo` stands for. Nothing is
/// written when they are in one already, and nothing when each is in a stack of its own.
///
/// # Errors
///
/// The record of one of them or the index rows of the stack could not be written.
pub(crate) fn stack_with(
    workspace: &mut Workspace,
    photo: Uuid,
    edited: Uuid,
) -> Result<(), ExecError> {
    let members = [
        (PathBuf::from("photo"), MemberRole::Primary, photo),
        (PathBuf::from("edited"), MemberRole::Processed, edited),
    ];
    let candidate = ImportCandidate {
        source_paths: members.iter().map(|(path, ..)| path.clone()).collect(),
        detected_type: AssetType::Photo,
        stack_type: Some(StackType::Custom),
        detection_method: None,
        detection_key: None,
        members: members
            .iter()
            .map(|(path, role, _)| (path.clone(), *role))
            .collect(),
    };
    let mut held = HeldAssets {
        by_path: members
            .iter()
            .map(|(path, _, id)| (path.clone(), id.to_string()))
            .collect(),
        imported: Vec::new(),
        from_run: vec![photo],
        not_joined: Vec::new(),
    };
    join_held_members(workspace, &candidate, &mut held, &[])?;
    held.not_joined
        .pop()
        .map_or(Ok(()), |apart| Err(apart.reason.into()))
}

/// Stack the members just `imported` with the members of `candidate` that were already `held`.
/// Where this run imported those too, from other folders, they are stacked although nothing is new.
/// With folders as albums, that may be in another album than the one `candidate` goes into, so each
/// album this run put a member in gets its own stack.
///
/// The held members' own stack is joined when they are in one; otherwise a stack is formed of
/// them all. Only live members of one album take part, because a stack never spans
/// two albums. A sidecar is attached to its photo and in no stack. An empty file that is in a stack
/// does not take part either: the same bytes stand beside many photos, and must not put one photo
/// behind another. The representative's register is written first, so a failure part way leaves a
/// member too visible, never hidden behind nothing. After a refused write the files that are not in
/// the stack stay imported and are told of in `held`.
///
/// # Errors
///
/// The index rows of the stack could not be written.
pub(crate) fn join_held_members(
    workspace: &mut Workspace,
    candidate: &ImportCandidate,
    held: &mut HeldAssets,
    imported: &[(String, MemberRole)],
) -> Result<(), ExecError> {
    let Some(stack_type) = candidate.stack_type else {
        return Ok(());
    };
    // Only a sidecar was new. What it lies beside is then joined as if nothing was.
    if imported.is_empty() && held.from_run.is_empty() {
        held.leave_out_empty_files(workspace);
        return stack_held(workspace, candidate, held);
    }
    let imported: Vec<(Uuid, MemberRole)> = imported
        .iter()
        .filter_map(|(id, role)| Some((Uuid::parse_str(id).ok()?, *role)))
        .collect();
    let albums: std::collections::BTreeSet<Uuid> = imported
        .iter()
        .map(|(id, _)| id)
        .chain(&held.from_run)
        .filter_map(|id| Some(workspace.asset(id)?.album_id))
        .collect();
    for album_id in albums {
        join_in_album(workspace, candidate, stack_type, held, album_id, &imported)?;
    }
    Ok(())
}

/// [`join_held_members`] for the members that are in `album_id`.
fn join_in_album(
    workspace: &mut Workspace,
    candidate: &ImportCandidate,
    stack_type: StackType,
    held: &mut HeldAssets,
    album_id: Uuid,
    imported: &[(Uuid, MemberRole)],
) -> Result<(), ExecError> {
    let membership_of = |ws: &Workspace, id: &Uuid| {
        ws.asset(id)
            .and_then(|a| a.sidecar.stack_membership.get())
            .and_then(Option::as_ref)
            .cloned()
    };
    // The held members that can take part, then the new ones, each asset once.
    let mut seen = std::collections::HashSet::new();
    let members: Vec<(Uuid, MemberRole)> = candidate
        .members
        .iter()
        .filter_map(|(path, role)| {
            let (_, id) = held.by_path.iter().find(|(held, _)| held == path)?;
            let id = Uuid::parse_str(id).ok()?;
            let asset = workspace
                .asset(&id)
                .filter(|_| *role != MemberRole::Sidecar)?;
            let says_which_photo = identifies_photo(*role, &asset.sidecar.hash);
            (asset.album_id == album_id
                && !workspace.is_trashed(&id)
                && (says_which_photo || membership_of(workspace, &id).is_none()))
            .then_some((id, *role))
        })
        .chain(imported.iter().copied().filter(|(id, _)| {
            workspace
                .asset(id)
                .is_some_and(|asset| asset.album_id == album_id)
        }))
        .filter(|(id, _)| seen.insert(*id))
        .collect();
    // Copies of a stack that is whole leave nothing to write. What follows reads every asset of the
    // library, which a backup folder of pairs must not do for each of them.
    if members
        .iter()
        .all(|(id, _)| membership_of(workspace, id).is_some())
    {
        return Ok(());
    }
    let existing: std::collections::BTreeSet<Uuid> = members
        .iter()
        .filter_map(|(id, _)| membership_of(workspace, id).map(|m| m.stack_id))
        .collect();
    if members.len() < 2 || existing.len() > 1 {
        tracing::info!(
            members = members.len(),
            stacks = existing.len(),
            "import: the new files stay outside a stack; the held ones offer no single one to join"
        );
        return Ok(());
    }

    let joins = existing.first().copied();
    let stack_id = joins.unwrap_or_else(Uuid::now_v7);
    let standing: Vec<(Uuid, StackMembership)> = match joins {
        Some(stack) => workspace
            .asset_ids()
            .into_iter()
            .filter(|id| !workspace.is_trashed(id))
            .filter_map(|id| Some((id, membership_of(workspace, &id)?)))
            .filter(|(_, m)| m.stack_id == stack)
            .collect(),
        None => Vec::new(),
    };
    let primaries: Vec<Uuid> = standing
        .iter()
        .filter(|(_, m)| m.role == StackRole::Primary)
        .map(|(id, _)| *id)
        .collect();
    let next_index = match joins {
        Some(stack) => next_member_index(workspace, stack)?,
        None => 0,
    };
    let mut writes: Vec<(Uuid, MemberRole)> = members
        .iter()
        .filter(|(id, _)| membership_of(workspace, id).is_none())
        .copied()
        .collect();
    // The representative first: the declared primary, else a held member.
    writes.sort_by_key(|(_, role)| *role != MemberRole::Primary);

    // One import of them all would have let the declared primary stand for the stack.
    let takes_over = writes
        .first()
        .filter(|(_, role)| *role == MemberRole::Primary && !primaries.is_empty())
        .filter(|_| standing.iter().all(|(_, m)| m.stack_type == stack_type))
        .is_some_and(|(id, _)| {
            primaries.iter().all(|before| {
                let beside = members.iter().any(|(member, _)| member == before);
                beside || (stack_type == StackType::RawJpeg && comes_before(workspace, id, before))
            })
        });

    let mut joined = Vec::new();
    for (offset, (id, role)) in writes.iter().enumerate() {
        let role = if offset == 0 && (primaries.is_empty() || takes_over) {
            MemberRole::Primary
        } else if *role == MemberRole::Primary {
            MemberRole::Alternate
        } else {
            *role
        };
        let membership = stack_membership(Some((stack_id, stack_type)), role, next_index + offset);
        let written = reach(Step::Join)
            .map_err(|error| LifecycleError::Io(error.to_string()))
            .and_then(|()| match membership {
                Some(membership) if offset == 0 && takes_over => {
                    workspace.stand_for_stack(id, membership, &primaries)
                }
                membership => workspace.set_stack_membership(id, membership),
            });
        if let Err(e) = written {
            tracing::warn!(
                asset_id = %id,
                stack_id = %stack_id,
                error = %e,
                "import: a file could not join the stack of the file beside it; it stays imported"
            );
            let reason = e.to_string();
            let apart = writes[offset..].iter().filter_map(|(id, _)| {
                Some(NotJoined {
                    path: held.path_of(id)?.to_owned(),
                    asset_id: *id,
                    kind: JoinKind::Stack,
                    reason: reason.clone(),
                })
            });
            let apart: Vec<NotJoined> = apart.collect();
            held.not_joined.extend(apart);
            break;
        }
        joined.push((id.to_string(), role));
    }
    if joined.is_empty() {
        return Ok(());
    }
    if joins.is_some() {
        let primary = joined.first().filter(|_| takes_over).map(|(id, _)| &**id);
        persist_members(
            workspace,
            &stack_id.to_string(),
            next_index,
            &joined,
            primary,
        )?;
    } else {
        persist_stack(workspace, candidate, &stack_id.to_string(), &joined)?;
    }
    tracing::info!(
        stack_id = %stack_id,
        joined = joined.len(),
        existing = joins.is_some(),
        takes_over,
        "import: new files stacked with the members the library already held"
    );
    Ok(())
}

/// Whether the photo `id` stands for a RAW rather than the photo `other` does, by their names.
fn comes_before(workspace: &Workspace, id: &Uuid, other: &Uuid) -> bool {
    let name = |id: &Uuid| {
        let asset = workspace.asset(id)?;
        Some(PathBuf::from(asset.sidecar.original_filename.as_ref()?))
    };
    let (Some(name), Some(other)) = (name(id), name(other)) else {
        return false;
    };
    stands_at(&name) < stands_at(&other)
}

/// The first index no member of `stack` has, those in the trash included: a trashed member keeps
/// its register and its row, and takes its place again when it is restored.
fn next_member_index(workspace: &Workspace, stack: Uuid) -> Result<usize, ExecError> {
    let registered = workspace.asset_ids().into_iter().filter_map(|id| {
        let membership = workspace.asset(&id)?.sidecar.stack_membership.get()?;
        let membership = membership.as_ref().filter(|m| m.stack_id == stack)?;
        membership.member_index.map(|index| index as usize)
    });
    let rows = workspace.db().list_stack_members(&stack.to_string())?;
    let indexed = rows
        .iter()
        .filter_map(|row| usize::try_from(row.sequence_order).ok());
    Ok(registered.chain(indexed).max().map_or(0, |index| index + 1))
}

/// Persist the `asset_stacks` row + its members once the member assets exist in the index.
/// Shared with the [streaming executor](crate::import::streaming), which groups multi-file
/// candidates the same way.
pub(crate) fn persist_stack(
    workspace: &Workspace,
    candidate: &ImportCandidate,
    stack_id: &str,
    imported: &[(String, MemberRole)],
) -> Result<(), ExecError> {
    let now = now_secs();
    let primary_uuid = imported
        .iter()
        .find(|(_, r)| *r == MemberRole::Primary)
        .or_else(|| imported.first())
        .map_or_default(|(u, _)| u.clone());

    let stack_row = AssetStackRow {
        id: stack_id.to_string(),
        stack_type: candidate.stack_type.map_or_else(
            || "custom".to_string(),
            |st| format!("{st:?}").to_lowercase(),
        ),
        primary_asset_id: primary_uuid.clone(),
        cover_asset_id: Some(primary_uuid),
        is_collapsed: true,
        is_auto_generated: true,
        created_at: now,
        modified_at: now,
    };
    // One scope: a stack row is never left without its members (or the reverse). Inside a
    // bulk batch it is a savepoint, so a failure here rolls back only the stack, never the
    // member rows already indexed.
    let db = workspace.db();
    db.with_transaction(|| {
        // Where the index refused a row, a held photo that joined has had the stack written already
        // (`Workspace::settle_index`).
        db.delete_stack(stack_id)?;
        db.insert_stack(&stack_row)?;
        insert_members(workspace, stack_id, 0, imported, now)
    })?;
    tracing::debug!(
        stack_id,
        members = imported.len(),
        "import: stack rows written"
    );
    Ok(())
}

/// Add the index rows of `members` to a stack that is already indexed, numbered from `first`, and let
/// `primary` stand for it if one of them does.
fn persist_members(
    workspace: &Workspace,
    stack_id: &str,
    first: usize,
    members: &[(String, MemberRole)],
    primary: Option<&str>,
) -> Result<(), ExecError> {
    let now = now_secs();
    let db = workspace.db();
    db.with_transaction(|| {
        insert_members(workspace, stack_id, first, members, now)?;
        primary.map_or(Ok(()), |id| db.update_stack_primary(stack_id, id))
    })?;
    Ok(())
}

fn insert_members(
    workspace: &Workspace,
    stack_id: &str,
    first: usize,
    members: &[(String, MemberRole)],
    now: i64,
) -> Result<(), rusqlite::Error> {
    for (seq, (uuid, role)) in (first..).zip(members) {
        workspace.db().insert_stack_member(&StackMemberRow {
            id: format!("{stack_id}#{seq}"),
            stack_id: stack_id.to_string(),
            asset_id: uuid.clone(),
            sequence_order: seq as i64,
            member_role: role_str(*role).to_string(),
            created_at: now,
        })?;
    }
    Ok(())
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Why a file whose line in the run's record could not be written is not imported.
pub(crate) fn unrecorded(root: &Path, error: &std::io::Error) -> String {
    let error = elsewhere_full(root, &error.to_string(), 0).unwrap_or_else(|| error.to_string());
    format!("not imported: the record of this import could not be written: {error}")
}

/// Map a signed-import failure to a per-file outcome. Permission errors surface distinctly; the
/// rest — including the "should never happen" self-verify failures — report as unreadable.
fn import_error_outcome(root: &Path, e: &LifecycleError) -> ImportOutcome {
    match e {
        LifecycleError::SourceChanged(_) => return ImportOutcome::ChangedSincePlan,
        LifecycleError::LeftInPlace { reason, .. } => return ImportOutcome::LeftInPlace(*reason),
        LifecycleError::NotPutBack(stranded) => return ImportOutcome::NotPutBack(stranded.clone()),
        _ => {}
    }
    let msg = e.to_string();
    let msg = elsewhere_full(root, &msg, 0).unwrap_or(msg);
    if msg.contains("permission") {
        ImportOutcome::PermissionDenied(msg)
    } else {
        ImportOutcome::CorruptUnreadable(msg)
    }
}

/// What the next file of a candidate is in its stack, after the members `imported`. The first that gets
/// into the library stands for the stack, and no other: a member behind a file that could not be
/// imported would be shown nowhere.
pub(crate) fn role_in_stack(
    is_stacked: bool,
    declared: MemberRole,
    imported: &[(String, MemberRole)],
) -> MemberRole {
    match declared {
        MemberRole::Sidecar => MemberRole::Sidecar,
        _ if is_stacked && imported.is_empty() => MemberRole::Primary,
        MemberRole::Primary if is_stacked => MemberRole::Alternate,
        role => role,
    }
}

/// The signed [`StackMembership`] one member of a multi-file candidate carries, or
/// `None` for a standalone candidate. The index shows the member whose role is primary.
pub(crate) fn stack_membership(
    stack: Option<(Uuid, StackType)>,
    role: MemberRole,
    seq: usize,
) -> Option<StackMembership> {
    // A sidecar is attached to its photo, and is in no stack.
    let (stack_id, stack_type) = stack.filter(|_| role != MemberRole::Sidecar)?;
    Some(StackMembership {
        stack_id,
        stack_type,
        role: stack_role(role),
        member_index: Some(seq as u32),
        unknown: Default::default(),
    })
}

/// Narrow the importer's [`MemberRole`] onto the sidecar's closed [`StackRole`]. The register
/// records only what a *view* needs — which member represents the stack, and which are proxies
/// — so every other role collapses to an ordinary member. The full role stays in the
/// `stack_members` index row.
fn stack_role(r: MemberRole) -> StackRole {
    match r {
        MemberRole::Primary => StackRole::Primary,
        MemberRole::Proxy => StackRole::Proxy,
        _ => StackRole::Member,
    }
}

fn role_str(r: MemberRole) -> &'static str {
    match r {
        MemberRole::Primary => "primary",
        MemberRole::Raw => "raw",
        MemberRole::Video => "video",
        MemberRole::Audio => "audio",
        MemberRole::DepthMap => "depth_map",
        MemberRole::Processed => "processed",
        MemberRole::Source => "source",
        MemberRole::Alternate => "alternate",
        MemberRole::Sidecar => "sidecar",
        MemberRole::Proxy => "proxy",
        MemberRole::Master => "master",
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
pub(crate) mod tests;

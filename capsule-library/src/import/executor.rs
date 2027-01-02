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
//!
//! This file is the run: its entry points, the loop over the candidates in the order of the plan, and
//! the catalog transactions around them. `decided` says what becomes of a candidate once it was read,
//! `candidate` imports it, `space` says whether there is room, `copies` what identical files share,
//! and `stacks` puts the files of one photo together.

mod candidate;
mod copies;
mod decided;
mod space;
mod stacks;

use std::path::Path;

use capsule_core::domain::ImportMode;
use capsule_core::import::default_album::resolve_default_album;
use capsule_core::import::scan::ImportCandidate;

use self::candidate::{Run, execute_candidate};
pub(crate) use self::candidate::{cull_of, unrecorded};
pub(crate) use self::copies::{RunCopies, file_date, member_enrichment};
pub(crate) use self::decided::{Decided, filled_of, record_unfit, seen_size};
pub use self::space::NotEnoughSpace;
use self::space::ensure_space;
#[cfg(test)]
pub(crate) use self::space::{RELOCATION_FLOOR, RELOCATION_PER_FILE};
pub(crate) use self::space::{held_sizes, shortfall, trouble_behind, volume_trouble};
pub(crate) use self::stacks::{
    Held, HeldAssets, in_other_albums, join_again, join_as_recorded, join_held_members, new_stack,
    persist_stack, role_in_stack, stack_membership, stack_with,
};
use crate::import::empty::DamagedFile;
use crate::import::enrichment::SourceMetadataIndex;
use crate::import::executor_cancellation::CancellationToken;
use crate::import::folders::Destinations;
use crate::import::held::HeldCheck;
use crate::import::planner::{Decider, ImportActionPlan, ImportConfig};
use crate::import::progress::{
    ImportExecutionSummary, ImportOutcome, ImportProgressEvent, ImportStop,
};
use crate::import::record::{RunRecorder, RunState};
use crate::import::rejoin::{join_apart, recorded_groups, rejoin};
use crate::import::relocate::{CannotRelocate, volume_for};
use crate::import::roots::SourceGone;
use crate::import::sources::{Order, Reader, Sources, shares_copies};
use crate::import::suspects::RunEnd;
use crate::library::volume::elsewhere_full;
use crate::lifecycle::Workspace;
use crate::lifecycle::ahead::{Allowance, Limits, ahead};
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
/// [`sidecar_enrichment`](crate::import::sidecar_enrichment) and written inside the signed sidecar at import, rather than being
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

/// The size of the files of `candidate`, as `plan` saw them.
fn size_in(plan: &ImportActionPlan, candidate: &ImportCandidate) -> u64 {
    let stats = candidate.source_paths.iter();
    stats
        .filter_map(|path| Some(plan.seen(path).stat?.len))
        .sum()
}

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

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
pub(crate) mod tests;

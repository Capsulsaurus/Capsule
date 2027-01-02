//! Streaming import — the storage-constrained drive mode over the signed executor (SSoT:
//! [Import — Pipeline: Import-Upload Streaming Mode](https://docs/design/import/pipeline/#import-upload-streaming-mode)).
//!
//! The default [`execute`](crate::import::execute) imports every file into the local
//! library *before* upload, so the device temporarily holds the whole import on disk — impossible
//! on a storage-constrained device. Streaming mode removes that requirement by running a bounded
//! **sliding window** of one asset at a time:
//!
//! 1. Import the next file onto the signed path — with source release *deferred*
//!    ([`Workspace::import_asset_streaming`](crate::lifecycle::Workspace::import_asset_streaming)).
//! 2. Upload its bundle via the injected [`AssetUploader`] seam.
//! 3. Confirm durability + custody through the [`ReleaseGate`](crate::library::ReleaseGate) over the injected
//!    [`StorageVerifier`] seam.
//! 4. **Release** the local original (and delete the Move-mode source) *only* on the `durable`
//!    verdict, so the device never drops the only copy of bytes the server has not confirmed.
//! 5. Advance the window.
//!
//! Peak local disk is therefore bounded to the in-flight asset, not the whole import. The two
//! network touch-points — upload and verify — are **injected trait seams**, so this executor,
//! and its release gating, run with no network at all; `capsule-sdk`/CLI supply the real ones
//! (the SDK's upload client + `POST /storage/verify` coordinator), tests supply deterministic
//! mocks. `capsule-core` stays network-free.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use capsule_core::domain::{ImportMode, MemberRole};
use capsule_core::exif::LeftOut;
use capsule_core::import::scan::ImportCandidate;
use capsule_core::sidecar::CaptureSource;
use uuid::Uuid;

use crate::import::attributes;
use crate::import::empty::{DamagedFile, EmptyFile};
use crate::import::enrichment::SourceMetadataIndex;
use crate::import::executor::{
    Decided, Held, HeldAssets, NotEnoughSpace, RunCopies, filled_of, held_sizes, in_other_albums,
    record_unfit, seen_size, trouble_behind, volume_trouble,
};
use crate::import::executor_cancellation::CancellationToken;
use crate::import::folders::Destinations;
use crate::import::held::HeldCheck;
use crate::import::planner::{Decider, ImportActionPlan, ImportConfig};
use crate::import::progress::{ImportOutcome, ImportStop, NotJoined};
use crate::import::record::{RunRecorder, RunState};
use crate::import::rejoin::Rejoined;
use crate::import::relocate::CannotRelocate;
use crate::import::roots::SourceGone;
use crate::import::sources::{NotRead, Order, Reader, Sources, shares_copies};
use crate::import::suspects::{RunEnd, Suspect};
use crate::library::volume::elsewhere_full;
use crate::library::{
    LibraryGone, ReleaseDecision, RetainReason, StorageVerifier, available_bytes,
};
use crate::lifecycle::{LifecycleError, Previews, SignedImportOptions, StreamedImport, Workspace};

/// What files read before their turn may take in staging, beside the candidate in the window. It is
/// part of the headroom the caller leaves.
const ASIDE_BYTES: u64 = 64 << 20;

// ── The injected network seam ─────────────────────────────────────────────────

/// The network seam the streaming window drives to hand one just-imported asset's bundle
/// (original + derivatives + metadata) to the [upload protocol](https://docs/design/transfer/upload/).
/// Implemented by the CLI over its push; tests supply a deterministic mock. A trait here so the streaming loop — and its release gating — is
/// exercised without any network. Synchronous by construction: the offline data plane calls it;
/// async callers resolve their futures before returning. It is handed the workspace the asset was
/// just committed to, because the bundle is read back out of it, and a refused create is
/// re-sealed in it.
pub trait AssetUploader {
    /// Upload the imported asset identified by `imported.asset_id` out of `workspace`. Returns `Ok` when the upload session(s)
    /// completed (or the server already held the bytes), or an [`UploadHalt`] when the window
    /// must **pause** rather than admit the next source file.
    fn upload(
        &self,
        workspace: &mut Workspace,
        imported: &StreamedImport,
    ) -> Result<(), UploadHalt>;
}

/// Why the streaming window must pause. A halt stops the loop from admitting further source files
/// into the library — continuing would refill the very disk streaming exists to spare. The
/// already-imported in-flight asset is retained locally; its upload resumes via the protocol's
/// `HEAD` resumption on reconnect, and the deterministic planner re-derives the not-yet-admitted
/// work on the next run.
#[derive(Debug, Clone)]
pub enum UploadHalt {
    /// The connection to the server dropped mid-stream.
    Disconnected(String),
    /// Server quota was exhausted at session creation; the next session would be refused.
    QuotaExhausted,
    /// A transport error the driver classifies as pause-worthy.
    Transport(String),
}

// ── Errors ────────────────────────────────────────────────────────────────────

/// A streaming import that cannot start or cannot make progress. Per-asset upload pauses and
/// per-asset retain decisions are *not* errors — they are outcomes in the [`StreamingReport`];
/// these variants are the hard stops.
#[derive(Debug, thiserror::Error)]
pub enum StreamingError {
    /// The minimum-headroom check failed: the largest single asset cannot fully materialize
    /// locally even within the one-asset window. Surfaced *before* any file is imported — the
    /// "cannot import *X* without freeing *Y*" confirmation-time error.
    #[error(
        "cannot stream-import {path}: its {asset_bytes} bytes exceed the {available} available \
         (free {need_to_free} more bytes)"
    )]
    InsufficientHeadroom {
        /// The offending asset's primary source path.
        path: PathBuf,
        /// The largest asset's size in bytes.
        asset_bytes: u64,
        /// Bytes available to an unprivileged process on the library volume.
        available: u64,
        /// Bytes that must be freed for the largest asset (plus headroom) to fit.
        need_to_free: u64,
    },

    /// The free-space probe failed.
    #[error("free-space probe: {0}")]
    Probe(#[from] crate::library::LibraryError),

    /// The run was configured with a [`UploadPolicy::Staged`](crate::import::UploadPolicy)
    /// policy, which is mutually exclusive with streaming import. Streaming releases local
    /// bytes quickly; staged defers exactly the T2 upload release depends on — so a staged
    /// policy can never enter the streaming window. Surfaced *before* any file is imported, mirroring the
    /// planner's confirmation-time rejection.
    #[error(transparent)]
    StagedPolicyConflict(#[from] capsule_core::import::upload::StagedStreamingConflict),

    /// The run was to relocate its sources. Surfaced *before* any file is imported.
    #[error(transparent)]
    Relocates(CannotRelocate),

    /// A signed-path import failed hard enough to abort the run (not a per-file skip).
    #[error("streamed import: {0}")]
    Import(String),

    /// A library-index write (dropping a released owned-original row) failed.
    #[error("index write: {0}")]
    Db(String),
}

// ── Report ────────────────────────────────────────────────────────────────────

/// The per-asset result of one window step, in window order.
#[derive(Debug)]
pub struct StreamedOutcome {
    /// The asset the file became, or for a duplicate the one that has its bytes. Absent for a
    /// failure.
    pub asset_id: Option<Uuid>,
    /// The source file this outcome is for.
    pub source_path: PathBuf,
    /// What became of it.
    pub state: StreamedState,
    /// For an imported file, what its embedded caption, keywords and rating have and the sidecar
    /// does not.
    pub left_out: Vec<LeftOut>,
    /// For an imported file, what its capture time was taken from. `None` for one attached to a
    /// photo.
    pub capture_source: Option<CaptureSource>,
    /// For an imported file, the names of the extended attributes the source has and the library
    /// does not.
    pub attributes: Vec<String>,
}

/// What became of one file in the streaming window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamedState {
    /// Imported, uploaded, verified `durable` + custody receipt, local original (and any
    /// Move-mode source) released — the asset is now a server-only, re-fetchable representation.
    Released,
    /// Imported + uploaded, but the release gate **retained** the local copy (verdict not
    /// `durable`, receipt missing/unverified, or a transport failure). The bytes stay on disk;
    /// a later attempt re-drives the gate.
    Retained(RetainReason),
    /// The upload paused the window on this asset. Its bytes were imported and are retained
    /// locally; its upload resumes via `HEAD` on reconnect.
    UploadHalted,
    /// Not imported, because the library held its bytes, or this run already imported a file with the
    /// same ones.
    Duplicate,
    /// Not imported, because the library has its bytes in the trash. The file stays where it is, in
    /// any mode.
    DuplicateInTrash,
    /// The library had lost its original, and a copy of this file is in its place now.
    OriginalPutBack,
    /// The library has lost its original, and this file is not in its place.
    OriginalLost {
        /// Why not.
        why: String,
        /// Whether a repair of the library with the folder of this file is the way to go on.
        needs_repair: bool,
    },
    /// The file is empty, or belongs to one that is. It stays where it is.
    Empty(EmptyFile),
    /// The file is damaged, or belongs to one that is. It stays where it is.
    Damaged(DamagedFile),
    /// The file could not be read, or its signed-path import failed.
    ImportFailed(String),
}

/// Why the window halted before draining the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamHalt {
    /// The server connection dropped mid-stream.
    Disconnected(String),
    /// Server quota was exhausted.
    QuotaExhausted,
    /// A pause-worthy transport error.
    Transport(String),
    /// The caller's cancel token fired at a window boundary.
    Cancelled,
    /// The source is no longer there.
    SourceGone(SourceGone),
    /// The library's volume does not have room for the next new file.
    NoSpace(NotEnoughSpace),
    /// The library's volume does not take writes any more.
    LibraryGone(LibraryGone),
}

impl From<ImportStop> for StreamHalt {
    fn from(stop: ImportStop) -> Self {
        match stop {
            ImportStop::Cancelled => Self::Cancelled,
            ImportStop::SourceGone(gone) => Self::SourceGone(gone),
            ImportStop::NoSpace(space) => Self::NoSpace(space),
            ImportStop::LibraryGone(gone) => Self::LibraryGone(gone),
        }
    }
}

impl From<UploadHalt> for StreamHalt {
    fn from(h: UploadHalt) -> Self {
        match h {
            UploadHalt::Disconnected(m) => StreamHalt::Disconnected(m),
            UploadHalt::QuotaExhausted => StreamHalt::QuotaExhausted,
            UploadHalt::Transport(m) => StreamHalt::Transport(m),
        }
    }
}

/// The outcome of a streaming import run.
#[derive(Debug, Default)]
pub struct StreamingReport {
    /// Per-file outcomes in window order.
    pub outcomes: Vec<StreamedOutcome>,
    /// As that of an [`ImportExecutionSummary`](crate::import::ImportExecutionSummary).
    pub not_joined: Vec<NotJoined>,
    /// As that of an [`ImportExecutionSummary`](crate::import::ImportExecutionSummary).
    pub damaged: BTreeMap<PathBuf, Suspect>,
    /// As that of an [`ImportExecutionSummary`](crate::import::ImportExecutionSummary).
    pub not_checked: BTreeMap<String, usize>,
    /// As that of an [`ImportExecutionSummary`](crate::import::ImportExecutionSummary).
    pub not_checked_files: Vec<PathBuf>,
    /// The id of the run. `None` when it had nothing to start.
    pub run_id: Option<Uuid>,
    /// Set when the window halted before draining the plan; `None` on a clean drain.
    pub halted: Option<StreamHalt>,
    /// As that of an [`ImportExecutionSummary`](crate::import::ImportExecutionSummary).
    pub nothing_read: bool,
    /// As that of the [`PlanCounts`](crate::import::PlanCounts) of a run.
    pub lost_before: usize,
}

impl StreamingReport {
    /// How many local originals were released after a durable verdict.
    pub fn released_count(&self) -> usize {
        self.count(|s| *s == StreamedState::Released)
    }

    /// How many imports were kept local (gate retained + the in-flight halted asset).
    pub fn retained_count(&self) -> usize {
        self.count(|s| matches!(s, StreamedState::Retained(_) | StreamedState::UploadHalted))
    }

    /// Whether the window halted before completing the plan.
    pub fn is_halted(&self) -> bool {
        self.halted.is_some()
    }

    fn count(&self, pred: impl Fn(&StreamedState) -> bool) -> usize {
        self.outcomes.iter().filter(|o| pred(&o.state)).count()
    }
}

/// Progress events for traceability / UI. The window is per-asset, so every state transition is
/// observable.
#[derive(Debug, Clone)]
pub enum StreamingEvent {
    /// The pre-flight probe result, emitted once before the first import.
    Preflight {
        /// The plan's total import size.
        total_size: u64,
        /// Bytes available on the library volume.
        available: u64,
        /// The largest single asset's size (the headroom-bound).
        largest_asset: u64,
    },
    /// An asset landed in the library (import complete, upload not yet started).
    Imported { asset_id: Uuid, source: PathBuf },
    /// An asset's local original was released after a durable verdict.
    Released { asset_id: Uuid },
    /// An asset's local copy was retained (gate refused release).
    Retained {
        asset_id: Uuid,
        reason: RetainReason,
    },
    /// The window halted; no further source files are admitted.
    Halted { reason: StreamHalt },
}

// ── The window executor ────────────────────────────────────────────────────────

/// Everything the streaming window needs beyond the plan, the workspace, and the event sink.
///
/// One struct rather than six positionals: the two entry points this replaced differed only in
/// `source` and carried eight and nine arguments respectively, both behind a
/// `#[allow(clippy::too_many_arguments)]`. A caller that wants no source-adapter enrichment
/// passes `&SourceMetadataIndex::empty()`, which is exactly what the thinner of the two
/// entry points did for it.
pub struct StreamingOptions<'a, U: AssetUploader, V: StorageVerifier> {
    /// The planner configuration the run was confirmed against.
    pub config: &'a ImportConfig,
    /// Folded metadata a third-party [source adapter](crate::import::SourceAdapter) extracted,
    /// attached to each file it covers. [`SourceMetadataIndex::empty`] for a plain filesystem
    /// drive; files the index does not cover import identically either way.
    pub source: &'a SourceMetadataIndex,
    /// The injected upload seam. `capsule-core` performs no network I/O of its own.
    pub uploader: &'a U,
    /// The injected durability/custody seam behind the release gate.
    pub verifier: &'a V,
    /// The free-space cushion the minimum-headroom check and the implicit recommendation apply.
    pub headroom_margin: u64,
    /// Honored at every window boundary.
    pub cancel: &'a CancellationToken,
}

/// Drive a streaming import: the bounded per-asset import → upload → verify → release window over
/// `plan`, under `opts`.
///
/// The enrichment in [`StreamingOptions::source`] is written *inside the signed sidecar*, at the
/// same single write path the bulk executor drives, so the drive mode a user picks never changes
/// what a migrated library keeps: a storage-constrained device streaming a Takeout export lands
/// the exporter's capture time, GPS, caption, favorite, and album membership exactly as an
/// unconstrained one does. This is the streaming twin of
/// [`execute_with_source_metadata`](crate::import::execute_with_source_metadata).
///
/// Returns a [`StreamingReport`]; a hard failure to *start* (insufficient headroom, a failed
/// probe) is a [`StreamingError`]. Per-asset upload pauses and gate retentions are outcomes, not
/// errors: on a pause the window halts (`report.halted` set) with no further files admitted, and
/// the run can be re-invoked after reconnect — the deterministic planner re-derives the remaining
/// work and skips already-completed assets.
#[tracing::instrument(
    skip_all,
    fields(
        candidates = plan.actions.len(),
        mode = ?opts.config.import_mode,
        headroom = opts.headroom_margin,
        source_metadata = opts.source.len(),
    )
)]
pub fn execute_streaming<U, V>(
    plan: &ImportActionPlan,
    workspace: &mut Workspace,
    opts: StreamingOptions<'_, U, V>,
    on_event: impl Fn(StreamingEvent),
) -> Result<StreamingReport, StreamingError>
where
    U: AssetUploader,
    V: StorageVerifier,
{
    run_window(plan, workspace, opts, &on_event).or_else(|error| {
        // A run that the library's volume did not let begin ends as one stopped by it later does.
        let reason = halt_of(error, workspace.root())?;
        on_event(StreamingEvent::Halted {
            reason: reason.clone(),
        });
        Ok(StreamingReport {
            halted: Some(reason),
            ..StreamingReport::default()
        })
    })
}

/// Why the window halts if `error` comes of the volume of the library at `root`.
///
/// # Errors
///
/// `error`, if it does not.
fn halt_of(error: StreamingError, root: &Path) -> Result<StreamHalt, StreamingError> {
    let (StreamingError::Import(message) | StreamingError::Db(message)) = &error else {
        return Err(error);
    };
    match volume_trouble(root, message, 0) {
        Some(found) => Ok(ImportStop::from(found).into()),
        None => Err(match elsewhere_full(root, message, 0) {
            Some(told) => StreamingError::Import(told),
            None => error,
        }),
    }
}

fn run_window<U, V>(
    plan: &ImportActionPlan,
    workspace: &mut Workspace,
    opts: StreamingOptions<'_, U, V>,
    on_event: impl Fn(StreamingEvent),
) -> Result<StreamingReport, StreamingError>
where
    U: AssetUploader,
    V: StorageVerifier,
{
    // Every field is a shared reference or a `u64`, so this copies out of `opts` rather than
    // moving it; the struct is handed to `stream_candidate` whole below.
    let StreamingOptions {
        config,
        headroom_margin,
        cancel,
        ..
    } = opts;
    // ── Exclusion: a staged upload policy can never enter the streaming window ───
    // Streaming exists to release local bytes as fast as possible; staged uploads
    // defer exactly the T2 (original) upload that release depends on. The planner
    // rejects the combination at confirmation; this is the by-construction backstop
    // so a staged policy cannot reach `execute_streaming` even if a caller skips
    // confirmation. Surfaces before any file is imported (staged uploads).
    crate::import::ensure_streaming_compatible(config.upload_policy, true)?;
    // The window gives up local originals, and a relocated one is the only copy on this disk.
    if config.import_mode == ImportMode::Relocate {
        return Err(StreamingError::Relocates(CannotRelocate::Streaming));
    }

    // Same single resolution the executor runs: bind the owner's albums the library
    // knows (rules 2 and 3), then apply the order (SSoT: organization § The Default Album).
    let resolved = capsule_core::import::default_album::resolve_default_album(
        &workspace.default_albums(&config.album),
    )
    .map_err(|e| StreamingError::Import(format!("cannot resolve a destination album: {e}")))?;
    tracing::info!(
        album_id = %resolved.album_id,
        rule = resolved.rule.as_str(),
        "streaming import destination resolved"
    );
    let mut destinations = Destinations::new(resolved.album_id, config.folders.as_ref());

    // ── Pre-flight: minimum-headroom hard error ─────────────────────────────────
    // Streaming bounds peak disk to the window, but the largest single asset must still fully
    // materialize locally before its upload and release. Probe once, up front, so the failure
    // surfaces at confirmation rather than mid-stream. Only bytes that are sure to be new count,
    // since no file was compared yet; the window halts at any other that does not fit.
    let available = available_bytes(workspace.root())?;
    let held = held_sizes(workspace, config);
    let sizes = plan.sure_sizes(held.as_ref()).into_iter();
    let largest = sizes.max_by_key(|(_, size)| *size);
    let (path, largest) = largest.unwrap_or((Path::new(""), 0));
    on_event(StreamingEvent::Preflight {
        total_size: plan.counts.total_size,
        available,
        largest_asset: largest,
    });
    if !crate::library::largest_asset_fits(largest, available, headroom_margin) {
        let (path, asset_bytes) = (path.to_path_buf(), largest);
        let need_to_free = asset_bytes
            .saturating_add(headroom_margin)
            .saturating_sub(available);
        tracing::warn!(
            %need_to_free, asset_bytes, available,
            "streaming import blocked: largest asset does not fit"
        );
        return Err(StreamingError::InsufficientHeadroom {
            path,
            asset_bytes,
            available,
            need_to_free,
        });
    }

    // ── The window ──────────────────────────────────────────────────────────────
    let mut record = RunRecorder::start(workspace.root(), config.import_mode).map_err(|e| {
        StreamingError::Import(format!("cannot start the record of this import: {e}"))
    })?;
    for (path, note) in &plan.notes {
        record.skipped(path, plan.seen(path), &ImportOutcome::from(note));
    }
    let mut report = StreamingReport {
        run_id: Some(record.run_id()),
        ..StreamingReport::default()
    };
    let empty = record_unfit(&mut record, &plan.unfit, |path| plan.seen(path));
    report.outcomes.extend(empty.into_iter().map(settled));
    crate::import::steady::begin();
    let shares = shares_copies(config);
    let mut copies = RunCopies::new(plan, opts.source, shares);
    let mut decider = Decider::new(config, opts.source).holding(workspace.settle_index());
    let mut check = HeldCheck::default();
    let rejoined = Rejoined::default();
    let reader = Reader::new(workspace, config, None, plan, &rejoined);
    let order = Order::of(plan, shares, ASIDE_BYTES, cancel).unwrap_or_else(|stop| {
        let reason = StreamHalt::from(stop);
        on_event(StreamingEvent::Halted {
            reason: reason.clone(),
        });
        report.halted = Some(reason);
        Order::default()
    });
    let reader = reader.dating_by(&order);
    let mut sources = Sources::new(&reader, &order, &plan.roots, None, ASIDE_BYTES);
    for (index, (candidate, _)) in plan.actions.iter().enumerate() {
        if report.is_halted() {
            break;
        }
        if cancel.is_cancelled() {
            report.halted = Some(StreamHalt::Cancelled);
            on_event(StreamingEvent::Halted {
                reason: StreamHalt::Cancelled,
            });
            break;
        }
        let taken = sources.take(index, candidate, &mut copies);
        let (filled, gone) = filled_of(candidate, taken, &decider, workspace)
            .map_err(|e| StreamingError::Db(e.to_string()))?;
        let empty = record_unfit(&mut record, &filled.unfit, |path| plan.seen(path));
        report.outcomes.extend(empty.into_iter().map(settled));
        let Some(candidate) = filled.candidate.as_deref() else {
            continue;
        };
        let taken = (filled.files, gone);
        let decided = Decided::of(plan, candidate, taken, &mut decider, &mut check, workspace);
        let flow = decided
            .map_err(|e| StreamingError::Db(e.to_string()))
            .and_then(|decided| {
                let step = Step {
                    destinations: &mut destinations,
                    candidate,
                    decided,
                    copies: &mut copies,
                    record: &mut record,
                    reader: &reader,
                    decider: &mut decider,
                    not_joined: &mut report.not_joined,
                };
                stream_candidate(workspace, step, &opts, &on_event)
            });
        let flow = match flow {
            Ok(flow) => flow,
            Err(error) => CandidateFlow::Halt(halt_of(error, workspace.root())?, Vec::new()),
        };
        match flow {
            CandidateFlow::Done(outs) => report.outcomes.extend(outs),
            CandidateFlow::Halt(reason, outs) => {
                report.outcomes.extend(outs);
                on_event(StreamingEvent::Halted {
                    reason: reason.clone(),
                });
                report.halted = Some(reason);
                break;
            }
        }
    }
    report.nothing_read = sources.nothing_read();

    report.lost_before = check.settle(workspace);
    record.end(if report.is_halted() {
        RunState::Stopped
    } else {
        RunState::Completed
    });
    let ends = report.outcomes.iter().filter_map(|outcome| {
        let end = match &outcome.state {
            StreamedState::Damaged(DamagedFile::Itself(_)) => RunEnd::Damaged,
            // The trash holds no copy to rely on, so the file itself is named.
            StreamedState::DuplicateInTrash => return None,
            _ => RunEnd::In(outcome.asset_id?),
        };
        Some((outcome.source_path.as_path(), end))
    });
    report.damaged = reader.damaged(workspace, &ends.collect());
    let is_made = |outcome: &StreamedOutcome| {
        use StreamedState::{Released, Retained, UploadHalted};
        matches!(outcome.state, Released | Retained(_) | UploadHalted)
    };
    let became = report.outcomes.iter().filter_map(|outcome| {
        let became = (outcome.asset_id?, is_made(outcome));
        Some((outcome.source_path.as_path(), became))
    });
    let apart = in_other_albums(workspace, plan, &copies, &rejoined, &became.collect());
    report.not_joined.extend(apart);
    let imported = report.outcomes.iter().filter(|outcome| is_made(outcome));
    (report.not_checked, report.not_checked_files) =
        reader.not_checked(imported.map(|it| it.source_path.as_path()));
    tracing::info!(
        damaged = report.damaged.len(),
        not_checked = report.not_checked.values().sum::<usize>(),
        released = report.released_count(),
        retained = report.retained_count(),
        halted = report.is_halted(),
        "streaming import: run complete"
    );
    Ok(report)
}

/// What was settled of the file `source_path` without importing it, as a window outcome.
fn settled((source_path, outcome): (PathBuf, ImportOutcome)) -> StreamedOutcome {
    let (asset_id, state) = match outcome {
        ImportOutcome::DuplicateSkipped { existing_uuid } => {
            (existing_uuid.parse().ok(), StreamedState::Duplicate)
        }
        ImportOutcome::ChangedSincePlan => {
            let changed = LifecycleError::SourceChanged(source_path.clone());
            (None, StreamedState::ImportFailed(changed.to_string()))
        }
        ImportOutcome::CorruptUnreadable(reason) => (None, StreamedState::ImportFailed(reason)),
        ImportOutcome::Empty(why) => (None, StreamedState::Empty(why)),
        ImportOutcome::Damaged(why) => (None, StreamedState::Damaged(why)),
        ImportOutcome::DuplicateInTrash { asset_id } => {
            (Some(asset_id), StreamedState::DuplicateInTrash)
        }
        ImportOutcome::OriginalPutBack { asset_id } => {
            (Some(asset_id), StreamedState::OriginalPutBack)
        }
        ImportOutcome::OriginalLost {
            asset_id,
            why,
            needs_repair,
        } => {
            let state = StreamedState::OriginalLost { why, needs_repair };
            (Some(asset_id), state)
        }
        other => (None, StreamedState::ImportFailed(format!("{other:?}"))),
    };
    StreamedOutcome {
        asset_id,
        source_path,
        state,
        left_out: Vec::new(),
        capture_source: None,
        attributes: Vec::new(),
    }
}

// ── Per-candidate window step ──────────────────────────────────────────────────

/// The control flow of one candidate's window step.
enum CandidateFlow {
    /// Every member handled; the outcomes to record.
    Done(Vec<StreamedOutcome>),
    /// The window must halt: the reason + the outcomes gathered so far (including the in-flight
    /// retained asset that triggered the pause).
    Halt(StreamHalt, Vec<StreamedOutcome>),
}

/// One candidate's step, and what it needs of the run it is in.
struct Step<'r, 'p, 'c> {
    destinations: &'r mut Destinations<'p>,
    candidate: &'c ImportCandidate,
    decided: Decided,
    copies: &'r mut RunCopies<'p>,
    record: &'r mut RunRecorder,
    reader: &'r Reader<'r>,
    decider: &'r mut Decider<'p>,
    not_joined: &'r mut Vec<NotJoined>,
}

/// Import → upload → verify → release each member of `candidate` in turn. A multi-file candidate
/// (RAW+JPEG, Live Photo) mints one stack id and hides its non-primary members, exactly as the
/// bulk executor does; the stack row is persisted once its members exist in the index — released
/// originals keep their queryable asset rows, so grouping survives release.
fn stream_candidate<U, V>(
    workspace: &mut Workspace,
    step: Step<'_, '_, '_>,
    opts: &StreamingOptions<'_, U, V>,
    on_event: &impl Fn(StreamingEvent),
) -> Result<CandidateFlow, StreamingError>
where
    U: AssetUploader,
    V: StorageVerifier,
{
    let Step {
        destinations,
        candidate,
        mut decided,
        copies,
        record,
        reader,
        decider,
        not_joined,
    } = step;
    let StreamingOptions {
        config,
        uploader,
        verifier,
        ..
    } = *opts;
    let known = decided.settled(candidate, record);
    let mut outcomes: Vec<StreamedOutcome> = known.into_iter().map(settled).collect();
    if let Some(gone) = decided.gone.take() {
        return Ok(CandidateFlow::Halt(gone.into(), outcomes));
    }
    let decision = &decided.decision.clone();
    if !decision.imports() && !decision.awaits_earlier_file() {
        let apart = crate::import::executor::join_again(workspace, candidate, decision)
            .map_err(|e| StreamingError::Db(e.to_string()))?;
        not_joined.extend(apart);
        return Ok(CandidateFlow::Done(outcomes));
    }
    let move_source = matches!(config.import_mode, ImportMode::Move);
    let stack = crate::import::executor::new_stack(candidate, decision);
    let primary = decided.primary_says(candidate, copies);
    let mut imported_members: Vec<(String, MemberRole)> = Vec::new();
    let mut halted: Option<StreamHalt> = None;
    let mut held = HeldAssets::new(decision);

    for (seq, (path, role)) in candidate.members.iter().enumerate() {
        let role =
            crate::import::executor::role_in_stack(stack.is_some(), *role, &imported_members);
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
                outcomes.push(settled((path.clone(), outcome)));
                continue;
            }
            Held::No => {}
        }
        let photo = held.photo_of(workspace, candidate, path);
        let membership = crate::import::executor::stack_membership(stack, role, seq);

        // 1. Import onto the signed path with deferred release, carrying whatever the source
        //    adapter folded for this member. Resolved through the *same* helper the
        //    bulk executor uses, so the two drive modes cannot drift apart.
        let primary = primary
            .as_ref()
            .filter(|_| path != candidate.primary_path());
        let enrichment = crate::import::executor::member_enrichment(copies, path, primary);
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
                halted = Some(StreamHalt::NoSpace(space));
                break;
            }
            Err(NotRead::Failed(error)) => Err(error),
            Ok(mut source) => {
                copies.date(path, &mut source, enrichment.as_ref());
                Ok(source)
            }
        };
        let (album_id, new_album) = match photo {
            Some((_, album_id)) => (album_id, None),
            None => destinations.of(candidate),
        };
        // Recorded first, under the id the asset gets, so a kill at any point can be settled.
        if let Err(e) = record.importing(path, decided.seen(path), asset_id, None) {
            tracing::error!(path = %path.display(), error = %e, "streaming import: a file could not be recorded, so it is not imported");
            if is_announced {
                workspace.give_up(asset_id);
            }
            let next = seen_size(&decided, path);
            if let Some(found) = volume_trouble(workspace.root(), &e.to_string(), next) {
                halted = Some(ImportStop::from(found).into());
                break;
            }
            outcomes.push(StreamedOutcome {
                asset_id: None,
                source_path: path.clone(),
                state: StreamedState::ImportFailed(crate::import::executor::unrecorded(
                    workspace.root(),
                    &e,
                )),
                left_out: Vec::new(),
                capture_source: None,
                attributes: Vec::new(),
            });
            continue;
        }
        let imported = match workspace.import_read_streaming(
            asset_id,
            album_id,
            path,
            SignedImportOptions {
                move_source,
                defer_source_release: true,
                stack: membership,
                attached_to: photo.map(|(id, _)| id),
                enrichment,
                staged_copy: copies.are_staged(),
                cull: crate::import::executor::cull_of(config, photo.is_some()),
                hidden: false,
                new_album,
                // The original leaves this device once it is uploaded, so there is no later.
                previews: Previews::Now,
            },
            read,
            is_announced,
        ) {
            Ok(i) => i,
            Err(e) => {
                if workspace.may_be_kept(&asset_id) {
                    record.leave_open();
                } else {
                    record.failed(asset_id, e.to_string());
                }
                if let Some(asset) = workspace.asset(&asset_id) {
                    // Its files are in the library, so what follows takes it for imported.
                    decider.made(asset_id, Some(asset.sidecar.hash));
                    copies.imported(decision, path, asset_id);
                    held.imported(path, asset_id);
                }
                let next = seen_size(&decided, path);
                if let Some(found) = trouble_behind(&e, workspace.root(), next) {
                    halted = Some(ImportStop::from(found).into());
                    break;
                }
                // As in the bulk executor: the next file must not get the same place in the stack.
                if role != MemberRole::Sidecar && workspace.asset(&asset_id).is_some() {
                    imported_members.push((asset_id.to_string(), role));
                }
                outcomes.push(StreamedOutcome {
                    asset_id: None,
                    source_path: path.clone(),
                    state: StreamedState::ImportFailed(e.to_string()),
                    left_out: Vec::new(),
                    capture_source: None,
                    attributes: Vec::new(),
                });
                continue;
            }
        };
        let hash = workspace.asset(&asset_id).map(|a| a.sidecar.hash);
        decider.made(asset_id, hash);
        record.imported(asset_id, hash);
        on_event(StreamingEvent::Imported {
            asset_id: imported.asset_id,
            source: path.clone(),
        });
        copies.imported(decision, path, imported.asset_id);
        held.imported(path, imported.asset_id);
        if role != MemberRole::Sidecar {
            imported_members.push((imported.asset_id.to_string(), role));
        }

        // Before the release, which can delete a source that is moved.
        let attributes = if copies.are_staged() {
            Vec::new()
        } else {
            attributes::names_at(path)
        };

        // 2. Upload the bundle. A halt pauses the window: the imported bytes stay local and no
        //    further source files are admitted.
        if let Err(halt) = uploader.upload(workspace, &imported) {
            tracing::warn!(asset = %imported.asset_id, ?halt, "streaming upload paused the window");
            outcomes.push(StreamedOutcome {
                asset_id: Some(imported.asset_id),
                source_path: path.clone(),
                state: StreamedState::UploadHalted,
                left_out: imported.left_out,
                capture_source: photo.is_none().then_some(imported.capture_source),
                attributes,
            });
            halted = Some(halt.into());
            break;
        }

        // 3–4. Gate on durability + custody, then release the local original (and Move source)
        //       only on a Release decision — the verify-before-destroy rule per asset.
        let state = release_after_verify(workspace, verifier, &imported, on_event)?;
        outcomes.push(StreamedOutcome {
            asset_id: Some(imported.asset_id),
            source_path: path.clone(),
            state,
            left_out: imported.left_out,
            capture_source: photo.is_none().then_some(imported.capture_source),
            attributes,
        });
    }

    // Persist the stack grouping once its members exist in the index, whether or not the window
    // stopped part way: the member files still to come join it on the next run.
    if let Some((stack_id, _)) = stack
        && !imported_members.is_empty()
    {
        crate::import::executor::persist_stack(
            workspace,
            candidate,
            &stack_id.to_string(),
            &imported_members,
        )
        .map_err(|e| StreamingError::Db(e.to_string()))?;
    }
    if stack.is_none() {
        crate::import::executor::join_held_members(
            workspace,
            candidate,
            &mut held,
            &imported_members,
        )
        .map_err(|e| StreamingError::Db(e.to_string()))?;
    }
    not_joined.append(&mut held.not_joined);

    Ok(match halted {
        Some(reason) => CandidateFlow::Halt(reason, outcomes),
        None => CandidateFlow::Done(outcomes),
    })
}

/// Run the release gate for a just-uploaded asset and act on it: on `Release`, delete the local
/// original ([`Workspace::release_streamed_original`]), after which it is a server-only asset; on
/// `Retain`, leave it in place and listed for the next run. A Move-mode source is released through
/// [`Workspace::release_move_source`], which reads it and the local original back against the
/// signed hash before the gate; the local original then goes through the gate too.
fn release_after_verify<V: StorageVerifier>(
    workspace: &mut Workspace,
    verifier: &V,
    imported: &StreamedImport,
    on_event: &impl Fn(StreamingEvent),
) -> Result<StreamedState, StreamingError> {
    // A Move source goes through the one Move-release path, before the local original is
    // touched: both copies are read back against the signed hash, then the gate decides, and
    // the source is deleted only on `Release`. A source that fails the read-back keeps the
    // local original too — it is then the one copy known to be intact.
    let source_decision = match &imported.move_source {
        Some(src) => workspace
            .release_move_source(verifier, imported.asset_id, src)
            .map_err(|e| StreamingError::Import(e.to_string()))?,
        None => ReleaseDecision::Release,
    };
    let decision = match source_decision {
        ReleaseDecision::Release => workspace
            .release_streamed_original(verifier, imported.asset_id)
            .map_err(|e| StreamingError::Import(e.to_string()))?,
        kept @ ReleaseDecision::Retain(_) => kept,
    };

    match decision {
        ReleaseDecision::Release => {
            on_event(StreamingEvent::Released {
                asset_id: imported.asset_id,
            });
            Ok(StreamedState::Released)
        }
        ReleaseDecision::Retain(reason) => {
            on_event(StreamingEvent::Retained {
                asset_id: imported.asset_id,
                reason: reason.clone(),
            });
            Ok(StreamedState::Retained(reason))
        }
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
pub(crate) mod tests;

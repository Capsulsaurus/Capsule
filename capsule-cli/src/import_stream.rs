//! `capsule import --stream`: an import for a device with no room for the whole of it (SSoT:
//! import/pipeline § Import-Upload Streaming Mode).
//!
//! The window itself is [`execute_streaming`]; this module gives it the server. Each file is
//! imported, pushed exactly as `capsule push` pushes it, confirmed as the Move release confirms
//! it, and only then is the local original released. The window is synchronous and the network is
//! not, so the window runs on a blocking section of a multi-thread runtime.

use std::cell::RefCell;
use std::path::PathBuf;

use capsule_core::crypto::hash::Hash32;
use capsule_library::import::{
    AssetUploader, CancellationToken, ImportActionPlan, ImportConfig, ImportOutcome,
    SourceMetadataIndex, StreamHalt, StreamedState, StreamingError, StreamingEvent,
    StreamingOptions, StreamingReport, UploadHalt, execute_streaming,
};
use capsule_library::library::{StorageVerdict, StorageVerifier, VerifierError};
use capsule_library::lifecycle::{StreamedImport, Workspace};
use capsule_sdk::auth::Session;
use capsule_sdk::verify::{CustodyVerifier, HeldRelease, ReleaseCoordinator};
use serde::Serialize;
use thiserror::Error;
use tokio::runtime::Handle;
use uuid::Uuid;

use crate::remote::{
    self, AssetPushStatus, MoveReleaseSummary, MovedSource, PushOptions, PushRun, RemoteConfig,
    RemoteError,
};
use crate::session::SessionStore;

/// Free space a streaming import leaves alone, beyond the file in flight: its derivatives, its
/// metadata and the catalog's journal are written beside it.
pub const HEADROOM_MARGIN: u64 = 256 * 1024 * 1024;

/// Why a streaming import did not run. Nothing has been imported when one is returned, except
/// under [`Window`](Self::Window)'s index failures.
#[derive(Debug, Error)]
pub enum StreamImportError {
    /// The server could not be used: no session, or its keys cannot be fetched.
    #[error(transparent)]
    Remote(#[from] RemoteError),
    /// The window refused to start, or the library failed under it.
    #[error(transparent)]
    Window(#[from] StreamingError),
}

/// Where one source file of a streaming import ended up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamFileStatus {
    /// The server holds it and the local original was released.
    Released,
    /// Imported and uploaded; the local original stays until the server confirms it.
    Retained,
    /// Imported; its upload stopped and the run paused.
    UploadPaused,
    /// The library already holds these bytes.
    Duplicate,
    /// It could not be read or committed.
    Failed,
    /// An exporter's sidecar with no file to pair.
    SidecarWithoutPair,
}

/// One source file's line of the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StreamFileOutcome {
    /// The source path.
    pub path: String,
    /// Where it ended up.
    pub status: StreamFileStatus,
    /// The asset that holds it, when one does.
    pub asset_id: Option<String>,
    /// Why it was kept, paused or failed.
    pub reason: Option<String>,
}

/// Why a run stopped before the last file. The same command goes on from there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StreamPause {
    /// `disconnected`, `quota_exhausted`, `transport` or `cancelled`.
    pub kind: &'static str,
    /// The English detail, when there is one.
    pub detail: Option<String>,
}

impl From<&StreamHalt> for StreamPause {
    fn from(halt: &StreamHalt) -> Self {
        let (kind, detail) = match halt {
            StreamHalt::Disconnected(detail) => ("disconnected", Some(detail.clone())),
            StreamHalt::QuotaExhausted => ("quota_exhausted", None),
            StreamHalt::Transport(detail) => ("transport", Some(detail.clone())),
            StreamHalt::Cancelled => ("cancelled", None),
        };
        Self { kind, detail }
    }
}

/// What a `capsule import --stream` run did: the document `--json` prints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StreamImportReport {
    /// Files imported, uploaded, confirmed and released.
    pub released: usize,
    /// Files imported whose local original stays: not confirmed yet, or the upload paused.
    pub retained: usize,
    /// Files the library already held.
    pub duplicates: usize,
    /// Files that could not be read or committed.
    pub errors: usize,
    /// Exporter sidecars that describe no file of the export.
    pub sidecars_without_pair: usize,
    /// Set when the run paused before the last file.
    pub paused: Option<StreamPause>,
    /// One entry per source file the run reached, sorted by path.
    pub outcomes: Vec<StreamFileOutcome>,
    /// With `--move`, what became of the sources the library already held before this run.
    pub moved_duplicates: Option<MoveReleaseSummary>,
}

impl StreamImportReport {
    fn new(plan: &ImportActionPlan, run: &StreamingReport) -> Self {
        // The planner's own skips, which carry the reason the window's report leaves out.
        let settled = crate::import_report::skipped_by_plan(plan);
        let mut outcomes: Vec<StreamFileOutcome> = settled
            .outcomes
            .iter()
            .map(|(path, outcome)| {
                let (status, asset_id, reason) = match outcome {
                    ImportOutcome::DuplicateSkipped { existing_uuid } => (
                        StreamFileStatus::Duplicate,
                        Some(existing_uuid.clone()),
                        None,
                    ),
                    ImportOutcome::SidecarWithoutPair => {
                        (StreamFileStatus::SidecarWithoutPair, None, None)
                    }
                    ImportOutcome::CorruptUnreadable(reason)
                    | ImportOutcome::PermissionDenied(reason) => {
                        (StreamFileStatus::Failed, None, Some(reason.clone()))
                    }
                    other => (StreamFileStatus::Failed, None, Some(format!("{other:?}"))),
                };
                StreamFileOutcome {
                    path: path.display().to_string(),
                    status,
                    asset_id,
                    reason,
                }
            })
            .collect();
        let detail = run
            .halted
            .as_ref()
            .and_then(|h| StreamPause::from(h).detail);
        outcomes.extend(run.outcomes.iter().filter_map(|o| {
            let (status, reason) = match &o.state {
                StreamedState::Skipped => return None,
                StreamedState::Released => (StreamFileStatus::Released, None),
                StreamedState::Retained(reason) => {
                    (StreamFileStatus::Retained, Some(reason.as_str().to_owned()))
                }
                StreamedState::UploadHalted => (StreamFileStatus::UploadPaused, detail.clone()),
                StreamedState::ImportFailed(reason) => {
                    (StreamFileStatus::Failed, Some(reason.clone()))
                }
            };
            Some(StreamFileOutcome {
                path: o.source_path.display().to_string(),
                status,
                asset_id: o.asset_id.map(|id| id.to_string()),
                reason,
            })
        }));
        outcomes.sort_by(|a, b| a.path.cmp(&b.path));
        let count =
            |wanted: StreamFileStatus| outcomes.iter().filter(|o| o.status == wanted).count();
        Self {
            released: count(StreamFileStatus::Released),
            retained: count(StreamFileStatus::Retained) + count(StreamFileStatus::UploadPaused),
            duplicates: count(StreamFileStatus::Duplicate),
            errors: count(StreamFileStatus::Failed),
            sidecars_without_pair: count(StreamFileStatus::SidecarWithoutPair),
            paused: run.halted.as_ref().map(StreamPause::from),
            outcomes,
            moved_duplicates: None,
        }
    }

    /// Why the command exits non-zero: the run paused, or a file failed. A file merely kept is
    /// neither, because the next run releases it.
    #[must_use]
    pub fn failed_run_reason(&self) -> Option<String> {
        if let Some(pause) = &self.paused {
            return Some(format!(
                "the import paused ({}{}); run the same command again to go on",
                pause.kind,
                pause.detail.as_deref().map_or_default(|d| format!(": {d}"))
            ));
        }
        (self.errors > 0).then(|| format!("{} file(s) could not be imported", self.errors))
    }
}

/// The closing line a person reads.
#[must_use]
pub fn summary_line(report: &StreamImportReport) -> String {
    format!(
        "Done: {} imported and released, {} kept on this device, {} duplicate(s), {} error(s).",
        report.released, report.retained, report.duplicates, report.errors
    )
}

/// The server behind the window: pushes the file in flight, then answers the release gate from
/// what the server said about exactly that asset.
struct ServerLink<'a> {
    runtime: Handle,
    remote: &'a RemoteConfig,
    store: &'a SessionStore,
    session: Session,
    options: PushOptions,
    coordinator: ReleaseCoordinator,
    custody: RefCell<Option<CustodyVerifier>>,
}

impl AssetUploader for ServerLink<'_> {
    fn upload(
        &self,
        workspace: &mut Workspace,
        imported: &StreamedImport,
    ) -> Result<(), UploadHalt> {
        self.custody.replace(None);
        self.runtime.block_on(async {
            // The asset was created a moment ago, so the feed cannot list it: `force` spares
            // reading the whole feed for every file. A blob the server does hold still merges.
            let options = PushOptions {
                force: true,
                ..self.options
            };
            let run = PushRun {
                assets: Some(vec![imported.asset_id]),
                ..PushRun::default()
            };
            let pushed =
                remote::push_with(self.remote, workspace, self.session.clone(), options, run).await;
            // A refresh rotates the token, and a long import outlives several.
            remote::checkpoint(self.store, &self.session).await;
            let summary = pushed.map_err(|error| UploadHalt::Disconnected(error.to_string()))?;
            if let Some(failed) = summary
                .outcomes
                .iter()
                .find(|o| o.status == AssetPushStatus::Failed)
            {
                let error = failed.error.as_ref();
                let quota = error
                    .and_then(|e| e.code.as_deref())
                    .is_some_and(|code| code == capsule_i18n::error_codes::QUOTA_EXCEEDED);
                return Err(if quota {
                    UploadHalt::QuotaExhausted
                } else {
                    UploadHalt::Transport(
                        error.map_or_else(|| "the upload failed".to_owned(), |e| e.message.clone()),
                    )
                });
            }
            if let Some(asset) = workspace.asset(&imported.asset_id) {
                let held = [HeldRelease::for_head(asset)];
                self.custody
                    .replace(Some(self.coordinator.resolve_custody(&held).await));
            }
            Ok(())
        })
    }
}

impl ServerLink<'_> {
    fn custody<T>(
        &self,
        ask: impl FnOnce(&CustodyVerifier) -> Result<T, VerifierError>,
    ) -> Result<T, VerifierError> {
        self.custody.borrow().as_ref().map_or_else(
            || {
                Err(VerifierError::Transport(
                    "the server was not asked".to_owned(),
                ))
            },
            ask,
        )
    }
}

impl StorageVerifier for ServerLink<'_> {
    fn verify(&self, asset: Uuid, blobs: &[Hash32]) -> Result<StorageVerdict, VerifierError> {
        self.custody(|c| c.verify(asset, blobs))
    }

    fn receipt_verified(&self, asset: Uuid, blobs: &[Hash32]) -> Result<bool, VerifierError> {
        self.custody(|c| c.receipt_verified(asset, blobs))
    }
}

/// Everything a run needs beside the library.
#[derive(Debug)]
pub struct StreamRun<'a> {
    /// The confirmed plan.
    pub plan: &'a ImportActionPlan,
    /// Its configuration.
    pub config: &'a ImportConfig,
    /// The exporter's metadata, for a provider's export.
    pub source: &'a SourceMetadataIndex,
    /// How the pushes behave.
    pub options: PushOptions,
}

/// Import `run.plan` into `workspace` one file at a time, releasing each local original once the
/// server confirms it.
///
/// The server is asked before anything is imported: with no session, or no attestation keys, the
/// run ends with the library as it was. Assets an earlier run imported and could not upload are
/// pushed first, which is how a paused run goes on.
///
/// Must run on a multi-thread runtime: the window blocks its thread while the network works.
///
/// # Errors
///
/// [`StreamImportError`]. A paused window is not one: it is [`StreamImportReport::paused`].
#[tracing::instrument(skip_all, fields(endpoint = %remote.upload_endpoint, to_import = run.plan.counts.to_import))]
pub async fn stream_import(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
    run: StreamRun<'_>,
    on_event: impl Fn(StreamingEvent),
) -> Result<StreamImportReport, StreamImportError> {
    let session = remote::resume_session(remote, store).await?;
    let outcome = stream_with(remote, store, session.clone(), workspace, &run, on_event).await;
    remote::checkpoint(store, &session).await;
    outcome
}

async fn stream_with(
    remote: &RemoteConfig,
    store: &SessionStore,
    session: Session,
    workspace: &mut Workspace,
    run: &StreamRun<'_>,
    on_event: impl Fn(StreamingEvent),
) -> Result<StreamImportReport, StreamImportError> {
    let verify = remote::storage_verify_client(remote, session.clone());
    let keys = remote::pinned_attestation_keys(remote, workspace, &verify).await?;
    let left_over = remote::push_with(
        remote,
        workspace,
        session.clone(),
        run.options,
        PushRun::default(),
    )
    .await?;
    tracing::info!(
        assets = left_over.assets,
        pushed = left_over.pushed_assets,
        failed = left_over.failed_assets,
        "stream import: assets of earlier runs pushed first"
    );

    let link = ServerLink {
        runtime: Handle::current(),
        remote,
        store,
        session: session.clone(),
        options: run.options,
        coordinator: ReleaseCoordinator::new(verify, keys),
        custody: RefCell::new(None),
    };
    let window = tokio::task::block_in_place(|| {
        execute_streaming(
            run.plan,
            workspace,
            StreamingOptions {
                config: run.config,
                source: run.source,
                uploader: &link,
                verifier: &link,
                headroom_margin: HEADROOM_MARGIN,
                cancel: &CancellationToken::new(),
            },
            on_event,
        )
    })?;
    let mut report = StreamImportReport::new(run.plan, &window);

    // A Move source the library already held was never the window's to release.
    if run.config.import_mode == capsule_core::domain::ImportMode::Move {
        let held: Vec<MovedSource> = crate::import_report::skipped_by_plan(run.plan)
            .held_sources()
            .into_iter()
            .map(|(source, asset_id): (PathBuf, Uuid)| MovedSource { source, asset_id })
            .collect();
        if !held.is_empty() {
            report.moved_duplicates =
                Some(remote::release_moved_with(remote, workspace, session, &held).await?);
        }
    }
    tracing::info!(
        released = report.released,
        retained = report.retained,
        paused = report.paused.is_some(),
        "stream import: finished"
    );
    Ok(report)
}

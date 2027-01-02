//! `capsule import --stream`: an import for a device with no room for the whole of it (SSoT:
//! import/pipeline § Import-Upload Streaming Mode).
//!
//! The window itself is [`execute_streaming`]; this module gives it the server. Each file is
//! imported, pushed exactly as `capsule push` pushes it, confirmed as the Move release confirms
//! it, and only then is the local original released. The window is synchronous and the network is
//! not, so the window runs on a blocking section of a multi-thread runtime.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;

use capsule_core::crypto::hash::Hash32;
use capsule_core::sidecar::CaptureSource;
use capsule_library::import::{
    AssetUploader, CancellationToken, DamagedFile, EmptyFile, ImportActionPlan, ImportConfig,
    ImportOutcome, SourceMetadataIndex, StreamHalt, StreamedState, StreamingError, StreamingEvent,
    StreamingOptions, StreamingReport, UploadHalt, execute_streaming, way_past,
};
use capsule_library::library::{ReleaseDecision, StorageVerdict, StorageVerifier, VerifierError};
use capsule_library::lifecycle::{LifecycleError, StreamedImport, Workspace};
use capsule_sdk::auth::Session;
use capsule_sdk::events::TransferEvents;
use capsule_sdk::verify::{CustodyVerifier, HeldRelease, ReleaseCoordinator};
use serde::Serialize;
use thiserror::Error;
use tokio::runtime::Handle;
use uuid::Uuid;

use crate::import_report::facts::Facts;
use crate::import_report::folders::{Filed, FolderReport};
use crate::import_report::{
    DamagedFileLine, IN_THE_RECORD, IN_TRASH, NotJoinedFile, TextLeft, damaged_files,
    damaged_sentence, empty_sentence, not_joined_sentences, original_lost, say_apart,
    say_attributes, say_copies, say_damaged, say_empty, say_in_trash, say_lost_before,
    say_not_checked, say_put_back, say_set_aside, say_stand_in_dates, say_text_left,
};
use crate::remote::{
    self, AssetPushStatus, MoveReleaseSummary, MovedSource, PushOptions, PushRun, RemoteConfig,
    RemoteError,
};
use crate::server_wait;
use crate::session::SessionStore;

/// Free space a streaming import leaves alone, beyond the file in flight: its derivatives, its
/// metadata and the catalog's journal are written beside it.
pub const HEADROOM_MARGIN: u64 = 256 * 1024 * 1024;

/// Why a streaming import has no report. Under [`Remote`](Self::Remote) nothing was imported.
/// Under [`Window`](Self::Window) the files before the one the library failed at may have been:
/// they are in the library, and the next run goes on from them.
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
    /// The library already holds these bytes, or the source has them twice. `asset_id` names the
    /// asset that has them.
    Duplicate,
    /// The library has these bytes only in its trash, as the asset that `asset_id` names, and they go
    /// when the trash is emptied. The file stays where it is, also with `--move`.
    DuplicateInTrash,
    /// The library knew the photo and had lost its original, which a copy of this file now is.
    OriginalPutBack,
    /// The library has lost its original of the photo, and this file did not take its place.
    OriginalLost,
    /// It could not be read or committed.
    Failed,
    /// An exporter's sidecar with no file to pair.
    SidecarWithoutPair,
    /// Left out because `--exclude` said so.
    Excluded,
    /// A symbolic link to a folder. Nothing behind it was looked at.
    LinkNotFollowed,
    /// It has no bytes, or only zero bytes, and is probably a failed copy. It stays where it is.
    Empty,
    /// A sidecar of such a file, which stays beside it.
    BesideEmpty,
    /// It has no bytes, and is no photo or video by its name. It stays where it is.
    OtherEmpty,
    /// A photo or video that is damaged. It stays where it is.
    Damaged,
    /// A sidecar of such a file, which stays beside it.
    BesideDamaged,
}

/// The status and the reason of a file that is empty or belongs to one that is.
fn empty(why: &EmptyFile) -> (StreamFileStatus, Option<String>) {
    let status = match why {
        EmptyFile::NoBytes | EmptyFile::OnlyZeros(_) => StreamFileStatus::Empty,
        EmptyFile::Beside(_) => StreamFileStatus::BesideEmpty,
        EmptyFile::OtherNoBytes => StreamFileStatus::OtherEmpty,
    };
    (status, Some(why.to_string()))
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
    /// What the file carries and the library did not take, named as in the report of an import
    /// without `--stream`.
    pub not_taken: Vec<&'static str>,
    /// For an imported file, what its capture time was taken from, as in the report of an import
    /// without `--stream`.
    pub capture_source: Option<CaptureSource>,
    /// The names of the extended attributes that the library does not have, as in the report of an
    /// import without `--stream`.
    pub attributes_not_taken: Vec<String>,
}

impl StreamFileOutcome {
    /// It in a line of the kept report.
    pub(crate) fn line(&self) -> String {
        let status = serde_json::to_value(self.status).unwrap_or_default();
        let status = status.as_str().unwrap_or_default().replace('_', " ");
        let reason = self.reason.as_deref();
        let reason = reason.map_or_default(|reason| format!(" ({reason})"));
        format!("  {}: {status}{reason}", self.path)
    }
}

/// Why a run stopped before the last file. The same command goes on from there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StreamPause {
    /// `disconnected`, `quota_exhausted`, `transport`, `cancelled`, `source_gone`, `no_space`
    /// or `library_gone`.
    pub kind: &'static str,
    /// The English detail, when there is one. For `source_gone`, the path of the source, and for
    /// `library_gone` that of the library.
    pub detail: Option<String>,
    /// For `source_gone`, a file whose read failed, at or near the place where the source went away.
    /// If each run ends there, `--exclude` leaves it or its folder out.
    pub file: Option<String>,
}

impl From<&StreamHalt> for StreamPause {
    fn from(halt: &StreamHalt) -> Self {
        let (kind, detail) = match halt {
            StreamHalt::Disconnected(detail) => ("disconnected", Some(detail.clone())),
            StreamHalt::QuotaExhausted => ("quota_exhausted", None),
            StreamHalt::Transport(detail) => ("transport", Some(detail.clone())),
            StreamHalt::Cancelled => ("cancelled", None),
            StreamHalt::SourceGone(gone) => ("source_gone", Some(gone.0.display().to_string())),
            StreamHalt::LibraryGone(gone) => ("library_gone", Some(gone.0.display().to_string())),
            StreamHalt::NoSpace(space) => ("no_space", Some(space.to_string())),
        };
        let file = match halt {
            StreamHalt::SourceGone(gone) => gone.1.as_ref().map(|file| file.display().to_string()),
            _ => None,
        };
        Self { kind, detail, file }
    }
}

/// What a `capsule import --stream` run did: the document `--json` prints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StreamImportReport {
    /// Originals an earlier run had to keep, released by this one before its first file.
    pub released_earlier: usize,
    /// Originals an earlier run had to keep that the server still does not confirm.
    pub kept_earlier: usize,
    /// Files imported, uploaded, confirmed and released.
    pub released: usize,
    /// Files imported whose local original stays: not confirmed yet, or the upload paused.
    pub retained: usize,
    /// Files the library already held outside its trash, or that the source held twice.
    pub duplicates: usize,
    /// Files the library has only in its trash. They stay where they are and may be the last copies
    /// once the trash is emptied.
    pub duplicates_in_trash: usize,
    /// Files whose copy is now the original that the library had lost.
    pub originals_put_back: usize,
    /// Photos among the imported ones that the library had lost with all their files, so that they are
    /// new ones, without the album, the edits and the rating they had.
    pub lost_photos_imported: usize,
    /// Files that could not be read or committed, and those whose original the library lost and could
    /// not take from them.
    pub errors: usize,
    /// Files with no bytes, or with only zero bytes, counted as without `--stream`.
    pub empty: usize,
    /// Sidecars that stay beside such a file, because they belong to it.
    pub beside_empty: usize,
    /// Files with no bytes that are no photo or video by their name.
    pub other_empty: usize,
    /// Photos and videos that are damaged. They stay where they are.
    pub damaged: usize,
    /// Sidecars that stay beside such a file, because they belong to it.
    pub beside_damaged: usize,
    /// The damaged files, as in the report of an import without `--stream`.
    pub damaged_files: Vec<DamagedFileLine>,
    /// Imported photos and videos that could not be checked for damage.
    pub not_checked: usize,
    /// How many of them have each ending, in lower case.
    pub not_checked_kinds: BTreeMap<String, usize>,
    /// Exporter sidecars that describe no file of the export.
    pub sidecars_without_pair: usize,
    /// Files `--exclude` left out.
    pub excluded: usize,
    /// Symbolic links to folders, which are not followed.
    pub links_not_followed: usize,
    /// Imported files that have a caption, keyword, rating or place that was not all taken.
    pub text_not_taken: usize,
    /// Imported files with an XMP packet that was not read, counted as without `--stream`.
    pub xmp_not_read: usize,
    /// Imported files with extended attributes that the library does not have.
    pub attributes_not_taken: usize,
    /// Imported files dated by their file, counted as without `--stream`.
    pub dated_by_filesystem: usize,
    /// Imported files that got the time of the import, counted as without `--stream`.
    pub undated: usize,
    /// Set when the run paused before the last file.
    pub paused: Option<StreamPause>,
    /// Files that are in the library but not with the photo beside them, as without `--stream`.
    pub not_joined: Vec<NotJoinedFile>,
    /// Files were to be read and each failed as those of a dead disk do.
    pub nothing_read: bool,
    /// The file of the library that keeps this report for people, with every file of the run by name.
    pub report_file: Option<String>,
    /// The run it is kept under.
    #[serde(skip)]
    pub(crate) run_id: Option<Uuid>,
    #[serde(skip)]
    pub(crate) not_checked_files: Vec<PathBuf>,
    /// Which album each folder went into, for an import with `--folders-as-albums`.
    pub folder_albums: Option<FolderReport>,
    /// One entry per source file the run reached, sorted by path.
    pub outcomes: Vec<StreamFileOutcome>,
    /// With `--move`, what became of the sources the library already held before this run.
    pub moved_duplicates: Option<MoveReleaseSummary>,
    /// Why those sources were not looked at. They are kept, and the next run tries again.
    pub moved_duplicates_error: Option<String>,
}

impl StreamImportReport {
    fn new(plan: &ImportActionPlan, run: &StreamingReport) -> Self {
        // What the source read reports without importing it, which the window's report leaves out.
        let mut outcomes: Vec<StreamFileOutcome> = plan
            .notes
            .iter()
            .map(|(path, note)| {
                let (status, reason) = match ImportOutcome::from(note) {
                    ImportOutcome::SidecarWithoutPair { ambiguous } => (
                        StreamFileStatus::SidecarWithoutPair,
                        Some(crate::import_report::unpaired(ambiguous).to_owned()),
                    ),
                    ImportOutcome::Excluded => (StreamFileStatus::Excluded, None),
                    ImportOutcome::LinkNotFollowed => (
                        StreamFileStatus::LinkNotFollowed,
                        Some(crate::import_report::LINK_NOT_FOLLOWED.to_owned()),
                    ),
                    ImportOutcome::CorruptUnreadable(reason) => {
                        (StreamFileStatus::Failed, Some(reason))
                    }
                    other => (StreamFileStatus::Failed, Some(format!("{other:?}"))),
                };
                StreamFileOutcome {
                    path: path.display().to_string(),
                    status,
                    asset_id: None,
                    reason,
                    not_taken: Vec::new(),
                    capture_source: None,
                    attributes_not_taken: Vec::new(),
                }
            })
            .collect();
        let detail = run
            .halted
            .as_ref()
            .and_then(|h| StreamPause::from(h).detail);
        outcomes.extend(run.outcomes.iter().map(|o| {
            let (status, reason) = match &o.state {
                StreamedState::Duplicate => (StreamFileStatus::Duplicate, None),
                StreamedState::DuplicateInTrash => (
                    StreamFileStatus::DuplicateInTrash,
                    Some(IN_TRASH.to_owned()),
                ),
                StreamedState::Released => (StreamFileStatus::Released, None),
                StreamedState::Retained(reason) => {
                    (StreamFileStatus::Retained, Some(reason.as_str().to_owned()))
                }
                StreamedState::Empty(why) => empty(why),
                StreamedState::Damaged(why) => {
                    let status = match why {
                        DamagedFile::Itself(_) => StreamFileStatus::Damaged,
                        DamagedFile::Beside(_) => StreamFileStatus::BesideDamaged,
                    };
                    (status, Some(why.to_string()))
                }
                StreamedState::OriginalPutBack => (StreamFileStatus::OriginalPutBack, None),
                StreamedState::OriginalLost { why, needs_repair } => (
                    StreamFileStatus::OriginalLost,
                    Some(original_lost(&o.source_path, why, *needs_repair)),
                ),
                StreamedState::UploadHalted => (StreamFileStatus::UploadPaused, detail.clone()),
                StreamedState::ImportFailed(reason) => {
                    (StreamFileStatus::Failed, Some(reason.clone()))
                }
            };
            StreamFileOutcome {
                path: o.source_path.display().to_string(),
                status,
                asset_id: o.asset_id.map(|id| id.to_string()),
                reason,
                not_taken: o.left_out.iter().map(|what| what.as_str()).collect(),
                capture_source: o.capture_source,
                attributes_not_taken: o.attributes.clone(),
            }
        }));
        outcomes.sort_by(|a, b| a.path.cmp(&b.path));
        let text = TextLeft::of(outcomes.iter().map(|outcome| &outcome.not_taken[..]));
        let count =
            |wanted: StreamFileStatus| outcomes.iter().filter(|o| o.status == wanted).count();
        let dated_by = |source: CaptureSource| {
            let from_it = outcomes.iter().filter(|o| o.capture_source == Some(source));
            from_it.count()
        };
        Self {
            released_earlier: 0,
            kept_earlier: 0,
            released: count(StreamFileStatus::Released),
            retained: count(StreamFileStatus::Retained) + count(StreamFileStatus::UploadPaused),
            duplicates: count(StreamFileStatus::Duplicate),
            duplicates_in_trash: count(StreamFileStatus::DuplicateInTrash),
            originals_put_back: count(StreamFileStatus::OriginalPutBack),
            lost_photos_imported: run.lost_before,
            errors: count(StreamFileStatus::Failed) + count(StreamFileStatus::OriginalLost),
            empty: count(StreamFileStatus::Empty),
            beside_empty: count(StreamFileStatus::BesideEmpty),
            other_empty: count(StreamFileStatus::OtherEmpty),
            damaged: count(StreamFileStatus::Damaged),
            beside_damaged: count(StreamFileStatus::BesideDamaged),
            damaged_files: damaged_files(&run.damaged),
            not_checked: run.not_checked.values().sum(),
            not_checked_kinds: run.not_checked.clone(),
            sidecars_without_pair: count(StreamFileStatus::SidecarWithoutPair),
            excluded: count(StreamFileStatus::Excluded),
            links_not_followed: count(StreamFileStatus::LinkNotFollowed),
            text_not_taken: text.not_taken,
            xmp_not_read: text.not_read,
            attributes_not_taken: outcomes
                .iter()
                .filter(|outcome| !outcome.attributes_not_taken.is_empty())
                .count(),
            dated_by_filesystem: dated_by(CaptureSource::Filesystem),
            undated: dated_by(CaptureSource::ImportClock),
            paused: run.halted.as_ref().map(StreamPause::from),
            not_joined: run.not_joined.iter().map(Into::into).collect(),
            nothing_read: run.nothing_read,
            report_file: None,
            run_id: run.run_id,
            not_checked_files: run.not_checked_files.clone(),
            folder_albums: None,
            outcomes,
            moved_duplicates: None,
            moved_duplicates_error: None,
        }
    }

    /// What became of each file that is imported or a duplicate, for [`FolderReport`].
    pub(crate) fn filed(&self) -> Vec<(String, Filed)> {
        let filed = self.outcomes.iter().filter_map(|line| {
            let filed = match line.status {
                StreamFileStatus::Released
                | StreamFileStatus::Retained
                | StreamFileStatus::UploadPaused => Filed::Imported,
                StreamFileStatus::Duplicate | StreamFileStatus::OriginalPutBack => {
                    Filed::HeldBy(line.asset_id.as_deref()?.parse().ok()?)
                }
                _ => return None,
            };
            Some((line.path.clone(), filed))
        });
        filed.collect()
    }

    /// Add what became of the Move sources the library already held.
    fn note_held_sources(&mut self, released: Result<MoveReleaseSummary, RemoteError>) {
        match released {
            Ok(moved) => self.moved_duplicates = Some(moved),
            Err(error) => {
                tracing::warn!(%error, "stream import: the held sources were not released");
                self.moved_duplicates_error = Some(error.to_string());
            }
        }
    }

    /// Why the command exits non-zero: the run paused, a file failed, the sources already held
    /// were not looked at, or something the run was to release was kept. The next run releases
    /// what was kept.
    #[must_use]
    pub fn failed_run_reason(&self) -> Option<String> {
        if let Some(pause) = &self.paused {
            return Some(format!(
                "the import paused ({}{}); run the same command again to go on{}",
                pause.kind,
                pause.detail.as_deref().map_or_default(|d| format!(": {d}")),
                pause
                    .file
                    .as_deref()
                    .map_or_default(|file| way_past(file.as_ref()))
            ));
        }
        if self.errors > 0 {
            let failed = format!("{} file(s) could not be imported", self.errors);
            return Some(if self.nothing_read {
                format!("{failed}. {}", crate::import_report::NOTHING_READ)
            } else {
                failed
            });
        }
        if let Some(error) = &self.moved_duplicates_error {
            return Some(format!(
                "the sources the library already held were kept, because {error}"
            ));
        }
        if let Some(sentence) = empty_sentence(self.empty) {
            return Some(sentence);
        }
        if let Some(sentence) = damaged_sentence(self.damaged) {
            return Some(sentence);
        }
        let apart: Vec<String> = not_joined_sentences(&self.not_joined).collect();
        if !apart.is_empty() {
            return Some(apart.join(" "));
        }
        let kept = self.retained + self.kept_earlier;
        if kept > 0 {
            return Some(format!(
                "{kept} original(s) were kept on this device, because it could not be confirmed that \
                 releasing them is safe; the same command tries again"
            ));
        }
        self.moved_duplicates
            .as_ref()
            .filter(|moved| moved.kept > 0)
            .map(|moved| remote::kept_sources_line(moved.kept))
    }
}

/// The summary a person reads.
#[must_use]
pub fn summary_lines(report: &StreamImportReport) -> Vec<String> {
    let mut facts = Facts::default();
    facts.total(
        report.released,
        "file was imported, uploaded and released from this device",
        "files were imported, uploaded and released from this device",
    );
    facts.plain(
        report.released_earlier,
        "original of an earlier run was released",
        "originals of an earlier run were released",
    );
    say_copies(&mut facts, report.duplicates);
    say_put_back(&mut facts, report.originals_put_back);
    say_lost_before(&mut facts, report.lost_photos_imported);
    facts.plain(
        report.excluded,
        "was left out by --exclude",
        "were left out by --exclude",
    );
    say_not_checked(&mut facts, &report.not_checked_kinds);
    facts.attention(
        report.retained,
        "was imported and is kept on this device",
        "were imported and are kept on this device",
    );
    facts.attention(
        report.kept_earlier,
        "original of an earlier run is still kept",
        "originals of an earlier run are still kept",
    );
    facts.attention(
        report.errors,
        "could not be read or imported",
        "could not be read or imported",
    );
    let in_trash = report.outcomes.iter();
    let in_trash = in_trash.filter(|file| file.status == StreamFileStatus::DuplicateInTrash);
    say_in_trash(
        &mut facts,
        report.duplicates_in_trash,
        in_trash.map(|file| file.path.as_str()),
        IN_THE_RECORD,
    );
    say_empty(
        &mut facts,
        report.empty,
        report.beside_empty,
        report.other_empty,
        [],
        "",
    );
    say_damaged(&mut facts, report.damaged, report.beside_damaged, [], "");
    say_apart(&mut facts, &report.not_joined);
    say_set_aside(
        &mut facts,
        report.sidecars_without_pair,
        report.links_not_followed,
    );
    let text = TextLeft {
        not_taken: report.text_not_taken,
        not_read: report.xmp_not_read,
    };
    say_text_left(text, &mut facts);
    say_attributes(&mut facts, report.attributes_not_taken);
    say_stand_in_dates(&mut facts, report.dated_by_filesystem, report.undated);
    let ended = report.paused.is_none();
    let mut lines = vec![if ended { "Done:" } else { "Stopped:" }.to_owned()];
    lines.extend(facts.lines(ended));
    lines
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
    /// Where the custody checks publish their waits.
    events: TransferEvents,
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
                tell: Some(server_wait::on_stderr),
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
            self.ask_custody(workspace, &imported.asset_id).await;
            Ok(())
        })
    }
}

impl ServerLink<'_> {
    /// Ask the server what it holds of `asset_id`, for the gate to read.
    async fn ask_custody(&self, workspace: &Workspace, asset_id: &Uuid) {
        self.custody.replace(None);
        if let Some(asset) = workspace.asset(asset_id) {
            let held = [HeldRelease::for_head(asset)];
            let (custody, _) = server_wait::watch(
                &self.remote.sync_endpoint,
                &self.events,
                Some(server_wait::on_stderr),
                self.coordinator.resolve_custody(&held),
            )
            .await;
            self.custody.replace(Some(custody));
        }
    }

    /// Put every original an earlier run had to keep to the gate again, one at a time, so that a
    /// verdict is as fresh as in the window. How many were released and how many are still kept.
    fn release_earlier(&self, workspace: &Workspace) -> Result<(usize, usize), StreamImportError> {
        let failed = |error: LifecycleError| StreamingError::Import(error.to_string());
        let (mut released, mut kept) = (0, 0);
        for asset_id in workspace.unreleased_streamed().map_err(failed)? {
            self.runtime
                .block_on(self.ask_custody(workspace, &asset_id));
            let decision = workspace
                .release_streamed_original(self, asset_id)
                .map_err(failed)?;
            match decision {
                ReleaseDecision::Release => released += 1,
                ReleaseDecision::Retain(reason) => {
                    tracing::info!(%asset_id, ?reason, "stream import: an earlier original is still kept");
                    kept += 1;
                }
            }
        }
        Ok((released, kept))
    }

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
    /// Stops the run between two files.
    pub cancel: &'a CancellationToken,
}

/// Import `run.plan` into `workspace` one file at a time, releasing each local original once the
/// server confirms it.
///
/// The server is asked before anything is imported: with no session, or no attestation keys, the
/// run ends with the library as it was. Assets an earlier run imported and could not upload are
/// pushed first, and the originals it kept go through the release gate again, which is how a
/// paused run goes on.
///
/// Must run on a multi-thread runtime: the window blocks its thread while the network works.
///
/// # Errors
///
/// [`StreamImportError`]. A paused window is not one: it is [`StreamImportReport::paused`].
#[tracing::instrument(skip_all, fields(endpoint = %remote.upload_endpoint, candidates = run.plan.actions.len()))]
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
    let events = TransferEvents::default_channel();
    let verify = remote::storage_verify_client(remote, session.clone()).with_events(events.clone());
    let keys = remote::pinned_attestation_keys(remote, workspace, &verify).await?;
    let left_over = remote::push_with(
        remote,
        workspace,
        session.clone(),
        run.options,
        PushRun {
            tell: Some(server_wait::on_stderr),
            ..PushRun::default()
        },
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
        events,
        custody: RefCell::new(None),
    };
    // First, because they take up the room this run needs.
    let (released_earlier, kept_earlier) =
        tokio::task::block_in_place(|| link.release_earlier(workspace))?;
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
                cancel: run.cancel,
            },
            on_event,
        )
    })?;
    let mut report = StreamImportReport::new(run.plan, &window);
    report.released_earlier = released_earlier;
    report.kept_earlier = kept_earlier;

    // A Move source whose bytes were already held was never the window's to release.
    if run.config.import_mode == capsule_core::domain::ImportMode::Move {
        let held = held_move_sources(&window);
        if !held.is_empty() {
            // The window is done, so its report stands whatever happens here.
            report.note_held_sources(
                remote::release_moved_with(remote, workspace, session, &held).await,
            );
        }
    }
    tracing::info!(
        released_earlier,
        kept_earlier,
        released = report.released,
        retained = report.retained,
        paused = report.paused.is_some(),
        "stream import: finished"
    );
    Ok(report)
}

/// The sources whose bytes an asset already held when the window reached them: those the library
/// held before the run, and each second copy of a file the window imported.
fn held_move_sources(window: &StreamingReport) -> Vec<MovedSource> {
    let held = window.outcomes.iter();
    held.filter(|o| o.state == StreamedState::Duplicate)
        .filter_map(|o| {
            Some(MovedSource {
                source: o.source_path.clone(),
                asset_id: o.asset_id?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;

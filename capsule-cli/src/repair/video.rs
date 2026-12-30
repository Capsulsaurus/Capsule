//! `capsule repair video-info` — record what a video's container says, for videos imported before
//! import read it.
//!
//! ## The rule
//!
//! For every managed video ([`content_type`] `video/*`) whose sidecar has no `video` key, read the
//! container exactly as the importer does ([`read_video_info`]):
//!
//! - **A container that says something** makes the asset *affected*.
//! - **One that says nothing**, or that does not read, is skipped: an import today would leave the
//!   key absent too.
//! - **A video that has the key** is skipped before its original is opened. What a newer version
//!   recorded is then never replaced with what this one can read.
//! - **An original that cannot be read**, or is not as long as its signed record says, is reported as
//!   unreadable: what a damaged file says would be signed for good.
//! - **An original that is not on this device**, **a guest's drop**, whose container is a stranger's,
//!   and **an asset in trash** are each skipped and counted.
//!
//! ## The write
//!
//! Dry run is the default; `--apply` issues one signed `metadata-update` per affected asset through
//! [`Workspace::record_imported_video`], each an independent write: an interrupted run leaves every
//! completed asset right, and a re-run skips them. An asset that this version may not edit is
//! reported and the run goes on, because it would refuse on every run and hold up all after it. Any
//! other failure stops the run.
//!
//! [`content_type`]: capsule_core::sidecar::SidecarV1::content_type

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use capsule_core::media::video::read_video_info;
use capsule_core::sidecar::VideoInfo;
use capsule_library::lifecycle::{LifecycleError, Workspace};
use colored::Colorize as _;
use uuid::Uuid;

use super::{RepairError, RepairRequest};
use crate::show::VideoReport;

/// The verdicts over a whole library, each list in ascending asset-id order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Detection {
    /// How many videos were examined.
    pub scanned: usize,
    /// Videos without recorded facts, and what their originals say.
    pub affected: Vec<(Uuid, VideoInfo)>,
    /// Videos whose facts are recorded.
    pub recorded: usize,
    /// Videos whose container says nothing that is kept.
    pub without_facts: usize,
    /// Videos whose original could not be read, with the reason.
    pub unreadable: Vec<(Uuid, String)>,
    /// Videos whose original is not on this device.
    pub not_on_device: Vec<Uuid>,
    /// Videos that came through an upload link.
    pub from_guest: Vec<Uuid>,
    /// Videos in trash.
    pub trashed: Vec<Uuid>,
}

/// What one invocation did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoSummary {
    /// The detection the run acted on.
    pub detection: Detection,
    /// Whether `--apply` was given.
    pub applied: bool,
    /// The videos whose facts were recorded, in the order they were written. Empty on a dry run.
    pub corrected: Vec<Uuid>,
    /// The videos that this version may not edit, with the reason.
    pub refused: Vec<(Uuid, String)>,
    /// Whether `--limit` stopped the run before every affected video was tried.
    pub limit_reached: bool,
}

impl serde::Serialize for VideoSummary {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        document(self).serialize(serializer)
    }
}

/// A reader that keeps the first error it gives. [`read_video_info`] takes an error for the end of
/// the file, and would then report a duration that is too short.
struct Watched<R> {
    reader: R,
    failure: Arc<Mutex<Option<io::Error>>>,
}

impl<R: Read> Read for Watched<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buffer).map_err(|error| {
            let kind = error.kind();
            // `read_video_info` tries again after an interruption.
            if kind != io::ErrorKind::Interrupted {
                let mut failure = self.failure.lock().unwrap_or_else(PoisonError::into_inner);
                failure.get_or_insert(error);
            }
            kind.into()
        })
    }
}

impl<R: Seek> Seek for Watched<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        // A damaged container can name a place before the start. That is its fault, not the disk's.
        self.reader.seek(position)
    }
}

/// What the container in `reader` says, or the error that kept it from being read to its end.
fn read_facts<R>(reader: R) -> io::Result<Option<VideoInfo>>
where
    R: Read + Seek + Send + Sync + 'static,
{
    let failure = Arc::new(Mutex::new(None));
    let facts = read_video_info(Watched {
        reader,
        failure: Arc::clone(&failure),
    });
    let failed = failure
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    failed.map_or(Ok(facts), Err)
}

/// What the video at `original` says, which its signed record says is `size` bytes long.
#[tracing::instrument(level = "debug", skip_all, fields(original = %original.display()))]
fn read_original(original: &Path, size: u64) -> io::Result<Option<VideoInfo>> {
    let file = File::open(original)?;
    let found = file.metadata()?.len();
    if found != size {
        return Err(io::Error::other(format!(
            "it has {found} bytes, and {size} were imported"
        )));
    }
    read_facts(file)
}

/// Examine every managed video of `ws`.
#[tracing::instrument(skip_all)]
pub fn detect(ws: &Workspace) -> Detection {
    let mut detection = Detection::default();
    for id in ws.asset_ids() {
        let Some(asset) = ws.asset(&id) else {
            continue;
        };
        if !asset.sidecar.content_type.starts_with("video/") {
            continue;
        }
        detection.scanned += 1;
        if asset.sidecar.video.is_some() {
            detection.recorded += 1;
        } else if ws.is_trashed(&id) {
            detection.trashed.push(id);
        } else if asset.is_from_guest() {
            detection.from_guest.push(id);
        } else if !ws.has_original(&id) {
            detection.not_on_device.push(id);
        } else if let (Some(original), Some(head)) =
            (ws.original_path(&id), asset.chain.records().last())
        {
            match read_original(&original, head.manifest.core.plaintext_size) {
                Ok(Some(video)) => {
                    tracing::debug!(asset_id = %id, ?video, "repair: video facts are missing");
                    detection.affected.push((id, video));
                }
                Ok(None) => detection.without_facts += 1,
                Err(error) => {
                    tracing::warn!(asset_id = %id, %error, "repair: video unreadable");
                    detection.unreadable.push((id, error.to_string()));
                }
            }
        }
    }
    tracing::info!(
        scanned = detection.scanned,
        affected = detection.affected.len(),
        recorded = detection.recorded,
        without_facts = detection.without_facts,
        unreadable = detection.unreadable.len(),
        not_on_device = detection.not_on_device.len(),
        from_guest = detection.from_guest.len(),
        trashed = detection.trashed.len(),
        "repair: video-info detection complete"
    );
    detection
}

/// Detect, then (with `--apply`) record what was found.
///
/// # Errors
///
/// [`RepairError::Lifecycle`] when a write fails for another reason than that the asset may not be
/// edited here, by this version, where its files are or as its sealed metadata is. What was written
/// before it stays.
#[tracing::instrument(skip(ws))]
pub fn run(ws: &mut Workspace, request: RepairRequest) -> Result<VideoSummary, RepairError> {
    let mut summary = VideoSummary {
        detection: detect(ws),
        applied: request.apply,
        ..Default::default()
    };
    if !request.apply {
        return Ok(summary);
    }
    for (asset_id, video) in &summary.detection.affected {
        // One that was refused does not count, or a few of them would use up the limit on each run.
        if request
            .limit
            .is_some_and(|limit| summary.corrected.len() >= limit)
        {
            summary.limit_reached = true;
            break;
        }
        match ws.record_imported_video(asset_id, video.clone()) {
            Ok(()) => summary.corrected.push(*asset_id),
            Err(
                error @ (LifecycleError::NewerVersion(_)
                | LifecycleError::AlbumReadOnly(_)
                | LifecycleError::FilesElsewhere { .. }
                | LifecycleError::FilesTwice { .. }
                | LifecycleError::MetadataChanged { .. }),
            ) => {
                tracing::warn!(%asset_id, %error, "repair: the video may not be edited; left as it is");
                summary.refused.push((*asset_id, error.to_string()));
            }
            Err(error) => {
                return Err(RepairError::Lifecycle {
                    asset_id: *asset_id,
                    detail: error.to_string(),
                });
            }
        }
    }
    tracing::info!(
        corrected = summary.corrected.len(),
        refused = summary.refused.len(),
        limit_reached = summary.limit_reached,
        "repair: video facts recorded"
    );
    Ok(summary)
}

/// What `capsule repair video-info --json` prints.
fn document(summary: &VideoSummary) -> serde_json::Value {
    let found = &summary.detection;
    let affected: Vec<_> = found
        .affected
        .iter()
        .map(|(id, video)| serde_json::json!({ "asset_id": id, "video": VideoReport::from(video) }))
        .collect();
    let with_reasons = |failed: &[(Uuid, String)]| -> Vec<serde_json::Value> {
        failed
            .iter()
            .map(|(id, reason)| serde_json::json!({ "asset_id": id, "error": reason }))
            .collect()
    };
    serde_json::json!({
        "applied": summary.applied,
        "scanned": found.scanned,
        "already_recorded": found.recorded,
        "without_facts": found.without_facts,
        "affected": affected,
        "unreadable": with_reasons(&found.unreadable),
        "not_on_device": found.not_on_device,
        "from_guest": found.from_guest,
        "in_trash": found.trashed,
        "corrected": summary.corrected,
        "refused": with_reasons(&summary.refused),
        "limit_reached": summary.limit_reached,
    })
}

/// What a container says, on one line.
fn describe(video: &VideoInfo) -> String {
    let facts = [
        video.codec.clone(),
        video.frame_rate.map(|[n, d]| format!("{n}/{d} fps")),
        video.duration_ms.map(|ms| format!("{ms} ms")),
    ];
    facts.into_iter().flatten().collect::<Vec<_>>().join(", ")
}

/// The line a run that found nothing to record prints.
const NOTHING_TO_RECORD: &str = "No video here lacks what its original says; nothing to repair.";

/// Render the run as the lines `capsule repair video-info` prints.
#[must_use]
pub fn render(summary: &VideoSummary) -> String {
    let found = &summary.detection;
    let mut lines = vec![
        format!("Checked {} video(s).", found.scanned)
            .cyan()
            .to_string(),
    ];
    if !summary.applied {
        lines.push(
            "Dry run: nothing was written. Re-run with --apply to record what is missing."
                .yellow()
                .to_string(),
        );
    }
    for (id, video) in &found.affected {
        lines.push(format!("  {id}: {}", describe(video)));
    }
    for (id, reason) in &found.unreadable {
        let line = format!("  {id}: original could not be read ({reason}); skipped");
        lines.push(line.red().to_string());
    }
    for (id, reason) in &summary.refused {
        let line = format!("  {id}: could not be changed ({reason}); skipped");
        lines.push(line.red().to_string());
    }
    for id in &summary.corrected {
        lines.push(format!("  {id}: recorded").green().to_string());
    }
    if summary.limit_reached {
        let line = format!(
            "Stopped after {} video(s) because of --limit; re-run to continue.",
            summary.corrected.len()
        );
        lines.push(line.yellow().to_string());
    }
    if found.affected.is_empty() && found.unreadable.is_empty() {
        lines.push(NOTHING_TO_RECORD.green().to_string());
    }
    lines.push(format!(
        "Video-info repair: {} affected, {} recorded now, {} recorded before, {} whose file says \
         nothing, {} unreadable, {} not on this device, {} from an upload link, {} in trash.",
        found.affected.len(),
        summary.corrected.len(),
        found.recorded,
        found.without_facts,
        found.unreadable.len(),
        found.not_on_device.len(),
        found.from_guest.len(),
        found.trashed.len(),
    ));
    lines.push(String::new());
    lines.join("\n")
}

#[cfg(test)]
mod tests;

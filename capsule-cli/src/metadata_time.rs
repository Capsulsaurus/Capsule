//! `capsule metadata time`: correct the capture time of many assets as one batch, preview it, and
//! undo it.

use std::collections::HashSet;
use std::fmt::Write as _;

use capsule_core::domain::CaptureTime;
use capsule_library::lifecycle::time_batch::{TimeChange, TimeCorrection};
use capsule_library::lifecycle::{LifecycleError, Workspace};
use jiff::civil::DateTime;
use jiff::tz::{Offset, TimeZone};
use jiff::{SignedDuration, Span, SpanRelativeTo};
use serde::Serialize;
use thiserror::Error;
use uuid::Uuid;

use crate::show::{self, ShowError};

/// Parse a signed duration: `1h 30m`, `-2h`, `-1d` (a day is 24 hours).
///
/// # Errors
///
/// The reason, for clap.
pub fn parse_shift(text: &str) -> Result<SignedDuration, String> {
    let span: Span = text.parse().map_err(|e: jiff::Error| e.to_string())?;
    span.to_duration(SpanRelativeTo::days_are_24_hours())
        .map_err(|_| "months and years have no fixed length: give weeks, days or hours".to_owned())
}

/// Parse an offset (`+09:00`, `-7`) or an IANA time zone.
///
/// # Errors
///
/// The reason, for clap.
pub fn parse_zone(text: &str) -> Result<TimeZone, String> {
    if text.starts_with(['+', '-']) {
        let digits: Vec<&str> = text[1..].split(':').collect();
        let part = |at: usize, most: i32| match digits.get(at) {
            None => Some(0),
            Some(text) if text.len() <= 2 => text.parse::<i32>().ok().filter(|n| *n <= most),
            Some(_) => None,
        };
        let (Some(hours), Some(minutes), true) = (part(0, 15), part(1, 59), digits.len() <= 2)
        else {
            return Err("an offset is written +HH:MM".to_owned());
        };
        let sign = if text.starts_with('-') { -1 } else { 1 };
        return Offset::from_seconds(sign * (hours * 3600 + minutes * 60))
            .map(TimeZone::fixed)
            .map_err(|e| e.to_string());
    }
    TimeZone::get(text).map_err(|_| format!("{text} is not a time zone"))
}

/// Which assets a batch corrects.
#[derive(Debug, Clone)]
pub enum Selection {
    /// These, each by id or hash prefix.
    Assets(Vec<String>),
    /// The assets of an album, a stretch of wall-clock time, or both. Trash is left out.
    Matching {
        /// Only this album's.
        album: Option<Uuid>,
        /// Only those whose clock showed this or later.
        from: Option<DateTime>,
        /// Only those whose clock showed less than this.
        to: Option<DateTime>,
    },
}

/// Why a batch was not written.
#[derive(Debug, Error)]
pub enum TimeBatchError {
    /// A selector did not name one asset.
    #[error("{}", show::describe_error(.0))]
    Selector(#[from] ShowError),
    /// No such album in this library.
    #[error("This library has no album {0}.")]
    UnknownAlbum(Uuid),
    /// Nothing to undo.
    #[error("There is no such batch to undo.")]
    NoBatch,
    /// The workspace refused it, and wrote nothing.
    #[error(transparent)]
    Lifecycle(#[from] LifecycleError),
}

/// The assets `selection` names, by capture time.
///
/// # Errors
///
/// [`TimeBatchError`] for a selector or album that names nothing.
pub fn select(ws: &Workspace, selection: &Selection) -> Result<Vec<Uuid>, TimeBatchError> {
    let (album, from, to) = match selection {
        Selection::Assets(selectors) => {
            return selectors
                .iter()
                .map(|selector| show::resolve(ws, selector).map_err(Into::into))
                .collect();
        }
        Selection::Matching { album, from, to } => (album, from, to),
    };
    if let Some(album) = album.filter(|album| !ws.has_album(album)) {
        return Err(TimeBatchError::UnknownAlbum(album));
    }
    let clock = |time: &DateTime| CaptureTime::Floating(*time).local_seconds();
    let (from, to) = (from.as_ref().map(clock), to.as_ref().map(clock));
    let mut found: Vec<(i64, Uuid)> = ws
        .asset_ids()
        .into_iter()
        .filter(|id| !ws.is_trashed(id))
        .filter_map(|id| {
            let asset = ws.asset(&id)?;
            let time: CaptureTime = asset.sidecar.effective_capture_timestamp().parse().ok()?;
            let shown = time.local_seconds();
            (album.is_none_or(|album| asset.album_id == album)
                && from.is_none_or(|from| shown >= from)
                && to.is_none_or(|to| shown < to))
            .then_some((shown, id))
        })
        .collect();
    found.sort_unstable();
    Ok(found.into_iter().map(|(_, id)| id).collect())
}

/// What a batch did, or would do. `--json` prints it as one document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TimeBatchReport {
    /// `shift`, `zone` or `undo`.
    pub operation: &'static str,
    /// Whether nothing was written because this was a preview.
    pub dry_run: bool,
    /// The batch written, for `undo`; `null` when nothing was.
    pub batch_id: Option<Uuid>,
    /// The batch an `undo` undoes.
    pub undoes: Option<Uuid>,
    /// Each asset's effective time before and after.
    pub changes: Vec<TimeChange>,
    /// The assets left alone: already right, or dated anew since the batch being undone.
    pub skipped: Vec<Uuid>,
}

/// Run or preview a correction.
///
/// # Errors
///
/// [`TimeBatchError`]; nothing was written.
pub fn correct(
    ws: &mut Workspace,
    selection: &Selection,
    correction: &TimeCorrection,
    dry_run: bool,
) -> Result<TimeBatchReport, TimeBatchError> {
    let selected = select(ws, selection)?;
    let changes = ws.plan_time_correction(&selected, correction)?;
    let changing: HashSet<Uuid> = changes.iter().map(|change| change.asset_id).collect();
    let mut skipped = selected;
    skipped.retain(|id| !changing.contains(id));
    let batch = if dry_run {
        None
    } else {
        ws.apply_time_changes(changes.clone())?
    };
    Ok(TimeBatchReport {
        operation: match correction {
            TimeCorrection::Shift(_) => "shift",
            TimeCorrection::Zone(_) => "zone",
        },
        dry_run,
        batch_id: batch.map(|batch| batch.batch_id),
        undoes: None,
        changes,
        skipped,
    })
}

/// Undo a batch, or preview that.
///
/// # Errors
///
/// [`TimeBatchError`]; nothing was written.
pub fn undo(
    ws: &mut Workspace,
    batch: Option<Uuid>,
    dry_run: bool,
) -> Result<TimeBatchReport, TimeBatchError> {
    let plan = ws.plan_time_undo(batch)?.ok_or(TimeBatchError::NoBatch)?;
    let (undoes, changes, skipped) = (plan.batch_id, plan.changes.clone(), plan.skipped.clone());
    let written = if dry_run {
        None
    } else {
        ws.apply_time_undo(plan)?
    };
    Ok(TimeBatchReport {
        operation: "undo",
        dry_run,
        batch_id: written.map(|batch| batch.batch_id),
        undoes: Some(undoes),
        changes,
        skipped,
    })
}

/// The report as a person reads it.
#[must_use]
pub fn render(report: &TimeBatchReport) -> String {
    let mut out = String::new();
    for change in &report.changes {
        let _ = writeln!(
            out,
            "{}  {}  ->  {}",
            change.asset_id, change.before, change.after
        );
    }
    for asset_id in &report.skipped {
        let _ = writeln!(out, "{asset_id}  left as it is");
    }
    let count = report.changes.len();
    let _ = match (report.dry_run, report.batch_id) {
        (true, _) => writeln!(out, "{count} asset(s) would change. Nothing was written."),
        (false, Some(batch)) => writeln!(
            out,
            "{count} asset(s) changed. To undo: capsule metadata time undo {batch}"
        ),
        (false, None) => writeln!(out, "Nothing to change."),
    };
    out
}

#[cfg(test)]
mod tests;

//! Correcting the capture time of many assets at once (design/metadata § Batch Time Corrections).
//!
//! A batch is planned, shown, and then written: every asset's signed update commits in one act
//! (`Workspace::commit_states`), so a crash or a refusal leaves none of them changed. What each
//! asset was dated before is kept under `.library/time-batches/`, and undoing a batch is one more
//! batch that writes those values back.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use capsule_core::crypto::provenance::Action;
use capsule_core::domain::CaptureTime;
use jiff::SignedDuration;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::import::create_dir_durable;
use super::{LifecycleError, Result, Workspace};
use crate::library::paths::time_batches_dir;
use crate::utils::paths::write_durable;

/// What a batch does to each asset's effective capture time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimeCorrection {
    /// Add a signed duration.
    Shift(SignedDuration),
    /// Keep the wall clock and place it in this zone ([`CaptureTime::in_zone`]).
    Zone(TimeZone),
}

/// One asset's effective capture time before and after a batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeChange {
    /// The asset.
    pub asset_id: Uuid,
    /// Its time before, as recorded.
    pub before: String,
    /// Its time after.
    pub after: String,
}

/// A batch that was written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeBatch {
    /// Its id, which orders batches by time.
    pub batch_id: Uuid,
    /// The batch this one undoes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undoes: Option<Uuid>,
    /// Every asset it changed.
    pub changes: Vec<TimeChange>,
}

/// What undoing a batch would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeUndo {
    /// The batch it undoes.
    pub batch_id: Uuid,
    /// The assets that get their earlier time back.
    pub changes: Vec<TimeChange>,
    /// The assets left alone: dated anew since the batch, or no longer in the library.
    pub skipped: Vec<Uuid>,
}

impl Workspace {
    /// What `correction` would do to each of `assets`, in the order given and each once. Assets
    /// it would not change are left out. Writes nothing.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] for an unknown asset, and
    /// [`LifecycleError::CaptureTimeOutOfRange`] when an asset's time is not one, or would leave
    /// the calendar.
    pub fn plan_time_correction(
        &self,
        assets: &[Uuid],
        correction: &TimeCorrection,
    ) -> Result<Vec<TimeChange>> {
        let mut seen = HashSet::new();
        let mut changes = Vec::new();
        for asset_id in assets.iter().filter(|id| seen.insert(**id)) {
            let before = self.effective_time(asset_id)?;
            let after = before
                .parse::<CaptureTime>()
                .ok()
                .and_then(|time| match correction {
                    TimeCorrection::Shift(by) => time.shifted(*by),
                    TimeCorrection::Zone(zone) => time.in_zone(zone),
                })
                .ok_or(LifecycleError::CaptureTimeOutOfRange {
                    asset_id: *asset_id,
                })?
                .to_string();
            if after != before {
                changes.push(TimeChange {
                    asset_id: *asset_id,
                    before,
                    after,
                });
            }
        }
        tracing::debug!(
            assets = seen.len(),
            changes = changes.len(),
            "time batch: planned"
        );
        Ok(changes)
    }

    /// Write a planned batch: every asset's correction or none. `None` when `changes` is empty.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::StaleTimeBatch`] when an asset is no longer dated as planned, and any
    /// other [`LifecycleError`] of a signed update. Nothing was written.
    pub fn apply_time_changes(&mut self, changes: Vec<TimeChange>) -> Result<Option<TimeBatch>> {
        self.write_time_batch(changes, None)
    }

    /// What undoing batch `batch_id`, or the latest one that still has something to undo, would do.
    /// A batch that a crash kept from being written, or whose assets were all dated anew since, has
    /// nothing, and does not stand before the ones it follows. `None` when there is no batch left.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Io`] when the kept batches cannot be read.
    pub fn plan_time_undo(&self, batch_id: Option<Uuid>) -> Result<Option<TimeUndo>> {
        let batches = self.time_batches()?;
        if let Some(id) = batch_id {
            let batch = batches.iter().find(|batch| batch.batch_id == id);
            return Ok(batch.map(|batch| self.undo_of(batch)));
        }
        // An undo whose every asset is still as it found it was itself cut off.
        let took = |undo: &&TimeBatch| {
            undo.changes.iter().any(|change| {
                self.effective_time(&change.asset_id)
                    .is_ok_and(|now| now != change.before)
            })
        };
        let undone: HashSet<Uuid> = batches
            .iter()
            .filter(took)
            .filter_map(|batch| batch.undoes)
            .collect();
        let mut latest = None;
        for batch in batches.iter().rev() {
            if batch.undoes.is_some() || undone.contains(&batch.batch_id) {
                continue;
            }
            let undo = self.undo_of(batch);
            if !undo.changes.is_empty() {
                return Ok(Some(undo));
            }
            tracing::debug!(batch_id = %batch.batch_id, "time batch: nothing of it is left to undo");
            latest.get_or_insert(undo);
        }
        Ok(latest)
    }

    fn undo_of(&self, batch: &TimeBatch) -> TimeUndo {
        let (changes, skipped) = batch.changes.iter().partition::<Vec<_>, _>(|change| {
            self.effective_time(&change.asset_id)
                .is_ok_and(|now| now == change.after)
        });
        TimeUndo {
            batch_id: batch.batch_id,
            changes: changes
                .into_iter()
                .map(|change| TimeChange {
                    asset_id: change.asset_id,
                    before: change.after.clone(),
                    after: change.before.clone(),
                })
                .collect(),
            skipped: skipped.into_iter().map(|change| change.asset_id).collect(),
        }
    }

    /// Write a planned undo. `None` when it changes nothing.
    ///
    /// # Errors
    ///
    /// As [`apply_time_changes`](Self::apply_time_changes).
    pub fn apply_time_undo(&mut self, undo: TimeUndo) -> Result<Option<TimeBatch>> {
        self.write_time_batch(undo.changes, Some(undo.batch_id))
    }

    /// The batches this library keeps, oldest first.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Io`] when they cannot be read.
    pub fn time_batches(&self) -> Result<Vec<TimeBatch>> {
        let dir = time_batches_dir(&self.root);
        let failed =
            |error: std::io::Error| LifecycleError::Io(format!("{}: {error}", dir.display()));
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(failed(error)),
        };
        let mut batches: Vec<TimeBatch> = Vec::new();
        for entry in entries {
            let path = entry.map_err(failed)?.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let bytes = fs::read(&path).map_err(failed)?;
            match serde_json::from_slice(&bytes) {
                Ok(batch) => batches.push(batch),
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "time batch: unreadable, so it cannot be undone");
                }
            }
        }
        batches.sort_by_key(|batch| batch.batch_id);
        Ok(batches)
    }

    fn effective_time(&self, asset_id: &Uuid) -> Result<String> {
        self.asset(asset_id)
            .map(|asset| asset.sidecar.effective_capture_timestamp().to_owned())
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))
    }

    #[tracing::instrument(skip_all, fields(changes = changes.len(), undoes = ?undoes))]
    fn write_time_batch(
        &mut self,
        changes: Vec<TimeChange>,
        undoes: Option<Uuid>,
    ) -> Result<Option<TimeBatch>> {
        if changes.is_empty() {
            return Ok(None);
        }
        let mut seen = HashSet::new();
        for change in &changes {
            if !seen.insert(change.asset_id)
                || self.effective_time(&change.asset_id)? != change.before
            {
                return Err(LifecycleError::StaleTimeBatch(change.asset_id));
            }
        }
        let mut next = Vec::with_capacity(changes.len());
        for change in &changes {
            let stamp = self.next_stamp(&change.asset_id)?;
            let after = change.after.clone();
            next.push(self.next_state(
                &change.asset_id,
                Action::MetadataUpdate,
                None,
                move |sidecar, _| {
                    sidecar.capture_timestamp_user.set(after, stamp);
                },
            )?);
        }
        let batch = TimeBatch {
            batch_id: Uuid::now_v7(),
            undoes,
            changes,
        };
        // Kept before the commit: a crash in between leaves a batch that finds none of its
        // assets dated as it says, so undoing it does nothing.
        let kept = self.keep_time_batch(&batch)?;
        if let Err(error) = self.commit_states(next) {
            // An index that failed after the files were committed leaves the batch written.
            let written = batch.changes.iter().any(|change| {
                self.effective_time(&change.asset_id)
                    .is_ok_and(|now| now == change.after)
            });
            if !written && let Err(left) = fs::remove_file(&kept) {
                tracing::warn!(path = %kept.display(), error = %left, "time batch: the record of a failed batch was not removed");
            }
            return Err(error);
        }
        tracing::info!(batch_id = %batch.batch_id, "time batch: written as one");
        Ok(Some(batch))
    }

    fn keep_time_batch(&self, batch: &TimeBatch) -> Result<PathBuf> {
        let dir = time_batches_dir(&self.root);
        create_dir_durable(&dir)?;
        let path = dir.join(format!("{}.json", batch.batch_id.simple()));
        let bytes = serde_json::to_vec(batch).map_err(|e| LifecycleError::Io(e.to_string()))?;
        write_durable(&path, &bytes)
            .map_err(|e| LifecycleError::Io(format!("{}: {e}", path.display())))?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests;

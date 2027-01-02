//! Telling an observer how far the import of a file is, and the picture it can show meanwhile.
//!
//! Nothing here can fail an import.

use std::sync::Arc;
use std::time::Duration;
use std::{fs, io};

use uuid::Uuid;

use super::super::Workspace;
use super::read::{Watched, watched_from_now};
use crate::import::{ImportStage, StageEvent, StageObserver};
use crate::library::paths::provisional_dir;
use crate::library::provisional_thumbnail_path;

impl Workspace {
    /// Say that the file which becomes `asset_id` is taken up, `at` that time or now. For a file read in
    /// its turn this comes before the reading, so that whoever listens hears of it while it lasts.
    pub(crate) fn announce(&self, asset_id: Uuid, at: Watched) {
        // One moment: the file is waited for no longer, and its work begins.
        let at = at.or_else(|| watched_from_now(self.stage_observer()));
        self.stage_at(asset_id, ImportStage::Queued, at);
        self.stage_at(asset_id, ImportStage::Processing, at);
    }

    /// Say that nothing more comes of `asset_id`, which was [announced](Self::announce) and whose import does
    /// not begin.
    pub(crate) fn give_up(&self, asset_id: Uuid) {
        self.stage(asset_id, ImportStage::Failed);
    }

    /// Tell `observer` each stage every later import reaches, replacing whoever was told before.
    /// `None` stops it.
    pub fn observe_import(&mut self, observer: Option<Arc<dyn StageObserver>>) {
        self.stages = observer;
    }

    pub(super) fn stage_observer(&self) -> Option<&dyn StageObserver> {
        self.stages.as_deref().filter(|o| o.is_observed())
    }

    /// Whoever is told of the stages, for a thread that has no workspace.
    pub(crate) fn shared_observer(&self) -> Option<Arc<dyn StageObserver>> {
        self.stages.clone()
    }

    pub(super) fn stage(&self, asset_id: Uuid, stage: ImportStage) {
        self.stage_at(asset_id, stage, None);
    }

    /// Report a `stage` reached at `at`, or now.
    fn stage_at(&self, asset_id: Uuid, stage: ImportStage, at: Option<Duration>) {
        if let Some(observer) = self.stage_observer() {
            let at = at.unwrap_or_else(|| observer.now());
            let at_us = u64::try_from(at.as_micros()).unwrap_or(u64::MAX);
            tracing::trace!(%asset_id, at_us, ?stage, "import stage");
            observer.stage(StageEvent {
                asset_id,
                at_us,
                stage,
            });
        }
    }

    /// Put the `thumbnail` of a decoded still where an observer can show it, and say so. A failure
    /// costs the early thumbnail and nothing else, so it is only logged.
    pub(super) fn offer_provisional(
        &self,
        asset_id: Uuid,
        thumbnail: std::result::Result<Vec<u8>, String>,
    ) {
        let written = thumbnail.and_then(|bytes| {
            fs::create_dir_all(provisional_dir(&self.root))
                .and_then(|()| fs::write(provisional_thumbnail_path(&self.root, &asset_id), bytes))
                .map_err(|e| e.to_string())
        });
        match written {
            Ok(()) => self.stage(asset_id, ImportStage::ThumbnailReady),
            Err(error) => {
                tracing::warn!(%asset_id, %error, "import: no provisional thumbnail for this file");
            }
        }
    }

    /// Remove an asset's provisional thumbnail. One that stays is swept at the next open.
    pub(super) fn drop_provisional(&self, asset_id: Uuid) {
        if self.stages.is_none() {
            return;
        }
        let path = provisional_thumbnail_path(&self.root, &asset_id);
        if let Err(error) = fs::remove_file(&path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%asset_id, %error, "import: a provisional thumbnail stays until the next open");
        }
    }
}

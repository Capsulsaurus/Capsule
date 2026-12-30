//! What one file of an import is doing, as it does it (SSoT: development/performance M7).
//!
//! A [`StageObserver`] attached to a [`Workspace`](crate::lifecycle::Workspace) receives one
//! [`StageEvent`] per stage of every asset the workspace commits. Without one, or with one nobody
//! listens to, nothing is built, timed or written. An event names the asset by its id and carries
//! no file name, path or content. What follows the commit is a transfer, and the SDK's transfer
//! events report it.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A stage of one asset's import, in the order an import reaches them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum ImportStage {
    /// The importer admitted the file. Every other time is measured from here.
    Queued,
    /// Its metadata is being read and its pixels decoded.
    Processing,
    /// A provisional thumbnail, an AVIF, is on this device at
    /// [`provisional_thumbnail_path`](crate::library::provisional_thumbnail_path). It is unsigned,
    /// never uploaded, and gone by `Done` or `Failed`.
    ThumbnailReady,
    /// The original is being copied into the library and encrypted.
    Encrypting,
    /// The original is encrypted. Its derivatives, metadata and manifest are being signed.
    Signing,
    /// The asset is signed, durable and in the index, with its signed derivatives.
    Done,
    /// The import of this file failed. The run's outcome says why. Where its signed files were written
    /// already, the next open has the asset all the same.
    Failed,
}

/// One stage of one asset, and when it was reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageEvent {
    /// The asset the file becomes.
    pub asset_id: Uuid,
    /// Microseconds on the observer's monotonic clock.
    pub at_us: u64,
    /// The stage reached.
    #[serde(flatten)]
    pub stage: ImportStage,
}

/// Who listens to an import's stages, and the clock that times them.
///
/// Called on the importing thread between stages, so it must not block.
pub trait StageObserver: Send + Sync {
    /// Whether anyone would receive an event now. An import that nobody observes also makes no
    /// provisional thumbnail.
    fn is_observed(&self) -> bool {
        true
    }

    /// The time on a monotonic clock whose zero the observer chooses.
    fn now(&self) -> Duration;

    /// Receive one event.
    fn stage(&self, event: StageEvent);
}

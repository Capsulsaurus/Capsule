//! The import stage events across the FFI boundary: what each file a workspace imports is doing,
//! as [`FfiTransferSubscription`](super::events::FfiTransferSubscription) is for transfers.
//!
//! The app pulls; an import never waits for it. An event is stamped where it happens, on a
//! monotonic clock that starts when the workspace is opened, so a late pull does not distort a
//! measured time. No event carries a file name, a path or content.

use std::sync::Arc;
use std::time::{Duration, Instant};

use capsule_library::import::{ImportStage, StageEvent, StageObserver};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Mutex, broadcast};

use crate::events::DEFAULT_CAPACITY;

/// Where a workspace publishes the stages of its imports.
#[derive(Debug)]
pub(super) struct StageFeed {
    opened: Instant,
    sender: broadcast::Sender<StageEvent>,
}

impl StageFeed {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            opened: Instant::now(),
            sender: broadcast::channel(DEFAULT_CAPACITY).0,
        })
    }

    pub(super) fn subscribe(&self) -> Arc<FfiImportSubscription> {
        Arc::new(FfiImportSubscription {
            receiver: Mutex::new(self.sender.subscribe()),
        })
    }
}

impl StageObserver for StageFeed {
    fn is_observed(&self) -> bool {
        self.sender.receiver_count() > 0
    }

    fn now(&self) -> Duration {
        self.opened.elapsed()
    }

    fn stage(&self, event: StageEvent) {
        // Fails only when the last subscriber just left, and then nobody is missing anything.
        let _ = self.sender.send(event);
    }
}

/// A stage of one asset's import. Mirrors [`ImportStage`] variant for variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiImportStage {
    /// The importer admitted the file. Every other time is measured from here.
    Queued,
    /// Its metadata is being read and its pixels decoded.
    Processing,
    /// A picture can be shown: `FfiWorkspace.provisionalThumbnailPath` names an AVIF on this
    /// device until the asset is done.
    ThumbnailReady,
    /// The original is being copied into the library and encrypted.
    Encrypting,
    /// The derivatives, the metadata and the manifest are being signed.
    Signing,
    /// The asset is signed, durable and in the index, with its signed derivatives.
    Done,
    /// The import of this file failed, and left nothing behind.
    Failed,
}

impl From<ImportStage> for FfiImportStage {
    fn from(stage: ImportStage) -> Self {
        match stage {
            ImportStage::Queued => Self::Queued,
            ImportStage::Processing => Self::Processing,
            ImportStage::ThumbnailReady => Self::ThumbnailReady,
            ImportStage::Encrypting => Self::Encrypting,
            ImportStage::Signing => Self::Signing,
            ImportStage::Done => Self::Done,
            ImportStage::Failed => Self::Failed,
        }
    }
}

/// What one pull of an import subscription yields.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FfiImportFeedItem {
    /// One stage of one asset.
    Stage {
        /// The asset the file becomes.
        asset_id: String,
        /// Microseconds since the workspace was opened, on a monotonic clock.
        at_us: u64,
        /// The stage reached.
        stage: FfiImportStage,
    },
    /// The subscriber fell behind and this many events never arrived. The import carried on.
    Lagged {
        /// How many events were missed.
        missed: u64,
    },
}

/// A live subscription to a workspace's import stages, from
/// [`FfiWorkspace::import_events`](super::FfiWorkspace::import_events).
#[derive(uniffi::Object)]
pub struct FfiImportSubscription {
    receiver: Mutex<broadcast::Receiver<StageEvent>>,
}

#[uniffi::export(async_runtime = "tokio")]
impl FfiImportSubscription {
    /// The next event, or how many were missed since the last pull; `None` once the workspace is
    /// gone. Waits when none is pending.
    pub async fn next(&self) -> Option<FfiImportFeedItem> {
        match self.receiver.lock().await.recv().await {
            Ok(event) => Some(FfiImportFeedItem::Stage {
                asset_id: event.asset_id.to_string(),
                at_us: event.at_us,
                stage: event.stage.into(),
            }),
            Err(RecvError::Lagged(missed)) => Some(FfiImportFeedItem::Lagged { missed }),
            Err(RecvError::Closed) => None,
        }
    }
}

//! Where the deep scrub stopped (#1407).

use std::sync::Mutex;

use jiff::Timestamp;

use crate::blob::ContentAddress;
use crate::store::StoreFuture;

pub mod conformance;
pub mod postgres;

/// How far the current round over the blob store has come.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeepPosition {
    /// The last address read, or `None` at the start of a round.
    pub after: Option<ContentAddress>,
    /// When the round began.
    pub round_started: Timestamp,
}

/// Keeps the one position.
pub trait ScrubPositions: std::fmt::Debug + Send + Sync {
    /// The position, or `None` before the first deep pass.
    fn read(&self) -> StoreFuture<'_, Option<DeepPosition>>;

    /// Replace the position.
    fn save(&self, position: DeepPosition) -> StoreFuture<'_, ()>;
}

/// The position, in memory.
#[derive(Debug, Default)]
pub struct InMemoryScrubPositions {
    position: Mutex<Option<DeepPosition>>,
}

impl ScrubPositions for InMemoryScrubPositions {
    fn read(&self) -> StoreFuture<'_, Option<DeepPosition>> {
        Box::pin(async move {
            Ok(self
                .position
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone())
        })
    }

    fn save(&self, position: DeepPosition) -> StoreFuture<'_, ()> {
        Box::pin(async move {
            *self
                .position
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(position);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests;

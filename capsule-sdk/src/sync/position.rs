//! Where a client is in the feed, as one opaque value it keeps.
//!
//! The anti-rewind rules need more than the server's cursor: the sync epoch and each album's
//! high-water mark. A client that kept the cursor alone could be served an old page and would not
//! know. [`SyncPosition`] is the whole of it, so a client that has no table for each part stores
//! one value and cannot keep half. It also does what every client must do when the library's epoch
//! moves: resync once, from the start, and only to an epoch above the one held.

use serde::{Deserialize, Serialize};

use super::{SyncConsumer, SyncCursor, SyncError, SyncPage, SyncState};

/// The version of the encoding. A position is local state: another version is not read, and the
/// client starts over, judging what it is served by the heads it holds.
const POSITION_VERSION: u8 = 1;

/// The encoding of a position.
#[derive(Serialize, Deserialize)]
struct Encoded {
    version: u8,
    cursor: Vec<u8>,
    epoch: Option<u64>,
    marks: Vec<(Vec<u8>, u64)>,
    resyncing: bool,
}

/// Bytes that are not a position this build wrote.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not a sync position: {0}")]
pub struct PositionError(String);

/// A page, and whether it is one of a resync.
#[derive(Debug, Clone)]
pub struct Pulled {
    /// The page.
    pub page: SyncPage,
    /// Whether the library's epoch moved and the feed is being read again from its start. Each
    /// entry is then judged against the head the client holds ([`continuity`](super::continuity)).
    pub resync: bool,
}

/// A client's place in the feed: its [`SyncState`], and whether a resync is under way.
#[derive(Debug, Clone, Default)]
pub struct SyncPosition {
    state: SyncState,
    resyncing: bool,
}

impl SyncPosition {
    /// The position `bytes` encode; empty for the feed's start.
    ///
    /// # Errors
    ///
    /// [`PositionError`] for anything [`encode`](Self::encode) did not write. It is never read as
    /// the start: that would drop the marks without a word.
    pub fn decode(bytes: &[u8]) -> Result<Self, PositionError> {
        if bytes.is_empty() {
            return Ok(Self::default());
        }
        let held: Encoded = capsule_core::cbor::from_slice(bytes)
            .map_err(|error| PositionError(error.to_string()))?;
        if held.version != POSITION_VERSION {
            return Err(PositionError(format!("version {}", held.version)));
        }
        Ok(Self {
            state: SyncState::restore(SyncCursor::from_bytes(held.cursor), held.marks)
                .in_epoch(held.epoch),
            resyncing: held.resyncing,
        })
    }

    /// The bytes to keep.
    ///
    /// # Panics
    ///
    /// Never: every field encodes.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut marks: Vec<_> = self
            .state
            .high_water_marks()
            .map(|(album, mark)| (album.to_vec(), mark))
            .collect();
        marks.sort_unstable();
        capsule_core::cbor::to_canonical_vec(&Encoded {
            version: POSITION_VERSION,
            cursor: self.state.cursor().as_bytes().to_vec(),
            epoch: self.state.epoch(),
            marks,
            resyncing: self.resyncing,
        })
        .expect("a position encodes")
    }

    /// Pull the page after this position and move past it.
    ///
    /// When the server says the library moved to another sync epoch, the pull starts over in that
    /// epoch, once.
    ///
    /// # Errors
    ///
    /// Those of [`SyncConsumer::pull_into`], and the position is left where it was:
    /// [`SyncError::Rewind`] for a page behind what was already seen,
    /// [`SyncError::EpochNotAdvanced`] for an epoch that does not follow the one held, and
    /// [`SyncError::StaleCursor`] from a server that calls the feed's start stale too.
    pub async fn pull(
        &mut self,
        consumer: &SyncConsumer,
        page_size: u32,
    ) -> Result<Pulled, SyncError> {
        let mut next = self.clone();
        let page = match consumer.pull_into(&mut next.state, page_size).await {
            Err(SyncError::StaleCursor { served }) => {
                next.state.begin_resync(served)?;
                next.resyncing = true;
                consumer.pull_into(&mut next.state, page_size).await?
            }
            answer => answer?,
        };
        let resync = next.resyncing;
        next.resyncing &= page.has_more;
        *self = next;
        Ok(Pulled { page, resync })
    }
}

#[cfg(test)]
mod tests;

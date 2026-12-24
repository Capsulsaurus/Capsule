//! [`References`]: everything that keeps a blob, asked in one place by the collector and the scrub.

use std::sync::Arc;

use jiff::Timestamp;

use super::{HeldBlobs, held_by};
use crate::blob::ContentAddress;
use crate::drop::DropStore;
use crate::index::AssetIndex;
use crate::share::ShareStore;
use crate::store::{StoreError, UploadSessionStore};

/// The stores that can name a blob.
///
/// A store that comes to hold content addresses belongs here, or in the exemptions of the schema
/// test (`every_address_column_is_a_reference_or_says_why_not` in `gc/postgres/tests.rs`), which fails until it is in
/// one of the two.
#[derive(Debug, Clone)]
pub struct References {
    index: Arc<dyn AssetIndex>,
    uploads: Arc<dyn UploadSessionStore>,
    drops: Arc<dyn DropStore>,
    shares: Arc<dyn ShareStore>,
    pulled: Option<Arc<dyn HeldBlobs>>,
}

/// What keeps a blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reference {
    /// An asset row, or a superseded record not yet released.
    Asset,
    /// An upload session that declared the hash and has not ended (#1366).
    Session,
    /// A guest's drop waiting for its owner's review (#1366).
    Inbox,
    /// A live share link, whose own record it is (#653).
    Share,
    /// A pulled album's claim (#1141).
    Pulled,
}

impl References {
    /// Everything but pulled albums, which only a federating deployment has.
    pub fn new(
        index: Arc<dyn AssetIndex>,
        uploads: Arc<dyn UploadSessionStore>,
        drops: Arc<dyn DropStore>,
        shares: Arc<dyn ShareStore>,
    ) -> Self {
        Self {
            index,
            uploads,
            drops,
            shares,
            pulled: None,
        }
    }

    /// Also count `held`'s claims.
    #[must_use]
    pub fn with_held_blobs(mut self, held: Arc<dyn HeldBlobs>) -> Self {
        self.pulled = Some(held);
        self
    }

    /// The asset index.
    pub fn index(&self) -> &Arc<dyn AssetIndex> {
        &self.index
    }

    /// The upload sessions.
    pub fn uploads(&self) -> &dyn UploadSessionStore {
        self.uploads.as_ref()
    }

    /// The claims of pulled albums, when they count.
    pub(super) fn pulled(&self) -> Option<&Arc<dyn HeldBlobs>> {
        self.pulled.as_ref()
    }

    /// The first thing found that keeps `address` at `now`.
    ///
    /// The index is asked first because it answers for almost every blob. When it holds nothing,
    /// the rest is asked in the order a reference moves in: a session hands its blob to the inbox
    /// or to the index, and the inbox to the index, each writing the new reference before it gives
    /// up the old one. So the index is asked again after both, and a reference on its way is seen
    /// at one end or the other.
    ///
    /// # Errors
    ///
    /// Propagates the first store that could not answer. A reference that could not be read is never
    /// taken for one that is not there.
    pub async fn keeping(
        &self,
        address: &ContentAddress,
        now: Timestamp,
    ) -> Result<Option<Reference>, StoreError> {
        if self.index.reference_count(address).await? > 0 {
            return Ok(Some(Reference::Asset));
        }
        if !self
            .uploads
            .live_for_address(address.as_str())
            .await?
            .is_empty()
        {
            return Ok(Some(Reference::Session));
        }
        if self.drops.holds(address).await? {
            return Ok(Some(Reference::Inbox));
        }
        if self.index.reference_count(address).await? > 0 {
            return Ok(Some(Reference::Asset));
        }
        // An address an asset let go of is no link's record, whatever link names it so: the purge
        // that dropped the last reference is what decides about the bytes (#1372).
        if self.shares.holds_record(address, now).await? && !self.index.let_go(address).await? {
            return Ok(Some(Reference::Share));
        }
        Ok(held_by(self.pulled.as_ref(), address)
            .await?
            .then_some(Reference::Pulled))
    }
}

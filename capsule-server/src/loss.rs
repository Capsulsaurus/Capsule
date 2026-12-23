//! What the server does about a blob whose bytes are damaged or gone (#1370).
//!
//! A content address is its own acceptance test, so any device that can produce the bytes can
//! restore them. It will only try once it is told, so a blob found damaged is taken out of the
//! store, recorded as lost, and the feed entries that named it are published again without it.
//! From then on nothing here needs to ask the record: a verdict, a fetch and the duplicate check
//! all ask the store, which no longer has the blob. Only the feed, which describes rows, reads
//! it ([`AssetIndex::record_loss`]).
//!
//! The order is quarantine, then record. A crash between the two leaves a reference without a
//! blob, which every one of the same finders records as lost when it next looks.
//!
//! The upload that repairs one is an ordinary upload: its finalization calls [`repaired`].

use std::sync::Arc;

use jiff::Timestamp;

use crate::blob::{BlobError, BlobStore, ContentAddress, Recheck};
use crate::index::{AssetIndex, LossRecord};
use crate::store::{Clock, StoreError};

/// Read `address` again from its device. Bytes that are not the address's, or do not read, are
/// quarantined and recorded as lost.
///
/// # Errors
///
/// A store that cannot answer. A blob already quarantined by then is found missing, and
/// recorded, by the next pass over the rows.
#[tracing::instrument(skip(index, blobs))]
pub async fn recheck(
    index: &dyn AssetIndex,
    blobs: &dyn BlobStore,
    address: &ContentAddress,
    now: Timestamp,
) -> Result<Recheck, StoreError> {
    let found = blobs.recheck(address, now).await.map_err(blob_failure)?;
    match &found {
        Recheck::Intact { size } => tracing::trace!(%address, size, "a blob's bytes are intact"),
        Recheck::Corrupt { .. } | Recheck::Unreadable { .. } | Recheck::Absent => {
            missing(index, blobs, address, now).await?;
        }
    }
    Ok(found)
}

/// Record `address`, which the store does not hold, as lost, if an asset names it. Answers
/// whether this call is the one that recorded it.
///
/// # Errors
///
/// A store that cannot answer.
pub async fn missing(
    index: &dyn AssetIndex,
    blobs: &dyn BlobStore,
    address: &ContentAddress,
    now: Timestamp,
) -> Result<bool, StoreError> {
    let recorded = match index.record_loss(address, now).await? {
        LossRecord::Recorded { entries } => {
            tracing::error!(
                %address,
                entries,
                "a stored blob is lost; clients that hold its bytes are asked for them"
            );
            true
        }
        LossRecord::Known => false,
        LossRecord::Unreferenced => {
            tracing::debug!(%address, "no asset names the missing blob; nothing was lost");
            false
        }
    };
    // An upload that put the bytes back between the look at the store and the record above found
    // no loss to clear, so it is cleared here.
    if recorded && blobs.stat(address).await.map_err(blob_failure)?.is_some() {
        repaired(index, address, now).await?;
    }
    Ok(recorded)
}

/// `address` was just stored again from bytes that hash to it: clear its loss, if there is one,
/// and publish the feed entries that name it again. Answers whether there was one.
///
/// # Errors
///
/// An index that cannot answer. The next scrub clears the loss.
pub async fn repaired(
    index: &dyn AssetIndex,
    address: &ContentAddress,
    now: Timestamp,
) -> Result<bool, StoreError> {
    let repaired = index.record_repair(address, now).await?;
    if repaired {
        tracing::info!(%address, "a lost blob is stored again");
    }
    Ok(repaired)
}

/// The store could not answer.
fn blob_failure(error: BlobError) -> StoreError {
    StoreError::Unavailable {
        store: "blobs",
        detail: error.to_string(),
    }
}

/// Rechecks a blob after a read of it failed, one at a time.
///
/// A client retries a failed read, so without the bound a blob on a slow, failing disk would be
/// read whole once for every attempt. One that finds the worker busy is dropped: the scrub reads
/// every blob anyway.
#[derive(Debug, Clone)]
pub struct ReadFailures {
    index: Arc<dyn AssetIndex>,
    blobs: Arc<dyn BlobStore>,
    clock: Arc<dyn Clock>,
    busy: Arc<tokio::sync::Semaphore>,
}

impl ReadFailures {
    /// Over the index that records a loss and the store that holds the bytes.
    pub fn new(
        index: Arc<dyn AssetIndex>,
        blobs: Arc<dyn BlobStore>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            index,
            blobs,
            clock,
            busy: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }

    /// A read of `address` errored or came up short: recheck it, without holding up the caller.
    pub fn report(&self, address: &ContentAddress) {
        let Ok(permit) = self.busy.clone().try_acquire_owned() else {
            tracing::debug!(%address, "another blob is being rechecked; this one is left to the scrub");
            return;
        };
        let (this, address) = (self.clone(), address.clone());
        tokio::spawn(async move {
            let _permit = permit;
            let now = this.clock.now();
            if let Err(error) =
                recheck(this.index.as_ref(), this.blobs.as_ref(), &address, now).await
            {
                tracing::error!(%error, %address, "a blob that failed a read could not be rechecked");
            }
        });
    }
}

#[cfg(test)]
mod tests;

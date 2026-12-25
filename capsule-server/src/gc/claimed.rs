//! [`ClaimedBlobs`]: the application's blob store, which keeps the collector off an address a
//! write is about to name (#1367).

use std::sync::Arc;

use super::CollectionStore;
use crate::blob::{
    BlobError, BlobFuture, BlobPage, BlobStat, BlobStore, ContentAddress, Placement,
    QuarantineReason, QuarantinedBlob, Recheck,
};
use crate::store::UploadId;

/// A blob store that takes an address's mark away before anything is placed there, or claimed.
///
/// The mark is the lock. [`CollectionStore::sweep`] holds it from its last look at the references
/// to the end of the removal, so taking it away waits for a sweep in progress, and a sweep that
/// comes later finds nothing it may remove until the blob was marked again and waited out another
/// grace window. A crash after this leaves no lock behind.
#[derive(Debug, Clone)]
pub struct ClaimedBlobs {
    inner: Arc<dyn BlobStore>,
    marks: Arc<dyn CollectionStore>,
}

impl ClaimedBlobs {
    /// `inner`, over the marks the collector writes.
    pub fn new(inner: Arc<dyn BlobStore>, marks: Arc<dyn CollectionStore>) -> Self {
        Self { inner, marks }
    }

    /// Take `address`'s mark away, waiting for a sweep of it.
    async fn take(&self, address: &ContentAddress) -> Result<(), BlobError> {
        let marked = self
            .marks
            .unmark(address)
            .await
            .map_err(|error| BlobError::Backend {
                operation: "claim an address from the collector",
                detail: error.to_string(),
            })?;
        if marked {
            tracing::info!(%address, "a write claimed a blob the collector had marked");
        }
        Ok(())
    }
}

impl BlobStore for ClaimedBlobs {
    fn admits_writes(&self) -> BlobFuture<'_, ()> {
        self.inner.admits_writes()
    }

    fn begin<'a>(&'a self, upload: &'a UploadId) -> BlobFuture<'a, ()> {
        self.inner.begin(upload)
    }

    fn write_staged<'a>(
        &'a self,
        upload: &'a UploadId,
        offset: u64,
        bytes: &'a [u8],
    ) -> BlobFuture<'a, u64> {
        self.inner.write_staged(upload, offset, bytes)
    }

    fn staged_len<'a>(&'a self, upload: &'a UploadId) -> BlobFuture<'a, Option<u64>> {
        self.inner.staged_len(upload)
    }

    fn read_staged_at<'a>(
        &'a self,
        upload: &'a UploadId,
        offset: u64,
        len: usize,
    ) -> BlobFuture<'a, Option<Vec<u8>>> {
        self.inner.read_staged_at(upload, offset, len)
    }

    fn abandon<'a>(&'a self, upload: &'a UploadId) -> BlobFuture<'a, bool> {
        self.inner.abandon(upload)
    }

    fn staged(&self) -> BlobFuture<'_, Vec<UploadId>> {
        self.inner.staged()
    }

    fn commit<'a>(
        &'a self,
        upload: &'a UploadId,
        address: &'a ContentAddress,
    ) -> BlobFuture<'a, Placement> {
        Box::pin(async move {
            self.take(address).await?;
            self.inner.commit(upload, address).await
        })
    }

    fn put<'a>(
        &'a self,
        address: &'a ContentAddress,
        bytes: &'a [u8],
    ) -> BlobFuture<'a, Placement> {
        Box::pin(async move {
            self.take(address).await?;
            self.inner.put(address, bytes).await
        })
    }

    fn stat<'a>(&'a self, address: &'a ContentAddress) -> BlobFuture<'a, Option<BlobStat>> {
        self.inner.stat(address)
    }

    fn claim<'a>(&'a self, address: &'a ContentAddress) -> BlobFuture<'a, Option<BlobStat>> {
        Box::pin(async move {
            self.take(address).await?;
            self.inner.claim(address).await
        })
    }

    fn read_at<'a>(
        &'a self,
        address: &'a ContentAddress,
        offset: u64,
        len: usize,
    ) -> BlobFuture<'a, Option<Vec<u8>>> {
        self.inner.read_at(address, offset, len)
    }

    fn enumerate<'a>(
        &'a self,
        after: Option<&'a ContentAddress>,
        limit: usize,
    ) -> BlobFuture<'a, BlobPage> {
        self.inner.enumerate(after, limit)
    }

    fn remove<'a>(&'a self, address: &'a ContentAddress) -> BlobFuture<'a, bool> {
        self.inner.remove(address)
    }

    fn quarantine<'a>(
        &'a self,
        address: &'a ContentAddress,
        reason: QuarantineReason,
    ) -> BlobFuture<'a, bool> {
        self.inner.quarantine(address, reason)
    }

    fn recheck<'a>(
        &'a self,
        address: &'a ContentAddress,
        at: jiff::Timestamp,
    ) -> BlobFuture<'a, Recheck> {
        self.inner.recheck(address, at)
    }

    fn examine<'a>(&'a self, address: &'a ContentAddress) -> BlobFuture<'a, Recheck> {
        self.inner.examine(address)
    }

    fn discard_quarantined<'a>(&'a self, address: &'a ContentAddress) -> BlobFuture<'a, bool> {
        self.inner.discard_quarantined(address)
    }

    fn quarantined(&self) -> BlobFuture<'_, Vec<QuarantinedBlob>> {
        self.inner.quarantined()
    }
}

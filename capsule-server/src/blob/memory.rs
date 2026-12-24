//! A deterministic in-memory blob store — a **test double**, never a deployment mode.
//!
//! design/filesystem/server.md makes the blob store a required service and names one backend:
//! the filesystem. What this type is for is the same thing [`crate::store::memory`] is for —
//! letting the surfaces above the port be tested without standing up a tree on disk — and it
//! earns that only by passing the same [`super::conformance`] suite the filesystem adapter does.
//!
//! Two properties make it a legitimate stand-in rather than merely a fast one:
//!
//! - **Every listing is sorted**, because the port's order is the contract. A `BTreeMap` keyed by
//!   [`ContentAddress`] gives content-address order for free, which is exactly the order the
//!   sharded walk produces — so a case that passes here and fails there is a real difference,
//!   not iteration noise.
//! - **Debris exists.** A store that could not hold anything but blobs would make
//!   [`super::conformance::enumeration_reports_what_is_not_a_blob_as_debris`] vacuous here and
//!   meaningful only on disk. [`InMemoryBlobStore::plant_debris`] is the seam the suite drives.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::address::ContentAddress;
use super::{
    BlobError, BlobFuture, BlobPage, BlobStat, BlobStore, Placement, QuarantineReason,
    QuarantinedBlob, Recheck, check_upload_id, window,
};
use crate::store::UploadId;

/// Take a lock, recovering rather than propagating a poisoned one.
///
/// A test double must not turn one failed assertion inside a lock into a cascade of unrelated
/// failures, and `unwrap()` is denied workspace-wide besides.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Everything the double holds.
#[derive(Debug, Default)]
struct State {
    /// Open stages, keyed like `incoming/{upload_id}.bin`.
    staged: BTreeMap<UploadId, Vec<u8>>,
    /// Finalized blobs, keyed and therefore ordered by content address.
    blobs: BTreeMap<ContentAddress, Vec<u8>>,
    /// Blobs pulled for an operator, and why.
    held: BTreeMap<ContentAddress, (QuarantineReason, u64)>,
    /// Names that are not blobs, as [`InMemoryBlobStore::plant_debris`] planted them.
    debris: BTreeSet<String>,
    /// Blobs whose flush fails, as [`InMemoryBlobStore::fail_flush_of`] armed it.
    unflushable: BTreeSet<ContentAddress>,
    /// The staged bytes the store is full at, as [`InMemoryBlobStore::fill_at`] set it.
    full_at: Option<usize>,
}

/// In-memory [`BlobStore`].
#[derive(Debug, Default)]
pub struct InMemoryBlobStore {
    state: Mutex<State>,
    faults: super::conformance::DurabilityFaults,
}

impl InMemoryBlobStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Plant an entry that is not a blob, named as the finalized store would see it.
    ///
    /// The double's answer to a crashed temp file or a stray directory on disk. Test-only in
    /// spirit and in fact: nothing in the server calls it.
    pub fn plant_debris(&self, relative: &str) {
        lock(&self.state).debris.insert(relative.to_owned());
    }

    /// Make every later flush of the blob at `address` fail: the double's answer to a blob that a
    /// lost process renamed into place and never flushed, on a disk that then fails. Called by
    /// tests only.
    pub fn fail_flush_of(&self, address: &ContentAddress) {
        lock(&self.state).unflushable.insert(address.clone());
    }

    /// Answer [`BlobStore::admits_writes`] as a full disk while at least `staged` bytes are
    /// staged: the double's answer to a volume below its free-space reserve. Called by tests
    /// only.
    pub fn fill_at(&self, staged: usize) {
        lock(&self.state).full_at = Some(staged);
    }

    /// The bytes staged for `upload`, for a test that wants to look without committing.
    pub fn staged_bytes(&self, upload: &UploadId) -> Option<Vec<u8>> {
        lock(&self.state).staged.get(upload).cloned()
    }

    /// Where an adapter over a disk would flush or rename: each mutation is one durable step,
    /// and one that fails changes nothing.
    fn durable_step(&self) -> Result<(), BlobError> {
        self.faults.step().map_err(|error| BlobError::Backend {
            operation: "make a change durable",
            detail: error.to_string(),
        })
    }
}

/// Whether the write found its address occupied.
fn placement(occupied: bool) -> Placement {
    if occupied {
        Placement::AlreadyPresent
    } else {
        Placement::Stored
    }
}

impl BlobStore for InMemoryBlobStore {
    /// Memory has no flush to fail.
    fn admits_writes(&self) -> BlobFuture<'_, ()> {
        Box::pin(async {
            let state = lock(&self.state);
            let staged: usize = state.staged.values().map(Vec::len).sum();
            match state.full_at {
                Some(limit) if staged >= limit => Err(BlobError::StorageFull {
                    operation: "keep the free-space reserve",
                }),
                _ => Ok(()),
            }
        })
    }

    fn begin<'a>(&'a self, upload: &'a UploadId) -> BlobFuture<'a, ()> {
        Box::pin(async move {
            check_upload_id(upload)?;
            self.durable_step()?;
            lock(&self.state).staged.insert(upload.clone(), Vec::new());
            tracing::debug!(%upload, "staged an upload");
            Ok(())
        })
    }

    fn write_staged<'a>(
        &'a self,
        upload: &'a UploadId,
        offset: u64,
        bytes: &'a [u8],
    ) -> BlobFuture<'a, u64> {
        Box::pin(async move {
            check_upload_id(upload)?;
            self.durable_step()?;
            let mut state = lock(&self.state);
            let staged = state
                .staged
                .get_mut(upload)
                .ok_or_else(|| BlobError::NotStaged {
                    upload: upload.clone(),
                })?;

            // A write past the end leaves a hole of zeros, as a sparse file reads back.
            let start = usize::try_from(offset).map_err(|_| BlobError::Backend {
                operation: "write to a stage",
                detail: format!("offset {offset} does not fit in memory"),
            })?;
            let end = start + bytes.len();
            if staged.len() < end {
                staged.resize(end, 0);
            }
            staged[start..end].copy_from_slice(bytes);
            let length = staged.len() as u64;
            tracing::trace!(%upload, offset, written = bytes.len(), length, "wrote a staged range");
            Ok(length)
        })
    }

    fn staged_len<'a>(&'a self, upload: &'a UploadId) -> BlobFuture<'a, Option<u64>> {
        Box::pin(async move {
            check_upload_id(upload)?;
            Ok(lock(&self.state)
                .staged
                .get(upload)
                .map(|staged| staged.len() as u64))
        })
    }

    fn read_staged_at<'a>(
        &'a self,
        upload: &'a UploadId,
        offset: u64,
        len: usize,
    ) -> BlobFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move {
            check_upload_id(upload)?;
            let state = lock(&self.state);
            let Some(bytes) = state.staged.get(upload) else {
                return Ok(None);
            };
            let (start, taken) = window(bytes.len() as u64, offset, len);
            Ok(Some(bytes[start..start + taken].to_vec()))
        })
    }

    fn abandon<'a>(&'a self, upload: &'a UploadId) -> BlobFuture<'a, bool> {
        Box::pin(async move {
            check_upload_id(upload)?;
            let removed = lock(&self.state).staged.remove(upload).is_some();
            if removed {
                tracing::debug!(%upload, "abandoned a stage");
            }
            Ok(removed)
        })
    }

    fn staged(&self) -> BlobFuture<'_, Vec<UploadId>> {
        Box::pin(async move { Ok(lock(&self.state).staged.keys().cloned().collect()) })
    }

    fn commit<'a>(
        &'a self,
        upload: &'a UploadId,
        address: &'a ContentAddress,
    ) -> BlobFuture<'a, Placement> {
        Box::pin(async move {
            check_upload_id(upload)?;
            self.durable_step()?;
            let mut state = lock(&self.state);
            let bytes = state
                .staged
                .remove(upload)
                .ok_or_else(|| BlobError::NotStaged {
                    upload: upload.clone(),
                })?;

            let size = bytes.len();
            let occupied = state.blobs.insert(address.clone(), bytes).is_some();
            tracing::info!(%upload, %address, size, occupied, "committed a blob");
            Ok(placement(occupied))
        })
    }

    fn put<'a>(
        &'a self,
        address: &'a ContentAddress,
        bytes: &'a [u8],
    ) -> BlobFuture<'a, Placement> {
        Box::pin(async move {
            self.durable_step()?;
            let mut state = lock(&self.state);
            let occupied = state
                .blobs
                .insert(address.clone(), bytes.to_vec())
                .is_some();
            tracing::info!(%address, size = bytes.len(), occupied, "stored a blob");
            Ok(placement(occupied))
        })
    }

    fn stat<'a>(&'a self, address: &'a ContentAddress) -> BlobFuture<'a, Option<BlobStat>> {
        Box::pin(async move {
            Ok(lock(&self.state).blobs.get(address).map(|bytes| BlobStat {
                address: address.clone(),
                size: bytes.len() as u64,
            }))
        })
    }

    fn claim<'a>(&'a self, address: &'a ContentAddress) -> BlobFuture<'a, Option<BlobStat>> {
        Box::pin(async move {
            let found = self.stat(address).await?;
            if found.is_some() && lock(&self.state).unflushable.contains(address) {
                return Err(BlobError::FlushFailed {
                    operation: "flush a blob in place",
                    detail: "injected".to_owned(),
                });
            }
            Ok(found)
        })
    }

    fn read_at<'a>(
        &'a self,
        address: &'a ContentAddress,
        offset: u64,
        len: usize,
    ) -> BlobFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move {
            let state = lock(&self.state);
            let Some(bytes) = state.blobs.get(address) else {
                return Ok(None);
            };
            let (start, taken) = window(bytes.len() as u64, offset, len);
            Ok(Some(bytes[start..start + taken].to_vec()))
        })
    }

    fn enumerate<'a>(
        &'a self,
        after: Option<&'a ContentAddress>,
        limit: usize,
    ) -> BlobFuture<'a, BlobPage> {
        Box::pin(async move {
            let state = lock(&self.state);
            let lower = after.map_or(Bound::Unbounded, Bound::Excluded);
            let entries: Vec<BlobStat> = state
                .blobs
                .range((lower, Bound::Unbounded))
                .take(limit)
                .map(|(address, bytes)| BlobStat {
                    address: address.clone(),
                    size: bytes.len() as u64,
                })
                .collect();

            let next = if entries.len() == limit && limit > 0 {
                entries.last().map(|entry| entry.address.clone())
            } else {
                None
            };

            // Debris rides the page that ends the walk. The port asks only that a complete
            // enumeration report each entry at least once; where a backend encounters one is its
            // own business, and this one has no tree to encounter it in.
            let debris = if next.is_none() {
                state.debris.iter().cloned().collect()
            } else {
                Vec::new()
            };

            Ok(BlobPage {
                entries,
                debris,
                next,
            })
        })
    }

    fn remove<'a>(&'a self, address: &'a ContentAddress) -> BlobFuture<'a, bool> {
        Box::pin(async move {
            self.durable_step()?;
            let removed = lock(&self.state).blobs.remove(address).is_some();
            if removed {
                tracing::info!(%address, "removed a blob");
            }
            Ok(removed)
        })
    }

    fn quarantine<'a>(
        &'a self,
        address: &'a ContentAddress,
        reason: QuarantineReason,
    ) -> BlobFuture<'a, bool> {
        Box::pin(async move {
            self.durable_step()?;
            let mut state = lock(&self.state);
            let Some(bytes) = state.blobs.remove(address) else {
                return Ok(false);
            };
            tracing::warn!(%address, code = %reason.code, detail = %reason.detail, "quarantined a blob");
            state
                .held
                .insert(address.clone(), (reason, bytes.len() as u64));
            Ok(true)
        })
    }

    fn quarantined(&self) -> BlobFuture<'_, Vec<QuarantinedBlob>> {
        Box::pin(async move {
            Ok(lock(&self.state)
                .held
                .iter()
                .map(|(address, (reason, size))| QuarantinedBlob {
                    address: address.clone(),
                    reason: reason.clone(),
                    size: *size,
                })
                .collect())
        })
    }

    fn recheck<'a>(
        &'a self,
        address: &'a ContentAddress,
        at: jiff::Timestamp,
    ) -> BlobFuture<'a, Recheck> {
        Box::pin(async move {
            let mut state = lock(&self.state);
            let Some(bytes) = state.blobs.get(address) else {
                return Ok(Recheck::Absent);
            };
            let size = bytes.len() as u64;
            let found = capsule_core::crypto::hash::hash_bytes(bytes).to_hex();
            if found == address.as_str() {
                return Ok(Recheck::Intact { size });
            }
            tracing::warn!(%address, %found, "quarantined a corrupt blob");
            state.blobs.remove(address);
            state
                .held
                .insert(address.clone(), (super::corrupt(&found, at), size));
            Ok(Recheck::Corrupt { found, size })
        })
    }

    fn examine<'a>(&'a self, address: &'a ContentAddress) -> BlobFuture<'a, Recheck> {
        Box::pin(async move {
            let state = lock(&self.state);
            let Some(bytes) = state.blobs.get(address) else {
                return Ok(Recheck::Absent);
            };
            let size = bytes.len() as u64;
            let found = capsule_core::crypto::hash::hash_bytes(bytes).to_hex();
            Ok(if found == address.as_str() {
                Recheck::Intact { size }
            } else {
                Recheck::Corrupt { found, size }
            })
        })
    }

    fn discard_quarantined<'a>(&'a self, address: &'a ContentAddress) -> BlobFuture<'a, bool> {
        Box::pin(async move { Ok(lock(&self.state).held.remove(address).is_some()) })
    }
}

impl super::conformance::Harness for InMemoryBlobStore {
    fn store(&self) -> &dyn BlobStore {
        self
    }

    fn plant_debris(&self, relative: &str) -> BlobFuture<'_, ()> {
        let relative = relative.to_owned();
        Box::pin(async move {
            lock(&self.state).debris.insert(relative);
            Ok(())
        })
    }

    fn faults(&self) -> &super::conformance::DurabilityFaults {
        &self.faults
    }
}

#[cfg(test)]
mod tests;

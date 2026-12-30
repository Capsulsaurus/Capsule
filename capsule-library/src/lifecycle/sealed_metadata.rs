//! The sealed metadata of an asset, which an open library leaves in its file.
//!
//! It is needed only to send, to export or to replace it, so what is held of it is its hash and its
//! length. Whoever needs the bytes reads the file again and gets them only if they are the same: the
//! file may have been changed or lost since, and nothing may be written over it then.

use std::borrow::Cow;

use capsule_core::crypto::encryption::blob_ciphertext_hash;
use capsule_core::crypto::hash::Hash32;
use uuid::Uuid;

use super::commit::settle;
use super::{AssetState, LifecycleError, Result, Workspace};
use crate::bounded::read_whole;

/// The sealed metadata blob of an asset: what its file has, or what is to be written to it. An asset
/// whose library was written before there was such a file has none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SealedMetadata(Option<Blob>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Blob {
    hash: Hash32,
    len: u64,
    /// Not in its file yet.
    unwritten: Option<Vec<u8>>,
}

impl SealedMetadata {
    /// `bytes` that are not in the asset's file yet. None if there are none.
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self((!bytes.is_empty()).then(|| Blob {
            hash: blob_ciphertext_hash(&bytes),
            len: bytes.len() as u64,
            unwritten: Some(bytes),
        }))
    }

    /// The same, now that the asset's file has it.
    pub(super) fn written(self) -> Self {
        Self(self.0.map(|blob| Blob {
            unwritten: None,
            ..blob
        }))
    }

    /// What is held of a blob that is in its file: its content address and its length.
    pub(super) fn held(&self) -> Option<(Hash32, u64)> {
        self.0.as_ref().map(|blob| (blob.hash, blob.len))
    }

    /// The blob of which `held` was taken.
    pub(super) fn of_held(held: Option<(Hash32, u64)>) -> Self {
        Self(held.map(|(hash, len)| Blob {
            hash,
            len,
            unwritten: None,
        }))
    }

    /// The bytes that are to be written to the asset's file, if there are any.
    pub(super) fn unwritten(&self) -> Option<&[u8]> {
        self.0.as_ref()?.unwritten.as_deref()
    }

    /// Its content address, by which a record binds it.
    #[must_use]
    pub fn hash(&self) -> Option<Hash32> {
        self.0.as_ref().map(|blob| blob.hash)
    }

    /// Its length in bytes, and 0 where there is none.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.0.as_ref().map_or(0, |blob| blob.len)
    }
}

impl Workspace {
    /// The sealed metadata blob of `asset_id`, as the library had it when it was opened or wrote it
    /// since. Empty for an asset that has none.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] for an unknown asset, and [`LifecycleError::MetadataChanged`]
    /// when its file cannot be read or is not the same any more. The failure of `settle` when that
    /// may be the doing of a write that failed and cannot be undone yet.
    pub fn sealed_metadata(&self, asset_id: &Uuid) -> Result<Vec<u8>> {
        let asset = self
            .assets
            .get(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        self.sealed_metadata_of(asset).map(Cow::into_owned)
    }

    /// [`sealed_metadata`](Self::sealed_metadata) of `asset`, which may not be written yet.
    pub(super) fn sealed_metadata_of<'a>(&self, asset: &'a AssetState) -> Result<Cow<'a, [u8]>> {
        let Some(blob) = &asset.metadata_blob.0 else {
            return Ok(Cow::Borrowed(&[]));
        };
        if let Some(bytes) = &blob.unwritten {
            return Ok(Cow::Borrowed(bytes));
        }
        let path = self.metadata_blob_path(asset);
        let read = || match read_whole(&path) {
            Ok(bytes) if blob_ciphertext_hash(&bytes) == blob.hash => Ok(bytes.into()),
            Ok(_) => Err("it is not what it was when the library was opened".to_owned()),
            Err(error) => Err(error.to_string()),
        };
        let mut found = read();
        // A write that failed and could not be undone leaves a file of its own here, and a record of
        // what was there.
        if found.is_err() && settle(&self.root)? > 0 {
            found = read();
        }
        let why = match found {
            Ok(bytes) => return Ok(bytes),
            Err(why) => why,
        };
        tracing::error!(asset_id = %asset.asset_id, path = %path.display(), why, "the sealed metadata of an asset changed under an open library; what needs it is refused");
        Err(LifecycleError::MetadataChanged {
            asset_id: asset.asset_id,
            path,
            why,
        })
    }
}

#[cfg(test)]
mod tests;

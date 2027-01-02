//! Letting go of the source of an import that moves.
//!
//! The release here deletes a source only when it and the library's copy both read back as the signed
//! original, neither has changed since, and the server holds the asset.
//!
//! It is not the only deletion of a source. `commit_signed_create` (`lifecycle/import.rs`) deletes it
//! right after the local commit, with none of these checks, where `move_source` is set without
//! `defer_source_release`. The executor and the streaming import always defer.

use std::fs;
use std::path::{Path, PathBuf};

use capsule_core::crypto::hash;
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::receipts::ReceiptExpectations;
use capsule_core::crypto::verify_asset::VerifyOutcome;
use uuid::Uuid;

use super::super::upload::FileIdentity;
use super::super::{LifecycleError, Result, Workspace};
use crate::library::{
    ReleaseDecision, RetainReason, StorageVerifier, release_blobs, release_move_source,
};

/// Whether `a` and `b` resolve to the same existing file.
fn is_same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

impl Workspace {
    /// The addresses of the blobs a release of `asset_id`'s original waits on ([`release_blobs`]),
    /// as the asset stands now: a create the server refused is re-sealed during its upload, and
    /// its blobs change with it. Empty for an asset the workspace does not hold.
    pub(crate) fn release_blob_hashes(&self, asset_id: &Uuid) -> Vec<Hash32> {
        self.assets.get(asset_id).map_or_default(|asset| {
            release_blobs(asset)
                .iter()
                .map(|blob| blob.ciphertext_hash)
                .collect()
        })
    }

    /// Check that `src` and the library's copy of `asset_id` both still read back as the signed
    /// original: the half of [`release_move_source`](Self::release_move_source) that takes as
    /// long as reading the file twice.
    ///
    /// It runs before the server is asked, so the verdict that is acted on is seconds old
    /// however large the file is. What it checked is recorded as each file's identity, and
    /// [`ReadBackSource::release`] refuses if either has changed since.
    ///
    /// `Err` inside the `Ok` is the reason the source is kept: a library copy that is torn or
    /// missing, a source edited since it was imported, or a `src` that is the library copy
    /// itself. Deleting it could lose bytes nothing else holds, whatever the server says. It is kept
    /// too when the asset is in the trash, with which both copies go.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] when the workspace does not hold `asset_id`.
    #[tracing::instrument(skip(self), fields(%asset_id, src = %src.display()))]
    pub fn read_back_move_source(
        &self,
        asset_id: Uuid,
        src: &Path,
    ) -> Result<std::result::Result<ReadBackSource, RetainReason>> {
        let asset = self
            .assets
            .get(&asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        if self.is_trashed(&asset_id) {
            tracing::warn!("move release: the asset is in the trash; keeping the source");
            return Ok(Err(RetainReason::InTrash));
        }
        let media_path = self.media_path(asset);
        if is_same_file(src, &media_path) {
            tracing::warn!("move release: the source is the library copy itself; keeping it");
            return Ok(Err(RetainReason::ReadBackMismatch));
        }
        let signed = asset.sidecar.hash;
        // The identity is taken before the bytes are read, so a change made during the read
        // differs from it.
        let reads_back = |path: &Path| -> Option<FileIdentity> {
            let identity = FileIdentity::of(path).ok()?;
            let hash = hash::hash_reader(fs::File::open(path).ok()?).ok()?;
            (hash == signed).then_some(identity)
        };
        let Some(media) = reads_back(&media_path) else {
            tracing::warn!(
                media = %media_path.display(),
                "move release: the library copy does not read back as the signed original; keeping the source"
            );
            return Ok(Err(RetainReason::ReadBackMismatch));
        };
        let Some(source) = reads_back(src) else {
            tracing::warn!(
                "move release: the source no longer hashes to the signed original; keeping it"
            );
            return Ok(Err(RetainReason::ReadBackMismatch));
        };
        Ok(Ok(ReadBackSource {
            asset_id,
            copies: [(media_path, media), (src.to_path_buf(), source)],
            blobs: release_blobs(asset),
            verify_asset_accepted: self
                .verify(&asset_id)
                .is_ok_and(|outcome| outcome == VerifyOutcome::Accept)
                && self.chain_is_admitted(asset),
        }))
    }

    /// Delete a Move-mode `src` that the library holds as `asset_id` — only on server custody
    /// (invariant 7), and only when both copies still read back as the signed original.
    ///
    /// [`read_back_move_source`](Self::read_back_move_source), then [`ReadBackSource::release`].
    /// A caller whose verifier answers from facts fetched earlier runs the two itself and
    /// fetches between them.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] when the workspace does not hold `asset_id`.
    pub fn release_move_source<V: StorageVerifier + ?Sized>(
        &self,
        verifier: &V,
        asset_id: Uuid,
        src: &Path,
    ) -> Result<ReleaseDecision> {
        Ok(match self.read_back_move_source(asset_id, src)? {
            Ok(source) => source.release(verifier),
            Err(reason) => ReleaseDecision::Retain(reason),
        })
    }
}

/// A Move source that read back as its asset's signed original, as did the library's copy, and
/// now waits only on the server ([`Workspace::read_back_move_source`]).
#[derive(Debug, Clone)]
pub struct ReadBackSource {
    asset_id: Uuid,
    /// The library's copy, then the source, each as it was when it was read back.
    copies: [(PathBuf, FileIdentity); 2],
    blobs: Vec<ReceiptExpectations>,
    verify_asset_accepted: bool,
}

impl ReadBackSource {
    /// The asset.
    #[must_use]
    pub fn asset_id(&self) -> Uuid {
        self.asset_id
    }

    /// The blobs the server must hold, as [`release_blobs`] declares them.
    #[must_use]
    pub fn blobs(&self) -> &[ReceiptExpectations] {
        &self.blobs
    }

    /// Delete the source if neither copy has changed since it was read back and `verifier`
    /// clears the gate ([`release_move_source`]).
    #[tracing::instrument(skip_all, fields(asset_id = %self.asset_id))]
    pub fn release<V: StorageVerifier + ?Sized>(self, verifier: &V) -> ReleaseDecision {
        for (path, identity) in &self.copies {
            let unchanged =
                FileIdentity::of(path).is_ok_and(|now| identity.difference(&now).is_none());
            if !unchanged {
                tracing::warn!(path = %path.display(), "move release: a copy changed since it was read back; keeping the source");
                return ReleaseDecision::Retain(RetainReason::ReadBackMismatch);
            }
        }
        let hashes: Vec<Hash32> = self.blobs.iter().map(|b| b.ciphertext_hash).collect();
        let decision = release_move_source(
            verifier,
            self.asset_id,
            &self.copies[1].0,
            &hashes,
            self.verify_asset_accepted,
        );
        match &decision {
            ReleaseDecision::Release => {
                tracing::info!("move release: source deleted on server custody");
            }
            ReleaseDecision::Retain(reason) => {
                tracing::info!(?reason, "move release: source kept");
            }
        }
        decision
    }
}

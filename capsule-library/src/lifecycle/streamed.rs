//! The originals a streaming import could not release (SSoT: import/pipeline § Import-Upload
//! Streaming Mode).
//!
//! A streaming import promises to keep no original on the device. One the server did not confirm
//! stays, and the planner later sees its source as a duplicate, so nothing would come back to it.
//! Each imported original is therefore listed under `.library/streaming/` until it is released,
//! and the next run goes through the list. An original imported any other way is never listed, so
//! it is never released.

use std::fs;
use std::str::FromStr as _;

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::verify_asset::VerifyOutcome;
use uuid::Uuid;

use super::import::create_dir_durable;
use super::{LifecycleError, Result, Workspace};
use crate::library::paths::streaming_dir;
use crate::library::{ReleaseDecision, StorageVerifier, release_owned_original};
use crate::utils::paths::write_durable;

fn io(error: impl std::fmt::Display) -> LifecycleError {
    LifecycleError::Io(format!("the list of streamed originals: {error}"))
}

impl Workspace {
    /// List `asset_id` as streamed: its original is to be released once the server confirms it.
    pub(crate) fn list_streamed(&self, asset_id: &Uuid) -> Result<()> {
        let dir = streaming_dir(&self.root);
        create_dir_durable(&dir)?;
        write_durable(&dir.join(asset_id.simple().to_string()), &[]).map_err(io)
    }

    /// Take `asset_id` off the list. A failure only means that the next run looks at it again.
    pub(crate) fn unlist_streamed(&self, asset_id: &Uuid) {
        let entry = streaming_dir(&self.root).join(asset_id.simple().to_string());
        if let Err(error) = fs::remove_file(&entry)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%asset_id, %error, "streaming: a released original is still listed");
        }
    }

    /// The assets a streaming import brought in whose original is still on this device, trashed
    /// ones left out. Entries with nothing left to release leave the list.
    ///
    /// # Errors
    ///
    /// The list cannot be read.
    pub fn unreleased_streamed(&self) -> Result<Vec<Uuid>> {
        let entries = match fs::read_dir(streaming_dir(&self.root)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(io(error)),
        };
        let mut unreleased = Vec::new();
        for entry in entries {
            let name = entry.map_err(io)?.file_name();
            let Some(asset_id) = name.to_str().and_then(|name| Uuid::from_str(name).ok()) else {
                continue;
            };
            if !self.has_original(&asset_id) {
                // A run that died between the file and its row leaves the row.
                self.db()
                    .remove_representation(&asset_id.to_string(), "original")
                    .map_err(io)?;
                self.unlist_streamed(&asset_id);
            } else if !self.is_trashed(&asset_id) {
                unreleased.push(asset_id);
            }
        }
        unreleased.sort_unstable();
        Ok(unreleased)
    }

    /// Release the original of a streamed asset through the gate every release goes through: it is
    /// deleted only when the server holds every blob of the asset, `verifier` proved it, and the
    /// asset still verifies here.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] when the workspace does not hold `asset_id`, or the catalog
    /// cannot be written.
    #[tracing::instrument(skip(self, verifier), fields(%asset_id))]
    pub fn release_streamed_original<V: StorageVerifier + ?Sized>(
        &self,
        verifier: &V,
        asset_id: Uuid,
    ) -> Result<ReleaseDecision> {
        let asset = self
            .assets
            .get(&asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        let blobs: Vec<Hash32> = self.release_blob_hashes(&asset_id);
        let accepted = self
            .verify(&asset_id)
            .is_ok_and(|outcome| outcome == VerifyOutcome::Accept);
        let decision = release_owned_original(
            self.db(),
            verifier,
            asset_id,
            &self.media_path(asset),
            &blobs,
            accepted,
        )
        .map_err(io)?;
        tracing::info!(?decision, "streaming: an original was put to the gate");
        if decision.is_release() && !self.has_original(&asset_id) {
            self.unlist_streamed(&asset_id);
        }
        Ok(decision)
    }
}

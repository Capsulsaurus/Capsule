//! What this workspace admits to an album's epochs (SSoT: [Closing an Epoch]): the creates it
//! records before it closes one, and the ones that come after.
//!
//! [Closing an Epoch]: https://docs/design/cryptography/write-authorization/#closing-an-epoch

use capsule_core::crypto::authority::{Admission, AdmissionCore, AlbumAuthority as _};
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::DeviceDirectory;
use capsule_core::crypto::provenance::{AssetManifest, ProvenanceRecord};
use capsule_core::crypto::verify_asset::{PendingReason, VerifyOutcome, verify_asset_hashed};
use uuid::Uuid;

use super::{AssetState, RemoteHead, Result, SyncApplyOutcome, Workspace};

impl Workspace {
    /// `verify_asset` against the album's authority, for a record this device may admit.
    ///
    /// A late create of the account's own is accepted when a live device of `directory` made it:
    /// the account may write, so it is this device's to admit, and
    /// [`admit_if_late`](Self::admit_if_late) does so once the asset is held. Anybody else's waits
    /// for [`admit_late_create`](Self::admit_late_create).
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`](super::LifecycleError::NotFound) when the album has no authority here.
    pub(super) fn judge_record(
        &self,
        album_id: &Uuid,
        manifest: &AssetManifest,
        ciphertext_hash: &Hash32,
        directory: &DeviceDirectory,
        local_chain_head: Option<Hash32>,
    ) -> Result<VerifyOutcome> {
        let authority = self.authority(album_id)?;
        let outcome = verify_asset_hashed(
            manifest,
            ciphertext_hash,
            directory,
            authority,
            local_chain_head,
        );
        if outcome != VerifyOutcome::Pending(PendingReason::NotAdmitted)
            || !is_own_and_live(&manifest.core.created_by_device, directory)
        {
            return Ok(outcome);
        }
        // Everything but the content key was checked before the create was found late.
        Ok(if authority.has_amk(manifest.core.amk_version) {
            VerifyOutcome::Accept
        } else {
            VerifyOutcome::Pending(PendingReason::AmkNotYetLocal)
        })
    }

    /// Record in the album's authority every create of its current epoch this library holds, so
    /// that closing the epoch admits them.
    pub(super) fn record_creates(&mut self, album_id: Uuid) -> Result<()> {
        let ceiling = self.authority(&album_id)?.epoch_ceiling();
        let creates: Vec<(Uuid, Hash32)> = self
            .assets
            .values()
            .filter(|asset| asset.album_id == album_id)
            .filter_map(create_of)
            .filter(|create| create.core.amk_version == ceiling)
            .map(|create| (create.core.file_id, create.statement_hash()))
            .collect();
        tracing::debug!(%album_id, epoch = ceiling.0, creates = creates.len(), "creates recorded for the epoch's closing");
        if let Some(authority) = self.authorities.get_mut(&album_id) {
            authority.record_creates(creates);
        }
        Ok(())
    }

    /// Admit the create of an asset this workspace now holds, when its epoch closed without it.
    /// One it cannot sign for stays as it is: it is held here all the same, and a device that may
    /// write admits it.
    pub(super) fn admit_if_late(&mut self, asset_id: &Uuid) -> Result<()> {
        let Some(create) = self.assets.get(asset_id).and_then(create_of) else {
            return Ok(());
        };
        let core = &create.core;
        let (album_id, epoch, create_hash) =
            (core.album_id, core.amk_version, create.statement_hash());
        let Ok(authority) = self.authority(&album_id) else {
            return Ok(());
        };
        if authority.admission(epoch, asset_id, &create_hash) != Admission::Late {
            return Ok(());
        }
        if self.album(&album_id)?.write_tier_signer().is_err() {
            tracing::info!(%album_id, %asset_id, "a late create is held and not admitted: this device cannot write to the album");
            return Ok(());
        }
        self.admit(album_id, *asset_id, create_hash)
    }

    /// Admit a create that came after its epoch closed, by the user's decision: one of another
    /// account, or of a device that was revoked since. The entry must verify in every other
    /// respect and its metadata must open here. The asset can then be applied as any other.
    ///
    /// `Ok(false)` is an entry that waits for no admission. Nothing was signed for it.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::AlbumReadOnly`](super::LifecycleError::AlbumReadOnly) when this device holds no write key of the album, and the
    /// failure that stopped the check, the signature or the write of the keystore.
    #[tracing::instrument(skip_all, fields(album_id = %entry.album_id))]
    pub fn admit_late_create(&mut self, entry: RemoteHead<'_>) -> Result<bool> {
        let checked = self.check_record(
            entry.album_id,
            entry.manifest_cbor,
            Some(entry.original_ciphertext_hash),
            entry.local_chain_head,
        )?;
        let Err(SyncApplyOutcome::Pending(PendingReason::NotAdmitted)) = checked else {
            return Ok(false);
        };
        let Ok(record) = ProvenanceRecord::decode(entry.manifest_cbor) else {
            return Ok(false);
        };
        let create = record.manifest;
        if self
            .open_sidecar(&entry.album_id, &create.core, entry.metadata_blob)?
            .is_err()
        {
            return Ok(false);
        }
        self.album(&entry.album_id)?.write_tier_signer()?;
        self.admit(entry.album_id, create.core.file_id, create.statement_hash())?;
        Ok(true)
    }

    /// Sign the admission of one late create, and take it.
    fn admit(&mut self, album_id: Uuid, asset_id: Uuid, create_hash: Hash32) -> Result<()> {
        let admission = AdmissionCore {
            album_id,
            asset_id,
            create_hash,
            amk_version: self.authority(&album_id)?.epoch_ceiling().0,
            user_id: self.account.user_id,
            device_id: self.account.device.device_id,
        }
        .sign(
            self.album(&album_id)?.write_tier_signer()?,
            self.device_signer.as_ref(),
        )?;
        if let Some(authority) = self.authorities.get_mut(&album_id) {
            authority.admit(&admission, &self.directory)?;
        }
        self.persist_albums()
    }

    /// Whether the album admits the create of `asset`: false while it came after its epoch closed
    /// and nothing admitted it. Until then another member may not see the asset, so a local
    /// original is kept.
    pub(super) fn create_is_admitted(&self, asset: &AssetState) -> bool {
        create_of(asset).is_none_or(|create| {
            self.authority(&asset.album_id).is_ok_and(|authority| {
                let hash = create.statement_hash();
                authority.admission(create.core.amk_version, &asset.asset_id, &hash)
                    != Admission::Late
            })
        })
    }
}

/// The create an asset's chain starts with.
fn create_of(asset: &AssetState) -> Option<&AssetManifest> {
    let create = &asset.chain.records().first()?.manifest;
    create.core.action.is_create().then_some(create)
}

/// Whether `device_id` is a device of `directory` that is not revoked.
fn is_own_and_live(device_id: &Uuid, directory: &DeviceDirectory) -> bool {
    directory
        .device(device_id)
        .is_some_and(|device| device.revoked_at.is_none())
}

#[cfg(test)]
mod tests;

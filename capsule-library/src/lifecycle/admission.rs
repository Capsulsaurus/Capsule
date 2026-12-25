//! What this workspace admits to an album's epochs (SSoT: [Closing an Epoch]): the creates it
//! records before it closes one, and the ones that come after.
//!
//! [Closing an Epoch]: https://docs/design/cryptography/write-authorization/#closing-an-epoch

use std::collections::{BTreeMap, BTreeSet};

use capsule_core::crypto::authority::{Admission, AdmissionCore, AlbumAuthority as _, Authority};
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::{AmkVersion, DeviceDirectory};
use capsule_core::crypto::provenance::{AssetManifest, ProvenanceChain, ProvenanceRecord};
use capsule_core::crypto::verify_asset::{
    PendingReason, RejectReason, VerifyOutcome, verify_asset_hashed,
};
use uuid::Uuid;

use super::{AssetState, QuarantineReason, RemoteHead, Result, SyncApplyOutcome, Workspace};

/// The creates on the account's feed that this library does not hold, which closing an epoch must
/// admit all the same. Whoever closes one reads the feed to its head first, and gives each such
/// create to [`Workspace::note_feed_create`].
///
/// The default value says that the feed holds nothing this library lacks.
#[derive(Clone, Debug, Default)]
pub struct FeedCreates {
    /// The creates that verified, by asset.
    verified: BTreeMap<Uuid, FeedCreate>,
    /// The album of each asset whose create may be an honest one and could not be verified.
    unsettled: BTreeMap<Uuid, Uuid>,
    /// The assets the server purged.
    purged: BTreeSet<Uuid>,
}

#[derive(Clone, Copy, Debug)]
struct FeedCreate {
    album_id: Uuid,
    epoch: AmkVersion,
    create_hash: Hash32,
}

impl FeedCreates {
    /// Whether the create of `asset_id` verified already.
    #[must_use]
    pub fn holds(&self, asset_id: &Uuid) -> bool {
        self.verified.contains_key(asset_id)
    }

    /// Note that the create of `asset_id` could not be read. Its album stays at its epoch, unless
    /// the create is noted later on.
    pub fn unsettle(&mut self, album_id: Uuid, asset_id: Uuid) {
        self.unsettled.insert(asset_id, album_id);
    }

    /// Note that the server purged `asset_id`, so there is no create left to admit.
    pub fn purged(&mut self, asset_id: &Uuid) {
        self.unsettled.remove(asset_id);
        self.purged.insert(*asset_id);
    }

    /// Whether the feed says all there is to know of the create of `asset_id`: it verified, or the
    /// server purged the asset.
    pub(super) fn settles(&self, asset_id: &Uuid) -> bool {
        self.holds(asset_id) || self.purged.contains(asset_id)
    }

    /// How many creates of `album_id` are not settled.
    pub(super) fn unsettled_of(&self, album_id: &Uuid) -> usize {
        self.unsettled.values().filter(|id| *id == album_id).count()
    }
}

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
        Ok(judge_under(
            self.authority(album_id)?,
            manifest,
            ciphertext_hash,
            directory,
            local_chain_head,
        ))
    }

    /// Verify the create of `asset_id`, an entry of the account's feed in `album_id`, and note in
    /// `feed` what closing the album's epoch has to do about it.
    ///
    /// One that may verify later leaves the album unsettled: it is of a later schema or epoch, or a
    /// device this one has not heard of made it. One that never verifies is left out, and so is a
    /// late one that waits for the user, whose epoch is closed already.
    ///
    /// # Errors
    ///
    /// The failure of this workspace that stopped the check.
    pub fn note_feed_create(
        &self,
        feed: &mut FeedCreates,
        album_id: Uuid,
        asset_id: Uuid,
        create: &[u8],
    ) -> Result<()> {
        use QuarantineReason::{Rejected, UnknownAlbum};
        feed.unsettled.remove(&asset_id);
        match self.check_record(album_id, create, None, None)? {
            Ok(record) if record.asset_id == asset_id => {
                let create = FeedCreate {
                    album_id,
                    epoch: record.manifest.core.amk_version,
                    create_hash: record.manifest.statement_hash(),
                };
                feed.verified.insert(asset_id, create);
            }
            Ok(record) => {
                tracing::warn!(%album_id, %asset_id, found = %record.asset_id, "a feed entry holds the create of another asset; it is not admitted");
            }
            Err(SyncApplyOutcome::Pending(PendingReason::NotAdmitted)) => {
                tracing::info!(%album_id, %asset_id, "a create came after its epoch closed and waits for the user");
            }
            Err(
                outcome @ (SyncApplyOutcome::Pending(_)
                | SyncApplyOutcome::Quarantined(
                    UnknownAlbum(_)
                    | QuarantineReason::NewerVersion(_)
                    | Rejected(
                        RejectReason::WrongEpoch
                        | RejectReason::UnknownDevice
                        | RejectReason::UntrustedAuthority,
                    ),
                )),
            ) => {
                tracing::warn!(%album_id, %asset_id, ?outcome, "a create on the feed does not verify yet");
                feed.unsettle(album_id, asset_id);
            }
            Err(outcome) => {
                tracing::warn!(%album_id, %asset_id, ?outcome, "a create on the feed is refused; closing the epoch leaves it out");
            }
        }
        Ok(())
    }

    /// Every create that closing the album's current epoch has to admit: those of the epoch that
    /// this library holds or keeps the chain of after a purge, and what `feed` adds. A late create
    /// that verified from the feed is one of the account's own, and is admitted with them.
    pub(super) fn creates_to_close(
        &self,
        album_id: &Uuid,
        feed: &FeedCreates,
    ) -> Result<Vec<(Uuid, Hash32)>> {
        let authority = self.authority(album_id)?;
        let ceiling = authority.epoch_ceiling();
        let on_feed = feed.verified.iter().filter(|(asset_id, create)| {
            create.album_id == *album_id
                && matches!(
                    authority.admission(create.epoch, asset_id, &create.create_hash),
                    Admission::Open | Admission::Late
                )
        });
        let held = self
            .assets
            .values()
            .filter_map(create_of)
            .chain(self.purged.values().filter_map(create_in))
            .filter(|create| create.core.album_id == *album_id)
            .filter(|create| create.core.amk_version == ceiling)
            .map(|create| (create.core.file_id, create.statement_hash()));
        let creates: Vec<_> = on_feed
            .map(|(asset_id, create)| (*asset_id, create.create_hash))
            .chain(held)
            .collect();
        tracing::debug!(%album_id, epoch = ceiling.0, creates = creates.len(), "creates gathered for the epoch's closing");
        Ok(creates)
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

/// As [`Workspace::judge_record`], against an `authority` this workspace need not hold yet.
pub(super) fn judge_under(
    authority: &Authority,
    manifest: &AssetManifest,
    ciphertext_hash: &Hash32,
    directory: &DeviceDirectory,
    local_chain_head: Option<Hash32>,
) -> VerifyOutcome {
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
        return outcome;
    }
    // Everything but the content key was checked before the create was found late.
    if authority.has_amk(manifest.core.amk_version) {
        VerifyOutcome::Accept
    } else {
        VerifyOutcome::Pending(PendingReason::AmkNotYetLocal)
    }
}

/// The create an asset's chain starts with.
fn create_of(asset: &AssetState) -> Option<&AssetManifest> {
    create_in(&asset.chain)
}

/// The create `chain` starts with.
fn create_in(chain: &ProvenanceChain) -> Option<&AssetManifest> {
    let create = &chain.records().first()?.manifest;
    create.core.action.is_create().then_some(create)
}

/// Whether `device_id` is a device of `directory` that is not revoked.
fn is_own_and_live(device_id: &Uuid, directory: &DeviceDirectory) -> bool {
    directory
        .device(device_id)
        .is_some_and(|device| device.revoked_at.is_none())
}

#[cfg(test)]
pub(super) mod tests;

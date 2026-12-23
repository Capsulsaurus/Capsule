//! The MLS group behind each album this device founded (SSoT: [Where an AMK Comes From]): it makes
//! an epoch's keys, and the album's ledger attests them.
//!
//! The group is opened only to move it on, and is otherwise kept as the bytes it was exported to.
//! What is verified, backed up and recovered is the ledger, so an album whose group is not on this
//! device works as before, with random keys.
//!
//! [Where an AMK Comes From]: https://docs/design/cryptography/album-keys/#where-an-amk-comes-from

use capsule_core::crypto::authority::{
    AlbumAuthority as _, HistoryPolicy, MlsDeviceIdentity, OpenMlsAuthority, OpenMlsAuthorityError,
};
use capsule_core::crypto::keys::{Amk, AmkVersion, HybridSigningKey};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{LifecycleError, Result, Workspace};

/// The keys of an epoch just opened, and the group that opened it.
pub(super) struct OpenedEpoch {
    pub(super) amk: Amk,
    pub(super) write_tier: HybridSigningKey,
    /// The group after it opened the epoch; `None` for an album that has none.
    pub(super) group: Option<Zeroizing<Vec<u8>>>,
}

impl OpenedEpoch {
    /// What `group` holds of its epoch `version`.
    fn of(group: &OpenMlsAuthority, version: AmkVersion) -> Result<Self> {
        let amk = group.amk(version).ok_or_else(|| {
            OpenMlsAuthorityError::Export(format!("epoch {} has no AMK", version.0))
        })?;
        Ok(Self {
            amk: Amk::from_bytes(amk),
            write_tier: group.current_write_tier().clone(),
            group: Some(Zeroizing::new(group.export_state()?)),
        })
    }

    /// Keys drawn at random, for an album without a group.
    fn random() -> Self {
        Self {
            amk: Amk::generate(),
            write_tier: HybridSigningKey::generate(),
            group: None,
        }
    }
}

impl Workspace {
    /// Found the group of a new album, with this device as its only member. A joiner is given the
    /// album's whole history.
    pub(super) fn found_group(&self, album_id: Uuid) -> Result<OpenedEpoch> {
        let identity = MlsDeviceIdentity::with_dsk(
            self.account.user_id,
            self.account.device.device_id,
            self.device_signer.clone(),
        )?;
        let group = OpenMlsAuthority::create_album(identity, album_id, HistoryPolicy::Full)?;
        OpenedEpoch::of(&group, group.epoch_ceiling())
    }

    /// Open the next epoch of `album_id` in its group, and close the current one over the creates
    /// its ledger holds.
    ///
    /// A group that is not at the album's epoch cannot open the next one, since its epochs count its
    /// commits. That is so once a backup brought an epoch another device opened. A group of another
    /// device cannot either. Nobody else is in it, so it is let go, and the album goes on with
    /// random keys.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Group`] when the group does not open in this build or does not commit.
    pub(super) fn advance_group(&self, album_id: &Uuid) -> Result<OpenedEpoch> {
        let album = self.album(album_id)?;
        let Some(state) = &album.group else {
            tracing::debug!(%album_id, "album has no MLS group; its next keys are random");
            return Ok(OpenedEpoch::random());
        };
        let mut group = OpenMlsAuthority::import_state(state, self.device_signer.clone())
            .inspect_err(|error| tracing::warn!(%album_id, %error, "album MLS group does not open"))
            .map_err(LifecycleError::Group)?;
        let at = group.epoch_ceiling().0;
        let device = group.identity().device_id();
        if at != album.current_epoch || device != self.account.device.device_id {
            tracing::warn!(%album_id, %device, group_epoch = at, album_epoch = album.current_epoch, "album MLS group cannot open the album's next epoch; let go, and the album runs on its ledger");
            return Ok(OpenedEpoch::random());
        }
        let creates = self.authority(album_id)?.open_creates();
        let version = group.advance_alone(self.account.user_id, creates)?;
        OpenedEpoch::of(&group, version)
    }
}

#[cfg(test)]
mod tests;

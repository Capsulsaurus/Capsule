//! Taking the epochs another device of the account opened (SSoT: [Rotation]).
//!
//! The device that rotates an album escrows the new keys under the master key before it sends
//! anything sealed with them. A device that is behind can therefore read them there, and then opens
//! what the other one sent and seals its own refused creates again.
//!
//! [Rotation]: https://docs/design/cryptography/album-keys/#rotation

use std::collections::BTreeMap;

use capsule_core::crypto::keys::{
    AlbumStoreError, EscrowCoverage, PersistedAlbum, PersistedAuthority,
};
use uuid::Uuid;

use super::{Result, Workspace};
use crate::album_store::AlbumStoreFile;

impl Workspace {
    /// Take from `escrowed`, the account's album key escrows by album, every epoch this device
    /// lacks of an album it holds. Returns the albums that moved on.
    ///
    /// Only an escrow that holds all this device does and a later epoch is taken, and only if its
    /// ledger has the root this device already trusts. An older one, one that disagrees and one that
    /// does not open leave the album as it is.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::AlbumStore`](super::LifecycleError::AlbumStore) when the keystore cannot be
    /// captured or written.
    #[tracing::instrument(skip_all, fields(escrowed = escrowed.len()))]
    pub fn take_newer_epochs(&mut self, escrowed: &BTreeMap<Uuid, Vec<u8>>) -> Result<Vec<Uuid>> {
        let mut store = self.album_store_snapshot()?;
        let mut taken = Vec::new();
        for (album_id, blob) in escrowed {
            // Bytes this build could not read are kept for one that can.
            if self.refused_capabilities.contains_key(album_id) {
                continue;
            }
            let Some(held) = store.get(album_id) else {
                continue;
            };
            let newer = match self.newer_state(held, blob) {
                Ok(Some(newer)) => newer,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(%album_id, %error, "the album's escrow was not read; its epochs stay as they are");
                    continue;
                }
            };
            tracing::info!(
                %album_id,
                from_epoch = held.current_epoch,
                to_epoch = newer.current_epoch,
                "epochs another device opened were taken from the album's escrow"
            );
            store.upsert(newer);
            taken.push(*album_id);
        }
        if taken.is_empty() {
            return Ok(taken);
        }
        store.save(&self.root, &self.account)?;
        self.apply_album_store(&store);
        for album_id in &taken {
            self.admit_held_creates(album_id)?;
        }
        Ok(taken)
    }

    /// The state of `held` with what `blob` adds to it, or `None` when `blob` adds no epoch or may
    /// not be followed.
    fn newer_state(
        &self,
        held: &PersistedAlbum,
        blob: &[u8],
    ) -> std::result::Result<Option<PersistedAlbum>, AlbumStoreError> {
        if self.escrow_coverage(held, blob) != EscrowCoverage::Behind {
            return Ok(None);
        }
        let mut newer = self
            .account
            .open_either(|master| PersistedAlbum::open_escrow(blob, master, held.album_id))?;
        if newer.current_epoch <= held.current_epoch {
            return Ok(None);
        }
        let (Some(PersistedAuthority::Reference(own)), Some(PersistedAuthority::Reference(ledger))) =
            (&held.authority, &mut newer.authority)
        else {
            return Ok(None);
        };
        if own.admin_pub != ledger.admin_pub {
            tracing::warn!(album_id = %held.album_id, "the album's escrow has another ledger root; it is not followed");
            return Ok(None);
        }
        // What this device has seen admitted stays known where the escrow left it out.
        for (epoch, creates) in &own.creates {
            ledger
                .creates
                .entry(*epoch)
                .or_insert_with(|| creates.clone());
        }
        newer.name.clone_from(&held.name);
        // The group is this device's own. The next rotation finds it behind and lets it go.
        newer.group.clone_from(&held.group);
        Ok(Some(newer))
    }

    /// Admit the creates of `album_id` this device holds and the epochs closed without.
    fn admit_held_creates(&mut self, album_id: &Uuid) -> Result<()> {
        let held: Vec<Uuid> = self
            .assets
            .values()
            .filter(|asset| asset.album_id == *album_id)
            .map(|asset| asset.asset_id)
            .collect();
        for asset_id in &held {
            self.admit_if_late(asset_id)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

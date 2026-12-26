//! The records that came after their epoch closed, for the user to decide on, and the sets of
//! admitted records a device lacks (SSoT: [Closing an Epoch]).
//!
//! [Closing an Epoch]: https://docs/design/cryptography/write-authorization/#closing-an-epoch

use capsule_core::crypto::authority::{AdmittedRecords, AlbumAuthority as _, Authority};
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::AmkVersion;
use capsule_core::crypto::provenance::{Action, AssetManifest};
use serde::Serialize;
use uuid::Uuid;

use super::admission::is_own_and_live;
use super::{LifecycleError, Result, Workspace};

/// One signed record, as a user is shown it to decide whether it belongs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LateRecord {
    /// What the record does to the photo.
    pub action: Action,
    /// The account it names as its author.
    pub user_id: Uuid,
    /// The device that signed it.
    pub device_id: Uuid,
    /// The time its author wrote into it. Nothing proves it.
    pub signed_at: String,
}

impl From<&AssetManifest> for LateRecord {
    fn from(manifest: &AssetManifest) -> Self {
        let core = &manifest.core;
        Self {
            action: core.action,
            user_id: core.created_by_user,
            device_id: core.created_by_device,
            signed_at: core.timestamp.clone(),
        }
    }
}

/// A photo of the library with records that came late and that nothing admitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LateAsset {
    /// The photo.
    pub asset_id: Uuid,
    /// Its album.
    pub album_id: Uuid,
    /// The late records, oldest first.
    pub records: Vec<LateRecord>,
}

/// One closed epoch of an album.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ClosedEpoch {
    /// The album.
    pub album_id: Uuid,
    /// The epoch.
    pub epoch: u32,
}

/// What [`Workspace::rebuild_admitted`] made of the epochs whose admitted records it lacked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rebuilt {
    /// The epochs whose set the library holds now.
    pub rebuilt: Vec<ClosedEpoch>,
    /// The epochs whose set it still lacks. A late record of one cannot be told from an admitted
    /// one, and is accepted.
    pub unknown: Vec<ClosedEpoch>,
}

impl Workspace {
    /// The photos this library holds with a late record that waits for the user, by id. What a live
    /// device of the account made is left out: a device that may write admits it by itself.
    #[must_use]
    pub fn late_assets(&self) -> Vec<LateAsset> {
        let mut late: Vec<LateAsset> = self
            .assets
            .values()
            .filter_map(|asset| {
                let records: Vec<LateRecord> = self
                    .late_of(asset)
                    .filter(|late| !is_own_and_live(&late.core.created_by_device, &self.directory))
                    .map(LateRecord::from)
                    .collect();
                (!records.is_empty()).then_some(LateAsset {
                    asset_id: asset.asset_id,
                    album_id: asset.album_id,
                    records,
                })
            })
            .collect();
        late.sort_by_key(|asset| asset.asset_id);
        late
    }

    /// Admit every late record of `asset_id`, a photo this library holds, by the user's decision.
    /// Returns how many there were. Each was verified in every other respect when the library took
    /// it.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] for a photo the library does not hold,
    /// [`LifecycleError::AlbumReadOnly`] when this device holds no write key of its album, and a
    /// keystore that cannot be written.
    pub fn admit_held_asset(&mut self, asset_id: &Uuid) -> Result<usize> {
        let asset = self
            .assets
            .get(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        let album_id = asset.album_id;
        let late: Vec<(Uuid, Hash32)> = self
            .late_of(asset)
            .map(|manifest| (*asset_id, manifest.statement_hash()))
            .collect();
        let admitted = late.len();
        if admitted > 0 {
            self.admit(album_id, late)?;
        }
        Ok(admitted)
    }

    /// Build the set of admitted records of each closed epoch this device lacks from the records it
    /// holds, and keep a set only when it is the one its epoch was closed with. A device that
    /// recovered from an escrow lacks the sets that the escrow had no room for. Then admit the late
    /// records of the account's own that this library holds.
    ///
    /// Run it once the library has caught up with the feed. A set stays unknown when a record of it
    /// is nowhere to be had any more: its photo was purged, a checkpoint replaced it, or its author
    /// signed it again before it was sent.
    ///
    /// # Errors
    ///
    /// A keystore that cannot be written.
    #[tracing::instrument(skip_all)]
    pub fn rebuild_admitted(&mut self) -> Result<Rebuilt> {
        let mut outcome = Rebuilt::default();
        let mut albums: Vec<Uuid> = self.authorities.keys().copied().collect();
        albums.sort_unstable();
        for album_id in albums {
            let learned = self.rebuild_album(album_id);
            let unknown = self.authorities.get(&album_id).map(unknown_epochs);
            let named = |epoch: u32| ClosedEpoch { album_id, epoch };
            outcome.rebuilt.extend(learned.into_iter().map(named));
            outcome
                .unknown
                .extend(unknown.into_iter().flatten().map(named));
        }
        if !outcome.rebuilt.is_empty() {
            self.persist_albums()?;
        }
        // What could not be judged before may be late now.
        self.admit_all_held()?;
        tracing::info!(
            rebuilt = outcome.rebuilt.len(),
            unknown = outcome.unknown.len(),
            "the sets of admitted records were checked"
        );
        Ok(outcome)
    }

    /// Learn what can be learned of `album_id`'s epochs, and return those that were. One set may be
    /// what tells another apart, so it goes on until nothing more is learned.
    fn rebuild_album(&mut self, album_id: Uuid) -> Vec<u32> {
        let mut learned = Vec::new();
        loop {
            let before = learned.len();
            let unknown = self.authorities.get(&album_id).map(unknown_epochs);
            for epoch in unknown.into_iter().flatten() {
                let candidates = self.candidates(album_id, epoch);
                let Some(authority) = self.authorities.get_mut(&album_id) else {
                    break;
                };
                if candidates
                    .into_iter()
                    .any(|set| authority.learn_records(AmkVersion(epoch), set))
                {
                    tracing::info!(%album_id, epoch, "the set of an epoch's admitted records was rebuilt");
                    learned.push(epoch);
                }
            }
            if learned.len() == before {
                learned.sort_unstable();
                return learned;
            }
        }
    }

    /// The sets `epoch` of `album_id` may have been closed over: the records signed under it, and
    /// those with the ones of earlier epochs that nothing else admitted, which may have been
    /// admitted late while it was open.
    fn candidates(&self, album_id: Uuid, epoch: u32) -> Vec<AdmittedRecords> {
        let Some(authority) = self.authorities.get(&album_id) else {
            return Vec::new();
        };
        let ceiling = authority.epoch_ceiling().0;
        let elsewhere = |(asset_id, hash): &(Uuid, Hash32)| {
            authority.open_records().contains(asset_id, hash)
                || (1..ceiling)
                    .filter_map(|epoch| authority.records_of(AmkVersion(epoch)))
                    .any(|set| set.contains(asset_id, hash))
        };
        let of_epoch = |epoch: u32| {
            self.records_held(album_id, AmkVersion(epoch))
                .filter(|record| !elsewhere(record))
        };
        let own: AdmittedRecords = of_epoch(epoch).collect();
        let earlier: Vec<(Uuid, Hash32)> = (1..epoch).flat_map(of_epoch).collect();
        if earlier.is_empty() {
            return vec![own];
        }
        let with_late = own.iter().chain(earlier).collect();
        vec![own, with_late]
    }
}

/// The closed epochs whose admitted records `authority` does not hold.
fn unknown_epochs(authority: &Authority) -> Vec<u32> {
    (1..authority.epoch_ceiling().0)
        .filter(|epoch| authority.records_of(AmkVersion(*epoch)).is_none())
        .collect()
}

#[cfg(test)]
mod tests;

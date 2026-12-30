//! The original a `replace` displaced, held until the replacement is in custody
//! (design/transfer/durability, Verify Before Destroy).
//!
//! A replaced original may be the only copy of the photo as it was before the edit, and until
//! the server holds the edit it is also the only way back. So it is linked aside under
//! `.library/superseded/` before the new one takes its name, and discarded only when the release
//! gate passes for the asset as it now stands. A copy this device fetched from the server is not
//! irreplaceable and is dropped as soon as the replacement is written.
//!
//! The copy's name carries its digest, so a replacement that never finished is recognised on the
//! next open, when the signed sidecar still names the old original, and the old original is put
//! back.

use std::fs;
use std::path::{Path, PathBuf};

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::verify_asset::VerifyOutcome;
use uuid::Uuid;

use super::import::{create_dir_durable, hash_file, sync_dir_entries};
use super::{AssetState, LifecycleError, Result, Workspace};
use crate::library::{ReleaseDecision, ReleaseGate, StorageVerifier, release_blobs};

fn superseded_dir(root: &Path) -> PathBuf {
    root.join(".library").join("superseded")
}

/// One held original: the asset it was, and the digest it had.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupersededOriginal {
    /// The asset.
    pub asset_id: Uuid,
    /// The digest the asset's sidecar named while this was its original.
    pub hash: Hash32,
    /// The held file.
    pub path: PathBuf,
}

/// Read a held copy's name, `{asset}.{hash}.{ext}`.
fn parse(path: PathBuf) -> Option<SupersededOriginal> {
    let name = path.file_name()?.to_str()?.to_owned();
    let mut parts = name.splitn(3, '.');
    let asset_id = Uuid::parse_str(parts.next()?).ok()?;
    let hash = Hash32::from_hex(parts.next()?).ok()?;
    parts.next()?;
    Some(SupersededOriginal {
        asset_id,
        hash,
        path,
    })
}

fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(LifecycleError::Io(format!(
            "remove {}: {e}",
            path.display()
        ))),
        _ => Ok(()),
    }
}

impl Workspace {
    /// Every original held because a replacement displaced it.
    pub fn superseded_originals(&self) -> Vec<SupersededOriginal> {
        let Ok(entries) = fs::read_dir(superseded_dir(&self.root)) else {
            return Vec::new();
        };
        let mut held: Vec<_> = entries
            .filter_map(std::result::Result::ok)
            .filter_map(|entry| parse(entry.path()))
            .collect();
        held.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        held
    }

    /// Hold `asset`'s original before a replacement takes its name. `None` when it is not on
    /// this device.
    pub(super) fn hold_superseded(&self, asset: &AssetState) -> Result<Option<SupersededOriginal>> {
        if !self.has_original(&asset.asset_id) {
            return Ok(None);
        }
        let dir = superseded_dir(&self.root);
        create_dir_durable(&dir)?;
        let held = SupersededOriginal {
            asset_id: asset.asset_id,
            hash: asset.sidecar.hash,
            path: dir.join(format!(
                "{}.{}.{}",
                asset.asset_id.simple(),
                asset.sidecar.hash.to_hex(),
                asset.ext
            )),
        };
        // A copy still here may be the only good one: an undo that could not put it back leaves
        // the failed replacement under the original's name.
        if hash_file(&held.path).is_ok_and(|found| found == held.hash) {
            tracing::info!(asset_id = %asset.asset_id, held = %held.path.display(), "replace: the displaced original is held already");
            return Ok(Some(held));
        }
        remove(&held.path)?;
        let original = self.media_path(asset);
        // A second name for the same bytes: the replacement is renamed over the first, which
        // leaves these untouched. A file system without links gets a copy.
        if fs::hard_link(&original, &held.path).is_err() {
            fs::copy(&original, &held.path)
                .and_then(|_| fs::File::open(&held.path)?.sync_all())
                .map_err(|e| LifecycleError::Io(format!("hold {}: {e}", held.path.display())))?;
        }
        sync_dir_entries(&dir)?;
        tracing::info!(asset_id = %asset.asset_id, held = %held.path.display(), "replace: the displaced original is held");
        Ok(Some(held))
    }

    /// End a replacement that was written: a copy the server can give back is dropped, and one
    /// this device was the source of waits for [`Self::release_superseded`].
    pub(super) fn settle_replaced(&self, held: &SupersededOriginal, fetched: bool) -> Result<()> {
        if fetched {
            tracing::debug!(asset_id = %held.asset_id, "replace: the displaced original came from the server; not held");
            return remove(&held.path);
        }
        Ok(())
    }

    /// Put back the original of any replacement that never finished: one whose held digest is
    /// still the one the signed sidecar names. A failure costs a log line, and the copy stays.
    pub(super) fn restore_superseded(&self) {
        for held in self.superseded_originals() {
            let Some(asset) = self.assets.get(&held.asset_id) else {
                continue;
            };
            if asset.sidecar.hash != held.hash || !self.is_in_place(&held.asset_id) {
                continue;
            }
            let original = self.media_path(asset);
            let intact = hash_file(&original).is_ok_and(|found| found == held.hash);
            let settled = if intact {
                remove(&held.path)
            } else {
                fs::rename(&held.path, &original)
                    .map_err(|e| LifecycleError::Io(format!("restore {}: {e}", original.display())))
                    .and_then(|()| original.parent().map_or(Ok(()), sync_dir_entries))
            };
            match settled {
                Ok(()) => tracing::warn!(
                    asset_id = %held.asset_id,
                    restored = !intact,
                    "replace: an unfinished replacement was undone"
                ),
                Err(error) => tracing::error!(
                    asset_id = %held.asset_id,
                    %error,
                    "replace: the displaced original could not be put back; its copy is kept"
                ),
            }
        }
    }

    /// Discard the originals `asset_id`'s replacements displaced, if the server holds the asset
    /// as it now stands: the gate every irreplaceable local copy passes. On a `Retain` they
    /// stay.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] when the workspace does not hold `asset_id`, and
    /// [`LifecycleError::Io`] when a cleared copy cannot be removed.
    #[tracing::instrument(skip(self, verifier), fields(%asset_id))]
    pub fn release_superseded<V: StorageVerifier + ?Sized>(
        &self,
        verifier: &V,
        asset_id: Uuid,
    ) -> Result<ReleaseDecision> {
        let asset = self
            .assets
            .get(&asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        let hashes: Vec<Hash32> = release_blobs(asset)
            .iter()
            .map(|blob| blob.ciphertext_hash)
            .collect();
        let accepted = self
            .verify(&asset_id)
            .is_ok_and(|outcome| outcome == VerifyOutcome::Accept)
            && self.chain_is_admitted(asset);
        let decision = ReleaseGate::new(verifier).may_release(asset_id, &hashes, accepted);
        if decision.is_release() {
            self.remove_superseded(&asset_id)?;
        }
        tracing::info!(
            ?decision,
            "replace: the gate decided on the displaced originals"
        );
        Ok(decision)
    }

    /// Remove every held original of `asset_id`, ungated: a release that passed, or a purge.
    pub(super) fn remove_superseded(&self, asset_id: &Uuid) -> Result<()> {
        self.superseded_originals()
            .iter()
            .filter(|held| held.asset_id == *asset_id)
            .try_for_each(|held| remove(&held.path))
    }
}

#[cfg(test)]
pub(super) mod tests;

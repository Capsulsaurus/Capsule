//! This device's copy of the account's escrows, and checking a recovery secret against it (SSoT:
//! [Backup — Recovery Kit]).
//!
//! The server holds the only other copy. A device keeps the sealed bytes so that they can be stored
//! again on a server that lost them, and so that a kit can be written without asking it.
//!
//! [Backup — Recovery Kit]: https://docs/design/backup-recovery/#recovery-kit

use std::fs;
use std::path::PathBuf;

use capsule_core::backup::kit::{KitAlbum, RecoveryKit};
use capsule_core::backup::{VerifyOutcome, verify_recovery_secret};
use capsule_core::cbor;
use capsule_core::crypto::escrow_write::{RootEscrow, next_generation};
use capsule_core::crypto::keys::PersistedAlbum;
use capsule_core::crypto::pwkdf::WrappedSecret;
use uuid::Uuid;

use super::{LifecycleError, Result, Workspace};
use crate::utils::paths::write_durable;

/// The file under `.library/`.
const COPY_FILE: &str = "recovery-copy.cbor";

impl Workspace {
    /// Keep `root` and `albums`, as the server serves them, beside the library.
    ///
    /// An album the server lacks stays in the copy, and so does whatever is newer than what the
    /// server serves: the copy is there for a server that lost something. `root` is kept only when
    /// its recovery key is the one this account's directory names. Under the key the copy has too it
    /// is newer by its signed generation, and under another it replaces the copy, whose secret is no
    /// longer the account's. An album is kept only when its keys open, and is newer by its epoch.
    /// The generation the server gives an album is signed for nobody here, so it only decides
    /// between two of one epoch.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Io`] when it cannot be written, or the copy there does not read.
    #[tracing::instrument(skip_all, fields(generation = root.generation(), albums = albums.len()))]
    pub fn keep_recovery_copy(&self, root: &RootEscrow, albums: Vec<KitAlbum>) -> Result<()> {
        let named = self.directory.core.recovery.as_ref();
        let ours = root.confirmed(self.account.user_id)
            && root.write.as_ref().map(|write| &write.recovery) == named.map(|held| &held.anchor);
        let held = self.recovery_copy()?;
        let anchor = |root: &RootEscrow| root.write.as_ref().map(|write| write.recovery.clone());
        let newer = held.as_ref().is_none_or(|held| {
            held.root.generation() <= root.generation() || anchor(&held.root) != anchor(root)
        });
        let root = match (&held, ours && newer) {
            (_, true) => root.clone(),
            (Some(held), false) => held.root.clone(),
            (None, false) => {
                tracing::warn!(
                    "the escrow is not one this account's directory names; no copy kept"
                );
                return Ok(());
            }
        };
        let mut kept = held.as_ref().map_or_default(|held| held.albums.clone());
        for album in albums {
            let Some(offered) = self.copied_epoch(&album) else {
                tracing::warn!(album_id = %album.album_id, "the album's escrow does not open; not copied");
                continue;
            };
            match kept.iter_mut().find(|kept| kept.album_id == album.album_id) {
                Some(kept)
                    if self.copied_epoch(kept).is_some_and(|epoch| {
                        (epoch, kept.generation) > (offered, album.generation)
                    }) =>
                {
                    tracing::debug!(album_id = %album.album_id, "the album's escrow is an old one; not copied");
                }
                Some(kept) => *kept = album,
                None => kept.push(album),
            }
        }
        let copy = RecoveryKit::new(self.account.user_id, root, kept);
        if held.as_ref() == Some(&copy) {
            return Ok(());
        }
        write_durable(&self.recovery_copy_path(), &copy.to_bytes())
            .map_err(|error| LifecycleError::Io(error.to_string()))?;
        tracing::info!(
            albums = copy.albums.len(),
            "the copy of the recovery backup is kept"
        );
        Ok(())
    }

    /// The newest epoch whose keys `album` holds, or `None` when it does not open.
    fn copied_epoch(&self, album: &KitAlbum) -> Option<u32> {
        self.account
            .open_either(|master| {
                PersistedAlbum::open_escrow(&album.sealed, master, album.album_id)
            })
            .ok()
            .map(|opened| opened.current_epoch)
    }

    /// The copy, or `None` when none was kept yet.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Io`] when it does not read, and [`LifecycleError::NotFound`] when it is
    /// another account's.
    pub fn recovery_copy(&self) -> Result<Option<RecoveryKit>> {
        let bytes = match fs::read(self.recovery_copy_path()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(LifecycleError::Io(error.to_string())),
        };
        let copy = RecoveryKit::from_bytes(&bytes)
            .map_err(|error| LifecycleError::Io(format!("recovery copy: {error}")))?;
        // A library takes the account's id once, before it has assets, and may have a copy by then.
        Ok((copy.user_id == self.account.user_id).then_some(copy))
    }

    /// The albums whose escrow the server lost, or went back on, given all it `held` now: each
    /// signed again from the copy, for the caller to store. This device need not hold the album.
    ///
    /// Each goes on above the generation the copy has, so an escrow signed before the loss is never
    /// the next one. A slot that does not open here is left alone: the copy says nothing of it.
    ///
    /// # Errors
    ///
    /// Those of [`recovery_copy`](Self::recovery_copy), and [`LifecycleError::Crypto`] when the
    /// device's signer refuses.
    pub fn restored_album_escrows(&self, held: &[KitAlbum]) -> Result<Vec<(Uuid, Vec<u8>)>> {
        let Some(copy) = self.recovery_copy()? else {
            return Ok(Vec::new());
        };
        let mut lost = Vec::new();
        for album in copy.albums {
            // Sealed under a master key the account no longer has: it would open to nobody.
            let Some(copied) = self.copied_epoch(&album) else {
                tracing::warn!(album_id = %album.album_id, "the copy of the album's escrow does not open; not restored");
                continue;
            };
            let slot = held.iter().find(|held| held.album_id == album.album_id);
            let behind =
                slot.is_none_or(|slot| self.copied_epoch(slot).is_some_and(|epoch| copied > epoch));
            if behind {
                let at = slot.map_or(0, |slot| slot.generation);
                let next = next_generation(at, album.generation);
                let signed = self.sign_album_escrow(album.sealed, album.album_id, next)?;
                lost.push((album.album_id, signed));
            }
        }
        Ok(lost)
    }

    /// The generation to store `album_id`'s escrow under, over a slot at `at`, 0 for an empty one.
    /// After a loss it goes on above the one in the copy.
    ///
    /// # Errors
    ///
    /// Those of [`recovery_copy`](Self::recovery_copy).
    pub fn next_album_generation(&self, album_id: &Uuid, at: u64) -> Result<u64> {
        if at > 0 {
            return Ok(next_generation(at, 0));
        }
        let copied = self.recovery_copy()?.and_then(|copy| {
            copy.albums
                .iter()
                .find(|album| album.album_id == *album_id)
                .map(|album| album.generation)
        });
        Ok(next_generation(0, copied.unwrap_or(0)))
    }

    /// Whether `secret` opens the copy to this account's master key. Nothing leaves the device.
    /// `None` when there is no copy to check against.
    ///
    /// # Errors
    ///
    /// Those of [`recovery_copy`](Self::recovery_copy), and [`LifecycleError::Cbor`] when the
    /// wrapped key does not read.
    pub fn check_recovery_secret(&self, secret: &[u8]) -> Result<Option<VerifyOutcome>> {
        let Some(copy) = self.recovery_copy()? else {
            return Ok(None);
        };
        let wrapped: WrappedSecret = cbor::from_slice(&copy.root.blobs.wrapped_master)
            .map_err(|error| LifecycleError::Cbor(error.to_string()))?;
        let outcome = verify_recovery_secret(&wrapped, secret, self.account.master.as_bytes());
        tracing::info!(?outcome, "recovery secret checked on this device");
        Ok(Some(outcome))
    }

    fn recovery_copy_path(&self) -> PathBuf {
        self.root.join(".library").join(COPY_FILE)
    }
}

#[cfg(test)]
mod tests;

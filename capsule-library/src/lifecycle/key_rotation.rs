//! Replacing the account's identity key and master key on this device (SSoT:
//! [Keys — Replacing the Account's Keys]).
//!
//! The new keys are kept in the recovery backup before anything uses them, so whoever has the
//! recovery secret can finish what stopped half way, on this device or a new one. The library
//! itself changes keys in one write.
//!
//! [Keys — Replacing the Account's Keys]: https://docs/design/cryptography/keys/#replacing-the-accounts-keys

use std::fs;
use std::path::PathBuf;

use capsule_core::cbor;
use capsule_core::crypto::CryptoError;
use capsule_core::crypto::escrow_write::{RootAuthority, RootBlobs, RootEscrow, next_generation};
use capsule_core::crypto::keys::directory::DirectoryError;
use capsule_core::crypto::keys::{
    Account, AccountFile, AccountKeys, AlbumStore, AlbumStoreError, DeviceDirectory,
    HybridSigningKey, MasterKey, PersistedAlbum,
};
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::crypto::pwkdf::{self, WrapPurpose};
use capsule_core::crypto::recovery_key::{ChangedKey, KeyChange};
use uuid::Uuid;

use super::{LifecycleError, Result, Workspace, now_rfc3339};
use crate::account::DeviceSignerRecord;
use crate::album_store::AlbumStoreFile;
use crate::utils::paths::write_durable;

/// The account's root keys, new or in force. The bytes stay inside.
#[derive(Clone)]
pub struct RootKeys(AccountKeys);

impl std::fmt::Debug for RootKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RootKeys(****)")
    }
}

impl RootKeys {
    /// The public half of the identity key.
    #[must_use]
    pub fn identity(&self) -> capsule_core::crypto::keys::HybridVerifyingKey {
        self.0.identity.key.verifying_key()
    }

    /// The identity key these replace, until the replacement is finished.
    #[must_use]
    pub fn replaces(&self) -> Option<&capsule_core::crypto::keys::HybridVerifyingKey> {
        self.0.identity.replaced.unfinished.as_ref()
    }
}

impl Workspace {
    /// Whether this library has new keys and some of what the server stores for the account may
    /// still be under the ones before.
    #[must_use]
    pub fn key_replacement_unfinished(&self) -> bool {
        self.account.replaced.unfinished.is_some()
    }

    /// The account's keys as they stand here.
    #[must_use]
    pub fn root_keys(&self) -> RootKeys {
        RootKeys(self.account.keys())
    }

    /// Make a new identity key and master key for the account. Nothing uses or keeps them yet.
    #[must_use]
    pub fn new_root_keys(&self) -> RootKeys {
        RootKeys(self.account.new_keys())
    }

    /// The keys the recovery backup `escrow` holds, when they are not the ones in force here but
    /// replace them: a replacement that began and that this library has not taken up. `None` when
    /// they are the ones in force.
    ///
    /// `secret` opens the backup, and only somebody who has it could have made it, so what it holds
    /// is believed without the server's word.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Crypto`] when `secret` does not open it, and
    /// [`LifecycleError::UntrustedEscrow`] when its keys do not follow this library's: the account
    /// went on without this device.
    pub fn escrowed_root_keys(
        &self,
        escrow: &RootEscrow,
        secret: &[u8],
    ) -> Result<Option<RootKeys>> {
        let wrapped = cbor::from_slice(&escrow.blobs.wrapped_master)
            .map_err(|error| LifecycleError::Cbor(error.to_string()))?;
        let master: [u8; 32] = pwkdf::unwrap(WrapPurpose::RecoveryEscrow, &wrapped, secret)?
            .as_slice()
            .try_into()
            .map_err(|_| CryptoError::Malformed("master key wrong length"))?;
        let master = MasterKey::from_bytes(master);
        let identity = Account::open_sealed_identity(
            &master,
            self.account.user_id,
            &escrow.blobs.sealed_identity,
        )?;
        let own = self.account.user_ik.verifying_key();
        if identity.key.verifying_key() == own {
            return Ok(None);
        }
        let follows = identity.replaced.unfinished.as_ref() == Some(&own)
            && identity
                .replaced
                .masters
                .last()
                .is_some_and(|before| before.as_bytes() == self.account.master.as_bytes());
        if !follows {
            return Err(self.untrusted_escrow("its keys do not follow this library's"));
        }
        Ok(Some(RootKeys(AccountKeys { master, identity })))
    }

    /// The recovery backup that follows `current` and holds `keys`, under the same secret and the
    /// same recovery key, which `recovery` is.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::UntrustedEscrow`] when `current` is unsigned, and
    /// [`LifecycleError::Crypto`] when `params` is a refused cost.
    pub fn escrow_root_keys(
        &self,
        keys: &RootKeys,
        current: &RootEscrow,
        secret: &[u8],
        recovery: &HybridSigningKey,
        params: Argon2Params,
    ) -> Result<RootEscrow> {
        let write = current
            .write
            .as_ref()
            .ok_or_else(|| self.untrusted_escrow("it is not signed"))?;
        let user_id = self.account.user_id;
        let wrapped = pwkdf::wrap_with(
            WrapPurpose::RecoveryEscrow,
            keys.0.master.as_bytes(),
            secret,
            params,
        )?;
        let blobs = RootBlobs {
            wrapped_master: cbor::to_canonical_vec(&wrapped)
                .map_err(|error| LifecycleError::Cbor(error.to_string()))?,
            sealed_identity: keys.0.sealed_identity(user_id),
        };
        Ok(RootEscrow::sign(
            blobs,
            user_id,
            next_generation(current.generation(), 0),
            write.recovery.clone(),
            recovery,
            RootAuthority::Recovery,
            recovery,
        ))
    }

    /// The directory that puts the identity key of `keys` in force: `published`, which is under the
    /// key it replaces, with this device listed, every other one revoked, and the change signed by
    /// `recovery`.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::UntrustedDirectory`] when `published` is not this account's, or does not
    /// name `recovery`, without which neither the server nor a peer follows the change,
    /// [`LifecycleError::DirectoryRolledBack`] when it is older than one this library took, and
    /// [`LifecycleError::Directory`] when it lists this device as revoked.
    pub fn rotated_directory(
        &self,
        published: &DeviceDirectory,
        keys: &RootKeys,
        recovery: &HybridSigningKey,
    ) -> Result<DeviceDirectory> {
        let untrusted = |reason: &str| {
            tracing::warn!(reason, "the published directory cannot be rotated");
            LifecycleError::UntrustedDirectory(reason.to_owned())
        };
        let before = keys
            .replaces()
            .ok_or_else(|| untrusted("the account's keys replace none"))?;
        if !published.verify(before) || published.core.user_id != self.account.user_id {
            return Err(untrusted("it is not signed by the identity key replaced"));
        }
        // What is signed here lists the devices of `published`, so an older one would drop some.
        self.note_floor(published)?;
        let own = self.device_id();
        let mut core = published.core.clone();
        match core.devices.iter().find(|device| device.device_id == own) {
            Some(device) if device.revoked_at.is_some() => {
                return Err(DirectoryError::EntryRevoked(own).into());
            }
            Some(_) => core.directory_version += 1,
            None => {
                let entry = self.directory.device(&own).cloned().ok_or_else(|| {
                    LifecycleError::NotFound(format!("device {own} in its own directory"))
                })?;
                core.add_device(entry, now_rfc3339())?;
            }
        }
        core.updated_at = now_rfc3339();
        for device in &mut core.devices {
            if device.device_id != own && device.revoked_at.is_none() {
                device.revoked_at = Some(core.updated_at.clone());
            }
        }
        let version = core.directory_version;
        let named = core
            .recovery
            .as_mut()
            .filter(|named| named.anchor.key == recovery.verifying_key())
            .ok_or_else(|| untrusted("it does not name the recovery key in force"))?;
        named.changes.push(KeyChange::sign(
            recovery,
            self.account.user_id,
            ChangedKey::Identity,
            before.clone(),
            keys.identity(),
            version,
        ));
        Ok(core.sign(&keys.0.identity.key))
    }

    /// Refuse a passphrase that is not the library's.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Crypto`] when it is not, and [`LifecycleError::Io`] when the account file
    /// does not read.
    pub fn check_passphrase(&self, passphrase: &[u8]) -> Result<()> {
        if self.account_file()?.opens_with(passphrase)? {
            Ok(())
        } else {
            Err(CryptoError::Auth("the passphrase does not open this library").into())
        }
    }

    /// Put `keys` in force in this library, with `published`, the directory under them. One write
    /// of the account file does it: before it the library is as it was, and after it everything
    /// opens under the new master key or, until it is sealed again, the one before.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Crypto`] when `passphrase` is not the library's,
    /// [`LifecycleError::UntrustedDirectory`] when `published` is not under `keys`, and
    /// [`LifecycleError::Io`] when a file cannot be written. The library keeps its keys unless its
    /// account file was written.
    #[tracing::instrument(skip_all)]
    pub fn take_root_keys(
        &mut self,
        passphrase: &[u8],
        keys: RootKeys,
        published: &DeviceDirectory,
    ) -> Result<()> {
        self.check_passphrase(passphrase)?;
        if !published.verify(&keys.identity()) {
            return Err(LifecycleError::UntrustedDirectory(
                "it is not under the new identity key".to_owned(),
            ));
        }
        if published
            .device(&self.device_id())
            .is_none_or(|device| device.revoked_at.is_some())
        {
            return Err(LifecycleError::UntrustedDirectory(
                "it does not list this device".to_owned(),
            ));
        }
        self.note_floor(published)?;
        let before = self.account.keys();
        self.account.take_keys(keys.0);
        let written = self
            .account
            .to_file_with(passphrase, self.argon2_params)
            .map_err(LifecycleError::from)
            .and_then(|file| self.write_account_file(&file));
        if let Err(error) = written {
            self.account.take_keys(before);
            return Err(error);
        }
        tracing::info!("the account's new identity key and master key are in force here");
        self.reseal_local()?;
        self.extend_account_directory(published)?;
        Ok(())
    }

    /// Seal `album_id`'s escrow again under the master key in force, as `generation` of its slot,
    /// keeping all it holds, whether or not this device has the album. `None` when it is not sealed
    /// under the key before.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::AlbumStore`] when it opens under the key before and does not decode, and
    /// [`LifecycleError::Crypto`] when the device's signer refuses.
    pub fn reseal_album_escrow(
        &self,
        album_id: Uuid,
        blob: &[u8],
        generation: u64,
    ) -> Result<Option<Vec<u8>>> {
        let open = |master: &MasterKey| PersistedAlbum::open_escrow(blob, master, album_id);
        if open(&self.account.master).is_ok() {
            return Ok(None);
        }
        let album = match self.account.open_either(open) {
            Ok(album) => album,
            Err(AlbumStoreError::Crypto(_)) => {
                tracing::warn!(%album_id, "an album key escrow is under neither master key; left as it is");
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let sealed = album.seal_escrow(&self.account.master)?;
        self.sign_album_escrow(sealed, album_id, generation)
            .map(Some)
    }

    /// The keys in force with their replacement marked finished: what the last recovery backup of a
    /// replacement holds.
    #[must_use]
    pub fn finished_root_keys(&self) -> RootKeys {
        let mut keys = self.account.keys();
        keys.identity.replaced.unfinished = None;
        RootKeys(keys)
    }

    /// Record that the replacement is finished: nothing is opened under the master key before any
    /// more, except upload links made under it. Call it once the server holds
    /// [`finished_root_keys`](Self::finished_root_keys). Every album is then due a new epoch.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Io`] when a file cannot be written. The replacement is then unfinished.
    pub fn finish_key_replacement(&mut self) -> Result<()> {
        self.reseal_local()?;
        // Whoever has the old keys has every album's.
        self.make_albums_due()?;
        let before = self.account.replaced.unfinished.take();
        let mut file = self.account_file()?;
        file.reseal_identity(&self.account);
        if let Err(error) = self.write_account_file(&file) {
            self.account.replaced.unfinished = before;
            return Err(error);
        }
        tracing::info!("the replacement of the account's keys is finished");
        Ok(())
    }

    /// Seal the library's own files under the master key in force.
    fn reseal_local(&self) -> Result<()> {
        DeviceSignerRecord::reseal(&self.root, &self.account)?;
        if let Some(store) = <AlbumStore as AlbumStoreFile>::load(&self.root, &self.account)? {
            store.save(&self.root, &self.account)?;
        }
        Ok(())
    }

    fn account_file_path(&self) -> PathBuf {
        self.root.join(".library").join("account.cbor")
    }

    fn account_file(&self) -> Result<AccountFile> {
        let bytes = fs::read(self.account_file_path())
            .map_err(|error| LifecycleError::Io(error.to_string()))?;
        cbor::from_slice(&bytes).map_err(|error| LifecycleError::Cbor(error.to_string()))
    }

    fn write_account_file(&self, file: &AccountFile) -> Result<()> {
        let bytes = cbor::to_canonical_vec(file)
            .map_err(|error| LifecycleError::Cbor(error.to_string()))?;
        write_durable(&self.account_file_path(), &bytes)
            .map_err(|error| LifecycleError::Io(error.to_string()))
    }
}

#[cfg(test)]
mod tests;

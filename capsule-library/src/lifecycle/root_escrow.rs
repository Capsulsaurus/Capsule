//! What this device signs for the account's recovery slots on the server, and what it takes from
//! them (SSoT: [Backup — Master-Key Escrow], [Keys — Identity Rotation]).
//!
//! The server stores a recovery backup only when the account's own keys signed it, so a stolen
//! session changes nothing. And this device puts a recovery key in the account's directory only
//! when those keys signed the escrow that names it, so the server cannot put one there itself.
//!
//! [Backup — Master-Key Escrow]: https://docs/design/backup-recovery/#master-key-escrow
//! [Keys — Identity Rotation]: https://docs/design/cryptography/keys/#identity-rotation

use std::fs;
use std::path::PathBuf;

use capsule_core::cbor;
use capsule_core::crypto::escrow_write::{AlbumEscrow, RootAuthority, RootBlobs, RootEscrow};
use capsule_core::crypto::keys::{DeviceDirectory, HybridSigningKey};
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::crypto::pwkdf::{self, WrapPurpose};
use capsule_core::crypto::recovery_key::{
    ChangedKey, DirectoryRecovery, KeyChange, RecoveryAnchor,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{LifecycleError, Result, Workspace, now_rfc3339};
use crate::utils::paths::write_durable;

/// The file under `.library/` that holds the escrow this device last saw in force.
const SEEN_FILE: &str = "escrow.cbor";

/// An escrow as the server's status names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeenEscrow {
    /// Its generation.
    pub generation: u64,
    /// The hash of its blobs, lowercase hex.
    pub digest: String,
}

/// How the escrow in force compares with the one this device last saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscrowChange {
    /// This device saw none before.
    First,
    /// The same one.
    Unchanged,
    /// A later one, which this device did not store.
    Replaced,
    /// An earlier one, or another under the same generation. No device does that: the server
    /// brought an old backup back.
    RolledBack,
}

impl Workspace {
    /// Wrap the master key under `secret` and sign it with the sealed identity as the account's
    /// recovery backup of `generation`.
    ///
    /// With `current`, the recovery key in force, the server takes it at once. Without it the
    /// identity key signs, which is enough for an account that has none and otherwise waits.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Crypto`] when `params` is a refused cost.
    #[tracing::instrument(skip_all, fields(generation, by_recovery_key = current.is_some()))]
    pub fn sign_root_escrow(
        &self,
        secret: &[u8],
        params: Argon2Params,
        generation: u64,
        current: Option<&HybridSigningKey>,
    ) -> Result<RootEscrow> {
        let user_id = self.account.user_id;
        let wrapped = pwkdf::wrap_with(
            WrapPurpose::RecoveryEscrow,
            self.account.master.as_bytes(),
            secret,
            params,
        )?;
        let blobs = RootBlobs {
            wrapped_master: cbor::to_canonical_vec(&wrapped)
                .map_err(|error| LifecycleError::Cbor(error.to_string()))?,
            sealed_identity: self.sealed_identity(),
        };
        let (key, anchor) = RecoveryAnchor::mint(secret, params, user_id)?;
        let (authority, authorizer) = match current {
            Some(current) => (RootAuthority::Recovery, current),
            None => (RootAuthority::Identity, &self.account.user_ik),
        };
        tracing::info!("recovery backup signed");
        Ok(RootEscrow::sign(
            blobs, user_id, generation, anchor, &key, authority, authorizer,
        ))
    }

    /// The recovery key of `escrow`, derived from the secret it was made under: what signs its
    /// successor so that it takes effect at once. `None` when the escrow is unsigned, and so
    /// names none.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Crypto`] when `secret` is not the one, or the escrow declares a refused
    /// cost.
    pub fn open_recovery_key(
        &self,
        escrow: &RootEscrow,
        secret: &[u8],
    ) -> Result<Option<HybridSigningKey>> {
        escrow
            .write
            .as_ref()
            .map(|write| write.recovery.open(secret, self.account.user_id))
            .transpose()
            .map_err(LifecycleError::from)
    }

    /// Sign `album_id`'s key escrow as `generation` of its slot, in the form the server stores.
    ///
    /// # Errors
    ///
    /// [`album_key_escrow`](Self::album_key_escrow)'s, and [`LifecycleError::Crypto`] when the
    /// device's signer refuses.
    pub fn sign_album_key_escrow(&self, album_id: &Uuid, generation: u64) -> Result<Vec<u8>> {
        self.sign_album_escrow(self.album_key_escrow(album_id)?, *album_id, generation)
    }

    pub(super) fn sign_album_escrow(
        &self,
        sealed: Vec<u8>,
        album_id: Uuid,
        generation: u64,
    ) -> Result<Vec<u8>> {
        let escrow = AlbumEscrow::sign(
            sealed,
            album_id,
            generation,
            &self.author(),
            self.device_signer(),
        )?;
        Ok(escrow.to_bytes())
    }

    /// Put the recovery key `escrow` names in this account's directory, and return the directory
    /// to publish. `None` when it is there already.
    ///
    /// `escrow` is the server's word for what is in force, so it is believed only when it is
    /// signed: by the recovery key the directory names, by `current`, or by the identity key.
    /// `current` is the recovery key it replaces, when the caller has it. That one then signs the
    /// change, and other accounts follow it without a warning.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::UntrustedEscrow`] when none of those keys signed it, with the directory
    /// unchanged.
    #[tracing::instrument(skip_all, fields(generation = escrow.generation()))]
    pub fn adopt_recovery_key(
        &mut self,
        escrow: &RootEscrow,
        current: Option<&HybridSigningKey>,
    ) -> Result<Option<DeviceDirectory>> {
        let user_id = self.account.user_id;
        let held = self.directory.core.recovery.clone();
        let Some(write) = escrow.write.as_ref() else {
            return Err(self.untrusted_escrow("it is not signed"));
        };
        if held
            .as_ref()
            .is_some_and(|held| held.anchor == write.recovery)
        {
            return Ok(None);
        }
        let current_public = current.map(HybridSigningKey::verifying_key);
        let signed = match write.authority {
            RootAuthority::Identity => {
                escrow.verify(user_id, &self.account.user_ik.verifying_key())
            }
            RootAuthority::Recovery => held
                .as_ref()
                .map(|held| &held.anchor.key)
                .into_iter()
                .chain(current_public.as_ref())
                .any(|key| escrow.verify(user_id, key)),
        };
        if !signed {
            return Err(self.untrusted_escrow("no key this device knows signed it"));
        }

        let version = self.directory.core.directory_version + 1;
        let mut changes = held.as_ref().map_or_default(|held| held.changes.clone());
        match (&held, current) {
            (Some(held), Some(current)) if held.anchor.key == current.verifying_key() => {
                changes.push(KeyChange::sign(
                    current,
                    user_id,
                    ChangedKey::Recovery,
                    held.anchor.key.clone(),
                    write.recovery.key.clone(),
                    version,
                ));
            }
            (Some(_), _) => tracing::warn!(
                "the recovery key changes without the earlier one's signature; other accounts will be warned"
            ),
            (None, _) => {}
        }
        let mut core = self.directory.core.clone();
        core.recovery = Some(DirectoryRecovery {
            anchor: write.recovery.clone(),
            changes,
        });
        core.directory_version = version;
        core.updated_at = now_rfc3339();
        self.adopt_directory(core.sign(&self.account.user_ik))?;
        tracing::info!(
            directory_version = version,
            "recovery key named in the directory"
        );
        Ok(Some(self.directory.clone()))
    }

    pub(super) fn untrusted_escrow(&self, reason: &str) -> LifecycleError {
        tracing::warn!(user_id = %self.account.user_id, reason, "the recovery backup in force is not trusted");
        LifecycleError::UntrustedEscrow(reason.to_owned())
    }

    /// The escrow this device last saw in force, or `None` when it saw none.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Io`] or [`LifecycleError::Cbor`] when what this device keeps does not
    /// read.
    pub fn seen_escrow(&self) -> Result<Option<SeenEscrow>> {
        match fs::read(self.seen_escrow_path()) {
            Ok(bytes) => cbor::from_slice(&bytes)
                .map(Some)
                .map_err(|error| LifecycleError::Cbor(error.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(LifecycleError::Io(error.to_string())),
        }
    }

    /// Compare the escrow in force with the one this device last saw, and change nothing.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Io`] or [`LifecycleError::Cbor`] when what this device keeps does not
    /// read: that is not "nothing was seen", which would hide a change.
    pub fn compare_escrow(&self, now: &SeenEscrow) -> Result<EscrowChange> {
        let Some(seen) = self.seen_escrow()? else {
            return Ok(EscrowChange::First);
        };
        Ok(if seen == *now {
            EscrowChange::Unchanged
        } else if now.generation > seen.generation {
            EscrowChange::Replaced
        } else {
            EscrowChange::RolledBack
        })
    }

    /// Remember `escrow` as the one this device has seen in force: its own store, or a change the
    /// person has been told of. One that is older than what it replaces is not remembered, so a
    /// server that brought back an old backup keeps being reported.
    ///
    /// # Errors
    ///
    /// Those of [`compare_escrow`](Self::compare_escrow), and [`LifecycleError::Io`] when it
    /// cannot be written.
    pub fn remember_escrow(&self, escrow: &SeenEscrow) -> Result<()> {
        match self.compare_escrow(escrow)? {
            EscrowChange::Unchanged | EscrowChange::RolledBack => return Ok(()),
            EscrowChange::First | EscrowChange::Replaced => {}
        }
        let bytes = cbor::to_canonical_vec(escrow)
            .map_err(|error| LifecycleError::Cbor(error.to_string()))?;
        write_durable(&self.seen_escrow_path(), &bytes)
            .map_err(|error| LifecycleError::Io(error.to_string()))
    }

    fn seen_escrow_path(&self) -> PathBuf {
        self.root.join(".library").join(SEEN_FILE)
    }
}

#[cfg(test)]
mod tests;

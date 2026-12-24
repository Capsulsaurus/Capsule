//! The client half of cross-device add (SSoT: [Device Enrollment § Cross-Device Add]): the
//! bundles this device advertises and the cross-sign that admits the new device. The wire form —
//! the payloads, their codec and the safety code — is `capsule_core::enrollment`, re-exported
//! here.
//!
//! [Device Enrollment § Cross-Device Add]: https://docs/design/device-enrollment/#cross-device-add

use std::path::Path;

use capsule_core::crypto::keys::{Account, DekPublic, DeviceDirectory, DeviceEntry, DeviceKeys};
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::crypto::rng;
pub use capsule_core::enrollment::*;
use uuid::Uuid;

use super::{LifecycleError, Result, Workspace, now_rfc3339};

/// A device that is joining an account: it has keys of its own and no library yet. Nothing of it is
/// written until the account's keys have arrived.
pub struct NewDevice {
    keys: DeviceKeys,
    advertised: EnrolleeKeys,
}

impl std::fmt::Debug for NewDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewDevice")
            .field("device_id", &self.keys.device_id)
            .finish_non_exhaustive()
    }
}

impl NewDevice {
    /// Make the keys of a new device, for one ceremony.
    #[must_use]
    pub fn generate() -> Self {
        let keys = DeviceKeys::generate(crate::ambient::system_ids());
        let advertised = EnrolleeKeys {
            device_id: keys.device_id,
            dsk_public: keys.dsk.verifying_key(),
            dek_public: DekPublic(keys.dek.public_bytes()),
            nonce: rng::random_array(),
        };
        Self { keys, advertised }
    }

    /// What this device commits to, reveals and computes its safety code over.
    #[must_use]
    pub fn advertised(&self) -> &EnrolleeKeys {
        &self.advertised
    }

    /// Create this device's library at `root` as one of the account's that `initiator` advertised,
    /// with the keys and the `directory` its other device sent. Only after the user confirmed the
    /// safety code over `initiator` and [`advertised`](Self::advertised).
    ///
    /// # Errors
    ///
    /// [`LifecycleError::UntrustedDirectory`] when `directory` is not signed by the identity key
    /// the code covered or does not list this device, and [`LifecycleError::Crypto`] when the keys
    /// do not open or are another account's. Nothing is written then.
    #[tracing::instrument(skip_all, fields(root = %root.display(), device_id = %self.keys.device_id))]
    pub fn create_library(
        self,
        root: &Path,
        passphrase: &[u8],
        params: Argon2Params,
        initiator: &InitiatorKeys,
        directory: &DeviceDirectory,
        sealed: &SealedKeys,
    ) -> Result<Workspace> {
        let refused = |reason: &str| {
            tracing::warn!(reason, "enrollment: the directory received is refused");
            LifecycleError::UntrustedDirectory(reason.to_owned())
        };
        if !directory.verify(&initiator.user_ik_public)
            || directory.core.user_id != initiator.user_id
        {
            return Err(refused("it is not signed by the identity key compared"));
        }
        if !directory.device(&self.keys.device_id).is_some_and(|entry| {
            entry.dsk_public == self.advertised.dsk_public
                && entry.dek_public.as_ref() == Some(&self.advertised.dek_public)
                && entry.revoked_at.is_none()
        }) {
            return Err(refused("it does not list this device under its own keys"));
        }
        let keys = sealed.open(&self.keys.dek, initiator, &self.advertised)?;
        let account = Account::with_device(initiator.user_id, keys, self.keys);
        let mut workspace = Workspace::create_from_account(root, passphrase, params, account)?;
        // The other device published it before it sent it, so a server that serves an older one
        // from here on is going back.
        workspace.note_published_directory(directory)?;
        workspace.adopt_directory(directory.clone())?;
        tracing::info!("enrollment: this device has a library of the account");
        Ok(workspace)
    }
}

impl Workspace {
    /// What this device advertises as the **initiator** of a cross-device add, with a nonce
    /// freshly drawn by this call. Call it once per ceremony and keep the result: it is both what
    /// A sends and what A computes its safety code over.
    pub fn enrollment_initiator_keys(&self) -> InitiatorKeys {
        InitiatorKeys {
            user_id: self.account.user_id,
            user_ik_public: self.account.user_ik.verifying_key(),
            device_id: self.account.device.device_id,
            dsk_public: self.device_signer.verifying_key(),
            nonce: rng::random_array(),
        }
    }

    /// Seal the account's keys for the device that advertised `enrollee`, in the ceremony where
    /// this one advertised `initiator`. Only after the safety codes matched.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::KeysUnfinished`] while the account's keys are being replaced, which may
    /// remove the device again, and [`LifecycleError::Crypto`] when the device's encryption key is
    /// of no known kind.
    pub fn seal_account_keys(
        &self,
        initiator: &InitiatorKeys,
        enrollee: &EnrolleeKeys,
    ) -> Result<SealedKeys> {
        if self.key_replacement_unfinished() {
            return Err(LifecycleError::KeysUnfinished);
        }
        Ok(SealedKeys::seal(&self.account.keys(), initiator, enrollee)?)
    }

    /// The directory that follows `published`, the account's, and also lists `entry`. This
    /// library's own does not change: publish the result, then take it with
    /// [`extend_account_directory`](Self::extend_account_directory).
    ///
    /// # Errors
    ///
    /// [`LifecycleError::UntrustedDirectory`] when `published` is not this account's, and
    /// [`LifecycleError::Directory`] when the entry's id or signing key is already listed or the
    /// entry is revoked.
    pub fn directory_with_device(
        &self,
        published: &DeviceDirectory,
        entry: DeviceEntry,
    ) -> Result<DeviceDirectory> {
        self.require_own_directory(published)?;
        let mut core = published.core.clone();
        core.add_device(entry, now_rfc3339()).inspect_err(|e| {
            tracing::warn!(error = %e, "enrollment: cross-sign refused");
        })?;
        Ok(core.sign(&self.account.user_ik))
    }

    /// The directory that follows `published`, the account's, with `device_id` revoked. Its entry
    /// stays, so what the device signed before still verifies. `None` when it is revoked already.
    /// Publish the result, then take it with
    /// [`extend_account_directory`](Self::extend_account_directory).
    ///
    /// # Errors
    ///
    /// [`LifecycleError::UntrustedDirectory`] when `published` is not this account's,
    /// [`LifecycleError::NotFound`] when it does not list the device, and
    /// [`LifecycleError::OwnDevice`] for this one, whose library could not go on.
    pub fn directory_without_device(
        &self,
        published: &DeviceDirectory,
        device_id: &Uuid,
    ) -> Result<Option<DeviceDirectory>> {
        self.require_own_directory(published)?;
        if *device_id == self.device_id() {
            return Err(LifecycleError::OwnDevice);
        }
        let mut core = published.core.clone();
        let entry = core
            .devices
            .iter_mut()
            .find(|entry| entry.device_id == *device_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("device {device_id}")))?;
        if entry.revoked_at.is_some() {
            return Ok(None);
        }
        let now = now_rfc3339();
        entry.revoked_at = Some(now.clone());
        core.directory_version += 1;
        core.updated_at = now;
        tracing::info!(%device_id, directory_version = core.directory_version, "device revoked in the next directory");
        Ok(Some(core.sign(&self.account.user_ik)))
    }

    /// **Cross-sign** a new device into this account's directory: append `entry` at the next
    /// `directory_version`, re-sign under the user IK, adopt it as this workspace's directory,
    /// and return it for publication and for relaying to the new device.
    ///
    /// Call this only after the safety codes matched. Refused with
    /// [`LifecycleError::Directory`], leaving the directory
    /// unchanged, when the entry's id or signing key is already listed or the entry is revoked.
    ///
    /// The re-signed directory is persisted beside the account before it is adopted, so
    /// [`open`](Self::open) restores it and the next directory this device signs builds on it;
    /// a failed write is a [`LifecycleError::Io`] and also leaves the
    /// directory unchanged. The caller still publishes the returned directory.
    #[tracing::instrument(skip_all, fields(device_id = %entry.device_id))]
    pub fn cross_sign_device(&mut self, entry: DeviceEntry) -> Result<DeviceDirectory> {
        let next = self.directory_with_device(&self.directory, entry)?;
        self.adopt_directory(next)?;
        tracing::info!(
            directory_version = self.directory.core.directory_version,
            devices = self.directory.core.devices.len(),
            "enrollment: device cross-signed into the directory"
        );
        Ok(self.directory.clone())
    }
}

#[cfg(test)]
mod tests;

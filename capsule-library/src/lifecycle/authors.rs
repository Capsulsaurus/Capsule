//! Other accounts' identity keys and device directories: who may have signed what is read from
//! an album this account does not own.
//!
//! A document names its author, and a document that names its own signer proves nothing. So the
//! caller says which account it expects, and that account's devices are read from here.

use std::fs;
use std::path::PathBuf;

use capsule_core::cbor;
use capsule_core::crypto::keys::{DeviceDirectory, HybridVerifyingKey};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{LifecycleError, Result, Workspace};
use crate::utils::paths::write_durable;

/// The folder under `.library/` that holds one file per known account.
const AUTHORS_DIR: &str = "authors";

/// What this device holds of another account.
#[derive(Serialize, Deserialize)]
struct KnownAuthor {
    /// The identity key pinned at first contact.
    identity: HybridVerifyingKey,
    /// The newest directory seen under it.
    directory: DeviceDirectory,
}

/// Why another account's identity key or device directory was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AuthorRefusal {
    /// The account is known under another identity key.
    #[error("its identity key is not the one this device pinned")]
    IdentityChanged,
    /// The directory does not verify under the identity key sent with it.
    #[error("its device directory does not verify under its identity key")]
    Unsigned,
    /// The directory names another account.
    #[error("its device directory names another account")]
    AnotherAccount,
    /// The directory is older than one already seen, or differs from it at the same version.
    #[error("its device directory is version {offered}, and this device has seen version {seen}")]
    RolledBack {
        /// The newest version this device holds.
        seen: u64,
        /// The version refused.
        offered: u64,
    },
}

impl Workspace {
    /// Take `directory` as the devices of the account `user_id`, whose identity key the server
    /// gave as `identity`.
    ///
    /// The first key seen for an account is pinned, on trust. From then on another key is
    /// refused, and so is a directory older than the newest one seen. Both survive a restart.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::UntrustedAuthor`] with the reason; what this device held is unchanged.
    #[tracing::instrument(
        skip(self, identity, directory),
        fields(directory_version = directory.core.directory_version)
    )]
    pub fn trust_author(
        &mut self,
        user_id: Uuid,
        identity: &HybridVerifyingKey,
        directory: &DeviceDirectory,
    ) -> Result<()> {
        let known = self.known_author(&user_id)?;
        if let Some(reason) = refusal(&user_id, known.as_ref(), identity, directory) {
            tracing::warn!(%reason, "author refused");
            return Err(LifecycleError::UntrustedAuthor { user_id, reason });
        }
        if user_id == self.account.user_id {
            // Its own devices are the workspace's directory, which has its own way in.
            return Ok(());
        }
        if known
            .as_ref()
            .is_some_and(|known| known.directory == *directory)
        {
            return Ok(());
        }
        let first_contact = known.is_none();
        let bytes = cbor::to_canonical_vec(&KnownAuthor {
            identity: identity.clone(),
            directory: directory.clone(),
        })
        .map_err(|e| LifecycleError::Cbor(e.to_string()))?;
        let path = self.author_path(&user_id);
        let io = |e: std::io::Error| LifecycleError::Io(e.to_string());
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(io)?;
        }
        write_durable(&path, &bytes).map_err(io)?;
        tracing::info!(
            first_contact,
            devices = directory.core.devices.len(),
            "author's device directory adopted"
        );
        Ok(())
    }

    /// The devices of the account `user_id`: this account's own, or those
    /// [`trust_author`](Self::trust_author) took last.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::UnknownAuthor`] when this device has never seen that account.
    pub fn author_directory(&self, user_id: &Uuid) -> Result<DeviceDirectory> {
        self.known_author(user_id)?
            .map(|known| known.directory)
            .ok_or(LifecycleError::UnknownAuthor(*user_id))
    }

    /// What this device holds of `user_id`, itself included. A file that does not read is an
    /// error and not a first contact, which would pin whatever key came next.
    fn known_author(&self, user_id: &Uuid) -> Result<Option<KnownAuthor>> {
        if *user_id == self.account.user_id {
            return Ok(Some(KnownAuthor {
                identity: self.account.user_ik.verifying_key(),
                directory: self.directory.clone(),
            }));
        }
        match fs::read(self.author_path(user_id)) {
            Ok(bytes) => cbor::from_slice(&bytes)
                .map(Some)
                .map_err(|e| LifecycleError::Cbor(e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(LifecycleError::Io(e.to_string())),
        }
    }

    /// Where `user_id`'s identity key and directory are kept.
    fn author_path(&self, user_id: &Uuid) -> PathBuf {
        self.root
            .join(".library")
            .join(AUTHORS_DIR)
            .join(format!("{user_id}.cbor"))
    }
}

/// Why `directory`, offered under `identity` for `user_id`, may not replace `known`.
fn refusal(
    user_id: &Uuid,
    known: Option<&KnownAuthor>,
    identity: &HybridVerifyingKey,
    directory: &DeviceDirectory,
) -> Option<AuthorRefusal> {
    if known.is_some_and(|known| known.identity != *identity) {
        return Some(AuthorRefusal::IdentityChanged);
    }
    if !directory.verify(identity) {
        return Some(AuthorRefusal::Unsigned);
    }
    if directory.core.user_id != *user_id {
        return Some(AuthorRefusal::AnotherAccount);
    }
    let seen = &known?.directory;
    let offered = directory.core.directory_version;
    let version = seen.core.directory_version;
    // A signature is not deterministic, so the same version is the same signed core.
    let rolled_back = offered < version || (offered == version && directory.core != seen.core);
    rolled_back.then_some(AuthorRefusal::RolledBack {
        seen: version,
        offered,
    })
}

#[cfg(test)]
mod tests;

//! The newest directory of its own account that this library took from the server (SSoT:
//! [Cryptography — Devices § Device Directory]).
//!
//! A server that goes back to an older directory brings a revoked device back. The library's own
//! directory does not tell, since it may be ahead of what was published, so the version and a hash
//! of the last one the server gave or took are kept beside it.
//!
//! [Cryptography — Devices § Device Directory]: https://docs/design/cryptography/devices/#device-directory

use std::fs;
use std::path::PathBuf;

use capsule_core::cbor;
use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::crypto::keys::DeviceDirectory;
use serde::{Deserialize, Serialize};

use super::{LifecycleError, Result, Workspace};
use crate::library::attestation_key_pins_path;
use crate::utils::paths::write_durable;

/// The file under `.library/`.
const SEEN_FILE: &str = "directory.seen.cbor";

/// What is remembered of the newest published directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SeenDirectory {
    version: u64,
    /// Over the signed core. A signature is not deterministic, and is not part of it.
    digest: Hash32,
}

impl SeenDirectory {
    fn of(published: &DeviceDirectory) -> Result<Self> {
        let core = cbor::to_canonical_vec(&published.core)
            .map_err(|error| LifecycleError::Cbor(error.to_string()))?;
        Ok(Self {
            version: published.core.directory_version,
            digest: hash_bytes(&core),
        })
    }
}

impl Workspace {
    /// Refuse a directory of this account that the server serves, when it is not signed by the
    /// identity key in force here, is older than one this library already took, or is another one of
    /// the same version. Nothing is remembered.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::UntrustedDirectory`], [`LifecycleError::DirectoryRolledBack`], and
    /// [`LifecycleError::Cbor`] when what this library remembers does not read, which is no first
    /// contact.
    pub fn check_published_directory(&self, published: &DeviceDirectory) -> Result<()> {
        self.require_own_directory(published)?;
        self.judge_floor(published).map(|_| ())
    }

    /// Take note that `published` is on the server: it was served, or a publish of it was accepted.
    /// An older one is refused from then on, across restarts.
    ///
    /// # Errors
    ///
    /// Those of [`check_published_directory`](Self::check_published_directory), and
    /// [`LifecycleError::Io`] when it cannot be written.
    pub fn note_published_directory(&self, published: &DeviceDirectory) -> Result<()> {
        self.require_own_directory(published)?;
        self.note_floor(published)
    }

    /// [`note_published_directory`](Self::note_published_directory), of a directory the caller
    /// verified under the identity key it was signed with, which need not be the one in force here.
    pub(super) fn note_floor(&self, published: &DeviceDirectory) -> Result<()> {
        let Some(offered) = self.judge_floor(published)? else {
            return Ok(());
        };
        let bytes = cbor::to_canonical_vec(&offered)
            .map_err(|error| LifecycleError::Cbor(error.to_string()))?;
        write_durable(&self.seen_directory_path(), &bytes)
            .map_err(|error| LifecycleError::Io(error.to_string()))?;
        tracing::debug!(
            directory_version = offered.version,
            "the newest published directory is remembered"
        );
        Ok(())
    }

    /// What to remember of `published`, or `None` when it is what is remembered. Its signature is
    /// the caller's to check.
    fn judge_floor(&self, published: &DeviceDirectory) -> Result<Option<SeenDirectory>> {
        let offered = SeenDirectory::of(published)?;
        let Some(seen) = self.seen_directory()? else {
            return Ok(Some(offered));
        };
        if seen == offered {
            return Ok(None);
        }
        if offered.version <= seen.version {
            tracing::warn!(
                seen = seen.version,
                offered = offered.version,
                "the server went back to an earlier directory of this account; refused"
            );
            return Err(LifecycleError::DirectoryRolledBack {
                seen: seen.version,
                offered: offered.version,
            });
        }
        Ok(Some(offered))
    }

    /// Whether this library is known to have no account on any server, so that nothing of it was
    /// ever sent. Each of these says that it may have one: a published directory it took, a server
    /// key it pinned, an escrow of its keys, another device, and a directory past the first version,
    /// since taking an account's id signs a new one. So does a directory file that this workspace did
    /// not take, because the one it made instead is of the first version, and a file that cannot be
    /// looked for.
    #[must_use]
    pub fn is_on_no_server(&self) -> bool {
        let absent = |path: PathBuf| matches!(path.try_exists(), Ok(false));
        let core = &self.directory.core;
        let is_as_kept = absent(Self::directory_path(&self.root))
            || Self::persisted_directory_is(&self.root, &self.directory);
        is_as_kept
            && core.directory_version == 1
            && core.devices.len() == 1
            && absent(self.seen_directory_path())
            && absent(self.seen_escrow_path())
            && absent(attestation_key_pins_path(&self.root))
    }

    fn seen_directory(&self) -> Result<Option<SeenDirectory>> {
        match fs::read(self.seen_directory_path()) {
            Ok(bytes) => cbor::from_slice(&bytes)
                .map(Some)
                .map_err(|error| LifecycleError::Cbor(error.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(LifecycleError::Io(error.to_string())),
        }
    }

    fn seen_directory_path(&self) -> PathBuf {
        self.root.join(".library").join(SEEN_FILE)
    }
}

#[cfg(test)]
mod tests;

//! Persistent session storage for the CLI.
//!
//! The `capsule-sdk` owns the session/token store and the refresh engine; the CLI owns only the
//! **at-rest bytes** — exactly the boundary [`capsule_sdk::auth::PersistedSession`] documents.
//! `capsule auth login` exports that snapshot here; `capsule sync` reloads it and hands it back to
//! [`capsule_sdk::auth::AuthClient::resume`]; `capsule auth logout` clears it.
//!
//! On Linux the CLI has no OS keychain to lean on, so the token pair is written to
//! a file with **owner-only permissions** (`0600` on Unix), scoped to the config
//! directory. The device token a server returns sits in a file beside it, keyed by server, and
//! outlives a sign-out. Tokens are secret material: this module never logs them, and the
//! serialized form carries no field a log line would want.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use capsule_sdk::auth::PersistedSession;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::utils::directories::get_config_dir;

/// Everything the session store can fail with.
#[derive(Debug, Error)]
pub enum SessionError {
    /// Reading, writing, or removing the session file failed.
    #[error("session store I/O error at {path}: {source}")]
    Io {
        /// The offending path.
        path: String,
        /// The underlying I/O error.
        source: std::io::Error,
    },
    /// The session file exists but did not deserialize.
    #[error("malformed session file at {path}: {source}")]
    Decode {
        /// The offending path.
        path: String,
        /// The underlying (de)serialization error.
        source: serde_json::Error,
    },
}

/// The on-disk shape. Deliberately minimal — the SDK reconstructs the live session
/// (and its refresh engine) from these three fields via `AuthClient::resume`.
#[derive(Serialize, Deserialize)]
struct StoredSession {
    access_token: String,
    refresh_token: String,
    access_expires_at_unix: i64,
}

/// A file-backed store for the SDK's [`PersistedSession`].
pub struct SessionStore {
    path: PathBuf,
}

impl SessionStore {
    /// A store backed by `path` (typically `<config_dir>/session.json`).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The backing file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load the persisted session, or `None` when the user is not logged in.
    pub fn load(&self) -> Result<Option<PersistedSession>, SessionError> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(self.io_error(source)),
        };
        let stored: StoredSession =
            serde_json::from_slice(&bytes).map_err(|source| SessionError::Decode {
                path: self.path.display().to_string(),
                source,
            })?;
        Ok(Some(PersistedSession {
            access_token: stored.access_token.into(),
            refresh_token: stored.refresh_token.into(),
            access_expires_at_unix: stored.access_expires_at_unix,
        }))
    }

    /// Persist a session snapshot with owner-only file permissions.
    pub fn save(&self, session: &PersistedSession) -> Result<(), SessionError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| self.io_error(source))?;
        }
        let stored = StoredSession {
            access_token: session.access_token.expose_secret().to_string(),
            refresh_token: session.refresh_token.expose_secret().to_string(),
            access_expires_at_unix: session.access_expires_at_unix,
        };
        let json = serde_json::to_vec_pretty(&stored).map_err(|source| SessionError::Decode {
            path: self.path.display().to_string(),
            source,
        })?;
        write_owner_only(&self.path, &json).map_err(|source| self.io_error(source))
    }

    /// Remove the persisted session. Idempotent: a missing file is success.
    pub fn clear(&self) -> Result<(), SessionError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(self.io_error(source)),
        }
    }

    /// The device token `server` returned at the last sign-in, if this store kept one.
    ///
    /// Best effort: it only spares this device a wait at sign-in, so a file that cannot be read
    /// is a sign-in without one.
    pub fn device_token(&self, server: &str) -> Option<SecretString> {
        self.device_tokens().remove(server).map(SecretString::from)
    }

    /// Keep the device token `server` returned. It survives [`clear`](Self::clear): a device
    /// that signs out is still a device that has signed in before.
    pub fn save_device_token(&self, server: &str, token: &SecretString) {
        let path = self.device_token_path();
        let mut tokens = self.device_tokens();
        tokens.insert(server.to_owned(), token.expose_secret().to_owned());
        let written = serde_json::to_vec_pretty(&tokens)
            .map_err(std::io::Error::other)
            .and_then(|json| write_owner_only(&path, &json));
        if let Err(error) = written {
            tracing::warn!(%error, path = %path.display(), "the device token was not kept");
        }
    }

    fn device_tokens(&self) -> BTreeMap<String, String> {
        std::fs::read(self.device_token_path())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn device_token_path(&self) -> PathBuf {
        self.path.with_extension("device-tokens.json")
    }

    fn io_error(&self, source: std::io::Error) -> SessionError {
        SessionError::Io {
            path: self.path.display().to_string(),
            source,
        }
    }
}

/// Where a client that keeps a session for each library, and not one for the machine, puts them. It
/// is a folder of the CLI's configuration, whose own session a sign-in there does not touch.
#[must_use]
pub fn library_accounts_dir() -> Option<PathBuf> {
    get_config_dir().map(|config| config.join("accounts"))
}

/// Write `bytes` to `path`, forcing `0600` on Unix so tokens are never world- or
/// group-readable.
fn write_owner_only(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    // `mode` above only applies when the file is newly created; force the
    // permissions on a pre-existing file too.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    file.flush()
}

#[cfg(test)]
mod tests;

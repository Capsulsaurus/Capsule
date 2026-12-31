//! Opening a library.
//!
//! A sync can learn of a state that a newer version of Capsule wrote, and that this one cannot
//! read, before the library on disk shows any sign of it. The client's sync store holds it. An edit
//! made without knowing that would fork the asset, so a library is opened with the store beside it.

use std::path::{Path, PathBuf};

use base64::Engine as _;
use capsule_core::crypto::primitives::DeviceTier;
use capsule_core::crypto::pwkdf::UnlockKey;
use capsule_library::lifecycle::{LifecycleError, OpenProgress, Workspace};
use directories::ProjectDirs;
use rusqlite::{Connection, OpenFlags};
use thiserror::Error;
use uuid::Uuid;

/// The name the default album gets when it is made.
pub const DEFAULT_ALBUM_NAME: &str = "Imports";

/// Why a library did not open.
#[derive(Debug, Error)]
pub enum OpenError {
    /// It could not be unlocked or read.
    #[error(transparent)]
    Library(LifecycleError),
    /// It has no default album, and none could be made.
    #[error("the default album: {0}")]
    DefaultAlbum(LifecycleError),
}

/// What opens a library.
#[derive(Clone, Copy)]
pub enum Credential<'a> {
    /// Its passphrase. A library that has none yet gets this one.
    Passphrase(&'a str),
    /// What the key store of the computer has for it ([`remember`](crate::remember)).
    Key(&'a UnlockKey),
}

impl<'a> From<&'a UnlockKey> for Credential<'a> {
    fn from(key: &'a UnlockKey) -> Self {
        Self::Key(key)
    }
}

impl<'a> From<&'a str> for Credential<'a> {
    fn from(passphrase: &'a str) -> Self {
        Self::Passphrase(passphrase)
    }
}

/// Who opens a library, and what it must know to do no harm.
#[derive(Debug, Clone)]
pub struct Opener<'a> {
    /// The product every record written names as its author, `capsule-cli` for one.
    pub client_id: &'a str,
    /// Its version.
    pub client_version: &'a str,
    /// The sync store ([`sync_store_path`]), or `None` on a system that has no place for one.
    pub sync_store: Option<PathBuf>,
}

impl Opener<'_> {
    /// Unlock the library at `library` for use, with an album for an import to land in.
    ///
    /// The passphrase is hardened on purpose, so this takes a second or so: never call it on a
    /// thread that draws.
    ///
    /// # Errors
    ///
    /// [`OpenError`].
    pub fn open<'a>(
        &self,
        library: &Path,
        credential: impl Into<Credential<'a>>,
    ) -> Result<Workspace, OpenError> {
        self.open_watched(library, credential, &mut |_| ())
    }

    /// [`open`](Self::open), telling `watch` how far it is ([`Workspace::open_watched`]).
    ///
    /// # Errors
    ///
    /// [`OpenError`].
    #[tracing::instrument(skip_all, fields(library = %library.display()))]
    pub fn open_watched<'a>(
        &self,
        library: &Path,
        credential: impl Into<Credential<'a>>,
        watch: &mut dyn FnMut(OpenProgress),
    ) -> Result<Workspace, OpenError> {
        let mut ws = self
            .open_as_it_is(library, credential, watch)
            .map_err(OpenError::Library)?;
        // An album's keys are durable, so this finds the one made before and never replaces it.
        let default_album = ws.default_album_id();
        ws.ensure_album(default_album, DEFAULT_ALBUM_NAME)
            .map_err(|error| OpenError::DefaultAlbum(error.or_of_the_volume(library)))?;
        tracing::info!(assets = ws.asset_ids().len(), "library opened");
        Ok(ws)
    }

    /// [`open_watched`](Self::open_watched) without adding anything to the library, for a client that only looks.
    ///
    /// # Errors
    ///
    /// The library could not be unlocked or read.
    pub fn open_as_it_is<'a>(
        &self,
        library: &Path,
        credential: impl Into<Credential<'a>>,
        watch: &mut dyn FnMut(OpenProgress),
    ) -> Result<Workspace, LifecycleError> {
        let params = DeviceTier::Normal.params();
        let opened = match credential.into() {
            Credential::Passphrase(passphrase) => {
                Workspace::open_watched(library, passphrase.as_bytes(), params, watch)?
            }
            Credential::Key(key) => Workspace::open_with_key(library, key, params, watch)?,
        };
        let mut ws = opened.with_client_id(self.client_id, self.client_version);
        if let Some(store) = &self.sync_store {
            let newer = newer_held(store);
            tracing::debug!(newer = newer.len(), "assets held from a newer version");
            ws.hold_newer(newer);
        }
        Ok(ws)
    }
}

/// Where this user's sync store is, whichever client opens the library: the CLI's `capsule.sqlite`.
#[must_use]
pub fn sync_store_path() -> Option<PathBuf> {
    let dirs = ProjectDirs::from("com", "Capsule", "Capsule CLI")?;
    Some(dirs.data_dir().join("capsule.sqlite"))
}

/// The assets the sync store at `path` holds from a newer version of Capsule, for a library opened
/// beside it to refuse their edits.
///
/// Read-only, and nothing is created or migrated: a library also opens where nothing ever synced,
/// and before the store of an older build is brought up to date. A store that cannot be read names
/// none, with a warning: the edit then forks the asset, which loses nothing.
#[must_use]
pub fn newer_held(path: &Path) -> Vec<Uuid> {
    let read = || -> rusqlite::Result<Vec<String>> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let marked = conn
            .prepare("SELECT 1 FROM pragma_table_info('synced_held') WHERE name = 'newer'")?
            .exists([])?;
        let sql = if marked {
            "SELECT DISTINCT asset_id FROM synced_held WHERE newer = 1"
        } else {
            // Schema 4 kept one entry of an asset, and its reason was the mark.
            "SELECT asset_id FROM synced_held WHERE reason = 'newer_version'"
        };
        conn.prepare(sql)?
            .query_map([], |row| row.get(0))?
            .collect()
    };
    if !path.is_file() {
        return Vec::new();
    }
    match read() {
        Ok(ids) => ids.iter().filter_map(|id| stored_asset(id)).collect(),
        Err(error) => {
            tracing::warn!(%error, "sync: which assets a newer version wrote is unknown");
            Vec::new()
        }
    }
}

/// The asset the sync store names `id`: the feed's bytes in base64. `None` for one that is no UUID,
/// which no library holds.
#[must_use]
pub fn stored_asset(id: &str) -> Option<Uuid> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(id).ok()?;
    feed_asset_uuid(&bytes)
}

/// The asset id a feed entry carries: the 16 bytes, or their text.
#[must_use]
pub fn feed_asset_uuid(id: &[u8]) -> Option<Uuid> {
    Uuid::from_slice(id)
        .ok()
        .or_else(|| std::str::from_utf8(id).ok()?.parse().ok())
}

#[cfg(test)]
mod tests;

use std::path::PathBuf;

use capsule_core::sidecar::LibraryConfigCbor;

use crate::db::DatabaseDriver;
use crate::library::error::LibraryError;
use crate::library::lock::LibraryLock;
use crate::sidecar_io::write_library_config;

/// An open, locked Capsule library.
///
/// Dropping a `Library` closes its catalog, then releases the lock. For a clean close that
/// also updates `last_opened_at`, call [`Library::close`] explicitly.
#[allow(dead_code)]
pub struct Library {
    pub root: PathBuf,
    pub db: DatabaseDriver,
    config: LibraryConfigCbor,
    /// Declared last, so the catalog is closed before another process can open the library.
    lock: LibraryLock,
}

impl Library {
    pub(crate) fn new(
        root: PathBuf,
        db: DatabaseDriver,
        config: LibraryConfigCbor,
        lock: LibraryLock,
    ) -> Self {
        Self {
            root,
            db,
            config,
            lock,
        }
    }

    pub fn config(&self) -> &LibraryConfigCbor {
        &self.config
    }

    /// Update `last_opened_at`, flush config, release lock, and consume `self`.
    /// After this returns `Ok`, the lock has been released and the Library is gone.
    pub fn close(mut self) -> Result<(), LibraryError> {
        self.config.last_opened_at = now_secs();
        let config_path = self.root.join(".library/config.cbor");
        write_library_config(&config_path, &self.config)
            .map_err(|e| LibraryError::Cbor(e.to_string()))
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

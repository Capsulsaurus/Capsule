use std::path::Path;

use capsule_core::sidecar::library_version::CURRENT_LIBRARY_VERSION;

use crate::db::{DatabaseDriver, MigrationError};
use crate::library::error::LibraryError;
use crate::library::filesystem::Filesystem;
use crate::library::library::Library;
use crate::library::lock::LibraryLock;
use crate::library::scrub::{scrub_import_staging, startup_scrub};
use crate::sidecar_io::{read_library_config, read_library_version, write_library_config};

/// Open an existing Capsule library at `root`.
///
/// Validates the version file, acquires the lock, runs a startup scrub if
/// needed, and updates `last_opened_at`. A library on a network filesystem is opened with a
/// warning in the log.
pub fn open_library(root: &Path) -> Result<Library, LibraryError> {
    open_library_at(root, now_secs(), &Filesystem::of(root), IndexFolder::Needed)
}

/// [`open_library`] to rebuild its index: a library without its `index/` folder gets an empty one,
/// where `open_library` refuses with [`LibraryError::IndexMissing`].
pub fn open_library_to_rebuild(root: &Path) -> Result<Library, LibraryError> {
    open_library_at(root, now_secs(), &Filesystem::of(root), IndexFolder::Made)
}

const INDEX_DIR: &str = "index";

/// What an open does about a library without its `index/` folder.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IndexFolder {
    Needed,
    Made,
}

/// [`open_library`] at `now`, in Unix seconds, on `filesystem`.
fn open_library_at(
    root: &Path,
    now: i64,
    filesystem: &Filesystem,
    index: IndexFolder,
) -> Result<Library, LibraryError> {
    // 1. Read and validate version.
    let version_path = root.join(".library/version.cbor");
    let version = read_library_version(&version_path)
        .map_err(|e| LibraryError::CorruptVersion(e.to_string()))?;

    if version.version != CURRENT_LIBRARY_VERSION {
        return Err(LibraryError::VersionMismatch {
            found: version.version,
            expected: CURRENT_LIBRARY_VERSION,
        });
    }

    // Before the lock, whose failure this can explain.
    if let Filesystem::Network(kind) = filesystem {
        tracing::warn!(
            root = %root.display(),
            kind,
            "this library is on a network filesystem, which does not reliably keep the file locks, \
             atomic renames and flushes it depends on: open it from one computer at a time, and \
             move it to a local disk"
        );
    }

    // 2. Acquire lock. Every failure below drops it, which releases it.
    let lock = LibraryLock::try_acquire(root)?;

    // 3. Open DB. A catalog stamped newer than this build is the
    //    one open failure with its own recovery (update the app), so it keeps its type.
    let index_dir = root.join(INDEX_DIR);
    if index == IndexFolder::Made && !index_dir.exists() {
        tracing::warn!(root = %root.display(), "the index folder is missing; making a new one");
        std::fs::create_dir(&index_dir)?;
        crate::utils::paths::sync_dir(root)?;
    }
    if !index_dir.is_dir() {
        return Err(LibraryError::IndexMissing(root.to_path_buf()));
    }
    let db_path = root.join("index/library.sqlite");
    let db = DatabaseDriver::open_typed(&db_path).map_err(|e| match e {
        MigrationError::CatalogTooNew { found, supported } => {
            LibraryError::CatalogTooNew { found, supported }
        }
        other => LibraryError::Db(other.into()),
    })?;

    // 4. Read config.
    let config_path = root.join(".library/config.cbor");
    let mut config =
        read_library_config(&config_path).map_err(|e| LibraryError::Cbor(e.to_string()))?;

    scrub_import_staging(root);

    // 5. Startup scrub.
    startup_scrub(root, &mut config, now)?;

    // 6. Update last_opened_at.
    config.last_opened_at = now;
    write_library_config(&config_path, &config).map_err(|e| LibraryError::Cbor(e.to_string()))?;

    Ok(Library::new(root.to_path_buf(), db, config, lock))
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests;

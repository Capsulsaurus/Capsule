use std::fs;
use std::path::Path;

use capsule_core::sidecar::LibraryConfigCbor;
use capsule_core::sidecar::library_version::{CURRENT_LIBRARY_VERSION, LibraryVersionCbor};

use crate::db::DatabaseDriver;
use crate::library::error::LibraryError;
use crate::library::filesystem::Filesystem;
use crate::library::library::Library;
use crate::library::lock::LibraryLock;
use crate::sidecar_io::{write_library_config, write_library_version};

/// Skeleton directory paths (relative to library root).
const SKELETON_DIRS: &[&str] = &[
    "media",
    "index",
    "index/thumbnails",
    "index/thumbnails/xs",
    "index/thumbnails/s",
    "index/thumbnails/m",
    "index/thumbnails/l",
    "index/thumbnails/xl",
    "index/thumbnails/o",
    "index/meta",
    "index/transcodes",
    "index/transcodes/h264",
    "index/transcodes/live",
    ".library",
    ".library/imports",
    ".library/migrations",
    ".library/trash",
];

/// Create a new Capsule library at `root` with the given name.
///
/// Fails if `root` is a non-empty directory, or is on a network filesystem. If
/// `root` does not exist it is created. On a failure once this call holds the library's lock, a root it
/// created is removed again. Before that it removes nothing, because another
/// process may be making its library there; a skeleton of empty directories
/// can stay, which the next attempt has to be given as a new or empty root.
pub fn init_library(root: &Path, name: &str) -> Result<Library, LibraryError> {
    init_with(root, name, Filesystem::of(root), make_skeleton)
}

fn make_skeleton(root: &Path) -> Result<(), LibraryError> {
    for dir in SKELETON_DIRS {
        fs::create_dir_all(root.join(dir)).map_err(LibraryError::Io)?;
    }
    Ok(())
}

fn init_with(
    root: &Path,
    name: &str,
    filesystem: Filesystem,
    skeleton: impl FnOnce(&Path) -> Result<(), LibraryError>,
) -> Result<Library, LibraryError> {
    if let Filesystem::Network(kind) = filesystem {
        tracing::warn!(root = %root.display(), kind, "library init: refused on a network filesystem");
        return Err(LibraryError::NetworkFilesystem {
            root: root.to_path_buf(),
            kind,
        });
    }
    let root_existed = root.exists();
    if root_existed {
        let has_entries = fs::read_dir(root)
            .map_err(LibraryError::Io)?
            .next()
            .is_some();
        if has_entries {
            return Err(LibraryError::DirectoryNotEmpty);
        }
    }

    skeleton(root)?;
    // Before anything is written into the skeleton: two processes can create one library at once,
    // and only the holder may go on.
    let lock = LibraryLock::try_acquire(root)?;
    // The other one finished while this one waited for nothing: its library is not this call's.
    if root.join(".library/version.cbor").exists() {
        return Err(LibraryError::AlreadyExists(root.to_path_buf()));
    }
    match fill(root, name) {
        Ok((db, config)) => Ok(Library::new(root.to_path_buf(), db, config, lock)),
        Err(error) => {
            // Still under the lock, so nobody else has begun in it.
            if !root_existed && let Err(left) = fs::remove_dir_all(root) {
                tracing::warn!(root = %root.display(), error = %left, "library init: the unfinished library was not removed");
            }
            drop(lock);
            Err(error)
        }
    }
}

/// Write what makes the skeleton at `root` a library.
fn fill(root: &Path, name: &str) -> Result<(DatabaseDriver, LibraryConfigCbor), LibraryError> {
    let version_path = root.join(".library/version.cbor");
    let now = now_secs();

    // Initialise SQLite.
    let db_path = root.join("index/library.sqlite");
    let db = DatabaseDriver::open(&db_path).map_err(LibraryError::Db)?;

    // Write .library/version.cbor
    write_library_version(
        &version_path,
        &LibraryVersionCbor {
            version: CURRENT_LIBRARY_VERSION,
        },
    )
    .map_err(|e| LibraryError::Cbor(e.to_string()))?;

    // Write .library/config.cbor
    let config = LibraryConfigCbor {
        schema_version: 1,
        library_name: name.to_string(),
        last_opened_at: now,
        last_scrubbed_at: None,
    };
    let config_path = root.join(".library/config.cbor");
    write_library_config(&config_path, &config).map_err(|e| LibraryError::Cbor(e.to_string()))?;

    Ok((db, config))
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests;

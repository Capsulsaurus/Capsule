use std::fs;
use std::path::Path;

use capsule_core::sidecar::LibraryConfigCbor;
use capsule_core::sidecar::library_version::{CURRENT_LIBRARY_VERSION, LibraryVersionCbor};

use crate::db::DatabaseDriver;
use crate::library::error::LibraryError;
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
    ".library/migrations",
    ".library/trash",
];

/// Create a new Capsule library at `root` with the given name.
///
/// Fails if `root` is a non-empty directory. If `root` does not exist it is
/// created. On any failure after the first directory is created, all created
/// directories are removed before returning the error.
pub fn init_library(root: &Path, name: &str) -> Result<Library, LibraryError> {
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

    let result = init_inner(root, name);
    // A library another process made here meanwhile is not this call's to remove.
    let made_by_another = matches!(
        result,
        Err(LibraryError::Locked { .. } | LibraryError::AlreadyExists(_))
    );
    if result.is_err() && !root_existed && !made_by_another {
        let _ = fs::remove_dir_all(root);
    }
    result
}

fn init_inner(root: &Path, name: &str) -> Result<Library, LibraryError> {
    for dir in SKELETON_DIRS {
        fs::create_dir_all(root.join(dir)).map_err(LibraryError::Io)?;
    }

    // Before anything is written into the skeleton: two processes can create one library at once,
    // and only the holder may go on.
    let lock = LibraryLock::try_acquire(root)?;
    let version_path = root.join(".library/version.cbor");
    if version_path.exists() {
        return Err(LibraryError::AlreadyExists(root.to_path_buf()));
    }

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

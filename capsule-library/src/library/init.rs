use std::fs;
use std::path::Path;

use capsule_core::sidecar::LibraryConfigCbor;
use capsule_core::sidecar::library_version::{CURRENT_LIBRARY_VERSION, LibraryVersionCbor};

use crate::db::DatabaseDriver;
use crate::library::cut_off;
use crate::library::error::LibraryError;
use crate::library::filesystem::Filesystem;
use crate::library::library::Library;
use crate::library::lock::LibraryLock;
use crate::sidecar_io::{write_library_config, write_library_version};
use crate::utils::paths::sync_dir;

/// The directories a new library starts with, relative to its root. Every other one is made by what
/// first writes into it. The table in design/filesystem/client.md lists them all.
const SKELETON_DIRS: &[&str] = &["media", "index", ".library", ".library/imports"];

/// Create a new Capsule library at `root` with the given name.
///
/// If `root` does not exist it is created. Fails if `root` is a folder that is not empty, or is on a
/// network filesystem: no file that is there is ever replaced or removed. On a failure once this call
/// holds the library's lock, what it made in a root it created is removed again, and the root with it
/// unless something else is there. Before that it removes nothing,
/// because another process may be making its library there; a skeleton of empty directories can stay.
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
            return Err(cut_off::explain(root).unwrap_or(LibraryError::DirectoryNotEmpty));
        }
    }

    let made: Vec<&Path> = root.ancestors().take_while(|dir| !dir.is_dir()).collect();

    skeleton(root)?;
    // Before anything is written into the skeleton: two processes can create one library at once,
    // and only the holder may go on.
    let lock = LibraryLock::try_acquire(root)?;
    // The other one finished while this one waited for nothing: its library is not this call's.
    if root.join(".library/version.cbor").exists() {
        return Err(LibraryError::AlreadyExists(root.to_path_buf()));
    }
    // Somebody put it there since: it is not this call's to write to, or to remove.
    if fs::symlink_metadata(root.join("index/library.sqlite")).is_ok() {
        return Err(LibraryError::DirectoryNotEmpty);
    }
    match fill(root, name, &made) {
        Ok((db, config)) => Ok(Library::new(root.to_path_buf(), db, config, lock)),
        Err(error) => {
            // Still under the lock, so nobody else has begun in it.
            if !root_existed && let Err(left) = cut_off::remove_made(root) {
                tracing::warn!(root = %root.display(), error = %left, "library init: not all of the unfinished library was removed");
            }
            drop(lock);
            Err(error)
        }
    }
}

/// Write what makes the skeleton at `root` a library. The version file is last, once everything
/// before it is on the disk with its folder's entry, because it is what says that a library is there.
/// `made` are the folders that were not there before, whose entries are not on the disk yet either.
fn fill(
    root: &Path,
    name: &str,
    made: &[&Path],
) -> Result<(DatabaseDriver, LibraryConfigCbor), LibraryError> {
    let db = DatabaseDriver::open(&root.join("index/library.sqlite")).map_err(LibraryError::Db)?;

    let config = LibraryConfigCbor::new(name, now_secs());
    write_library_config(&root.join(".library/config.cbor"), &config)
        .map_err(|e| LibraryError::Cbor(e.to_string()))?;

    sync_dir(&root.join("index"))?;
    sync_dir(root)?;
    for parent in made.iter().filter_map(|dir| dir.parent()) {
        let is_here = parent.as_os_str().is_empty();
        sync_dir(if is_here { Path::new(".") } else { parent })?;
    }

    write_library_version(
        &root.join(".library/version.cbor"),
        &LibraryVersionCbor {
            version: CURRENT_LIBRARY_VERSION,
        },
    )
    .map_err(|e| LibraryError::Cbor(e.to_string()))?;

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

use std::fs;
use std::path::Path;

use capsule_core::sidecar::LibraryConfigCbor;
use capsule_core::sidecar::library_version::{CURRENT_LIBRARY_VERSION, LibraryVersionCbor};

use crate::db::DatabaseDriver;
use crate::library::error::LibraryError;
use crate::library::filesystem::Filesystem;
use crate::library::library::Library;
use crate::library::lock::LibraryLock;
use crate::library::remains::{CATALOG_FILES, Remains, is_blank};
use crate::sidecar_io::{write_library_config, write_library_version};
use crate::utils::paths::sync_dir;

/// The directories a new library starts with, relative to its root. Every other one is made by what
/// first writes into it. The table in design/filesystem/client.md lists them all.
const SKELETON_DIRS: &[&str] = &["media", "index", ".library", ".library/imports"];

/// Create a new Capsule library at `root` with the given name.
///
/// If `root` does not exist it is created. What an earlier call that was cut off left there is
/// finished, whatever name that one had. Fails if `root` holds anything else, or is on a network
/// filesystem. On a failure once this call holds the library's lock, a root it created is removed
/// again. Before that it removes nothing, because another process may be making its library there.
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
    if ensure_free(root)? == Remains::Unfinished {
        tracing::info!(root = %root.display(), "library init: finishing what an earlier one left");
    }
    let made: Vec<&Path> = root.ancestors().take_while(|dir| !dir.is_dir()).collect();

    skeleton(root)?;
    // Before anything is written into the skeleton: two processes can create one library at once,
    // and only the holder may go on.
    let lock = LibraryLock::try_acquire(root)?;
    // The other one may have finished, or somebody put a file there: neither is this call's.
    ensure_free(root)?;
    match fill(root, name, &made) {
        Ok((db, config)) => Ok(Library::new(root.to_path_buf(), db, config, lock)),
        Err(error) => {
            // Still under the lock, so nobody else has begun in it.
            if !root_existed
                && ensure_free(root).is_ok()
                && let Err(left) = fs::remove_dir_all(root)
            {
                tracing::warn!(root = %root.display(), error = %left, "library init: the unfinished library was not removed");
            }
            drop(lock);
            Err(error)
        }
    }
}

/// What is at `root`, or a refusal where that is a library, or anything that `init_library` cannot tell
/// for its own unfinished work.
fn ensure_free(root: &Path) -> Result<Remains, LibraryError> {
    match Remains::at(root)? {
        Remains::Library => Err(LibraryError::AlreadyExists(root.to_path_buf())),
        Remains::Foreign(found) => Err(LibraryError::DirectoryNotEmpty {
            root: root.to_path_buf(),
            found,
        }),
        free => Ok(free),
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
    let db = new_catalog(&root.join("index/library.sqlite"))?;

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

/// The catalog at `path`. A blank one, which a power cut can leave, is made anew with its log; any
/// other that does not open stays as it is.
fn new_catalog(path: &Path) -> Result<DatabaseDriver, LibraryError> {
    if path.exists() && is_blank(path)? {
        tracing::info!(path = %path.display(), "library init: the catalog is blank; making a new one");
        for file in CATALOG_FILES {
            match fs::remove_file(path.with_file_name(file)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(LibraryError::Io(error));
                }
                _ => {}
            }
        }
    }
    DatabaseDriver::open(path).map_err(LibraryError::Db)
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests;

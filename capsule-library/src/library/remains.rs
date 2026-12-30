//! What is in a folder where a library is to be made, or was: nothing, what an
//! [`init_library`](crate::library::init_library) that was cut off left, a library, or something
//! else. Reads only.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::{fs, io};

use capsule_core::sidecar::library_version::CURRENT_LIBRARY_VERSION;
use rusqlite::{Connection, OpenFlags};

use crate::library::error::LibraryError;
use crate::sidecar_io::{read_library_config, read_library_version};

/// The catalog and what SQLite keeps beside it, in `index/`.
pub(crate) const CATALOG_FILES: [&str; 4] = [
    "library.sqlite",
    "library.sqlite-wal",
    "library.sqlite-shm",
    "library.sqlite-journal",
];

/// The files an unfinished library can have in `.library/`.
const STATE_FILES: [&str; 5] = [
    "lock",
    "version.cbor",
    "version.cbor.tmp",
    "config.cbor",
    "config.cbor.tmp",
];

/// What is in a folder.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Remains {
    /// Nothing, or there is no folder.
    Nothing,
    /// Only what `init_library` writes, and not all of it: no photo, no key and no file of anyone
    /// else.
    Unfinished,
    /// A library, whether or not it opens.
    Library,
    /// Something else, of which this is the first.
    Foreign(PathBuf),
}

impl Remains {
    /// What is at `root`.
    pub(crate) fn at(root: &Path) -> io::Result<Self> {
        let foreign = first_foreign(root)?;
        let state = root.join(".library");
        if let Ok(found) = read_library_version(&state.join("version.cbor")) {
            // An `init` of an earlier build wrote the version before the config.
            let lacks_config = matches!(
                read_library_config(&state.join("config.cbor")),
                Err(LibraryError::ConfigUnreadable { .. })
            );
            let is_unfinished =
                found.version == CURRENT_LIBRARY_VERSION && lacks_config && foreign.is_none();
            return Ok(if is_unfinished {
                Self::Unfinished
            } else {
                Self::Library
            });
        }
        Ok(match foreign {
            Some(found) => Self::Foreign(found),
            None if entries(root)?.is_empty() => Self::Nothing,
            None => Self::Unfinished,
        })
    }
}

/// Whether the folder at `root` holds nothing but what making a library left when it was cut off.
/// [`init_library`](crate::library::init_library) finishes such a one.
#[must_use]
pub fn is_unfinished(root: &Path) -> bool {
    matches!(Remains::at(root), Ok(Remains::Unfinished))
}

/// The first thing at `root` that an unfinished library does not have.
fn first_foreign(root: &Path) -> io::Result<Option<PathBuf>> {
    for (name, path, kind) in entries(root)? {
        let inside: &[&str] = match name.to_str() {
            _ if !kind.is_dir() => return Ok(Some(path)),
            Some("media") => &[],
            Some("index") => &CATALOG_FILES,
            Some(".library") => &STATE_FILES,
            _ => return Ok(Some(path)),
        };
        for (name, path, kind) in entries(&path)? {
            let is_ours = if kind.is_dir() {
                path == root.join(".library").join("imports") && entries(&path)?.is_empty()
            } else {
                kind.is_file() && inside.iter().any(|ours| name == OsStr::new(ours))
            };
            if !is_ours {
                return Ok(Some(path));
            }
        }
    }
    let catalog = root.join("index").join(CATALOG_FILES[0]);
    Ok(lists_photos(&catalog).then_some(catalog))
}

/// Whether the catalog at `path` lists a photo. One that does not read lists none, and can be made
/// again.
fn lists_photos(path: &Path) -> bool {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .and_then(|catalog| {
            catalog.query_row("SELECT EXISTS (SELECT 1 FROM assets)", [], |row| row.get(0))
        })
        .unwrap_or(false)
}

/// What is in `folder`, by name. A folder that is not there has nothing in it.
fn entries(folder: &Path) -> io::Result<Vec<(std::ffi::OsString, PathBuf, fs::FileType)>> {
    let listed = match fs::read_dir(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        listed => listed?,
    };
    let mut found = listed
        .map(|entry| {
            let entry = entry?;
            Ok((entry.file_name(), entry.path(), entry.file_type()?))
        })
        .collect::<io::Result<Vec<_>>>()?;
    found.sort_by(|(a, ..), (b, ..)| a.cmp(b));
    Ok(found)
}

#[cfg(test)]
mod tests;

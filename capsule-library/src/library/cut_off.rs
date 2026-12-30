//! What a folder is that has no `.library/version.cbor`, which `init_library` writes last: the message
//! for its owner. Goes by the names in it, and reads no file.

use std::path::Path;
use std::{fs, io};

use crate::library::error::LibraryError;

/// The names that `init_library` makes, by folder. A folder's name ends in a slash.
const MADE: [(&str, &[&str]); 5] = [
    ("", &["media/", "index/", ".library/"]),
    ("media", &[]),
    (
        "index",
        &[
            "library.sqlite",
            "library.sqlite-wal",
            "library.sqlite-shm",
            "library.sqlite-journal",
        ],
    ),
    (
        ".library",
        &[
            "imports/",
            "lock",
            "version.cbor.tmp",
            "config.cbor",
            "config.cbor.tmp",
        ],
    ),
    (".library/imports", &[]),
];

/// Why no library is at `root`, where its missing version file and its names tell.
pub(crate) fn explain(root: &Path) -> Option<LibraryError> {
    if fs::symlink_metadata(root.join(".library/version.cbor")).is_ok() || is_empty(root) {
        return None;
    }
    // The lock comes before the catalog, so a catalog without one is not of a cut-off creation.
    let has_lock = root.join(".library/lock").is_file();
    let is_in_order = has_lock || holds_only(&root.join("index"), &[]).unwrap_or(false);
    let is_as_made = is_in_order
        && MADE
            .iter()
            .all(|(folder, made)| holds_only(&root.join(folder), made).unwrap_or(false));
    if is_as_made {
        tracing::info!(root = %root.display(), "library: its creation was cut off");
        return Some(LibraryError::Unfinished(root.to_path_buf()));
    }
    if root.join(".library").is_dir() {
        tracing::warn!(root = %root.display(), "library: its version file is missing");
        return Some(LibraryError::VersionMissing(root.to_path_buf()));
    }
    None
}

/// Remove from `root`, and with it, what an `init_library` that failed made there, and nothing else: a
/// folder in which something else is stays. For its caller only, which knows that these files are its
/// own.
pub(crate) fn remove_made(root: &Path) -> io::Result<()> {
    let _ = fs::remove_file(root.join(".library/version.cbor"));
    for (folder, made) in MADE.iter().rev() {
        let folder = root.join(folder);
        for file in made.iter().filter(|name| !name.ends_with('/')) {
            let _ = fs::remove_file(folder.join(file));
        }
        let _ = fs::remove_dir(folder);
    }
    if root.exists() {
        return Err(io::ErrorKind::DirectoryNotEmpty.into());
    }
    Ok(())
}

/// Whether nothing is at `root`, or nothing in it.
fn is_empty(root: &Path) -> bool {
    holds_only(root, &[]).unwrap_or(false)
}

/// Whether every name in `folder` is one of `made`. A folder that is not there holds none.
fn holds_only(folder: &Path, made: &[&str]) -> io::Result<bool> {
    let entries = match fs::read_dir(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let kind = entry.file_type()?;
        let mut name = entry.file_name().to_string_lossy().into_owned();
        if kind.is_dir() {
            name.push('/');
        }
        if !(kind.is_dir() || kind.is_file()) || !made.contains(&name.as_str()) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests;

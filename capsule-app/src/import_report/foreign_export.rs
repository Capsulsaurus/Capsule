//! The command that imports another service's export with what it says of its photos, for a source that
//! was given as ordinary files
//! ([Import Pipeline](https://docs/design/import/pipeline/#scan-extract), rule S12).

use std::path::{Path, PathBuf};

use capsule_library::import::ExportFound;

/// The command that imports the folders and archives of `found` with their records into `library`. All
/// are in it, since parts of one export need each other. `None` when no folder can be named.
#[must_use]
pub fn command(found: &ExportFound, library: &Path) -> Option<String> {
    let paths = found.exports.iter().map(|export| quoted(&export.path));
    let paths: Vec<String> = paths.collect();
    (!paths.is_empty()).then(|| {
        format!(
            "capsule import {} --provider takeout --library {}",
            paths.join(" "),
            quoted(library)
        )
    })
}

/// `path` as a shell takes it for one word, from any folder.
#[must_use]
pub fn quoted(path: &Path) -> String {
    word(&whole(path).to_string_lossy())
}

/// `path` from the root of the file system.
#[must_use]
pub fn whole(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `text` as a shell takes it for one word.
#[must_use]
pub fn word(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests;

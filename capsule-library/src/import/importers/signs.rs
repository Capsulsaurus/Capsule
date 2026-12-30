//! The signs of another service's export among files that are read as ordinary ones (SSoT:
//! import/pipeline § Scan & Extract, rule S12).
//!
//! Read as ordinary files, an export loses for good what its records say of the photos: the date of
//! each photo that has none in itself, its place, its caption and its album. So a scan that no
//! provider was chosen for looks for such records first. Google Takeout is the one exporter with an
//! adapter, so it is the one looked for. Capsule's own export needs no looking for: the scan reads it.
//!
//! A folder's name alone is no sign. It says which folder is named to the user once a record is found.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use capsule_core::import::scan::SourceRoot;
use serde::Deserialize;
use serde::de::IgnoredAny;
use thiserror::Error;

use super::takeout::{
    has_supplemental_name, is_album_manifest, is_google_folder, is_part_archive, is_takeout_folder,
};
use crate::import::archive::read_bounded;
use crate::import::roots::{SourceGone, unless_gone};
use crate::import::steady::is_unread;

/// The largest JSON file that is read to see whether it is a record. A real one is a few kilobytes.
const MAX_RECORD_BYTES: u64 = 64 * 1024;

/// The most folders the message names.
const NAMED: usize = 10;

/// What an import does with another service's export among its sources.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ForeignExports {
    /// End the scan with [`ExportFound`].
    #[default]
    Refuse,
    /// The user said that they are ordinary files.
    AsFiles,
}

/// A folder that holds a Google Takeout export, or a part of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundExport {
    /// The outermost folder of the export that is in the source. Without the exporter's own folders
    /// around it, the folder the records are in.
    pub folder: PathBuf,
    /// How many records of photos and albums it holds.
    pub records: usize,
    /// How many of the export's archives it holds.
    pub archives: usize,
}

/// The sources hold an export of Google Takeout, and nobody said to read it as one. Nothing was
/// imported.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub struct ExportFound {
    /// Where, in the order of the paths. Never empty.
    pub exports: Vec<FoundExport>,
}

impl ExportFound {
    /// The records in all of them.
    #[must_use]
    pub fn records(&self) -> usize {
        self.exports.iter().map(|export| export.records).sum()
    }

    /// The archives in all of them.
    #[must_use]
    pub fn archives(&self) -> usize {
        self.exports.iter().map(|export| export.archives).sum()
    }

    /// The first folders, one on a line, and how many more there are.
    #[must_use]
    pub fn folder_lines(&self) -> (Vec<String>, usize) {
        let folders = self.exports.iter().take(NAMED);
        let folders = folders.map(|export| export.folder.display().to_string());
        (folders.collect(), self.exports.len().saturating_sub(NAMED))
    }
}

impl std::fmt::Display for ExportFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the source holds a Google Takeout export, with {} record(s) of photos and albums and {} \
             archive(s). As ordinary files, its photos would lose the dates, places, captions and \
             albums in them, so nothing was imported. It is in:",
            self.records(),
            self.archives()
        )?;
        let (folders, more) = self.folder_lines();
        for folder in folders {
            write!(f, "\n  {folder}")?;
        }
        if more > 0 {
            write!(f, "\n  and {more} more folder(s)")?;
        }
        Ok(())
    }
}

/// What tells a record of a photo from any other JSON file.
#[derive(Deserialize)]
struct Record {
    #[serde(rename = "photoTakenTime")]
    taken: Option<IgnoredAny>,
}

/// What an album's `metadata.json` holds. An older export has all of it, and a newer one a title.
#[derive(Deserialize)]
struct Album {
    title: Option<IgnoredAny>,
    access: Option<IgnoredAny>,
    date: Option<AlbumDate>,
}

#[derive(Deserialize)]
struct AlbumDate {
    timestamp: Option<IgnoredAny>,
}

/// Refuse `files` when an export of another service is among them. Otherwise return the JSON files that a
/// failing read kept from being known, with the reason. No photo beside one may be imported, because it
/// can be the photo's record.
///
/// # Errors
///
/// [`ExportFound`] in the inner result, and [`SourceGone`] when a file could not be read because its
/// source is no longer there.
pub(crate) fn refuse(
    files: &[PathBuf],
    sources: &[PathBuf],
    roots: &[SourceRoot],
) -> Result<Result<BTreeMap<PathBuf, String>, ExportFound>, SourceGone> {
    let mut found: BTreeMap<PathBuf, FoundExport> = BTreeMap::new();
    let mut unread = BTreeMap::new();
    for path in files {
        let is_archive = is_part_archive(path);
        if !is_archive {
            match is_record(path, sources, roots)? {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "import scan: a JSON file could not be read");
                    unread.insert(path.clone(), error.to_string());
                    continue;
                }
            }
        }
        let folder = export_around(path, sources);
        tracing::debug!(path = %path.display(), folder = %folder.display(), is_archive, "import scan: a sign of an export");
        let export = found.entry(folder.clone()).or_insert(FoundExport {
            folder,
            records: 0,
            archives: 0,
        });
        if is_archive {
            export.archives += 1;
        } else {
            export.records += 1;
        }
    }
    if found.is_empty() {
        return Ok(Ok(unread));
    }
    let found = ExportFound {
        exports: outermost(found),
    };
    tracing::warn!(
        folders = found.exports.len(),
        records = found.records(),
        archives = found.archives(),
        "import scan: refused, because an export would be read as ordinary files"
    );
    Ok(Err(found))
}

/// `found` without the folders that lie in another, which holds their signs then. A folder comes right
/// before what is in it.
fn outermost(found: BTreeMap<PathBuf, FoundExport>) -> Vec<FoundExport> {
    let mut exports: Vec<FoundExport> = Vec::new();
    for export in found.into_values() {
        match exports.last_mut() {
            Some(outer) if export.folder.starts_with(&outer.folder) => {
                outer.records += export.records;
                outer.archives += export.archives;
            }
            _ => exports.push(export),
        }
    }
    exports
}

/// Whether the file at `path` is a record of Takeout's. What it holds decides, and its name where that
/// says enough. The inner error is that of a read that failed.
fn is_record(
    path: &Path,
    sources: &[PathBuf],
    roots: &[SourceRoot],
) -> Result<io::Result<bool>, SourceGone> {
    let is_json = |ext: &OsStr| ext.eq_ignore_ascii_case("json");
    if !path.extension().is_some_and(is_json) {
        return Ok(Ok(false));
    }
    if has_supplemental_name(path) {
        return Ok(Ok(true));
    }
    let read = unless_gone(roots, path, read_bounded(path, MAX_RECORD_BYTES))?;
    let bytes = match read {
        Ok(bytes) => bytes,
        Err(error) if is_unread(&error) => return Ok(Err(error)),
        // Too large for a record.
        Err(_) => return Ok(Ok(false)),
    };
    if is_album_manifest(path) {
        let album = serde_json::from_slice::<Album>(&bytes);
        return Ok(Ok(album.is_ok_and(|album| {
            let is_dated = album.date.is_some_and(|date| date.timestamp.is_some());
            album.title.is_some()
                && (is_dated || album.access.is_some() || marked(path, sources).is_some())
        })));
    }
    let record = serde_json::from_slice::<Record>(&bytes);
    Ok(Ok(record.is_ok_and(|record| record.taken.is_some())))
}

/// The folders around `path`, from the source that holds it inwards. The innermost source, where one
/// lies in another.
fn folders_around<'a>(path: &'a Path, sources: &[PathBuf]) -> Vec<&'a Path> {
    let holds = |source: &&PathBuf| path != source.as_path() && path.starts_with(source);
    let source = sources.iter().filter(holds);
    let source = source.max_by_key(|source| source.components().count());
    let mut folders: Vec<&Path> = path
        .ancestors()
        .skip(1)
        .take_while(|folder| source.is_some_and(|source| folder.starts_with(source)))
        .collect();
    folders.reverse();
    folders
}

/// The outermost of the exporter's own folders around `path`.
fn marked<'a>(path: &'a Path, sources: &[PathBuf]) -> Option<&'a Path> {
    let folders = folders_around(path, sources);
    let named = |is_it: fn(&OsStr) -> bool| {
        let mut folders = folders.iter();
        folders.find(|folder| folder.file_name().is_some_and(is_it))
    };
    named(is_takeout_folder)
        .or_else(|| named(is_google_folder))
        .copied()
}

/// The folder to import as an export for the sign at `path`.
fn export_around(path: &Path, sources: &[PathBuf]) -> PathBuf {
    marked(path, sources)
        .or_else(|| path.parent())
        .unwrap_or(path)
        .to_path_buf()
}

#[cfg(test)]
mod tests;

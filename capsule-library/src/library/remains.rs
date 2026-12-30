//! What is in a folder where a library is to be made, or was: nothing, what an
//! [`init_library`](crate::library::init_library) that was cut off left, a library, or something
//! else. Reads only.
//!
//! `init_library` writes over an unfinished library, so a file is taken for one of its own only when
//! its content shows it. One that is damaged or unknown is somebody's.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::{fs, io};

use capsule_core::sidecar::library_version::CURRENT_LIBRARY_VERSION;
use rusqlite::Connection;

use crate::db::DatabaseDriver;
use crate::db::schema::SCHEMA_VERSION;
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

/// More than the catalog of a new library and its log take, in bytes. A larger one is not read.
const LARGEST_NEW_CATALOG: u64 = 16 * 1024 * 1024;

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
            let lacks_config = is_blank(&state.join("config.cbor"))?;
            let is_unfinished =
                found.version == CURRENT_LIBRARY_VERSION && lacks_config && foreign.is_none();
            return Ok(if is_unfinished {
                Self::Unfinished
            } else {
                Self::Library
            });
        }
        let foreign = match foreign {
            None => first_unproven(&state)?,
            found => found,
        };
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
    Ok((!is_new_catalog(&catalog)?).then_some(catalog))
}

/// The first of the version file, which does not read, and the config in `state` that `init_library`
/// did not write. It puts both in their place whole, so a cut leaves each one whole or blank.
fn first_unproven(state: &Path) -> io::Result<Option<PathBuf>> {
    let (version, config) = (state.join("version.cbor"), state.join("config.cbor"));
    if !is_blank(&version)? {
        return Ok(Some(version));
    }
    let is_ours = is_blank(&config)? || read_library_config(&config).is_ok();
    Ok((!is_ours).then_some(config))
}

/// Whether the file at `path` holds nothing: it is not there, or is empty, or is all zeros, as a power
/// cut leaves one whose bytes were not on the disk yet.
pub(crate) fn is_blank(path: &Path) -> io::Result<bool> {
    let mut file = match fs::File::open(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        opened => opened?,
    };
    let mut buffer = [0; 8192];
    loop {
        match file.read(&mut buffer)? {
            0 => return Ok(true),
            read if buffer[..read].iter().any(|byte| *byte != 0) => return Ok(false),
            _ => {}
        }
    }
}

/// Whether the catalog at `path`, with the log beside it, is one that `init_library` made or began and
/// nothing was ever written to: blank, or with no table but Capsule's own, and those as they are when
/// new.
///
/// A copy is asked, because SQLite writes to what it opens, and deletes a log it takes for a stale one.
fn is_new_catalog(path: &Path) -> io::Result<bool> {
    let logs = ["library.sqlite-wal", "library.sqlite-journal"].map(|log| path.with_file_name(log));
    let catalog_is_blank = is_blank(path)?;
    let shared = path.with_file_name("library.sqlite-shm");
    // SQLite makes it 3 zeros long, and then a number of whole blocks.
    if !is_blank(&shared)? && fs::metadata(&shared)?.len() % 32_768 != 0 {
        return Ok(false);
    }
    if catalog_is_blank && is_blank(&logs[0])? && is_blank(&logs[1])? {
        return Ok(true);
    }
    let mut size = 0;
    for file in [path, &logs[0], &logs[1]] {
        size += match fs::metadata(file) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            meta => meta?.len(),
        };
    }
    if size > LARGEST_NEW_CATALOG {
        return Ok(false);
    }
    for (log, is_sqlites) in logs.iter().zip([is_write_ahead_log, is_rollback_journal]) {
        if !is_blank(log)? && !is_sqlites(&fs::read(log)?) {
            return Ok(false);
        }
    }
    if catalog_is_blank && is_blank(&logs[0])? {
        // The journal says how many pages the catalog had before: a new one had none.
        return Ok(fs::read(&logs[1])?.get(16..20) == Some(&[0; 4]));
    }
    let scratch = tempfile::tempdir()?;
    let copy = scratch.path().join(CATALOG_FILES[0]);
    if catalog_is_blank {
        // SQLite reads no log beside an empty file.
        fs::write(&copy, [0; 4096])?;
    } else {
        fs::copy(path, &copy)?;
    }
    for log in &logs {
        if log.exists() {
            fs::copy(
                log,
                copy.with_file_name(log.file_name().unwrap_or_default()),
            )?;
        }
    }
    let log = if logs[0].exists() {
        fs::read(&logs[0])?
    } else {
        Vec::new()
    };
    let is_new = Connection::open(&copy).and_then(|copy| {
        let version: u32 = copy.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        let new = DatabaseDriver::open_in_memory()?;
        let whole: String = copy.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        let read: i64 = copy.query_row("PRAGMA wal_checkpoint", [], |row| row.get(1))?;
        // One that was cut off has a part of the tables, and is stamped last.
        Ok(whole == "ok"
            && !has_lost_commit(&log, usize::try_from(read).unwrap_or(0))
            && (version == 0 || version == SCHEMA_VERSION)
            && content(&copy)?.is_subset(&content(new.connection())?))
    });
    Ok(is_new.unwrap_or_else(|error| {
        tracing::info!(path = %path.display(), %error, "library remains: no catalog of Capsule's");
        false
    }))
}

/// Whether `log` begins as a write-ahead log of SQLite does.
fn is_write_ahead_log(log: &[u8]) -> bool {
    log.starts_with(&[0x37, 0x7F, 0x06])
}

/// Whether `journal` begins as a rollback journal of SQLite does, for pages of 4096 bytes. The first
/// 12 bytes are zeros until what follows them is on the disk.
fn is_rollback_journal(journal: &[u8]) -> bool {
    let magic = [0xD9, 0xD5, 0x05, 0xF9, 0x20, 0xA1, 0x63, 0xD7];
    let sizes = [0, 0, 2, 0, 0, 0, 16, 0];
    (journal.starts_with(&magic) || journal.starts_with(&[0; 12]))
        && journal.get(20..28) == Some(&sizes)
}

/// Whether the write-ahead log `log` has a whole commit after the `read` frames that SQLite took from
/// it. SQLite passes over a commit only where the log is damaged; a cut leaves none.
///
/// A frame is a page of 4096 bytes after a header of 24, whose second number is not zero in the last
/// frame of a commit: <https://sqlite.org/fileformat2.html#walformat>.
fn has_lost_commit(log: &[u8], read: usize) -> bool {
    log.get(32..)
        .unwrap_or_default()
        .as_chunks::<{ 24 + 4096 }>()
        .0
        .iter()
        .skip(read)
        .any(|frame| frame[4..8] != [0; 4])
}

/// Everything a catalog defines, by kind, name and text, and how many rows each table has.
fn content(catalog: &Connection) -> rusqlite::Result<BTreeSet<(String, String, String, i64)>> {
    let mut defined = catalog
        .prepare("SELECT type, name, coalesce(sql, '') FROM sqlite_master WHERE name NOT LIKE 'sqlite\\_%' ESCAPE '\\'")?;
    let defined = defined
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<Vec<(String, String, String)>>>()?;
    defined
        .into_iter()
        .map(|(kind, name, text)| {
            let rows = if kind == "table" {
                let quoted = name.replace('"', "\"\"");
                let count = format!("SELECT count(*) FROM \"{quoted}\"");
                catalog.query_row(&count, [], |row| row.get(0))?
            } else {
                0
            };
            Ok((kind, name, text, rows))
        })
        .collect()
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

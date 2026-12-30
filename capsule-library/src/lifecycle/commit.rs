//! Committing the files of one or more assets as one unit (design/filesystem/maintenance,
//! Atomic Writes and Crash Recovery).
//!
//! One rename is atomic and several are not. Before the first rename of a rewrite, the version
//! every file is about to replace is written to one record under `.library/commits/`, durably.
//! Removing that record is the commit. So:
//!
//! - a failure while the process runs puts the displaced versions back, and the caller's edit
//!   did not happen;
//! - a crash leaves the record, and the next open puts them back before it reads any asset.
//!
//! Every write first settles whatever record is left, and so does a read that finds other sealed
//! metadata than the library knows ([`super::sealed_metadata`]). An edit on top of a half-undone
//! one would be lost when the older record is applied, so while a record cannot be settled no
//! rewrite is accepted.
//!
//! An asset's first write keeps no record: there is nothing to put back, and its chain, renamed
//! last, already makes an interrupted one visible and repairable
//! ([`super::unanchored`]).

use std::fs;
use std::path::{Component, Path, PathBuf};

use capsule_core::cbor;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::import::{create_dir_durable, sync_dir_entries};
use super::{LifecycleError, Result};
use crate::utils::paths::write_durable;

/// The version of the record this build writes and reads. A record of another version is never
/// guessed at: it stays, and rewrites are refused until a client that knows it settles it.
const RECORD_VERSION: u16 = 1;

/// What a rewrite replaces, as it was before the first rename.
#[derive(Debug, Serialize, Deserialize)]
struct CommitRecord {
    version: u16,
    files: Vec<DisplacedFile>,
}

/// One file of a rewrite.
#[derive(Debug, Serialize, Deserialize)]
struct DisplacedFile {
    /// The file, relative to the library root, one component per element.
    path: Vec<String>,
    /// Its bytes before the rewrite; absent when it did not exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(with = "serde_bytes")]
    displaced: Option<Vec<u8>>,
}

fn io_error(what: &str, path: &Path, error: &std::io::Error) -> LifecycleError {
    LifecycleError::Io(format!("{what} {}: {error}", path.display()))
}

fn commits_dir(root: &Path) -> PathBuf {
    root.join(".library").join("commits")
}

/// A rewrite in progress: its record is on disk and its files may be renamed.
#[must_use = "a rewrite is undone by the next one unless it is committed"]
pub(super) struct Rewrite {
    root: PathBuf,
    record: PathBuf,
}

impl Rewrite {
    /// Settle any record an earlier rewrite left, then record what `targets` hold now.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Io`] when a leftover record cannot be settled or this one cannot be
    /// written; nothing of the rewrite has happened.
    pub(super) fn begin(root: &Path, targets: &[PathBuf]) -> Result<Self> {
        settle(root)?;
        let files = targets
            .iter()
            .map(|target| {
                let displaced = match fs::read(target) {
                    Ok(bytes) => Some(bytes),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => return Err(io_error("read", target, &e)),
                };
                Ok(DisplacedFile {
                    path: relative(root, target)?,
                    displaced,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let bytes = cbor::to_canonical_vec(&CommitRecord {
            version: RECORD_VERSION,
            files,
        })
        .map_err(|e| LifecycleError::Cbor(e.to_string()))?;
        let dir = commits_dir(root);
        create_dir_durable(&dir)?;
        let record = dir.join(format!("{}.cbor", Uuid::now_v7().simple()));
        write_durable(&record, &bytes).map_err(|e| io_error("record", &record, &e))?;
        tracing::trace!(record = %record.display(), files = targets.len(), "commit: rewrite recorded");
        Ok(Self {
            root: root.to_owned(),
            record,
        })
    }

    /// Commit: every rename is in place and durable, so what they replaced is let go. When the
    /// record cannot be removed the rewrite is undone, because the next open would undo it.
    pub(super) fn commit(self) -> Result<()> {
        match forget(&self.record) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.undo();
                Err(error)
            }
        }
    }

    /// Put every file back as it was. A failure leaves the record, which the next write or open
    /// settles before anything else.
    pub(super) fn undo(self) {
        match undo_record(&self.root, &self.record) {
            Ok(files) => tracing::warn!(files, "commit: a rewrite failed and was undone"),
            Err(error) => tracing::error!(
                record = %self.record.display(),
                %error,
                "commit: a failed rewrite could not be undone; no asset is rewritten until it is"
            ),
        }
    }
}

/// Undo every rewrite that was recorded and never committed, returning how many there were.
///
/// # Errors
///
/// [`LifecycleError`] when a record cannot be read or applied. It stays, and nothing newer may
/// be written until it is settled.
pub(super) fn settle(root: &Path) -> Result<usize> {
    let dir = commits_dir(root);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(io_error("list", &dir, &e)),
    };
    let mut records = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| io_error("list", &dir, &e))?.path();
        match path.extension().and_then(std::ffi::OsStr::to_str) {
            Some("cbor") => records.push(path),
            // Staged and never renamed: its rewrite had not begun.
            Some("tmp") => {
                if let Err(error) = fs::remove_file(&path) {
                    tracing::warn!(path = %path.display(), %error, "commit: a torn record was not removed");
                }
            }
            _ => {}
        }
    }
    // Newest first, so were there ever two, the oldest version is what stands.
    records.sort_unstable();
    for record in records.iter().rev() {
        let files = undo_record(root, record)?;
        tracing::warn!(
            record = %record.display(),
            files,
            "commit: an interrupted rewrite was undone; its files are as they were before it"
        );
    }
    Ok(records.len())
}

/// Write back every file `record` displaced, then remove it. Applying it twice ends the same.
fn undo_record(root: &Path, record: &Path) -> Result<usize> {
    let bytes = fs::read(record).map_err(|e| io_error("read", record, &e))?;
    let decoded: CommitRecord = cbor::from_slice(&bytes)
        .map_err(|e| LifecycleError::Cbor(format!("commit record {}: {e}", record.display())))?;
    if decoded.version != RECORD_VERSION {
        return Err(LifecycleError::Cbor(format!(
            "commit record {} is version {}, which this build does not know",
            record.display(),
            decoded.version
        )));
    }
    for file in &decoded.files {
        let target = resolve(root, &file.path)?;
        match &file.displaced {
            Some(bytes) => {
                write_durable(&target, bytes).map_err(|e| io_error("restore", &target, &e))?;
            }
            None => match fs::remove_file(&target) {
                Ok(()) => {
                    if let Some(dir) = target.parent() {
                        sync_dir_entries(dir)?;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_error("remove", &target, &e)),
            },
        }
    }
    forget(record)?;
    Ok(decoded.files.len())
}

/// Remove `record`, durably.
fn forget(record: &Path) -> Result<()> {
    fs::remove_file(record).map_err(|e| io_error("remove", record, &e))?;
    #[cfg(test)]
    crate::utils::power_cut::note(crate::utils::power_cut::Step::Remove(record.to_owned()));
    record.parent().map_or(Ok(()), sync_dir_entries)
}

/// `target` below `root`, component by component.
fn relative(root: &Path, target: &Path) -> Result<Vec<String>> {
    target
        .strip_prefix(root)
        .ok()
        .and_then(|path| {
            path.components()
                .map(|part| match part {
                    Component::Normal(name) => name.to_str().map(str::to_owned),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| LifecycleError::Io(format!("{} is not a library file", target.display())))
}

/// The file a record names: only ever one under `media/`, whatever the record says.
fn resolve(root: &Path, path: &[String]) -> Result<PathBuf> {
    let plain = path.iter().all(|part| {
        let mut parts = Path::new(part).components();
        matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none()
    });
    if !plain || path.first().map(String::as_str) != Some("media") {
        return Err(LifecycleError::Io(format!(
            "a commit record names {path:?}, which is not an asset's file"
        )));
    }
    Ok(path.iter().fold(root.to_owned(), |at, part| at.join(part)))
}

#[cfg(test)]
mod tests;

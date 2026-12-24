//! The moderation entries this library verified, kept per server (SSoT:
//! [Moderation — The Moderation Record](https://docs/design/moderation/#the-moderation-record)).
//!
//! A server serves the whole record on every read, so what this keeps is only for the day the
//! server serves another one: an entry seen before and gone or changed now is a gap or a fork
//! ([`check_record`]), and the kept entry, which the server signed, shows what it said first.
//! Kept entries are therefore never dropped or replaced.
//!
//! `.library/moderation.cbor` is canonical CBOR of a versioned map from a server's canonical
//! origin to the entries, oldest first, each in the bytes the server served.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use capsule_core::cbor::{self, CanonicalError};
use capsule_core::crypto::moderation_record::{
    ModerationEntry, RecordFault, RecordOf, check_record,
};
use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;

use crate::utils::paths::write_durable;

/// The file's schema version. A file stamped with another one is refused, never rewritten.
const FILE_VERSION: u8 = 1;

/// The on-disk shape.
#[derive(Debug, Serialize, Deserialize)]
struct EvidenceFile {
    version: u8,
    servers: BTreeMap<String, Vec<ByteBuf>>,
}

/// Errors reading or writing the kept entries.
#[derive(Debug, thiserror::Error)]
pub enum ModerationEvidenceError {
    /// The file was written by a schema this build does not know.
    #[error("the moderation record file has schema v{found}; this build reads v{FILE_VERSION}")]
    UnsupportedVersion {
        /// The version the file carries.
        found: u8,
    },
    /// The file or a kept entry could not be decoded or encoded.
    #[error("moderation record codec: {0}")]
    Codec(#[from] CanonicalError),
    /// A filesystem error.
    #[error("moderation record I/O: {0}")]
    Io(#[from] std::io::Error),
}

/// `.library/moderation.cbor`: the verified moderation entries of every server.
#[must_use]
pub fn moderation_evidence_path(root: &Path) -> PathBuf {
    root.join(".library").join("moderation.cbor")
}

fn load(root: &Path) -> Result<EvidenceFile, ModerationEvidenceError> {
    let bytes = match fs::read(moderation_evidence_path(root)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(EvidenceFile {
                version: FILE_VERSION,
                servers: BTreeMap::new(),
            });
        }
        Err(error) => return Err(error.into()),
    };
    let file: EvidenceFile = cbor::from_slice(&bytes)?;
    if file.version != FILE_VERSION {
        return Err(ModerationEvidenceError::UnsupportedVersion {
            found: file.version,
        });
    }
    Ok(file)
}

fn entries(file: &EvidenceFile, origin: &str) -> Result<Vec<ModerationEntry>, CanonicalError> {
    let kept = file.servers.get(origin).into_iter().flatten();
    kept.map(|bytes| ModerationEntry::from_canonical_cbor(bytes))
        .collect()
}

/// The entries kept for `origin`, oldest first.
///
/// # Errors
///
/// [`ModerationEvidenceError`] when the file cannot be read.
pub fn load_moderation_evidence(
    root: &Path,
    origin: &str,
) -> Result<Vec<ModerationEntry>, ModerationEvidenceError> {
    Ok(entries(&load(root)?, origin)?)
}

/// Check the record `origin` just `served` against the entries kept for it, and keep the new ones
/// when it holds. A record with a fault is reported and nothing is written.
///
/// # Errors
///
/// [`ModerationEvidenceError`] when the file cannot be read or written.
#[tracing::instrument(skip(root, of, served), fields(served = served.len()))]
pub fn keep_moderation_record(
    root: &Path,
    origin: &str,
    of: RecordOf<'_>,
    served: &[ModerationEntry],
) -> Result<Result<(), RecordFault>, ModerationEvidenceError> {
    let mut file = load(root)?;
    let kept = entries(&file, origin)?;
    if let Err(fault) = check_record(of, &kept, served) {
        tracing::warn!(kept = kept.len(), %fault, "the served moderation record is not whole");
        return Ok(Err(fault));
    }
    if served.len() > kept.len() {
        let bytes = served
            .iter()
            .map(|entry| ByteBuf::from(entry.to_canonical_cbor()))
            .collect();
        file.servers.insert(origin.to_owned(), bytes);
        let path = moderation_evidence_path(root);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        write_durable(&path, &cbor::to_canonical_vec(&file)?)?;
        tracing::info!(
            added = served.len() - kept.len(),
            "kept new moderation entries"
        );
    }
    Ok(Ok(()))
}

#[cfg(test)]
mod tests;

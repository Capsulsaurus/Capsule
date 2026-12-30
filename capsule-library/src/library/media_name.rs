//! What a file name under `media/` says a file is, and the names Capsule writes there.
//!
//! `{id}.{ext}`, with one dot, is always the user's original, whatever its ending. Everything
//! Capsule writes has at least two dots, so no ending of a user's file can give an original the
//! name of a record. A write that is not finished has the full name of its target and `.tmp`.
//!
//! Every walk of `media/` asks [`classify`], and every record is named by [`Record::file_name`],
//! so a new record has one place to be added to.

use std::path::{Path, PathBuf};

use uuid::Uuid;

/// What ends the name of a write that is not finished: [`tmp_path`](super::tmp_path) adds it.
const UNFINISHED: &str = ".tmp";

/// The ending of an original whose source has none the library keeps.
pub(crate) const NO_ENDING: &str = "bin";

/// A file Capsule keeps about one asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Record {
    /// The signed metadata sidecar.
    Sidecar,
    /// The provenance chain.
    Chain,
    /// The custody receipts.
    Receipts,
    /// The storage attestations.
    Attestations,
    /// The sealed metadata blob the newest metadata record binds.
    SealedMetadata,
    /// The sealed metadata blob the `create` binds, in its own folder.
    CreateMetadata,
    /// The signed manifests of the thumbnail and the preview, in the folder of those.
    DerivativeManifests,
}

impl Record {
    const ALL: [Self; 7] = [
        Self::Sidecar,
        Self::Chain,
        Self::Receipts,
        Self::Attestations,
        Self::SealedMetadata,
        Self::CreateMetadata,
        Self::DerivativeManifests,
    ];

    /// What follows the first dot of the name. Each has a dot of its own.
    const fn ending(self) -> &'static str {
        match self {
            Self::Sidecar => "sidecar.cbor",
            Self::Chain => "provenance.cbor",
            Self::Receipts => "receipts.cbor",
            Self::Attestations => "attestations.cbor",
            Self::SealedMetadata => "metadata.bin",
            Self::CreateMetadata => "create-metadata.bin",
            Self::DerivativeManifests => "derivatives.cbor",
        }
    }

    /// The name of this record of `asset_id`.
    pub(crate) fn file_name(self, asset_id: &Uuid) -> String {
        format!("{}.{}", asset_id.simple(), self.ending())
    }

    /// The path of this record of `asset_id` in `dir`.
    pub(crate) fn path_in(self, dir: &Path, asset_id: &Uuid) -> PathBuf {
        dir.join(self.file_name(asset_id))
    }
}

/// What a file named for an asset is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaName<'a> {
    /// The user's original, with its ending.
    Original(&'a str),
    /// A file Capsule keeps about the asset.
    Record(Record),
    /// The picture of a thumbnail or a preview.
    Derivative,
    /// What is left of a write of any of these that did not finish. Nothing refers to it.
    Unfinished,
    /// Anything else, such as what another program wrote beside a photo.
    Unknown,
}

/// The asset the file `name` is named for, and what it is by that name. `None` for a file that is
/// named for no asset.
pub(crate) fn classify(name: &str) -> Option<(Uuid, MediaName<'_>)> {
    let (stem, rest) = name.split_once('.')?;
    Some((id_of(stem)?, classify_rest(rest)))
}

/// The id that `stem` writes the one way Capsule does: 32 digits, in lowercase and without hyphens.
/// Another program's file can have an id in its name written otherwise.
fn id_of(stem: &str) -> Option<Uuid> {
    let is_ours = stem.len() == 32
        && stem
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    is_ours.then(|| Uuid::parse_str(stem).ok()).flatten()
}

/// What the file is that has `rest` after the first dot of its name.
fn classify_rest(rest: &str) -> MediaName<'_> {
    if !rest.contains('.') {
        return MediaName::Original(rest);
    }
    if let Some(target) = rest.strip_suffix(UNFINISHED) {
        return match classify_rest(target) {
            MediaName::Original(_) | MediaName::Record(_) | MediaName::Derivative => {
                MediaName::Unfinished
            }
            MediaName::Unfinished | MediaName::Unknown => MediaName::Unknown,
        };
    }
    if let Some(record) = Record::ALL.into_iter().find(|kind| kind.ending() == rest) {
        return MediaName::Record(record);
    }
    match rest.split_once('.') {
        Some(("thumbnail" | "preview", format)) if !format.contains('.') => MediaName::Derivative,
        _ => MediaName::Unknown,
    }
}

/// The asset whose original the file at `path` is by its name, when that write did not finish.
pub(crate) fn unfinished_original(path: &Path) -> Option<Uuid> {
    let target = path.file_name()?.to_str()?.strip_suffix(UNFINISHED)?;
    match classify(target)? {
        (asset_id, MediaName::Original(_)) => Some(asset_id),
        _ => None,
    }
}

/// The asset the file at `path` is named for, whatever it is of it.
pub(crate) fn asset_named(path: &Path) -> Option<Uuid> {
    id_of(path.file_name()?.to_str()?.split('.').next()?)
}

/// [`classify`] of the last part of `path`.
pub(crate) fn classify_path(path: &Path) -> Option<(Uuid, MediaName<'_>)> {
    classify(path.file_name()?.to_str()?)
}

/// The asset whose `record` the file at `path` is by its name.
pub(crate) fn asset_of_record(path: &Path, record: Record) -> Option<Uuid> {
    let (asset_id, name) = classify_path(path)?;
    (name == MediaName::Record(record)).then_some(asset_id)
}

/// The longest ending an original keeps, in characters.
const LONGEST_ENDING: usize = 16;

/// The ending the original of a file called `name` has in the library: its own in lowercase if that
/// is 1 to 16 ASCII letters and digits, which every file system takes, and `bin` otherwise. The signed
/// record keeps the whole name. It has no dot, which keeps the original from the name of a record.
pub(crate) fn original_ending(name: &Path) -> String {
    name.extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| (1..=LONGEST_ENDING).contains(&ext.len()))
        .filter(|ext| ext.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .map_or_else(|| NO_ENDING.to_owned(), str::to_ascii_lowercase)
}

/// The name of the original of `asset_id` whose ending is `ext`.
pub(crate) fn original_name(asset_id: &Uuid, ext: &str) -> String {
    debug_assert!(!ext.contains('.'), "an original's name has one dot");
    format!("{}.{ext}", asset_id.simple())
}

#[cfg(test)]
mod tests;

//! Assets a newer version of Capsule wrote: shown, never edited, replaced or removed.
//!
//! Such an asset is intact, so it is neither damage nor missing ([Clients — E2, E4]). An edit made
//! here would sign over a state this build cannot represent whole, and lose what it did not read.
//! Two guards hold that:
//!
//! - [`Workspace::ensure_editable`] is for what this device decides: every edit, which is built in
//!   [`Workspace::next_state`], a reseal and a purge. It also covers what the sync feed holds.
//! - [`Workspace::ensure_replaceable`] is for what is written over the files here, whoever made
//!   it: it stands in the lowest writers of an asset's signed files and originals. An asset whose
//!   newer state is only in the feed passes it, because a verified record that follows the one held
//!   replaces nothing newer.
//!
//! [Clients — E2, E4]: https://docs/design/clients/#forward-compatibility

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use capsule_core::cbor;
use capsule_core::crypto::primitives::ProtocolDate;
use capsule_core::crypto::provenance::{NewerVersion, ProvenanceRecord, RecordDecodeError};
use capsule_core::sidecar::SIDECAR_SCHEMA_V1;
use capsule_core::sidecar::shape::newer_schema;
use uuid::Uuid;

use super::{FeedRecords, LifecycleError, Result, Workspace};
use crate::library::media_name::Record;

/// The first of `records` signed under a protocol date this build does not implement.
pub(super) fn newer_record(records: &[ProvenanceRecord]) -> Option<NewerVersion> {
    records.iter().find_map(|record| {
        match ProtocolDate::of(&record.manifest.core.protocol_version) {
            ProtocolDate::Newer(date) => Some(NewerVersion::Protocol(date)),
            ProtocolDate::Implemented | ProtocolDate::Malformed => None,
        }
    })
}

/// What in the chain and the sidecar of `asset_id` in `dir` a newer version wrote. `None` when nothing says so, which leaves files that do not read as damage.
pub(super) fn newer_files(dir: &Path, asset_id: &Uuid) -> Option<NewerVersion> {
    let chain = fs::read(Record::Chain.path_in(dir, asset_id)).ok();
    let records: Vec<ciborium::Value> = chain
        .and_then(|bytes| cbor::from_slice(&bytes).ok())
        .unwrap_or_default();
    let in_chain = records.iter().find_map(|record| {
        match ProvenanceRecord::decode(&cbor::to_canonical_vec(record).ok()?) {
            Ok(record) => newer_record(std::slice::from_ref(&record)),
            Err(RecordDecodeError::Newer(newer)) => Some(newer),
            Err(RecordDecodeError::Malformed(_)) => None,
        }
    });
    in_chain.or_else(|| {
        let sidecar = fs::read(Record::Sidecar.path_in(dir, asset_id)).ok()?;
        newer_schema(&sidecar, SIDECAR_SCHEMA_V1).map(NewerVersion::Sidecar)
    })
}

/// The album the chain of `asset_id` in `dir` states, read from the bytes because its
/// records do not decode here. `None` when it is not where this build looks for it.
pub(super) fn album_of_unread(dir: &Path, asset_id: &Uuid) -> Option<Uuid> {
    let field = |value: &ciborium::Value, name: &str| {
        let entries = value.as_map()?;
        let (_, found) = entries
            .iter()
            .find(|(key, _)| key.as_text() == Some(name))?;
        Some(found.clone())
    };
    let bytes = fs::read(Record::Chain.path_in(dir, asset_id)).ok()?;
    let records: Vec<ciborium::Value> = cbor::from_slice(&bytes).ok()?;
    let core = field(&field(records.first()?, "manifest")?, "core")?;
    Uuid::from_slice(field(&core, "album_id")?.as_bytes()?).ok()
}

impl Workspace {
    /// Take note that a newer version wrote the files `asset_id` has in this library.
    pub(super) fn keep_newer(&mut self, asset_id: Uuid) {
        self.newer.insert(asset_id);
        self.newer_files.insert(asset_id);
    }

    /// How many creates that closing the epoch of `album_id` might leave out: this library has the
    /// chain and cannot read it, and `feed` does not settle it. An album that is not known counts
    /// as `album_id`.
    pub(super) fn unread_records(&self, album_id: &Uuid, feed: &FeedRecords) -> usize {
        self.newer_unread
            .iter()
            .filter(|(_, album)| album.is_none_or(|album| album == *album_id))
            .filter(|(asset_id, _)| !feed.settles(asset_id))
            .count()
    }

    /// Whether this library has the files of `asset_id` and cannot read its chain, because a newer
    /// version wrote it. Its create then counts as missing until a feed settles it.
    pub fn is_unread(&self, asset_id: &Uuid) -> bool {
        self.newer_unread.contains_key(asset_id)
    }

    /// The assets a newer version of Capsule wrote: those [`open`](Self::open) found in this
    /// library, readable here or not, and those [`hold_newer`](Self::hold_newer) named.
    pub fn newer_assets(&self) -> &BTreeSet<Uuid> {
        &self.newer
    }

    /// Refuse edits to `assets` too, and to no others than those whose files here a newer version
    /// wrote. A caller names here all that the sync feed holds from a newer version, each time that
    /// changes: this library has the state before it, and an edit of that would fork the asset.
    pub fn hold_newer(&mut self, assets: impl IntoIterator<Item = Uuid>) {
        self.newer = self.newer_files.iter().copied().chain(assets).collect();
    }

    /// Refuse to edit or purge an asset a newer version wrote, one of an album whose ledger is not in
    /// use here, because the epoch to sign under is not known then, or one whose files are not in their
    /// folder ([`ensure_in_place`](Self::ensure_in_place)).
    pub(super) fn ensure_editable(&self, asset_id: &Uuid) -> Result<()> {
        if self.newer.contains(asset_id) {
            tracing::warn!(%asset_id, "lifecycle: a newer version wrote this asset; the edit is refused");
            return Err(LifecycleError::NewerVersion(*asset_id));
        }
        if let Some(asset) = self.assets.get(asset_id)
            && !self.authorities.contains_key(&asset.album_id)
        {
            tracing::warn!(%asset_id, album_id = %asset.album_id, "lifecycle: the album's ledger is not in use; the edit is refused");
            return Err(LifecycleError::AlbumReadOnly(asset.album_id));
        }
        self.ensure_in_place(asset_id)
    }

    /// [`ensure_editable`](Self::ensure_editable), and refuse an asset whose sealed metadata is not the
    /// one this library knows. Asked where many are to be written as one, so that one that cannot be
    /// is named and left out instead of holding up the others.
    pub(super) fn ensure_writable(&self, asset_id: &Uuid) -> Result<()> {
        self.ensure_editable(asset_id)?;
        if let Some(asset) = self.assets.get(asset_id) {
            self.sealed_metadata_of(asset)?;
        }
        Ok(())
    }

    /// Whether a newer version wrote the files `asset_id` has here, so nothing may replace them.
    pub(super) fn keeps_newer_files(&self, asset_id: &Uuid) -> bool {
        self.newer_files.contains(asset_id)
    }

    /// Refuse to write over the files of an asset that a newer version wrote, or that are not in their
    /// folder.
    pub(super) fn ensure_replaceable(&self, asset_id: &Uuid) -> Result<()> {
        if self.keeps_newer_files(asset_id) {
            tracing::warn!(%asset_id, "lifecycle: a newer version wrote this asset's files; they are kept and the write is refused");
            return Err(LifecycleError::NewerVersion(*asset_id));
        }
        self.ensure_in_place(asset_id)
    }
}

#[cfg(test)]
mod tests;

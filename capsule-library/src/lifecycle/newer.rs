//! Assets a newer version of Capsule wrote: shown, never edited.
//!
//! Such an asset is intact, so it is neither damage nor missing ([Clients — E2, E4]). An edit made
//! here would sign over a state this build cannot represent whole, and lose what it did not read.
//! Every edit is built in [`Workspace::next_state`], which refuses it.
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

use super::{LifecycleError, Result, Workspace};

/// The first of `records` signed under a protocol date this build does not implement.
pub(super) fn newer_record(records: &[ProvenanceRecord]) -> Option<NewerVersion> {
    records.iter().find_map(|record| {
        match ProtocolDate::of(&record.manifest.core.protocol_version) {
            ProtocolDate::Newer(date) => Some(NewerVersion::Protocol(date)),
            ProtocolDate::Implemented | ProtocolDate::Malformed => None,
        }
    })
}

/// What in the signed files of one asset, `{stem}.provenance.cbor` and `{stem}.cbor` in `dir`, a
/// newer version wrote. `None` when nothing says so, which leaves files that do not read as damage.
pub(super) fn newer_files(dir: &Path, stem: &str) -> Option<NewerVersion> {
    let chain = fs::read(dir.join(format!("{stem}.provenance.cbor"))).ok();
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
        let sidecar = fs::read(dir.join(format!("{stem}.cbor"))).ok()?;
        newer_schema(&sidecar, SIDECAR_SCHEMA_V1).map(NewerVersion::Sidecar)
    })
}

impl Workspace {
    /// The assets a newer version of Capsule wrote: those [`open`](Self::open) found in this
    /// library, readable here or not, and those [`hold_newer`](Self::hold_newer) named.
    pub fn newer_assets(&self) -> &BTreeSet<Uuid> {
        &self.newer
    }

    /// Refuse edits to `assets` too. A caller names here what the sync feed holds from a newer
    /// version: this library has the state before it, and an edit of that would fork the asset.
    pub fn hold_newer(&mut self, assets: impl IntoIterator<Item = Uuid>) {
        self.newer.extend(assets);
    }

    /// Refuse to edit an asset a newer version wrote.
    pub(super) fn ensure_editable(&self, asset_id: &Uuid) -> Result<()> {
        if self.newer.contains(asset_id) {
            tracing::warn!(%asset_id, "lifecycle: a newer version wrote this asset; the edit is refused");
            return Err(LifecycleError::NewerVersion(*asset_id));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

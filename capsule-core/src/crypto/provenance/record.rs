//! Append-only, hash-chained provenance log per asset (SSoT: [Cryptography — Provenance
//! § Provenance of Library Modifications]).
//!
//! Each non-create record references its predecessor by SHA-256 hash; a rewrite of any
//! past record breaks the chain at that point and is detectable by any reader walking
//! forward from `create`. This is the structure that lets a key-holding attacker be
//! detected after the fact: history is read-only.
//!
//! [Cryptography — Provenance § Provenance of Library Modifications]: https://docs/design/cryptography/provenance/#provenance-of-library-modifications

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use super::checkpoint;
use super::manifest::{AssetManifest, ManifestCore, ManifestSchema};
use super::newer::NewerVersion;
use crate::cbor;
use crate::crypto::encryption::Spent;
use crate::crypto::hash::{self, Hash32};
use crate::crypto::keys::AmkVersion;
use crate::crypto::primitives::ProtocolDate;

/// The provenance-record version this build writes, and the newest it reads.
pub const PROVENANCE_RECORD_VERSION: u16 = 1;

/// One link in an asset's provenance chain.
///
/// The record leads with its [`version`](Self::version) ([Versioning — invariant 2]): the key
/// sorts first in canonical CBOR, and [`decode`](Self::decode) reads it before anything else,
/// so a record from a newer writer is recognised as such rather than misread as this version.
/// Every other decode path refuses it too, because the field's own decoder rejects a version
/// this build does not implement.
///
/// [Versioning — invariant 2]: https://docs/design/versioning/#system-invariants
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceRecord {
    /// The record schema version; [`PROVENANCE_RECORD_VERSION`] on every record this build
    /// writes.
    #[serde(deserialize_with = "known_record_version")]
    pub version: u16,
    /// The asset this chain belongs to.
    pub asset_id: Uuid,
    /// The signed manifest for this transition.
    pub manifest: AssetManifest,
    /// SHA-256 of the previous record; null only for `action = create`. Mirrors the
    /// manifest's own `prior_provenance_hash`, so signing the manifest signs this link.
    pub prior_provenance_hash: Option<Hash32>,
}

/// Why a provenance record's bytes could not be decoded.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RecordDecodeError {
    /// The record, or the manifest in it, declares a version newer than this build implements. It must be stored
    /// verbatim and quarantined, never applied, modified or re-encoded (versioning invariants
    /// 3 and 5); it becomes readable once the user updates.
    #[error(transparent)]
    Newer(#[from] NewerVersion),
    /// The bytes are not a well-formed record of a version this build reads.
    #[error("malformed provenance record: {0}")]
    Malformed(String),
}

/// The `version` field's decoder: a version this build does not read is a decode error on
/// every path, so no caller can mistake a newer record for a current one.
fn known_record_version<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
    let version = u16::deserialize(d)?;
    if version == 0 || version > PROVENANCE_RECORD_VERSION {
        return Err(serde::de::Error::custom(format!(
            "unsupported provenance record version {version}; this build reads 1..={PROVENANCE_RECORD_VERSION}"
        )));
    }
    Ok(version)
}

/// The text at `path`, a key per level, of a structure that is not decoded yet, if it has one.
pub(super) fn text_at<'a>(value: &'a ciborium::Value, path: &[&str]) -> Option<&'a str> {
    path.iter()
        .try_fold(value, |value, key| {
            let map = value.as_map()?;
            map.iter()
                .find(|(k, _)| k.as_text() == Some(key))
                .map(|(_, v)| v)
        })?
        .as_text()
}

impl ProvenanceRecord {
    /// A current-version record linking `manifest` into `asset_id`'s chain behind `prior`.
    pub fn new(asset_id: Uuid, manifest: AssetManifest, prior: Option<Hash32>) -> Self {
        Self {
            version: PROVENANCE_RECORD_VERSION,
            asset_id,
            manifest,
            prior_provenance_hash: prior,
        }
    }

    /// Decode one record, reading its leading `version`, then its manifest's, before anything
    /// else: a newer manifest may hold fields this build could only misread.
    ///
    /// A manifest of a later protocol date whose fields this build knows does decode, because a
    /// server stores what its operator's window admits. [`verify_asset`] holds it. One that does
    /// not decode is named as newer rather than malformed: a closed set grows only with the date.
    ///
    /// [`verify_asset`]: crate::crypto::verify_asset::verify_asset
    ///
    /// # Errors
    ///
    /// [`RecordDecodeError::Newer`] for a record or manifest a newer writer produced — the
    /// caller quarantines it — and [`RecordDecodeError::Malformed`] for anything else that does
    /// not decode, including a missing or non-integer version.
    pub fn decode(bytes: &[u8]) -> Result<Self, RecordDecodeError> {
        let value: ciborium::Value =
            cbor::from_slice(bytes).map_err(|e| RecordDecodeError::Malformed(e.to_string()))?;
        let version = value
            .as_map()
            .and_then(|map| map.iter().find(|(k, _)| k.as_text() == Some("version")))
            .and_then(|(_, v)| v.as_integer())
            .ok_or_else(|| {
                RecordDecodeError::Malformed("missing or non-integer record version".into())
            })?;
        let version = i128::from(version);
        if version > i128::from(PROVENANCE_RECORD_VERSION) {
            tracing::warn!(
                version = %version,
                max_known = PROVENANCE_RECORD_VERSION,
                "provenance record: version newer than this build reads"
            );
            let found = u64::try_from(version).unwrap_or(u64::MAX);
            return Err(NewerVersion::Record(found).into());
        }
        if let Some(ManifestSchema::Newer { found }) =
            text_at(&value, &["manifest", "core", "version"]).map(ManifestSchema::of)
        {
            tracing::warn!(
                found,
                "provenance record: its manifest is newer than this build reads"
            );
            return Err(NewerVersion::Manifest(found).into());
        }
        cbor::from_slice(bytes).map_err(|error| {
            let date = text_at(&value, &["manifest", "core", "protocol_version"]).map(ProtocolDate::of);
            if let Some(ProtocolDate::Newer(found)) = date {
                tracing::warn!(%found, %error, "provenance record: of a later protocol date, and does not decode");
                return NewerVersion::Protocol(found).into();
            }
            RecordDecodeError::Malformed(error.to_string())
        })
    }

    /// The content hash of this record (SHA-256 over its canonical CBOR, signatures
    /// included), used as the next record's `prior_provenance_hash`.
    pub fn record_hash(&self) -> Hash32 {
        hash::hash_bytes(&cbor::to_canonical_vec(self).expect("provenance record serializes"))
    }

    /// Whether the manifest's `prior_provenance_hash` mirrors the record's, as required.
    ///
    /// Public because the chain walker is not the only checker: `capsule-library`'s
    /// `Workspace::apply_remote_entry` decodes a record straight off the wire and must run the
    /// same check before it trusts either copy. provenance.md's *Chained, Append-Only Structure*
    /// is explicit that the two copies are "a checked invariant, not trusted redundancy", and a
    /// checker that lived in one place would leave the wire path unchecked.
    pub fn mirrors_manifest(&self) -> bool {
        self.manifest.core.prior_provenance_hash == self.prior_provenance_hash
    }
}

/// Errors from building or walking a provenance chain.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ChainError {
    /// The first record was not a `create`, or a `create` appeared mid-chain.
    #[error("chain root must be a single create record")]
    BadRoot,
    /// A record's `prior_provenance_hash` does not match the current chain head.
    #[error("record does not chain to the current head (stale or forked)")]
    BrokenLink,
    /// A record's manifest prior hash does not mirror the record's prior hash.
    #[error("manifest prior hash does not mirror the record")]
    MirrorMismatch,
    /// A continuation carries a wrapped file key its predecessor did not, or alters or drops it
    /// without replacing the bytes.
    #[error("record changes how the asset's file key is obtained")]
    FileKeyChanged,
    /// A checkpoint its reader may not take: one another account than the asset's owner signed,
    /// that stands for a record which is kept for good, or that was made in the trash.
    #[error("the checkpoint may not stand for the records it names")]
    BadCheckpoint,
}

/// An in-memory append-only provenance chain for one asset.
///
/// It may hold less than the whole: a checkpoint is appended behind the records it stands for,
/// behind some of them, or behind the kept record before them. [`depth`](Self::depth) counts them
/// all the same.
#[derive(Debug, Clone, Default)]
pub struct ProvenanceChain {
    records: Vec<ProvenanceRecord>,
    /// The position of each of `records` in the whole chain, from 1.
    depths: Vec<u64>,
}

/// The manifest that seals the metadata in effect after `records`, oldest first: the newest one
/// that binds a metadata blob. A `delete` or a `trash-restore` after it binds none and leaves the
/// sidecar as it was.
#[must_use]
pub fn sealing_manifest(records: &[ProvenanceRecord]) -> Option<&ManifestCore> {
    records
        .iter()
        .rev()
        .map(|record| &record.manifest.core)
        .find(|core| core.action.binds_metadata_blob())
}

impl ProvenanceChain {
    /// An empty chain.
    pub fn new() -> Self {
        Self::default()
    }

    /// The current chain head hash (the last record's hash), or `None` if empty.
    pub fn head(&self) -> Option<Hash32> {
        self.records.last().map(ProvenanceRecord::record_hash)
    }

    /// All records, oldest first.
    pub fn records(&self) -> &[ProvenanceRecord] {
        &self.records
    }

    /// Every sealing of the original this chain names, for the next one under `epoch`'s key. The
    /// asset's derivatives are sealed under the same id and are added by whoever holds their
    /// manifests.
    #[must_use]
    pub fn spent_originals(&self, epoch: AmkVersion) -> Spent {
        let mut spent = Spent::new(epoch);
        for record in &self.records {
            let core = &record.manifest.core;
            spent.add(core.amk_version, core.key_commitment);
        }
        spent
    }

    /// Every sealing of the metadata blob this chain names, for the next one under `epoch`'s key.
    #[must_use]
    pub fn spent_metadata(&self, epoch: AmkVersion) -> Spent {
        let mut spent = Spent::new(epoch);
        for record in &self.records {
            let core = &record.manifest.core;
            if let Some(commitment) = core.metadata_key_commitment {
                spent.add(core.amk_version, commitment);
            }
        }
        spent
    }

    /// The chain of `records`, oldest first, each appended as [`append`](Self::append) takes it.
    ///
    /// # Errors
    ///
    /// The first record that does not follow the ones before it.
    pub fn of(records: impl IntoIterator<Item = ProvenanceRecord>) -> Result<Self, ChainError> {
        let mut chain = Self::new();
        for record in records {
            chain.append(record)?;
        }
        Ok(chain)
    }

    /// Append a record, enforcing the chain invariants:
    /// the first record must be a `create` with a null prior; every later record's prior
    /// must equal the current head, or its checkpoint must stand for what is held after the record
    /// it names; and each record's manifest prior must mirror it.
    pub fn append(&mut self, record: ProvenanceRecord) -> Result<(), ChainError> {
        let depth = place(&self.records, &self.depths, &record)?;
        self.records.push(record);
        self.depths.push(depth);
        Ok(())
    }

    /// The position of the head in the whole chain, from 1, counting the records a checkpoint
    /// stands for. Zero when empty.
    #[must_use]
    pub fn depth(&self) -> u64 {
        self.depths.last().copied().unwrap_or(0)
    }

    /// [`depth`](Self::depth) of the record at `index` of [`records`](Self::records).
    #[must_use]
    pub fn depth_of(&self, index: usize) -> Option<u64> {
        self.depths.get(index).copied()
    }

    /// The position a record with the manifest `core` has in the whole chain, when the record it
    /// names as kept before it is held here.
    #[must_use]
    pub fn depth_after(&self, core: &ManifestCore) -> Option<u64> {
        let kept = core.kept_prior()?;
        let index = self
            .records
            .iter()
            .position(|record| record.record_hash() == kept)?;
        let replaced = core
            .checkpoint
            .as_ref()
            .map_or(0, |checkpoint| checkpoint.replaced.len() as u64);
        Some(self.depth_of(index)? + replaced + 1)
    }

    /// Walk the chain forward from `create`, asserting every link and mirror holds. Detects
    /// a dropped or rewritten record as a non-matching prior hash. (Signature verification
    /// is `verify_asset`'s job; this is structural chain integrity.)
    pub fn verify_walk(records: &[ProvenanceRecord]) -> Result<(), ChainError> {
        let mut depths = Vec::with_capacity(records.len());
        for (i, record) in records.iter().enumerate() {
            depths.push(place(&records[..i], &depths, record)?);
        }
        Ok(())
    }
}

/// The position `record` takes in the whole chain behind the held records `before`, whose own
/// positions are `depths`.
fn place(
    before: &[ProvenanceRecord],
    depths: &[u64],
    record: &ProvenanceRecord,
) -> Result<u64, ChainError> {
    if !record.mirrors_manifest() {
        return Err(ChainError::MirrorMismatch);
    }
    let core = &record.manifest.core;
    let (Some(last), Some(depth)) = (before.last(), depths.last()) else {
        return if core.action.is_create() && record.prior_provenance_hash.is_none() {
            Ok(1)
        } else {
            Err(ChainError::BadRoot)
        };
    };
    if core.action.is_create() {
        return Err(ChainError::BadRoot);
    }
    let earlier = if let Some(checkpoint) = &core.checkpoint {
        checkpoint::judge(checkpoint, record, before, depths)?
    } else if record.prior_provenance_hash == Some(last.record_hash()) {
        *depth
    } else {
        return Err(ChainError::BrokenLink);
    };
    // No record a checkpoint stands for changes the key, so the last one held speaks for the rest.
    if !core.keeps_file_key_of(&last.manifest.core) {
        return Err(ChainError::FileKeyChanged);
    }
    Ok(earlier + 1)
}

#[cfg(test)]
mod tests;

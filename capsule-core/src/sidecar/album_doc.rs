//! `AlbumDocV1` — an album's signed, versioned label record (SSoT: [Organization — Labels]).
//!
//! Keyed by `album_id` and sealed under the album's current AMK, it carries the album's labels
//! (an OR-set) and **its name** (an LWW register). The name used to live only in the device's
//! local keystore, so a restored or newly joined device saw `Recovered album`; carrying it here
//! lets every member converge on it. Like the sidecar, it is CRDT fields only, its schema is
//! field 0, and unknown keys survive under the signature.
//!
//! [Organization — Labels]: https://docs/design/organization/#labels

use std::collections::BTreeMap;

use ciborium::value::Value;
use uuid::Uuid;

use super::signed_doc::{self, DocError, Merged, SeenVersions, Versioned};
use crate::crypto::CryptoError;
use crate::crypto::hash::{Hash32, hash_bytes};
use crate::crypto::keys::{
    Amk, AmkVersion, Author, DeviceDirectory, DocKind, HybridSignature, Signer,
};
use crate::crypto::signed_kind::SignedKind;
use crate::metadata::crdt::{Lww, OrSet};

/// The current album-document schema version.
pub const ALBUM_DOC_SCHEMA_V1: u16 = 1;

/// The shortest window an album may keep deleted photos for by default, in seconds: 30 days.
pub const MIN_ALBUM_RETENTION_SECS: u64 = 30 * 24 * 60 * 60;

/// The longest, in seconds: 36 500 days. A deadline past it could not be written as a date.
pub const MAX_ALBUM_RETENTION_SECS: u64 = 36_500 * 24 * 60 * 60;

/// An album's signed label record.
#[derive(Debug, Clone, PartialEq)]
pub struct AlbumDocV1 {
    /// Schema version — integer **field 0**.
    pub album_doc_schema: u16,
    /// The album this record speaks for (UUIDv7).
    pub album_id: Uuid,
    /// The album's labels.
    pub labels: OrSet<String>,
    /// The album's display name.
    pub name: Lww<String>,
    /// How long the album keeps a deleted photo when the delete asks for nothing else, in seconds,
    /// from [`MIN_ALBUM_RETENTION_SECS`] on. It is fixed when the album is made. `None` for the
    /// shortest.
    pub retention_secs: Option<u64>,
    /// The version of the record, counted from 1.
    pub version: u64,
    /// The hash of the version this one replaces, `None` on the first.
    pub replaces: Option<Hash32>,
    /// Unknown CBOR keys preserved verbatim (covered by the signature).
    pub unknown: BTreeMap<String, Value>,
    /// Who signed the record. Covered by the signature, and `None` exactly while there is none.
    pub signed_by: Option<Author>,
    /// Hybrid signature over every other field, by the device `signed_by` names.
    pub signature: Option<HybridSignature>,
}

/// The window an album keeps deleted photos for when `asked` for it: never under
/// [`MIN_ALBUM_RETENTION_SECS`].
#[must_use]
pub fn album_retention_secs(asked: Option<u64>) -> u64 {
    asked
        .unwrap_or(MIN_ALBUM_RETENTION_SECS)
        .clamp(MIN_ALBUM_RETENTION_SECS, MAX_ALBUM_RETENTION_SECS)
}

impl AlbumDocV1 {
    /// An empty, unsigned record for `album_id`.
    pub fn new(album_id: Uuid) -> Self {
        Self {
            album_doc_schema: ALBUM_DOC_SCHEMA_V1,
            album_id,
            labels: OrSet::new(),
            name: Lww::new(),
            retention_secs: None,
            version: 1,
            replaces: None,
            unknown: BTreeMap::new(),
            signed_by: None,
            signature: None,
        }
    }

    fn to_entries(&self, include_signature: bool) -> Vec<(Value, Value)> {
        let mut m = vec![
            (
                Value::Integer(0u8.into()),
                Value::Integer(self.album_doc_schema.into()),
            ),
            ("album_id".into(), signed_doc::to_value(&self.album_id)),
            ("labels".into(), signed_doc::to_value(&self.labels)),
            ("name".into(), signed_doc::to_value(&self.name)),
        ];
        if let Some(secs) = self.retention_secs {
            m.push(("retention_secs".into(), Value::Integer(secs.into())));
        }
        for (k, v) in &self.unknown {
            m.push((Value::Text(k.clone()), v.clone()));
        }
        signed_doc::push_history(&mut m, self.version, self.replaces.as_ref());
        signed_doc::push_author(&mut m, self.signed_by.as_ref());
        if include_signature && let Some(sig) = &self.signature {
            m.push(("signature".into(), signed_doc::to_value(sig)));
        }
        m
    }

    /// The canonical bytes the signature covers (everything except `signature`).
    pub fn signing_bytes(&self) -> Vec<u8> {
        signed_doc::encode(self.to_entries(false))
    }

    /// The full canonical encoding, signature included.
    pub fn to_canonical_vec(&self) -> Vec<u8> {
        signed_doc::encode(self.to_entries(true))
    }

    /// Sign as `by`, whose device key `key` is.
    ///
    /// # Errors
    ///
    /// [`CryptoError`] when a hardware key refuses. The record is then unsigned.
    pub fn sign(&mut self, by: Author, key: &dyn Signer) -> Result<(), CryptoError> {
        self.signed_by = Some(by);
        self.signature = None;
        match key.sign(SignedKind::AlbumDoc, &self.signing_bytes()) {
            Ok(signature) => self.signature = Some(signature),
            Err(e) => {
                self.unsign();
                return Err(e);
            }
        }
        Ok(())
    }

    /// The hash that names this version, over its whole encoding.
    #[must_use]
    pub fn version_hash(&self) -> Hash32 {
        hash_bytes(&self.to_canonical_vec())
    }

    /// Begin a change: the record becomes the next version, on the signed one it was. A record
    /// that was never signed is still its first version.
    ///
    /// # Errors
    ///
    /// [`DocError::History`] when no version can follow this one; nothing is changed.
    pub fn revise(&mut self) -> Result<(), DocError> {
        if self.signature.is_some() {
            let next = signed_doc::next_version(self.version)?;
            self.place(next, self.hash());
        }
        Ok(())
    }

    /// Drop the signature and the author it names, as every change to the record must.
    pub fn unsign(&mut self) {
        self.signed_by = None;
        self.signature = None;
    }

    /// Verify under the device `directory` lists for the author the record names. An unsigned
    /// record never verifies.
    #[must_use]
    pub fn verify(&self, directory: &DeviceDirectory) -> bool {
        directory.verify_authored(
            self.signed_by.as_ref(),
            SignedKind::AlbumDoc,
            &self.signing_bytes(),
            self.signature.as_ref(),
        )
    }

    /// Decode from canonical CBOR, refusing a schema newer than `max_known` and a history that
    /// cannot be.
    ///
    /// # Errors
    ///
    /// [`DocError::SchemaTooNew`], [`DocError::Decode`] or [`DocError::History`].
    pub fn from_canonical_slice(bytes: &[u8], max_known: u16) -> Result<Self, DocError> {
        let (album_doc_schema, mut fields) = signed_doc::split_fields(bytes, max_known)?;
        let album_id = signed_doc::take(&mut fields, "album_id")?;
        let labels = signed_doc::take(&mut fields, "labels")?;
        let name: Lww<String> = signed_doc::take(&mut fields, "name")?;
        let retention_secs = signed_doc::take_opt(&mut fields, "retention_secs")?;
        let (version, replaces) = signed_doc::take_history(&mut fields)?;
        signed_doc::check_history(version, replaces.as_ref(), name.deepest())?;
        let signed_by = signed_doc::take_author(&mut fields)?;
        let signature = signed_doc::take_opt(&mut fields, "signature")?;
        Ok(Self {
            album_doc_schema,
            album_id,
            labels,
            name,
            retention_secs,
            version,
            replaces,
            unknown: fields,
            signed_by,
            signature,
        })
    }

    /// The album's current name, if one was ever written.
    pub fn current_name(&self) -> Option<&str> {
        self.name.get().map(String::as_str)
    }

    /// How long the album keeps a deleted photo by default, in seconds, held to its bounds
    /// whatever the record says.
    #[must_use]
    pub fn default_retention_secs(&self) -> u64 {
        album_retention_secs(self.retention_secs)
    }

    /// Merge another replica of the same album's record: labels by OR-set union, the name by
    /// its register, the retention window by the longer one, unknown keys by a deterministic fold. What the two make of each other is
    /// [`Merged`]: `seen` is the versions verified before,
    /// and a combined record is a new, unsigned version.
    ///
    /// # Errors
    ///
    /// [`DocError::IdMismatch`] when `other` speaks for another album, and [`DocError::History`]
    /// when the combined record would need a version past the last; nothing is merged.
    pub fn merge(&mut self, other: &Self, seen: &SeenVersions) -> Result<Merged, DocError> {
        if other.album_id != self.album_id {
            return Err(DocError::IdMismatch {
                expected: self.album_id,
                found: other.album_id,
            });
        }
        let mut joined = self.clone();
        joined.labels.merge(&other.labels);
        joined.name.merge(&other.name);
        joined.retention_secs = joined.retention_secs.max(other.retention_secs);
        signed_doc::merge_unknown(&mut joined.unknown, &other.unknown);
        let (settled, merged) = signed_doc::settle(self, other, joined, seen)?;
        *self = settled;
        Ok(merged)
    }

    /// Seal the full record under `amk` (the album's current epoch) with a fresh nonce.
    ///
    /// # Errors
    ///
    /// [`DocError::Crypto`] if sealing fails.
    pub fn seal(&self, amk: &Amk, epoch: AmkVersion) -> Result<Vec<u8>, DocError> {
        signed_doc::seal(
            amk,
            epoch,
            DocKind::Album,
            &self.album_id,
            &self.to_canonical_vec(),
        )
    }

    /// Open a record sealed by [`seal`](Self::seal) for `album_id`. The signature is **not**
    /// checked here; the caller verifies against the signer it trusts.
    ///
    /// # Errors
    ///
    /// [`DocError::Crypto`] when `amk` does not open it, [`DocError::IdMismatch`] when it speaks
    /// for another album, and the decode errors of
    /// [`from_canonical_slice`](Self::from_canonical_slice).
    pub fn open_sealed(
        wire: &[u8],
        amk: &Amk,
        album_id: &Uuid,
        max_known: u16,
    ) -> Result<Self, DocError> {
        let plaintext = signed_doc::open(amk, DocKind::Album, album_id, wire)?;
        let doc = Self::from_canonical_slice(&plaintext, max_known)?;
        if doc.album_id != *album_id {
            return Err(DocError::IdMismatch {
                expected: *album_id,
                found: doc.album_id,
            });
        }
        Ok(doc)
    }
}

impl Versioned for AlbumDocV1 {
    fn version(&self) -> u64 {
        self.version
    }

    fn replaces(&self) -> Option<Hash32> {
        self.replaces
    }

    fn hash(&self) -> Hash32 {
        self.version_hash()
    }

    fn place(&mut self, version: u64, replaces: Hash32) {
        self.unsign();
        self.version = version;
        self.replaces = Some(replaces);
    }

    fn same_content(&self, other: &Self) -> bool {
        self.labels == other.labels
            && self.name == other.name
            && self.retention_secs == other.retention_secs
            && self.unknown == other.unknown
    }
}

#[cfg(test)]
mod tests;

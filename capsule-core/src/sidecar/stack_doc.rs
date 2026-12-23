//! `StackDocV1` — a stack's signed, versioned label record (SSoT: [Organization — Labels]).
//!
//! Keyed by `stack_id` and sealed under the AMK of the stack's container album — every member
//! of a stack belongs to that one album, and the record names it so a holder knows which AMK
//! seals it. It carries the stack's labels as an OR-set. Like the sidecar, it is CRDT fields
//! only, its schema is field 0, and unknown keys survive under the signature.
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
use crate::metadata::crdt::OrSet;

/// The current stack-document schema version.
pub const STACK_DOC_SCHEMA_V1: u16 = 1;

/// A stack's signed label record.
#[derive(Debug, Clone, PartialEq)]
pub struct StackDocV1 {
    /// Schema version — integer **field 0**.
    pub stack_doc_schema: u16,
    /// The stack this record speaks for (UUIDv7).
    pub stack_id: Uuid,
    /// The container album every member of the stack belongs to; its AMK seals this record.
    pub album_id: Uuid,
    /// The stack's labels.
    pub labels: OrSet<String>,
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

impl StackDocV1 {
    /// An empty, unsigned record for `stack_id` in `album_id`.
    pub fn new(stack_id: Uuid, album_id: Uuid) -> Self {
        Self {
            stack_doc_schema: STACK_DOC_SCHEMA_V1,
            stack_id,
            album_id,
            labels: OrSet::new(),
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
                Value::Integer(self.stack_doc_schema.into()),
            ),
            ("stack_id".into(), signed_doc::to_value(&self.stack_id)),
            ("album_id".into(), signed_doc::to_value(&self.album_id)),
            ("labels".into(), signed_doc::to_value(&self.labels)),
        ];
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
        match key.sign(SignedKind::StackDoc, &self.signing_bytes()) {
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
            SignedKind::StackDoc,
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
        let (stack_doc_schema, mut fields) = signed_doc::split_fields(bytes, max_known)?;
        let stack_id = signed_doc::take(&mut fields, "stack_id")?;
        let album_id = signed_doc::take(&mut fields, "album_id")?;
        let labels = signed_doc::take(&mut fields, "labels")?;
        let (version, replaces) = signed_doc::take_history(&mut fields)?;
        signed_doc::check_history(version, replaces.as_ref(), 0)?;
        let signed_by = signed_doc::take_author(&mut fields)?;
        let signature = signed_doc::take_opt(&mut fields, "signature")?;
        Ok(Self {
            stack_doc_schema,
            stack_id,
            album_id,
            labels,
            version,
            replaces,
            unknown: fields,
            signed_by,
            signature,
        })
    }

    /// Merge another replica of the same stack's record: labels by OR-set union, unknown keys
    /// by a deterministic fold. What the two make of each other is [`Merged`]: `seen` is the versions verified before,
    /// and a combined record is
    /// a new, unsigned version.
    ///
    /// # Errors
    ///
    /// [`DocError::IdMismatch`] when `other` speaks for another stack, or places the stack in
    /// another album, and [`DocError::History`] when the combined record would need a version
    /// past the last; nothing is merged.
    pub fn merge(&mut self, other: &Self, seen: &SeenVersions) -> Result<Merged, DocError> {
        if other.stack_id != self.stack_id {
            return Err(DocError::IdMismatch {
                expected: self.stack_id,
                found: other.stack_id,
            });
        }
        if other.album_id != self.album_id {
            return Err(DocError::IdMismatch {
                expected: self.album_id,
                found: other.album_id,
            });
        }
        let mut joined = self.clone();
        joined.labels.merge(&other.labels);
        signed_doc::merge_unknown(&mut joined.unknown, &other.unknown);
        let (settled, merged) = signed_doc::settle(self, other, joined, seen)?;
        *self = settled;
        Ok(merged)
    }

    /// Seal the full record under `amk` (its album's current epoch) with a fresh nonce.
    ///
    /// # Errors
    ///
    /// [`DocError::Crypto`] if sealing fails.
    pub fn seal(&self, amk: &Amk, epoch: AmkVersion) -> Result<Vec<u8>, DocError> {
        Ok(signed_doc::seal(
            amk,
            epoch,
            DocKind::Stack,
            &self.stack_id,
            &self.to_canonical_vec(),
        ))
    }

    /// Open a record sealed by [`seal`](Self::seal) for `stack_id`. The signature is **not**
    /// checked here; the caller verifies against the signer it trusts.
    ///
    /// # Errors
    ///
    /// [`DocError::Crypto`] when `amk` does not open it, [`DocError::IdMismatch`] when it speaks
    /// for another stack, and the decode errors of
    /// [`from_canonical_slice`](Self::from_canonical_slice).
    pub fn open_sealed(
        wire: &[u8],
        amk: &Amk,
        stack_id: &Uuid,
        max_known: u16,
    ) -> Result<Self, DocError> {
        let plaintext = signed_doc::open(amk, DocKind::Stack, stack_id, wire)?;
        let doc = Self::from_canonical_slice(&plaintext, max_known)?;
        if doc.stack_id != *stack_id {
            return Err(DocError::IdMismatch {
                expected: *stack_id,
                found: doc.stack_id,
            });
        }
        Ok(doc)
    }
}

impl Versioned for StackDocV1 {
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
        self.labels == other.labels && self.unknown == other.unknown
    }
}

#[cfg(test)]
mod tests;

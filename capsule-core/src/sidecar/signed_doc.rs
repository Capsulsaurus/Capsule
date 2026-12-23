//! What the signed organization documents ([`StackDocV1`](super::StackDocV1) and
//! [`AlbumDocV1`](super::AlbumDocV1)) share with the sidecar (SSoT: [Organization — Labels]):
//! the schema version as integer **field 0**, every other field under a text key, unknown keys
//! preserved verbatim under the signature, and sealing under the album's AMK in the
//! [metadata-blob wire format] with the document's own id as the blob id.
//!
//! Each document kind derives its key under its own label ([`DocKind`]), apart from the others and
//! from an asset's metadata blob, so one never opens as another. Each also decodes only as its own
//! schema and verifies only under its own signature.
//!
//! [Organization — Labels]: https://docs/design/organization/#labels
//! [metadata-blob wire format]: https://docs/design/cryptography/encryption/#metadata-blob-wire-format

use std::collections::{BTreeMap, BTreeSet};

use ciborium::value::Value;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::cbor;
use crate::crypto::CryptoError;
use crate::crypto::encryption::{open_document, seal_document};
use crate::crypto::hash::Hash32;
use crate::crypto::keys::{Amk, AmkVersion, Author, DocKind};

/// Why a signed organization document could not be decoded or opened.
#[derive(Debug, Error)]
pub enum DocError {
    /// The bytes are not a well-formed document.
    #[error("document decode: {0}")]
    Decode(String),
    /// The document's schema is newer than this build knows; it is refused rather than
    /// stripped and re-signed.
    #[error("document schema {found} is newer than max known {max_known}; refusing")]
    SchemaTooNew {
        /// The schema the document declares.
        found: u16,
        /// The newest schema this build implements.
        max_known: u16,
    },
    /// The document speaks for another id than the one it was filed or sealed under.
    #[error("document is for {found}, expected {expected}")]
    IdMismatch {
        /// The id the caller expected.
        expected: Uuid,
        /// The id the document carries.
        found: Uuid,
    },
    /// The document's place in its own history cannot be: it has no version, or names what it
    /// replaces when it is the first, or does not when it is not, or holds a register write
    /// deeper than its version. Or it is at the last version, and no change can follow it.
    #[error("document history: {0}")]
    History(String),
    /// Sealing or opening failed.
    #[error(transparent)]
    Crypto(#[from] CryptoError),
}

pub(crate) fn to_value<T: Serialize>(v: &T) -> Value {
    let mut buf = Vec::new();
    ciborium::ser::into_writer(v, &mut buf).expect("document field serializes");
    ciborium::de::from_reader(buf.as_slice()).expect("document field re-reads")
}

pub(crate) fn from_value<T: for<'de> Deserialize<'de>>(v: Value) -> Result<T, DocError> {
    let mut buf = Vec::new();
    ciborium::ser::into_writer(&v, &mut buf).map_err(|e| DocError::Decode(e.to_string()))?;
    ciborium::de::from_reader(buf.as_slice()).map_err(|e| DocError::Decode(e.to_string()))
}

/// Split a document into its field-0 schema and its text-keyed fields, refusing a schema newer
/// than `max_known` before anything else is parsed.
pub(crate) fn split_fields(
    bytes: &[u8],
    max_known: u16,
) -> Result<(u16, BTreeMap<String, Value>), DocError> {
    let value: Value = ciborium::de::from_reader(bytes)
        .map_err(|e| DocError::Decode(format!("cbor decode: {e}")))?;
    let Value::Map(entries) = value else {
        return Err(DocError::Decode("document must be a CBOR map".into()));
    };
    let mut schema: Option<u16> = None;
    let mut text = BTreeMap::new();
    for (k, v) in entries {
        match k {
            Value::Integer(i) if i128::from(i) == 0 => schema = Some(from_value(v)?),
            Value::Text(key) => {
                text.insert(key, v);
            }
            _ => return Err(DocError::Decode("unexpected document map key".into())),
        }
    }
    let schema = schema.ok_or_else(|| DocError::Decode("missing schema (field 0)".into()))?;
    if schema > max_known {
        return Err(DocError::SchemaTooNew {
            found: schema,
            max_known,
        });
    }
    Ok((schema, text))
}

/// Remove and decode a required field.
pub(crate) fn take<T: for<'de> Deserialize<'de>>(
    fields: &mut BTreeMap<String, Value>,
    key: &str,
) -> Result<T, DocError> {
    from_value(
        fields
            .remove(key)
            .ok_or_else(|| DocError::Decode(format!("missing field: {key}")))?,
    )
}

/// The text keys that name an object's author, under its signature.
pub(crate) const SIGNED_BY_USER: &str = "signed_by_user";
/// See [`SIGNED_BY_USER`].
pub(crate) const SIGNED_BY_DEVICE: &str = "signed_by_device";

/// Add the entries that name `author`, if there is one.
pub(crate) fn push_author(entries: &mut Vec<(Value, Value)>, author: Option<&Author>) {
    if let Some(author) = author {
        entries.push((SIGNED_BY_USER.into(), to_value(&author.user_id)));
        entries.push((SIGNED_BY_DEVICE.into(), to_value(&author.device_id)));
    }
}

/// Remove and decode the author: both keys, or neither.
pub(crate) fn take_author(
    fields: &mut BTreeMap<String, Value>,
) -> Result<Option<Author>, DocError> {
    match (
        take_opt(fields, SIGNED_BY_USER)?,
        take_opt(fields, SIGNED_BY_DEVICE)?,
    ) {
        (Some(user_id), Some(device_id)) => Ok(Some(Author { user_id, device_id })),
        (None, None) => Ok(None),
        _ => Err(DocError::Decode(
            "an author is a user and a device; one is missing".into(),
        )),
    }
}

/// The version number of a document, from 1.
pub(crate) const VERSION_KEY: &str = "version";
/// The hash of the version a document replaces, absent on the first.
pub(crate) const REPLACES_KEY: &str = "replaces";

/// Add the entries that place a document in its history.
pub(crate) fn push_history(
    entries: &mut Vec<(Value, Value)>,
    version: u64,
    replaces: Option<&Hash32>,
) {
    entries.push((VERSION_KEY.into(), to_value(&version)));
    if let Some(replaces) = replaces {
        entries.push((REPLACES_KEY.into(), to_value(replaces)));
    }
}

/// Remove and decode a document's place in its history.
pub(crate) fn take_history(
    fields: &mut BTreeMap<String, Value>,
) -> Result<(u64, Option<Hash32>), DocError> {
    Ok((take(fields, VERSION_KEY)?, take_opt(fields, REPLACES_KEY)?))
}

/// Refuse a history that cannot be: see [`DocError::History`]. `deepest` is the depth of the
/// deepest register write the document holds.
pub(crate) fn check_history(
    version: u64,
    replaces: Option<&Hash32>,
    deepest: u64,
) -> Result<(), DocError> {
    let refused = if version == 0 {
        "a version is counted from 1".to_owned()
    } else if (version == 1) != replaces.is_none() {
        format!("version {version} must name what it replaces, and the first nothing")
    } else if deepest > version {
        format!("version {version} holds a write of version {deepest}")
    } else {
        return Ok(());
    };
    Err(DocError::History(refused))
}

/// The version after `version`. A version is its signer's word, so it can be the highest there is.
///
/// # Errors
///
/// [`DocError::History`] when nothing can follow it.
pub(crate) fn next_version(version: u64) -> Result<u64, DocError> {
    version.checked_add(1).ok_or_else(|| {
        tracing::warn!(
            version,
            "a change to a document at the last version was refused"
        );
        DocError::History(format!("no version can follow {version}"))
    })
}

/// The versions of one document a reader has verified, by hash. With it a reader tells an older
/// version it already took from one another device made at the same time: neither says anything
/// false, and only the first is refused.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeenVersions(BTreeSet<Hash32>);

impl SeenVersions {
    /// Remember a verified version. Returns whether it is new.
    pub fn insert(&mut self, version: Hash32) -> bool {
        self.0.insert(version)
    }

    /// Whether the version was verified before.
    #[must_use]
    pub fn contains(&self, version: &Hash32) -> bool {
        self.0.contains(version)
    }
}

/// What merging another version of a document into the held one did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Merged {
    /// The other version holds nothing the held one does not. The held one stands.
    Unchanged,
    /// The other version is one the held one already grew from, handed over again. It is refused
    /// unread, so nothing in it can undo what replaced it. The held one stands.
    Stale,
    /// The other version holds everything the held one does. It is held now, with its signature.
    Adopted,
    /// Each held something the other had not seen. The result is a new version on the newer of
    /// the two, unsigned until the device that holds it signs it.
    Combined,
}

/// A signed document with a history of versions.
pub(crate) trait Versioned: Clone {
    /// The version number.
    fn version(&self) -> u64;
    /// The hash of the version it replaces, `None` for the first.
    fn replaces(&self) -> Option<Hash32>;
    /// The hash of the version, over its whole encoding.
    fn hash(&self) -> Hash32;
    /// Make this the unsigned version `version`, replacing the one `replaces` hashes to.
    fn place(&mut self, version: u64, replaces: Hash32);
    /// Whether the two say the same, whoever signed them and whatever their versions.
    fn same_content(&self, other: &Self) -> bool;
}

/// What a device that held `held` holds once it has seen `other`, given `joined`, the merge of
/// what the two say, and `seen`, the versions it verified before.
///
/// # Errors
///
/// As [`next_version`], when the two have to be combined.
pub(crate) fn settle<D: Versioned>(
    held: &D,
    other: &D,
    joined: D,
    seen: &SeenVersions,
) -> Result<(D, Merged), DocError> {
    let incoming = other.hash();
    if incoming != held.hash() && (held.replaces() == Some(incoming) || seen.contains(&incoming)) {
        tracing::warn!(
            held = held.version(),
            incoming = other.version(),
            "a document older than the newest verified one was refused"
        );
        return Ok((held.clone(), Merged::Stale));
    }
    let rank = |doc: &D| (doc.version(), doc.hash());
    let newer = if rank(other) > rank(held) {
        other
    } else {
        held
    };
    Ok(
        match (joined.same_content(held), joined.same_content(other)) {
            (true, true) if rank(other) > rank(held) => (other.clone(), Merged::Adopted),
            (true, _) => (held.clone(), Merged::Unchanged),
            (false, true) if other.version() >= held.version() => (other.clone(), Merged::Adopted),
            _ => {
                let mut joined = joined;
                joined.place(next_version(newer.version())?, newer.hash());
                (joined, Merged::Combined)
            }
        },
    )
}

/// Remove and decode an optional field (absent or `null` is `None`).
pub(crate) fn take_opt<T: for<'de> Deserialize<'de>>(
    fields: &mut BTreeMap<String, Value>,
    key: &str,
) -> Result<Option<T>, DocError> {
    match fields.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => from_value(v).map(Some),
    }
}

/// Canonical encoding of a document's ordered entries.
pub(crate) fn encode(entries: Vec<(Value, Value)>) -> Vec<u8> {
    cbor::value_to_canonical_vec(&Value::Map(entries))
}

/// Fold `other`'s preserved unknown keys into `local`. Keys only one side holds are kept; where
/// both hold a key with different values, the value with the greater canonical encoding wins,
/// so the fold is commutative, associative and idempotent like the CRDT fields beside it.
pub(crate) fn merge_unknown(local: &mut BTreeMap<String, Value>, other: &BTreeMap<String, Value>) {
    for (key, theirs) in other {
        match local.get(key) {
            None => {
                local.insert(key.clone(), theirs.clone());
            }
            Some(ours) => {
                if cbor::value_to_canonical_vec(theirs) > cbor::value_to_canonical_vec(ours) {
                    local.insert(key.clone(), theirs.clone());
                }
            }
        }
    }
}

/// Seal `plaintext` under `amk`, the key of `epoch`, with a fresh nonce, as a document of `kind` with this `id`.
pub(crate) fn seal(
    amk: &Amk,
    epoch: AmkVersion,
    kind: DocKind,
    id: &Uuid,
    plaintext: &[u8],
) -> Result<Vec<u8>, DocError> {
    Ok(seal_document(amk, epoch, kind, id, plaintext)?)
}

/// Open a document sealed by [`seal`].
pub(crate) fn open(amk: &Amk, kind: DocKind, id: &Uuid, wire: &[u8]) -> Result<Vec<u8>, DocError> {
    Ok(open_document(amk, kind, id, wire)?)
}

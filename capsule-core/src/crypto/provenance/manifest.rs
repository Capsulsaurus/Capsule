//! The signed asset manifest and derivative manifest (SSoT: [Cryptography — Provenance]).
//!
//! A manifest carries **two** hybrid signatures over the same canonical core bytes:
//! `device_sig` (provenance — which device produced it) and `write_sig` (authorization —
//! the album's per-epoch write-tier key). Both must verify at [`verify_asset`]. The core
//! excludes the signatures, so signing bytes are unambiguous and downgrade-resistant
//! (both sigs cover `crypto_suite_id`, `protocol_version`, and `prior_provenance_hash`).
//!
//! [`verify_asset`]: crate::crypto::verify_asset::verify_asset
//! [Cryptography — Provenance]: https://docs/design/cryptography/provenance/

use std::collections::BTreeMap;

use ciborium::value::Value;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::action::{Action, DerivativeRole};
use super::checkpoint::Checkpoint;
use super::newer::NewerVersion;
use super::record::{RecordDecodeError, text_at};
use crate::cbor;
use crate::cbor::OpenMap;
use crate::crypto::CryptoError;
use crate::crypto::encryption::{BlobKind, DescribedBlob, NO_EPOCH, StreamId};
use crate::crypto::hash::Hash32;
use crate::crypto::keys::{AmkVersion, HybridSignature, Signer};
use crate::crypto::primitives::ProtocolDate;
use crate::crypto::signed_kind::SignedKind;

/// Current asset-manifest schema string.
pub const ASSET_MANIFEST_VERSION: &str = "asset-manifest/v1";
/// The number [`ASSET_MANIFEST_VERSION`] ends in.
pub const ASSET_MANIFEST_SCHEMA: u16 = 1;
/// Current derivative-manifest schema string.
pub const DERIVATIVE_MANIFEST_VERSION: &str = "derivative-manifest/v1";
/// The number [`DERIVATIVE_MANIFEST_VERSION`] ends in.
pub const DERIVATIVE_MANIFEST_SCHEMA: u16 = 1;

/// What a manifest's signed `version` is to this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestSchema {
    /// The schema this build implements.
    Current,
    /// A manifest of the same kind and a later schema. It is held: kept verbatim and never applied, because
    /// its fields may mean what this build cannot know, until the user updates.
    Newer {
        /// The schema number it declares.
        found: u64,
    },
    /// An older schema, or not a version of this kind of manifest at all. Refused.
    Unsupported,
}

impl ManifestSchema {
    /// Classify the signed `version` string of an asset manifest.
    pub fn of(version: &str) -> Self {
        Self::classify(version, "asset-manifest/v", ASSET_MANIFEST_SCHEMA)
    }

    /// Classify the signed `version` string of a derivative manifest.
    pub fn of_derivative(version: &str) -> Self {
        Self::classify(version, "derivative-manifest/v", DERIVATIVE_MANIFEST_SCHEMA)
    }

    fn classify(version: &str, prefix: &str, current: u16) -> Self {
        // Only the canonical spelling of a number counts, so one schema has one name.
        match version
            .strip_prefix(prefix)
            .and_then(|n| n.parse::<u64>().ok().filter(|v| v.to_string() == n))
        {
            Some(found) if found == u64::from(current) => Self::Current,
            Some(found) if found > u64::from(current) => Self::Newer { found },
            _ => Self::Unsupported,
        }
    }
}

/// How a reader obtains the asset's file key (closed enum; SSoT:
/// [Cryptography — Provenance](https://docs/design/cryptography/provenance/)).
///
/// Wire-presence rule: `Derived` is the default and encodes as an **absent** map key in
/// canonical CBOR (`skip_serializing_if`), so manifests signed before this field existed
/// re-verify byte-identically. Emitting `key_mode: "derived"` explicitly would change the
/// signed bytes and break verification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeyMode {
    /// The file key is recomputed from the AMK (`asset-file/v1`); nothing is stored.
    #[default]
    Derived,
    /// The file key was fixed when the bytes were sealed, by a guest (an adopted web-upload
    /// drop) or for another album (a photo that is in several), and is carried in
    /// `wrapped_file_key`, sealed under the AMK (`asset-keywrap/v1`).
    Wrapped,
}

impl KeyMode {
    /// Serde helper: the default (`derived`) is wire-absent.
    pub fn is_derived(&self) -> bool {
        matches!(self, Self::Derived)
    }
}

/// An externally-chosen file key sealed under the AMK: `wrap_nonce || AES-256-GCM(K) || tag`
/// (the `asset-keywrap/v1` derivation — see
/// [Encryption — Asset Key Derivation](https://docs/design/cryptography/encryption/)).
/// Length is fixed by `crypto_suite_id`; the bytes are ciphertext, opaque to the server.
///
/// Serializes as a CBOR **byte string** (major type 2), like [`Hash32`] — never as an
/// array of integers — so canonical encodings are byte-identical across implementations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedFileKey(pub Vec<u8>);

impl Serialize for WrappedFileKey {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(&self.0)
    }
}

impl<'de> Deserialize<'de> for WrappedFileKey {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = WrappedFileKey;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an AMK-wrapped file key as a byte string")
            }
            fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<WrappedFileKey, E> {
                Ok(WrappedFileKey(v.to_vec()))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<WrappedFileKey, A::Error> {
                // Tolerate decoders that surface a byte string as a sequence.
                let mut out = Vec::new();
                while let Some(b) = seq.next_element()? {
                    out.push(b);
                }
                Ok(WrappedFileKey(out))
            }
        }
        d.deserialize_bytes(V)
    }
}

/// The signed core of an asset manifest — every field the two signatures cover.
///
/// **Unknown keys survive under the signature** ([Versioning — invariant 2]). A key this build
/// does not know is kept verbatim in [`Self::unknown`], re-emitted by the canonical encoder
/// beside the known fields, and therefore covered by both signatures: a newer writer's manifest
/// that only adds a field verifies here, and stripping that field fails verification. The
/// decoder is hand-written for that reason (see the `Deserialize` impl below): `serde(flatten)`
/// buffers unknown values through serde's private content type, which cannot hold a CBOR tag
/// or an integer wider than 64 bits, so a future field carrying either would make the whole
/// manifest undecodable instead of preserved.
///
/// [Versioning — invariant 2]: https://docs/design/versioning/#system-invariants
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ManifestCore {
    /// Schema version string (`asset-manifest/v1`).
    pub version: String,
    /// The primitive bundle this manifest was produced under.
    pub crypto_suite_id: u16,
    /// Date-based wire protocol version; matches the album pin.
    pub protocol_version: String,
    /// The asset's file id.
    pub file_id: Uuid,
    /// The album the asset belongs to.
    pub album_id: Uuid,
    /// The epoch whose write-tier key signed this manifest, and whose AMK seals the metadata blob
    /// it binds. [`ManifestCore::file_key_epoch`] is the one the original's key comes from.
    pub amk_version: AmkVersion,
    /// Content-address digest over the ciphertext.
    pub ciphertext_hash: Hash32,
    /// Total plaintext byte length.
    pub plaintext_size: u64,
    /// Plaintext bytes per STREAM chunk.
    pub chunk_size: u32,
    /// STREAM nonce prefix (random per file).
    pub nonce_prefix: [u8; 7],
    /// The commitment to the file key in the header of the original's blob.
    pub key_commitment: Hash32,
    /// The root over the original's ciphertext chunks
    /// ([`ChunkRoot`](crate::crypto::encryption::ChunkRoot)). [`Self::plaintext_size`] fixes how
    /// many there are.
    pub chunk_root: Hash32,
    /// How the file key is obtained: `derived` (default; wire-absent) or `wrapped` (an
    /// adopted web-upload drop). Closed enum — see [`KeyMode`] for the wire-presence rule.
    #[serde(default, skip_serializing_if = "KeyMode::is_derived")]
    pub key_mode: KeyMode,
    /// The AMK-sealed file key; present iff `key_mode = wrapped`, wire-absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrapped_file_key: Option<WrappedFileKey>,
    /// The epoch whose AMK gives the file key, when that is an earlier one than
    /// [`Self::amk_version`]: the album moved on after the original was sealed, and this action
    /// keeps the bytes. Wire-absent while the two are the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_epoch: Option<AmkVersion>,
    /// The epoch the header of the original's blob names, when the original was sealed for
    /// another album and this one holds an entry of it: the epoch of that other album's key,
    /// which opens nothing here. Only a wrapped key goes with it. Wire-absent for every other
    /// asset, an adopted web-upload drop included, whose header names no epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_epoch: Option<AmkVersion>,
    /// Content address of the asset's encrypted metadata blob. Present on
    /// `create | replace | metadata-update`; wire-absent (key omitted, never null) on
    /// `delete | derivative-* | trash-restore`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_blob_hash: Option<Hash32>,
    /// The commitment to the metadata blob's key in its header. Present and absent with
    /// [`Self::metadata_blob_hash`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_key_commitment: Option<Hash32>,
    /// The account whose device signed **this record**.
    ///
    /// Per-record, not per-asset: a `delete` written by a second device — or by a member of a
    /// shared album — names that writer, not the account that created the asset. The asset's
    /// original creator is recoverable from the `create` record at the head of the append-only
    /// provenance chain, which is where it belongs.
    ///
    /// The pairing with [`Self::created_by_device`] is load-bearing rather than descriptive:
    /// [`verify_asset`](crate::crypto::verify_asset::verify_asset) resolves the device *inside
    /// this account's* published directory (step 6) and verifies [`AssetManifest::device_sig`]
    /// under that entry's key (step 8), so a record naming anyone but its own signer cannot
    /// verify. Album write authority is decided separately, by `write_sig` at step 10.
    pub created_by_user: Uuid,
    /// The device that signed **this record**, resolved in [`Self::created_by_user`]'s directory.
    ///
    /// Per-record for the same reason and with the same consequence: it must be the device whose
    /// DSK produced [`AssetManifest::device_sig`], or step 8 of
    /// [`verify_asset`](crate::crypto::verify_asset::verify_asset) rejects the manifest. The
    /// server mirrors the resolvable half key-free as invariant 7 — the device must be in the
    /// *calling* account's published directory, unrevoked, in the version in force at receipt.
    pub created_by_device: Uuid,
    /// Producing client version string.
    pub client_version: String,
    /// Self-asserted capture/write time (RFC3339). Audit-only; never load-bearing.
    pub timestamp: String,
    /// The lifecycle action.
    pub action: Action,
    /// SHA-256 of the previous manifest in this asset's chain; null iff `action = create`.
    pub prior_provenance_hash: Option<Hash32>,
    /// Server-visible retention deadline (RFC3339); set only for `action = delete`.
    pub retention_until: Option<String>,
    /// Set when this `delete` is the asset's departure: its photo was moved to another album. The
    /// value is the [`link`](crate::sidecar::link) to the photo's entry there, which that entry
    /// seals too. It says where only to who holds both. It is a delete in every other way, so a
    /// build that does not know the key handles it as one. Wire-absent on any other delete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub departed: Option<Uuid>,
    /// The album this asset's album was **forked from**, when it is a fork.
    ///
    /// The normative link between an upgraded album and its predecessor — never the MLS group
    /// name, which is an internal detail. A device that joins the fork reads this and can walk
    /// back to the album the asset came from; without it, a fork looks like an unrelated album
    /// full of assets that appeared from nowhere.
    ///
    /// **Wire-absent when there is none**, never present-`null`. This is inside the signed core,
    /// so a present-`null` would change [`signing_bytes`](Self::signing_bytes) and silently break
    /// re-verification of every manifest written before the field existed — the same trap
    /// `dek_public` avoids, and the reason
    /// `an_absent_lineage_is_wire_absent_and_does_not_move_the_signature` exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upgraded_from: Option<crate::crypto::upgrade::UpgradeLineage>,
    /// The records this one stands for, on a `metadata-update` of the asset's owner that releases
    /// them ([`Checkpoint`]). Wire-absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Checkpoint>,
    /// Keys a newer writer added that this build does not know, preserved verbatim and signed
    /// over. Empty (and so wire-absent) on everything this build writes.
    ///
    /// A key here must never collide with a known field name: the decoder only ever places the
    /// keys it did not recognise here, and a caller building a core by hand must do the same.
    #[serde(flatten)]
    pub unknown: BTreeMap<String, Value>,
}

/// How long a `delete` asks for: from `timestamp` to `retention_until`, both RFC 3339, and zero when
/// the second is the earlier. Only the length means anything outside the device that signed the
/// two, because its clock may be wrong and the length is not.
///
/// # Errors
///
/// [`jiff::Error`] for either one that is not an instant.
pub fn retention_window(
    timestamp: &str,
    retention_until: &str,
) -> Result<jiff::SignedDuration, jiff::Error> {
    let until: jiff::Timestamp = retention_until.parse()?;
    let asked = until.duration_since(timestamp.parse()?);
    Ok(asked.max(jiff::SignedDuration::ZERO))
}

impl ManifestCore {
    /// The window this record asks to stay recoverable for ([`retention_window`]), or `None` when
    /// it asks for none that can be read, which never closes.
    #[must_use]
    pub fn retention_window(&self) -> Option<jiff::SignedDuration> {
        let until = self.retention_until.as_deref()?;
        retention_window(&self.timestamp, until)
            .inspect_err(|error| {
                tracing::warn!(asset_id = %self.file_id, retention_until = %until, %error, "a delete's retention window cannot be read; it never closes");
            })
            .ok()
    }
}

// `Value` holds floats, so it is only `PartialEq`. Every known field is `Eq`; the one exception
// is a core whose unknown map holds a NaN, which compares unequal to itself. Equality is never
// how a manifest is trusted (signatures over the canonical bytes are), so `Eq` stays.
impl Eq for ManifestCore {}

impl<'de> Deserialize<'de> for ManifestCore {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut m = cbor::OpenMap::deserialize("asset manifest core", d)?;
        // Struct-literal fields evaluate in order, so `version` is decoded first.
        Ok(Self {
            version: m.take("version")?,
            crypto_suite_id: m.take("crypto_suite_id")?,
            protocol_version: m.take("protocol_version")?,
            file_id: m.take("file_id")?,
            album_id: m.take("album_id")?,
            amk_version: m.take("amk_version")?,
            ciphertext_hash: m.take("ciphertext_hash")?,
            plaintext_size: m.take("plaintext_size")?,
            chunk_size: m.take("chunk_size")?,
            nonce_prefix: m.take("nonce_prefix")?,
            key_commitment: m.take("key_commitment")?,
            chunk_root: m.take("chunk_root")?,
            key_mode: m.take_opt("key_mode")?.unwrap_or_default(),
            wrapped_file_key: m.take_opt("wrapped_file_key")?,
            key_epoch: m.take_opt("key_epoch")?,
            sealed_epoch: m.take_opt("sealed_epoch")?,
            metadata_blob_hash: m.take_opt("metadata_blob_hash")?,
            metadata_key_commitment: m.take_opt("metadata_key_commitment")?,
            created_by_user: m.take("created_by_user")?,
            created_by_device: m.take("created_by_device")?,
            client_version: m.take("client_version")?,
            timestamp: m.take("timestamp")?,
            action: m.take("action")?,
            prior_provenance_hash: m.take_opt("prior_provenance_hash")?,
            retention_until: m.take_opt("retention_until")?,
            departed: m.take_opt("departed")?,
            upgraded_from: m.take_opt("upgraded_from")?,
            checkpoint: m.take_opt("checkpoint")?,
            unknown: m.into_unknown(),
        })
    }
}

/// A signed asset manifest: a [`ManifestCore`] plus its two hybrid signatures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetManifest {
    /// The signed core.
    pub core: ManifestCore,
    /// Hybrid signature by the uploading device's DSK (provenance).
    pub device_sig: HybridSignature,
    /// Hybrid signature under the epoch write-tier key (authorization).
    pub write_sig: HybridSignature,
}

impl ManifestCore {
    /// The epoch whose AMK derives the file key, or unwraps it.
    #[must_use]
    pub fn file_key_epoch(&self) -> AmkVersion {
        self.key_epoch.unwrap_or(self.amk_version)
    }

    /// Whether this manifest obtains the file key the way the manifest it follows allows.
    ///
    /// An action that keeps the bytes keeps their key too: the epoch it comes from, whatever epoch
    /// signs the action, and a wrapped key unchanged. So the head alone still opens the asset. Only
    /// a `create` introduces a wrapped key, and an action that replaces the bytes derives
    /// its own ([`structural_ok`](AssetManifest::structural_ok)).
    pub fn keeps_file_key_of(&self, prior: &Self) -> bool {
        self.keeps_file_key(prior.wrapped_key_binding().as_ref())
            && (self.action == Action::Replace
                || (self.file_key_epoch() == prior.file_key_epoch()
                    && self.sealed_epoch == prior.sealed_epoch))
    }

    /// [`keeps_file_key_of`](Self::keeps_file_key_of) for a reader that kept only the
    /// [`wrapped_key_binding`](Self::wrapped_key_binding) of the manifest this one follows. It cannot
    /// tell a derived key's epoch from another: a wrong one gives a key the blob's header refuses.
    pub fn keeps_file_key(&self, prior: Option<&Hash32>) -> bool {
        if self.action == Action::Replace {
            return self.key_mode == KeyMode::Derived;
        }
        self.wrapped_key_binding().as_ref() == prior
    }

    /// One hash over the wrapped file key and the bytes it opens, or `None` for a derived key: all
    /// that a manifest after this one has to repeat. A client that keeps no records stores it, so
    /// what it covers never changes.
    #[must_use]
    pub fn wrapped_key_binding(&self) -> Option<Hash32> {
        if self.key_mode == KeyMode::Derived && self.wrapped_file_key.is_none() {
            return None;
        }
        let bound = (
            self.key_mode,
            &self.wrapped_file_key,
            self.ciphertext_hash,
            self.nonce_prefix,
            self.file_key_epoch(),
        );
        let bytes = crate::cbor::to_canonical_vec(&bound).expect("manifest fields encode");
        Some(crate::crypto::hash::hash_bytes(&bytes))
    }

    /// Which sealing of the original the manifest names. A wrapped key comes from no key of this
    /// album, whatever epoch unwraps it: the header names no epoch, or the one of the album the
    /// original was sealed for.
    pub fn stream_id(&self) -> StreamId {
        StreamId {
            key_epoch: match self.key_mode {
                KeyMode::Derived => self.file_key_epoch().0,
                KeyMode::Wrapped => self.sealed_epoch.map_or(NO_EPOCH, |epoch| epoch.0),
            },
            nonce_prefix: self.nonce_prefix,
        }
    }

    /// What the header of the original's blob must hold.
    pub fn described_original(&self) -> DescribedBlob {
        let StreamId {
            key_epoch,
            nonce_prefix,
        } = self.stream_id();
        DescribedBlob {
            kind: BlobKind::Stream,
            suite: self.crypto_suite_id,
            key_epoch,
            nonce_prefix: Some(nonce_prefix),
            commitment: self.key_commitment,
        }
    }

    /// What the header of the metadata blob must hold, for an action that binds one.
    pub fn described_metadata(&self) -> Option<DescribedBlob> {
        Some(DescribedBlob {
            kind: BlobKind::SingleShot,
            suite: self.crypto_suite_id,
            key_epoch: self.amk_version.0,
            nonce_prefix: None,
            commitment: self.metadata_key_commitment?,
        })
    }

    /// The canonical bytes both signatures cover.
    pub fn signing_bytes(&self) -> Vec<u8> {
        cbor::to_canonical_vec(self).expect("manifest core serializes")
    }

    /// Sign this core with the device DSK and the epoch write-tier key. Fallible because the
    /// device signer may be hardware-backed (the write-tier key is always software).
    pub fn sign(
        self,
        device: &dyn Signer,
        write_tier: &dyn Signer,
    ) -> Result<AssetManifest, CryptoError> {
        let bytes = self.signing_bytes();
        let device_sig = device.sign(SignedKind::AssetManifest, &bytes)?;
        let write_sig = write_tier.sign(SignedKind::AssetManifest, &bytes)?;
        Ok(AssetManifest {
            core: self,
            device_sig,
            write_sig,
        })
    }
}

impl AssetManifest {
    /// SHA-256 over the bytes both signatures cover: what an epoch admits a create by. Signing the
    /// same statement twice gives the same hash.
    #[must_use]
    pub fn statement_hash(&self) -> Hash32 {
        crate::crypto::hash::hash_bytes(&self.signing_bytes())
    }

    /// The canonical bytes both signatures cover.
    pub fn signing_bytes(&self) -> Vec<u8> {
        self.core.signing_bytes()
    }

    /// Structural well-formedness independent of any key:
    /// - `prior_provenance_hash` is null **iff** the action is `create`;
    /// - `retention_until` and `departed` are set only for `delete`;
    /// - `wrapped_file_key` is present **iff** `key_mode = wrapped`, which a `replace` never is:
    ///   its bytes are the client's own, under a derived key;
    /// - `sealed_epoch` is set only with a wrapped key;
    /// - `key_epoch` is set only for an action that keeps an earlier file, and is below `amk_version`;
    /// - `metadata_blob_hash` is present **iff** the action binds a metadata blob
    ///   ([`Action::binds_metadata_blob`] — `create | replace | metadata-update`), and
    ///   `metadata_key_commitment` with it;
    /// - `checkpoint` is set only for a `metadata-update`, and ends at the record it follows.
    ///
    /// The first two are mirrored by the server envelope; the wrapped-key rule is the
    /// signature-visible presence rule for an adopted web-upload drop, enforced here at
    /// `verify_asset`. The `metadata_blob_hash` presence-by-action rule is enforced
    /// because the `Workspace` populates the field per the [sealing order], so `verify_asset`
    /// can require its presence exactly on the
    /// metadata-bearing actions and its absence on the other four. The server mirrors the
    /// *value* half key-free at [invariant 25]
    /// ([`check_metadata_blob_envelope`](crate::validation::check_metadata_blob_envelope)).
    ///
    /// [sealing order]: https://docs/design/metadata/#provenance-binding-and-sealing-order
    /// [invariant 25]: https://docs/design/threat-model/validation/#server-side-validation-invariants
    pub fn structural_ok(&self) -> bool {
        let core = &self.core;
        let prior_rule = core.prior_provenance_hash.is_none() == core.action.is_create();
        let retention_rule = (core.retention_until.is_none() && core.departed.is_none())
            || core.action == Action::Delete;
        let wrapped_rule = core.wrapped_file_key.is_some() == (core.key_mode == KeyMode::Wrapped)
            && !(core.action == Action::Replace && core.key_mode == KeyMode::Wrapped);
        let key_epoch_rule = core.key_epoch.is_none_or(|epoch| {
            epoch < core.amk_version && !core.action.is_create() && core.action != Action::Replace
        });
        let binds = core.action.binds_metadata_blob();
        let blob_hash_rule = core.metadata_blob_hash.is_some() == binds
            && core.metadata_key_commitment.is_some() == binds;
        let checkpoint_rule = core.checkpoint.as_ref().is_none_or(|checkpoint| {
            core.action == Action::MetadataUpdate
                && checkpoint.well_formed(core.prior_provenance_hash)
        });
        let sealed_epoch_rule = core.sealed_epoch.is_none() || core.key_mode == KeyMode::Wrapped;
        prior_rule
            && retention_rule
            && wrapped_rule
            && key_epoch_rule
            && sealed_epoch_rule
            && blob_hash_rule
            && checkpoint_rule
    }
}

/// Which kind of code made a derivative. Closed, like every signed enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GeneratorFamily {
    /// A still image: decode, resize, encode.
    Still,
    /// A video transcode.
    Video,
    /// A model's embedding.
    Embedding,
}

/// What made a derivative, so that a later build can tell its work from an earlier one's
/// (design/core/media/derivative-versions.md).
///
/// Two are compared only for one role and format. It holds these three keys and no other: a reader
/// refuses a fourth, so what is added later goes beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Generator {
    /// The kind of code.
    pub family: GeneratorFamily,
    /// Counts the changes to that code that affect its output, from 1.
    pub version: u16,
    /// The number of a row of settings, from 1. It says nothing to a build that does not list it.
    pub params: u16,
}

/// The signed core of a derivative manifest (thumbnail / preview / embedding).
///
/// The key `cuts` is reserved for the signed lengths at which a partly fetched preview may be shown.
/// Nothing writes it, and a reader keeps it unread among [`unknown`](Self::unknown).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DerivativeCore {
    /// Schema version string (`derivative-manifest/v1`).
    pub version: String,
    /// Primitive bundle.
    pub crypto_suite_id: u16,
    /// Date-based wire protocol version; matches the album pin. Wire-absent only on
    /// pre-binding fixtures; REQUIRED on every real write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
    /// The AMK epoch whose write-tier key produced `write_sig` — the verifier needs it to
    /// select the verification key. Wire-absent only on pre-binding fixtures; REQUIRED on
    /// every real write (a derivative without it cannot be authorization-verified).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amk_version: Option<AmkVersion>,
    /// The asset this derivative is generated from.
    pub source_asset_id: Uuid,
    /// Which kind of derivative.
    pub role: DerivativeRole,
    /// MIME/format string, e.g. `image/avif` or `embedding/ocelia-dev/semantic-search`.
    ///
    /// **A `String`, and deliberately so, even though the still formats are a closed set.**
    /// Two reasons, and both are about keeping a *policy* rejection from becoming a *parse*
    /// failure:
    ///
    /// - the same field carries the embedding-role grammar `embedding/{model_id}/{task}`
    ///   (`crate::ml`), which no still-format enum can model, so a single typed field would
    ///   have to be an enum over both grammars;
    /// - a `#[serde(try_from = "String")]` newtype would make an *older* manifest naming a
    ///   future codec fail at deserialisation — before its signature is examined at all —
    ///   turning "this receiver does not recognise that format" into "this manifest is
    ///   unreadable".
    ///
    /// The closed set is enforced at the two boundaries instead: production, because
    /// `media::generate_still_derivatives` only ever writes
    /// [`DerivativeFormat::mime`](crate::derivative_format::DerivativeFormat::mime); and
    /// verification, via
    /// [`verify_derivative_format`](crate::derivative_format::verify_derivative_format), which rejects a
    /// still-role manifest whose value is outside the set and leaves the embedding-role grammar
    /// alone.
    ///
    /// Both live in [`crate::derivative_format`], which is **unconditional** — deliberately not
    /// behind the `media` feature. `capsule-server` and `capsule-wasm` build
    /// `default-features = false`, and they are exactly the crates that receive a manifest they
    /// did not author, so a check they could not link would be a closed set only its producer
    /// could evaluate. SSoT: [Thumbnails](https://docs/design/thumbnails/).
    pub format: String,
    /// Content-address digest over the derivative ciphertext.
    pub ciphertext_hash: Hash32,
    /// The STREAM nonce prefix the derivative ciphertext was produced under; folded into the
    /// file-key salt, so it also selects the key.
    ///
    /// **Required, not `Option`.** Derivative bytes are encrypted client-side exactly like the
    /// original ([Encryption](https://docs/design/cryptography/encryption/)), so a receiver that
    /// cannot recover this cannot decrypt the blob at all — an absent prefix would be an
    /// unopenable derivative rather than a tolerable gap. It is safe to make it required
    /// because no real `derivative-manifest/v1` has ever been written to any store: derivatives
    /// were unconditionally `DeferredNoCodec` until the decoder landed, and `crate::ml`
    /// constructs no derivative manifest. There is nothing to stay compatible with, so the
    /// schema string does not move.
    pub nonce_prefix: [u8; 7],
    /// Plaintext bytes of the derivative, which fix how many chunks its blob has.
    pub plaintext_size: u64,
    /// The commitment to the file key in the blob's header.
    pub key_commitment: Hash32,
    /// The root over the blob's ciphertext chunks.
    pub chunk_root: Hash32,
    /// Device that generated the derivative.
    pub generated_by_device: Uuid,
    /// Generating client version.
    pub generated_by_client: String,
    /// Model id (embeddings only).
    pub model_id: Option<String>,
    /// Model version (embeddings only).
    pub model_version: Option<String>,
    /// The code and settings that made the derivative. Wire-absent on a manifest older than the
    /// field, which reads as outdated, and on the local `original` marker, which nothing generated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generator: Option<Generator>,
    /// RFC3339 generation time.
    pub generated_at: String,
    /// Chain link per `(source_asset_id, role)`; null for the first of that role.
    pub prior_provenance_hash: Option<Hash32>,
    /// Keys a newer writer added that this build does not know, preserved verbatim and signed
    /// over. Empty (and so wire-absent) on everything this build writes.
    #[serde(flatten)]
    pub unknown: BTreeMap<String, Value>,
}

// `Value` holds floats, so it is only `PartialEq`; see `provenance::ManifestCore`.
impl Eq for DerivativeCore {}

impl<'de> Deserialize<'de> for DerivativeCore {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let mut m = OpenMap::deserialize("derivative manifest core", d)?;
        Ok(Self {
            version: m.take("version")?,
            crypto_suite_id: m.take("crypto_suite_id")?,
            protocol_version: m.take_opt("protocol_version")?,
            amk_version: m.take_opt("amk_version")?,
            source_asset_id: m.take("source_asset_id")?,
            role: m.take("role")?,
            format: m.take("format")?,
            ciphertext_hash: m.take("ciphertext_hash")?,
            nonce_prefix: m.take("nonce_prefix")?,
            plaintext_size: m.take("plaintext_size")?,
            key_commitment: m.take("key_commitment")?,
            chunk_root: m.take("chunk_root")?,
            generated_by_device: m.take("generated_by_device")?,
            generated_by_client: m.take("generated_by_client")?,
            model_id: m.take_opt("model_id")?,
            model_version: m.take_opt("model_version")?,
            generator: m.take_opt("generator")?,
            generated_at: m.take("generated_at")?,
            prior_provenance_hash: m.take_opt("prior_provenance_hash")?,
            unknown: m.into_unknown(),
        })
    }
}

/// A signed derivative manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DerivativeManifest {
    /// The signed core.
    pub core: DerivativeCore,
    /// Hybrid device signature.
    pub device_sig: HybridSignature,
    /// Hybrid write-tier signature.
    pub write_sig: HybridSignature,
}

impl DerivativeCore {
    /// Which sealing of the derivative the manifest names.
    pub fn stream_id(&self) -> StreamId {
        StreamId {
            key_epoch: self.amk_version.map_or(NO_EPOCH, |epoch| epoch.0),
            nonce_prefix: self.nonce_prefix,
        }
    }

    /// What the header of the derivative's blob must hold. Not for the `original` role, whose blob
    /// the asset manifest describes ([`ManifestCore::described_original`]).
    pub fn described_blob(&self) -> DescribedBlob {
        let StreamId {
            key_epoch,
            nonce_prefix,
        } = self.stream_id();
        DescribedBlob {
            kind: BlobKind::Stream,
            suite: self.crypto_suite_id,
            key_epoch,
            nonce_prefix: Some(nonce_prefix),
            commitment: self.key_commitment,
        }
    }

    /// The canonical bytes both signatures cover.
    pub fn signing_bytes(&self) -> Vec<u8> {
        cbor::to_canonical_vec(self).expect("derivative core serializes")
    }

    /// Sign with the device DSK and epoch write-tier key. Fallible: the device signer may be
    /// hardware-backed.
    pub fn sign(
        self,
        device: &dyn Signer,
        write_tier: &dyn Signer,
    ) -> Result<DerivativeManifest, CryptoError> {
        let bytes = self.signing_bytes();
        Ok(DerivativeManifest {
            device_sig: device.sign(SignedKind::DerivativeManifest, &bytes)?,
            write_sig: write_tier.sign(SignedKind::DerivativeManifest, &bytes)?,
            core: self,
        })
    }
}

impl DerivativeManifest {
    /// Decode one manifest, reading its signed version before anything else: a newer one may hold
    /// fields, roles or formats this build could only misread.
    ///
    /// # Errors
    ///
    /// [`RecordDecodeError::Newer`] for a manifest of a later schema, or of a later protocol date
    /// that does not decode here, and [`RecordDecodeError::Malformed`] for anything else that does
    /// not decode.
    pub fn decode(bytes: &[u8]) -> Result<Self, RecordDecodeError> {
        let value: Value =
            cbor::from_slice(bytes).map_err(|e| RecordDecodeError::Malformed(e.to_string()))?;
        if let Some(ManifestSchema::Newer { found }) =
            text_at(&value, &["core", "version"]).map(ManifestSchema::of_derivative)
        {
            tracing::warn!(found, "derivative manifest: newer than this build reads");
            return Err(NewerVersion::Derivative(found).into());
        }
        cbor::from_slice(bytes).map_err(|error| {
            match text_at(&value, &["core", "protocol_version"]).map(ProtocolDate::of) {
                Some(ProtocolDate::Newer(found)) => NewerVersion::Protocol(found).into(),
                _ => RecordDecodeError::Malformed(error.to_string()),
            }
        })
    }

    /// Whether the manifest is of the schema this build implements and carries the two fields that
    /// are wire-optional only on fixtures older than them, neither of which needs a key to judge.
    #[must_use]
    pub fn structural_ok(&self) -> bool {
        ManifestSchema::of_derivative(&self.core.version) == ManifestSchema::Current
            && self.core.amk_version.is_some()
            && self.core.protocol_version.is_some()
    }

    /// The canonical bytes both signatures cover.
    pub fn signing_bytes(&self) -> Vec<u8> {
        self.core.signing_bytes()
    }

    /// The chain link the next manifest of this `(source_asset_id, role)` names as its
    /// `prior_provenance_hash`: SHA-256 over this manifest's canonical CBOR, signatures
    /// included — the same content-hash link the asset provenance chain uses, and the value
    /// the producer (`media::derivative`) chains with.
    pub fn link_hash(&self) -> Hash32 {
        crate::crypto::hash::hash_bytes(
            &cbor::to_canonical_vec(self).expect("derivative manifest serializes"),
        )
    }
}

#[cfg(test)]
mod tests;

//! The record a share viewer starts from: what [`publish_share`] seals and signs for one link, and
//! the viewer's side of it, [`ShareReader`] and [`OpenShare`].
//!
//! ```text
//! blob   = seal(HKDF(link_secret, opaque_id, share-metadata/v2), signed)
//! signed = CBOR { signer: public key, record: bytes, signature over `record` }
//! ```
//!
//! The record is signed as bytes, so a reader checks exactly what it then parses.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    LINK_SECRET_LEN, LinkFragment, LinkKeys, OPAQUE_ID_LEN, ScopeKind, ScopeMaterial, SharingError,
    WrappedScope, check_record_len, open_scope,
};
use crate::cbor;
use crate::crypto::encryption::{
    AddressCheck, MIN_BLOB_LEN, NO_EPOCH, NONCE_PREFIX_LEN, StreamDecryptor, StreamError, StreamId,
    Unreadable, open_blob, seal_blob,
};
use crate::crypto::hash::{Hash32, hash_bytes};
use crate::crypto::kdf;
use crate::crypto::keys::{HybridSignature, HybridVerifyingKey};
use crate::crypto::label::Label;
use crate::crypto::signed_kind::SignedKind;

/// Schema string of the share metadata record. A reader refuses any other value rather than
/// guessing at a shape it does not know.
pub const SHARE_METADATA_VERSION: &str = "share-metadata/v2";

/// One covered asset as a share viewer is served it: every **key-free** parameter it needs to
/// fetch the asset's ciphertext and decrypt it under the opened
/// [`ScopeMaterial`], which holds its key. Nothing here is a key.
///
/// The asset's capture metadata travels only in [`sidecar`](Self::sidecar), the copy the issuing
/// client already passed through the [Privacy on Export] strip (`sidecar_for_export`, a
/// `native` item) before sealing. Every other field
/// is key-free crypto plumbing; a field that adds capture metadata is a boundary-crossing field
/// and must be added already stripped.
///
/// [Privacy on Export]: https://docs/design/metadata/#privacy-on-export
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedAsset {
    /// The asset's file id — the id its per-file key is derived or unwrapped for.
    pub asset_id: Uuid,
    /// The ciphertext's content address: the `{hash}` of `/s/{opaque-id}/blob/{hash}`.
    pub content_hash: Hash32,
    /// The plaintext media type, which the viewer wraps the decrypted bytes in.
    pub content_type: String,
    /// The plaintext byte length.
    pub size: u64,
    /// The epoch of the album key the asset's file key came from, as the file's own header will
    /// name it; `0` when it came from none, as for an adopted drop.
    pub key_epoch: u32,
    /// The STREAM nonce prefix the ciphertext was written with.
    pub nonce_prefix: [u8; NONCE_PREFIX_LEN],
    /// Canonical CBOR of the asset's **export** sidecar: the library sidecar after the
    /// [Privacy on Export] strip, unsigned once anything was stripped. Wire-absent when the
    /// issuer sent none. A `native` reader decodes it with `SharedAsset::exported_sidecar`; the browser viewer carries it unread.
    ///
    /// [Privacy on Export]: https://docs/design/metadata/#privacy-on-export
    #[serde(default, skip_serializing_if = "Option::is_none", with = "serde_bytes")]
    pub sidecar: Option<Vec<u8>>,
}

impl SharedAsset {
    /// Which sealing the served file is, as its own header names it.
    #[must_use]
    pub fn stream_id(&self) -> StreamId {
        StreamId {
            key_epoch: self.key_epoch,
            nonce_prefix: self.nonce_prefix,
        }
    }
}

#[cfg(feature = "native")]
impl SharedAsset {
    /// Decode the [`sidecar`](Self::sidecar) the issuer sealed for this asset, if any.
    ///
    /// # Errors
    ///
    /// [`SharingError::Malformed`] when the bytes are not a sidecar this reader understands, or
    /// are the sidecar of another asset.
    pub fn exported_sidecar(&self) -> Result<Option<crate::sidecar::SidecarV1>, SharingError> {
        let Some(bytes) = self.sidecar.as_deref() else {
            return Ok(None);
        };
        let sidecar = crate::sidecar::SidecarV1::from_canonical_slice(
            bytes,
            crate::sidecar::SIDECAR_SCHEMA_V1,
        )
        .map_err(|_| SharingError::Malformed("a shared asset's sidecar does not decode"))?;
        if sidecar.uuid != self.asset_id {
            return Err(SharingError::Malformed(
                "a shared asset's sidecar names another asset",
            ));
        }
        Ok(Some(sidecar))
    }
}

/// Where a link's sealed keys are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScopeSource {
    /// In the record itself: the link has no passphrase, and the server has no wrapped secret of
    /// it.
    Record(WrappedScope),
    /// At `/s/{opaque-id}/wrapped-secret`, for a link with a passphrase. Placed in the record, the
    /// URL alone would open what the passphrase is meant to guard. The record holds the SHA-256 of
    /// what is served there, so a viewer runs no key derivation on anything but the issuer's.
    Served(Hash32),
}

/// The record a share viewer starts from, sealed into the blob at the link's `metadata_hash`
/// (`GET /s/{opaque-id}` names the hash; `/s/{opaque-id}/blob/{hash}` serves the bytes).
///
/// Built by [`publish_share`] and read by [`ShareReader::open`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareMetadata {
    /// Always [`SHARE_METADATA_VERSION`].
    pub version: String,
    /// RFC 3339 expiry the issuer set, shown to the viewer. The server enforces expiry on its own
    /// record and never discloses it; this copy is for display only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    /// Where the keys are.
    pub scope: ScopeSource,
    /// Every asset the link covers.
    pub assets: Vec<SharedAsset>,
}

impl ShareMetadata {
    /// Check the structural rules a reader relies on.
    fn validate(&self) -> Result<(), SharingError> {
        if self.version != SHARE_METADATA_VERSION {
            return Err(SharingError::Malformed("unknown share metadata version"));
        }
        if matches!(&self.scope, ScopeSource::Record(scope) if scope.is_passphrase_protected()) {
            return Err(SharingError::Malformed(
                "share metadata carries a passphrase-wrapped scope",
            ));
        }
        Ok(())
    }
}

/// A [`ShareMetadata`] record with its signature, as the blob seals it.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedRecord {
    /// The link's public key. The URL's fragment holds its hash.
    signer: HybridVerifyingKey,
    /// Canonical CBOR of the record: the signed bytes.
    #[serde(with = "serde_bytes")]
    record: Vec<u8>,
    /// Over `record`, as [`SignedKind::ShareRecord`].
    signature: HybridSignature,
}

/// What an issuing client hands the server for one link: the sealed metadata blob to upload, and
/// the fields of `POST /v1/shares`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharePublication {
    /// The sealed [`ShareMetadata`] blob, uploaded at [`metadata_hash`](Self::metadata_hash).
    pub metadata_blob: Vec<u8>,
    /// The metadata blob's content address — the request's `metadata_hash`.
    pub metadata_hash: Hash32,
    /// Every address the link may serve: the metadata blob first, then each covered asset's
    /// ciphertext, without repeats — the request's `serves`.
    pub serves: Vec<Hash32>,
    /// Canonical CBOR of the passphrase [`WrappedScope`], present iff the link is
    /// passphrase-protected — the request's `wrapped_secret` (base64 on the wire), served back
    /// byte for byte from `/s/{opaque-id}/wrapped-secret`.
    pub wrapped_secret: Option<Vec<u8>>,
}

/// Derive the key the record is sealed under: `HKDF(ikm=link_secret, salt=opaque_id,
/// info=share-metadata/v2)`.
fn metadata_key(link_secret: &[u8; LINK_SECRET_LEN], opaque_id: &[u8; OPAQUE_ID_LEN]) -> [u8; 32] {
    kdf::derive_key32(link_secret, opaque_id, Label::ShareMetadata)
}

/// Prepare everything the server needs to serve a link whose scope is already encapsulated
/// (`wrapped`, from [`encapsulate_scope`](super::encapsulate_scope) under the same `keys` and
/// `opaque_id`).
///
/// Decides where the scope travels: a link-only scope goes inside the sealed record, a passphrase
/// scope goes to [`SharePublication::wrapped_secret`] and only its hash into the record.
///
/// # Errors
///
/// [`SharingError::TooLarge`] when the record, or the scope a passphrase wraps, is over
/// [`MAX_SHARE_RECORD_LEN`](super::MAX_SHARE_RECORD_LEN), and [`SharingError::Crypto`] when a
/// record cannot be serialized.
pub fn publish_share(
    wrapped: &WrappedScope,
    keys: &LinkKeys,
    opaque_id: &[u8; OPAQUE_ID_LEN],
    expires_at: Option<String>,
    assets: Vec<SharedAsset>,
) -> Result<SharePublication, SharingError> {
    let (scope, wrapped_secret) = match wrapped {
        WrappedScope::LinkOnly { .. } => (ScopeSource::Record(wrapped.clone()), None),
        WrappedScope::Passphrase { .. } => {
            let bytes = cbor::to_canonical_vec(wrapped)
                .map_err(|_| SharingError::Crypto("wrapped scope serialization failed"))?;
            check_record_len(bytes.len())?;
            (ScopeSource::Served(hash_bytes(&bytes)), Some(bytes))
        }
    };
    let record = ShareMetadata {
        version: SHARE_METADATA_VERSION.to_owned(),
        expires_at,
        scope,
        assets,
    };
    let metadata_blob = seal_record(&record, keys, opaque_id)?;
    let metadata_hash = hash_bytes(&metadata_blob);

    let mut serves = vec![metadata_hash];
    let mut named = std::collections::HashSet::from([metadata_hash]);
    serves.extend(
        record
            .assets
            .iter()
            .map(|asset| asset.content_hash)
            .filter(|hash| named.insert(*hash)),
    );
    tracing::debug!(
        assets = record.assets.len(),
        passphrase = wrapped_secret.is_some(),
        blob_len = metadata_blob.len(),
        "share metadata sealed"
    );
    Ok(SharePublication {
        metadata_blob,
        metadata_hash,
        serves,
        wrapped_secret,
    })
}

/// Sign `record` with the link's key and seal it under the link's secret.
fn seal_record(
    record: &ShareMetadata,
    keys: &LinkKeys,
    opaque_id: &[u8; OPAQUE_ID_LEN],
) -> Result<Vec<u8>, SharingError> {
    let record = cbor::to_canonical_vec(record)
        .map_err(|_| SharingError::Crypto("share metadata serialization failed"))?;
    let signed = SignedRecord {
        signer: keys.signing.verifying_key(),
        signature: keys.signing.sign(SignedKind::ShareRecord, &record),
        record,
    };
    let plaintext = cbor::to_canonical_vec(&signed)
        .map_err(|_| SharingError::Crypto("share metadata serialization failed"))?;
    check_record_len(plaintext.len() + MIN_BLOB_LEN)?;
    seal_blob(&metadata_key(&keys.secret, opaque_id), NO_EPOCH, &plaintext)
        .map_err(|_| SharingError::Crypto("the sealed share metadata does not open"))
}

/// A share link's record, opened by its viewer with nothing but the URL. The browser viewer and
/// the native client both start here, so neither can skip a check the other makes.
#[derive(Debug, Clone)]
pub struct ShareReader {
    opaque_id: [u8; OPAQUE_ID_LEN],
    fragment: LinkFragment,
    record: ShareMetadata,
}

impl ShareReader {
    /// Open the sealed record a viewer fetched from the link's `metadata_hash`, and check that the
    /// key the URL names signed it.
    ///
    /// # Errors
    ///
    /// [`SharingError::Crypto`] when the blob does not open under this URL (a wrong fragment, a
    /// wrong opaque id, or a tampered blob, which are indistinguishable),
    /// [`SharingError::NotAuthentic`] when another key signed it or none did,
    /// [`SharingError::TooLarge`] when it is over
    /// [`MAX_SHARE_RECORD_LEN`](super::MAX_SHARE_RECORD_LEN), and
    /// [`SharingError::Malformed`] when it is not a record this reader understands.
    pub fn open(
        blob: &[u8],
        opaque_id: [u8; OPAQUE_ID_LEN],
        fragment: LinkFragment,
    ) -> Result<Self, SharingError> {
        check_record_len(blob.len())?;
        let plaintext = open_blob(&metadata_key(&fragment.secret, &opaque_id), blob)
            .map_err(|_| SharingError::Crypto("share metadata decapsulation failed"))?;
        let signed: SignedRecord = cbor::from_slice(&plaintext)
            .map_err(|_| SharingError::Malformed("share metadata is not a signed record"))?;
        let named = hash_bytes(&signed.signer.to_bytes()) == fragment.signer;
        if !named
            || !signed
                .signer
                .verify(SignedKind::ShareRecord, &signed.record, &signed.signature)
        {
            tracing::warn!(
                named,
                "share record refused: the link's key did not sign it"
            );
            return Err(SharingError::NotAuthentic);
        }
        let record: ShareMetadata = cbor::from_slice(&signed.record)
            .map_err(|_| SharingError::Malformed("share metadata is not a record"))?;
        record.validate()?;
        Ok(Self {
            opaque_id,
            fragment,
            record,
        })
    }

    /// The record.
    #[must_use]
    pub fn record(&self) -> &ShareMetadata {
        &self.record
    }

    /// Whether [`unlock`](Self::unlock) needs a passphrase, and the bytes the server serves at
    /// `/s/{opaque-id}/wrapped-secret`.
    #[must_use]
    pub fn needs_passphrase(&self) -> bool {
        matches!(self.record.scope, ScopeSource::Served(_))
    }

    /// Open the link's keys. `served` is what `/s/{opaque-id}/wrapped-secret` answered, for a link
    /// that [needs a passphrase](Self::needs_passphrase). The passphrase is used here and sent
    /// nowhere. A wrong one can be followed by another.
    ///
    /// # Errors
    ///
    /// [`SharingError::NotAuthentic`] when `served` is not what the issuer published, found before
    /// any key is derived; [`SharingError::PassphraseRequired`] without a passphrase or without
    /// `served`; and [`SharingError::WrongPassphrase`].
    pub fn unlock(
        &self,
        served: Option<&[u8]>,
        passphrase: Option<&str>,
    ) -> Result<OpenShare, SharingError> {
        let scope = match &self.record.scope {
            ScopeSource::Record(scope) => scope.clone(),
            ScopeSource::Served(expected) => {
                let served = served.ok_or(SharingError::PassphraseRequired)?;
                if hash_bytes(served) != *expected {
                    tracing::warn!("share scope refused: it is not the one the record names");
                    return Err(SharingError::NotAuthentic);
                }
                cbor::from_slice(served)
                    .map_err(|_| SharingError::Malformed("the wrapped scope does not decode"))?
            }
        };
        let keys = open_scope(&scope, &self.opaque_id, &self.fragment.secret, passphrase)?;
        Ok(OpenShare {
            assets: self.record.assets.clone(),
            keys,
        })
    }
}

/// An unlocked share link: it decrypts the assets its record lists, and nothing else.
#[derive(Debug, Clone)]
pub struct OpenShare {
    assets: Vec<SharedAsset>,
    keys: ScopeMaterial,
}

impl OpenShare {
    /// What the link was issued over.
    #[must_use]
    pub fn kind(&self) -> ScopeKind {
        self.keys.kind
    }

    /// Decrypt `ciphertext`, the octets served at `asset_id`'s content address.
    ///
    /// An AEAD tag proves only that a holder of the key sealed a chunk, and everyone who has the
    /// link holds it, so nothing is decrypted before the whole file hashes to that address.
    ///
    /// # Errors
    ///
    /// [`SharingError::ScopeUnavailable`] for an asset the link does not cover,
    /// [`SharingError::NotAuthentic`] for bytes that are not the file the issuer listed, and
    /// [`SharingError::Unsupported`] for a file of a newer format.
    pub fn decrypt(&self, asset_id: &Uuid, ciphertext: &[u8]) -> Result<Vec<u8>, SharingError> {
        if hash_bytes(ciphertext) != self.asset(asset_id)?.content_hash {
            tracing::warn!(%asset_id, "a shared file is not the one at its address");
            return Err(SharingError::NotAuthentic);
        }
        let mut decryptor = self.decryptor(asset_id, Vec::new())?;
        decryptor
            .update(ciphertext)
            .and_then(|()| decryptor.finish())
            .map_err(|error| SharingError::of_stream(&error, AddressCheck::Matches))
    }

    /// Decrypt the same octets into `out` as they arrive, for a file too large to hold. The caller
    /// owes the check of the whole file against its address, and discards `out` when it fails.
    ///
    /// # Errors
    ///
    /// [`SharingError::ScopeUnavailable`] for an asset the link does not cover.
    pub fn decryptor<W: std::io::Write>(
        &self,
        asset_id: &Uuid,
        out: W,
    ) -> Result<StreamDecryptor<W>, SharingError> {
        let id = self.asset(asset_id)?.stream_id();
        let key = self.keys.file_key(asset_id)?;
        Ok(StreamDecryptor::new(&key, &id, out))
    }

    fn asset(&self, asset_id: &Uuid) -> Result<&SharedAsset, SharingError> {
        self.assets
            .iter()
            .find(|asset| asset.asset_id == *asset_id)
            .ok_or(SharingError::ScopeUnavailable)
    }
}

impl SharingError {
    /// Why a shared file did not decrypt. `address` says whether its bytes were held to the
    /// address the record lists.
    #[must_use]
    pub fn of_stream(error: &StreamError, address: AddressCheck) -> Self {
        match Unreadable::of_stream(error, address) {
            Some(Unreadable::Unsupported) => Self::Unsupported,
            _ => Self::NotAuthentic,
        }
    }
}

#[cfg(test)]
mod tests;

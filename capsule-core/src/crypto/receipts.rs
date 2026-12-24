//! Custody receipts — the server-signed complement of the client-signed provenance chain
//! (SSoT:
//! [Transfer — Durability: Custody Receipts](https://docs/design/transfer/durability/#custody-receipts)).
//!
//! The envelope proves what a client *claimed and signed*; a receipt proves what the server
//! *accepted*, over a ciphertext hash the server recomputed itself. Before dropping
//! irreplaceable local bytes a client requires a **verified** receipt for the write, so a
//! server that withholds receipts never becomes the sole holder of an only copy.
//!
//! # Why this lives in `crypto` and not in `library`
//!
//! It used to live in `library::receipts`, which is behind the `native` feature — and the
//! server that *issues* receipts is compiled without `native` on purpose, because a key-free
//! server turning it on would relink SQLite and MLS. The consequence was that the two ends of
//! one signed wire format each defined it, which is the worst shape this codebase has for a
//! signed structure: canonical CBOR sorts map keys, so byte-identity depends on the two copies
//! agreeing exactly on field names, types and the wire-presence discipline. One added field, or
//! one `Option` that serialises as a present `null`, and every receipt the server issues stops
//! verifying on every client — surfacing as "the server is withholding receipts", which is the
//! accusation the mechanism exists to make checkable.
//!
//! So the definition and its verification are here, ungated and shared, exactly as
//! [`crate::validation`] is. What stayed in `library::receipts` is the client's own
//! *persistence* — appending and reading the on-disk log — which is the half that needs
//! `std::fs` and is nobody else's business. This module must stay `std::fs`-free: `crypto` is
//! compiled for `wasm32`, and `build-check-wasm` is what notices if it stops being.
//!
//! Verification is pure offline crypto: [`HybridSignature`] and [`HybridVerifyingKey`] are
//! `capsule-core`'s own types.

use std::collections::BTreeMap;

use ciborium::value::Value;
use serde::{Deserialize, Serialize};

use crate::cbor::{self, CanonicalError};
use crate::crypto::hash::Hash32;
use crate::crypto::keys::{HybridSignature, HybridVerifyingKey};
use crate::crypto::signed_kind::SignedKind;

/// A blob's role within an asset (closed enum; the value set is owned by the
/// transfer durability doc).
///
/// Lives beside the receipt because the receipt's `blob_role` is written from it and the two
/// have to agree on the spelling of every arm — see [`role_str`]. `library::storage_verify`
/// re-exports it, so the path clients already use keeps working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobRole {
    /// The original ciphertext blob.
    Original,
    /// The encrypted metadata blob.
    Metadata,
    /// A derivative (thumbnail / preview / embedding) blob.
    Derivative,
    /// The provenance chain.
    Provenance,
}

/// The signed core of a [`CustodyReceipt`] — every field the server attestation key covers.
///
/// The one definition of the receipt's signed core. `capsule-server`'s attestation module signs
/// exactly this type rather than a mirror of it, because canonical CBOR sorts map keys
/// and two definitions of a signed structure disagree the moment either gains a field. Canonical
/// CBOR with the manifest wire-presence discipline (absent optionals encode as absent keys).
///
/// **Unknown keys survive under the signature** ([Versioning — invariant 2]): a receipt from a
/// newer server that only adds a field decodes here, re-emits that field canonically, and so
/// still verifies — an older client does not mistake it for a withheld receipt. Stripping the
/// field fails verification.
///
/// [Versioning — invariant 2]: https://docs/design/versioning/#system-invariants
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CustodyReceiptCore {
    /// Schema version (`custody-receipt/v2`, or `custody-receipt/v1` for a receipt of the
    /// server-wide chain).
    pub version: String,
    /// Primitive bundle id.
    pub crypto_suite_id: u16,
    /// Album protocol pin (`YYYY-MM-DD`).
    pub protocol_version: String,
    /// The server's canonical origin — binds the receipt to one server.
    pub server_id: String,
    /// Fingerprint of the attestation key that signed; survives rotation.
    pub server_key_id: Hash32,
    /// The owner whose chain this receipt extends. Absent from version 1, whose one chain spanned
    /// the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    /// Counts from 1 in the owner's chain, or in the server's for version 1.
    pub receipt_seq: u64,
    /// SHA-256 over the previous receipt in the same chain; absent only for its first receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_receipt_hash: Option<Hash32>,
    /// The upload session that produced custody.
    pub upload_id: String,
    /// The asset id.
    pub asset_id: String,
    /// `original | derivative | metadata | provenance`.
    pub blob_role: String,
    /// The server-recomputed ciphertext content address.
    pub ciphertext_hash: Hash32,
    /// Ciphertext size in bytes.
    pub size: u64,
    /// SHA-256 over the asset's signed manifest — its provenance-chain position — on the
    /// receipt for the `provenance` blob, and absent on every other receipt.
    ///
    /// **A SHA-256 by definition, not the blob's content address.** The two are equal under
    /// every suite that content-addresses with SHA-256 and they are not the same identifier: an
    /// address is whatever digest the suite selects, while a chain position is fixed at SHA-256
    /// because `prior_provenance_hash` is. Deriving one from the other is correct by
    /// coincidence, which is a trap.
    ///
    /// **Present on one receipt per manifest, and that is the whole design.** The provenance
    /// blob *is* the signed manifest, so its receipt names the manifest twice — once as the
    /// bytes taken custody of, once as the chain position — and the manifest itself commits to
    /// the other blobs' hashes. So "this blob was accepted under this manifest" is provable from
    /// content addressing, and no other receipt needs to restate it. The server earlier hashed
    /// its own re-serialization of the JSON *projection* of the manifest, which no client
    /// outside this exact Rust type could reproduce and which reordering a struct field would
    /// have silently invalidated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub envelope_hash: Option<Hash32>,
    /// The user that uploaded.
    pub uploaded_by_user: String,
    /// The device that uploaded, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uploaded_by_device: Option<String>,
    /// The server's trusted clock at the finalization commit (RFC 3339).
    pub received_at: String,
    /// Keys a newer server added that this build does not know, preserved verbatim and signed
    /// over. Empty (and so wire-absent) on everything this build issues.
    ///
    /// A key here must never collide with a known field name: the decoder only ever places the
    /// keys it did not recognise here, and an issuer building a core by hand must do the same.
    #[serde(flatten)]
    pub unknown: BTreeMap<String, Value>,
}

// `Value` holds floats, so it is only `PartialEq`. Equality is never how a receipt is trusted
// (the signature over the canonical bytes is), so `Eq` stays, as on `ManifestCore`.
impl Eq for CustodyReceiptCore {}

impl<'de> Deserialize<'de> for CustodyReceiptCore {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut m = cbor::OpenMap::deserialize("custody receipt core", d)?;
        Ok(Self {
            version: m.take("version")?,
            crypto_suite_id: m.take("crypto_suite_id")?,
            protocol_version: m.take("protocol_version")?,
            server_id: m.take("server_id")?,
            server_key_id: m.take("server_key_id")?,
            owner_id: m.take_opt("owner_id")?,
            receipt_seq: m.take("receipt_seq")?,
            prior_receipt_hash: m.take_opt("prior_receipt_hash")?,
            upload_id: m.take("upload_id")?,
            asset_id: m.take("asset_id")?,
            blob_role: m.take("blob_role")?,
            ciphertext_hash: m.take("ciphertext_hash")?,
            size: m.take("size")?,
            envelope_hash: m.take_opt("envelope_hash")?,
            uploaded_by_user: m.take("uploaded_by_user")?,
            uploaded_by_device: m.take_opt("uploaded_by_device")?,
            received_at: m.take("received_at")?,
            unknown: m.into_unknown(),
        })
    }
}

impl CustodyReceiptCore {
    /// The canonical bytes the attestation signature covers.
    #[must_use]
    pub fn signing_bytes(&self) -> Vec<u8> {
        cbor::to_canonical_vec(self).expect("custody-receipt core serializes")
    }
}

/// A custody receipt: a [`CustodyReceiptCore`] plus its hybrid attestation signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustodyReceipt {
    /// The signed core.
    pub core: CustodyReceiptCore,
    /// Hybrid Ed25519 + ML-DSA-65 signature under the server attestation key.
    pub server_sig: HybridSignature,
}

impl CustodyReceipt {
    /// Decode a canonical-CBOR receipt (the served / persisted form).
    pub fn from_canonical_cbor(bytes: &[u8]) -> Result<Self, CanonicalError> {
        cbor::from_slice(bytes)
    }

    /// Encode the full signed receipt as canonical CBOR.
    #[must_use]
    pub fn to_canonical_cbor(&self) -> Vec<u8> {
        cbor::to_canonical_vec(self).expect("custody receipt serializes")
    }

    /// Verify the hybrid signature under a specific attestation public key.
    #[must_use]
    pub fn verify_under(&self, key: &HybridVerifyingKey) -> bool {
        key.verify(
            SignedKind::CustodyReceipt,
            &self.core.signing_bytes(),
            &self.server_sig,
        )
    }
}

/// What the client sent to the server, checked against the receipt's server-recomputed facts:
/// a server that took custody of *different* bytes cannot answer with a matching receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptExpectations {
    /// The ciphertext content address the client uploaded.
    pub ciphertext_hash: Hash32,
    /// The ciphertext size the client uploaded.
    pub size: u64,
    /// The blob's role on the asset.
    pub role: BlobRole,
    /// The asset's provenance-chain position — SHA-256 over the signed manifest — for the
    /// upload of the `provenance` blob, and `None` for every other role.
    ///
    /// Deterministic on both sides, which is what lets this be an equality check: a client
    /// uploading its manifest knows the digest before it opens the session, and a client
    /// uploading anything else knows the server has nothing to say here. See
    /// [`CustodyReceiptCore::envelope_hash`].
    pub envelope_hash: Option<Hash32>,
}

/// The version of a receipt that extends its owner's own chain: the newest there is.
pub const RECEIPT_VERSION: &str = "custody-receipt/v2";

/// The version of a receipt that extends the one chain of its whole server.
pub const RECEIPT_VERSION_V1: &str = "custody-receipt/v1";

/// Why a fetched receipt was rejected — every variant refuses release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiptRejection {
    /// The receipt is genuine and of a version this build does not know, so what its fields mean
    /// is not known either. It is no evidence here, and whoever holds its bytes keeps them.
    UnknownVersion(String),
    /// The signature did not verify under any pinned attestation key.
    Signature,
    /// A field the client can check (`ciphertext_hash`/`size`/`blob_role`/`envelope_hash`) did
    /// not match what the client sent.
    FieldMismatch(&'static str),
    /// `received_at` failed the gross-drift sanity bound (evidentiary only; ordering rides the
    /// chain, not this timestamp).
    ClockDrift,
}

/// The `blob_role` string the wire uses for a [`BlobRole`].
///
/// Public because the *server* writes the field this reads: one function, so the issuer and the
/// verifier cannot disagree about how a role is spelled.
#[must_use]
pub fn role_str(role: BlobRole) -> &'static str {
    match role {
        BlobRole::Original => "original",
        BlobRole::Metadata => "metadata",
        BlobRole::Derivative => "derivative",
        BlobRole::Provenance => "provenance",
    }
}

/// A gross-drift sanity bound on `received_at`: a year each side of the client's clock. This is
/// evidentiary only — a receipt whose `received_at` is wildly implausible is suspect — never an
/// ordering signal (that rides the hash chain, mirroring the manifest `timestamp` rule).
const RECEIVED_AT_DRIFT_SECS: i64 = 366 * 24 * 3600;

/// Check that one of `pinned_keys` signed `receipt` and that this build knows its version.
///
/// # Errors
///
/// [`ReceiptRejection::Signature`], and then [`ReceiptRejection::UnknownVersion`]: only a signed
/// version is worth reporting.
pub fn authenticate_receipt(
    receipt: &CustodyReceipt,
    pinned_keys: &[HybridVerifyingKey],
) -> Result<(), ReceiptRejection> {
    if !pinned_keys.iter().any(|k| receipt.verify_under(k)) {
        return Err(ReceiptRejection::Signature);
    }
    match receipt.core.version.as_str() {
        RECEIPT_VERSION | RECEIPT_VERSION_V1 => Ok(()),
        version => {
            tracing::warn!(
                version,
                seq = receipt.core.receipt_seq,
                "a custody receipt of an unknown version is not used as evidence"
            );
            Err(ReceiptRejection::UnknownVersion(version.to_owned()))
        }
    }
}

/// Verify a fetched receipt for a finalized upload: the hybrid signature under one of the
/// `pinned_keys` (the published attestation-key history) and a known version
/// ([`authenticate_receipt`]), then that the server's recomputed
/// facts match what the client sent, then the gross-drift bound on `received_at`.
///
/// `now_unix` is the client's current UNIX time (injected for determinism). Returns `Ok(())`
/// only when the receipt is admissible evidence for the write.
pub fn verify_receipt(
    receipt: &CustodyReceipt,
    pinned_keys: &[HybridVerifyingKey],
    expected: &ReceiptExpectations,
    now_unix: i64,
) -> Result<(), ReceiptRejection> {
    authenticate_receipt(receipt, pinned_keys)?;
    let core = &receipt.core;
    if core.ciphertext_hash != expected.ciphertext_hash {
        return Err(ReceiptRejection::FieldMismatch("ciphertext_hash"));
    }
    if core.size != expected.size {
        return Err(ReceiptRejection::FieldMismatch("size"));
    }
    if core.blob_role != role_str(expected.role) {
        return Err(ReceiptRejection::FieldMismatch("blob_role"));
    }
    if core.envelope_hash != expected.envelope_hash {
        return Err(ReceiptRejection::FieldMismatch("envelope_hash"));
    }
    let Ok(ts) = core.received_at.parse::<jiff::Timestamp>() else {
        return Err(ReceiptRejection::ClockDrift);
    };
    if (ts.as_second() - now_unix).abs() > RECEIVED_AT_DRIFT_SECS {
        return Err(ReceiptRejection::ClockDrift);
    }
    Ok(())
}

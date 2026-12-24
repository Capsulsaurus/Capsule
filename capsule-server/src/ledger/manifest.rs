//! The server's one manifest parser: the only place it decodes signed CBOR a client wrote.
//!
//! # Why one module
//!
//! [Server Filesystem § Rebuild] confines manifest decoding to a single module, shared by the
//! index rebuild, the [integrity scrub](crate::scrub) and the upload path's
//! [signer check](crate::upload::signer), and fuzzed. The write path decodes exactly two kinds
//! of blob at finalization, a provenance blob and a derivative manifest, so that each signature is
//! verified against the device that made it rather than taken on the uploader's word. Everything
//! else it stores verbatim and never opens.
//!
//! Every byte this module reads came from a client, so it is bounded before it is decoded
//! ([`MAX_MANIFEST_BYTES`]), and it decodes through `capsule_core`'s own types rather than a
//! shape defined here: a second implementation of what a manifest says would be a second answer
//! to a question the threat model allows one answer to.
//!
//! # What a provenance blob holds
//!
//! The canonical CBOR of the chain head's [`ProvenanceRecord`]: the signed manifest, the asset
//! it belongs to and the hash of the record before it (`UploadBundle::provenance_blob`). The
//! record and not the bare manifest, because a client's next `prior_provenance_hash` is the
//! record's hash. [`parse`] decodes the record and hands back the manifest inside it, after
//! checking the two agree about the asset and the link. A bare [`AssetManifest`] is accepted
//! too, for blobs written before the record wrapped it. A record a newer client wrote is
//! [`ManifestFault::NewerVersion`]: unreadable here, and never to be moved or rewritten
//! (versioning invariants 3 and 5).
//!
//! # Decoding is not validating
//!
//! [`parse`] answers "is this a manifest", and [`check_structure`] answers "is it a well-formed
//! one, of a schema this build implements" ([`AssetManifest::structural_ok`],
//! [`ManifestSchema`]). They are separate because their callers want
//! different things from a malformed one: the scrub classifies a non-`create` with no
//! predecessor as a broken chain, which needs the decoded manifest, while a rebuild refuses to
//! replay it and quarantines the bytes. [`parse_valid`] is the two together.
//!
//! Signatures are not checked here. That needs the signing device's published key: the client's
//! `verify_asset`, the upload path's signer check against the directory in force, and, for a
//! rebuild, the device directory the ledger recorded.
//!
//! [Server Filesystem § Rebuild]: https://github.com/Capsulsaurus/Capsule/blob/master/capsule-docs/src/content/docs/design/filesystem/server.md#rebuild

use capsule_core::crypto::provenance::{
    AssetManifest, DerivativeManifest, ManifestSchema, NewerVersion, ProvenanceRecord,
    RecordDecodeError,
};
use capsule_core::derivative_format::verify_derivative_format;

use crate::blob::{BlobError, BlobStore, ContentAddress};

/// The largest manifest the parser will decode.
///
/// A signed manifest is a few kilobytes: two hybrid signatures and a handful of hashes. The
/// ceiling is the one the sync feed already applies before it inlines a manifest, so a blob the
/// feed would refuse to serve is a blob this refuses to decode.
pub const MAX_MANIFEST_BYTES: u64 = crate::sync::MAX_MANIFEST_BYTES;

/// Why bytes are not a manifest the server can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ManifestFault {
    /// Longer than [`MAX_MANIFEST_BYTES`]. Refused before a byte is decoded.
    #[error("the manifest is {size} bytes, over the {MAX_MANIFEST_BYTES}-byte ceiling")]
    TooLarge {
        /// Its length.
        size: u64,
    },
    /// Not the CBOR encoding of what the blob's role says it is.
    #[error("the bytes do not decode as a provenance record or a manifest")]
    Undecodable,
    /// A provenance record, or the manifest in it, of a version this build does not read: a
    /// newer client wrote it.
    ///
    /// Not damage. Kept verbatim and never quarantined: it becomes readable when the server is
    /// updated.
    #[error("the provenance was written by a newer client: {0}")]
    NewerVersion(NewerVersion),
    /// A record whose manifest names another asset, or another predecessor, than the record.
    #[error("the provenance record and the manifest inside it disagree")]
    RecordMismatch,
    /// A manifest whose fields break a presence rule ([`AssetManifest::structural_ok`],
    /// [`DerivativeManifest::structural_ok`]), or whose signed version is older than this build
    /// implements or is another kind of manifest's.
    #[error("the manifest breaks a structural rule")]
    Structural,
    /// A thumbnail or preview manifest whose signed format is outside the closed set.
    #[error("the derivative manifest names a format outside the closed set")]
    UnknownFormat,
}

impl ManifestFault {
    /// A short stable name, for a log field and a report line.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TooLarge { .. } => "too_large",
            Self::Undecodable => "undecodable",
            Self::NewerVersion(_) => "newer_version",
            Self::RecordMismatch => "record_mismatch",
            Self::Structural => "structural",
            Self::UnknownFormat => "unknown_format",
        }
    }
}

/// Decode `bytes` as an asset manifest.
///
/// # Errors
///
/// [`ManifestFault::TooLarge`] past the ceiling, [`ManifestFault::Undecodable`] for anything
/// that is not a manifest. Never panics, whatever the bytes: that is what the fuzz target holds
/// it to.
pub fn parse(bytes: &[u8]) -> Result<AssetManifest, ManifestFault> {
    let size = bytes.len() as u64;
    if size > MAX_MANIFEST_BYTES {
        tracing::debug!(size, "a manifest over the ceiling was not decoded");
        return Err(ManifestFault::TooLarge { size });
    }
    match ProvenanceRecord::decode(bytes) {
        Ok(record) => {
            if record.manifest.core.file_id != record.asset_id
                || record.manifest.core.prior_provenance_hash != record.prior_provenance_hash
            {
                tracing::debug!(size, "a provenance record disagrees with its manifest");
                return Err(ManifestFault::RecordMismatch);
            }
            Ok(record.manifest)
        }
        Err(RecordDecodeError::Newer(newer)) => {
            tracing::debug!(size, %newer, "a provenance record is from a newer client");
            Err(ManifestFault::NewerVersion(newer))
        }
        // Not a record: a bare manifest, from before the record wrapped it, or nothing at all.
        Err(RecordDecodeError::Malformed(_)) => {
            capsule_core::cbor::from_slice::<AssetManifest>(bytes).map_err(|error| {
                tracing::debug!(size, %error, "bytes did not decode as a record or a manifest");
                ManifestFault::Undecodable
            })
        }
    }
}

/// Whether a decoded manifest is of the schema this build implements and keeps the key-free
/// presence rules.
///
/// # Errors
///
/// [`ManifestFault::NewerVersion`] for a later schema, and [`ManifestFault::Structural`] for an
/// older or malformed one or a broken presence rule.
pub fn check_structure(manifest: &AssetManifest) -> Result<(), ManifestFault> {
    match ManifestSchema::of(&manifest.core.version) {
        ManifestSchema::Newer { found } => {
            tracing::debug!(
                found,
                "a manifest is of a newer schema than this build reads"
            );
            Err(ManifestFault::NewerVersion(NewerVersion::Manifest(found)))
        }
        ManifestSchema::Current if manifest.structural_ok() => Ok(()),
        ManifestSchema::Current | ManifestSchema::Unsupported => Err(ManifestFault::Structural),
    }
}

/// [`parse`], then [`check_structure`]: a manifest a rebuild may replay.
///
/// # Errors
///
/// Whichever of the two refused.
pub fn parse_valid(bytes: &[u8]) -> Result<AssetManifest, ManifestFault> {
    let manifest = parse(bytes)?;
    check_structure(&manifest)?;
    Ok(manifest)
}

/// Decode `bytes` as a signed derivative manifest.
///
/// # Errors
///
/// [`ManifestFault::TooLarge`] past the ceiling, [`ManifestFault::NewerVersion`] for a later
/// schema, and [`ManifestFault::Undecodable`] for anything that is not a derivative manifest.
pub fn parse_derivative(bytes: &[u8]) -> Result<DerivativeManifest, ManifestFault> {
    let size = bytes.len() as u64;
    if size > MAX_MANIFEST_BYTES {
        tracing::debug!(
            size,
            "a derivative manifest over the ceiling was not decoded"
        );
        return Err(ManifestFault::TooLarge { size });
    }
    DerivativeManifest::decode(bytes).map_err(|error| {
        tracing::debug!(size, %error, "bytes did not decode as a derivative manifest");
        match error {
            RecordDecodeError::Newer(newer) => ManifestFault::NewerVersion(newer),
            RecordDecodeError::Malformed(_) => ManifestFault::Undecodable,
        }
    })
}

/// [`parse_derivative`], then the key-free rules a derivative manifest is received under: its
/// schema and presence rules, and the closed set of still formats, over the signed value.
///
/// # Errors
///
/// Whatever [`parse_derivative`] refuses, [`ManifestFault::Structural`] and
/// [`ManifestFault::UnknownFormat`].
pub fn parse_valid_derivative(bytes: &[u8]) -> Result<DerivativeManifest, ManifestFault> {
    let manifest = parse_derivative(bytes)?;
    if !manifest.structural_ok() {
        return Err(ManifestFault::Structural);
    }
    verify_derivative_format(&manifest).map_err(|format| {
        tracing::debug!(%format, "a derivative manifest names a format outside the closed set");
        ManifestFault::UnknownFormat
    })?;
    Ok(manifest)
}

/// Read the manifest stored at `address` and [`parse`] it.
///
/// `None` when the store does not hold the blob. A blob over the ceiling is refused from its
/// `stat` without reading it, so a corrupted store cannot make a recovery walk load an
/// arbitrary object into memory.
///
/// # Errors
///
/// The store's own failure. A blob that is not a manifest is `Some(Err(_))`, not an error: the
/// callers walk a damaged store and must keep walking.
pub async fn read(
    blobs: &dyn BlobStore,
    address: &ContentAddress,
) -> Result<Option<Result<AssetManifest, ManifestFault>>, BlobError> {
    let bytes = read_bounded(blobs, address).await?;
    Ok(bytes.map(|bytes| parse(&bytes?)))
}

/// [`read`] for a derivative manifest, parsed by [`parse_derivative`].
///
/// # Errors
///
/// The store's own failure, as for [`read`].
pub async fn read_derivative(
    blobs: &dyn BlobStore,
    address: &ContentAddress,
) -> Result<Option<Result<DerivativeManifest, ManifestFault>>, BlobError> {
    let bytes = read_bounded(blobs, address).await?;
    Ok(bytes.map(|bytes| parse_derivative(&bytes?)))
}

/// The bytes at `address`, unless the store's own `stat` says they are over the ceiling.
async fn read_bounded(
    blobs: &dyn BlobStore,
    address: &ContentAddress,
) -> Result<Option<Result<Vec<u8>, ManifestFault>>, BlobError> {
    let Some(stat) = blobs.stat(address).await? else {
        return Ok(None);
    };
    if stat.size > MAX_MANIFEST_BYTES {
        return Ok(Some(Err(ManifestFault::TooLarge { size: stat.size })));
    }
    let span = usize::try_from(stat.size).unwrap_or(usize::MAX);
    Ok(blobs.read_at(address, 0, span).await?.map(Ok))
}

#[cfg(test)]
mod tests;

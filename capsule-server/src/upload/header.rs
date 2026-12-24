//! Invariant 36's header half: a blob a signed manifest names begins with the header that
//! manifest describes ([Encryption — Header and Manifest Agreement]).
//!
//! The header carries the suite, the key epoch, the STREAM nonce prefix and a commitment to the
//! key, and the manifest signs all four, so the two are compared without a key. A blob they
//! disagree about opens for nobody, and refusing it at finalization is the last moment its
//! uploader can still seal it again.
//!
//! The blobs of a bundle finalize in any order, so whichever side lands second is compared with
//! the one already held: a manifest with the blobs it names, a blob with its asset's manifest.
//! Two that finalize at the same instant can both miss each other. Every reader makes the same
//! comparison, so what is lost then is the early refusal and nothing else.
//!
//! A derivative and its own manifest are compared the same way. An asset has one such manifest per
//! derivative, and a derivative's is the one that names its address.
//!
//! [Encryption — Header and Manifest Agreement]: https://github.com/Capsulsaurus/Capsule/blob/master/capsule-docs/src/content/docs/design/cryptography/encryption.md#header-and-manifest-agreement

use capsule_core::crypto::encryption::{BlobHeader, DescribedBlob, HEADER_LEN, HeaderError};
use capsule_core::crypto::provenance::{DerivativeCore, ManifestCore};

use super::UploadContext;
use super::envelope::GateReject;
use crate::blob::{BlobError, ContentAddress};

/// Compare the first bytes of the blob at `address` with what `core` signs about it. An address
/// `core` does not name is not this check's business and passes.
pub(super) fn check(
    core: &ManifestCore,
    address: &ContentAddress,
    first: &[u8],
) -> Result<(), GateReject> {
    let is = |hash: &capsule_core::crypto::hash::Hash32| hash.to_hex() == address.as_str();
    let described = if is(&core.ciphertext_hash) {
        Some(core.described_original())
    } else if core.metadata_blob_hash.as_ref().is_some_and(is) {
        core.described_metadata()
    } else {
        return Ok(());
    };
    agrees(described, address, first)
}

/// [`check`] for the blob at `address` and the derivative manifest `core`.
pub(super) fn check_derivative(
    core: &DerivativeCore,
    address: &ContentAddress,
    first: &[u8],
) -> Result<(), GateReject> {
    if core.ciphertext_hash.to_hex() != address.as_str() {
        return Ok(());
    }
    agrees(Some(core.described_blob()), address, first)
}

/// Whether `first`, the first bytes of the blob at `address`, is the header `described` says.
fn agrees(
    described: Option<DescribedBlob>,
    address: &ContentAddress,
    first: &[u8],
) -> Result<(), GateReject> {
    let agrees = described
        .ok_or(HeaderError::NotABlob)
        .and_then(|described| BlobHeader::parse(first)?.agrees(&described));
    agrees.map_err(|error| {
        tracing::warn!(%address, %error, "a blob's header is not the one its manifest describes");
        GateReject::EnvelopeMismatch("blob_header")
    })
}

/// The first bytes of the blob at `address`, or `None` when the store does not hold it.
pub(super) async fn read(
    context: &UploadContext,
    address: &ContentAddress,
) -> Result<Option<Vec<u8>>, BlobError> {
    context.blobs().read_at(address, 0, HEADER_LEN).await
}

#[cfg(test)]
mod tests;

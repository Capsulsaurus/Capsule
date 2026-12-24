//! Which blobs a `replace` may name: only those its uploader sent for that asset.
//!
//! A `replace` manifest names its original and its metadata blob by address, and an address is not
//! a proof of anything: whoever has seen a manifest or a feed entry knows the addresses in it. So
//! that the store holds the bytes says nothing about who may make them part of an asset. If it
//! did, an account that knows the address of somebody else's ciphertext could name it as its own
//! original, read it back after losing access, and keep it past a takedown (#1785).
//!
//! The evidence is what this server wrote itself: a blob the asset already holds, or a custody
//! receipt, which every finalization issues in the transaction that accepts the bytes. A session
//! would say the same and expires; a receipt does not.

use crate::attestation::AttestationContext;
use crate::blob::ContentAddress;
use crate::index::AssetIndex;
use crate::store::{AssetId, StoreError, UserId};

/// Whether `uploader` may name `address` as a blob of `asset`: the asset holds it already, or
/// `uploader` finalized those bytes for this very asset.
///
/// A refusal must read as an absent member does, so a caller asks this **before** the store and
/// says nothing about which of the two it was.
///
/// # Errors
///
/// The index's or the receipt log's own failure. Neither is an answer, so the caller refuses.
pub async fn sent_for_asset(
    index: &dyn AssetIndex,
    attestation: &AttestationContext,
    uploader: &UserId,
    asset: &AssetId,
    address: &ContentAddress,
) -> Result<bool, StoreError> {
    let held = index
        .read(asset)
        .await?
        .is_some_and(|row| row.blobs.iter().any(|blob| &blob.address == address));
    if held {
        return Ok(true);
    }
    let sent = attestation
        .receipts_for_asset(asset)
        .await?
        .iter()
        .any(|receipt| {
            receipt.core.uploaded_by_user == uploader.as_str()
                && receipt.core.ciphertext_hash.to_hex() == address.as_str()
        });
    if !sent {
        tracing::info!(%uploader, %asset, %address, "a replace named a blob its uploader never sent for this asset");
    }
    Ok(sent)
}

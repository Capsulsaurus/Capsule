//! The repeated-nonce check: a manifest may not name a second file under a key and nonce its asset
//! has already used ([Encryption — Re-keying on Rewrite], [Risk Register — Nonce prefix reuse]).
//!
//! A file key is derived from the album key, the asset's id and a 7-byte prefix, and the prefix is
//! also the nonce. Two different ciphertexts of one asset under one epoch and one prefix are
//! therefore two plaintexts under one key and nonce, which breaks both. A writer refuses the
//! prefixes it knows of. Two devices that have not seen each other's writes cannot, and the server
//! is the one party that sees both, with no key.
//!
//! It detects and does not contain: the bytes have arrived. What the refusal buys is that the
//! manifest is not published, the writer learns of it and seals again under a fresh prefix, and
//! the operator has an `ERROR` line about a random source that repeats itself.
//!
//! What was used is read from the asset's own signed chain, so there is no second record of it to
//! keep, to rebuild or to disagree. A chain is as long as the asset's edits, and only an upload of
//! a `create` or `replace` manifest walks it. Derivatives are not covered: the server stores their
//! manifests unread.
//!
//! [Encryption — Re-keying on Rewrite]: https://github.com/Capsulsaurus/Capsule/blob/master/capsule-docs/src/content/docs/design/cryptography/encryption.md#re-keying-on-rewrite
//! [Risk Register — Nonce prefix reuse]: https://github.com/Capsulsaurus/Capsule/blob/master/capsule-docs/src/content/docs/design/threat-model/risks.md#nonce-prefix-reuse

use capsule_core::crypto::provenance::ManifestCore;

use super::UploadContext;
use super::finalize::FinalizeFailure;
use crate::store::{AssetId, BlobRole};

/// Whether `held` and `offered`, two manifests of one asset, put two files under one key and nonce.
/// The same file again is a repeat of the same sealing and is not.
fn reuses(held: &ManifestCore, offered: &ManifestCore) -> bool {
    held.amk_version == offered.amk_version
        && held.nonce_prefix == offered.nonce_prefix
        && held.ciphertext_hash != offered.ciphertext_hash
}

/// Refuse `offered` when a manifest `asset` already holds, the current one or a superseded one,
/// used its epoch and nonce prefix for another file.
pub(super) async fn check(
    context: &UploadContext,
    asset: &AssetId,
    offered: &ManifestCore,
) -> Result<(), FinalizeFailure> {
    let row = context.index().read(asset).await.map_err(|error| {
        tracing::error!(%asset, %error, "the asset's chain could not be read for its nonces");
        FinalizeFailure::Unavailable(error.to_string())
    })?;
    let Some(row) = row else { return Ok(()) };
    let current = row
        .blobs
        .iter()
        .filter(|blob| blob.role == BlobRole::Provenance)
        .map(|blob| &blob.address);
    for address in current.chain(&row.superseded) {
        let held = crate::ledger::manifest::read(context.blobs(), address)
            .await
            .map_err(|error| {
                tracing::error!(%asset, manifest = %address, %error, "a manifest could not be read for its nonce");
                FinalizeFailure::Unavailable(error.to_string())
            })?;
        let Some(Ok(held)) = held else {
            // The scrub reports the damage. A chain with a gap is still checked as far as it goes.
            tracing::error!(%asset, manifest = %address, "a manifest of the chain cannot be read; its nonce goes unchecked");
            continue;
        };
        if reuses(&held.core, offered) {
            tracing::error!(
                %asset,
                amk_version = offered.amk_version.0,
                nonce_prefix = hex_of(&offered.nonce_prefix),
                held = %held.core.ciphertext_hash,
                offered = %offered.ciphertext_hash,
                device = %offered.created_by_device,
                client = %offered.client_version,
                "nonce reuse: a manifest puts a second file under a key and nonce already used"
            );
            return Err(FinalizeFailure::NonceReused);
        }
    }
    Ok(())
}

fn hex_of(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

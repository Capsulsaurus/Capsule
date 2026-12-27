//! The single-shot blob: one AEAD call over a small record that is always fetched whole. Used for
//! the encrypted sidecar, the album and stack label records, and a share link's metadata record.
//!
//! ```text
//! +-------------------------+-----------------------------------+----------------+
//! | header (56, kind 2)     | ciphertext (variable)             | tag (16 bytes) |
//! +-------------------------+-----------------------------------+----------------+
//! ```
//!
//! The [header](super::header) carries the nonce and is the associated data. The content address a
//! manifest commits to covers the whole byte string. SSoT: [Cryptography — Encryption § Metadata
//! Blob Wire Format].
//!
//! [Cryptography — Encryption § Metadata Blob Wire Format]: https://docs/design/cryptography/encryption/#metadata-blob-wire-format

use super::header::{BlobHeader, BlobKind, HEADER_LEN, HeaderError};
use crate::crypto::hash::{self, Hash32};
use crate::crypto::{CryptoError, rng};

/// Length of the per-blob AES-256-GCM nonce (fresh CSPRNG draw per seal).
pub const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
/// The most a payload that is sealed and opened whole may hold, sealed: 16 MiB. A sidecar or a
/// document is a few KiB. A payload that needs more uses STREAM.
pub const MAX_BLOB_LEN: usize = 16 * 1024 * 1024;
/// The most plaintext such a payload may hold.
pub const MAX_BLOB_PLAINTEXT_LEN: usize = MAX_BLOB_LEN - MIN_BLOB_LEN;
/// Minimum valid blob length: header + empty ciphertext + tag.
pub const MIN_BLOB_LEN: usize = HEADER_LEN + TAG_LEN;

/// Seal `plaintext` as a single-shot blob under `content_key`, which comes from the album epoch
/// `key_epoch` or, for [`NO_EPOCH`](super::NO_EPOCH), from no album key. A fresh nonce is drawn.
///
/// Writers that fold the nonce into a derived key go through
/// [`super::rekey::seal_metadata_blob`].
pub fn seal_blob(
    content_key: &[u8; 32],
    key_epoch: u32,
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let nonce = rng::random_array::<NONCE_LEN>();
    seal_blob_with_nonce(content_key, key_epoch, nonce, plaintext)
}

/// [`seal_blob`] with an explicit `nonce`, so a metadata-blob writer can fold that same
/// nonce into the derived key's salt before sealing (the salt depends on the nonce). The blob is
/// opened again before it is returned; one that does not open is [`CryptoError::SealedBad`]. A
/// `plaintext` over [`MAX_BLOB_PLAINTEXT_LEN`] is [`CryptoError::TooLarge`].
pub(super) fn seal_blob_with_nonce(
    content_key: &[u8; 32],
    key_epoch: u32,
    nonce: [u8; NONCE_LEN],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    check_plaintext_len(plaintext)?;
    let header = BlobHeader::new(BlobKind::SingleShot, content_key, key_epoch, nonce);
    let cipher = header
        .cipher(content_key)
        .expect("a header commits to the key it was built from");
    let sealed = cipher.seal(&nonce, plaintext);
    let mut out = Vec::with_capacity(HEADER_LEN + sealed.len());
    out.extend_from_slice(&cipher.header);
    out.extend_from_slice(&sealed);
    if open_blob(content_key, &out).as_deref() != Ok(plaintext) {
        tracing::error!("a blob just sealed does not open to its plaintext; the write stops");
        return Err(CryptoError::SealedBad);
    }
    Ok(out)
}

/// Refuse a `plaintext` whose sealed form no reader would open.
pub fn check_plaintext_len(plaintext: &[u8]) -> Result<(), CryptoError> {
    check_len(plaintext.len(), MAX_BLOB_PLAINTEXT_LEN)
}

/// [`CryptoError::TooLarge`] when `len` is over `limit`.
fn check_len(len: usize, limit: usize) -> Result<(), CryptoError> {
    if len > limit {
        return Err(CryptoError::TooLarge { len, limit });
    }
    Ok(())
}

/// The 12-byte nonce a single-shot blob carries in its header, needed to re-derive its key before
/// opening. `None` when `wire` does not begin with the header of one.
pub fn blob_nonce(wire: &[u8]) -> Option<[u8; NONCE_LEN]> {
    let header = BlobHeader::parse(wire).ok()?;
    (header.kind == BlobKind::SingleShot).then_some(header.nonce)
}

/// The key commitment `wire`'s header carries, which the manifest that names it mirrors. `None` when
/// `wire` does not begin with a header.
pub fn blob_commitment(wire: &[u8]) -> Option<Hash32> {
    BlobHeader::parse(wire).ok().map(|header| header.commitment)
}

/// Open a single-shot blob under `content_key`. The header and the commitment are checked first,
/// so a blob sealed under another key is never decrypted. One over [`MAX_BLOB_LEN`] is refused
/// before its plaintext is allocated.
///
/// # Errors
///
/// [`CryptoError::Header`] when the header refuses it, [`CryptoError::TooLarge`] when it is over the
/// bound, [`CryptoError::Auth`] when the tag refuses it.
pub fn open_blob(content_key: &[u8; 32], wire: &[u8]) -> Result<Vec<u8>, CryptoError> {
    // The header first: what this build does not know may have a larger bound, and the blob is then
    // kept for a newer build rather than called its author's mistake.
    let header = BlobHeader::parse(wire)?;
    check_len(wire.len(), MAX_BLOB_LEN)?;
    if header.kind != BlobKind::SingleShot {
        return Err(HeaderError::Disagrees("kind").into());
    }
    header
        .cipher(content_key)?
        .open(&header.nonce, &wire[HEADER_LEN..])
        .ok_or(CryptoError::Auth("metadata blob authentication failed"))
}

/// The content address of a blob: SHA-256 over all of its bytes, header included. This is the
/// value the manifest commits to.
pub fn blob_ciphertext_hash(wire: &[u8]) -> Hash32 {
    hash::hash_bytes(wire)
}

#[cfg(test)]
mod tests;

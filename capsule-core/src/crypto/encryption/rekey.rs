//! The writers that seal under an album key. Each draws the nonce itself, folds it into the key's
//! salt, and refuses a draw this id has already used, so no `(key, nonce)` pair seals twice.
//!
//! A [`replace`] keeps a file's `file_id` and can land in the same epoch as the bytes it
//! supersedes; a `metadata-update` keeps a blob's id. With the nonce in the salt
//! ([`Amk::derive_file_key`], [`Amk::derive_blob_key`]) identical plaintext under the same id and
//! epoch still gets another key and another ciphertext.
//!
//! [`Spent`] is what the writer remembers. A caller fills it from the id's signed history, which
//! names every sealing's key commitment. The commitment is a function of key and nonce, so an equal
//! one is exactly a repeated pair. The same history gives the count that bounds how often one id
//! is sealed under one album key.
//!
//! What was sealed is opened again before it is returned. SSoT: [Encryption § Re-keying on
//! Rewrite].
//!
//! [`replace`]: https://docs/design/cryptography/encryption/#re-keying-on-rewrite
//! [Encryption § Re-keying on Rewrite]: https://docs/design/cryptography/encryption/#re-keying-on-rewrite

use std::collections::HashSet;
use std::io::{Read, Write};

use thiserror::Error;
use uuid::Uuid;

use super::blob::{NONCE_LEN, blob_nonce, check_plaintext_len, open_blob, seal_blob_with_nonce};
use super::header::{BlobHeader, BlobKind};
use super::stream::{AssetEncryption, NONCE_PREFIX_LEN, StreamError, StreamId, seal_stream};
use crate::crypto::hash::Hash32;
use crate::crypto::keys::{Amk, AmkVersion, DocKind};
use crate::crypto::{CryptoError, rng};

/// How often one file id may be sealed under one album key: its original, its derivatives and
/// every rewrite of them. Two devices that do not see each other's draws then repeat a 7-byte
/// prefix with a chance of about 2^-33.
pub const MAX_FILE_SEALS: usize = 4096;
/// How often one asset's metadata may be sealed under one album key. The nonce has 12 bytes, so the
/// same chance is about 2^-57.
pub const MAX_METADATA_SEALS: usize = 1 << 20;

/// A repeated draw is redrawn this often. By chance it does not happen once.
const MAX_DRAWS: usize = 8;

/// Every sealing one id has had, by the commitment each one's header carries, and the epoch the
/// next is made in.
#[derive(Debug, Clone)]
pub struct Spent {
    epoch: AmkVersion,
    commitments: HashSet<Hash32>,
    /// Those made under `epoch`'s key.
    seals: usize,
}

impl Spent {
    /// The history of an id nothing was sealed for, about to be sealed under `epoch`'s key.
    #[must_use]
    pub fn new(epoch: AmkVersion) -> Self {
        Self {
            epoch,
            commitments: HashSet::new(),
            seals: 0,
        }
    }

    /// Record a sealing made in `epoch`. One recorded already, as when a later manifest repeats an
    /// unchanged file, counts once.
    pub fn add(&mut self, epoch: AmkVersion, commitment: Hash32) {
        if self.commitments.insert(commitment) && epoch == self.epoch {
            self.seals += 1;
        }
    }

    /// Draw until the key and header are ones this id has not had. Refuses an id already sealed
    /// `bound` times.
    fn draw<const N: usize>(
        &mut self,
        bound: usize,
        mut random: impl FnMut() -> [u8; N],
        derive: impl Fn(&[u8; N]) -> ([u8; 32], BlobHeader),
    ) -> Result<([u8; 32], [u8; N]), CryptoError> {
        if self.seals >= bound {
            tracing::warn!(
                epoch = self.epoch.0,
                seals = self.seals,
                "seal bound reached"
            );
            return Err(CryptoError::SealBound { seals: self.seals });
        }
        for attempt in 0..MAX_DRAWS {
            let nonce = random();
            let (key, header) = derive(&nonce);
            if !self.commitments.contains(&header.commitment) {
                self.add(self.epoch, header.commitment);
                return Ok((key, nonce));
            }
            tracing::warn!(
                attempt,
                "drew a nonce this id has already used; drawing again"
            );
        }
        tracing::error!(
            "{MAX_DRAWS} draws in a row were already used: the random source is broken"
        );
        Err(CryptoError::NonceReuse)
    }

    fn draw_file(
        &mut self,
        amk: &Amk,
        file_id: &Uuid,
        random: impl FnMut() -> [u8; NONCE_PREFIX_LEN],
    ) -> Result<([u8; 32], StreamId), CryptoError> {
        let key_epoch = self.epoch.0;
        let (file_key, nonce_prefix) = self.draw(MAX_FILE_SEALS, random, |prefix| {
            let key = amk.derive_file_key(file_id, prefix);
            (key, BlobHeader::stream(&key, key_epoch, prefix))
        })?;
        let id = StreamId {
            key_epoch,
            nonce_prefix,
        };
        Ok((file_key, id))
    }
}

/// Seal `plaintext` as a file of `file_id` under `amk`, which is of `spent`'s epoch. Returns the
/// metadata, the ciphertext and the file key, and records the sealing in `spent`.
pub fn encrypt_asset_rekey(
    amk: &Amk,
    file_id: &Uuid,
    plaintext: &[u8],
    spent: &mut Spent,
) -> Result<(AssetEncryption, Vec<u8>, [u8; 32]), CryptoError> {
    let mut ciphertext = Vec::new();
    match encrypt_asset_rekey_stream(amk, file_id, plaintext, &mut ciphertext, spent) {
        Ok(sealed) => Ok((sealed.encryption, ciphertext, sealed.file_key)),
        Err(RekeyStreamError::Crypto(error)) => Err(error),
        // A slice reader and a `Vec` writer cannot fail, so what is left is the check.
        Err(RekeyStreamError::Stream(_)) => Err(CryptoError::SealedBad),
    }
}

/// Why a streaming write failed: a refusal, or the reader, the writer or the check.
#[derive(Debug, Error)]
pub enum RekeyStreamError {
    /// Refused ([`CryptoError::NonceReuse`], [`CryptoError::SealBound`]) before any byte is read.
    #[error(transparent)]
    Crypto(#[from] CryptoError),
    /// The plaintext reader or the ciphertext writer failed part-way, or a sealed chunk did not
    /// open.
    #[error(transparent)]
    Stream(#[from] StreamError),
}

/// A file sealed under a freshly drawn prefix.
#[derive(Debug)]
pub struct Rekeyed {
    /// What the manifest signs.
    pub encryption: AssetEncryption,
    /// The file key.
    pub file_key: [u8; 32],
    /// SHA-256 of the plaintext the sealed bytes opened to. A caller that hashes its source
    /// compares the two before it signs.
    pub opened: Hash32,
}

/// [`encrypt_asset_rekey`] from a reader to a writer, one STREAM chunk at a time, so neither side is
/// ever whole in memory.
///
/// This is how an original of any size is imported: the writer may be [`std::io::sink`],
/// since the ciphertext is re-derivable from the plaintext and the recorded prefix.
pub fn encrypt_asset_rekey_stream<R: Read, W: Write>(
    amk: &Amk,
    file_id: &Uuid,
    reader: R,
    writer: W,
    spent: &mut Spent,
) -> Result<Rekeyed, RekeyStreamError> {
    let random = rng::random_array::<NONCE_PREFIX_LEN>;
    let (file_key, id) = spent.draw_file(amk, file_id, random)?;
    let (encryption, opened) = seal_stream(&file_key, id, reader, writer)?;
    Ok(Rekeyed {
        encryption,
        file_key,
        opened,
    })
}

/// Seal `plaintext` (a canonical CBOR sidecar) into the metadata blob of `blob_id` under `amk`,
/// which is of `spent`'s epoch. Returns the wire bytes and the blob key, and records the sealing in
/// `spent`. A plaintext over the bound a reader opens is [`CryptoError::TooLarge`], and spends
/// nothing.
pub fn seal_metadata_blob(
    amk: &Amk,
    blob_id: &Uuid,
    plaintext: &[u8],
    spent: &mut Spent,
) -> Result<(Vec<u8>, [u8; 32]), CryptoError> {
    check_plaintext_len(plaintext)?;
    let epoch = spent.epoch;
    let random = rng::random_array::<NONCE_LEN>;
    let (key, nonce) = spent.draw(MAX_METADATA_SEALS, random, |nonce| {
        let key = amk.derive_blob_key(blob_id, nonce);
        let header = BlobHeader::new(BlobKind::SingleShot, &key, epoch.0, *nonce);
        (key, header)
    })?;
    Ok((seal_blob_with_nonce(&key, epoch.0, nonce, plaintext)?, key))
}

/// Seal a signed document's `plaintext` under `amk`, in the metadata-blob wire format with a
/// fresh nonce, keyed by its `kind` and id.
///
/// # Errors
///
/// [`CryptoError::TooLarge`] for a plaintext over the bound a reader opens.
pub fn seal_document(
    amk: &Amk,
    epoch: AmkVersion,
    kind: DocKind,
    doc_id: &Uuid,
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let nonce = rng::random_array::<NONCE_LEN>();
    let key = amk.derive_doc_key(kind, doc_id, &nonce);
    seal_blob_with_nonce(&key, epoch.0, nonce, plaintext)
}

/// Open a document sealed by [`seal_document`] as the same `kind` and id.
///
/// # Errors
///
/// [`CryptoError::Malformed`] when `wire` is no single-shot blob, [`CryptoError::TooLarge`] when it
/// is over the bound, [`CryptoError::Header`] when it was sealed under another key, as another kind
/// or for another id, and [`CryptoError::Auth`] when it was altered.
pub fn open_document(
    amk: &Amk,
    kind: DocKind,
    doc_id: &Uuid,
    wire: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let nonce = blob_nonce(wire).ok_or(CryptoError::Malformed("sealed document is not a blob"))?;
    open_blob(&amk.derive_doc_key(kind, doc_id, &nonce), wire)
}

#[cfg(test)]
mod tests;

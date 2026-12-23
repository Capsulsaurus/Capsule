//! The 56-byte header every blob begins with, and the key commitment in it (SSoT:
//! [Cryptography — Encryption § Blob Header]).
//!
//! A header is a deterministic function of the content key `K`, the kind, the suite, the key
//! epoch and the nonce. Its first 24 bytes salt two derivations from `K`: the AES key, and the
//! commitment that lets a reader tell a wrong key from a damaged blob before it decrypts. The
//! whole header is the associated data of every AEAD call over the blob.
//!
//! A key envelope ([`seal_key_envelope`](super::seal_key_envelope)) is not a blob and has none.
//!
//! [Cryptography — Encryption § Blob Header]: https://docs/design/cryptography/encryption/#blob-header

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use subtle::ConstantTimeEq;
use thiserror::Error;

use super::blob::NONCE_LEN;
use super::stream::NONCE_PREFIX_LEN;
use crate::crypto::hash::Hash32;
use crate::crypto::kdf;
use crate::crypto::label::Label;
use crate::crypto::primitives::{CRYPTO_SUITE_ID, SuiteId};

/// Bytes of the header.
pub const HEADER_LEN: usize = 56;
/// The four bytes every blob begins with. The first is not ASCII, so no text file has them.
pub const BLOB_MAGIC: [u8; 4] = [0x89, b'C', b'P', b'B'];
/// The version of the header, of the chunk size and of the associated data.
pub const BLOB_FORMAT_VERSION: u8 = 1;
/// The `key_epoch` of a blob whose key does not come from an album master key.
pub const NO_EPOCH: u32 = 0;

/// Bytes before the commitment, which salt the derivations from the content key.
const SALT_LEN: usize = 24;

/// Which construction a blob uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobKind {
    /// Chunks under the STREAM construction: a file.
    Stream,
    /// One AEAD call: a small record that is always fetched whole.
    SingleShot,
}

impl BlobKind {
    const fn code(self) -> u8 {
        match self {
            Self::Stream => 1,
            Self::SingleShot => 2,
        }
    }
}

/// Why a header was refused, in the order the tests are made. None of them decrypts anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum HeaderError {
    /// The bytes do not begin as a blob does, or end inside the header.
    #[error("not a Capsule blob")]
    NotABlob,
    /// A version, kind or suite this build does not implement.
    #[error("unsupported blob {field}: {value:#x}")]
    Unsupported {
        /// Which field.
        field: &'static str,
        /// What it holds.
        value: u16,
    },
    /// The header is well-formed and is not the one its signed manifest describes, or a reserved
    /// byte is set.
    #[error("the blob header's {0} is not what its record says")]
    Disagrees(&'static str),
    /// The key in hand is not the one the blob was sealed under.
    #[error("the blob was sealed under another key")]
    WrongKey,
}

/// A parsed or freshly built blob header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobHeader {
    /// The construction.
    pub kind: BlobKind,
    /// The primitives the blob was sealed with.
    pub suite: SuiteId,
    /// The `amk_version` its key is derived from, or [`NO_EPOCH`].
    pub key_epoch: u32,
    /// The GCM nonce, or a STREAM nonce prefix followed by zeros.
    pub nonce: [u8; NONCE_LEN],
    /// The commitment to the content key.
    pub commitment: Hash32,
}

/// The AEAD of one blob: the key derived for its header, and the header as associated data.
pub(super) struct BlobCipher {
    aead: Aes256Gcm,
    pub(super) header: [u8; HEADER_LEN],
    pub(super) commitment: Hash32,
}

impl BlobCipher {
    pub(super) fn aead(&self) -> &Aes256Gcm {
        &self.aead
    }

    pub(super) fn seal(&self, nonce: &[u8; NONCE_LEN], plaintext: &[u8]) -> Vec<u8> {
        let payload = Payload {
            msg: plaintext,
            aad: &self.header,
        };
        self.aead
            .encrypt(Nonce::from_slice(nonce), payload)
            .expect("AES-256-GCM seals any message a blob holds")
    }

    /// The plaintext, or `None` when the tag does not verify.
    pub(super) fn open(&self, nonce: &[u8; NONCE_LEN], sealed: &[u8]) -> Option<Vec<u8>> {
        let payload = Payload {
            msg: sealed,
            aad: &self.header,
        };
        self.aead.decrypt(Nonce::from_slice(nonce), payload).ok()
    }
}

impl BlobHeader {
    /// The header of the blob that `content_key` seals under these values.
    #[must_use]
    pub fn new(
        kind: BlobKind,
        content_key: &[u8; 32],
        key_epoch: u32,
        nonce: [u8; NONCE_LEN],
    ) -> Self {
        let mut header = Self {
            kind,
            suite: SuiteId::from_u16(CRYPTO_SUITE_ID).expect("the current suite is known"),
            key_epoch,
            nonce,
            commitment: Hash32([0; 32]),
        };
        header.commitment = header.commitment_of(content_key);
        header
    }

    /// [`new`](Self::new) for a STREAM blob, whose nonce field holds the prefix.
    #[must_use]
    pub fn stream(content_key: &[u8; 32], key_epoch: u32, prefix: &[u8; NONCE_PREFIX_LEN]) -> Self {
        let mut nonce = [0; NONCE_LEN];
        nonce[..NONCE_PREFIX_LEN].copy_from_slice(prefix);
        Self::new(BlobKind::Stream, content_key, key_epoch, nonce)
    }

    /// The bytes that salt the derivations: everything before the commitment.
    fn salt(&self) -> [u8; SALT_LEN] {
        let mut out = [0; SALT_LEN];
        out[..4].copy_from_slice(&BLOB_MAGIC);
        out[4] = BLOB_FORMAT_VERSION;
        out[5] = self.kind.code();
        out[6..8].copy_from_slice(&self.suite.as_u16().to_be_bytes());
        out[8..12].copy_from_slice(&self.key_epoch.to_be_bytes());
        out[12..].copy_from_slice(&self.nonce);
        out
    }

    fn commitment_of(&self, content_key: &[u8; 32]) -> Hash32 {
        Hash32(kdf::derive_key32(
            content_key,
            &self.salt(),
            Label::BlobCommit,
        ))
    }

    /// The header as the blob holds it.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; HEADER_LEN] {
        let mut out = [0; HEADER_LEN];
        out[..SALT_LEN].copy_from_slice(&self.salt());
        out[SALT_LEN..].copy_from_slice(&self.commitment.0);
        out
    }

    /// Read the header `blob` begins with. The bytes after it are not looked at.
    ///
    /// # Errors
    ///
    /// The first test that fails, in the order of [`HeaderError`].
    pub fn parse(blob: &[u8]) -> Result<Self, HeaderError> {
        let head: &[u8; HEADER_LEN] = blob
            .first_chunk()
            .filter(|head| head.starts_with(&BLOB_MAGIC))
            .ok_or(HeaderError::NotABlob)?;
        let unsupported = |field, value| HeaderError::Unsupported { field, value };
        if head[4] != BLOB_FORMAT_VERSION {
            return Err(unsupported("format version", head[4].into()));
        }
        let kind = match head[5] {
            1 => BlobKind::Stream,
            2 => BlobKind::SingleShot,
            other => return Err(unsupported("kind", other.into())),
        };
        let suite = u16::from_be_bytes([head[6], head[7]]);
        let suite = SuiteId::from_u16(suite).ok_or_else(|| unsupported("crypto suite", suite))?;
        let mut nonce = [0; NONCE_LEN];
        nonce.copy_from_slice(&head[12..SALT_LEN]);
        if kind == BlobKind::Stream && nonce[NONCE_PREFIX_LEN..] != [0; 5] {
            return Err(HeaderError::Disagrees("reserved nonce bytes"));
        }
        let mut commitment = [0; 32];
        commitment.copy_from_slice(&head[SALT_LEN..]);
        Ok(Self {
            kind,
            suite,
            key_epoch: u32::from_be_bytes([head[8], head[9], head[10], head[11]]),
            nonce,
            commitment: Hash32(commitment),
        })
    }

    /// Whether this is the header a signed record describes, compared without a key.
    ///
    /// # Errors
    ///
    /// [`HeaderError::Disagrees`] naming the first field that differs.
    pub fn agrees(&self, described: &DescribedBlob) -> Result<(), HeaderError> {
        let differs = |field| Err(HeaderError::Disagrees(field));
        if self.kind != described.kind {
            return differs("kind");
        }
        if self.suite.as_u16() != described.suite {
            return differs("crypto suite");
        }
        if self.key_epoch != described.key_epoch {
            return differs("key epoch");
        }
        if described
            .nonce_prefix
            .is_some_and(|prefix| self.nonce[..NONCE_PREFIX_LEN] != prefix)
        {
            return differs("nonce prefix");
        }
        if self.commitment != described.commitment {
            return differs("key commitment");
        }
        Ok(())
    }

    /// The AEAD that seals or opens this blob under `content_key`.
    ///
    /// # Errors
    ///
    /// [`HeaderError::WrongKey`] when the header does not commit to `content_key`. The comparison
    /// takes the same time wherever they differ, and nothing is decrypted after a mismatch.
    pub(super) fn cipher(&self, content_key: &[u8; 32]) -> Result<BlobCipher, HeaderError> {
        let committed = self.commitment_of(content_key);
        if !bool::from(committed.0.ct_eq(&self.commitment.0)) {
            return Err(HeaderError::WrongKey);
        }
        let key = zeroize::Zeroizing::new(kdf::derive_key32(
            content_key,
            &self.salt(),
            Label::BlobAead,
        ));
        Ok(BlobCipher {
            aead: Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key.as_slice())),
            header: self.to_bytes(),
            commitment: self.commitment,
        })
    }
}

/// What a signed record says the header of a blob it names must hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DescribedBlob {
    /// The construction.
    pub kind: BlobKind,
    /// The record's `crypto_suite_id`.
    pub suite: u16,
    /// The epoch its key is derived from, or [`NO_EPOCH`].
    pub key_epoch: u32,
    /// The STREAM nonce prefix. A single-shot blob's nonce is in no record.
    pub nonce_prefix: Option<[u8; NONCE_PREFIX_LEN]>,
    /// The mirrored commitment.
    pub commitment: Hash32,
}

#[cfg(test)]
mod tests;

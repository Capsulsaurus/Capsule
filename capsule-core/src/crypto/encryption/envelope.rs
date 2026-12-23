//! Key envelopes: a key sealed for a record that names what opens it. SSoT: [Cryptography —
//! Encryption § Key Envelopes].
//!
//! An envelope is a field of a signed or server-held record and never a blob, so it has no blob
//! header. Two wraps use this layout: the file key of a guest's drop, under the KEM secret, and the
//! scope of a share link, under its fragment secret.
//!
//! ```text
//! crypto_suite_id (2, big-endian) | nonce (12) | AES-256-GCM(plaintext) | tag (16)
//! ```
//!
//! [Cryptography — Encryption § Key Envelopes]: https://docs/design/cryptography/encryption/#key-envelopes

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};

use super::blob::NONCE_LEN;
use crate::crypto::primitives::{CRYPTO_SUITE_ID, SuiteId};
use crate::crypto::{CryptoError, rng};

const SUITE_LEN: usize = 2;
const TAG_LEN: usize = 16;

/// Seal `plaintext` as an envelope under `key`, which seals nothing else, with a fresh nonce.
pub fn seal_key_envelope(key: &[u8; 32], plaintext: &[u8]) -> Vec<u8> {
    seal_key_envelope_with_nonce(key, rng::random_array::<NONCE_LEN>(), plaintext)
}

/// [`seal_key_envelope`] with an explicit `nonce`, for a seal that has to be reproduced.
pub(crate) fn seal_key_envelope_with_nonce(
    key: &[u8; 32],
    nonce: [u8; NONCE_LEN],
    plaintext: &[u8],
) -> Vec<u8> {
    let sealed = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key))
        .encrypt(Nonce::from_slice(&nonce), plaintext)
        .expect("AES-256-GCM seal is infallible for a valid key/nonce");
    let mut out = Vec::with_capacity(SUITE_LEN + NONCE_LEN + sealed.len());
    out.extend_from_slice(&CRYPTO_SUITE_ID.to_be_bytes());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    out
}

/// Open an envelope under `key`.
///
/// # Errors
///
/// [`CryptoError::Malformed`] when it is too short, [`CryptoError::UnknownSuite`] before anything
/// is decrypted, [`CryptoError::Auth`] for another key or altered bytes.
pub fn open_key_envelope(key: &[u8; 32], envelope: &[u8]) -> Result<Vec<u8>, CryptoError> {
    if envelope.len() < SUITE_LEN + NONCE_LEN + TAG_LEN {
        return Err(CryptoError::Malformed("key envelope shorter than minimum"));
    }
    let suite = u16::from_be_bytes([envelope[0], envelope[1]]);
    if SuiteId::from_u16(suite).is_none() {
        return Err(CryptoError::UnknownSuite(suite));
    }
    let (nonce, sealed) = envelope[SUITE_LEN..].split_at(NONCE_LEN);
    Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key))
        .decrypt(Nonce::from_slice(nonce), sealed)
        .map_err(|_| CryptoError::Auth("key envelope authentication failed"))
}

#[cfg(test)]
mod tests;

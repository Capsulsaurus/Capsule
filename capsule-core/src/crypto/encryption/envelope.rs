//! The key envelope: a small secret sealed under a wrapping key that some other construction
//! established — a KEM's shared secret (a guest drop's file key) or a link's secret (a share
//! link's scope). Not a blob: it has no content address and is always inside a record.
//!
//! ```text
//! +---------------------+------------------+---------------------------+----------------+
//! | crypto_suite_id (2) | nonce (12 bytes) | ciphertext (variable)     | tag (16 bytes) |
//! | big-endian u16      | fresh CSPRNG     | AES-256-GCM(plaintext)    | GCM tag        |
//! +---------------------+------------------+---------------------------+----------------+
//! ```
//!
//! The suite is the associated data, so nobody without the key can make a reader take the bytes
//! for another suite's. What the secret belongs to is bound by the caller, in the salt the
//! wrapping key is derived with. SSoT: [Encryption § Key Envelopes].
//!
//! [Encryption § Key Envelopes]: https://docs/design/cryptography/encryption/#key-envelopes

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use zeroize::Zeroizing;

use crate::crypto::primitives::{CRYPTO_SUITE_ID, SuiteId};
use crate::crypto::{CryptoError, rng};

const SUITE_LEN: usize = 2;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

/// How many bytes an envelope is longer than the secret in it.
pub const KEY_ENVELOPE_OVERHEAD: usize = SUITE_LEN + NONCE_LEN + TAG_LEN;

/// Seal `plaintext` under `key`, which must be a wrapping key derived for this one secret.
pub fn seal_key_envelope(key: &[u8; 32], plaintext: &[u8]) -> Vec<u8> {
    seal_key_envelope_with_nonce(key, rng::random_array::<NONCE_LEN>(), plaintext)
}

/// [`seal_key_envelope`] with an explicit `nonce`, for a seal that has to be reproduced.
pub(crate) fn seal_key_envelope_with_nonce(
    key: &[u8; 32],
    nonce: [u8; NONCE_LEN],
    plaintext: &[u8],
) -> Vec<u8> {
    let suite = CRYPTO_SUITE_ID.to_be_bytes();
    let sealed = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key))
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad: &suite,
            },
        )
        .expect("AES-256-GCM seal is infallible for a valid key/nonce");
    [&suite[..], &nonce, &sealed].concat()
}

/// Open an envelope under `key`. An unknown suite is refused before anything is decrypted.
///
/// # Errors
///
/// [`CryptoError::Malformed`] for one too short to be an envelope, [`CryptoError::UnknownSuite`],
/// and [`CryptoError::Auth`] for a wrong key or any altered byte, the suite included.
pub fn open_key_envelope(
    key: &[u8; 32],
    envelope: &[u8],
) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    if envelope.len() < KEY_ENVELOPE_OVERHEAD {
        return Err(CryptoError::Malformed("key envelope shorter than minimum"));
    }
    let (suite, rest) = envelope.split_at(SUITE_LEN);
    let id = u16::from_be_bytes([suite[0], suite[1]]);
    if SuiteId::from_u16(id).is_none() {
        return Err(CryptoError::UnknownSuite(id));
    }
    let (nonce, sealed) = rest.split_at(NONCE_LEN);
    Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key))
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: sealed,
                aad: suite,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| CryptoError::Auth("key envelope authentication failed"))
}

#[cfg(test)]
mod tests;

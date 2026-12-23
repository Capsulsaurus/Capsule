//! HKDF-SHA512 key derivation (SSoT: [Cryptography — Primitives § Key Derivation]).
//!
//! SHA-512 is the one KDF hash in use, not a wider margin over SHA-256:
//! inputs and outputs are 32 bytes, so a quantum search costs ~2^128 either way. Every
//! derivation includes a versioned `info` label ([`Label`]) and a
//! scope-unique salt (`album_id`, `file_id`, `blob_id`) — salts are never reused across
//! scopes. The 512-bit output is truncated to 32 bytes for AES-256 keys.
//!
//! [Cryptography — Primitives § Key Derivation]: https://docs/design/cryptography/primitives/#key-derivation

use hkdf::Hkdf;
use sha2::Sha512;

use super::label::Label;

/// HKDF-SHA512 extract-then-expand, producing `out_len` bytes.
///
/// `out_len` must be ≤ 255 × 64 (the HKDF-SHA512 ceiling), which every Capsule
/// derivation satisfies; an out-of-range request is a programming error and panics.
pub fn hkdf_sha512(ikm: &[u8], salt: &[u8], info: Label, out_len: usize) -> Vec<u8> {
    let hk = Hkdf::<Sha512>::new(Some(salt), ikm);
    let mut okm = vec![0u8; out_len];
    hk.expand(info.as_bytes(), &mut okm)
        .expect("HKDF-SHA512 output length within bounds");
    okm
}

/// Derive a 32-byte (AES-256) key. The canonical derivation for file and metadata-blob keys.
pub fn derive_key32(ikm: &[u8], salt: &[u8], info: Label) -> [u8; 32] {
    let okm = zeroize::Zeroizing::new(hkdf_sha512(ikm, salt, info, 32));
    let mut key = [0u8; 32];
    key.copy_from_slice(&okm);
    key
}

#[cfg(test)]
mod tests;

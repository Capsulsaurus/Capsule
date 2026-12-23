//! A server's attestation-key history, and the signature that lets a client follow it (SSoT:
//! [Federation — Server Identity and Key Rotation]).
//!
//! A server signs custody receipts under its attestation key and publishes every key it has
//! signed with. The record is public and unauthenticated, so whoever can alter it could append a
//! key of their own and forge receipts. Each key after the first therefore carries its
//! predecessor's signature over the server's origin, the new key and its start time. A client
//! that pinned one key follows the rest one verified link at a time.
//!
//! The server and the client share this definition: a signed structure defined at both ends stops
//! verifying the day either copy gains a field.
//!
//! [Federation — Server Identity and Key Rotation]: https://docs/design/federation/#server-identity-and-key-rotation

use serde::Serialize;
use serde_bytes::ByteBuf;

use crate::cbor;
use crate::crypto::CryptoError;
use crate::crypto::hash::{Hash32, hash_bytes};
use crate::crypto::keys::{HybridSignature, HybridVerifyingKey, Signer};
use crate::crypto::signed_kind::SignedKind;

/// The schema version every succession signs.
pub const ATTESTATION_SUCCESSION_VERSION: &str = "attestation-key-succession/v1";

/// The fingerprint a receipt's `server_key_id` names a key by.
pub fn attestation_key_id(key: &HybridVerifyingKey) -> Hash32 {
    hash_bytes(&cbor::to_canonical_vec(key).expect("a verifying key serializes"))
}

/// What a predecessor signs.
#[derive(Serialize)]
struct SuccessionCore<'a> {
    version: &'static str,
    server_id: &'a str,
    key_id: Hash32,
    public: ByteBuf,
    active_from: &'a str,
}

fn signed_bytes(server_id: &str, successor: &HybridVerifyingKey, active_from: &str) -> Vec<u8> {
    cbor::to_canonical_vec(&SuccessionCore {
        version: ATTESTATION_SUCCESSION_VERSION,
        server_id,
        key_id: attestation_key_id(successor),
        public: ByteBuf::from(successor.to_bytes()),
        active_from,
    })
    .expect("a succession serializes")
}

/// Sign `successor` in as the key `server_id` uses from `active_from`, under its predecessor.
///
/// # Errors
///
/// [`CryptoError`] when the predecessor's signer fails.
pub fn sign_succession(
    predecessor: &dyn Signer,
    server_id: &str,
    successor: &HybridVerifyingKey,
    active_from: &str,
) -> Result<HybridSignature, CryptoError> {
    predecessor.sign(
        SignedKind::AttestationKeySuccession,
        &signed_bytes(server_id, successor, active_from),
    )
}

/// One published key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttestationKeyEntry {
    /// The public half.
    pub key: HybridVerifyingKey,
    /// When it began signing, exactly as published: the predecessor signed this text.
    pub active_from: String,
    /// The predecessor's signature, or `None` on the first key and on one no predecessor signed.
    pub succession: Option<HybridSignature>,
}

/// The history a server publishes, oldest key first.
///
/// As fetched, and so untrusted: [`follows`](Self::follows) says which link holds, and a client
/// decides what to pin from the key it already trusts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttestationKeyHistory {
    /// The origin the record names, which every succession is bound to.
    pub server_id: String,
    /// The keys, oldest first.
    pub keys: Vec<AttestationKeyEntry>,
}

impl AttestationKeyHistory {
    /// Whether the key at `index` carries a valid succession by the key published before it.
    pub fn follows(&self, index: usize) -> bool {
        let Some((before, entry)) = index
            .checked_sub(1)
            .and_then(|before| Some((self.keys.get(before)?, self.keys.get(index)?)))
        else {
            return false;
        };
        entry.succession.as_ref().is_some_and(|signature| {
            before.key.verify(
                SignedKind::AttestationKeySuccession,
                &signed_bytes(&self.server_id, &entry.key, &entry.active_from),
                signature,
            )
        })
    }
}

#[cfg(test)]
mod tests;

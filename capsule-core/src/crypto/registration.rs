//! The proof that whoever registers an account holds the identity key it is anchored to (SSoT:
//! [Authentication — The Identity Anchor](https://docs/design/authentication/#the-identity-anchor)).
//!
//! The server and the client share this definition, for the reason [`crate::crypto::revoke`]
//! gives.

use serde::Serialize;

use crate::cbor;
use crate::crypto::CryptoError;
use crate::crypto::keys::{HybridSignature, HybridSigningKey, HybridVerifyingKey};
use crate::crypto::signed_kind::SignedKind;

/// What an identity key signs to register.
#[derive(Serialize)]
struct RegistrationCore<'a> {
    address: &'a str,
    server_id: &'a str,
}

fn signed_bytes(server_id: &str, address: &str) -> Vec<u8> {
    cbor::to_canonical_vec(&RegistrationCore {
        address: address.trim(),
        server_id,
    })
    .expect("a registration statement serializes")
}

/// An identity public key, and its signature over the address and the server it registers at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationProof {
    /// The public half of the account's user identity key.
    pub identity_key: HybridVerifyingKey,
    /// What it signed.
    pub signature: HybridSignature,
}

impl RegistrationProof {
    /// Sign the registration of `address` at the server that publishes itself as `server_id`.
    #[must_use]
    pub fn sign(identity_key: &HybridSigningKey, server_id: &str, address: &str) -> Self {
        Self {
            identity_key: identity_key.verifying_key(),
            signature: identity_key
                .sign(SignedKind::Registration, &signed_bytes(server_id, address)),
        }
    }

    /// Read the two halves as they travel.
    ///
    /// # Errors
    ///
    /// [`CryptoError`] when either is not the encoding of a hybrid key or signature.
    pub fn from_bytes(identity_key: &[u8], signature: &[u8]) -> Result<Self, CryptoError> {
        Ok(Self {
            identity_key: HybridVerifyingKey::from_bytes(identity_key)?,
            signature: HybridSignature::from_bytes(signature)?,
        })
    }

    /// Whether the key signed for `address` at `server_id`. Whitespace around an address is no
    /// part of it. Any other difference of spelling is another address.
    #[must_use]
    pub fn verify(&self, server_id: &str, address: &str) -> bool {
        self.identity_key.verify(
            SignedKind::Registration,
            &signed_bytes(server_id, address),
            &self.signature,
        )
    }
}

#[cfg(test)]
mod tests;

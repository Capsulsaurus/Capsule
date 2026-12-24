//! The proof with which a library that began offline asks its server to use the account id it
//! already signs under (SSoT:
//! [Authentication — Adopting a Library's Id](https://docs/design/authentication/#adopting-a-librarys-id)).

use serde::Serialize;
use uuid::Uuid;

use crate::cbor;
use crate::crypto::CryptoError;
use crate::crypto::keys::{HybridSignature, HybridSigningKey, HybridVerifyingKey};
use crate::crypto::signed_kind::SignedKind;

/// What an identity key signs to move an account to another id.
#[derive(Serialize)]
struct AccountIdCore<'a> {
    from: Uuid,
    server_id: &'a str,
    to: Uuid,
}

fn signed_bytes(server_id: &str, from: Uuid, to: Uuid) -> Vec<u8> {
    cbor::to_canonical_vec(&AccountIdCore {
        from,
        server_id,
        to,
    })
    .expect("an account id statement serializes")
}

/// An identity public key, and its signature over the id an account has, the id it is to have
/// and the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountIdProof {
    /// The public half of the account's user identity key.
    pub identity_key: HybridVerifyingKey,
    /// What it signed.
    pub signature: HybridSignature,
}

impl AccountIdProof {
    /// Sign the move of account `from` to the id `to` at the server that publishes itself as
    /// `server_id`.
    #[must_use]
    pub fn sign(identity_key: &HybridSigningKey, server_id: &str, from: Uuid, to: Uuid) -> Self {
        Self {
            identity_key: identity_key.verifying_key(),
            signature: identity_key.sign(SignedKind::AccountId, &signed_bytes(server_id, from, to)),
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

    /// Whether the key signed this move at this server.
    #[must_use]
    pub fn verify(&self, server_id: &str, from: Uuid, to: Uuid) -> bool {
        self.identity_key.verify(
            SignedKind::AccountId,
            &signed_bytes(server_id, from, to),
            &self.signature,
        )
    }
}

#[cfg(test)]
mod tests;

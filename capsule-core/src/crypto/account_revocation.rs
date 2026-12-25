//! The certificate that ends an account for good (SSoT: [Cryptography — Keys § User Identity
//! Keys]).
//!
//! An owner who lost the recovery secret cannot replace a stolen identity key. What is left is to
//! say, under that key, that nobody should accept anything new from the account. The certificate
//! names no reason and no successor: whoever has the stolen key could name one too, so a reader who
//! took it would be led to the thief.
//!
//! [Cryptography — Keys § User Identity Keys]: https://docs/design/cryptography/keys/#user-identity-keys-user-iks

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::keys::{HybridSignature, HybridSigningKey, HybridVerifyingKey};
use super::signed_kind::SignedKind;
use crate::cbor;

/// What the certificate says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevocationCore {
    /// The account.
    pub user_id: Uuid,
    /// When its owner ended it, by their device's clock, RFC 3339. For a person to read: nothing
    /// is decided by it.
    pub revoked_at: String,
}

/// A signed statement that an account is ended. There is no statement that takes it back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountRevocation {
    /// What is signed.
    pub core: RevocationCore,
    /// The account's identity key's.
    pub signature: HybridSignature,
}

impl RevocationCore {
    /// Sign with the account's identity key.
    ///
    /// # Panics
    ///
    /// Never: an id and a string always encode.
    #[must_use]
    pub fn sign(self, identity: &HybridSigningKey) -> AccountRevocation {
        let signature = identity.sign(SignedKind::AccountRevocation, &self.signed_bytes());
        AccountRevocation {
            core: self,
            signature,
        }
    }

    fn signed_bytes(&self) -> Vec<u8> {
        cbor::to_canonical_vec(self).expect("a revocation core encodes")
    }
}

impl AccountRevocation {
    /// Whether this ends the account `user_id`, whose identity key the reader knows to be
    /// `identity`.
    #[must_use]
    pub fn verify(&self, user_id: Uuid, identity: &HybridVerifyingKey) -> bool {
        self.core.user_id == user_id
            && identity.verify(
                SignedKind::AccountRevocation,
                &self.core.signed_bytes(),
                &self.signature,
            )
    }
}

#[cfg(test)]
mod tests;

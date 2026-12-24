//! What a guest sends to pass an upload link's passphrase (SSoT: [Web Upload] W2).
//!
//! The link record holds `verifier = Argon2id(passphrase, salt)`. The guest derives the same value
//! and never sends it: it sends a MAC keyed by it, over the link, the guest's clock and a nonce,
//!
//! ```text
//! HMAC-SHA-256(verifier, "capsule/drop-passphrase-proof/v1" || 0x00
//!                        || opaque_id (16) || sent_at (u64, big-endian) || nonce (16))
//! ```
//!
//! so what an observer captures is one use, for one link, inside a few minutes. The server owes
//! the freshness check and the memory of nonces; this module owes the bytes, to the browser, the
//! server and a native client alike.
//!
//! [Web Upload]: https://docs/design/web-upload/#security-contract

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use super::OPAQUE_ID_LEN;
use crate::crypto::label::Label;
use crate::crypto::rng;

/// Length of a proof's nonce.
pub const PROOF_NONCE_LEN: usize = 16;
/// Length of a proof's MAC.
pub const PROOF_MAC_LEN: usize = 32;

/// One proof that its maker knows a link's passphrase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassphraseProof {
    /// When the guest made it, by the guest's clock, in seconds since the Unix epoch.
    pub sent_at: u64,
    /// A value the guest never uses twice.
    pub nonce: [u8; PROOF_NONCE_LEN],
    /// The MAC.
    pub mac: [u8; PROOF_MAC_LEN],
}

impl PassphraseProof {
    /// A fresh proof for the link `opaque_id`, made at `sent_at` by whoever holds `verifier`.
    #[must_use]
    pub fn new(verifier: &[u8; 32], opaque_id: &[u8; OPAQUE_ID_LEN], sent_at: u64) -> Self {
        Self::with_nonce(verifier, opaque_id, sent_at, rng::random_array())
    }

    /// [`new`](Self::new) with an explicit `nonce`, for a proof that has to be reproduced.
    #[must_use]
    pub fn with_nonce(
        verifier: &[u8; 32],
        opaque_id: &[u8; OPAQUE_ID_LEN],
        sent_at: u64,
        nonce: [u8; PROOF_NONCE_LEN],
    ) -> Self {
        let mac = keyed(verifier, opaque_id, sent_at, &nonce)
            .finalize()
            .into_bytes()
            .into();
        Self {
            sent_at,
            nonce,
            mac,
        }
    }

    /// Whether this proof was made for `opaque_id` by a holder of `verifier`, in constant time.
    ///
    /// Says nothing about freshness: the caller also checks [`sent_at`](Self::sent_at) against
    /// its clock and refuses a [`nonce`](Self::nonce) it has seen.
    #[must_use]
    pub fn verify(&self, verifier: &[u8; 32], opaque_id: &[u8; OPAQUE_ID_LEN]) -> bool {
        keyed(verifier, opaque_id, self.sent_at, &self.nonce)
            .verify_slice(&self.mac)
            .is_ok()
    }
}

/// The MAC over a proof's message, ready to finish or to compare.
fn keyed(
    verifier: &[u8; 32],
    opaque_id: &[u8; OPAQUE_ID_LEN],
    sent_at: u64,
    nonce: &[u8; PROOF_NONCE_LEN],
) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(verifier).expect("HMAC takes a key of any length");
    mac.update(Label::DropPassphraseProof.as_bytes());
    mac.update(&[0]);
    mac.update(opaque_id);
    mac.update(&sent_at.to_be_bytes());
    mac.update(nonce);
    mac
}

#[cfg(test)]
mod tests;

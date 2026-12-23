//! The master-key proof that authorizes a global sign-out (SSoT:
//! [Authentication — Explicit Revocation](https://docs/design/authentication/#explicit-revocation)).
//!
//! # The asymmetry this exists to create
//!
//! Revoking one session is authenticated by any live session token. Revoking *every* session is
//! not, and deliberately: an attacker holding a stolen token could otherwise invoke "log out of
//! all devices" and lock the legitimate user out of every device they own. Gating the global
//! revoke on a signature by the account's identity key means a stolen token can revoke only
//! itself — it cannot escalate a theft into a denial of service.
//!
//! # Why both ends are here
//!
//! The server verifies this proof and a client produces it, so it is a two-ended format — and a
//! two-ended format defined twice is one edit away from a signature that stops verifying. This
//! is the same reasoning that moved the custody receipt into [`crate::crypto::receipts`].
//!
//! The IK signs several things, and a bare challenge is a short opaque string. The proof is one of
//! the [`SignedKind::RevokeAll`] kind, so a signature given for it is not one over anything else of
//! that shape, nor the reverse.

use crate::crypto::keys::{HybridSignature, HybridSigningKey, HybridVerifyingKey};
use crate::crypto::signed_kind::SignedKind;

/// The revoke-all proof for `challenge`, under the account's identity key.
///
/// The challenge is a single-use, server-issued, high-entropy token; it carries the freshness
/// and the account binding.
#[must_use]
pub fn sign_revoke_all_proof(identity_key: &HybridSigningKey, challenge: &str) -> HybridSignature {
    identity_key.sign(SignedKind::RevokeAll, challenge.as_bytes())
}

/// Whether `signature` is a valid revoke-all proof for `challenge` under `identity_key`.
///
/// `identity_key` is the account's **anchor** — the identity public key its published device
/// directory verifies under — not a key the request supplied. A proof checked against
/// a caller-supplied key proves only that the caller can sign, which is not a fact about the
/// account.
#[must_use]
pub fn verify_revoke_all_proof(
    identity_key: &HybridVerifyingKey,
    challenge: &str,
    signature: &HybridSignature,
) -> bool {
    identity_key.verify(SignedKind::RevokeAll, challenge.as_bytes(), signature)
}

#[cfg(test)]
mod tests;

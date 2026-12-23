//! The signing seam (SSoT: [Cryptography — Devices § Device Keys]).
//!
//! Every data-plane signature flows through [`Signer`] rather than a concrete
//! [`HybridSigningKey`], so a **hardware-bound** device signing key can be dropped in without
//! touching the call sites that build manifests and backup artifacts. The design binds only
//! the *device* signing key (DSK) to hardware; the user IK and per-epoch write-tier keys are
//! software, and [`HybridSigningKey`] is their [`Signer`] implementation here.
//!
//! Signing is **fallible** because a hardware element can refuse (the user cancels a
//! biometric, the element is unavailable). The software implementation never returns `Err`.
//! The hardware-backed implementation lands with [hardware-bound key storage] (`SLICES.md`).
//!
//! [Cryptography — Devices § Device Keys]: https://docs/design/cryptography/devices/#device-keys
//! [hardware-bound key storage]: https://docs/design/cryptography/keys/

use super::hybrid_sig::{HybridSignature, HybridSigningKey, HybridVerifyingKey};
use crate::crypto::CryptoError;
use crate::crypto::signed_kind::SignedKind;

/// Produces hybrid signatures over an object of a stated kind and exposes the matching public key.
///
/// This is the abstraction the device signing key (DSK) is consumed through. Keeping it
/// object-safe (`&dyn Signer`) lets a software key and a Secure Enclave / StrongBox / TPM
/// backend be used interchangeably at every signing site. `Send + Sync` so a `Box<dyn Signer>`
/// can live inside the (`Mutex`-shared) `Workspace`.
pub trait Signer: Send + Sync {
    /// Sign `signed` as an object of `kind`, producing both signature halves (Ed25519 ‖
    /// ML-DSA-65) over [`SignedKind::message`].
    ///
    /// Returns [`CryptoError`] only for a backend that can fail (hardware); the software
    /// [`HybridSigningKey`] implementation is infallible.
    fn sign(&self, kind: SignedKind, signed: &[u8]) -> Result<HybridSignature, CryptoError>;

    /// The hybrid public key both halves of [`sign`](Self::sign) verify against.
    fn verifying_key(&self) -> HybridVerifyingKey;
}

/// The software signer: an in-memory hybrid key. Its `sign` never fails.
impl Signer for HybridSigningKey {
    fn sign(&self, kind: SignedKind, signed: &[u8]) -> Result<HybridSignature, CryptoError> {
        Ok(HybridSigningKey::sign(self, kind, signed))
    }

    fn verifying_key(&self) -> HybridVerifyingKey {
        HybridSigningKey::verifying_key(self)
    }
}

#[cfg(test)]
mod tests;

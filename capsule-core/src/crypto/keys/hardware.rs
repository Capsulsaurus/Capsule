//! Hardware-bound device signing (SSoT: [Cryptography — Devices § Device Keys]).
//!
//! The design binds the device signing key (DSK) to a per-platform secure element — Secure
//! Enclave (iOS), StrongBox (Android), TPM (desktop) — so the private key never leaves
//! hardware. No shipping secure element holds ML-DSA-65 keys, so only the **classical** Ed25519
//! half lives in hardware; the post-quantum ML-DSA-65 half stays software-sealed under the
//! master key. A hybrid signature is therefore composed from a hardware-produced Ed25519
//! signature and a software-produced ML-DSA-65 signature.
//!
//! [`HardwareSigner`] is the seam native code implements — a plain Rust trait here, reached from
//! Swift/Kotlin through the `capsule_sdk` namespace's `FfiHardwareSigner` foreign trait, which
//! adapts to it one call per method. [`HardwareBackedSigner`]
//! adapts it to [`Signer`]. The per-platform round-trip + non-exportability harness is owned by
//! the design (`keys.md` Validation); the in-process contract is exercised here against a mock.
//!
//! [Cryptography — Devices § Device Keys]: https://docs/design/cryptography/devices/#device-keys

use std::sync::Arc;

use ml_dsa::{B32, Keypair as _, MlDsa65, Signer as _, SigningKey as MlSigningKey};

use super::hybrid_sig::{HybridSignature, HybridVerifyingKey};
use super::signer::Signer;
use crate::crypto::CryptoError;
use crate::crypto::signed_kind::SignedKind;

/// The per-platform hardware secure element, implemented by native code (Swift/Kotlin) behind the
/// `capsule_sdk` namespace's `FfiHardwareSigner` foreign trait. Rust calls *into* it to enroll a
/// non-exportable Ed25519 key and to sign with it; the ML-DSA-65 half is handled in Rust.
pub trait HardwareSigner: Send + Sync {
    /// Generate (or bind to) the hardware Ed25519 keypair for `key_alias`, returning its
    /// 32-byte public key. Idempotent per alias.
    fn enroll(&self, key_alias: String) -> Result<Vec<u8>, HardwareSignerError>;

    /// The 32-byte Ed25519 public key for an already-enrolled `key_alias`.
    fn classical_public_key(&self, key_alias: String) -> Result<Vec<u8>, HardwareSignerError>;

    /// Produce a 64-byte Ed25519 signature over `msg` with the hardware key for `key_alias`.
    fn sign_classical(
        &self,
        key_alias: String,
        msg: Vec<u8>,
    ) -> Result<Vec<u8>, HardwareSignerError>;

    /// Non-exportability assertion: a conforming element MUST refuse to reveal the private
    /// bytes, returning [`HardwareSignerError::Exportable`] if they can be read. This drives the
    /// per-platform smoke test (`keys.md` Validation).
    fn assert_non_exportable(&self, key_alias: String) -> Result<(), HardwareSignerError>;
}

/// The per-platform hardware **key-agreement** element — the ECDH analogue of
/// [`HardwareSigner`], implemented by native code (Swift/Kotlin) behind the `capsule_sdk`
/// namespace's `FfiHardwareKeyAgreement` foreign trait. It backs the hardware-bound classical half of the device **encryption** key (DEK):
/// shipping secure elements expose **ECDH-P256** (Secure Enclave `P256.KeyAgreement`, StrongBox
/// ECDH, TPM 2.0 ECDH), so the DEK's X25519 half of [the X-Wing KEM](super::DekKeypair) is replaced by a
/// hardware-held P-256 static key while the ML-KEM-768 half stays software-sealed. The element
/// holds the P-256 private key and performs the ECDH so it never leaves hardware; Rust drives the
/// ML-KEM half and the hybrid combiner (SSoT: [Cryptography — Devices § Device Keys]).
///
/// [Cryptography — Devices § Device Keys]: https://docs/design/cryptography/devices/#device-keys
pub trait HardwareKeyAgreement: Send + Sync {
    /// Generate (or bind to) the hardware P-256 key-agreement keypair for `key_alias`, returning
    /// its public key as **uncompressed SEC1 / x9.63** (`0x04‖x‖y`, 65 bytes — the form Secure
    /// Enclave and StrongBox emit). Idempotent per alias.
    fn enroll(&self, key_alias: String) -> Result<Vec<u8>, HardwareSignerError>;

    /// The uncompressed-SEC1 P-256 public key for an already-enrolled `key_alias`.
    fn public_key(&self, key_alias: String) -> Result<Vec<u8>, HardwareSignerError>;

    /// Perform ECDH against `peer_public` (the sender's ephemeral P-256 public key, uncompressed
    /// SEC1) with the hardware key for `key_alias`, returning the **raw 32-byte shared secret**
    /// (the big-endian x-coordinate of the ECDH point — CryptoKit's `SharedSecret` /
    /// `SecKeyCopyKeyExchangeResult`, before any KDF). The Rust side folds it into the hybrid
    /// combiner; no KDF is applied inside the element.
    fn key_agreement(
        &self,
        key_alias: String,
        peer_public: Vec<u8>,
    ) -> Result<Vec<u8>, HardwareSignerError>;

    /// Non-exportability assertion (mirrors [`HardwareSigner::assert_non_exportable`]): a
    /// conforming element MUST refuse to reveal the private bytes, returning
    /// [`HardwareSignerError::Exportable`] if they can be read.
    fn assert_non_exportable(&self, key_alias: String) -> Result<(), HardwareSignerError>;
}

/// Failure surfaced by a [`HardwareSigner`] or [`HardwareKeyAgreement`] backend.
#[derive(Debug, thiserror::Error)]
pub enum HardwareSignerError {
    /// The user cancelled the biometric / the element refused authentication.
    #[error("hardware authentication cancelled")]
    AuthCancelled,
    /// No secure element is available on this device.
    #[error("hardware secure element unavailable")]
    Unavailable,
    /// No key exists for the requested alias.
    #[error("hardware key not found")]
    NotFound,
    /// The private key was readable — non-exportability is violated (a failure).
    #[error("hardware private key is exportable")]
    Exportable,
    /// Any other backend error.
    #[error("hardware backend error: {0}")]
    Backend(String),
}

/// Adapts a [`HardwareSigner`] to [`Signer`]: the Ed25519 half is produced in hardware, the
/// ML-DSA-65 half in software from the sealed `ξ` seed, and the two are combined into a
/// [`HybridSignature`].
pub struct HardwareBackedSigner {
    hardware: Arc<dyn HardwareSigner>,
    key_alias: String,
    ml: MlSigningKey<MlDsa65>,
    verifying_key: HybridVerifyingKey,
}

impl HardwareBackedSigner {
    /// Enroll the device key: ensure the hardware Ed25519 key exists (returning its public
    /// half) and build the published hybrid verifying key from it plus the software ML-DSA-65
    /// public key derived from `ml_seed` (the `ξ` half of the sealed DSK seed).
    pub fn enroll(
        hardware: Arc<dyn HardwareSigner>,
        key_alias: String,
        ml_seed: &[u8; 32],
    ) -> Result<Self, CryptoError> {
        let ed_public = hardware
            .enroll(key_alias.clone())
            .map_err(|_| CryptoError::Key("hardware key enrollment failed"))?;
        if ed_public.len() != 32 {
            return Err(CryptoError::Malformed(
                "hardware Ed25519 public key must be 32 bytes",
            ));
        }
        let seed =
            B32::try_from(&ml_seed[..]).map_err(|_| CryptoError::Malformed("bad ML-DSA seed"))?;
        let ml = MlSigningKey::<MlDsa65>::from_seed(&seed);

        let mut vk_bytes = ed_public;
        vk_bytes.extend_from_slice(ml.verifying_key().encode().as_slice());
        let verifying_key = HybridVerifyingKey::from_bytes(&vk_bytes)?;

        Ok(Self {
            hardware,
            key_alias,
            ml,
            verifying_key,
        })
    }
}

impl Signer for HardwareBackedSigner {
    fn sign(&self, kind: SignedKind, signed: &[u8]) -> Result<HybridSignature, CryptoError> {
        let msg = kind.message(signed);
        let ed = self
            .hardware
            .sign_classical(self.key_alias.clone(), msg.clone())
            .map_err(|_| CryptoError::Auth("hardware classical signature failed"))?;
        let ed: [u8; 64] = ed
            .as_slice()
            .try_into()
            .map_err(|_| CryptoError::Malformed("hardware Ed25519 signature must be 64 bytes"))?;
        let ml = self.ml.sign(&msg).encode().to_vec();
        Ok(HybridSignature::from_halves(ed, ml))
    }

    fn verifying_key(&self) -> HybridVerifyingKey {
        self.verifying_key.clone()
    }
}

/// An in-memory stand-in for a secure element. Test-only; a real element keeps the Ed25519 key
/// in hardware. Shared with the lifecycle tests, so it lives outside the `tests` module and is
/// exported under `test-support` for `capsule-library`'s.
#[cfg(any(test, feature = "test-support"))]
pub struct MockHardwareSigner {
    ed: ed25519_dalek::SigningKey,
    exportable: bool,
}

#[cfg(any(test, feature = "test-support"))]
impl MockHardwareSigner {
    /// A mock element over `scalar`/`seed`; `exportable` makes it fail the non-exportability assertion.
    pub fn new(ed_seed: [u8; 32], exportable: bool) -> Self {
        Self {
            ed: ed25519_dalek::SigningKey::from_bytes(&ed_seed),
            exportable,
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl HardwareSigner for MockHardwareSigner {
    fn enroll(&self, alias: String) -> Result<Vec<u8>, HardwareSignerError> {
        self.classical_public_key(alias)
    }
    fn classical_public_key(&self, _alias: String) -> Result<Vec<u8>, HardwareSignerError> {
        Ok(self.ed.verifying_key().to_bytes().to_vec())
    }
    fn sign_classical(&self, _alias: String, msg: Vec<u8>) -> Result<Vec<u8>, HardwareSignerError> {
        use ed25519_dalek::Signer as _;
        Ok(self.ed.sign(&msg).to_bytes().to_vec())
    }
    fn assert_non_exportable(&self, _alias: String) -> Result<(), HardwareSignerError> {
        if self.exportable {
            Err(HardwareSignerError::Exportable)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests;

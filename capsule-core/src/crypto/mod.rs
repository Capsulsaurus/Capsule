//! Capsule's cryptographic data plane.
//!
//! Every primitive identity (hash, KDF, AEAD, signature scheme, suite id) is the
//! single source of truth declared in the design docs under `design/cryptography/`
//! and pinned in code by [`primitives`]. Submodules are layered strictly in
//! dependency order:
//!
//! ```text
//! hash · primitives · label · signed_kind · rng · kdf · pwkdf (foundation, no internal deps)
//!   └─ keys ─ encryption                        (key hierarchy + AEAD)
//!   └─ keys ─ membership                        (the owner-signed album roster)
//!   └─ authority ─┐
//!   └─ provenance ┴─ verify_asset               (the single acknowledgement chokepoint)
//!                    └─ verify_derivative       (its derivative-manifest arm)
//! ```
//!
//! The cryptographic layer is deliberately self-contained and side-effect-free
//! (no network, no global state), so the whole data plane is unit-testable offline
//! against RFC / FIPS known-answer vectors and exhaustive negative cases.

pub mod account_id;
pub mod account_revocation;
pub mod attestation_keys;
pub mod authority;
pub mod encryption;
pub mod escrow_write;
pub mod hand_off;
pub mod hash;
pub mod kdf;
pub mod keys;
pub mod label;
pub mod membership;
pub mod moderation_record;
pub mod primitives;
pub mod provenance;
pub mod pwkdf;
pub mod receipts;
pub mod recovery_key;
pub mod registration;
pub mod revoke;
pub mod rng;
pub mod signed_kind;
pub mod sponsorship;
pub mod storage_attestation;
pub mod upgrade;
pub mod verify_asset;
pub mod verify_derivative;

// Every submodule above is the one public path to its items: none is re-exported here, so a
// type has exactly one name (`crypto::hash::Hash32`, never also `crypto::Hash32`).
use thiserror::Error;

/// Errors surfaced by the cryptographic layer.
///
/// Variants are intentionally coarse and carry a `&'static str` reason code rather
/// than free-form strings, so a rejection is greppable in logs and stable across
/// refactors (see [Threat Model — Validation] structured reason codes).
///
/// [Threat Model — Validation]: https://docs/design/threat-model/validation/
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum CryptoError {
    /// An AEAD open / signature verification failed authentication.
    #[error("authentication failed: {0}")]
    Auth(&'static str),

    /// A structure declared a `crypto_suite_id` this build does not implement.
    #[error("unknown crypto suite id: {0:#06x}")]
    UnknownSuite(u16),

    /// A blob's header is not one the key in hand opens. Nothing was decrypted.
    #[error(transparent)]
    Header(#[from] encryption::HeaderError),

    /// A wire/on-disk structure was malformed (wrong length, bad framing, ...).
    #[error("malformed input: {0}")]
    Malformed(&'static str),

    /// A payload that is held whole in memory is over the size it may have.
    #[error("the payload is {len} bytes; the limit is {limit}")]
    TooLarge {
        /// The payload's size.
        len: usize,
        /// The most it may be.
        limit: usize,
    },

    /// A key could not be derived, decoded, or reconstructed from bytes.
    #[error("key error: {0}")]
    Key(&'static str),

    /// A password derivation was asked for a cost outside the accepted bounds, which the server or
    /// the author of a wrapped secret can cause. It is refused before Argon2id runs, and says
    /// nothing about the passphrase.
    #[error(
        "password derivation cost out of bounds: {mem_kib} KiB, {t_cost} iterations, \
         parallelism {p_cost}"
    )]
    PasswordCost {
        /// The declared memory cost in KiB.
        mem_kib: u32,
        /// The declared iteration count.
        t_cost: u32,
        /// The declared parallelism.
        p_cost: u32,
    },

    /// A writer kept drawing keys and nonces its id has already used. By chance that does not
    /// happen, so the random source is broken (SSoT: [Encryption § Re-keying on Rewrite]).
    ///
    /// [Encryption § Re-keying on Rewrite]: https://docs/design/cryptography/encryption/#re-keying-on-rewrite
    #[error("refusing to reuse a key and nonce: the random source keeps repeating itself")]
    NonceReuse,

    /// One id was sealed under one album key as often as the design allows ([Primitives § Bulk
    /// AEAD]). A new album epoch, or a new id, starts the count again.
    ///
    /// [Primitives § Bulk AEAD]: https://docs/design/cryptography/primitives/#bulk-aead
    #[error(
        "this item was sealed {seals} times under one album key, which is the most allowed; \
         rotate the album's key, or import the file again"
    )]
    SealBound {
        /// How often it was sealed.
        seals: usize,
    },

    /// What was just sealed does not open to what was given. Nothing of it was kept.
    #[error("the sealed bytes do not open to their plaintext")]
    SealedBad,
}

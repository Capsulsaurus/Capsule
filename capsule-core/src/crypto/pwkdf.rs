//! Password-based key wrapping: Argon2id derives a wrapping key from a passphrase /
//! recovery code, which then seals a secret under AES-256-GCM. Used for the master-key
//! escrow and backup wrap key (SSoT: [Cryptography — Primitives § Password-based KDF]).
//!
//! Argon2id runs only at account recovery and device bootstrap — never on a hot path.
//! The cost parameters are recorded **inside** the wrapped blob, so a desktop-wrapped
//! blob unwraps correctly on a phone (slowly) and vice versa, and parameters can be
//! raised over time without a flag day.
//!
//! Whoever serves a wrapped secret chooses the parameters it declares, so both directions hold
//! them to [`Argon2Params::FLOOR`] and [`Argon2Params::CEILING`] before Argon2id runs. The
//! associated data names what the wrap is for ([`WrapPurpose`]) and repeats the parameters and
//! the salt, so a secret wrapped for one use does not open as another.
//!
//! [Cryptography — Primitives § Password-based KDF]: https://docs/design/cryptography/primitives/#password-based-kdf

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use argon2::{Algorithm, Argon2, Params, Version};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::label::Label;
use super::primitives::{Argon2Params, DeviceTier};
use super::{CryptoError, rng};

/// What a password-wrapped secret is for. Authenticated with it, so a wrap opens only for the use
/// it was made for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WrapPurpose {
    /// The master key under the recovery secret, escrowed at the server.
    RecoveryEscrow,
    /// The master key under the library passphrase, in the account file.
    LibraryPassphrase,
    /// A share link's sealed scope under the link's passphrase.
    ShareScope,
}

impl WrapPurpose {
    /// The purpose's versioned label.
    fn label(self) -> Label {
        match self {
            Self::RecoveryEscrow => Label::PasswordWrapEscrow,
            Self::LibraryPassphrase => Label::PasswordWrapLibrary,
            Self::ShareScope => Label::PasswordWrapShare,
        }
    }

    /// `label || mem_kib(4) || t_cost(4) || p_cost(4) || salt(32)`, integers big-endian. Every
    /// field but the label has a fixed length, and no label begins another, so the bytes read one
    /// way only.
    fn associated_data(self, params: Argon2Params, salt: &[u8; 32]) -> Vec<u8> {
        [
            self.label().as_bytes(),
            &params.mem_kib.to_be_bytes(),
            &params.t_cost.to_be_bytes(),
            &params.p_cost.to_be_bytes(),
            salt,
        ]
        .concat()
    }
}

/// Memory below which a cost is a test's and not a weak one: no writer or reader in a shipping
/// build accepts it.
#[cfg(any(test, feature = "test-support"))]
const TEST_COST_KIB: u32 = 16 * 1024;

/// Refuse a cost outside the bounds, before it is paid.
///
/// A test build also admits a token cost, so that a suite does not spend its time in Argon2id.
/// `test-support` rides dev-dependencies only, so no shipping build has the exception.
fn check_cost(p: Argon2Params) -> Result<(), CryptoError> {
    #[cfg(any(test, feature = "test-support"))]
    if p.mem_kib < TEST_COST_KIB {
        return Ok(());
    }
    if p.within_bounds() {
        return Ok(());
    }
    tracing::warn!(
        mem_kib = p.mem_kib,
        t_cost = p.t_cost,
        p_cost = p.p_cost,
        "password derivation refused: the declared cost is out of bounds"
    );
    Err(CryptoError::PasswordCost {
        mem_kib: p.mem_kib,
        t_cost: p.t_cost,
        p_cost: p.p_cost,
    })
}

/// A secret sealed under a passphrase-derived key, self-describing for unwrap.
///
/// The Argon2id parameters and salt travel with the ciphertext so any device can
/// reconstruct the wrapping key from the passphrase alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrappedSecret {
    /// Argon2id memory cost (KiB) used at wrap time.
    pub mem_kib: u32,
    /// Argon2id iteration cost `t`.
    pub t_cost: u32,
    /// Argon2id parallelism `p`.
    pub p_cost: u32,
    /// 32-byte CSPRNG salt for Argon2id.
    pub salt: [u8; 32],
    /// 12-byte AES-256-GCM nonce.
    pub nonce: [u8; 12],
    /// AES-256-GCM ciphertext of the secret (includes the 16-byte tag).
    pub ciphertext: Vec<u8>,
}

impl WrappedSecret {
    fn params(&self) -> Argon2Params {
        Argon2Params {
            mem_kib: self.mem_kib,
            t_cost: self.t_cost,
            p_cost: self.p_cost,
        }
    }

    /// The key that `passphrase` makes with this secret's own salt and cost. Whether it opens the
    /// secret is not looked at.
    ///
    /// # Errors
    ///
    /// [`CryptoError::PasswordCost`] when the declared cost is outside the accepted bounds.
    pub fn unlock_key(&self, passphrase: &[u8]) -> Result<UnlockKey, CryptoError> {
        derive_wrap_key(passphrase, &self.salt, self.params()).map(UnlockKey)
    }
}

/// The key that a passphrase makes for one [`WrappedSecret`]. It opens that one, and none that was
/// wrapped later under the same passphrase, because each has a salt of its own.
///
/// It is as good as the passphrase to whoever has the secret beside it, so it is wiped when it is
/// dropped and never shown.
#[derive(Clone)]
pub struct UnlockKey(Zeroizing<[u8; 32]>);

impl UnlockKey {
    /// The key with these bytes, or `None` when they are not as many as a key has.
    #[must_use]
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Zeroizing::new).map(Self)
    }

    /// The bytes, for the key store of the system and for nothing else.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl std::fmt::Debug for UnlockKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UnlockKey(..)")
    }
}

/// Derive a 32-byte wrapping key from a passphrase and salt via Argon2id. Exposed so the
/// backup artifact can expand one passphrase-derived key into its MANIFEST-HMAC and AMK-ledger
/// subkeys (SSoT: [Backup — Master-Key Escrow]).
///
/// # Errors
///
/// [`CryptoError::PasswordCost`] when `p` is outside the accepted bounds, before any work.
///
/// [Backup — Master-Key Escrow]: https://docs/design/backup-recovery/#master-key-escrow
pub fn derive_wrap_key(
    passphrase: &[u8],
    salt: &[u8],
    p: Argon2Params,
) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    check_cost(p)?;
    let params = Params::new(p.mem_kib, p.t_cost, p.p_cost, Some(32))
        .map_err(|_| CryptoError::Key("invalid Argon2 parameters"))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; 32]);
    argon
        .hash_password_into(passphrase, salt, key.as_mut_slice())
        .map_err(|_| CryptoError::Key("Argon2id derivation failed"))?;
    Ok(key)
}

/// Wrap `secret` under `passphrase` for `purpose`, with explicit Argon2id parameters (recorded
/// in-band).
///
/// # Errors
///
/// [`CryptoError::PasswordCost`] when `params` is outside the accepted bounds.
pub fn wrap_with(
    purpose: WrapPurpose,
    secret: &[u8],
    passphrase: &[u8],
    params: Argon2Params,
) -> Result<WrappedSecret, CryptoError> {
    let salt = rng::random_array::<32>();
    let nonce = rng::random_array::<12>();
    let wrap_key = derive_wrap_key(passphrase, &salt, params)?;
    let cipher = Aes256Gcm::new((&*wrap_key).into());
    let ciphertext = cipher
        .encrypt(
            &nonce.into(),
            Payload {
                msg: secret,
                aad: &purpose.associated_data(params, &salt),
            },
        )
        .map_err(|_| CryptoError::Auth("AES-GCM wrap failed"))?;
    Ok(WrappedSecret {
        mem_kib: params.mem_kib,
        t_cost: params.t_cost,
        p_cost: params.p_cost,
        salt,
        nonce,
        ciphertext,
    })
}

/// Wrap `secret` under `passphrase` for `purpose`, using the canonical parameters for `tier`.
pub fn wrap(
    purpose: WrapPurpose,
    secret: &[u8],
    passphrase: &[u8],
    tier: DeviceTier,
) -> Result<WrappedSecret, CryptoError> {
    wrap_with(purpose, secret, passphrase, tier.params())
}

/// Unwrap a [`WrappedSecret`] made for `purpose`, re-deriving the wrapping key from the in-band
/// parameters.
///
/// # Errors
///
/// [`CryptoError::PasswordCost`] when the declared parameters are outside the accepted bounds,
/// before Argon2id runs, and [`CryptoError::Auth`] on a wrong passphrase, a wrap made for another
/// purpose, or an altered one.
pub fn unwrap(
    purpose: WrapPurpose,
    blob: &WrappedSecret,
    passphrase: &[u8],
) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    unwrap_with_key(purpose, blob, &blob.unlock_key(passphrase)?)
}

/// As [`unwrap`], with the wrapping key itself in place of the passphrase it is derived from.
///
/// # Errors
///
/// As [`unwrap`], with the same bounds on the declared cost although nothing is derived here.
pub fn unwrap_with_key(
    purpose: WrapPurpose,
    blob: &WrappedSecret,
    key: &UnlockKey,
) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    let params = blob.params();
    check_cost(params)?;
    let cipher = Aes256Gcm::new((&*key.0).into());
    cipher
        .decrypt(
            (&blob.nonce).into(),
            Payload {
                msg: blob.ciphertext.as_slice(),
                aad: &purpose.associated_data(params, &blob.salt),
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| CryptoError::Auth("unwrap: wrong passphrase or corrupt blob"))
}

#[cfg(test)]
mod tests;

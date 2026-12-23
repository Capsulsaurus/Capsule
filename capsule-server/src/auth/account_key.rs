//! [`AccountKey`] — the one server secret that protects what the database holds about accounts.
//!
//! # Why it is a key of its own
//!
//! A TOTP secret mints codes forever, and the server needs it back, so it can be sealed but not
//! hashed. Sealed under a key derived from `JWT_ED25519_DER` it would be lost the day the token
//! key is rotated, which is what an operator does after a suspected leak: everybody with an
//! authenticator would be locked out. So the key is `ACCOUNT_SECRET_KEY`, independent of the
//! others (design/authentication.md, T11).
//!
//! # One secret, several keys
//!
//! Each use has a key of its own, derived under its own HKDF label, so a value made for one use
//! verifies for no other. The master is dropped once they are derived.

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::hkdf;
use ring::rand::{SecureRandom as _, SystemRandom};

/// The length of `ACCOUNT_SECRET_KEY`, decoded.
pub const ACCOUNT_KEY_LEN: usize = 32;

/// What every sealed value starts with: the scheme that sealed it.
///
/// A colon is in neither base32 nor base64url, so an unsealed secret written before sealing
/// existed can never be mistaken for a sealed one.
const SEAL_V1: &str = "v1:";

/// HKDF `info` for the key TOTP secrets are sealed under.
const TOTP_SEAL_INFO: &[u8] = b"capsule/account/totp-seal/v1";

/// A sealed value did not open.
///
/// The wrong key, a changed ciphertext, or a value moved from another account's row. Which one is
/// not knowable, and the message says what an operator can act on.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("a sealed value does not open under this server's ACCOUNT_SECRET_KEY")]
pub struct Unsealable;

/// The keys derived from `ACCOUNT_SECRET_KEY`.
pub struct AccountKey {
    totp: LessSafeKey,
    random: SystemRandom,
}

impl fmt::Debug for AccountKey {
    /// Hand-written: every field is key material.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountKey").finish_non_exhaustive()
    }
}

impl AccountKey {
    /// Derive every key from `master`.
    ///
    /// # Panics
    ///
    /// Never for a 32-byte master: HKDF-SHA256 yields 32 bytes for any input, and AES-256 takes
    /// any 32.
    #[must_use]
    pub fn new(master: &[u8; ACCOUNT_KEY_LEN]) -> Self {
        let master = hkdf::Salt::new(hkdf::HKDF_SHA256, &[]).extract(master);
        let totp = UnboundKey::from(
            master
                .expand(&[TOTP_SEAL_INFO], &AES_256_GCM)
                .expect("HKDF-SHA256 yields an AES-256 key"),
        );
        Self {
            totp: LessSafeKey::new(totp),
            random: SystemRandom::new(),
        }
    }

    /// Seal `secret`, bound to `owner`: it opens for no other account.
    ///
    /// # Errors
    ///
    /// [`Unsealable`] when the platform has no randomness to give.
    pub fn seal_totp(&self, owner: &str, secret: &str) -> Result<String, Unsealable> {
        // Random 96-bit nonces under one key are safe for some 2^32 seals; an account seals once
        // per enrolment.
        let mut nonce = [0u8; NONCE_LEN];
        self.random.fill(&mut nonce).map_err(|_| Unsealable)?;
        let mut sealed = secret.as_bytes().to_vec();
        self.totp
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(owner.as_bytes()),
                &mut sealed,
            )
            .map_err(|_| Unsealable)?;
        let mut framed = nonce.to_vec();
        framed.append(&mut sealed);
        Ok(format!("{SEAL_V1}{}", URL_SAFE_NO_PAD.encode(framed)))
    }

    /// Open what [`seal_totp`](Self::seal_totp) made for `owner`.
    ///
    /// # Errors
    ///
    /// [`Unsealable`] for anything this key did not seal for this account, an unsealed secret
    /// included.
    pub fn open_totp(&self, owner: &str, sealed: &str) -> Result<String, Unsealable> {
        let framed = sealed
            .strip_prefix(SEAL_V1)
            .and_then(|body| URL_SAFE_NO_PAD.decode(body).ok())
            .ok_or(Unsealable)?;
        let (nonce, body) = framed.split_at_checked(NONCE_LEN).ok_or(Unsealable)?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| Unsealable)?;
        let mut body = body.to_vec();
        let opened = self
            .totp
            .open_in_place(nonce, Aad::from(owner.as_bytes()), &mut body)
            .map_err(|_| Unsealable)?;
        String::from_utf8(opened.to_vec()).map_err(|_| Unsealable)
    }
}

/// Whether a stored secret is sealed, whatever key it was sealed under.
#[must_use]
pub fn is_sealed(stored: &str) -> bool {
    stored.starts_with(SEAL_V1)
}

#[cfg(test)]
mod tests;

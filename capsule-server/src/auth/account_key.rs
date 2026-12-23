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
use jiff::{SignedDuration, Timestamp};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom as _, SystemRandom};
use ring::{hkdf, hmac};
use uuid::Uuid;

/// The length of `ACCOUNT_SECRET_KEY`, decoded.
pub const ACCOUNT_KEY_LEN: usize = 32;

/// What every sealed value starts with: the scheme that sealed it.
///
/// A colon is in neither base32 nor base64url, so an unsealed secret written before sealing
/// existed can never be mistaken for a sealed one.
const SEAL_V1: &str = "v1:";

/// HKDF `info` for the key TOTP secrets are sealed under.
const TOTP_SEAL_INFO: &[u8] = b"capsule/account/totp-seal/v1";

/// HKDF `info` for the key presented sign-in addresses are hashed under.
const ADDRESS_HASH_INFO: &[u8] = b"capsule/account/address-hash/v1";

/// HKDF `info` for the key sign-in device tokens are authenticated under.
const DEVICE_TOKEN_INFO: &[u8] = b"capsule/account/device-token/v1";

/// How long a sign-in device token is honoured.
pub const DEVICE_TOKEN_TTL: SignedDuration = SignedDuration::from_hours(365 * 24);

/// A sealed value did not open.
///
/// The wrong key, a changed ciphertext, or a value moved from another account's row. Which one is
/// not knowable, and the message says what an operator can act on.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("a sealed value does not open under this server's ACCOUNT_SECRET_KEY")]
pub struct Unsealable;

/// The keyed hash of a presented sign-in address.
///
/// What a failed-sign-in run is counted under and what a device token is bound to. Without the
/// server's key it says nothing about the address, so neither the counter table nor a token does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressHash(String);

impl AddressHash {
    /// A hash this server made, read back from a token it signed.
    pub(super) fn from_claim(claim: String) -> Self {
        Self(claim)
    }

    /// The hash as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The keys derived from `ACCOUNT_SECRET_KEY`.
pub struct AccountKey {
    totp: LessSafeKey,
    addresses: hmac::Key,
    device_tokens: hmac::Key,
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
        let authenticator = |info: &[u8]| {
            hmac::Key::from(
                master
                    .expand(&[info], hmac::HMAC_SHA256)
                    .expect("HKDF-SHA256 yields an HMAC-SHA256 key"),
            )
        };
        Self {
            totp: LessSafeKey::new(totp),
            addresses: authenticator(ADDRESS_HASH_INFO),
            device_tokens: authenticator(DEVICE_TOKEN_INFO),
            random: SystemRandom::new(),
        }
    }

    /// Hash the sign-in address `presented`, exactly as it was presented.
    ///
    /// Not trimmed or folded: the directory compares addresses verbatim, so two spellings are two
    /// addresses here as they are there.
    #[must_use]
    pub fn hash_address(&self, presented: &str) -> AddressHash {
        AddressHash(
            URL_SAFE_NO_PAD.encode(hmac::sign(&self.addresses, presented.as_bytes()).as_ref()),
        )
    }

    /// Mint a token for a device that just signed in to `address` at `at`.
    ///
    /// `{id}.{issued, Unix seconds}.{MAC}`. It is not a credential: it opens nothing, and all it
    /// buys is that a later attempt at the same address is counted against the token and not
    /// against the address (design/authentication.md, L5).
    #[must_use]
    pub fn mint_device_token(&self, address: &AddressHash, at: Timestamp) -> String {
        // Version 4: the token leaves the server, and its id must not say when it was minted. The
        // issue time beside it is for expiry and says no more than the client already knows.
        let body = format!("{}.{}", Uuid::new_v4().simple(), at.as_second());
        let mac = hmac::sign(&self.device_tokens, &device_token_input(&body, address));
        format!("{body}.{}", URL_SAFE_NO_PAD.encode(mac.as_ref()))
    }

    /// The id of `token`, if this server minted it for `address` and it is still honoured at `at`.
    #[must_use]
    pub fn read_device_token(
        &self,
        token: &str,
        address: &AddressHash,
        at: Timestamp,
    ) -> Option<String> {
        let (body, mac) = token.rsplit_once('.')?;
        let mac = URL_SAFE_NO_PAD.decode(mac).ok()?;
        hmac::verify(
            &self.device_tokens,
            &device_token_input(body, address),
            &mac,
        )
        .ok()?;
        let (id, issued) = body.split_once('.')?;
        let issued = Timestamp::from_second(issued.parse().ok()?).ok()?;
        (at < crate::store::deadline(issued, DEVICE_TOKEN_TTL)).then(|| id.to_owned())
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

/// What a device token's MAC covers. No dot-separated body holds a NUL, so the join is unambiguous.
fn device_token_input(body: &str, address: &AddressHash) -> Vec<u8> {
    [body.as_bytes(), b"\0", address.0.as_bytes()].concat()
}

/// Whether a stored secret is sealed, whatever key it was sealed under.
#[must_use]
pub fn is_sealed(stored: &str) -> bool {
    stored.starts_with(SEAL_V1)
}

#[cfg(test)]
mod tests;

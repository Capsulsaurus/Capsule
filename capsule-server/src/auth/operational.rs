//! [`OperationalKey`]: the hybrid key this server signs its everyday traffic with, and the one
//! codec for the tokens signed under it.
//!
//! The key signs session tokens, federation capabilities, and the requests, hints and reports
//! this server sends to a peer. Both halves come from one configured secret: the operator gives a
//! PKCS#8 Ed25519 key, and the ML-DSA-65 seed is derived from its private seed under a
//! [`Label`] of its own. Breaking the Ed25519 public key yields the scalar and not that seed, so
//! it does not yield the ML-DSA half.
//!
//! A signature names its [`SignedKind`], so what is signed as a session token never verifies as a
//! capability or a request.
//!
//! # The token form
//!
//! A token is a compact JWT whose header is one fixed string. The reader compares the header and
//! never chooses an algorithm from it: `alg` in a token is what its sender claims, and a verifier
//! that obeyed it could be talked into a weaker check. The signature is the fixed 64-byte Ed25519
//! half followed by the ML-DSA-65 half, and neither half alone is a signature.

use std::fmt;
use std::sync::LazyLock;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64URL;
use capsule_core::crypto::kdf;
use capsule_core::crypto::keys::{HybridSignature, HybridSigningKey, HybridVerifyingKey};
use capsule_core::crypto::label::Label;
use capsule_core::crypto::signed_kind::SignedKind;
use secrecy::zeroize::Zeroizing;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::tokens::SigningKeyError;

/// The identifier hybrid signatures are published under, and the only `alg` a token may carry.
pub const ALGORITHM: &str = "hybrid-ed25519-mldsa65";

/// The encoded header every token opens with.
static TOKEN_HEADER: LazyLock<String> =
    LazyLock::new(|| BASE64URL.encode(format!(r#"{{"alg":"{ALGORITHM}","typ":"JWT"}}"#)));

/// Where the seed stands in a PKCS#8 Ed25519 key: after the outer sequence, the version and the
/// algorithm, behind the headers of two nested octet strings.
const SEED_HEADER: std::ops::Range<usize> = 12..16;
const SEED: std::ops::Range<usize> = 16..48;

/// This server's operational key.
///
/// `Debug` is hand-written and prints no key material.
#[derive(Clone)]
pub struct OperationalKey {
    signing: HybridSigningKey,
    public: Vec<u8>,
}

impl fmt::Debug for OperationalKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OperationalKey(<redacted>)")
    }
}

/// A presented token did not verify, or its claims are not the ones expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TokenRefusal {
    /// Not three segments under the one header this server writes.
    #[error("the token is not in the one accepted form")]
    Form,
    /// One of the two halves of the signature does not verify, or is missing.
    #[error("the token's signature does not verify")]
    Signature,
    /// The signed claims are not the expected ones.
    #[error("the token's claims are not the expected ones")]
    Claims,
}

impl OperationalKey {
    /// The key of the operator's PKCS#8 Ed25519 document.
    ///
    /// Both PKCS#8 versions load: version 1, which `openssl genpkey` writes, carries no public
    /// half, and it is derived here anyway. `ring` parses the document, and the seed read from it
    /// has to give the public key `ring` derived.
    ///
    /// # Errors
    ///
    /// Returns [`SigningKeyError`] if `pkcs8_der` is not a readable Ed25519 private key.
    pub fn from_pkcs8(pkcs8_der: &[u8]) -> Result<Self, SigningKeyError> {
        use ring::signature::KeyPair as _;

        let refused = |detail: String| SigningKeyError { detail };
        let pair = ring::signature::Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8_der)
            .map_err(|error| refused(error.to_string()))?;
        let seed = (pkcs8_der.get(SEED_HEADER) == Some(&[0x04, 0x22, 0x04, 0x20][..]))
            .then(|| pkcs8_der.get(SEED))
            .flatten()
            .and_then(|seed| <[u8; 32]>::try_from(seed).ok())
            .map(Zeroizing::new)
            .ok_or_else(|| refused("the private key is not where PKCS#8 puts it".to_owned()))?;
        let key = Self::from_seed(&seed);
        if !key.public.starts_with(pair.public_key().as_ref()) {
            return Err(refused(
                "the private key does not give its own public key".to_owned(),
            ));
        }
        Ok(key)
    }

    /// The key whose Ed25519 half has `seed`, and whose ML-DSA-65 half is derived from it.
    #[must_use]
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        let ml_seed = Zeroizing::new(kdf::derive_key32(seed, &[], Label::ServerOperationalMlDsa));
        let signing = HybridSigningKey::from_seed_bytes(seed, &ml_seed);
        let public = signing.verifying_key().to_bytes();
        Self { signing, public }
    }

    /// The public key, as `server-info` publishes it: 32 bytes of Ed25519, then ML-DSA-65.
    #[must_use]
    pub fn public_key(&self) -> &[u8] {
        &self.public
    }

    /// The key a peer verifies under.
    #[must_use]
    pub fn verifying_key(&self) -> HybridVerifyingKey {
        self.signing.verifying_key()
    }

    /// Both halves over `signed` as `kind`. Deterministic: the same input gives the same bytes.
    #[must_use]
    pub fn sign(&self, kind: SignedKind, signed: &[u8]) -> HybridSignature {
        self.signing.sign(kind, signed)
    }

    /// A token of `claims`, signed as `kind`.
    ///
    /// # Errors
    ///
    /// Returns the encoder's error, which claims made of strings and integers never cause.
    pub fn sign_token(
        &self,
        kind: SignedKind,
        claims: &impl Serialize,
    ) -> Result<String, serde_json::Error> {
        let payload = BASE64URL.encode(serde_json::to_vec(claims)?);
        let signed = format!("{}.{payload}", *TOKEN_HEADER);
        let signature = self.sign(kind, signed.as_bytes()).to_bytes();
        Ok(format!("{signed}.{}", BASE64URL.encode(signature)))
    }
}

/// The claims of `presented`, once both halves of its signature verify under `key` as `kind`.
///
/// # Errors
///
/// Returns [`TokenRefusal`], which names the check and nothing of the token.
pub fn read_token<C: DeserializeOwned>(
    key: &HybridVerifyingKey,
    kind: SignedKind,
    presented: &str,
) -> Result<C, TokenRefusal> {
    let (signed, signature) = presented.rsplit_once('.').ok_or(TokenRefusal::Form)?;
    let (header, payload) = signed.split_once('.').ok_or(TokenRefusal::Form)?;
    if header != *TOKEN_HEADER {
        return Err(TokenRefusal::Form);
    }
    let signature = BASE64URL
        .decode(signature)
        .map_err(|_| TokenRefusal::Signature)?;
    if !verifies(key, kind, signed.as_bytes(), &signature) {
        return Err(TokenRefusal::Signature);
    }
    let claims = BASE64URL
        .decode(payload)
        .map_err(|_| TokenRefusal::Claims)?;
    serde_json::from_slice(&claims).map_err(|_| TokenRefusal::Claims)
}

/// Whether `signature` is `key`'s over `signed` as `kind`, in both halves.
#[must_use]
pub fn verifies(
    key: &HybridVerifyingKey,
    kind: SignedKind,
    signed: &[u8],
    signature: &[u8],
) -> bool {
    HybridSignature::from_bytes(signature)
        .is_ok_and(|signature| key.verify(kind, signed, &signature))
}

#[cfg(test)]
mod tests;

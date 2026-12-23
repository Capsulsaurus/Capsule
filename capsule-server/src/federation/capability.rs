//! The federation capability token, and the codec that mints and reads it.
//!
//! # The format is the contract
//!
//! design/federation/index.md makes the claim set normative — it is what every federated peer parses
//! and what this server signs — so the shape here is that table verbatim and nothing more:
//!
//! ```text
//! { "iss": <home server>, "sub": <peer server>, "aud": "urn:capsule:album:<UUID>",
//!   "scope": "read" | "read-derivative-only",
//!   "iat": <RFC 3339>, "exp": <RFC 3339>, "nbf": <RFC 3339>,
//!   "jti": <UUIDv7>, "min_protocol_version": <the album's pinned protocol date> }
//! ```
//!
//! Three deviations from RFC 7519 defaults, each the design's and each enforced here rather
//! than left to a peer's discretion:
//!
//! - **`aud` names the album, never the recipient.** The recipient is `sub`. A verifier that
//!   matched `aud` against itself would accept every capability for every album, so
//!   [`CapabilityCodec::verify`] hands the album back for the *route* to match against the album
//!   being pulled.
//! - **The three instants are RFC 3339 strings**, not numeric dates, and every temporal decision
//!   is made here against the injected [`Clock`]. The same rule [`crate::auth::tokens`] applies to
//!   session tokens, for the same reason: a deadline a test cannot walk over is a deadline nobody
//!   tests.
//! - **`exp` is never more than 24 hours after `iat`.** Minting clamps; verification refuses a
//!   wider window even under a valid signature, because the published revocation list is
//!   bounded *by* that ceiling and one long-lived token would quietly break the bound.
//!
//! # One key, two token types
//!
//! The codec signs with the **same** key `SessionTokens` does — the
//! [operational key](crate::auth::operational) `server-info` publishes — and the two token types
//! cannot be confused with each other: each is signed as its own [`SignedKind`], so neither
//! verifies as the other.
//!
//! # Whole seconds, deliberately
//!
//! Every instant a capability carries is truncated to the second at mint. That is what lets a
//! grant be **re-signed byte-for-byte** from its stored record ([`CapabilityCodec::sign`]):
//! the refresh operation is idempotent on `(peer, jti)` and must answer a replay with the same
//! successor token, and a store that keeps microseconds cannot reproduce a nanosecond string.
//! Both halves of the signature are deterministic, so the same claims sign to the same bytes.

use std::fmt;
use std::sync::Arc;

use capsule_core::crypto::keys::HybridVerifyingKey;
use capsule_core::crypto::signed_kind::SignedKind;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::PeerId;
use crate::auth::operational::{self, OperationalKey};
use crate::auth::tokens::SigningKeyError;
use crate::discovery::revocation::MAX_TOKEN_TTL;
use crate::store::{AlbumId, BlobRole, Clock};

/// The URN prefix an album-scoped `aud` claim carries.
pub const ALBUM_URN_PREFIX: &str = "urn:capsule:album:";

/// The `aud` claim for `album`.
#[must_use]
pub fn album_urn(album: &AlbumId) -> String {
    format!("{ALBUM_URN_PREFIX}{}", album.as_str())
}

/// The album an `aud` claim names, or `None` for a claim that is not an album URN.
///
/// The suffix must be a UUID, because an album id is one: a URN over any other text is not a
/// claim this server ever minted.
#[must_use]
pub fn album_from_urn(aud: &str) -> Option<AlbumId> {
    let id = aud.strip_prefix(ALBUM_URN_PREFIX)?;
    uuid::Uuid::parse_str(id).ok().map(|_| AlbumId::new(id))
}

/// What a capability grants over an album's blobs.
///
/// Enforced structurally against each blob's server-visible **role**, which is on its index row
/// and named by its signed envelope: a derivative-only capability is refused an `original` at
/// `GET /v1/blob/{hash}` whatever the peer claims to be fetching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Scope {
    /// Everything a member reads: originals, derivatives, metadata, provenance.
    Read,
    /// Thumbnails and previews only — never originals.
    ReadDerivativeOnly,
}

impl Scope {
    /// The stable token this scope travels under, on the wire and in a column.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::ReadDerivativeOnly => "read-derivative-only",
        }
    }

    /// The scope a stored token names, or `None` for a token no version of this server wrote.
    pub fn from_token(token: &str) -> Option<Self> {
        match token {
            "read" => Some(Self::Read),
            "read-derivative-only" => Some(Self::ReadDerivativeOnly),
            _ => None,
        }
    }

    /// Whether a blob of `role` may be fetched under this scope.
    ///
    /// A backup is refused under both: a peer pulls an album's assets, and a backup copy is the
    /// owner's own durability artefact rather than part of what was shared.
    pub fn permits(self, role: BlobRole) -> bool {
        match role {
            BlobRole::Backup => false,
            BlobRole::Original => matches!(self, Self::Read),
            // A derivative's signed manifest is what opens it, so whatever may fetch the
            // derivative may fetch its manifest.
            BlobRole::Derivative
            | BlobRole::DerivativeManifest
            | BlobRole::Metadata
            | BlobRole::Provenance => true,
        }
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The claims a capability carries. Serialized as the JWT payload, verbatim from the design.
///
/// `deny_unknown_fields` because the set is closed: a claim the contract does not name is a
/// token this server did not mint, whatever its signature says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claims {
    iss: String,
    sub: String,
    aud: String,
    scope: Scope,
    iat: String,
    exp: String,
    nbf: String,
    jti: String,
    min_protocol_version: String,
}

/// What a capability turned out to grant, once it verified.
///
/// Carries no raw token: everything downstream needs is here, and handing on the credential
/// itself is how one ends up in a log. `aud` has been parsed into the album it names, so a
/// route matches an [`AlbumId`] against an [`AlbumId`] rather than re-parsing a URN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityGrant {
    /// The peer server the grant was issued to (`sub`).
    pub peer: PeerId,
    /// The album it scopes to (`aud`).
    pub album: AlbumId,
    /// What it permits.
    pub scope: Scope,
    /// The revocation key (`jti`).
    pub jti: String,
    /// When it was issued; also its `nbf`.
    pub issued_at: Timestamp,
    /// When it stops being honoured.
    pub expires_at: Timestamp,
    /// The album's pinned protocol date, which the peer selects its parser from.
    pub min_protocol_version: String,
}

/// Why a presented capability was not honoured.
///
/// Deliberately carries no fragment of the token. The variants exist so the unit suite can
/// assert *which* mutation was refused; on the wire every one of them but [`Self::Expired`]
/// collapses into the framework's uncoded `401`, as the session scheme's do.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CapabilityError {
    /// The token did not verify: a bad signature, a malformed payload, or a missing claim.
    #[error("the capability could not be read")]
    Unreadable,
    /// The token verified and was issued by some other server.
    #[error("the capability was issued by another server")]
    WrongIssuer,
    /// The token verified and was issued to another server than the one reading it.
    #[error("the capability was issued to another server")]
    WrongRecipient,
    /// A claim is present and is not the shape the contract fixes.
    #[error("the capability's {claim} claim is malformed")]
    Malformed {
        /// The claim that did not parse.
        claim: &'static str,
    },
    /// `exp` is more than the ceiling after `iat`.
    #[error("the capability's lifetime exceeds the {MAX_TOKEN_TTL} ceiling")]
    BeyondTtlCeiling,
    /// `nbf` is in the future on this server's clock.
    #[error("the capability is not valid yet")]
    NotYetValid,
    /// `exp` has passed.
    #[error("the capability has expired")]
    Expired,
}

/// The claims could not be signed. The server's fault, never the caller's.
#[derive(Debug, thiserror::Error)]
#[error("the capability could not be signed: {detail}")]
pub struct MintError {
    /// The signer's own description of the failure.
    pub detail: String,
}

/// What a mint asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintRequest {
    /// The peer server the grant is for.
    pub peer: PeerId,
    /// The album it scopes to.
    pub album: AlbumId,
    /// What it permits.
    pub scope: Scope,
    /// The album's pinned protocol date.
    pub min_protocol_version: String,
    /// The requested lifetime. Clamped into `1s ..= MAX_TOKEN_TTL`, never refused: a
    /// capability that expired before it was issued would be one the codec signs and cannot
    /// read.
    pub ttl: SignedDuration,
}

/// A freshly minted capability.
///
/// `Debug` is hand-written: the token is a bearer credential and a derived impl would publish
/// it to any `tracing` field that formatted the struct.
#[derive(Clone, PartialEq, Eq)]
pub struct Minted {
    /// The signed token, to hand to the peer.
    pub token: String,
    /// What it grants, for the issuer's own record.
    pub grant: CapabilityGrant,
}

impl fmt::Debug for Minted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Minted")
            .field("token", &"<redacted>")
            .field("grant", &self.grant)
            .finish()
    }
}

/// Mints and reads capabilities under this server's operational key.
///
/// `Debug` is hand-written and prints no key material.
pub struct CapabilityCodec {
    key: OperationalKey,
    server_id: String,
    clock: Arc<dyn Clock>,
}

impl fmt::Debug for CapabilityCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapabilityCodec")
            .field("server_id", &self.server_id)
            .field("keys", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl CapabilityCodec {
    /// A codec over the operator's PKCS#8 Ed25519 key, issuing as `server_id`.
    ///
    /// The **same** bytes `SessionTokens::from_pkcs8` takes, so the public half this derives is
    /// the one `server-info` publishes and the one a peer verifies against: `boot` asserts the
    /// two agree.
    ///
    /// # Errors
    ///
    /// Returns [`SigningKeyError`] if `pkcs8_der` is not a readable Ed25519 private key.
    pub fn from_pkcs8(
        pkcs8_der: &[u8],
        server_id: impl Into<String>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, SigningKeyError> {
        Ok(Self {
            key: OperationalKey::from_pkcs8(pkcs8_der)?,
            server_id: server_id.into(),
            clock,
        })
    }

    /// The issuer every capability from this codec carries.
    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    /// The hybrid public key capabilities verify under, as `server-info` publishes it.
    pub fn public_key(&self) -> &[u8] {
        self.key.public_key()
    }

    /// The key a peer pins for this server.
    pub fn verifying_key(&self) -> HybridVerifyingKey {
        self.key.verifying_key()
    }

    /// Mint a capability for `request`, at the clock's now.
    ///
    /// `iat = nbf = now`, `exp = now + min(ttl, ceiling)`, a fresh UUIDv7 `jti`, all instants
    /// at whole seconds (see the module docs).
    ///
    /// # Errors
    ///
    /// Returns [`MintError`] if the claims cannot be signed.
    pub fn mint(&self, request: &MintRequest) -> Result<Minted, MintError> {
        let now = whole_seconds(self.clock.now());
        let ttl = request
            .ttl
            .clamp(SignedDuration::from_secs(1), MAX_TOKEN_TTL);
        let grant = CapabilityGrant {
            peer: request.peer.clone(),
            album: request.album.clone(),
            scope: request.scope,
            jti: uuid::Uuid::now_v7().to_string(),
            issued_at: now,
            expires_at: whole_seconds(crate::store::deadline(now, ttl)),
            min_protocol_version: request.min_protocol_version.clone(),
        };
        let token = self.sign(&grant)?;
        tracing::info!(
            peer = %grant.peer,
            album = %grant.album,
            scope = %grant.scope,
            jti = %grant.jti,
            expires_at = %grant.expires_at,
            "minted a federation capability"
        );
        Ok(Minted { token, grant })
    }

    /// Sign `grant` exactly as it was first minted.
    ///
    /// What answers a replayed refresh with the same successor: the grant is rebuilt from its
    /// stored record and re-signed, and because every instant is at whole seconds and the
    /// signature is deterministic, the bytes are the bytes the peer already holds.
    ///
    /// # Errors
    ///
    /// Returns [`MintError`] if the claims cannot be signed.
    pub fn sign(&self, grant: &CapabilityGrant) -> Result<String, MintError> {
        let claims = Claims {
            iss: self.server_id.clone(),
            sub: grant.peer.as_str().to_owned(),
            aud: album_urn(&grant.album),
            scope: grant.scope,
            iat: grant.issued_at.to_string(),
            exp: grant.expires_at.to_string(),
            nbf: grant.issued_at.to_string(),
            jti: grant.jti.clone(),
            min_protocol_version: grant.min_protocol_version.clone(),
        };
        self.key
            .sign_token(SignedKind::FederationCapability, &claims)
            .map_err(|error| MintError {
                detail: error.to_string(),
            })
    }

    /// Read a presented capability.
    ///
    /// Signature and issuer first, then the shape of every claim, then the window against the
    /// ceiling, then the clock. The order reports the most specific true reason without ever
    /// computing with a claim that has not yet been checked.
    ///
    /// # Errors
    ///
    /// Returns [`CapabilityError`] for every way a token can fail; none carries any of it.
    pub fn verify(&self, presented: &str) -> Result<CapabilityGrant, CapabilityError> {
        let claims = read(&self.key.verifying_key(), presented)?;

        if claims.iss != self.server_id {
            tracing::debug!("a presented capability names another issuer");
            return Err(CapabilityError::WrongIssuer);
        }
        if claims.sub.is_empty() {
            return Err(CapabilityError::Malformed { claim: "sub" });
        }
        admit(claims, self.clock.now())
    }
}

/// Read a capability **another** server issued **to this one**: the half a receiving server
/// runs when a member's client hands it a grant to pull with (design/federation/index.md, Token
/// Lifecycle step 1).
///
/// The same claim rules as [`CapabilityCodec::verify`], in the same order, against the
/// issuer's pinned operational key rather than this server's own. Two identity checks replace
/// the one: `iss` must name `issuer` (folded, as every peer id is) and `sub` must name
/// `recipient`, this server. A grant minted for some other server is no use here, because its
/// issuer would refuse every request this server signed while presenting it.
///
/// # Errors
///
/// Returns [`CapabilityError`] for every way a token can fail; none carries any of it.
pub fn verify_received(
    presented: &str,
    issuer: &PeerId,
    issuer_key: &HybridVerifyingKey,
    recipient: &PeerId,
    now: Timestamp,
) -> Result<CapabilityGrant, CapabilityError> {
    let claims = read(issuer_key, presented)?;

    if PeerId::new(claims.iss.as_str()) != *issuer {
        tracing::debug!(%issuer, "a received capability names another issuer");
        return Err(CapabilityError::WrongIssuer);
    }
    if claims.sub.is_empty() {
        return Err(CapabilityError::Malformed { claim: "sub" });
    }
    if PeerId::new(claims.sub.as_str()) != *recipient {
        tracing::debug!(%issuer, "a received capability was issued to another server");
        return Err(CapabilityError::WrongRecipient);
    }
    admit(claims, now)
}

/// The claims of `presented`, once its signature verifies under `key` as a capability's.
fn read(key: &HybridVerifyingKey, presented: &str) -> Result<Claims, CapabilityError> {
    operational::read_token(key, SignedKind::FederationCapability, presented).map_err(|reason| {
        // Names which check failed and never any part of the credential.
        tracing::debug!(%reason, "a capability did not verify");
        CapabilityError::Unreadable
    })
}

/// The claim checks both readers share, once the signature and the identity claims hold: the
/// shape of every claim, then the window against the ceiling, then `now`. The order reports
/// the most specific true reason without ever computing with a claim not yet checked.
fn admit(claims: Claims, now: Timestamp) -> Result<CapabilityGrant, CapabilityError> {
    // A UUIDv7, as the table says and as this server mints: any other `jti` is a token
    // no conforming server issued, whatever key it verifies under.
    if !uuid::Uuid::parse_str(&claims.jti).is_ok_and(|id| id.get_version_num() == 7) {
        return Err(CapabilityError::Malformed { claim: "jti" });
    }
    if claims
        .min_protocol_version
        .parse::<jiff::civil::Date>()
        .is_err()
    {
        return Err(CapabilityError::Malformed {
            claim: "min_protocol_version",
        });
    }
    let album = album_from_urn(&claims.aud).ok_or(CapabilityError::Malformed { claim: "aud" })?;
    let issued_at = instant(&claims.iat, "iat")?;
    let expires_at = instant(&claims.exp, "exp")?;
    let not_before = instant(&claims.nbf, "nbf")?;
    if expires_at <= issued_at {
        return Err(CapabilityError::Malformed { claim: "exp" });
    }
    if expires_at.duration_since(issued_at) > MAX_TOKEN_TTL {
        tracing::debug!(jti = %claims.jti, "a presented capability outlives the ceiling");
        return Err(CapabilityError::BeyondTtlCeiling);
    }

    if now < not_before {
        tracing::debug!(jti = %claims.jti, "a presented capability is not valid yet");
        return Err(CapabilityError::NotYetValid);
    }
    if expires_at <= now {
        tracing::debug!(jti = %claims.jti, "a presented capability has expired");
        return Err(CapabilityError::Expired);
    }

    Ok(CapabilityGrant {
        peer: PeerId::new(claims.sub),
        album,
        scope: claims.scope,
        jti: claims.jti,
        issued_at,
        expires_at,
        min_protocol_version: claims.min_protocol_version,
    })
}

/// `at` with its sub-second part dropped.
fn whole_seconds(at: Timestamp) -> Timestamp {
    Timestamp::from_second(at.as_second()).unwrap_or(at)
}

/// An RFC 3339 claim as an instant.
fn instant(text: &str, claim: &'static str) -> Result<Timestamp, CapabilityError> {
    text.parse::<Timestamp>()
        .map_err(|_| CapabilityError::Malformed { claim })
}

#[cfg(test)]
mod tests;

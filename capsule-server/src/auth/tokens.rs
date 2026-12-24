//! [`SessionTokens`] — minting and reading the two EdDSA tokens a session is worked through.
//!
//! # Why this is a concrete type and not a port
//!
//! [`AccountDirectory`](super::AccountDirectory) and
//! [`AuthStateStore`](crate::store::AuthStateStore) are traits because their real
//! implementations are a database and a cache: infrastructure that a test cannot have and a
//! double must stand in for. Signing a token is neither. It is a pure function of a key and a
//! clock, it runs identically in a test and in production, and a "deterministic token issuer"
//! double would be a **forgery oracle living in `src/`** — an object whose entire job is to
//! hand out credentials that were never signed. So there is no double here: the tests drive the
//! real signer over a freshly generated key pair, which means every refusal below is produced
//! by a genuinely bad token rather than by a flag on a fake.
//!
//! # The claim set, and what it deliberately drops
//!
//! ```text
//! { "sub": <user id>, "sid": <session id>, "kind": "access" | "refresh",
//!   "iss": "capsule-api", "iat": <unix seconds>, "exp": <unix seconds> }
//! ```
//!
//! The Salvo tokens additionally carried `jti`, `role` and a `scopes` array. `jti` had no
//! consumer, `role` was `User` on every path these three operations reach, and `scopes` was
//! carrying one bit — which token this is — inside a list that had to be searched. That bit is
//! [`TokenKind`], a required claim with two values, and the difference is not cosmetic: the
//! Salvo refresh handler never checked the scope list at all, so an **access** token rotated a
//! session there. Here [`SessionTokens::verify`] takes the kind it expects, so the check cannot
//! be the thing a handler forgets.
//!
//! Tokens minted here are therefore not interchangeable with the Salvo server's. Nothing
//! requires them to be: a client talks to one server, and the parity window is a swap rather
//! than a mixed fleet.
//!
//! # Expiry is read from the injected clock, not from the system
//!
//! `jsonwebtoken` validates `exp` itself, against `SystemTime::now()` and with 60 seconds of
//! leeway. Both are wrong here. The leeway made the Salvo tree disagree with itself — its
//! decode allowed a minute of grace and its own `validate()` allowed none — and a system clock
//! cannot be moved by a test, which is why the Salvo suite had no expiry case at all. So
//! `validate_exp` is off and the deadline is compared against [`Clock`], the same clock the
//! session store expires records on. One clock, one rule, and
//! [`ManualClock`](crate::store::memory::ManualClock) can walk over it.

use std::fmt;
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};

use super::account_key::AddressHash;
use crate::store::{Clock, LineageId, SessionId, UserId};

/// The issuer every Capsule token carries and every Capsule token is checked against.
///
/// The literal, like `capsule-api` in the version response, is the *wire* identity and not this
/// crate's name: the rebuild must not rename the issuer out from under tokens a client already
/// holds because an internal directory moved.
pub const ISSUER: &str = "capsule-api";

/// How long an access token is good for.
///
/// Fifteen minutes, matching the Salvo constant. It is short because the access token is the
/// credential presented on every request and the only revocation it has is running out.
pub const ACCESS_TOKEN_TTL: SignedDuration = SignedDuration::from_mins(15);

/// Which of the two tokens this is.
///
/// A required claim rather than an entry in a scope list, so "is this the kind of token this
/// operation accepts" is a comparison the type system makes the caller perform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenKind {
    /// Presented as a bearer credential on an authenticated request.
    Access,
    /// Presented in the body of a refresh, and nowhere else.
    Refresh,
    /// Carries a **half-finished** sign-in: the password verified and a second factor has not.
    ///
    /// It authenticates nothing. Its `sid` names a [`ChallengeId`] rather than a session,
    /// because no session exists until the second factor lands — which is exactly why it is a
    /// third kind rather than a short-lived access token: an access token that only *meant*
    /// half-authenticated would be honoured by every operation that takes one.
    SecondFactor,
}

impl TokenKind {
    /// The name this kind travels under, for a log field.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Access => "access",
            Self::Refresh => "refresh",
            Self::SecondFactor => "second_factor",
        }
    }
}

impl fmt::Display for TokenKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The claims Capsule signs. See the module docs for what is here and what is not.
#[derive(Debug, Serialize, Deserialize)]
struct Claims {
    /// The account the token authenticates.
    sub: String,
    /// What the token is scoped to: the session it was issued against, or, for a half-finished
    /// sign-in, the [`ChallengeId`] of the ceremony.
    sid: String,
    /// Which of the two tokens this is.
    kind: TokenKind,
    /// Always [`ISSUER`]; checked on the way back in.
    iss: String,
    /// When it was issued, in Unix seconds.
    iat: i64,
    /// When it stops being honoured, in Unix seconds.
    exp: i64,
    /// When the first factor was proved, in Unix seconds: a [`TokenKind::SecondFactor`] token's
    /// only, so the session it opens is no fresher than the credential behind it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth_time: Option<i64>,
    /// The keyed hash of the address the password was presented with: a
    /// [`TokenKind::SecondFactor`] token's only, and only one a password began. The sign-in it
    /// completes hands the device a token bound to that address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    address: Option<String>,
    /// The sign-in the session descends from: a [`TokenKind::Refresh`] token's only. What lets
    /// the server recognise a spent refresh token whose lineage is still alive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lineage: Option<String>,
}

/// A freshly minted pair.
///
/// `Debug` is hand-written: these are bearer credentials, and a derived one would publish a
/// live session to any `tracing` field or panic message that formatted the struct.
#[derive(Clone, PartialEq, Eq)]
pub struct IssuedTokens {
    /// The short-lived credential for ordinary requests.
    pub access_token: String,
    /// The long-lived credential that buys new pairs.
    pub refresh_token: String,
    /// When [`Self::access_token`] stops being honoured.
    pub access_expires_at: Timestamp,
    /// How long that is from the moment it was minted, in seconds.
    pub access_expires_in: u64,
}

impl fmt::Debug for IssuedTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedTokens")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("access_expires_at", &self.access_expires_at)
            .field("access_expires_in", &self.access_expires_in)
            .finish()
    }
}

/// What a token turned out to name, once it verified.
///
/// Carries no expiry and no raw token: everything downstream needs is the pair of identifiers,
/// and handing on the credential itself is how one ends up in a log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedToken {
    /// The account the token authenticates.
    pub user: UserId,
    /// The session it was issued against.
    pub session: SessionId,
    /// The lineage a refresh token belongs to. `None` for an access token, and for a refresh
    /// token signed before tokens carried it.
    pub lineage: Option<LineageId>,
}

/// Why a presented token was not honoured.
///
/// Every variant is a refusal the *client* caused; a signing failure is
/// [`Self::Unissuable`] and is the server's. Deliberately carries no detail from the token —
/// echoing a fragment of a credential back into a log or a response body is how one leaks.
#[derive(Debug, thiserror::Error)]
pub enum TokenError {
    /// The token did not verify: wrong signature, wrong issuer, malformed, or missing a claim.
    /// One variant, because a client can act on none of the distinctions and an attacker would
    /// like all of them.
    #[error("the token could not be read")]
    Unreadable,

    /// The token verified but its deadline has passed.
    #[error("the token has expired")]
    Expired,

    /// The token verified and is live, but is the other kind.
    #[error("a {found} token was presented where a {expected} token is required")]
    WrongKind {
        /// What the operation requires.
        expected: TokenKind,
        /// What arrived.
        found: TokenKind,
    },

    /// The token could not be signed. The server's fault, never the caller's.
    #[error("the token could not be signed: {detail}")]
    Unissuable {
        /// The signer's own description of the failure.
        detail: String,
    },
}

/// The identifier a second-factor challenge travels under.
///
/// A fresh UUIDv7 per sign-in that reaches the second factor, carried in the `sid` slot of a
/// [`TokenKind::SecondFactor`] token. It is what the attempt limiter keys on, which is why it is
/// per *ceremony* rather than per account: keying on the account would let a stream of
/// first-factor sign-ins from an attacker exhaust the budget of the person whose password they do
/// not have.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChallengeId(String);

impl ChallengeId {
    /// Wrap an existing identifier.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// A fresh one.
    #[must_use]
    pub fn generate() -> Self {
        Self(uuid::Uuid::now_v7().to_string())
    }

    /// The identifier as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ChallengeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A freshly minted second-factor challenge.
///
/// `Debug` is hand-written for the reason [`IssuedTokens`]'s is: this is a credential, and half
/// a sign-in is still half of one.
#[derive(Clone, PartialEq, Eq)]
pub struct IssuedChallenge {
    /// The token the client presents alongside its code.
    pub token: String,
    /// The challenge this token names, for the attempt limiter.
    pub challenge: ChallengeId,
    /// When it stops being honoured.
    pub expires_at: Timestamp,
    /// How long that is from the moment it was minted, in seconds.
    pub expires_in: u64,
}

impl fmt::Debug for IssuedChallenge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedChallenge")
            .field("token", &"<redacted>")
            .field("challenge", &self.challenge)
            .field("expires_at", &self.expires_at)
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// What a verified second-factor token names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedChallenge {
    /// The account whose password already verified.
    pub user: UserId,
    /// The ceremony, for the attempt limiter.
    pub challenge: ChallengeId,
    /// When the first factor was proved, which is the credential instant of the session this
    /// challenge opens. [`NEVER_PROVED`](super::freshness::NEVER_PROVED) when the token does not
    /// say.
    pub authenticated_at: Timestamp,
    /// The address the password was presented with, when a password began this sign-in.
    pub address: Option<AddressHash>,
}

/// Mints and reads Capsule's session tokens.
///
/// `Debug` is hand-written and prints no key material.
pub struct SessionTokens {
    signing: EncodingKey,
    verifying: DecodingKey,
    public_key: Vec<u8>,
    validation: Validation,
    clock: Arc<dyn Clock>,
    access_ttl: SignedDuration,
}

impl fmt::Debug for SessionTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `finish_non_exhaustive`, not `finish`: the fields left out are the key pair, the
        // `jsonwebtoken` validation it is used with, and the clock, and the first of those is
        // the reason this impl is hand-written at all.
        f.debug_struct("SessionTokens")
            .field("issuer", &ISSUER)
            .field("access_ttl", &self.access_ttl)
            .field("keys", &"<redacted>")
            .finish_non_exhaustive()
    }
}

/// The server's signing key could not be loaded.
///
/// Separate from [`TokenError`], which is about a token: this is a startup failure, and a
/// server that cannot load its key must refuse to start rather than mint credentials nobody
/// can check.
#[derive(Debug, thiserror::Error)]
#[error("the server's Ed25519 signing key could not be read: {detail}")]
pub struct SigningKeyError {
    /// What went wrong parsing it.
    pub detail: String,
}

impl SessionTokens {
    /// A signer over the operator's PKCS#8 Ed25519 key, reading `clock` for issuance and expiry.
    ///
    /// The **only** constructor, and it takes the private key alone rather than a pair. The
    /// public half is derived here, which is what lets
    /// [`ServerInfo`](crate::discovery::ServerInfo) publish the key tokens actually verify
    /// under instead of one an operator pasted beside it. A published key that is only usually
    /// the signing key fails silently on this side and totally on the peer's — every token this
    /// server ever minted becomes unverifiable at once, which from outside is indistinguishable
    /// from a compromise.
    ///
    /// `from_pkcs8_maybe_unchecked` rather than `from_pkcs8`, so a v1 PKCS#8 key — what
    /// `openssl genpkey` writes, and therefore what an operator following any general Ed25519
    /// guide will have in `JWT_ED25519_DER` — loads rather than being rejected for lacking the
    /// public half that is being derived from it anyway.
    ///
    /// # Errors
    ///
    /// Returns [`SigningKeyError`] if `pkcs8_der` is not a readable Ed25519 private key.
    pub fn from_pkcs8(pkcs8_der: &[u8], clock: Arc<dyn Clock>) -> Result<Self, SigningKeyError> {
        use ring::signature::KeyPair as _;

        let pair = ring::signature::Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8_der).map_err(
            |error| SigningKeyError {
                detail: error.to_string(),
            },
        )?;
        let public_key = pair.public_key().as_ref().to_vec();

        Ok(Self::new(
            EncodingKey::from_ed_der(pkcs8_der),
            DecodingKey::from_ed_der(&public_key),
            public_key,
            clock,
        ))
    }

    /// The raw Ed25519 public key these tokens verify under.
    ///
    /// Thirty-two bytes, no encoding. What `.well-known/capsule/server-info` publishes.
    pub fn public_key(&self) -> &[u8] {
        &self.public_key
    }

    fn new(
        signing: EncodingKey,
        verifying: DecodingKey,
        public_key: Vec<u8>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        // `validate_exp` off: the deadline is compared against `clock` in `verify`, so a test
        // can walk over an expiry and the 60-second leeway `jsonwebtoken` would otherwise apply
        // does not silently widen the window. `exp` stays *required*, so a token without one is
        // unreadable rather than eternal. `validate_aud` off because Capsule mints no `aud` and
        // the default would reject every token for lacking one.
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.set_issuer(&[ISSUER]);
        validation.set_required_spec_claims(&["exp", "iss", "sub"]);
        validation.validate_exp = false;
        validation.validate_aud = false;

        Self {
            signing,
            verifying,
            public_key,
            validation,
            clock,
            access_ttl: ACCESS_TOKEN_TTL,
        }
    }

    /// How long an access token this signer mints is good for.
    pub fn access_ttl(&self) -> SignedDuration {
        self.access_ttl
    }

    /// Mint a pair for `session` of `lineage`, which belongs to `user`.
    ///
    /// `refresh_ttl` is supplied by the caller rather than held here, and the caller passes
    /// [`AuthStateStore::ttl`](crate::store::AuthStateStore::ttl). A refresh token that outlives
    /// the session record it names is a credential that verifies and then fails, which reads to
    /// a client as the server losing sessions; making the two one fact removes the way for them
    /// to disagree.
    ///
    /// # Errors
    ///
    /// Returns [`TokenError::Unissuable`] if the claims cannot be signed.
    pub fn issue(
        &self,
        user: &UserId,
        session: &SessionId,
        lineage: &LineageId,
        refresh_ttl: SignedDuration,
    ) -> Result<IssuedTokens, TokenError> {
        let now = self.clock.now();
        let access_expires_at = crate::store::deadline(now, self.access_ttl);
        let refresh_expires_at = crate::store::deadline(now, refresh_ttl);

        let claims = |kind, lineage, expires_at: Timestamp| Claims {
            sub: user.as_str().to_owned(),
            sid: session.as_str().to_owned(),
            kind,
            iss: ISSUER.to_owned(),
            iat: now.as_second(),
            exp: expires_at.as_second(),
            auth_time: None,
            address: None,
            lineage,
        };
        let access_token = self.sign_claims(&claims(TokenKind::Access, None, access_expires_at))?;
        let refresh_token = self.sign_claims(&claims(
            TokenKind::Refresh,
            Some(lineage.as_str().to_owned()),
            refresh_expires_at,
        ))?;

        tracing::debug!(
            user_id = %user,
            session_id = %session,
            access_expires_at = %access_expires_at,
            refresh_expires_at = %refresh_expires_at,
            "issued a token pair"
        );

        Ok(IssuedTokens {
            access_token,
            refresh_token,
            access_expires_at,
            access_expires_in: crate::store::seconds_until(access_expires_at, now),
        })
    }

    /// Mint a token carrying a half-finished sign-in.
    ///
    /// It is deliberately *not* a token pair. There is nothing to refresh — the ceremony either
    /// completes inside [`crate::auth::totp::CHALLENGE_TTL`] or is started again from the
    /// password — and issuing a refresh token here would hand out a long-lived credential for an
    /// authentication that has not happened.
    ///
    /// `authenticated_at` is when the first factor was proved. The token carries it because the
    /// session it leads to is opened by a later request, which otherwise could not tell a
    /// password just typed from a provider cookie a month old. `address` is carried for the same
    /// reason, and is `None` when no password was presented.
    ///
    /// # Errors
    ///
    /// Returns [`TokenError::Unissuable`] if the claims cannot be signed.
    pub fn issue_second_factor(
        &self,
        user: &UserId,
        challenge: &ChallengeId,
        authenticated_at: Timestamp,
        address: Option<&AddressHash>,
        ttl: SignedDuration,
    ) -> Result<IssuedChallenge, TokenError> {
        let now = self.clock.now();
        let expires_at = crate::store::deadline(now, ttl);
        let token = self.sign_claims(&Claims {
            sub: user.as_str().to_owned(),
            sid: challenge.as_str().to_owned(),
            kind: TokenKind::SecondFactor,
            iss: ISSUER.to_owned(),
            iat: now.as_second(),
            exp: expires_at.as_second(),
            auth_time: Some(authenticated_at.as_second()),
            address: address.map(|address| address.as_str().to_owned()),
            lineage: None,
        })?;

        tracing::debug!(
            user_id = %user,
            challenge_id = %challenge,
            %expires_at,
            "issued a second-factor challenge"
        );

        Ok(IssuedChallenge {
            token,
            challenge: challenge.clone(),
            expires_at,
            expires_in: crate::store::seconds_until(expires_at, now),
        })
    }

    /// Read a second-factor challenge token.
    ///
    /// A separate method rather than a `TokenKind` argument to [`Self::verify`], because what
    /// comes back is a *challenge* and not a session — and a caller that got a
    /// [`VerifiedToken`] here would hold a `SessionId` naming nothing.
    ///
    /// # Errors
    ///
    /// Returns [`TokenError`] if the token does not verify, has expired, or is another kind.
    pub fn verify_second_factor(&self, presented: &str) -> Result<VerifiedChallenge, TokenError> {
        let claims = self.read(presented)?;
        if claims.kind != TokenKind::SecondFactor {
            tracing::warn!(
                expected = %TokenKind::SecondFactor,
                found = %claims.kind,
                "a token of the wrong kind was presented to the second factor"
            );
            return Err(TokenError::WrongKind {
                expected: TokenKind::SecondFactor,
                found: claims.kind,
            });
        }
        Ok(VerifiedChallenge {
            user: UserId::new(claims.sub),
            challenge: ChallengeId::new(claims.sid),
            authenticated_at: claims
                .auth_time
                .and_then(|seconds| Timestamp::from_second(seconds).ok())
                .unwrap_or(super::freshness::NEVER_PROVED),
            address: claims.address.map(AddressHash::from_claim),
        })
    }

    /// Read `presented`, requiring it to be a token of kind `expected`.
    ///
    /// # Errors
    ///
    /// Returns [`TokenError`] if the token does not verify, has expired, or is the other kind.
    pub fn verify(
        &self,
        presented: &str,
        expected: TokenKind,
    ) -> Result<VerifiedToken, TokenError> {
        let claims = self.read(presented)?;

        if claims.kind != expected {
            tracing::warn!(
                session_id = %claims.sid,
                expected = %expected,
                found = %claims.kind,
                "a token of the wrong kind was presented"
            );
            return Err(TokenError::WrongKind {
                expected,
                found: claims.kind,
            });
        }

        Ok(VerifiedToken {
            user: UserId::new(claims.sub),
            session: SessionId::new(claims.sid),
            lineage: claims.lineage.map(LineageId::new),
        })
    }

    /// Decode and expiry-check a token, whatever kind it is.
    ///
    /// Extracted so the two readers cannot drift: the deadline is compared against the injected
    /// clock in exactly one place, which is what keeps `jsonwebtoken`'s sixty seconds of leeway
    /// out of both.
    fn read(&self, presented: &str) -> Result<Claims, TokenError> {
        let claims = jsonwebtoken::decode::<Claims>(presented, &self.verifying, &self.validation)
            .map_err(|error| {
                // The error *kind* is safe to log — it names which check failed, never any part
                // of the credential — and it is the only thing that makes a support report
                // about "it says my token is bad" actionable.
                tracing::debug!(reason = ?error.kind(), "a presented token did not verify");
                TokenError::Unreadable
            })?
            .claims;

        if claims.exp <= self.clock.now().as_second() {
            tracing::debug!(session_id = %claims.sid, "a presented token has expired");
            return Err(TokenError::Expired);
        }
        Ok(claims)
    }

    /// The one place a Capsule token is signed.
    fn sign_claims(&self, claims: &Claims) -> Result<String, TokenError> {
        jsonwebtoken::encode(&Header::new(Algorithm::EdDSA), claims, &self.signing).map_err(
            |error| TokenError::Unissuable {
                detail: error.to_string(),
            },
        )
    }
}

#[cfg(test)]
mod tests;

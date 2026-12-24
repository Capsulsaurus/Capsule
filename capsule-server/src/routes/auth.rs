//! `POST /v1/auth/register`, `POST /v1/auth/login`, `POST /v1/auth/refresh`,
//! `POST /v1/auth/logout`.
//!
//! The first surface of the Stage 6 rebuild with state behind it. What it is a port *of* is the
//! Salvo `capsule-api/auth/src/routes/auth.rs`; what it is not is a transcription of it.
//!
//! # The status audit
//!
//! The Salvo surface had thirteen response variants that render a status its document never
//! declared (that document was committed as `capsule-sdk/openapi.json` and has since been
//! deleted) — `LoginResponses::undocumented()` returned `[423, 429]`. Kynos makes that class of
//! defect unrepresentable, because the status *is* the return type and there is only one
//! declaration. So each status was audited as its operation was ported, and the verdict lives
//! in the type:
//!
//! | Salvo | Verdict here |
//! | --- | --- |
//! | register `201` | **`200` here.** Kynos's `Created` requires a `Location`, and this server exposes no URL for an account — see [`register_user`] |
//! | register `400` / `409` / `503` | kept, and now coded (`error.auth.registration_invalid`, `error.auth.user_already_exists`, `error.auth.unavailable`) |
//! | register `429` | **added** — the source address's registration budget is spent (`error.auth.rate_limited`), or its limiter partition is full (`error.auth.registration_at_capacity`); both with `Retry-After` |
//! | login `200` | kept — [`TokenResponse`] |
//! | login `202` | **added**. The account has a confirmed second factor, so the credentials were accepted and the sign-in is not finished. Salvo had the TOTP operations and never issued a challenge |
//! | login `400` "Bad request" | **deleted as unreachable.** `LoginResponses::BadRequest` was never constructed; the 400 a malformed body actually produces comes from the `Json` extractor, and Kynos declares it |
//! | login `401` | kept — [`LoginRejection::InvalidCredentials`], now carrying `error.auth.invalid_credentials` |
//! | login `423` | **deleted.** No account is ever locked (ADR-0024) |
//! | login `429` | kept — the source, address, device and session limits of [`crate::auth::sign_in`] |
//! | login `503` | kept — [`LoginRejection::Unavailable`], JSON rather than the old debug-leaking `text/plain` |
//! | refresh `200` / `401` / `503` | all kept |
//! | logout `200` | **changed to `204`.** The Salvo success body was `{"error":"Logout successful"}` — a success rendered in the error envelope |
//! | logout `401` | kept, and now the framework's, with the `WWW-Authenticate` challenge the document declares |
//! | logout `503` | kept |
//! | — | **`403` added** to logout: a live refresh token presented as a bearer credential is valid but insufficient. Salvo answered 401 |
//! | — | **`403` added** to register, login and reauthenticate: the deployment refuses passwords (`PASSWORD_AUTH_DISABLED`), `error.auth.password_disabled` |
//!
//! Every status above is produced by a test. That is not a stylistic claim: the document is
//! generated from these types, and `assert_declared_responses_covered` fails on any response the
//! document promises and no test has made the server send.
//!
//! # What this port does not have
//!
//! **`user_agent` and `ip_address` on the session record.** Both are always `None`, exactly as
//! in Salvo, which never filled them either. They are read by the devices listing, which is not
//! part of this surface; filling them belongs with the operation that displays them.

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::registration::RegistrationProof;
use capsule_i18n::error_codes;
use kynos::prelude::*;
use kynos::response::status::NoContent;
use kynos::security::auth::Auth;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::activity::{ActivityContext, ActivityKind};
use crate::auth::account_key::AddressHash;
use crate::auth::{
    AccessToken, AuthContext, Authentication, DirectoryError, IssuedTokens, MIN_PASSWORD_LENGTH,
    Registration, TokenKind, VerifiedToken, sign_in,
};
use crate::client_addr::ClientAddr;
use crate::counter::{CounterContext, CounterKey, Refusal, budgets};
use crate::discovery::DiscoveryContext;
use crate::problem::RetryAfterHeader;
use crate::store::{
    ChallengeToken, LineageId, RevokeAllChallenge, SessionId, SessionRecord, StoreError, UserId,
};

/// The operations that establish and end a session.
#[derive(Tag)]
#[tag(
    name = "auth",
    description = "Establishing, rotating and ending a session."
)]
pub struct AuthTag;

/// The longest advisory cohort hash the server will store.
///
/// The value is not load-bearing — nothing authorizes on a cohort — so an over-long one is
/// dropped rather than refused. Matches the Salvo `MAX_COHORT_HASH_LEN`.
const MAX_COHORT_HASH_LEN: usize = 128;

// ===========================================================================================
// Wire types
// ===========================================================================================

/// The `POST /v1/auth/register` body.
///
/// Deliberately the *smallest* thing that can create an account: an address, a password, and the
/// identity key the account is anchored to with the proof that the registrant holds it. No
/// display name, no profile, no invitation code — every one of those would be a field the server
/// stores about a person, and this server's whole posture is that it stores as little as it can.
#[derive(Schema, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct RegisterRequest {
    /// The address the account is identified by. An address is at most 254 characters (RFC 5321).
    #[schema(max_length = 254)]
    pub email: String,

    /// The password that will authenticate this account's **sessions**.
    ///
    /// Never the master key's input: the master key does not derive from it and is never visible
    /// to the credential verifier. Hashed by the registry adapter and never retained, logged, or
    /// echoed.
    pub password: String,

    /// The public half of the account's user identity key, base64.
    ///
    /// It becomes the account's anchor: every device directory the account publishes, and every
    /// global sign-out, verifies under it.
    #[schema(max_length = 8192)]
    pub identity_key: String,

    /// The identity key's signature over `email` and the `server_id` this server publishes in
    /// `/.well-known/capsule/server-info`, base64. One that does not verify creates nothing.
    #[schema(max_length = 8192)]
    pub identity_proof: String,
}

impl fmt::Debug for RegisterRequest {
    /// Redacted, exactly as [`LoginRequest`]'s is: a `Debug` that printed a password is how one
    /// reaches a log file.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisterRequest")
            .field("email", &self.email)
            .field("password", &"<redacted>")
            .finish_non_exhaustive()
    }
}

/// Why an account was not created.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum RegisterRejection {
    /// The request cannot create an account as it stands.
    #[error("{detail}")]
    #[problem(status = 400, title = "Invalid registration")]
    Invalid {
        /// What was wrong, in English. The client localizes `code`, not this.
        detail: String,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// An account already exists for that address.
    ///
    /// **This is an account oracle and it is the decided contract** — the message catalog fixes
    /// `error.auth.user_already_exists` for exactly this. The alternative, answering success and
    /// creating nothing, leaves a client that then cannot sign in and no way to tell it why.
    /// What bounds the oracle is the per-source limiter [`Self::RateLimited`] answers for; see
    /// [`crate::auth::registry`].
    #[error("an account already exists for that address")]
    #[problem(status = 409, title = "Account already exists")]
    AlreadyExists {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// This deployment accepts sign-in only through its identity provider
    /// (`PASSWORD_AUTH_DISABLED`, #1004), so no password account can be created.
    #[error("password sign-in is disabled on this server")]
    #[problem(status = 403, title = "Password sign-in disabled")]
    PasswordDisabled {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// Too many registrations from this source address, **or** the limiter is holding as many
    /// distinct sources as it will hold (#1001).
    ///
    /// Both causes carry one retry instant, because the caller's remedy is the same — wait out
    /// `Retry-After` — but each has its own code: a spent budget is `error.auth.rate_limited`, a
    /// full partition is `error.auth.registration_at_capacity`. The detail names no budget, so it
    /// is true of either cause.
    #[error("too many registration attempts; try again later")]
    #[problem(status = 429, title = "Too many requests")]
    RateLimited {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// How long to wait before retrying, in seconds. Repeated on `Retry-After`.
        #[problem(extension)]
        retry_after: u64,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },

    /// A collaborator could not answer.
    #[error("the account could not be created")]
    #[problem(status = 503, title = "Service unavailable")]
    Unavailable {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
}

impl RegisterRejection {
    /// The request was not one that can create an account.
    fn invalid(detail: impl Into<String>) -> Self {
        Self::Invalid {
            detail: detail.into(),
            code: error_codes::AUTH_REGISTRATION_INVALID.into(),
        }
    }

    /// A collaborator could not answer.
    fn unavailable() -> Self {
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::AUTH_UNAVAILABLE.into(),
        }
    }

    /// The identity key could not be read, or did not sign for this address at this server.
    fn unproven() -> Self {
        Self::Invalid {
            detail: "the identity key did not sign for this address at this server".to_owned(),
            code: error_codes::AUTH_REGISTRATION_PROOF_INVALID.into(),
        }
    }

    /// Password registration is switched off on this deployment.
    fn password_disabled() -> Self {
        Self::PasswordDisabled {
            code: error_codes::AUTH_PASSWORD_DISABLED.into(),
        }
    }
}

crate::routes::limited_on_accounts!(
    RegisterRejection,
    AUTH_RATE_LIMITED,
    AUTH_REGISTRATION_AT_CAPACITY
);

/// Charge [`budgets::REGISTRATION_SOURCE`] for one registration attempt from `client`, failing
/// closed.
///
/// A counter store that cannot answer refuses the registration with `503`: a limiter an attacker
/// turns off by loading the counter store is not a limiter. A full partition is the limiter
/// working as designed, so it is a `429` with a retry instant rather than an outage.
async fn charge_registration_source(
    counters: &CounterContext,
    client: ClientAddr,
) -> Result<(), RegisterRejection> {
    let key = CounterKey::RegistrationSource(client.source_key());
    counters
        .admit(&key, budgets::REGISTRATION_SOURCE)
        .await
        .map_err(RegisterRejection::from)
}

/// Credentials, plus the two advisory identifiers a client may volunteer.
///
/// `Debug` is hand-written. A derived one would print the password into any log line, panic
/// message or `tracing` field that formatted the request — which is the single worst thing this
/// file could do, and is one `#[derive(Debug)]` away at all times.
/// Neither credential may be empty: the `Json` extractor refuses one with `422` before the
/// handler, so it costs no password hash and counts as no attempt.
#[derive(Schema, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginRequest {
    /// The account's email address.
    #[schema(min_length = 1)]
    pub email: String,

    /// The account's password.
    ///
    /// Verified by the account directory and never retained, logged, or echoed.
    #[schema(min_length = 1)]
    pub password: String,

    /// An advisory device-cohort hash grouping one physical device's re-enrollments.
    ///
    /// Legibility metadata only: no authorization path reads it, and an unusable value is
    /// dropped rather than refused — a sign-in must not fail over a field that gates nothing.
    pub cohort_hash: Option<String>,

    /// The directory device the client claims to be, as a UUID.
    ///
    /// Client-asserted and unverified. Dropped, not refused, when it is not a usable UUID, for
    /// the same reason as `cohort_hash`.
    pub device_id: Option<String>,

    /// The `device_token` an earlier sign-in to this address returned, if the client kept one.
    ///
    /// It opens nothing. It exempts this device from the wait other people's failures at the
    /// address have earned. One that does not verify is ignored, not refused.
    pub device_token: Option<String>,
}

impl fmt::Debug for LoginRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginRequest")
            .field("email", &"<redacted>")
            .field("password", &"<redacted>")
            .field("cohort_hash", &self.cohort_hash)
            .field("device_id", &self.device_id)
            .field("device_token", &"<redacted>")
            .finish()
    }
}

/// The refresh token being exchanged for a new pair.
///
/// `Debug` is hand-written, for the same reason as [`LoginRequest`]: this field is a live
/// credential.
#[derive(Schema, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshRequest {
    /// The refresh token issued by a previous login or refresh.
    #[schema(min_length = 1)]
    pub refresh_token: String,
}

impl fmt::Debug for RefreshRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RefreshRequest")
            .field("refresh_token", &"<redacted>")
            .finish()
    }
}

/// A freshly issued token pair.
///
/// The field names and `expires_by`'s meaning are a live client contract — `capsule-sdk`'s
/// `TokenResponseBody` reads exactly these — so they are preserved verbatim from the Salvo
/// surface. `Debug` is hand-written; both tokens are bearer credentials.
///
/// `Deserialize` is derived so the suite reads the pair back through the same type the server
/// wrote — a test that pulled `access_token` out of a `serde_json::Value` would still pass if
/// the field were renamed on the way out.
#[derive(Schema, Serialize, Deserialize)]
pub struct TokenResponse {
    /// The short-lived credential for ordinary requests.
    pub access_token: String,

    /// The long-lived credential that buys new pairs from `POST /v1/auth/refresh`.
    pub refresh_token: String,

    /// Always `Bearer`.
    pub token_type: String,

    /// The **absolute** Unix-seconds instant `access_token` stops being honoured.
    ///
    /// Absolute rather than a duration, which is what the field has always carried despite its
    /// name; the SDK depends on it.
    pub expires_by: u64,

    /// A token for this device to present at its next sign-in to this address.
    ///
    /// Present after a registration and a password sign-in, absent after a refresh and a provider
    /// sign-in. It opens nothing ([`LoginRequest::device_token`]) and lasts a year; keep it when
    /// signing out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_token: Option<String>,
}

impl TokenResponse {
    /// The same answer, handing the device a token for `address`.
    pub(super) fn for_device(mut self, auth: &AuthContext, address: &AddressHash) -> Self {
        self.device_token = Some(
            auth.account_key()
                .mint_device_token(address, auth.clock().now()),
        );
        self
    }
}

impl fmt::Debug for TokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenResponse")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("token_type", &self.token_type)
            .field("expires_by", &self.expires_by)
            .field(
                "device_token",
                &self.device_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl From<IssuedTokens> for TokenResponse {
    fn from(issued: IssuedTokens) -> Self {
        Self {
            access_token: issued.access_token,
            refresh_token: issued.refresh_token,
            token_type: "Bearer".to_owned(),
            // A pre-epoch deadline is not representable and would mean a token that expired
            // before Unix time began; reporting `0` says "already expired", which is true.
            expires_by: u64::try_from(issued.access_expires_at.as_second()).unwrap_or(0),
            device_token: None,
        }
    }
}

/// What a sign-in can answer with.
///
/// Two statuses, so a `Reply` and not a bare body. Neither is a failure — a second factor being
/// required is the system working — which is why this is not an `ApiError`.
#[derive(Reply)]
pub enum LoginReply {
    /// The account has no second factor, and this is its session.
    #[reply(
        status = 200,
        description = "A session was opened; here is its token pair."
    )]
    Signed(TokenResponse),

    /// The password verified and a code is still needed.
    ///
    /// `202 Accepted`, which is what it is: understood, and not complete. A client that cannot
    /// tell it from `200` gets a body with no `access_token` and fails loudly.
    #[reply(
        status = 202,
        description = "The password verified; a second factor is required to finish."
    )]
    SecondFactorRequired(crate::routes::totp::SecondFactorChallenge),
}

// ===========================================================================================
// Rejections
// ===========================================================================================

/// Why a sign-in was refused.
///
/// Each variant publishes its stable `error.*` code as an RFC 9457 extension member named
/// `code` — the same field name and the same catalog the Salvo `ApiError` used, so a client
/// still localizes the code while the English `detail` stays English. The problem `type` is left
/// at `about:blank`: RFC 9457 wants a URI that resolves to documentation, Capsule has no
/// canonical origin to hang one under yet (`capsule-docs` still carries a `TODO: Get domain
/// later`), and inventing one would publish a link that will never resolve.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum LoginRejection {
    /// No such account, or the wrong password — deliberately one answer.
    #[error("invalid email or password")]
    #[problem(status = 401, title = "Invalid credentials")]
    InvalidCredentials {
        /// The stable catalog code, from `capsule_i18n::error_codes`.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// This deployment accepts sign-in only through its identity provider
    /// (`PASSWORD_AUTH_DISABLED`, #1004), so no password is checked — for any account, including
    /// one that already exists.
    #[error("password sign-in is disabled on this server")]
    #[problem(status = 403, title = "Password sign-in disabled")]
    PasswordDisabled {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// Too many password attempts from this source, at this address, by this device or on this session, or a limiter that is holding as many keys as it will hold.
    #[error("too many password attempts; try again later")]
    #[problem(status = 429, title = "Too many requests")]
    RateLimited {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// How long to wait before retrying, in seconds. Repeated on `Retry-After`.
        #[problem(extension)]
        retry_after: u64,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },

    /// A collaborator could not answer, so the request neither succeeded nor was refused.
    #[error("the sign-in could not be completed")]
    #[problem(status = 503, title = "Service unavailable")]
    Unavailable {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
}

impl LoginRejection {
    fn invalid_credentials() -> Self {
        Self::InvalidCredentials {
            code: error_codes::AUTH_INVALID_CREDENTIALS.into(),
        }
    }

    fn password_disabled() -> Self {
        Self::PasswordDisabled {
            code: error_codes::AUTH_PASSWORD_DISABLED.into(),
        }
    }

    fn unavailable() -> Self {
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::AUTH_UNAVAILABLE.into(),
        }
    }
}

super::limited_on_accounts!(LoginRejection);

/// Why a refresh was refused.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum RefreshRejection {
    /// Too many refreshes of this sign-in. Wait until `retry_after`.
    #[error("the session was refreshed too often; try again later")]
    #[problem(status = 429, title = "Too many attempts")]
    RateLimited {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// How long to wait before retrying, in seconds. An upper bound: one limiter window.
        #[problem(extension)]
        retry_after: u64,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },

    /// The presented token did not verify, had expired, was the wrong kind, or named a session
    /// the server no longer holds.
    ///
    /// One variant for all four on purpose. A client can act on none of the distinctions — every
    /// one of them means "sign in again" — and telling an attacker which of them applied turns
    /// the endpoint into an oracle for live session ids.
    #[error("the session has ended; sign in again")]
    #[problem(status = 401, title = "Session expired")]
    SessionExpired {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The session store could not answer.
    #[error("the session could not be refreshed")]
    #[problem(status = 503, title = "Service unavailable")]
    Unavailable {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
}

super::limited_on_accounts!(RefreshRejection);

impl RefreshRejection {
    fn session_expired() -> Self {
        Self::SessionExpired {
            code: error_codes::AUTH_SESSION_EXPIRED.into(),
        }
    }

    fn unavailable() -> Self {
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::AUTH_UNAVAILABLE.into(),
        }
    }
}

/// Why a sign-out could not be completed.
///
/// One variant: a logout has exactly one way to fail that is not the credential's fault, and
/// the credential's failures belong to [`AccessToken`] rather than here.
#[derive(Debug, thiserror::Error, ApiError)]
#[problem(status = 503, title = "Service unavailable")]
#[error("the session could not be closed")]
pub struct LogoutRejection {
    /// The stable catalog code.
    #[problem(extension)]
    code: crate::problem::Code,
    /// The `Retry-After` header.
    #[problem(headers)]
    retry: RetryAfterHeader,
}

impl LogoutRejection {
    fn unavailable() -> Self {
        Self {
            retry: RetryAfterHeader::outage(),
            code: error_codes::AUTH_UNAVAILABLE.into(),
        }
    }
}

// ===========================================================================================
// Operations
// ===========================================================================================

/// The identity key and proof a registration carries, if both can be read.
fn registration_proof(request: &RegisterRequest) -> Option<RegistrationProof> {
    let decode = |text: &str| BASE64.decode(text).ok();
    RegistrationProof::from_bytes(
        &decode(&request.identity_key)?,
        &decode(&request.identity_proof)?,
    )
    .ok()
}

/// Create an account, and open its first session.
///
/// # Why it signs you in
///
/// The alternative is `201` with no body and a client that immediately posts the same
/// credentials to `/v1/auth/login`, which is one more round trip for one more chance to fail and
/// nothing gained. It also makes the CLI's `capsule register` mean what a person expects: after
/// it, you are registered *and* signed in.
///
/// # What it does not do
///
/// **It does not publish a device directory**, and the account is therefore unable to upload
/// until its client publishes one. That is not an omission here: there is deliberately no
/// account-creation fallback for invariant 7's floor, precisely so that "was this device in the
/// directory" has an honest answer for a brand-new account, and the honest answer is *no*. A
/// client's first action after registering is `POST /v1/auth/devices/directory`.
///
/// # Rate-limited per source
///
/// This is the one unauthenticated write on the surface, and its `409` is an account oracle, so
/// every attempt whose body parses is charged against [`budgets::REGISTRATION_SOURCE`] for the
/// trusted client address **before** the address and password are validated or the registry is
/// asked anything: probing costs the prober whatever the answer. A body the `Json` extractor
/// refuses (`400`/`415`/`422`) never reaches the handler and is not charged; it learns nothing
/// about any account. A spent budget is `429 error.auth.rate_limited` and a full limiter
/// partition `429 error.auth.registration_at_capacity`, both with `Retry-After`; a counter store
/// that cannot answer is `503`, never an admission.
///
/// # `200`, where Salvo answered `201`
///
/// Kynos's `Created` requires a `Location` — a `201` that does not say *where* tells a client
/// something exists and not how to reach it, which is a defect the type refuses to let you
/// commit. This server exposes no URL for an account: `GET /v1/auth/profile` is among the
/// operations not ported to this server. Inventing a location to satisfy a status would be
/// inventing a surface, so the status moved instead. What a caller actually needs — the token
/// pair — is in the body either way.
#[kynos::post("/v1/auth/register", operation_id = "register_user", tag = AuthTag)]
pub async fn register_user(
    Inject(auth): Inject<AuthContext>,
    Inject(counters): Inject<CounterContext>,
    Inject(activity): Inject<ActivityContext>,
    Inject(discovery): Inject<DiscoveryContext>,
    client: ClientAddr,
    Json(request): Json<RegisterRequest>,
) -> Result<Json<TokenResponse>, RegisterRejection> {
    // Before the limiter, and before anything else: a deployment that refuses passwords has no
    // registration surface to protect, so there is nothing to charge and nothing to probe.
    if auth.passwords_disabled() {
        tracing::info!("a registration was refused: password sign-in is disabled");
        return Err(RegisterRejection::password_disabled());
    }

    // Charged first, so a malformed attempt and a probe of a taken address both spend the
    // source's budget. The source is the address the router resolved through the trusted
    // proxies (#704), never a forwarding header taken on its word.
    charge_registration_source(&counters, client).await?;

    // Structural, before anything is written. An address the server cannot use and a password
    // under the floor are both the caller's to fix, and neither should reach a store.
    let email = request.email.trim();
    if email.is_empty() || !email.contains('@') {
        return Err(RegisterRejection::invalid("that is not a usable address"));
    }
    if request.password.chars().count() < MIN_PASSWORD_LENGTH {
        return Err(RegisterRejection::invalid(format!(
            "a password must be at least {MIN_PASSWORD_LENGTH} characters"
        )));
    }

    // Before the hash, which is the expensive step, and before anything is written.
    let proof = registration_proof(&request).ok_or_else(|| {
        tracing::info!("a registration was refused: its identity key or proof cannot be read");
        RegisterRejection::unproven()
    })?;
    if !proof.verify(discovery.info().server_id(), email) {
        tracing::info!("a registration was refused: the identity key did not sign for it");
        return Err(RegisterRejection::unproven());
    }

    let now = auth.clock().now();
    // Minted here rather than by the adapter: the id is a fact about this server's clock, and
    // two adapters minting their own would be two id schemes.
    let user = crate::auth::new_user_id();
    let user = match auth
        .registry()
        .create(
            email,
            &request.password,
            &user,
            &proof.identity_key.to_bytes(),
            now,
        )
        .await
        .map_err(|error: DirectoryError| {
            tracing::error!(%error, "the account registry could not create an account");
            RegisterRejection::unavailable()
        })? {
        Registration::Created(user) => user,
        Registration::AlreadyExists => {
            tracing::info!("a registration was refused: the address is taken");
            return Err(RegisterRejection::AlreadyExists {
                code: error_codes::AUTH_USER_ALREADY_EXISTS.into(),
            });
        }
    };

    // The first session, opened exactly as a sign-in opens one — including
    // `authenticated_at`, because registering *is* a credential presentation and a freshness
    // gate measuring from anything else would be measuring from nothing.
    let session_id = new_session_id();
    let lineage = new_lineage();
    let record = SessionRecord {
        session_id: session_id.clone(),
        user_id: user.clone(),
        lineage: lineage.clone(),
        rotated_from: None,
        created_at: now,
        authenticated_at: now,
        signed_in_at: now,
        last_active_at: now,
        user_agent: None,
        ip_address: None,
        cohort_hash: None,
        device_id: None,
    };
    let refresh_ttl = refresh_lifetime(&auth, &record, now);
    auth.sessions()
        .open_session(record)
        .await
        .map_err(|error| {
            // The account exists and its session does not. Answered as an outage rather than as
            // a failed registration, because it is one: the caller signs in and gets a session.
            store_unavailable(&error, "open the first session of a new account");
            RegisterRejection::unavailable()
        })?;

    let issued = auth
        .tokens()
        .issue(&user, &session_id, &lineage, refresh_ttl)
        .map_err(|error| {
            tracing::error!(%error, "a token pair could not be signed");
            RegisterRejection::unavailable()
        })?;

    tracing::info!(user_id = %user, session_id = %session_id, "registered an account");
    activity
        .record(
            &user,
            ActivityKind::AccountRegistered,
            None,
            Some(session_id.as_str()),
        )
        .await;
    let address = auth.account_key().hash_address(email);
    Ok(Json(
        TokenResponse::from(issued).for_device(&auth, &address),
    ))
}

/// Exchange an email and password for a session — or for a second-factor challenge.
///
/// The two advisory identifiers a client may send — `cohort_hash` and `device_id` — are recorded
/// on the session for the devices listing and gate nothing; an unusable one is dropped rather
/// than refused.
///
/// # No account is ever locked
///
/// Each attempt is charged to its source address, then to the address it presents or, for a
/// device that has signed in there before, to that device's token ([`crate::auth::sign_in`]). A
/// refused attempt is `429` with `Retry-After` before the password is checked, and says nothing
/// about whether the address exists.
///
/// # Two statuses, because there are two outcomes
///
/// An account with a confirmed second factor gets **`202`** and a short-lived
/// challenge: the credentials were accepted and the request is not complete. No session is
/// opened, no cohort is recorded and no refresh token is minted, because none of those may exist
/// for an authentication that has not finished — and the client's advisory identifiers ride the
/// *completing* request instead, since that is what creates the session they describe.
///
/// The retired surface got this wrong in the most consequential way available: it had all four
/// TOTP operations and its login never issued a challenge, so a confirmed second factor gated
/// nothing at all.
#[kynos::post("/v1/auth/login", operation_id = "login_user", tag = AuthTag)]
pub async fn login_user(
    Inject(auth): Inject<AuthContext>,
    Inject(totp): Inject<crate::auth::TotpContext>,
    Inject(counters): Inject<CounterContext>,
    Inject(activity): Inject<ActivityContext>,
    client: ClientAddr,
    Json(request): Json<LoginRequest>,
) -> Result<LoginReply, LoginRejection> {
    // Before the directory is asked anything, so no password is hashed and no account's
    // existence is disclosed (#1004).
    if auth.passwords_disabled() {
        tracing::info!("a sign-in was refused: password sign-in is disabled");
        return Err(LoginRejection::password_disabled());
    }

    sign_in::charge_source(&counters, client.source_key()).await?;
    let address = auth.account_key().hash_address(&request.email);
    let attempt = match sign_in::charge_address(
        &counters,
        auth.account_key(),
        &address,
        request.device_token.as_deref(),
        auth.clock().now(),
    )
    .await
    {
        Ok(attempt) => attempt,
        Err(refusal) => {
            if matches!(refusal, Refusal::Limited { .. }) {
                record_throttled(&auth, &activity, &request.email).await;
            }
            return Err(refusal.into());
        }
    };

    // The password crosses this line once and never comes back: `authenticate` borrows it, and
    // what returns is a decision.
    let outcome = match auth
        .accounts()
        .authenticate(&request.email, &request.password)
        .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::error!(%error, "the account directory could not answer a sign-in");
            sign_in::undecided(&counters, attempt).await;
            return Err(LoginRejection::unavailable());
        }
    };

    let user = match outcome {
        Authentication::Granted(user) => {
            sign_in::succeeded(&counters, attempt).await;
            user
        }
        // The account a refusal names goes to that account's activity log and nowhere else: not
        // into the answer, which is the same for every address, and not onto the response path,
        // where a write made only for an address that exists would show in the response time.
        Authentication::Refused(account) => {
            tracing::info!("a sign-in was refused: the credentials did not match");
            if let Some(user) = account {
                activity.record_detached(&user, ActivityKind::SignInPasswordRefused);
            }
            return Err(LoginRejection::invalid_credentials());
        }
    };

    // Read **after** the password, never before: an enrollment lookup that ran first would
    // answer for an account whose password has not verified, and the difference in timing would
    // say whether the address exists.
    let second_factor = totp
        .enrollments()
        .read(&user)
        .await
        .map_err(|error: DirectoryError| {
            // Fail closed. A sign-in that proceeded because the second-factor store was
            // unreachable is a second factor an attacker turns off by loading that store.
            tracing::error!(%error, user_id = %user, "the second-factor store could not answer");
            LoginRejection::unavailable()
        })?
        .is_some_and(|held| held.state == crate::auth::EnrollmentState::Active);

    if second_factor {
        let challenge = crate::auth::ChallengeId::generate();
        let issued = auth
            .tokens()
            .issue_second_factor(
                &user,
                &challenge,
                auth.clock().now(),
                Some(&address),
                crate::auth::CHALLENGE_TTL,
            )
            .map_err(|error| {
                tracing::error!(%error, "a second-factor challenge could not be signed");
                LoginRejection::unavailable()
            })?;
        tracing::info!(user_id = %user, challenge_id = %challenge, "a sign-in needs a second factor");
        return Ok(LoginReply::SecondFactorRequired(
            crate::routes::totp::SecondFactorChallenge {
                mfa_token: issued.token,
                expires_by: u64::try_from(issued.expires_at.as_second()).unwrap_or(0),
            },
        ));
    }

    let now = auth.clock().now();
    let issued = open_session_for(
        &auth,
        SignIn {
            activity: &activity,
            kind: ActivityKind::SignInPassword,
            authenticated_at: now,
        },
        &user,
        request.cohort_hash.as_deref(),
        request.device_id.as_deref(),
        now,
    )
    .await
    .map_err(|error| {
        store_unavailable(&error, "open a session");
        LoginRejection::unavailable()
    })?;

    Ok(LoginReply::Signed(
        TokenResponse::from(issued).for_device(&auth, &address),
    ))
}

/// Record a sign-in refused before its password was checked, for the account at `email` if there
/// is one.
///
/// The owner learns that somebody is guessing, and the caller learns nothing: the answer is the
/// same whatever this finds, and finding it is one indexed read either way.
async fn record_throttled(auth: &AuthContext, activity: &ActivityContext, email: &str) {
    match auth.accounts().account_at(email).await {
        Ok(Some(user)) => {
            activity.record_detached(&user, ActivityKind::SignInThrottled);
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(%error, "a throttled sign-in could not be recorded against an account");
        }
    }
}

/// Open a session for `user` and mint its pair.
///
/// Shared by the password-only sign-in above, by the second factor's completing request
/// and by the OIDC callback, which is the point: a session opened down one
/// path and not the other is how a TOTP sign-in ends up in the devices view as an unknown,
/// ungrouped device.
///
/// **The OIDC door is not slowed by failed passwords.** They count presentations against the
/// local directory and a federated sign-in presents none, so slowing it would let anyone who can
/// guess passwords at `/v1/auth/login` hold a person out of single sign-on too.
///
/// # Errors
///
/// Returns the store's own error if the session could not be opened, or a
/// [`StoreError::Unavailable`] carrying the signer's complaint if the pair could not be signed —
/// one error type, because both are "the sign-in did not happen and it was not the caller's
/// fault" and every caller answers them identically.
pub(super) async fn open_session_for(
    auth: &AuthContext,
    sign_in: SignIn<'_>,
    user: &UserId,
    cohort_hash: Option<&str>,
    device_id: Option<&str>,
    now: jiff::Timestamp,
) -> Result<IssuedTokens, StoreError> {
    let cohort_hash = normalize_cohort_hash(cohort_hash);
    let device_id = normalize_device_id(device_id);
    let session_id = new_session_id();
    let lineage = new_lineage();

    let record = SessionRecord {
        session_id: session_id.clone(),
        user_id: user.clone(),
        lineage: lineage.clone(),
        rotated_from: None,
        created_at: now,
        // When the credential behind this sign-in was proved, which only the door knows: a
        // password was typed just now, a provider may have answered from an old cookie. A
        // refresh will carry it forward untouched.
        authenticated_at: sign_in.authenticated_at,
        // And the moment the lineage's hard cap measures from, which nothing ever moves.
        signed_in_at: now,
        last_active_at: now,
        // Both always `None` here, as in Salvo. See the module docs.
        user_agent: None,
        ip_address: None,
        cohort_hash: cohort_hash.clone(),
        device_id,
    };
    let refresh_ttl = refresh_lifetime(auth, &record, now);
    auth.sessions().open_session(record).await?;

    // The durable cohort map, written **after** the session and **never** allowed to
    // fail the sign-in. A cohort is legibility metadata: it groups a physical device's
    // re-enrollments in the devices view and gates nothing. Refusing a sign-in because a
    // grouping aid could not be recorded would let an advisory value take down the one
    // operation an account cannot do without — which is the same reason a malformed cohort is
    // dropped rather than rejected.
    if let Some(cohort_hash) = cohort_hash.as_deref()
        && let Err(error) = auth.cohorts().observe(user, cohort_hash, now).await
    {
        tracing::warn!(
            %error,
            user_id = %user,
            "the device-cohort map could not be updated; the sign-in stands"
        );
    }

    // Issued after the record exists, so a token can never name a session the store has not
    // heard of. The refresh lifetime is the record's own remaining life rather than a second
    // constant — a refresh token that outlives its session record verifies and then fails.
    let issued = auth
        .tokens()
        .issue(user, &session_id, &lineage, refresh_ttl)
        .map_err(|error| StoreError::Unavailable {
            store: "session tokens",
            detail: error.to_string(),
        })?;

    tracing::info!(user_id = %user, session_id = %session_id, "opened a session");
    sign_in
        .activity
        .record(user, sign_in.kind, None, Some(session_id.as_str()))
        .await;
    Ok(issued)
}

/// How a session opened by [`open_session_for`] came about: what it rests on, and how it is
/// recorded in the account's activity log.
///
/// The door the sign-in came through — password, second factor, identity provider — is the
/// caller's to name, and the session it opened is the event's subject. Recorded inside the one
/// function every door shares, so no door can open a session the log does not show.
#[derive(Debug, Clone, Copy)]
pub(super) struct SignIn<'a> {
    /// Where the event is recorded.
    pub(super) activity: &'a ActivityContext,
    /// Which sign-in it was.
    pub(super) kind: ActivityKind,
    /// When the credential it rests on was proved, which is what a freshness gate reads
    /// ([`crate::auth::freshness`]).
    pub(super) authenticated_at: jiff::Timestamp,
}

/// How long after a rotation its presented token still answers with the successor.
///
/// A client whose response was lost holds only the token it already spent, and asks again within
/// seconds. Past this it is taken for a copy.
const REFRESH_RETRY_WINDOW: jiff::SignedDuration = jiff::SignedDuration::from_secs(60);

/// How long from `now` a refresh token minted for `record` may live.
///
/// Exactly as long as the store keeps the record, which was opened at its `created_at`: the
/// sliding window, clipped to the lineage's hard cap. A token that outlived its record would
/// verify and then fail, and one that died before it would sign out a device the design says is
/// still signed in.
pub(super) fn refresh_lifetime(
    auth: &AuthContext,
    record: &SessionRecord,
    now: jiff::Timestamp,
) -> jiff::SignedDuration {
    auth.sessions()
        .expires_at(record, record.created_at)
        .duration_since(now)
        .max(jiff::SignedDuration::ZERO)
}

/// Exchange a refresh token for a new pair, rotating the session.
///
/// The presented session is **closed** and a new one opened in its place, so a refresh token is
/// good exactly once. The session's advisory provenance — its cohort hash and device id — is
/// carried across the rotation, or the devices listing would lose track of a device every time
/// its tokens turned over.
///
/// # A token presented twice
///
/// Within a minute of the rotation, and while its successor has not itself been refreshed, the
/// answer is a fresh pair for that successor: a client whose response was lost retries so.
/// Otherwise two parties hold the token and the server cannot tell which is the thief, so every
/// session the sign-in led to is closed and both must sign in again.
#[kynos::post("/v1/auth/refresh", operation_id = "refresh_token", tag = AuthTag)]
pub async fn refresh_token(
    Inject(auth): Inject<AuthContext>,
    Inject(activity): Inject<ActivityContext>,
    Inject(counters): Inject<CounterContext>,
    Json(request): Json<RefreshRequest>,
) -> Result<Json<TokenResponse>, RefreshRejection> {
    // `TokenKind::Refresh` is the argument, not a check somebody has to remember: the Salvo
    // handler never inspected the token's scopes, so an *access* token rotated a session there.
    let presented = auth
        .tokens()
        .verify(&request.refresh_token, TokenKind::Refresh)
        .map_err(|error| {
            tracing::info!(%error, "a refresh was refused: the token was not honoured");
            RefreshRejection::session_expired()
        })?;
    // Keyed on a lineage the signature vouches for, so a caller cannot mint a key by inventing
    // one. A token that does not verify costs a signature check and names nothing to charge.
    // One issued before tokens carried a lineage is charged to its session, which it can refresh
    // once.
    let scope = presented.lineage.as_ref().map_or_else(
        || presented.session.as_str().to_owned(),
        |lineage| lineage.as_str().to_owned(),
    );
    counters
        .admit(&CounterKey::RefreshLineage(scope), budgets::REFRESH_LINEAGE)
        .await?;

    let mut live = auth
        .sessions()
        .read_session(&presented.session)
        .await
        .map_err(|error| {
            store_unavailable(&error, "read a session for refresh");
            RefreshRejection::unavailable()
        })?;
    // Goes round again only when the session was closed and restored since it was last read,
    // which takes a password change each time.
    let current = loop {
        if let Some(record) = live
            && let Some(successor) = rotate(&auth, &presented, record).await?
        {
            break successor;
        }
        match answer_closed(&auth, &activity, &presented).await? {
            Closed::Retried(successor) => break successor,
            Closed::Restored(record) => live = Some(record),
        }
    };

    let refresh_ttl = refresh_lifetime(&auth, &current, auth.clock().now());
    let issued = auth
        .tokens()
        .issue(
            &current.user_id,
            &current.session_id,
            &current.lineage,
            refresh_ttl,
        )
        .map_err(|error| {
            tracing::error!(%error, "a rotated token pair could not be signed");
            RefreshRejection::unavailable()
        })?;
    Ok(Json(TokenResponse::from(issued)))
}

/// Replace `record`, the live session `presented` names, with a successor.
///
/// `None` when something closed the session first: a concurrent sign-out, a password change, or
/// another refresh of the same token. [`answer_closed`] tells which.
async fn rotate(
    auth: &AuthContext,
    presented: &VerifiedToken,
    record: SessionRecord,
) -> Result<Option<SessionRecord>, RefreshRejection> {
    let session = &presented.session;
    if record.user_id != presented.user {
        // Unreachable while the signing key is the server's alone — both halves came out of one
        // token this server signed — and kept because "unreachable while a key is secret" is
        // exactly the assumption worth a cheap check.
        tracing::warn!(
            session_id = %session,
            "a refresh was refused: the token's subject is not the session's owner"
        );
        return Err(RefreshRejection::session_expired());
    }

    // The lifetimes this process was configured with, measured from the issuance that last
    // opened the record. The store already drops a record at the deadline it was opened under,
    // but a restart may have lowered `SESSION_TTL_DAYS` or `SESSION_HARD_CAP_DAYS` since: a
    // record idle past the new window, or a lineage past the new cap, is still held under the
    // old deadline and must end here rather than rotate into an already-expired successor.
    let now = auth.clock().now();
    let deadline = auth.sessions().expires_at(&record, record.created_at);
    if deadline <= now {
        auth.sessions()
            .close_session(session)
            .await
            .map_err(|error| {
                store_unavailable(&error, "close a session past its lifetime");
                RefreshRejection::unavailable()
            })?;
        tracing::info!(
            session_id = %session,
            %deadline,
            "a refresh was refused: the session is past its configured lifetime"
        );
        return Err(RefreshRejection::session_expired());
    }

    let successor = SessionRecord {
        session_id: new_session_id(),
        rotated_from: Some(session.clone()),
        created_at: now,
        last_active_at: now,
        // **`authenticated_at` is carried forward, not reset.** A refresh proves possession of a
        // refresh token, which is not a credential presentation — resetting it would make every
        // re-authentication gate satisfiable by waiting fifteen minutes. `signed_in_at` is
        // carried for the same reason and with higher stakes: resetting it would turn the hard
        // cap into one more sliding window, so a stolen token refreshed daily would never die.
        ..record
    };
    // One step, so no crash and no concurrent request sees the lineage without a session.
    let rotated = auth
        .sessions()
        .rotate_session(session, successor.clone())
        .await
        .map_err(|error| {
            store_unavailable(&error, "rotate a session");
            RefreshRejection::unavailable()
        })?;
    if !rotated {
        tracing::info!(session_id = %session, "a refresh lost the race to rotate its session");
        return Ok(None);
    }
    tracing::info!(
        user_id = %successor.user_id,
        closed_session_id = %session,
        session_id = %successor.session_id,
        "rotated a session"
    );
    Ok(Some(successor))
}

/// What became of a refresh token whose session was found closed, when it is not refused.
#[derive(Debug)]
enum Closed {
    /// It was spent a moment ago, and this is the successor it bought.
    Retried(SessionRecord),
    /// It was never spent: a password change closes every session of the account and puts the
    /// caller's back under its own id, and the session was read in between. Here it is, live.
    Restored(SessionRecord),
}

/// Answer a refresh token whose session was found closed.
///
/// A refusal unless it is one of [`Closed`], and when the lineage is still alive every session of
/// it is closed first: somebody else is refreshing it.
async fn answer_closed(
    auth: &AuthContext,
    activity: &ActivityContext,
    presented: &VerifiedToken,
) -> Result<Closed, RefreshRejection> {
    let session = &presented.session;
    let Some(lineage) = &presented.lineage else {
        tracing::info!(session_id = %session, "a refresh was refused: no live session");
        return Err(RefreshRejection::session_expired());
    };
    let live = auth
        .sessions()
        .session_of_lineage(lineage)
        .await
        .map_err(|error| {
            store_unavailable(&error, "read the lineage of a spent refresh token");
            RefreshRejection::unavailable()
        })?
        .filter(|live| live.user_id == presented.user);
    let Some(live) = live else {
        tracing::info!(session_id = %session, "a refresh was refused: its lineage has ended");
        return Err(RefreshRejection::session_expired());
    };

    if live.session_id == *session {
        tracing::info!(session_id = %session, "a refresh found its session restored: rotating it");
        return Ok(Closed::Restored(live));
    }

    let age = auth.clock().now().duration_since(live.created_at);
    if live.rotated_from.as_ref() == Some(session) && age <= REFRESH_RETRY_WINDOW {
        tracing::info!(
            closed_session_id = %session,
            session_id = %live.session_id,
            "a refresh was retried: answering with the successor it opened"
        );
        return Ok(Closed::Retried(live));
    }

    let closed = auth
        .sessions()
        .close_lineage(lineage)
        .await
        .map_err(|error| {
            store_unavailable(&error, "close a reused lineage");
            RefreshRejection::unavailable()
        })?;
    tracing::warn!(
        user_id = %presented.user,
        session_id = %session,
        %lineage,
        closed = closed.len(),
        "a spent refresh token was replayed: its lineage was revoked"
    );
    for record in &closed {
        activity
            .record(
                &presented.user,
                ActivityKind::LineageRevoked,
                None,
                Some(record.session_id.as_str()),
            )
            .await;
    }
    Err(RefreshRejection::session_expired())
}

/// End the session the presented access token was issued against.
///
/// Idempotent: a session that is already closed, expired, or was never opened produces the same
/// answer, because "there is no longer a session" is what the caller asked for.
#[kynos::post("/v1/auth/logout", operation_id = "logout", tag = AuthTag)]
pub async fn logout(
    Auth(credential): Auth<AccessToken>,
    Inject(auth): Inject<AuthContext>,
    Inject(activity): Inject<ActivityContext>,
) -> Result<NoContent, LogoutRejection> {
    let closed = auth
        .sessions()
        .close_session(&credential.session)
        .await
        .map_err(|error| {
            store_unavailable(&error, "close a session for logout");
            LogoutRejection::unavailable()
        })?;

    if let Some(record) = closed {
        tracing::info!(
            user_id = %record.user_id,
            session_id = %credential.session,
            "closed a session on request"
        );
        activity
            .record(
                &record.user_id,
                ActivityKind::SignOut,
                Some(&credential.session),
                Some(credential.session.as_str()),
            )
            .await;
    } else {
        tracing::debug!(
            session_id = %credential.session,
            "a logout found no live session; the token outlived its record"
        );
    }

    Ok(NoContent)
}

/// A password, re-presented on a session that already exists.
#[derive(Schema, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ReauthenticateRequest {
    /// The account's password.
    #[schema(min_length = 1)]
    pub password: String,
}

/// `Debug` is hand-written so a password never reaches a log line.
impl fmt::Debug for ReauthenticateRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReauthenticateRequest")
            .field("password", &"<redacted>")
            .finish()
    }
}

/// When the re-authenticated session's freshness window last opened.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ReauthenticateResponse {
    /// The moment the credential was accepted, RFC 3339.
    ///
    /// Returned so a client can decide locally whether a gated operation will be admitted,
    /// rather than discovering it from a `403` in the middle of a ceremony.
    pub authenticated_at: String,
}

/// Prove a credential again on the current session, without opening a new one.
///
/// The password's way past the freshness gate sensitive operations enforce (a session opened
/// through a provider has [`crate::routes::oidc::begin_oidc_reauthentication`]), and it exists
/// because without it the gate is unusable: `authenticated_at` is deliberately *not* reset by a
/// refresh, so a user signed in an hour ago would otherwise have to sign out entirely to add a
/// device — and the session they abandoned would linger in their own devices listing.
///
/// It does not mint tokens and does not rotate the session. The caller keeps the credential
/// they already hold; what changes is one timestamp on the record behind it.
///
/// # Errors
///
/// The same refusals as a sign-in, for the same reasons: a wrong password is
/// `401 error.auth.invalid_credentials`, too many attempts are `429`, and the account directory
/// failing is `503`. A caller that guessed a password here learns exactly what it would learn
/// at `/v1/auth/login`, and no more. A deployment that refuses passwords answers
/// `403 error.auth.password_disabled` before the password is checked, as login does.
#[kynos::post(
    "/v1/auth/reauthenticate",
    operation_id = "reauthenticate",
    tag = AuthTag
)]
pub async fn reauthenticate(
    Auth(credential): Auth<AccessToken>,
    Inject(auth): Inject<AuthContext>,
    Inject(counters): Inject<CounterContext>,
    client: ClientAddr,
    Json(request): Json<ReauthenticateRequest>,
) -> Result<Json<ReauthenticateResponse>, LoginRejection> {
    let user = UserId::new(credential.user.as_str());

    // A password presentation like any other, refused for the same reason login is (#1004).
    if auth.passwords_disabled() {
        tracing::info!(%user, "a re-authentication was refused: password sign-in is disabled");
        return Err(LoginRejection::password_disabled());
    }

    // Charged to the session and never to the account, so a stranger's failures cannot stop an
    // owner re-proving, and a stolen session's guesses are bounded.
    sign_in::charge_source(&counters, client.source_key()).await?;
    let attempt = sign_in::charge_session(&counters, &credential.session).await?;

    // The account is the credential's, never a request field: this operation must not be usable
    // to test another account's password.
    let outcome = match auth
        .accounts()
        .authenticate_user(&user, &request.password)
        .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::error!(%error, %user, "the account directory could not answer a re-auth");
            sign_in::undecided(&counters, attempt).await;
            return Err(LoginRejection::unavailable());
        }
    };

    match outcome {
        Authentication::Granted(_) => sign_in::succeeded(&counters, attempt).await,
        Authentication::Refused(_) => {
            tracing::info!(%user, "a re-authentication was refused: the password did not match");
            return Err(LoginRejection::invalid_credentials());
        }
    }

    let now = auth.clock().now();
    let updated = auth
        .sessions()
        .mark_authenticated(&credential.session, now)
        .await
        .map_err(|error| {
            store_unavailable(&error, "mark a session re-authenticated");
            LoginRejection::unavailable()
        })?;

    // A token whose session record is gone verifies but names nothing. Answered as a refused
    // credential rather than as a server fault: from the caller's side the session is over.
    let Some(updated) = updated else {
        tracing::info!(%user, "a re-authentication found no live session");
        return Err(LoginRejection::invalid_credentials());
    };

    tracing::info!(%user, session_id = %credential.session, "a session re-authenticated");
    Ok(Json(ReauthenticateResponse {
        authenticated_at: updated.authenticated_at.to_string(),
    }))
}

/// The challenge a global sign-out is signed over.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct RevokeChallengeResponse {
    /// The single-use token. Burned on the first attempt, successful or not.
    pub challenge: String,
    /// When it stops being redeemable, RFC 3339.
    pub expires_at: String,
}

/// A master-key proof over an issued challenge.
#[derive(Schema, Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct RevokeAllRequest {
    /// The challenge that was issued.
    pub challenge: String,
    /// The account identity key's hybrid signature over `capsule/revoke-all/v1`, a zero byte and
    /// the challenge, canonical CBOR, base64.
    pub proof: String,
}

/// What a global sign-out closed.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct RevokeAllResponse {
    /// How many sessions were closed — the caller's own among them.
    ///
    /// Counted from the records the store actually removed, never from a separately maintained
    /// index. The Salvo implementation read a per-user set that `revoke_session` did not clean
    /// up, so this number inflated by one for every prior refresh; here the record and
    /// its listing entry are one fact, so there is nothing left to disagree.
    pub revoked: u64,
}

/// Why no challenge for a global sign-out was issued.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum RevokeChallengeRejection {
    /// Too many challenges for this account. Wait until `retry_after`.
    #[error("too many global sign-outs were started; try again later")]
    #[problem(status = 429, title = "Too many attempts")]
    RateLimited {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// How long to wait before retrying, in seconds. An upper bound: one limiter window.
        #[problem(extension)]
        retry_after: u64,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },

    /// A store could not answer.
    #[error("the global sign-out could not be started")]
    #[problem(status = 503, title = "Service unavailable")]
    Unavailable {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
}

super::limited_on_accounts!(RevokeChallengeRejection);

/// Why a global sign-out did not happen.
///
/// **Nothing partial happens on any of these.** A refused revoke closes no session, so a client
/// has nothing to clear locally and can retry the whole ceremony.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum RevokeAllRejection {
    /// No readable proof was presented.
    ///
    /// Separate from [`RevokeAllRejection::ProofInvalid`] because the client's remedy differs:
    /// this one is a malformed request, and telling a caller "your base64 is not base64" is not
    /// an oracle about anything.
    #[error("a readable master-key proof is required")]
    #[problem(status = 401, title = "Master-key proof required")]
    ProofRequired {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// A proof was presented and did not establish the account.
    ///
    /// One answer for every reason: an unknown, spent or expired challenge; an account with no
    /// published directory to anchor an identity key; or a signature that does not verify. A
    /// caller learns only that it failed, which is what stops the endpoint being an oracle over
    /// which accounts have published a directory.
    #[error("the master-key proof did not verify")]
    #[problem(status = 401, title = "Master-key proof invalid")]
    ProofInvalid {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// A store could not answer.
    #[error("the global sign-out could not be completed")]
    #[problem(status = 503, title = "Service unavailable")]
    Unavailable {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
}

/// Issue a single-use challenge for a global sign-out.
///
/// **Authenticated by a session token, unlike the revoke itself.** That is not a contradiction
/// of the ceremony's asymmetry: a challenge is worthless without the identity key, so handing
/// one to a stolen token costs nothing — while issuing them unauthenticated would make this an
/// oracle for whether an account exists. The account comes from the credential and never from a
/// request field, so a caller cannot ask for somebody else's challenge.
#[kynos::post(
    "/v1/auth/logout/all/challenge",
    operation_id = "revoke_all_challenge",
    tag = AuthTag
)]
pub async fn revoke_all_challenge(
    Auth(credential): Auth<AccessToken>,
    Inject(auth): Inject<AuthContext>,
    Inject(counters): Inject<CounterContext>,
) -> Result<Json<RevokeChallengeResponse>, RevokeChallengeRejection> {
    let user = UserId::new(credential.user.as_str());
    counters
        .admit(
            &CounterKey::SignOutChallenge(user.clone()),
            budgets::SIGN_OUT_CHALLENGE,
        )
        .await?;
    // Full-entropy and unguessable: a challenge that could be predicted would let an attacker
    // who has separately obtained a signature pre-compute a proof.
    let token = ChallengeToken::new(Uuid::new_v4().to_string());
    let issued_at = auth.clock().now();

    auth.challenges()
        .issue(
            &token,
            RevokeAllChallenge {
                user_id: user.clone(),
                issued_at,
            },
        )
        .await
        .map_err(|error| {
            store_unavailable(&error, "issue a revoke-all challenge");
            RevokeChallengeRejection::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::AUTH_UNAVAILABLE.into(),
            }
        })?;

    tracing::info!(user_id = %user, "issued a revoke-all challenge");
    Ok(Json(RevokeChallengeResponse {
        challenge: token.as_str().to_owned(),
        expires_at: crate::store::deadline(issued_at, auth.challenges().ttl()).to_string(),
    }))
}

/// Close every session for the account the proof establishes.
///
/// **No `Auth`, deliberately.** design/authentication.md gates this on proof of master-key
/// possession *instead of* a session token, and the reason is the damage scenario: an attacker
/// holding a stolen token could otherwise invoke "log out of all devices" and lock the
/// legitimate user out of every device they own. Requiring the identity key means a stolen
/// token can revoke only itself. The account is established by the burned challenge, so there
/// is no account field for a caller to aim at either.
///
/// The caller's own session goes with the rest. That is the ceremony, not an oversight.
#[kynos::post("/v1/auth/logout/all", operation_id = "revoke_all", tag = AuthTag)]
pub async fn revoke_all(
    Inject(auth): Inject<AuthContext>,
    Inject(directories): Inject<crate::directory::DeviceDirectoryContext>,
    Inject(activity): Inject<ActivityContext>,
    Json(request): Json<RevokeAllRequest>,
) -> Result<Json<RevokeAllResponse>, RevokeAllRejection> {
    let proof_bytes = BASE64.decode(request.proof.trim()).map_err(|error| {
        tracing::info!(%error, "a revoke-all proof was not base64");
        RevokeAllRejection::ProofRequired {
            code: error_codes::AUTH_REVOKE_PROOF_REQUIRED.into(),
        }
    })?;
    let Ok(signature) =
        capsule_core::cbor::from_slice::<capsule_core::crypto::keys::HybridSignature>(&proof_bytes)
    else {
        tracing::info!("a revoke-all proof was not a decodable hybrid signature");
        return Err(RevokeAllRejection::ProofRequired {
            code: error_codes::AUTH_REVOKE_PROOF_REQUIRED.into(),
        });
    };

    // Burned first, and burned whatever happens next. A challenge that survived a failed
    // attempt would let an attacker grind signatures against a live one; this costs a
    // legitimate user one extra round trip and is the whole reason `consume` has no read-only
    // sibling.
    let token = ChallengeToken::new(request.challenge.clone());
    let claimed = auth.challenges().consume(&token).await.map_err(|error| {
        store_unavailable(&error, "consume a revoke-all challenge");
        RevokeAllRejection::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::AUTH_UNAVAILABLE.into(),
        }
    })?;

    let Some(claimed) = claimed else {
        tracing::info!("a revoke-all presented an unknown, spent or expired challenge");
        return Err(RevokeAllRejection::invalid());
    };

    // The anchor, not a key the request supplied. A proof checked against a
    // caller-supplied key would prove only that the caller can sign something, which is not a
    // fact about the account.
    let published = directories
        .store()
        .fetch(&claimed.user_id)
        .await
        .map_err(|error| {
            store_unavailable(&error, "read a device directory for a revoke-all");
            RevokeAllRejection::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::AUTH_UNAVAILABLE.into(),
            }
        })?;

    let Some(published) = published else {
        // An account with no published directory has no anchor and therefore cannot use this
        // ceremony. Answered identically to a bad signature so the endpoint does not report
        // which accounts have published.
        tracing::info!(user_id = %claimed.user_id, "a revoke-all found no anchored directory");
        return Err(RevokeAllRejection::invalid());
    };

    let Ok(identity_key) =
        capsule_core::crypto::keys::HybridVerifyingKey::from_bytes(&published.identity_key)
    else {
        tracing::error!(
            user_id = %claimed.user_id,
            "a stored identity anchor could not be read; the account cannot revoke globally"
        );
        return Err(RevokeAllRejection::invalid());
    };

    if !capsule_core::crypto::revoke::verify_revoke_all_proof(
        &identity_key,
        &request.challenge,
        &signature,
    ) {
        tracing::warn!(
            user_id = %claimed.user_id,
            "a revoke-all proof did not verify under the account's identity anchor"
        );
        return Err(RevokeAllRejection::invalid());
    }

    let closed = auth
        .sessions()
        .close_all_for_user(&claimed.user_id)
        .await
        .map_err(|error| {
            store_unavailable(&error, "close every session for a revoke-all");
            RevokeAllRejection::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::AUTH_UNAVAILABLE.into(),
            }
        })?;

    tracing::info!(
        user_id = %claimed.user_id,
        revoked = closed.len(),
        "a global sign-out closed every session for an account"
    );
    activity
        .record(
            &claimed.user_id,
            ActivityKind::SessionsRevokedAll,
            None,
            None,
        )
        .await;
    Ok(Json(RevokeAllResponse {
        revoked: closed.len() as u64,
    }))
}

impl RevokeAllRejection {
    /// The one answer every failed proof gets.
    fn invalid() -> Self {
        Self::ProofInvalid {
            code: error_codes::AUTH_REVOKE_PROOF_INVALID.into(),
        }
    }
}

// ===========================================================================================
// Helpers
// ===========================================================================================

/// A new session identifier.
///
/// UUIDv7, per the Identifiers rule: a session id is a new id, and its creation time is not a
/// secret — the record carries `created_at` in the clear beside it.
pub(super) fn new_session_id() -> SessionId {
    SessionId::new(Uuid::now_v7().to_string())
}

/// A new lineage: what every session descending from one sign-in shares.
fn new_lineage() -> LineageId {
    LineageId::new(Uuid::now_v7().to_string())
}

/// One log line for every store failure, so a support report can name the operation.
fn store_unavailable(error: &StoreError, doing: &'static str) {
    tracing::error!(%error, operation = doing, "the session store could not answer");
}

/// The advisory cohort hash, or `None` if it is not one worth keeping.
///
/// Trimmed, and dropped when empty or implausibly long. Never refused: the value gates nothing,
/// so failing a sign-in over it would be a security-irrelevant field taking down a security
/// operation.
fn normalize_cohort_hash(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_COHORT_HASH_LEN {
        return None;
    }
    Some(trimmed.to_owned())
}

/// The asserted device id as a `Uuid`, or `None` if it is not a usable one.
///
/// Parsed once, here, so nothing below this point re-normalizes a string — which is exactly what
/// [`SessionRecord::device_id`] being a `Uuid` is for. The nil UUID is refused because it is
/// what a client sends when it has no device id and did not check.
fn normalize_device_id(raw: Option<&str>) -> Option<Uuid> {
    let parsed = Uuid::parse_str(raw?.trim()).ok()?;
    (!parsed.is_nil()).then_some(parsed)
}

#[cfg(test)]
mod tests;

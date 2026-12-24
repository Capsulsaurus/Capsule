//! SDK-owned authentication: the session/token store and the auto-refresh engine.
//!
//! This is the "SDK owns the complete user flow" foundation: native apps call
//! [`AuthClient::login`], then build their typed clients over the [`Session`], then
//! [`Session::logout`] — they never juggle raw access tokens. The store keeps the access + refresh
//! token pair and:
//!
//! - runs a quick **asynchronous pre-flight expiry check** before each request and
//!   refreshes proactively when the access token is within the refresh skew of
//!   expiry (`Session::valid_access_token`);
//! - **single-flights** refreshes — concurrent callers that all see a stale token
//!   coalesce onto one network refresh (`Session::ensure_refreshed`);
//! - **retries once on `401`**: an authenticated request that the server rejects is
//!   refreshed once and replayed, so a token that expired between the pre-flight
//!   check and the wire is transparently recovered.
//!
//! Each request is a generated operation of the server's contract; what lives here is token
//! *orchestration*: the pre-flight refresh, the `401`-retry-once replay, and the session store they
//! mutate. Auth requests are [`crate::net::RetryClass::Interactive`]; the full backoff ladder lives
//! in [`crate::net`].
//!
//! The browser leg between [`AuthClient::begin_oidc_login`] and
//! [`AuthClient::complete_oidc_login`] is the platform's: a loopback listener on the CLI, `ASWebAuthenticationSession` on iOS.
//! The ceremony is bound to the client that began it: the begin leg mints a secret the
//! [`OidcAuthorization`] keeps and sends only its hash, and the complete leg presents the secret
//! and refuses a redirect carrying a `state` it did not begin (issue #517).
//!
//! The device-grant legs (RFC 8628, issue #635: [`AuthClient::begin_oidc_device_login`] and
//! [`AuthClient::poll_oidc_device_login`]) are two calls, the
//! begin binding the ceremony to this client the same way, and the poll answering
//! [`OidcDevicePoll`] — keep polling, slow down, or the [`LoginOutcome`] a password login gives.
//! The wait between polls is the caller's; these send one request each.
//!
//! [`AuthClient::sign_in_options`] reads which sign-ins the server offers from its `server-info`
//! record, so a client can leave out a password form the
//! server would refuse (`auth.password_disabled`, issue #1004). It is advice: the server's own
//! `403 error.auth.password_disabled` stays the authority.
//!
//! ## Testing
//!
//! The wire flows (login/refresh/logout, `401` recovery, error mapping) are proven
//! against a focused in-process mock HTTP server rather than a booted server: booting one
//! from this crate would invert the dependency — the *server* dev-depends on this crate, not
//! the other way round — and a mock keeps every wire case deterministic. The round
//! trip against the real router, over a real socket, lives where the dependency points:
//! `capsule-server/tests/sdk_client.rs`. The pre-flight and single-flight guarantees are proven with an injected
//! [`Clock`] — no sleeps, no wall-clock dependence.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::primitives::PROTOCOL_VERSION;
use capsule_core::crypto::registration::RegistrationProof;
use capsule_i18n::error_codes;
use jiff::Timestamp;
use secrecy::{ExposeSecret, SecretString};
use tokio::sync::{Mutex, RwLock};
use tracing::instrument;

use crate::client::wire::{Failed, Pace, Screening, Wire, root_of};
use crate::client::{EXPIRED_TOKEN_CODE, absent_unless, problem_code};
use crate::deadline::instant_after;
use crate::net::negotiation::UpgradeRequired;
use crate::net::{ExchangeProgress, RequestBounds};
use crate::rest;

/// Default pre-flight refresh window: refresh once the access token is within this
/// many seconds of expiry, so an in-flight request never races the boundary.
const DEFAULT_REFRESH_SKEW_SECS: i64 = 30;

// ─── Clock seam ──────────────────────────────────────────────────────────────

/// Wall-clock seam so token-expiry logic is deterministically testable.
///
/// Production uses [`SystemClock`]; tests inject a controllable clock to exercise
/// pre-flight refresh and single-flight without sleeping.
pub trait Clock: Send + Sync {
    /// The current wall-clock instant.
    fn now(&self) -> Timestamp;
}

/// The production [`Clock`], backed by the system wall clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}

// ─── Errors ──────────────────────────────────────────────────────────────────

/// Everything the auth flows can fail with. Callers switch on the typed variant
/// (never a bare HTTP status); [`AuthError::error_code`] yields the stable
/// `error.*` catalog code for client localization where one applies.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// The server will not take this client's writes: it answered `426`, or the window it
    /// advertised already refuses this build (issue #674). Update the app.
    #[error(transparent)]
    UpgradeRequired(Box<UpgradeRequired>),
    /// The configured base URL could not be parsed.
    #[error("invalid base URL {url:?}: {reason}")]
    InvalidBaseUrl {
        /// The offending URL.
        url: String,
        /// Why it was rejected.
        reason: String,
    },
    /// Login was rejected: the credentials were wrong.
    #[error("invalid credentials")]
    InvalidCredentials,
    /// The server asked the client to back off.
    ///
    /// One variant for every `429`, because the client's response is the same: wait
    /// `retry_after_secs` and try again. `code` keeps which cause the server named (a spent
    /// budget `error.auth.rate_limited`, a full limiter `error.auth.registration_at_capacity`),
    /// so [`AuthError::error_code`] renders the server's own message.
    #[error("rate limited; retry after {retry_after_secs}s")]
    RateLimited {
        /// Seconds to wait before retrying, from the `Retry-After` header.
        retry_after_secs: u64,
        /// The server's `error.*` code, when it sent one; `error.auth.rate_limited` otherwise.
        code: Option<String>,
    },
    /// The session is gone (refresh token expired or revoked). The user must
    /// re-authenticate interactively.
    #[error("session expired or revoked; interactive re-authentication required")]
    SessionExpired,
    /// An authenticated operation was attempted with no active session.
    #[error("no active session; call login() first")]
    NotAuthenticated,

    /// A code is needed and this caller cannot ask for one.
    ///
    /// Only produced by [`LoginOutcome::into_session`]: the login itself answers a
    /// [`LoginOutcome`], because a second factor is the system working rather than a failure.
    #[error("this account requires a second factor; complete the sign-in with a code")]
    SecondFactorRequired,

    /// The server has no identity provider (`error.auth.oidc_not_configured`).
    ///
    /// A client that read `auth.oidc: null` from `server-info` never sees this; one that offered
    /// the option anyway does.
    #[error("single sign-on is not configured on this server")]
    OidcNotConfigured,
    /// The redirect URI this client asked for is not one the server admits
    /// (`error.auth.oidc_redirect_invalid`). A client or deployment misconfiguration.
    #[error("the server will not send a person back to this redirect URI")]
    OidcRedirectInvalid,
    /// The callback was refused: the ceremony expired or was replayed, the provider refused the
    /// exchange, or the ID token failed a check. Every one means "start the sign-in again", so
    /// they are one variant; `code` says which for a log line.
    #[error("the sign-in through the identity provider was refused ({})", code.as_deref().unwrap_or("no code"))]
    OidcRejected {
        /// The server's `error.auth.oidc_*` code, when it sent one.
        code: Option<String>,
    },
    /// The identity provider asserted an address that already has a local account
    /// (`error.auth.oidc_address_taken`). Never linked by address: the person signs in with that
    /// account's password, or the server's operator links the two.
    #[error(
        "an account with that address already exists and is not linked to this sign-in; use its \
         password, or ask the server's operator to link it"
    )]
    OidcAddressTaken,
    /// A re-authentication came back without proving a fresh credential for this session's own
    /// account (`error.auth.oidc_not_reauthenticated`). The session is unchanged; try again and
    /// sign in at the provider as the same person.
    #[error("the identity provider did not confirm a fresh sign-in to this account")]
    OidcNotReauthenticated,
    /// The server's identity provider does not offer the device authorization grant
    /// (`error.auth.oidc_device_unsupported`): sign in with the browser flow instead.
    #[error("the identity provider does not offer signing in without a browser")]
    OidcDeviceUnsupported,
    /// The person declined the device sign-in at the identity provider
    /// (`error.auth.oidc_device_denied`).
    #[error("the sign-in was declined at the identity provider")]
    OidcDeviceDenied,
    /// The device sign-in is over: expired, already used, or not this client's
    /// (`error.auth.oidc_device_expired`). Start again.
    #[error("the sign-in code expired or was already used")]
    OidcDeviceExpired,
    /// The generated client could not reach the server, or could not build the request.
    ///
    /// DNS, connection, TLS or timeout: the class and the endpoint are what a caller acts on.
    #[error("could not reach {endpoint}: {detail}")]
    Network {
        /// Which auth endpoint was being reached.
        endpoint: &'static str,
        /// The generated client's own description.
        detail: String,
    },
    /// A server response the client does not model.
    #[error("unexpected {status} response from {endpoint}: {detail}")]
    Unexpected {
        /// HTTP status code.
        status: u16,
        /// Which auth endpoint produced it.
        endpoint: &'static str,
        /// English detail message from the server body, if any.
        detail: String,
        /// Stable `error.*` catalog code from the server body, if any.
        code: Option<String>,
    },
    /// A success response whose body did not match the token contract.
    #[error("malformed server response from {endpoint}: {reason}")]
    MalformedResponse {
        /// Which auth endpoint produced it.
        endpoint: &'static str,
        /// What was wrong with the body.
        reason: String,
    },
}

impl From<UpgradeRequired> for AuthError {
    fn from(refusal: UpgradeRequired) -> Self {
        Self::UpgradeRequired(Box::new(refusal))
    }
}

impl AuthError {
    /// The stable `error.*` catalog code a client localizes, when one applies.
    ///
    /// The English [`Display`](std::fmt::Display) form is the developer/log detail;
    /// clients render a localized high-level message from this code (mirrors the
    /// server's `ApiError { error, code }` contract).
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::InvalidCredentials => Some(error_codes::AUTH_INVALID_CREDENTIALS),
            Self::RateLimited { code, .. } => {
                Some(code.as_deref().unwrap_or(error_codes::AUTH_RATE_LIMITED))
            }
            Self::OidcNotConfigured => Some(error_codes::AUTH_OIDC_NOT_CONFIGURED),
            Self::OidcRedirectInvalid => Some(error_codes::AUTH_OIDC_REDIRECT_INVALID),
            Self::OidcAddressTaken => Some(error_codes::AUTH_OIDC_ADDRESS_TAKEN),
            Self::OidcNotReauthenticated => Some(error_codes::AUTH_OIDC_NOT_REAUTHENTICATED),
            Self::OidcDeviceUnsupported => Some(error_codes::AUTH_OIDC_DEVICE_UNSUPPORTED),
            Self::OidcDeviceDenied => Some(error_codes::AUTH_OIDC_DEVICE_DENIED),
            Self::OidcDeviceExpired => Some(error_codes::AUTH_OIDC_DEVICE_EXPIRED),
            Self::OidcRejected { code } | Self::Unexpected { code, .. } => code.as_deref(),
            Self::UpgradeRequired(refusal) => Some(refusal.error_code()),
            _ => None,
        }
    }
}

/// Which auth endpoint a wire error came from — drives status→variant mapping.
#[derive(Clone, Copy)]
enum Endpoint {
    Register,
    Login,
    VerifyTotp,
    TotpEnroll,
    TotpConfirm,
    TotpDisable,
    Refresh,
    Logout,
    Reauthenticate,
    ChangeAccountId,
    OidcAuthorize,
    OidcReauthenticate,
    OidcCallback,
    OidcDevice,
    OidcDevicePoll,
    ServerInfo,
}

impl Endpoint {
    fn name(self) -> &'static str {
        match self {
            Self::Register => "register",
            Self::Login => "login",
            Self::VerifyTotp => "login/verify-totp",
            Self::TotpEnroll => "totp/enroll",
            Self::TotpConfirm => "totp/verify-enrollment",
            Self::TotpDisable => "totp/disable",
            Self::Refresh => "refresh",
            Self::Logout => "logout",
            Self::Reauthenticate => "reauthenticate",
            Self::ChangeAccountId => "account-id",
            Self::OidcAuthorize => "oidc/authorize",
            Self::OidcReauthenticate => "oidc/reauthenticate",
            Self::OidcCallback => "oidc/callback",
            Self::OidcDevice => "oidc/device",
            Self::OidcDevicePoll => "oidc/device/poll",
            Self::ServerInfo => "server-info",
        }
    }

    /// What a `401` from this endpoint means.
    fn unauthorized_error(self, code: Option<String>) -> AuthError {
        match self {
            // Registration does not authenticate an existing session, so a `401` from
            // it is not a real ceremony outcome; treat it as a credential rejection.
            Self::Register | Self::Login => AuthError::InvalidCredentials,
            // `VerifyTotp` is here rather than beside `Login`, and it is not an oversight that
            // it reads the same as a refresh: a `401` completing a second factor means the
            // challenge expired or the code did not verify, and both send the caller back to
            // the password — which is what `SessionExpired` says. Neither is a *credential*
            // rejection, because the password already verified to get this far.
            Self::VerifyTotp
            | Self::TotpEnroll
            | Self::TotpConfirm
            | Self::TotpDisable
            | Self::Refresh
            | Self::Logout
            | Self::OidcReauthenticate => AuthError::SessionExpired,
            // Two `401`s: the password was wrong, or the session it was presented on is gone.
            Self::ChangeAccountId => AuthError::SessionExpired,
            Self::Reauthenticate => {
                if code.as_deref() == Some(error_codes::REQUEST_UNAUTHENTICATED) {
                    AuthError::SessionExpired
                } else {
                    AuthError::InvalidCredentials
                }
            }
            // The callback's three `401`s — a spent state, a refused exchange, a refused token —
            // all mean "start again"; the code is kept for the log. The authorize declares no
            // `401`, so one from it is a server this client does not model.
            // The poll's remaining `401`s — a refused exchange, a refused token — are the
            // callback's and mean the same; its denial and expiry are matched by code first.
            Self::OidcCallback | Self::OidcDevicePoll => AuthError::OidcRejected { code },
            // The record is unauthenticated, so a `401` from it is a server this client does not
            // model either.
            Self::OidcAuthorize | Self::OidcDevice | Self::ServerInfo => AuthError::Unexpected {
                status: 401,
                endpoint: self.name(),
                detail: String::new(),
                code,
            },
        }
    }

    /// The typed refusals only the OIDC endpoints make, matched on the catalog code.
    fn oidc_refusal(self, status: u16, code: Option<&str>) -> Option<AuthError> {
        match (self, status, code) {
            (
                Self::OidcAuthorize | Self::OidcReauthenticate | Self::OidcDevice,
                404,
                Some(error_codes::AUTH_OIDC_NOT_CONFIGURED),
            ) => Some(AuthError::OidcNotConfigured),
            (
                Self::OidcAuthorize | Self::OidcReauthenticate,
                400,
                Some(error_codes::AUTH_OIDC_REDIRECT_INVALID),
            ) => Some(AuthError::OidcRedirectInvalid),
            (Self::OidcCallback, 403, Some(error_codes::AUTH_OIDC_NOT_REAUTHENTICATED)) => {
                Some(AuthError::OidcNotReauthenticated)
            }
            (
                Self::OidcCallback | Self::OidcDevicePoll,
                409,
                Some(error_codes::AUTH_OIDC_ADDRESS_TAKEN),
            ) => Some(AuthError::OidcAddressTaken),
            (Self::OidcDevice, 404, Some(error_codes::AUTH_OIDC_DEVICE_UNSUPPORTED)) => {
                Some(AuthError::OidcDeviceUnsupported)
            }
            (Self::OidcDevicePoll, 401, Some(error_codes::AUTH_OIDC_DEVICE_DENIED)) => {
                Some(AuthError::OidcDeviceDenied)
            }
            (Self::OidcDevicePoll, 401, Some(error_codes::AUTH_OIDC_DEVICE_EXPIRED)) => {
                Some(AuthError::OidcDeviceExpired)
            }
            _ => None,
        }
    }
}

// ─── Wire types ──────────────────────────────────────────────────────────────

/// What a sign-in, a registration or a refresh is answered with.
///
/// `expires_in` is how many seconds the access token is honoured for. Only a password
/// sign-in or a registration returns a device token.
type TokenResponseBody = rest::types::TokenResponse;

// ─── Token store ─────────────────────────────────────────────────────────────

/// The stored token pair for an active session.
#[derive(Clone)]
struct TokenSet {
    access_token: SecretString,
    refresh_token: SecretString,
    /// When the access token expires on this device's clock: `expires_in` after its answer arrived.
    access_expires_at: Timestamp,
}

impl TokenSet {
    fn received(body: TokenResponseBody, now: Timestamp) -> Self {
        Self {
            access_token: body.access_token.into(),
            refresh_token: body.refresh_token.into(),
            access_expires_at: instant_after(now, body.expires_in),
        }
    }
}

/// A session's token material for handing to the platform's secure storage so a
/// session survives process restarts. The SDK owns the store and refresh logic;
/// the platform owns only the at-rest bytes.
#[derive(Clone)]
pub struct PersistedSession {
    /// The current access token.
    pub access_token: SecretString,
    /// The current refresh token.
    pub refresh_token: SecretString,
    /// When the access token expires on this device's clock, Unix seconds.
    pub access_expires_at_unix: i64,
}

// ─── Endpoints ───────────────────────────────────────────────────────────────

/// The server root the generated client is built on: the auth base with its `/v1/auth` suffix
/// removed, or the base itself when it carries none.
fn server_root(base_url: &str) -> Result<String, AuthError> {
    // Validate scheme/host up front so a bad base fails at construction, not at first request.
    url::Url::parse(base_url).map_err(|e| AuthError::InvalidBaseUrl {
        url: base_url.to_string(),
        reason: e.to_string(),
    })?;
    Ok(root_of(base_url))
}

/// A begun sign-in through the identity provider.
///
/// The platform sends the person to `authorization_url`, receives the provider's redirect at
/// the `redirect_uri` it named, and hands this value with the redirect's `state` and `code` to
/// [`AuthClient::complete_oidc_login`]. Good once, and for `expires_in`.
///
/// It is the client's half of the ceremony, and the client must keep it — in memory, or in the
/// platform's secure storage where the browser leg can outlive the process — because the
/// callback is refused without its `binding` (issue #517). Never send any of it anywhere but
/// back to [`AuthClient::complete_oidc_login`].
///
/// No `Debug`: the state is the key to the pending ceremony, the URL carries it, and the binding
/// is the secret that proves this client began it.
pub struct OidcAuthorization {
    /// Where to send the person. Carries the whole authorization request in its query.
    pub authorization_url: String,
    /// The `state` the provider's redirect will echo.
    pub state: SecretString,
    /// The secret binding the ceremony to this client: 256 random bits, unpadded base64url.
    ///
    /// Only its S256 hash went to the server, at the authorize; the callback presents the
    /// secret itself, so a `state` and `code` that some other client began — an attacker's,
    /// carried to this one — cannot be completed here.
    pub binding: SecretString,
    /// How long the ceremony can be redeemed, in seconds from when it began.
    pub expires_in: u64,
}

/// How much a `slow_down` raises a device sign-in's polling interval by (RFC 8628 §3.5). The
/// server raises its own copy by the same amount, which is why the new interval is never sent.
pub const DEVICE_SLOW_DOWN_STEP_SECS: u64 = 5;

/// A begun device sign-in through the identity provider (RFC 8628, issue #635).
///
/// The platform shows the person `user_code` and `verification_uri` — or renders
/// `verification_uri_complete` as a link or QR code — and polls
/// [`AuthClient::poll_oidc_device_login`] with this value, waiting `interval_secs` before the
/// first poll and between every poll, until it answers something other than
/// [`OidcDevicePoll::Pending`] or `expires_in` passes. On [`OidcDevicePoll::SlowDown`], call
/// [`slow_down`](Self::slow_down) before waiting again.
///
/// Keep it as an [`OidcAuthorization`] is kept: the `binding` is what the server checks on every
/// poll, and only its hash was sent. No `Debug`: the handle and the binding are a live credential.
pub struct OidcDeviceAuthorization {
    /// The handle the server polls the provider under. The server's own; not the device code.
    pub handle: SecretString,
    /// The secret binding the ceremony to this client: 256 random bits, unpadded base64url.
    pub binding: SecretString,
    /// The code the person types at the verification page. Show it exactly.
    pub user_code: String,
    /// Where the person goes, on any device with a browser, to type the code.
    pub verification_uri: String,
    /// The same address with the code already in it, when the provider offers one.
    pub verification_uri_complete: Option<String>,
    /// How many seconds to wait before each poll, raised by [`slow_down`](Self::slow_down).
    pub interval_secs: u64,
    /// How long the ceremony is honoured, in seconds from when it began.
    pub expires_in: u64,
}

impl OidcDeviceAuthorization {
    /// Raise the interval by [`DEVICE_SLOW_DOWN_STEP_SECS`], as RFC 8628 §3.5 requires on every
    /// `slow_down` — the server did the same, so the two stay in step.
    pub fn slow_down(&mut self) {
        self.interval_secs = self
            .interval_secs
            .saturating_add(DEVICE_SLOW_DOWN_STEP_SECS);
    }
}

/// What one device poll answered.
pub enum OidcDevicePoll {
    /// The person has not finished at the provider. Wait the interval and poll again.
    Pending,
    /// Polled too soon, or the provider asked to slow down. Call
    /// [`OidcDeviceAuthorization::slow_down`], wait, and poll again.
    SlowDown,
    /// The sign-in finished: exactly what [`AuthClient::login`] answers.
    Complete(LoginOutcome),
}

/// A fresh client binding for one OIDC ceremony: 256 random bits, unpadded base64url.
fn fresh_oidc_binding() -> SecretString {
    use base64::Engine as _;
    let bytes = capsule_core::crypto::rng::random_array::<32>();
    SecretString::from(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

/// The S256 hash of `binding` — unpadded base64url of its SHA-256 (RFC 7636 §4.2's derivation),
/// the `binding_challenge` the authorize carries.
fn oidc_binding_challenge(binding: &SecretString) -> String {
    use base64::Engine as _;
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(binding.expose_secret().as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

/// How a server signs people in, as its `.well-known/capsule/server-info` record publishes it.
///
/// Advisory, by contract: the server refuses a password it does not accept with
/// `403 error.auth.password_disabled` whatever a client read here, so this decides only what a
/// client offers — never whether a request is safe to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInOptions {
    /// The server's canonical origin.
    pub server_id: String,
    /// Whether the server has an identity provider (`auth.oidc` is not `null`).
    pub oidc: bool,
    /// Whether the server refuses password registration and sign-in
    /// (`auth.password_disabled`). A server that predates the switch omits the field, and a
    /// missing field reads `false`: that server accepts passwords.
    pub password_disabled: bool,
}

/// What a password login answered with.
///
/// Two variants because the server has two outcomes and says so with a status: `200` with a
/// token pair, `202` with a challenge. Neither is a failure — an account having a second factor
/// is the system working — which is why this is a value rather than an `AuthError` variant.
///
/// A caller that only supports passwords should match on this and say so, rather than treating
/// the challenge as an error it cannot describe.
///
/// No `Debug`. [`Session`] holds live tokens and deliberately has none, and the challenge here is
/// a credential in its own right — deriving one would put half a sign-in in any log line that
/// formatted the value.
pub enum LoginOutcome {
    /// The account has no second factor, and this is its session.
    Session(Session),
    /// The password verified and a code is still needed.
    SecondFactorRequired {
        /// The challenge to present to
        /// [`verify_second_factor`](AuthClient::verify_second_factor). Good once, and for five
        /// minutes.
        mfa_token: SecretString,
        /// How long the challenge is honoured, in seconds from the sign-in.
        expires_in: u64,
    },
}

impl LoginOutcome {
    /// The session, if the sign-in finished.
    ///
    /// A convenience for the callers that genuinely cannot prompt — an automated one, or a test
    /// against an account known to have no second factor. It returns an error rather than
    /// panicking, because "this account needs a code and I cannot ask for one" is a runtime
    /// condition rather than a programming mistake.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::SecondFactorRequired`] when a code is needed.
    pub fn into_session(self) -> Result<Session, AuthError> {
        match self {
            Self::Session(session) => Ok(session),
            Self::SecondFactorRequired { .. } => Err(AuthError::SecondFactorRequired),
        }
    }
}

// ─── AuthClient (entry point) ────────────────────────────────────────────────

/// The unauthenticated entry point: turns credentials (or a persisted session)
/// into an authenticated [`Session`].
#[derive(Clone)]
pub struct AuthClient {
    http: crate::net::HttpClient,
    root: Arc<str>,
    /// The generated client over the same transport, for the operations that are not token
    /// orchestration (the OIDC legs).
    rest: Arc<rest::Client>,
    clock: Arc<dyn Clock>,
    refresh_skew_secs: i64,
    /// The advisory device-cohort hash to ride every session-creation request. `None` ⇒ nothing is
    /// sent — the server behaves identically
    /// (the cohort hash is advisory only). Computed by the platform app from its
    /// primary identifier via [`crate::cohort`] and set with
    /// [`with_cohort_hash`](AuthClient::with_cohort_hash).
    cohort_hash: Option<Arc<str>>,
    /// What an earlier sign-in at this server returned, presented with a password sign-in.
    device_token: Option<SecretString>,
}

impl AuthClient {
    /// Build a client against the auth base URL (e.g. `https://api.example.com/auth`).
    pub fn new(base_url: &str) -> Result<Self, AuthError> {
        // The SDK's one HTTP client: every request this client sends — and every request a
        // `Session` built from it executes on behalf of the upload, album and verify paths —
        // carries the protocol handshake the server's gate requires.
        let http =
            crate::net::trust::http_client_for(base_url).map_err(|error| AuthError::Network {
                endpoint: "client",
                detail: error.to_string(),
            })?;
        Self::from_parts(
            base_url,
            Arc::new(SystemClock),
            http,
            DEFAULT_REFRESH_SKEW_SECS,
        )
    }

    /// Assemble a client from explicit parts (clock + HTTP client + skew). Used by
    /// [`AuthClient::new`] and by tests that inject a controllable clock.
    ///
    /// `http` **must** come from [`crate::net::http_builder`] or [`crate::net::http_client`]: a
    /// client built any other way sends no protocol handshake, and every gated route refuses it.
    fn from_parts(
        base_url: &str,
        clock: Arc<dyn Clock>,
        http: crate::net::HttpClient,
        refresh_skew_secs: i64,
    ) -> Result<Self, AuthError> {
        let root = server_root(base_url)?;
        // Executed on `http` (and so carrying its handshake headers), latching the window like
        // the typed client (issue #674). The OIDC legs are session upkeep, so only the server's
        // own `426` refuses them — see `Screening::ServerOnly`.
        let backend: Arc<dyn rest::HttpBackend> = Arc::new(crate::client::Negotiate::observing(
            crate::net::backend(http.clone()),
        ));
        let rest = crate::net::generated_client(backend, &root).map_err(|reason| {
            AuthError::InvalidBaseUrl {
                url: base_url.to_string(),
                reason,
            }
        })?;
        Ok(Self {
            http,
            root: Arc::from(root),
            rest: Arc::new(rest),
            clock,
            refresh_skew_secs,
            cohort_hash: None,
            device_token: None,
        })
    }

    /// Present `token`, which [`Session::device_token`] returned from an earlier sign-in at this
    /// server, with every password sign-in from this client.
    ///
    /// It keeps a device that has signed in before from waiting while strangers guess at its
    /// address. It proves nothing else: the password is still checked, and the server ignores a
    /// token it did not issue for the address being signed in to.
    #[must_use]
    pub fn with_device_token(mut self, token: SecretString) -> Self {
        self.device_token = Some(token);
        self
    }

    /// Attach the advisory device-cohort hash that rides every subsequent
    /// session-creation request (login/register) from this client.
    ///
    /// The value is a lowercase-hex SHA-256 digest computed by the platform app from
    /// its primary identifier and the account's `user_id`
    /// ([`crate::cohort::compute_cohort_hash`]). It is a **grouping aid only** — the
    /// server never reads it for any authorization decision. Not setting it
    /// (the default) is fully legal: nothing is sent and the server behaves
    /// identically.
    #[must_use]
    pub fn with_cohort_hash(mut self, cohort_hash: String) -> Self {
        self.cohort_hash = Some(Arc::from(cohort_hash));
        self
    }

    /// The advisory cohort hash this client rides, if configured.
    fn cohort(&self) -> Option<&str> {
        self.cohort_hash.as_deref()
    }

    /// Authenticate with email + password, returning an authenticated [`Session`].
    ///
    /// If a cohort hash is configured ([`with_cohort_hash`](AuthClient::with_cohort_hash))
    /// it rides the request body; otherwise the field is omitted entirely.
    #[instrument(skip_all)]
    pub async fn login(&self, email: &str, password: &str) -> Result<LoginOutcome, AuthError> {
        tracing::info!(
            cohort_emitted = self.cohort().is_some(),
            "authenticating via password login"
        );
        let wire = upkeep(&self.http, &self.root, Endpoint::Login)?;
        let answer = wire
            .client()
            .login_user(
                rest::LoginUserParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
                rest::types::LoginRequest {
                    email: email.to_owned(),
                    password: password.to_owned(),
                    cohort_hash: absent_unless(self.cohort().map(str::to_owned)),
                    device_id: rest::Nullable::Absent,
                    device_token: absent_unless(
                        self.device_token
                            .as_ref()
                            .map(|token| token.expose_secret().to_owned()),
                    ),
                },
            )
            .await;
        // A `200` is a session and a `202` is a challenge: the status is where the server puts
        // the distinction, and the generated enum is exactly that status made a type.
        let outcome = match upkept(Endpoint::Login, &wire, answer)?.into_inner() {
            rest::LoginUserResponse::Status202(challenge) => {
                tracing::info!("the sign-in needs a second factor");
                LoginOutcome::SecondFactorRequired {
                    mfa_token: SecretString::from(challenge.mfa_token),
                    expires_in: challenge.expires_in,
                }
            }
            rest::LoginUserResponse::Status200(pair) => {
                let session = self.signed_in(*pair);
                tracing::info!("the sign-in succeeded; session established");
                LoginOutcome::Session(session)
            }
        };
        tracing::info!("login answered");
        Ok(outcome)
    }

    /// Read how this server signs people in from its unauthenticated
    /// `.well-known/capsule/server-info` record (one generated call, nothing sent but the
    /// handshake).
    ///
    /// # Errors
    ///
    /// [`AuthError::Network`] when the server cannot be reached, [`AuthError::Unexpected`] for a
    /// status the record does not answer with, and [`AuthError::MalformedResponse`] for a body
    /// that is not the record. A caller treats every one as "unknown" rather than as a refusal:
    /// the record is advisory.
    #[instrument(skip_all)]
    pub async fn sign_in_options(&self) -> Result<SignInOptions, AuthError> {
        let info = self
            .rest
            .server_info()
            .await
            .map_err(|error| {
                map_rest_error(
                    Endpoint::ServerInfo,
                    error,
                    |rest::ServerInfoError(problem)| Some(problem),
                )
            })?
            .into_inner();
        let options = SignInOptions {
            server_id: info.server_id,
            oidc: info.auth.oidc.is_value(),
            password_disabled: info.auth.password_disabled.unwrap_or(false),
        };
        tracing::debug!(
            oidc = options.oidc,
            password_disabled = options.password_disabled,
            "read the server's sign-in options"
        );
        Ok(options)
    }

    /// Begin a sign-in through the server's identity provider.
    ///
    /// `redirect_uri` is where the provider will send the person back — this client's own
    /// callback, which the server admits if it is the deployment's configured one or a loopback
    /// IP literal on any port (the shape a CLI's or desktop app's listener has). What comes back
    /// is where to send the person, the `state` the redirect will echo, and the secret `binding`
    /// this client keeps: a fresh one per ceremony, of which only the hash is sent.
    ///
    /// # Errors
    ///
    /// [`AuthError::OidcNotConfigured`] when the server has no provider,
    /// [`AuthError::OidcRedirectInvalid`] when it refuses the redirect.
    #[instrument(skip_all)]
    pub async fn begin_oidc_login(
        &self,
        redirect_uri: &str,
    ) -> Result<OidcAuthorization, AuthError> {
        tracing::info!("beginning a sign-in through the identity provider");
        let binding = fresh_oidc_binding();
        let body = self
            .rest
            .begin_oidc_login(
                rest::BeginOidcLoginParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
                rest::types::OidcAuthorizeRequest {
                    redirect_uri: redirect_uri.to_owned(),
                    binding_challenge: oidc_binding_challenge(&binding),
                },
            )
            .await
            .map_err(|error| {
                map_rest_error(Endpoint::OidcAuthorize, error, |refused| match refused {
                    rest::BeginOidcLoginError::Status400(problem)
                    | rest::BeginOidcLoginError::Status404(problem)
                    | rest::BeginOidcLoginError::Status408(problem)
                    | rest::BeginOidcLoginError::Status415(problem)
                    | rest::BeginOidcLoginError::Status422(problem)
                    | rest::BeginOidcLoginError::Status425(problem)
                    | rest::BeginOidcLoginError::Status426(problem)
                    | rest::BeginOidcLoginError::Status429(problem)
                    | rest::BeginOidcLoginError::Status503(problem)
                    | rest::BeginOidcLoginError::Status413(problem) => Some(*problem),
                })
            })?
            .into_inner();
        Ok(OidcAuthorization {
            authorization_url: body.authorization_url,
            state: SecretString::from(body.state),
            binding,
            expires_in: body.expires_in,
        })
    }

    /// Finish a sign-in through the identity provider with what its redirect carried.
    ///
    /// Answers a [`LoginOutcome`] exactly as [`login`](AuthClient::login) does — a session, or a
    /// second-factor challenge for an account that enrolled one — and the configured cohort hash
    /// rides this request, because this is the one that opens the session.
    ///
    /// `pending` is what [`begin_oidc_login`](AuthClient::begin_oidc_login) answered;
    /// `redirect_state` and `code` are what the provider's redirect carried. A redirect whose
    /// `state` is not the one this client began is refused here, before anything is sent: it is
    /// someone else's ceremony arriving at this client (RFC 6749 §10.12). The server makes the
    /// same refusal on the `binding`, which is what holds when a client skips this check.
    ///
    /// # Errors
    ///
    /// [`AuthError::OidcRejected`] for a redirect carrying another ceremony's `state`, a spent or
    /// expired `state`, a refused exchange or a refused ID token (start again);
    /// [`AuthError::OidcAddressTaken`] when the provider asserted an address that already has a
    /// local account.
    #[instrument(skip_all)]
    pub async fn complete_oidc_login(
        &self,
        pending: &OidcAuthorization,
        redirect_state: &str,
        code: &str,
    ) -> Result<LoginOutcome, AuthError> {
        tracing::info!(
            cohort_emitted = self.cohort().is_some(),
            "completing a sign-in through the identity provider"
        );
        // The status is the discriminator, as on the password login; the generated enum is
        // exactly that status made a type.
        match self.oidc_callback(pending, redirect_state, code).await? {
            rest::CompleteOidcLoginResponse::Status202(challenge) => {
                tracing::info!("the identity provider sign-in needs a second factor");
                Ok(LoginOutcome::SecondFactorRequired {
                    mfa_token: SecretString::from(challenge.mfa_token),
                    expires_in: challenge.expires_in,
                })
            }
            rest::CompleteOidcLoginResponse::Status200(pair) => {
                let session = self.signed_in(*pair);
                tracing::info!("the identity provider sign-in succeeded; session established");
                Ok(LoginOutcome::Session(session))
            }
            rest::CompleteOidcLoginResponse::Status204 => Err(AuthError::MalformedResponse {
                endpoint: Endpoint::OidcCallback.name(),
                reason: "a sign-in was answered as a re-authentication".to_owned(),
            }),
        }
    }

    /// Begin proving a credential again on `session`, through the server's identity provider.
    ///
    /// For an account with no password: some operations (adding a device, replacing the recovery
    /// backup) are refused once a session's credential is more than a few minutes old. The
    /// provider is told to ask the person again whatever cookie it holds. Finish with
    /// [`complete_oidc_reauthentication`](AuthClient::complete_oidc_reauthentication); the
    /// session keeps its tokens throughout.
    ///
    /// # Errors
    ///
    /// Those of [`begin_oidc_login`](AuthClient::begin_oidc_login), and
    /// [`AuthError::SessionExpired`] when `session` is over.
    #[instrument(skip_all)]
    pub async fn begin_oidc_reauthentication(
        &self,
        session: &Session,
        redirect_uri: &str,
    ) -> Result<OidcAuthorization, AuthError> {
        tracing::info!("beginning a re-authentication through the identity provider");
        let binding = fresh_oidc_binding();
        let body = session
            .typed_client()?
            .begin_oidc_reauthentication(
                rest::BeginOidcReauthenticationParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
                rest::types::OidcAuthorizeRequest {
                    redirect_uri: redirect_uri.to_owned(),
                    binding_challenge: oidc_binding_challenge(&binding),
                },
            )
            .await
            .map_err(|error| {
                map_rest_error(
                    Endpoint::OidcReauthenticate,
                    error,
                    |refused| match refused {
                        rest::BeginOidcReauthenticationError::Status400(problem)
                        | rest::BeginOidcReauthenticationError::Status401(problem)
                        | rest::BeginOidcReauthenticationError::Status403(problem)
                        | rest::BeginOidcReauthenticationError::Status404(problem)
                        | rest::BeginOidcReauthenticationError::Status408(problem)
                        | rest::BeginOidcReauthenticationError::Status413(problem)
                        | rest::BeginOidcReauthenticationError::Status415(problem)
                        | rest::BeginOidcReauthenticationError::Status422(problem)
                        | rest::BeginOidcReauthenticationError::Status425(problem)
                        | rest::BeginOidcReauthenticationError::Status426(problem)
                        | rest::BeginOidcReauthenticationError::Status429(problem)
                        | rest::BeginOidcReauthenticationError::Status503(problem) => {
                            Some(*problem)
                        }
                    },
                )
            })?
            .into_inner();
        Ok(OidcAuthorization {
            authorization_url: body.authorization_url,
            state: SecretString::from(body.state),
            binding,
            expires_in: body.expires_in,
        })
    }

    /// Finish a re-authentication with what the provider's redirect carried.
    ///
    /// On success the session that began it is fresh again. It holds the tokens it held.
    ///
    /// # Errors
    ///
    /// [`AuthError::OidcNotReauthenticated`] when the provider did not say the person had just
    /// presented a credential, or they signed in there as somebody else;
    /// [`AuthError::OidcRejected`] for a ceremony that expired, or whose session ended meanwhile.
    #[instrument(skip_all)]
    pub async fn complete_oidc_reauthentication(
        &self,
        pending: &OidcAuthorization,
        redirect_state: &str,
        code: &str,
    ) -> Result<(), AuthError> {
        match self.oidc_callback(pending, redirect_state, code).await? {
            rest::CompleteOidcLoginResponse::Status204 => {
                tracing::info!("the session re-authenticated through the identity provider");
                Ok(())
            }
            rest::CompleteOidcLoginResponse::Status200(_)
            | rest::CompleteOidcLoginResponse::Status202(_) => Err(AuthError::MalformedResponse {
                endpoint: Endpoint::OidcCallback.name(),
                reason: "a re-authentication was answered as a sign-in".to_owned(),
            }),
        }
    }

    /// The callback both ceremonies end in: refuse another client's redirect, then redeem.
    async fn oidc_callback(
        &self,
        pending: &OidcAuthorization,
        redirect_state: &str,
        code: &str,
    ) -> Result<rest::CompleteOidcLoginResponse, AuthError> {
        if redirect_state != pending.state.expose_secret() {
            // The code the server gives a `state` it does not hold for this client: the remedy
            // is the same, and a client localizes one code rather than two.
            tracing::warn!(
                "an identity provider redirect carried a state this client did not begin; refused"
            );
            return Err(AuthError::OidcRejected {
                code: Some(error_codes::AUTH_OIDC_STATE_INVALID.to_owned()),
            });
        }
        Ok(self
            .rest
            .complete_oidc_login(
                rest::CompleteOidcLoginParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
                rest::types::OidcCallbackRequest {
                    state: pending.state.expose_secret().to_owned(),
                    code: code.to_owned(),
                    binding_verifier: pending.binding.expose_secret().to_owned(),
                    cohort_hash: absent_unless(self.cohort().map(str::to_owned)),
                    device_id: rest::Nullable::Absent,
                },
            )
            .await
            .map_err(|error| {
                map_rest_error(Endpoint::OidcCallback, error, |refused| match refused {
                    rest::CompleteOidcLoginError::Status400(problem)
                    | rest::CompleteOidcLoginError::Status401(problem)
                    | rest::CompleteOidcLoginError::Status403(problem)
                    | rest::CompleteOidcLoginError::Status408(problem)
                    | rest::CompleteOidcLoginError::Status409(problem)
                    | rest::CompleteOidcLoginError::Status415(problem)
                    | rest::CompleteOidcLoginError::Status422(problem)
                    | rest::CompleteOidcLoginError::Status425(problem)
                    | rest::CompleteOidcLoginError::Status426(problem)
                    | rest::CompleteOidcLoginError::Status429(problem)
                    | rest::CompleteOidcLoginError::Status503(problem)
                    | rest::CompleteOidcLoginError::Status413(problem) => Some(*problem),
                })
            })?
            .into_inner())
    }

    /// Begin a sign-in through the server's identity provider for a client with no browser of
    /// its own (RFC 8628, issue #635).
    ///
    /// What comes back is what to show the person and the handle to poll with, bound to this
    /// client by a fresh secret of which only the hash is sent.
    ///
    /// # Errors
    ///
    /// [`AuthError::OidcNotConfigured`] when the server has no provider,
    /// [`AuthError::OidcDeviceUnsupported`] when its provider does not offer the grant,
    /// [`AuthError::RateLimited`] when too many were begun.
    #[instrument(skip_all)]
    pub async fn begin_oidc_device_login(&self) -> Result<OidcDeviceAuthorization, AuthError> {
        tracing::info!("beginning a device sign-in through the identity provider");
        let binding = fresh_oidc_binding();
        let body = self
            .rest
            .begin_oidc_device_login(
                rest::BeginOidcDeviceLoginParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
                rest::types::OidcDeviceRequest {
                    binding_challenge: oidc_binding_challenge(&binding),
                },
            )
            .await
            .map_err(|error| {
                map_rest_error(Endpoint::OidcDevice, error, |refused| match refused {
                    rest::BeginOidcDeviceLoginError::Status400(problem)
                    | rest::BeginOidcDeviceLoginError::Status404(problem)
                    | rest::BeginOidcDeviceLoginError::Status408(problem)
                    | rest::BeginOidcDeviceLoginError::Status415(problem)
                    | rest::BeginOidcDeviceLoginError::Status422(problem)
                    | rest::BeginOidcDeviceLoginError::Status425(problem)
                    | rest::BeginOidcDeviceLoginError::Status426(problem)
                    | rest::BeginOidcDeviceLoginError::Status429(problem)
                    | rest::BeginOidcDeviceLoginError::Status503(problem)
                    | rest::BeginOidcDeviceLoginError::Status413(problem) => Some(*problem),
                })
            })?
            .into_inner();
        tracing::info!(
            interval_secs = body.interval,
            "the device sign-in began; waiting for the person"
        );
        Ok(OidcDeviceAuthorization {
            handle: SecretString::from(body.handle),
            binding,
            user_code: body.user_code,
            verification_uri: body.verification_uri,
            verification_uri_complete: body.verification_uri_complete.into_option(),
            interval_secs: body.interval,
            expires_in: body.expires_in,
        })
    }

    /// Poll a device sign-in once (RFC 8628, issue #635).
    ///
    /// [`OidcDevicePoll::Pending`] and [`OidcDevicePoll::SlowDown`] are RFC 8628's "keep
    /// polling"; [`OidcDevicePoll::Complete`] is exactly what [`login`](AuthClient::login)
    /// answers — a session, or a second-factor challenge — and the configured cohort hash rides
    /// this request, because it is the one that opens the session. Waiting is the caller's: this
    /// sends one request and returns.
    ///
    /// # Errors
    ///
    /// [`AuthError::OidcDeviceDenied`] when the person declined, [`AuthError::OidcDeviceExpired`]
    /// when the ceremony is over, [`AuthError::OidcRejected`] for a refused exchange or ID
    /// token, [`AuthError::OidcAddressTaken`] as on the callback.
    #[instrument(skip_all)]
    pub async fn poll_oidc_device_login(
        &self,
        pending: &OidcDeviceAuthorization,
    ) -> Result<OidcDevicePoll, AuthError> {
        let answer = self
            .rest
            .poll_oidc_device_login(
                rest::PollOidcDeviceLoginParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
                rest::types::OidcDevicePollRequest {
                    handle: pending.handle.expose_secret().to_owned(),
                    binding_verifier: pending.binding.expose_secret().to_owned(),
                    cohort_hash: absent_unless(self.cohort().map(str::to_owned)),
                    device_id: rest::Nullable::Absent,
                },
            )
            .await;
        let answer =
            match answer {
                Ok(answer) => answer.into_inner(),
                Err(rest::Error::Api(refused)) if keeps_polling(refused.inner()).is_some() => {
                    let poll = keeps_polling(refused.inner()).unwrap_or(OidcDevicePoll::Pending);
                    tracing::debug!(
                        slow_down = matches!(poll, OidcDevicePoll::SlowDown),
                        "the device sign-in is not finished"
                    );
                    return Ok(poll);
                }
                Err(error) => {
                    return Err(map_rest_error(Endpoint::OidcDevicePoll, error, |refused| {
                        match refused {
                            rest::PollOidcDeviceLoginError::Status400(problem)
                            | rest::PollOidcDeviceLoginError::Status401(problem)
                            | rest::PollOidcDeviceLoginError::Status408(problem)
                            | rest::PollOidcDeviceLoginError::Status409(problem)
                            | rest::PollOidcDeviceLoginError::Status415(problem)
                            | rest::PollOidcDeviceLoginError::Status422(problem)
                            | rest::PollOidcDeviceLoginError::Status425(problem)
                            | rest::PollOidcDeviceLoginError::Status426(problem)
                            | rest::PollOidcDeviceLoginError::Status429(problem)
                            | rest::PollOidcDeviceLoginError::Status503(problem)
                            | rest::PollOidcDeviceLoginError::Status413(problem) => Some(*problem),
                        }
                    }));
                }
            };
        let outcome = match answer {
            rest::PollOidcDeviceLoginResponse::Status202(challenge) => {
                tracing::info!("the device sign-in needs a second factor");
                LoginOutcome::SecondFactorRequired {
                    mfa_token: SecretString::from(challenge.mfa_token),
                    expires_in: challenge.expires_in,
                }
            }
            rest::PollOidcDeviceLoginResponse::Status200(pair) => {
                let session = self.signed_in(*pair);
                tracing::info!("the device sign-in succeeded; session established");
                LoginOutcome::Session(session)
            }
        };
        Ok(OidcDevicePoll::Complete(outcome))
    }

    /// Complete a sign-in with the code an authenticator app is showing.
    ///
    /// `mfa_token` is the challenge [`LoginOutcome::SecondFactorRequired`] carried. It is good
    /// once and for five minutes; a code is good once, full stop, so a retry after a wrong code
    /// re-uses the same challenge and a retry after a *right* one has to start from the password.
    #[instrument(skip_all)]
    pub async fn verify_second_factor(
        &self,
        mfa_token: &SecretString,
        totp_code: &str,
    ) -> Result<Session, AuthError> {
        let wire = upkeep(&self.http, &self.root, Endpoint::VerifyTotp)?;
        let answer = wire
            .client()
            .totp_verify_login(
                rest::TotpVerifyLoginParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
                rest::types::VerifyLoginRequest {
                    mfa_token: mfa_token.expose_secret().to_owned(),
                    totp_code: totp_code.to_owned(),
                    // The cohort rides here rather than on the login: this is the request that
                    // opens the session.
                    cohort_hash: absent_unless(self.cohort().map(str::to_owned)),
                    device_id: rest::Nullable::Absent,
                },
            )
            .await;
        let body = upkept(Endpoint::VerifyTotp, &wire, answer)?.into_inner();
        let session = self.signed_in(body);
        tracing::info!("second factor accepted; session established");
        Ok(session)
    }

    /// Create a new account and return an authenticated [`Session`] (the server
    /// issues tokens on registration).
    ///
    /// `proof` is the identity key's signature over `email` and the server's published id,
    /// which [`sign_in_options`](Self::sign_in_options) reads. A client with a library makes it
    /// with [`Workspace::registration_proof`]. The server anchors the account to that key for
    /// good, so the caller must have stored the key before it calls this.
    ///
    /// [`Workspace::registration_proof`]: capsule_library::lifecycle::Workspace::registration_proof
    #[instrument(skip_all)]
    pub async fn register(
        &self,
        email: &str,
        password: &str,
        proof: &RegistrationProof,
    ) -> Result<Session, AuthError> {
        tracing::info!("registering a new account");
        let wire = upkeep(&self.http, &self.root, Endpoint::Register)?;
        let answer = wire
            .client()
            .register_user(
                rest::RegisterUserParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
                rest::types::RegisterRequestRequired {
                    email: email.to_owned(),
                    password: password.to_owned(),
                    identity_key: BASE64.encode(proof.identity_key.to_bytes()),
                    identity_proof: BASE64.encode(proof.signature.to_bytes()),
                },
            )
            .await;
        let body = upkept(Endpoint::Register, &wire, answer)?.into_inner();
        let session = self.signed_in(body);
        tracing::info!("registration succeeded; session established");
        Ok(session)
    }

    /// Rebuild a [`Session`] from a persisted token set (e.g. loaded from the
    /// platform keychain at launch). The next request pre-flight-refreshes if the
    /// restored access token is already stale.
    pub fn resume(&self, persisted: PersistedSession) -> Result<Session, AuthError> {
        let access_expires_at =
            Timestamp::from_second(persisted.access_expires_at_unix).map_err(|e| {
                AuthError::MalformedResponse {
                    endpoint: "resume",
                    reason: e.to_string(),
                }
            })?;
        Ok(self.session_with_tokens(
            TokenSet {
                access_token: persisted.access_token,
                refresh_token: persisted.refresh_token,
                access_expires_at,
            },
            None,
        ))
    }

    /// The session a sign-in opened, with the device token it came with.
    fn signed_in(&self, body: TokenResponseBody) -> Session {
        let device_token = body
            .device_token
            .as_option()
            .cloned()
            .map(SecretString::from);
        let tokens = TokenSet::received(body, self.clock.now());
        self.session_with_tokens(tokens, device_token)
    }

    fn session_with_tokens(&self, tokens: TokenSet, device_token: Option<SecretString>) -> Session {
        Session {
            http: self.http.clone(),
            moved: None,
            root: self.root.clone(),
            clock: self.clock.clone(),
            refresh_skew_secs: self.refresh_skew_secs,
            inner: Arc::new(SessionInner {
                tokens: RwLock::new(Some(tokens)),
                refresh_gate: Mutex::new(()),
                device_token,
            }),
        }
    }
}

// ─── Session (authenticated handle) ──────────────────────────────────────────

/// Shared mutable session state. `tokens` is the store; `refresh_gate` serializes
/// refreshes so concurrent callers single-flight.
struct SessionInner {
    tokens: RwLock<Option<TokenSet>>,
    refresh_gate: Mutex<()>,
    /// What the sign-in that opened this session returned for the next one.
    device_token: Option<SecretString>,
}

/// Whether `error` is the server refusing the bearer token itself: a `401` carrying
/// [`EXPIRED_TOKEN_CODE`]. The code is read from the raw body where the problem did not decode.
pub(crate) fn token_refused<E>(error: &rest::Error<E>) -> bool
where
    E: rest::ApiErrorBody<Body = rest::types::CodedProblem>,
{
    if error.status() != Some(http::StatusCode::UNAUTHORIZED) {
        return false;
    }
    let code = match error {
        rest::Error::Decode { body, .. } | rest::Error::UnexpectedStatus { body, .. } => {
            problem_code(body)
        }
        _ => error.api_body().map(|problem| problem.code.clone()),
    };
    code.as_deref() == Some(EXPIRED_TOKEN_CODE)
}

/// What prompted a refresh, and therefore how to decide (under the single-flight
/// gate) whether the refresh is still needed or a concurrent caller already did it.
enum RefreshTrigger {
    /// The pre-flight expiry check fired; skip if the stored token is now fresh.
    PreFlight,
    /// A request was rejected with `401` carrying this (now-stale) access token;
    /// skip if the stored token has since been rotated to a different one.
    Rejected(String),
}

impl RefreshTrigger {
    fn label(&self) -> &'static str {
        match self {
            Self::PreFlight => "pre_flight",
            Self::Rejected(_) => "unauthorized",
        }
    }
}

/// An authenticated session. Cheaply cloneable — every clone shares one token
/// store and one single-flight gate, so refreshes coalesce across clones and tasks.
#[derive(Clone)]
pub struct Session {
    /// What this session's own server is reached on.
    http: crate::net::HttpClient,
    /// A server's address and the client to reach it on instead ([`Self::with_http_client`]).
    moved: Option<(Arc<str>, crate::net::HttpClient)>,
    root: Arc<str>,
    clock: Arc<dyn Clock>,
    refresh_skew_secs: i64,
    inner: Arc<SessionInner>,
}

impl Session {
    /// This session — the same token store and refresh gate — sending what goes to the server at
    /// `server_url` through `http`. A client trusts one server's private CA
    /// ([`crate::net::trust`]), so any other server is still reached on a client of its own.
    ///
    /// How a transfer leaves a path behind: a new path generation builds a new client
    /// ([`GenerationPool`](crate::net::path::GenerationPool)), and requests sent through it never
    /// ride a connection pooled on the old path. `http` **must** come from
    /// [`crate::net::http_builder`] or [`crate::net::http_client`], so it carries the handshake.
    #[must_use]
    pub fn with_http_client(&self, server_url: &str, http: crate::net::HttpClient) -> Self {
        Self {
            moved: Some((Arc::from(server_url), http)),
            ..self.clone()
        }
    }

    /// Whether the session currently holds tokens.
    pub async fn is_authenticated(&self) -> bool {
        self.inner.tokens.read().await.is_some()
    }

    /// Snapshot the token material for the platform's secure storage. `None` if the
    /// session has been logged out.
    pub async fn export(&self) -> Option<PersistedSession> {
        let guard = self.inner.tokens.read().await;
        guard.as_ref().map(|tokens| PersistedSession {
            access_token: tokens.access_token.clone(),
            refresh_token: tokens.refresh_token.clone(),
            access_expires_at_unix: tokens.access_expires_at.as_second(),
        })
    }

    /// The HTTP client a request to the server at `url` leaves on: the one it was moved to, this
    /// session's own for its own server, and the process's shared one for any other.
    pub(crate) fn http_for(&self, url: &str) -> Result<crate::net::HttpClient, String> {
        use crate::net::trust::{same_origin, shared_client};
        match &self.moved {
            Some((server, http)) if same_origin(server, url) => Ok(http.clone()),
            _ if same_origin(&self.root, url) => Ok(self.http.clone()),
            _ => shared_client(url).map_err(|error| error.to_string()),
        }
    }

    /// The HTTP client `endpoint`, one of this session's own server's, is called on.
    fn own_http(&self, endpoint: Endpoint) -> Result<crate::net::HttpClient, AuthError> {
        self.http_for(&self.root)
            .map_err(|detail| AuthError::Network {
                endpoint: endpoint.name(),
                detail,
            })
    }

    /// The generated client for the API at `root`, sending on [`Self::http_for`] it. It carries no credential: [`call`](Self::call) gives it one per call.
    pub(crate) fn api_client(&self, root: &str) -> Result<rest::Client, String> {
        crate::client::negotiated_client(self.http_for(root)?, root)
    }

    /// Run one generated operation with this session's bearer, refreshing once and calling
    /// `send` again if the server answers that the token is refused. A `401` with any other code,
    /// or none, is not the token's (`refused` tells, see [`token_refused`]): it is the operation's own refusal, and is returned as it arrived: replaying it would
    /// run the operation twice and spend the refresh token for nothing.
    ///
    /// A failure of the session itself is the outer error, typed, so a caller can tell a sign-in
    /// that is over from a request the server refused. `send` builds its request each time it is
    /// called, so a streamed body is never replayed half-read.
    #[instrument(skip_all)]
    pub(crate) async fn call<T, E, F, Fut>(
        &self,
        client: &rest::Client,
        refused: impl Fn(&rest::Error<E>) -> bool,
        send: F,
    ) -> Result<Result<T, rest::Error<E>>, AuthError>
    where
        F: Fn(rest::Client) -> Fut,
        Fut: Future<Output = Result<T, rest::Error<E>>>,
    {
        let token = self.valid_access_token().await?;
        let answer = send(client.clone().with_bearer(token.clone())).await;
        match &answer {
            Err(error) if refused(error) => {}
            _ => return Ok(answer),
        }
        tracing::info!("the server refused a call's token; refreshing once and retrying");
        let stale = token.expose_secret().to_string();
        let fresh = self
            .ensure_refreshed(RefreshTrigger::Rejected(stale))
            .await?;
        Ok(send(client.clone().with_bearer(fresh)).await)
    }

    /// Force a refresh now (single-flight). A no-op on the wire if a concurrent
    /// caller already rotated the token.
    #[instrument(skip_all)]
    pub async fn refresh(&self) -> Result<(), AuthError> {
        let current = {
            let guard = self.inner.tokens.read().await;
            guard
                .as_ref()
                .ok_or(AuthError::NotAuthenticated)?
                .access_token
                .expose_secret()
                .to_string()
        };
        self.ensure_refreshed(RefreshTrigger::Rejected(current))
            .await?;
        Ok(())
    }

    /// Refresh because the server **rejected** `stale`, and return the token that replaced
    /// it (single-flight).
    ///
    /// The reactive counterpart to [`bearer`](Session::bearer)'s pre-flight refresh, and the
    /// primitive [`crate::client::AuthenticatedClient`]'s `401` layer drives. Passing the
    /// exact token the server refused is the whole point: `ensure_refreshed`'s `Rejected`
    /// arm compares it against the store, so a caller whose stale token has *already* been
    /// rotated by a concurrent refresh gets the fresh token back with no second network
    /// call. [`refresh`](Session::refresh) cannot serve this — it re-reads the *current*
    /// token and would therefore refresh again on top of that rotation, spending a
    /// single-use refresh token the server has already closed.
    #[instrument(skip_all)]
    pub(crate) async fn refresh_rejected(&self, stale: &str) -> Result<SecretString, AuthError> {
        self.ensure_refreshed(RefreshTrigger::Rejected(stale.to_owned()))
            .await
    }

    /// Prove the account's password again on this session, without opening another.
    ///
    /// Some operations (adding a device, replacing the recovery backup) are refused once a
    /// session's credential is more than a few minutes old. This makes it current again; the
    /// session keeps its tokens. An account that signs in through an identity provider uses
    /// [`AuthClient::begin_oidc_reauthentication`].
    ///
    /// # Errors
    ///
    /// [`AuthError::InvalidCredentials`] for a wrong password, [`AuthError::SessionExpired`] when
    /// the session is over.
    #[instrument(skip_all)]
    pub async fn reauthenticate(&self, password: &str) -> Result<(), AuthError> {
        self.typed_client()?
            .reauthenticate(
                rest::ReauthenticateParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
                rest::types::ReauthenticateRequest {
                    password: password.to_owned(),
                },
            )
            .await
            .map_err(|error| {
                map_rest_error(Endpoint::Reauthenticate, error, |refused| match refused {
                    rest::ReauthenticateError::Status400(problem)
                    | rest::ReauthenticateError::Status401(problem)
                    | rest::ReauthenticateError::Status403(problem)
                    | rest::ReauthenticateError::Status408(problem)
                    | rest::ReauthenticateError::Status413(problem)
                    | rest::ReauthenticateError::Status415(problem)
                    | rest::ReauthenticateError::Status422(problem)
                    | rest::ReauthenticateError::Status425(problem)
                    | rest::ReauthenticateError::Status426(problem)
                    | rest::ReauthenticateError::Status429(problem)
                    | rest::ReauthenticateError::Status503(problem) => Some(*problem),
                })
            })?;
        tracing::info!("the session re-authenticated with its password");
        Ok(())
    }

    /// Begin turning on a second factor for this session's account: the `otpauth://` address an
    /// authenticator app takes. It holds the shared secret, and the server gives it once; asking
    /// again before [`confirm_second_factor`](Self::confirm_second_factor) replaces it.
    ///
    /// # Errors
    ///
    /// [`AuthError::Unexpected`] with the server's code when it refuses
    /// (`error.auth.totp_already_active`, `error.auth.credential_stale`), and
    /// [`AuthError::SessionExpired`] when the session is over.
    #[instrument(skip_all)]
    pub async fn begin_second_factor(&self) -> Result<SecretString, AuthError> {
        let body = self
            .typed_client()?
            .totp_enroll(rest::TotpEnrollParamsRequired {
                x_capsule_protocol: PROTOCOL_VERSION.into(),
            })
            .await
            .map_err(|error| {
                map_rest_error(Endpoint::TotpEnroll, error, |refused| match refused {
                    rest::TotpEnrollError::Status400(problem)
                    | rest::TotpEnrollError::Status401(problem)
                    | rest::TotpEnrollError::Status403(problem)
                    | rest::TotpEnrollError::Status409(problem)
                    | rest::TotpEnrollError::Status413(problem)
                    | rest::TotpEnrollError::Status425(problem)
                    | rest::TotpEnrollError::Status426(problem)
                    | rest::TotpEnrollError::Status429(problem)
                    | rest::TotpEnrollError::Status503(problem) => Some(*problem),
                })
            })?
            .into_inner();
        tracing::info!("a second factor is waiting for its first code");
        Ok(body.provisioning_uri.into())
    }

    /// Finish turning on the second factor with `code`, one the authenticator app shows.
    ///
    /// # Errors
    ///
    /// [`AuthError::Unexpected`] with the server's code for a wrong or used one
    /// (`error.auth.totp_invalid_code`) or when nothing waits, and
    /// [`AuthError::SessionExpired`] when the session is over.
    #[instrument(skip_all)]
    pub async fn confirm_second_factor(&self, code: &str) -> Result<(), AuthError> {
        self.typed_client()?
            .totp_verify_enrollment(
                rest::TotpVerifyEnrollmentParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
                rest::types::CodeRequest {
                    totp_code: code.to_owned(),
                },
            )
            .await
            .map_err(|error| {
                map_rest_error(Endpoint::TotpConfirm, error, |refused| match refused {
                    rest::TotpVerifyEnrollmentError::Status400(problem)
                    | rest::TotpVerifyEnrollmentError::Status401(problem)
                    | rest::TotpVerifyEnrollmentError::Status403(problem)
                    | rest::TotpVerifyEnrollmentError::Status408(problem)
                    | rest::TotpVerifyEnrollmentError::Status409(problem)
                    | rest::TotpVerifyEnrollmentError::Status413(problem)
                    | rest::TotpVerifyEnrollmentError::Status415(problem)
                    | rest::TotpVerifyEnrollmentError::Status422(problem)
                    | rest::TotpVerifyEnrollmentError::Status425(problem)
                    | rest::TotpVerifyEnrollmentError::Status426(problem)
                    | rest::TotpVerifyEnrollmentError::Status429(problem)
                    | rest::TotpVerifyEnrollmentError::Status503(problem) => Some(*problem),
                })
            })?;
        tracing::info!("the second factor is on");
        Ok(())
    }

    /// Turn the account's second factor off, with `code`, one the authenticator app shows.
    ///
    /// # Errors
    ///
    /// Those of [`confirm_second_factor`](Self::confirm_second_factor).
    #[instrument(skip_all)]
    pub async fn disable_second_factor(&self, code: &str) -> Result<(), AuthError> {
        self.typed_client()?
            .totp_disable(
                rest::TotpDisableParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
                rest::types::CodeRequest {
                    totp_code: code.to_owned(),
                },
            )
            .await
            .map_err(|error| {
                map_rest_error(Endpoint::TotpDisable, error, |refused| match refused {
                    rest::TotpDisableError::Status400(problem)
                    | rest::TotpDisableError::Status401(problem)
                    | rest::TotpDisableError::Status403(problem)
                    | rest::TotpDisableError::Status408(problem)
                    | rest::TotpDisableError::Status409(problem)
                    | rest::TotpDisableError::Status413(problem)
                    | rest::TotpDisableError::Status415(problem)
                    | rest::TotpDisableError::Status422(problem)
                    | rest::TotpDisableError::Status425(problem)
                    | rest::TotpDisableError::Status426(problem)
                    | rest::TotpDisableError::Status429(problem)
                    | rest::TotpDisableError::Status503(problem) => Some(*problem),
                })
            })?;
        tracing::info!("the second factor is off");
        Ok(())
    }

    /// Give this session's account the id `account_id`, the one its library already signs under.
    ///
    /// `proof` is signed by the library's identity key over the account's present id, `account_id`
    /// and the server's published id. The server admits it once, for an account that holds
    /// nothing, and never for an id it has used. Every session of the account ends; this one goes
    /// on under the tokens the answer carries.
    ///
    /// # Errors
    ///
    /// [`AuthError::Unexpected`] with the server's code when it refuses, and
    /// [`AuthError::SessionExpired`] when the session is over. After a lost answer the change may
    /// have been made: sign in again and compare the account's id.
    #[instrument(skip_all, fields(%account_id))]
    pub async fn change_account_id(
        &self,
        account_id: uuid::Uuid,
        proof: &capsule_core::crypto::account_id::AccountIdProof,
    ) -> Result<(), AuthError> {
        use base64::Engine as _;
        let encode = |bytes: Vec<u8>| base64::engine::general_purpose::STANDARD.encode(bytes);
        let answer = self
            .typed_client()?
            .change_account_id(
                rest::ChangeAccountIdParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
                rest::types::ChangeAccountIdRequest {
                    account_id: account_id.to_string(),
                    identity_key: encode(proof.identity_key.to_bytes()),
                    identity_proof: encode(proof.signature.to_bytes()),
                },
            )
            .await
            .map_err(|error| {
                map_rest_error(Endpoint::ChangeAccountId, error, |refused| match refused {
                    rest::ChangeAccountIdError::Status400(problem)
                    | rest::ChangeAccountIdError::Status401(problem)
                    | rest::ChangeAccountIdError::Status403(problem)
                    | rest::ChangeAccountIdError::Status408(problem)
                    | rest::ChangeAccountIdError::Status409(problem)
                    | rest::ChangeAccountIdError::Status413(problem)
                    | rest::ChangeAccountIdError::Status415(problem)
                    | rest::ChangeAccountIdError::Status422(problem)
                    | rest::ChangeAccountIdError::Status425(problem)
                    | rest::ChangeAccountIdError::Status426(problem)
                    | rest::ChangeAccountIdError::Status503(problem) => Some(*problem),
                })
            })?;
        let tokens = TokenSet::received(answer.into_inner(), self.clock.now());
        // Under the gate, so no refresh of the spent pair overwrites the new one.
        let _gate = self.inner.refresh_gate.lock().await;
        *self.inner.tokens.write().await = Some(tokens);
        tracing::info!("the account has its library's id");
        Ok(())
    }

    /// The generated client under this session's bearer, for the typed operations that belong to
    /// the session itself.
    fn typed_client(&self) -> Result<crate::client::AuthenticatedClient, AuthError> {
        crate::client::AuthenticatedClient::new(&self.root, self.clone()).map_err(|error| {
            AuthError::InvalidBaseUrl {
                url: self.root.to_string(),
                reason: error.to_string(),
            }
        })
    }

    /// The device token the sign-in that opened this session returned, to keep across sign-outs
    /// and hand to [`AuthClient::with_device_token`] at the next one.
    ///
    /// `None` for a resumed session, and for a sign-in through the identity provider.
    #[must_use]
    pub fn device_token(&self) -> Option<&SecretString> {
        self.inner.device_token.as_ref()
    }

    /// Revoke the session server-side and clear the local store. Idempotent: a
    /// server that no longer honors the token (or an already-empty store) still
    /// resolves to a cleared, logged-out session.
    #[instrument(skip_all)]
    pub async fn logout(&self) -> Result<(), AuthError> {
        let token = match self.valid_access_token().await {
            Ok(token) => token,
            Err(AuthError::SessionExpired | AuthError::NotAuthenticated) => {
                // Nothing the server can still revoke; drop local state and succeed.
                *self.inner.tokens.write().await = None;
                return Ok(());
            }
            Err(other) => return Err(other),
        };
        let wire = upkeep(
            &self.own_http(Endpoint::Logout)?,
            &self.root,
            Endpoint::Logout,
        )?;
        let answer = wire.client().clone().with_bearer(token).logout().await;
        let answer = wire.read(answer);
        // Any answer clears the local store, a `426` included: an out-of-window client can
        // still sign out on this device, and the error says the server-side revoke did not land.
        if matches!(
            answer,
            Ok(_) | Err(Failed::Upgrade(_) | Failed::Refused(_) | Failed::Malformed(_))
        ) {
            *self.inner.tokens.write().await = None;
        }
        match answer {
            Err(Failed::Refused(refusal)) if refusal.status == 401 => {}
            other => {
                other.map_err(|failed| failure(Endpoint::Logout, failed))?;
            }
        }
        tracing::info!("session logged out; local tokens cleared");
        Ok(())
    }

    /// A currently-valid **bearer access token** for the generated REST client's
    /// token-provider seam ([`crate::client::AuthenticatedClient`]), where the token is
    /// attached by the client rather than by this module. Pre-flight-refreshes; the reactive half — a `401` the pre-flight check could not
    /// foresee — is `refresh_rejected`'s.
    #[instrument(skip_all)]
    pub async fn bearer(&self) -> Result<SecretString, AuthError> {
        self.valid_access_token().await
    }

    /// Return a currently-valid access token, pre-flight-refreshing if the stored
    /// one is within the refresh skew of expiry. The fast path is a shared read; the
    /// refresh path single-flights.
    #[instrument(skip_all)]
    async fn valid_access_token(&self) -> Result<SecretString, AuthError> {
        {
            let guard = self.inner.tokens.read().await;
            let tokens = guard.as_ref().ok_or(AuthError::NotAuthenticated)?;
            if !self.needs_refresh(tokens) {
                return Ok(tokens.access_token.clone());
            }
        }
        tracing::debug!("access token within refresh skew; pre-flight refreshing");
        self.ensure_refreshed(RefreshTrigger::PreFlight).await
    }

    fn needs_refresh(&self, tokens: &TokenSet) -> bool {
        let now = self.clock.now().as_second();
        now + self.refresh_skew_secs >= tokens.access_expires_at.as_second()
    }

    /// Single-flight refresh. The gate serializes callers; the double-check under
    /// the gate coalesces everyone who piled up behind the one caller that hit the
    /// network, so N concurrent stale-token callers produce exactly one refresh.
    #[instrument(skip_all, fields(trigger = trigger.label()))]
    async fn ensure_refreshed(&self, trigger: RefreshTrigger) -> Result<SecretString, AuthError> {
        let _gate = self.inner.refresh_gate.lock().await;

        let refresh_token = {
            let guard = self.inner.tokens.read().await;
            let tokens = guard.as_ref().ok_or(AuthError::NotAuthenticated)?;
            let still_stale = match &trigger {
                RefreshTrigger::PreFlight => self.needs_refresh(tokens),
                RefreshTrigger::Rejected(stale) => tokens.access_token.expose_secret() == stale,
            };
            if !still_stale {
                tracing::debug!("refresh coalesced with a concurrent single-flight refresh");
                return Ok(tokens.access_token.clone());
            }
            tokens.refresh_token.clone()
        };

        tracing::info!("refreshing access token via session refresh token");
        let new_tokens = self.do_refresh(&refresh_token).await?;
        let access_token = new_tokens.access_token.clone();
        *self.inner.tokens.write().await = Some(new_tokens);
        Ok(access_token)
    }

    #[instrument(skip_all)]
    async fn do_refresh(&self, refresh_token: &SecretString) -> Result<TokenSet, AuthError> {
        let wire = upkeep(
            &self.own_http(Endpoint::Refresh)?,
            &self.root,
            Endpoint::Refresh,
        )?;
        let answer = wire
            .client()
            .refresh_token(rest::types::RefreshRequestRequired {
                refresh_token: refresh_token.expose_secret().to_owned(),
            })
            .await;
        let body = upkept(Endpoint::Refresh, &wire, answer)?.into_inner();
        Ok(TokenSet::received(body, self.clock.now()))
    }
}

// ─── Session upkeep ──────────────────────────────────────────────────────────

/// A client for one request of the session's own upkeep (sign-in, second factor, registration,
/// refresh, sign-out), which only the server's own `426` refuses.
fn upkeep(
    http: &crate::net::HttpClient,
    root: &str,
    endpoint: Endpoint,
) -> Result<Wire, AuthError> {
    // Bounded, so a server that never answers a refresh cannot hold every call that waits on it.
    let pace = Pace {
        bounds: RequestBounds::default(),
        progress: ExchangeProgress::waiting(),
    };
    Wire::open(http.clone(), root, Screening::ServerOnly, Some(pace))
        .map_err(|failed| failure(endpoint, failed))
}

/// The answer to an upkeep request, or the typed error its refusal is.
fn upkept<T, E: std::error::Error + 'static>(
    endpoint: Endpoint,
    wire: &Wire,
    answer: Result<T, rest::Error<E>>,
) -> Result<T, AuthError> {
    wire.read(answer)
        .map_err(|failed| failure(endpoint, failed))
}

/// Map a failed call to a typed [`AuthError`], keeping the server's `error.*` code and
/// `Retry-After` where present.
fn failure(endpoint: Endpoint, failed: Failed) -> AuthError {
    match failed {
        Failed::Refused(refusal) => error_for(
            endpoint,
            refusal.status,
            refusal.code(),
            refusal.detail(),
            refusal.retry_after(),
        ),
        other => other.into_auth(endpoint.name()),
    }
}

/// The `Retry-After` seconds a response carries, if it carries one.
fn retry_after_of(headers: &http::header::HeaderMap) -> Option<u64> {
    headers
        .get(http::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| raw.trim().parse::<u64>().ok())
}

/// One status → variant mapping for both the hand-rolled and the generated paths.
fn error_for(
    endpoint: Endpoint,
    status: u16,
    code: Option<String>,
    detail: String,
    retry_after: Option<u64>,
) -> AuthError {
    if let Some(refusal) = endpoint.oidc_refusal(status, code.as_deref()) {
        return refusal;
    }
    match status {
        401 => endpoint.unauthorized_error(code),
        429 => AuthError::RateLimited {
            retry_after_secs: retry_after.unwrap_or(0),
            code,
        },
        other => AuthError::Unexpected {
            status: other,
            endpoint: endpoint.name(),
            detail,
            code,
        },
    }
}

/// Whether a device poll's refusal is RFC 8628's "keep polling", matched on the catalog code:
/// `400 error.auth.oidc_device_pending` or `429 error.auth.oidc_device_slow_down`.
fn keeps_polling(refused: &rest::PollOidcDeviceLoginError) -> Option<OidcDevicePoll> {
    match refused {
        rest::PollOidcDeviceLoginError::Status400(problem)
            if problem.code == error_codes::AUTH_OIDC_DEVICE_PENDING =>
        {
            Some(OidcDevicePoll::Pending)
        }
        rest::PollOidcDeviceLoginError::Status429(problem)
            if problem.code == error_codes::AUTH_OIDC_DEVICE_SLOW_DOWN =>
        {
            Some(OidcDevicePoll::SlowDown)
        }
        _ => None,
    }
}

/// Map a generated-client failure to a typed [`AuthError`].
///
/// `problem` extracts the coded problem a documented refusal carries, so the status → variant
/// mapping is the one the hand-rolled path uses; the generated client's own classes — transport,
/// timeout, protocol, redirect, construction — become [`AuthError::Network`], an undocumented
/// status [`AuthError::Unexpected`], and a body that did not decode [`AuthError::MalformedResponse`].
fn map_rest_error<E: std::error::Error + 'static>(
    endpoint: Endpoint,
    error: rest::Error<E>,
    problem: impl FnOnce(E) -> Option<rest::types::CodedProblem>,
) -> AuthError {
    if let Some(refusal) = crate::client::upgrade_required_of(&error) {
        return refusal.into();
    }
    match error {
        rest::Error::Api(refused) => {
            let status = refused.status().as_u16();
            let retry_after = retry_after_of(refused.headers());
            match problem(refused.into_inner()) {
                Some(problem) => error_for(
                    endpoint,
                    status,
                    Some(problem.code),
                    problem.detail.unwrap_or_default(),
                    retry_after,
                ),
                None => error_for(endpoint, status, None, String::new(), retry_after),
            }
        }
        rest::Error::UnexpectedStatus { status, body, .. } => AuthError::Unexpected {
            status: status.as_u16(),
            endpoint: endpoint.name(),
            detail: String::from_utf8_lossy(&body).into_owned(),
            code: None,
        },
        rest::Error::Decode { path, .. } => AuthError::MalformedResponse {
            endpoint: endpoint.name(),
            reason: path,
        },
        other => AuthError::Network {
            endpoint: endpoint.name(),
            detail: other.to_string(),
        },
    }
}

#[cfg(test)]
mod tests;

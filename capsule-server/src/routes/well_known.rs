//! The `.well-known/capsule/*` registry — the attestation-key record.
//!
//! # Public, and that is the point
//!
//! This is the only operation on the server with no `Auth`. A client pins these keys on first
//! contact and verifies receipts against them for the life of the assets they cover; a peer
//! checking a proof of loss has no account here at all. Requiring a credential to fetch the key
//! that checks the server's own liability would let the server decline to be checked.
//!
//! The registry's rule is explicit — *never a user list*. Every record is server-scoped but one:
//! [`account_revocation`] answers for a single id the caller already has, and only for an account
//! its owner ended.
//!
//! # The history is append-only, and why that is the whole record
//!
//! A receipt names the key that signed it (`server_key_id`), so a key retired years ago must
//! still resolve or every receipt under it becomes unverifiable at once — which from outside is
//! indistinguishable from the server having forged them. Publishing only the *active* key would
//! make rotation a silent repudiation of everything signed before it.
//!
//! [`crate::attestation`] owns the history and derives the active key's entry from the signer,
//! so a server cannot publish a set that omits the key it is currently signing with. Each later
//! key carries the signature of the one before it, which is what lets a client that pinned the
//! old one follow ([`crate::attestation::rotation`]).
//!
//! # The other registry records
//!
//! `server-info`, `revoked-jti` and `deprecation` are served here too, from
//! [`crate::discovery`], and every one of them is public for the same reason: a client deciding
//! whether it can talk to this server at all, and a peer checking whether a capability token it
//! holds is still good, are both by construction unauthenticated here.
//!
//! `moved/{user}` is post-v1 with Account Portability and is deliberately not served — it is
//! the one record that would name a user, admissible only because the user signs it and the
//! user initiates the migration. Adding it is a decision about that exception, not another row.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_i18n::error_codes;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};

use crate::attestation::{AttestationContext, rotation};
use crate::directory::DeviceDirectoryContext;
use crate::discovery::revocation::MAX_STALENESS;
use crate::discovery::{DeprecationAnnouncement, DiscoveryContext};
use crate::problem::RetryAfterHeader;
use crate::store::UserId;

/// The discovery surface: what a client or peer can learn without an account.
#[derive(Tag)]
#[tag(
    name = "well-known",
    description = "Public discovery records. Never a user list."
)]
pub struct WellKnownTag;

/// One published attestation key.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PublishedKeyResponse {
    /// The fingerprint a receipt's `server_key_id` selects on, lowercase hex.
    pub key_id: String,
    /// The hybrid public key, base64 (Ed25519 ‖ ML-DSA-65).
    pub public: String,
    /// The signature algorithm this key is used with.
    pub algorithm: String,
    /// When it began signing, RFC 3339.
    pub active_from: String,
    /// When it stopped, or absent while it is the active key.
    pub active_to: Option<String>,
    /// The previous key's hybrid signature over this one, base64 of its canonical CBOR. Absent
    /// on the first key. A client that pinned the previous key pins this one only when the
    /// signature verifies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub succession: Option<String>,
}

/// The `.well-known/capsule/attestation-keys` record.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AttestationKeysResponse {
    /// This server's canonical origin — the other half of the binding that refuses a
    /// cross-server replay.
    pub server_id: String,
    /// Every key this server has signed with, oldest first, the active one last.
    pub keys: Vec<PublishedKeyResponse>,
}

/// Serve this server's storage-attestation keys and their append-only history.
///
/// Cacheable and unauthenticated. It changes only when a key rotates, and a client that pinned
/// a stale copy still resolves every receipt signed before it fetched — which is the property
/// the append-only ordering buys.
#[kynos::get(
    "/.well-known/capsule/attestation-keys",
    operation_id = "attestation_keys",
    tag = WellKnownTag
)]
pub async fn attestation_keys(
    Inject(attestation): Inject<AttestationContext>,
) -> Json<AttestationKeysResponse> {
    Json(rotation::document(
        attestation.signer().server_id(),
        attestation.history(),
    ))
}

/// The `.well-known/capsule/server-info` record.
///
/// Server-scoped facts only. The registry's rule — *never a user list* — is structural here:
/// this type holds no user-shaped field, so there is nothing for a future edit to leak through.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ServerInfoResponse {
    /// This server's canonical origin.
    pub server_id: String,
    /// Where the versioned API lives.
    pub api_base_url: String,
    /// Where a client performs the auth ceremony.
    pub auth: AuthEndpointsResponse,
    /// Where federated peers talk to this server. Absent when it does not federate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub federation_url: Option<String>,
    /// The `protocol_version` range accepted for writes today, both ends inclusive.
    pub protocol_version: ProtocolWindowResponse,
    /// The hybrid public key this server's tokens verify under, base64 (Ed25519 ‖ ML-DSA-65).
    pub signing_key: String,
    /// The signature algorithm that key is used with.
    pub signing_algorithm: String,
    /// Announced deprecation cutoffs, in announcement order. Empty when none is pending.
    pub deprecations: Vec<DeprecationResponse>,
}

/// The auth ceremony's endpoints.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AuthEndpointsResponse {
    /// Where a session is opened.
    pub login: String,
    /// Where an access token is rotated.
    pub refresh: String,
    /// Where a session is ended.
    pub logout: String,
    /// Where a sign-in through an external identity provider begins and ends, or `null` when
    /// this deployment has none. Always present, so a client reads one field rather than
    /// probing for one.
    pub oidc: Option<OidcEndpointsResponse>,
    /// `true` when this deployment refuses password registration and sign-in, so a client
    /// offers only `oidc`. Absent means `false`: a server that predates the switch accepts
    /// passwords, so a client reads a missing field the way it reads `false`.
    #[serde(default)]
    pub password_disabled: bool,
}

/// The OIDC ceremony's endpoints.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct OidcEndpointsResponse {
    /// Where a client asks for an authorization URL.
    pub authorize: String,
    /// Where a client presents the `state` and `code` the provider's redirect carried.
    pub callback: String,
}

/// The accepted `protocol_version` range.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ProtocolWindowResponse {
    /// The oldest version still accepted for writes.
    pub min: String,
    /// The newest version this server speaks.
    pub max: String,
}

/// One announced deprecation cutoff.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DeprecationResponse {
    /// The lowest `protocol_version` that remains accepted after the cutoff.
    pub min_protocol_version: String,
    /// When the announcement was first published, RFC 3339.
    pub announced_at: String,
    /// When versions below `min_protocol_version` stop being accepted, RFC 3339.
    pub cutoff: String,
    /// Where a human reads what to do about it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail_url: Option<String>,
}

/// The `.well-known/capsule/deprecation` record.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DeprecationsResponse {
    /// Every announced cutoff, in announcement order.
    pub announcements: Vec<DeprecationResponse>,
}

/// The `.well-known/capsule/revoked-jti` record.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct RevokedJtiResponse {
    /// When this snapshot was taken, RFC 3339.
    ///
    /// Part of the record rather than left to an HTTP `Date`, because the staleness rule a peer
    /// applies is a property of the list's content — a verifier reasoning from a transport
    /// header would be trusting a cache to be honest about its own age.
    pub generated_at: String,
    /// How stale a cached copy of this list may be before it stops being usable, in seconds.
    ///
    /// Published so the rule is discoverable rather than a constant every peer implementation
    /// has to have read the same document to know.
    pub max_staleness_seconds: u32,
    /// Every revoked `jti` not yet past its own expiry, soonest expiry first.
    pub revoked: Vec<RevokedTokenResponse>,
}

/// One revoked capability token.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct RevokedTokenResponse {
    /// The token's `jti` claim.
    pub jti: String,
    /// How long after `generated_at` the token's own `exp` falls, in seconds. The entry is pruned
    /// then.
    pub expires_in: u64,
}

/// Serve this server's public, server-scoped facts.
///
/// Unauthenticated by contract: a client deciding whether it can talk to this server at all has
/// no credential yet, and a peer resolving the key that verifies a capability token must not
/// need one from the server whose claims it is checking.
#[kynos::get(
    "/.well-known/capsule/server-info",
    operation_id = "server_info",
    tag = WellKnownTag
)]
pub async fn server_info(Inject(discovery): Inject<DiscoveryContext>) -> Json<ServerInfoResponse> {
    let info = discovery.info();
    Json(ServerInfoResponse {
        server_id: info.server_id().to_owned(),
        api_base_url: info.api_base_url().to_owned(),
        auth: AuthEndpointsResponse {
            login: info.auth().login.clone(),
            refresh: info.auth().refresh.clone(),
            logout: info.auth().logout.clone(),
            oidc: info
                .auth()
                .oidc
                .as_ref()
                .map(|endpoints| OidcEndpointsResponse {
                    authorize: endpoints.authorize.clone(),
                    callback: endpoints.callback.clone(),
                }),
            password_disabled: info.auth().password_disabled,
        },
        federation_url: info.federation_url().map(ToOwned::to_owned),
        protocol_version: ProtocolWindowResponse {
            min: info.protocol().min.clone(),
            max: info.protocol().max.clone(),
        },
        signing_key: BASE64.encode(info.signing_key()),
        signing_algorithm: crate::auth::operational::ALGORITHM.to_owned(),
        deprecations: info.deprecations().iter().map(announcement).collect(),
    })
}

/// Serve the announced deprecation cutoffs.
///
/// The same announcements `server-info` carries, at their own path because that is the URL the
/// `Warning:` header on a below-cutoff response points a human at, and because a client polling
/// for a cutoff should not have to refetch the whole discovery record to find one.
#[kynos::get(
    "/.well-known/capsule/deprecation",
    operation_id = "deprecation_announcements",
    tag = WellKnownTag
)]
pub async fn deprecation_announcements(
    Inject(discovery): Inject<DiscoveryContext>,
) -> Json<DeprecationsResponse> {
    Json(DeprecationsResponse {
        announcements: discovery
            .info()
            .deprecations()
            .iter()
            .map(announcement)
            .collect(),
    })
}

/// Serve the federation capability revocation list.
///
/// Bounded by at most 24 hours of revocations, because an entry past the token's own `exp` is
/// pruned and a capability token cannot be minted to live longer than that. Public: a peer
/// checking whether a token it holds is still good is, by construction, not yet authenticated
/// here, and the record names no user — only opaque `jti`s.
///
/// # Errors
///
/// Returns `503` if the revocation list cannot be read. Deliberately *not* an empty list: an
/// empty list is the strongest possible claim this endpoint can make — nothing is revoked — and
/// serving it on a storage failure would turn an outage into a silent un-revocation of every
/// token, which is exactly what the peer-side fail-closed rule exists to prevent.
#[kynos::get(
    "/.well-known/capsule/revoked-jti",
    operation_id = "revoked_jti",
    tag = WellKnownTag
)]
pub async fn revoked_jti(
    Inject(discovery): Inject<DiscoveryContext>,
) -> Result<Json<RevokedJtiResponse>, RevokedJtiError> {
    let published = discovery.revocations().published().await.map_err(|error| {
        tracing::error!(%error, "the revocation list could not be read");
        RevokedJtiError::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::FEDERATION_REVOCATIONS_UNAVAILABLE.into(),
        }
    })?;

    Ok(Json(RevokedJtiResponse {
        generated_at: published.generated_at.to_string(),
        max_staleness_seconds: u32::try_from(MAX_STALENESS.as_secs())
            .expect("fifteen minutes fits in a u32 of seconds"),
        revoked: published
            .revoked
            .into_iter()
            .map(|token| RevokedTokenResponse {
                jti: token.jti,
                expires_in: crate::store::seconds_until(token.expires_at, published.generated_at),
            })
            .collect(),
    }))
}

/// The one way serving the revocation list can fail.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum RevokedJtiError {
    /// The list could not be read, so no claim about it can be made.
    #[error("the revocation list could not be read")]
    #[problem(status = 503, title = "Revocation list unavailable")]
    Unavailable {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
}

/// The wire projection of one announcement.
fn announcement(from: &DeprecationAnnouncement) -> DeprecationResponse {
    DeprecationResponse {
        min_protocol_version: from.min_protocol_version.clone(),
        announced_at: from.announced_at.to_string(),
        cutoff: from.cutoff.to_string(),
        detail_url: from.detail_url.clone(),
    }
}

/// The account asked about.
#[derive(PathParams, Schema)]
pub struct AccountRevocationPath {
    /// The account id.
    pub user_id: String,
}

/// The `.well-known/capsule/account-revocations/{user_id}` record.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AccountRevocationResponse {
    /// The certificate, canonical CBOR signed by the account's identity key, base64. A reader
    /// checks it against the identity key it already holds for the account.
    pub certificate: String,
}

/// Why no certificate is served.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum AccountRevocationError {
    /// No account of that id was ended here. An account in use and an id nobody has are one answer.
    #[error("no account of this id was ended")]
    #[problem(status = 404, title = "Not found")]
    NotEnded {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The store could not answer, which says nothing about the account.
    #[error("the account revocations could not be read")]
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

/// Serve the certificate that ended an account.
///
/// Public, since whoever should stop trusting the account may have no account here. It answers for
/// one id at a time, and only for an ended account, so it lists nobody and does not tell whether an
/// id is in use.
#[kynos::get(
    "/.well-known/capsule/account-revocations/{user_id}",
    operation_id = "account_revocation",
    tag = WellKnownTag
)]
pub async fn account_revocation(
    Inject(directories): Inject<DeviceDirectoryContext>,
    Path(path): Path<AccountRevocationPath>,
) -> Result<Json<AccountRevocationResponse>, AccountRevocationError> {
    let published = directories
        .store()
        .fetch(&UserId::new(&path.user_id))
        .await
        .map_err(|error| {
            tracing::error!(%error, "an account revocation could not be looked up");
            AccountRevocationError::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::DIRECTORY_UNAVAILABLE.into(),
            }
        })?;
    published
        .and_then(|published| published.revoked)
        .map(|certificate| {
            Json(AccountRevocationResponse {
                certificate: BASE64.encode(certificate),
            })
        })
        .ok_or_else(|| AccountRevocationError::NotEnded {
            code: error_codes::DIRECTORY_NOT_PUBLISHED.into(),
        })
}

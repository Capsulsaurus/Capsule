//! Moving an empty account to the id of a library that began offline (#1720).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::account_id::AccountIdProof;
use capsule_i18n::error_codes;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::auth::{AuthTag, TokenResponse, new_session_id, refresh_lifetime};
use crate::activity::{ActivityContext, ActivityKind};
use crate::auth::{AccessToken, AdoptOutcome, Adoption, AuthContext};
use crate::discovery::DiscoveryContext;
use crate::problem::RetryAfterHeader;
use crate::store::{SessionRecord, UserId};

/// The id an account asks for, and the proof that its identity key asks for it.
#[derive(Schema, Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ChangeAccountIdRequest {
    /// The id the library signs under: a lowercase, hyphenated UUID.
    #[schema(max_length = 36)]
    pub account_id: String,
    /// The account's hybrid identity public key, standard base64.
    #[schema(max_length = 8192)]
    pub identity_key: String,
    /// The key's signature over the present id, the id asked for and this server's `server_id`,
    /// standard base64.
    #[schema(max_length = 8192)]
    pub identity_proof: String,
}

/// Why an account kept its id.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum ChangeAccountIdRejection {
    /// The id, the key or the signature cannot be read, or the signature is not over this move.
    #[error("the identity key did not sign for this account id at this server")]
    #[problem(status = 400, title = "Unproven account id")]
    Unproven {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
    /// The session's credential was presented too long ago.
    #[error("sign in again to change this account's id")]
    #[problem(status = 403, title = "Credential too old")]
    CredentialStale {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
    /// The account is anchored to another identity key.
    #[error("the identity key is not this account's")]
    #[problem(status = 403, title = "Identity mismatch")]
    IdentityMismatch {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
    /// The account holds something already, or was moved before.
    #[error("only an account that holds nothing yet can change its id, once")]
    #[problem(status = 409, title = "Account in use")]
    AccountInUse {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
    /// This server has used the id for an account.
    #[error("this server has already used that account id")]
    #[problem(status = 409, title = "Account id used")]
    IdUsed {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
    /// A store could not answer.
    #[error("the account's id could not be changed")]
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

impl ChangeAccountIdRejection {
    fn unproven() -> Self {
        Self::Unproven {
            code: error_codes::AUTH_REGISTRATION_PROOF_INVALID.into(),
        }
    }

    fn unavailable() -> Self {
        Self::Unavailable {
            code: error_codes::AUTH_UNAVAILABLE.into(),
            retry: RetryAfterHeader::outage(),
        }
    }
}

/// The id and proof `request` carries, when both can be read. Only the canonical spelling of an
/// id is one: a second spelling would be a second account.
fn readable(request: &ChangeAccountIdRequest) -> Option<(Uuid, AccountIdProof)> {
    let to = Uuid::parse_str(&request.account_id).ok()?;
    if to.is_nil() || to.to_string() != request.account_id {
        return None;
    }
    let key = BASE64.decode(&request.identity_key).ok()?;
    let signature = BASE64.decode(&request.identity_proof).ok()?;
    Some((to, AccountIdProof::from_bytes(&key, &signature).ok()?))
}

/// Give the caller's account the id of the library it is for.
///
/// Only for an account that holds nothing, once, and never for an id this server has used. Every
/// session of the account ends, because its tokens name the old id, and the caller's is opened
/// again: the answer is its new token pair. A caller that loses the answer signs in again and
/// finds the change made.
#[kynos::post("/v1/auth/account-id", operation_id = "change_account_id", tag = AuthTag)]
pub async fn change_account_id(
    Auth(credential): Auth<AccessToken>,
    Inject(auth): Inject<AuthContext>,
    Inject(discovery): Inject<DiscoveryContext>,
    Inject(activity): Inject<ActivityContext>,
    Json(request): Json<ChangeAccountIdRequest>,
) -> Result<Json<TokenResponse>, ChangeAccountIdRejection> {
    let from = UserId::new(credential.user.as_str());
    let now = auth.clock().now();
    if !credential.is_fresh(now) {
        tracing::info!(user = %from, "an account id change was refused: the credential is stale");
        return Err(ChangeAccountIdRejection::CredentialStale {
            code: error_codes::AUTH_CREDENTIAL_STALE.into(),
        });
    }
    let proven = readable(&request).filter(|(to, proof)| {
        Uuid::parse_str(from.as_str())
            .is_ok_and(|from| proof.verify(discovery.info().server_id(), from, *to))
    });
    let Some((to, proof)) = proven else {
        tracing::info!(user = %from, "an account id change was refused: it is not proven");
        return Err(ChangeAccountIdRejection::unproven());
    };
    let to = UserId::new(to.to_string());

    let previous = auth
        .sessions()
        .read_session(&credential.session)
        .await
        .map_err(|error| {
            tracing::error!(%error, "a session could not be read before an account id change");
            ChangeAccountIdRejection::unavailable()
        })?
        .ok_or_else(ChangeAccountIdRejection::unavailable)?;
    let outcome = auth
        .account_ids()
        .adopt(&Adoption {
            from: from.clone(),
            to: to.clone(),
            identity_key: proof.identity_key.to_bytes(),
            at: now,
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, user = %from, "an account's id could not be changed");
            ChangeAccountIdRejection::unavailable()
        })?;
    match outcome {
        AdoptOutcome::Adopted => {}
        AdoptOutcome::AnotherKey => {
            tracing::warn!(user = %from, "an account id change was refused: another identity key");
            return Err(ChangeAccountIdRejection::IdentityMismatch {
                code: error_codes::DIRECTORY_IDENTITY_MISMATCH.into(),
            });
        }
        AdoptOutcome::NotEmpty | AdoptOutcome::NoSuchAccount => {
            tracing::info!(user = %from, ?outcome, "an account id change was refused");
            return Err(ChangeAccountIdRejection::AccountInUse {
                code: error_codes::AUTH_ACCOUNT_IN_USE.into(),
            });
        }
        AdoptOutcome::IdUsed => {
            tracing::info!(user = %from, "an account id change was refused: the id was used");
            return Err(ChangeAccountIdRejection::IdUsed {
                code: error_codes::AUTH_ACCOUNT_ID_USED.into(),
            });
        }
    }

    let record = SessionRecord {
        session_id: new_session_id(),
        user_id: to.clone(),
        rotated_from: None,
        last_active_at: now,
        ..previous
    };
    let refresh_ttl = refresh_lifetime(&auth, &record, now);
    let (session, lineage) = (record.session_id.clone(), record.lineage.clone());
    // From here on the id is changed, so a failure costs the caller this session and nothing else.
    auth.sessions()
        .open_session(record)
        .await
        .map_err(|error| {
            tracing::error!(%error, user = %to, "an account with a new id has no session");
            ChangeAccountIdRejection::unavailable()
        })?;
    let issued = auth
        .tokens()
        .issue(&to, &session, &lineage, refresh_ttl)
        .map_err(|error| {
            tracing::error!(%error, "a token pair could not be signed");
            ChangeAccountIdRejection::unavailable()
        })?;
    activity
        .record(
            &to,
            ActivityKind::AccountIdChanged,
            Some(&session),
            Some(from.as_str()),
        )
        .await;
    tracing::info!(%from, %to, "an account has the id of its library");
    Ok(Json(TokenResponse::from(issued)))
}

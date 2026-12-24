//! What an operator did to the signed-in account, as the server states it, and the accounts it
//! blocks (SSoT: [Moderation](https://docs/design/moderation/)).
//!
//! The entries come back undecided: the caller checks them against the ones it kept before
//! (`capsule_library::library::keep_moderation_record`), under the server's pinned attestation
//! keys.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::moderation_record::ModerationEntry;
use capsule_core::crypto::primitives::PROTOCOL_VERSION;
use tracing::instrument;
use uuid::Uuid;

use crate::auth::{AuthError, Session};
use crate::client::wire::{Caller, Failed};
use crate::rest;

/// What a failure names as the endpoint.
const ENDPOINT: &str = "moderation";

/// Why a moderation call failed.
#[derive(Debug, thiserror::Error)]
pub enum ModerationError {
    /// The authenticated request itself failed.
    #[error(transparent)]
    Auth(#[from] AuthError),
    /// The server served something that is not a moderation entry.
    #[error("the server's moderation record does not read: {0}")]
    Codec(String),
    /// The server refused, or could not answer.
    #[error("the server answered the moderation request with {status}")]
    Status {
        /// The HTTP status.
        status: u16,
        /// The stable `error.*` code, when it gave one.
        code: Option<String>,
    },
}

/// The account's moderation record, as served.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServedRecord {
    /// When the suspension in force began. `None` while the account is active.
    pub suspended_since: Option<String>,
    /// The signed entries, oldest first, not checked yet.
    pub entries: Vec<ModerationEntry>,
    /// How many actions the server lists without a signed entry.
    pub unsigned: usize,
}

/// One account the signed-in account blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocked {
    /// The account.
    pub user_id: Uuid,
    /// When it was first blocked, RFC 3339, by the server's clock.
    pub since: String,
}

fn blocked(answer: rest::types::BlockResponse) -> Result<Blocked, ModerationError> {
    Ok(Blocked {
        user_id: answer.user_id.parse().map_err(codec)?,
        since: answer.since,
    })
}

/// The moderation client, over an authenticated [`Session`].
#[derive(Clone)]
pub struct ModerationClient {
    caller: Caller,
}

impl ModerationClient {
    /// A client against the API base URL.
    pub fn new(session: Session, api_base_url: &str) -> Self {
        Self {
            caller: Caller::with_session(session, api_base_url),
        }
    }

    /// The account's own record.
    ///
    /// # Errors
    ///
    /// Any [`ModerationError`].
    #[instrument(skip_all)]
    pub async fn record(&self) -> Result<ServedRecord, ModerationError> {
        let answer = self
            .caller
            .call(|client| async move {
                let params = rest::ModerationRecordParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                };
                client.moderation_record(params).await
            })
            .await
            .map_err(refused)?
            .into_inner();
        let mut entries = Vec::new();
        let mut unsigned = 0;
        for event in answer.events {
            let Some(entry) = event.entry_cbor.into_option() else {
                unsigned += 1;
                continue;
            };
            let bytes = BASE64.decode(entry.trim()).map_err(codec)?;
            entries.push(ModerationEntry::from_canonical_cbor(&bytes).map_err(codec)?);
        }
        tracing::debug!(entries = entries.len(), unsigned, "read the record");
        let suspended = answer.standing != "active";
        let since = answer.suspended_since.into_option();
        Ok(ServedRecord {
            suspended_since: since.or_else(|| suspended.then(String::new)),
            entries,
            unsigned,
        })
    }

    /// Everyone the account blocks.
    ///
    /// # Errors
    ///
    /// Any [`ModerationError`].
    #[instrument(skip_all)]
    pub async fn blocks(&self) -> Result<Vec<Blocked>, ModerationError> {
        let answer = self
            .caller
            .call(|client| async move {
                let params = rest::ListBlocksParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                };
                client.list_blocks(params).await
            })
            .await
            .map_err(refused)?
            .into_inner();
        answer.blocks.into_iter().map(blocked).collect()
    }

    /// Block `user_id`: it is shut out of this account's albums at once, and neither can add the
    /// other to one. Blocking it again changes nothing.
    ///
    /// # Errors
    ///
    /// Any [`ModerationError`].
    #[instrument(skip(self))]
    pub async fn block(&self, user_id: Uuid) -> Result<Blocked, ModerationError> {
        let answer = self
            .caller
            .call(|client| async move {
                let params = rest::BlockAccountParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                };
                client.block_account(user_id.to_string(), params).await
            })
            .await
            .map_err(refused)?
            .into_inner();
        blocked(answer)
    }

    /// Lift the block on `user_id`, if there is one.
    ///
    /// # Errors
    ///
    /// Any [`ModerationError`].
    #[instrument(skip(self))]
    pub async fn unblock(&self, user_id: Uuid) -> Result<(), ModerationError> {
        self.caller
            .call(|client| async move {
                let params = rest::UnblockAccountParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                };
                client.unblock_account(user_id.to_string(), params).await
            })
            .await
            .map_err(refused)?;
        Ok(())
    }
}

fn codec(error: impl std::fmt::Display) -> ModerationError {
    ModerationError::Codec(error.to_string())
}

fn refused(failed: Failed) -> ModerationError {
    match failed {
        Failed::Refused(refusal) => ModerationError::Status {
            status: refusal.status,
            code: refusal.code(),
        },
        other => other.into_auth(ENDPOINT).into(),
    }
}

#[cfg(test)]
mod tests;

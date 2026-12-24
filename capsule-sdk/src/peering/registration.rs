//! The server's record of a hand-off (SSoT: [Peering delegation § Hand-off Registration]): the
//! origin registers it before it releases the bundle, the courier starts it before its first
//! create, and either reads how it stands.
//!
//! [Peering delegation § Hand-off Registration]: https://docs/design/peering-delegation/#hand-off-registration

use capsule_core::crypto::CryptoError;
use capsule_core::crypto::hand_off::{Registration, Signed, Start, Statement, Withdrawal};
use capsule_core::crypto::keys::Signer;
use capsule_core::crypto::primitives::PROTOCOL_VERSION;
use capsule_i18n::error_codes;
use tracing::instrument;
use uuid::Uuid;

use crate::auth::Session;
use crate::client::wire::{Caller, Failed};
use crate::rest;
pub use crate::rest::types::{HandOffStatus, WireHandOffState as HandOffState};

/// Why the server did not answer for a hand-off.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistrationError {
    /// It has ended: forfeited, withdrawn, or completed.
    #[error("the hand-off has ended on the server")]
    Closed,
    /// The account has none by that id, or it ended more than 30 days ago.
    #[error("the server has no such hand-off")]
    NotFound,
    /// The server refused it for another reason.
    #[error("the server refused the hand-off with {status}: {detail}")]
    Refused {
        /// The HTTP status.
        status: u16,
        /// The stable `error.*` code, when it supplied one.
        code: Option<String>,
        /// The English detail.
        detail: String,
    },
    /// No answer came, or none this build reads.
    #[error("the server did not answer for the hand-off: {0}")]
    Unanswered(String),
    /// The device key would not sign.
    #[error("the statement could not be signed: {0}")]
    Signing(String),
}

impl RegistrationError {
    /// The stable `error.*` code the server supplied, when there was one.
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::Closed => Some(error_codes::UPLOAD_HANDOFF_CLOSED),
            Self::NotFound => Some(error_codes::UPLOAD_HANDOFF_NOT_FOUND),
            Self::Refused { code, .. } => code.as_deref(),
            Self::Unanswered(_) | Self::Signing(_) => None,
        }
    }
}

impl From<CryptoError> for RegistrationError {
    fn from(error: CryptoError) -> Self {
        Self::Signing(error.to_string())
    }
}

impl From<Failed> for RegistrationError {
    fn from(failed: Failed) -> Self {
        let Failed::Refused(refusal) = failed else {
            return Self::Unanswered(failed.into_auth("/v1/upload/hand-offs").to_string());
        };
        match refusal.code() {
            Some(code) if code == error_codes::UPLOAD_HANDOFF_CLOSED => Self::Closed,
            Some(code) if code == error_codes::UPLOAD_HANDOFF_NOT_FOUND => Self::NotFound,
            code => Self::Refused {
                status: refusal.status,
                code,
                detail: refusal.detail(),
            },
        }
    }
}

/// Registers, starts, withdraws and reads hand-offs under a session.
#[derive(Debug, Clone)]
pub struct HandOffClient {
    caller: Caller,
}

/// The canonical bytes of `statement` signed by `signer`.
fn signed<T: Statement>(statement: T, signer: &dyn Signer) -> Result<Vec<u8>, RegistrationError> {
    Ok(Signed::new(statement, signer)?.encode())
}

impl HandOffClient {
    /// A client of the server at `api_base_url`, the base the session signs in against.
    #[must_use]
    pub fn new(session: Session, api_base_url: &str) -> Self {
        Self {
            caller: Caller::with_session(session, api_base_url),
        }
    }

    /// Register `registration`, signed by the origin's own `signer`. Repeating it is harmless.
    ///
    /// # Errors
    ///
    /// [`RegistrationError`]; the bundle must then not be released.
    #[instrument(skip_all, fields(hand_off = %registration.hand_off_id, asset = %registration.asset_id))]
    pub async fn register(
        &self,
        registration: Registration,
        signer: &dyn Signer,
    ) -> Result<HandOffStatus, RegistrationError> {
        let id = registration.hand_off_id;
        let body = signed(registration, signer)?;
        let status = self
            .caller
            .call(|client| {
                let params = rest::RegisterHandOffParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                };
                let body = body.clone();
                async move { client.register_hand_off(id.to_string(), params, body).await }
            })
            .await?
            .into_inner();
        tracing::info!(lapses_in = ?status.lapses_in, "delegation: hand-off registered");
        Ok(status)
    }

    /// Start a hand-off this device holds, signed by its own `signer`. Repeating it is harmless.
    ///
    /// # Errors
    ///
    /// [`RegistrationError::Closed`] and [`RegistrationError::NotFound`] when it is no longer this
    /// device's to upload, or another [`RegistrationError`].
    #[instrument(skip_all, fields(hand_off = %start.hand_off_id))]
    pub async fn start(
        &self,
        start: Start,
        signer: &dyn Signer,
    ) -> Result<HandOffStatus, RegistrationError> {
        let id = start.hand_off_id;
        let body = signed(start, signer)?;
        let status = self
            .caller
            .call(|client| {
                let params = rest::StartHandOffParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                };
                let body = body.clone();
                async move { client.start_hand_off(id.to_string(), params, body).await }
            })
            .await?
            .into_inner();
        tracing::info!(state = ?status.state, "delegation: hand-off started");
        Ok(status)
    }

    /// Withdraw a hand-off this device registered, signed by its own `signer`.
    ///
    /// # Errors
    ///
    /// [`RegistrationError::Closed`] and [`RegistrationError::NotFound`] when there was nothing
    /// left to withdraw, or another [`RegistrationError`].
    #[instrument(skip_all, fields(hand_off = %withdrawal.hand_off_id))]
    pub async fn withdraw(
        &self,
        withdrawal: Withdrawal,
        signer: &dyn Signer,
    ) -> Result<HandOffStatus, RegistrationError> {
        let id = withdrawal.hand_off_id;
        let body = signed(withdrawal, signer)?;
        let status = self
            .caller
            .call(|client| {
                let params = rest::WithdrawHandOffParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                };
                let body = body.clone();
                async move { client.withdraw_hand_off(id.to_string(), params, body).await }
            })
            .await?
            .into_inner();
        tracing::info!("delegation: hand-off withdrawn");
        Ok(status)
    }

    /// How a hand-off stands on the server's clock.
    ///
    /// # Errors
    ///
    /// [`RegistrationError`].
    #[instrument(skip(self))]
    pub async fn read(&self, id: Uuid) -> Result<HandOffStatus, RegistrationError> {
        let status = self
            .caller
            .call(|client| {
                let params = rest::ReadHandOffParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                };
                async move { client.read_hand_off(id.to_string(), params).await }
            })
            .await?
            .into_inner();
        tracing::debug!(state = ?status.state, held = status.members_held, "delegation: hand-off read");
        Ok(status)
    }
}

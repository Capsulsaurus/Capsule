//! The relay leg of adding a device: issuing and redeeming a code, and carrying the ceremony's
//! messages between the two devices over the generated client (SSoT: [Device Enrollment]).
//!
//! What the messages mean, and when to stop, is the caller's. This module sends an
//! [`EnrollmentPayload`], waits for the next one and closes the channel. The relay is not trusted,
//! so nothing here says who sent what arrives.
//!
//! [Device Enrollment]: https://docs/design/device-enrollment/#cross-device-add

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use capsule_core::crypto::primitives::PROTOCOL_VERSION;
use capsule_core::enrollment::{EnrollmentPayload, EnrollmentPayloadError};
use tokio::time::Instant;
use tracing::instrument;

use crate::auth::Session;
use crate::client::{AuthenticatedClient, ClientError, describe_error, is_token_failure};
use crate::rest;

/// How long either device waits for the other: as long as the server keeps a code.
pub const ENROLLMENT_WAIT: Duration = Duration::from_mins(10);

/// How often a waiting device asks the relay. The server allows one channel 120 operations a
/// minute, so two devices may ask once a second each.
pub const ENROLLMENT_POLL: Duration = Duration::from_secs(2);

/// Why the relay leg stopped.
#[derive(Debug, thiserror::Error)]
pub enum EnrollmentError {
    /// The configured API root is not a URL operation paths can hang off.
    #[error("invalid base URL {url:?}: {reason}")]
    InvalidBaseUrl {
        /// The offending URL.
        url: String,
        /// Why it was refused.
        reason: String,
    },
    /// The server refused the request, or answered a status this client does not model.
    #[error("the device enrollment request was refused ({status}): {detail}")]
    Refused {
        /// The HTTP status.
        status: u16,
        /// The server's stable `error.*` code, when the body carried one.
        code: Option<String>,
        /// The server's English detail, empty when it gave none.
        detail: String,
    },
    /// The session could not produce a credential, so nothing was sent.
    #[error("the device enrollment request was not authorized")]
    Unauthorized,
    /// The server will not take this client's writes (issue #674).
    #[error(transparent)]
    UpgradeRequired(Box<crate::net::negotiation::UpgradeRequired>),
    /// The other device did not answer in time.
    #[error("the other device did not answer in time")]
    TimedOut,
    /// The channel is gone: the other device closed it, or it ran out.
    #[error("the other device ended the ceremony, or it took too long")]
    Closed,
    /// What arrived is not a message of the ceremony.
    #[error("the message received is not part of the ceremony: {0}")]
    Payload(#[from] EnrollmentPayloadError),
    /// The request did not complete.
    #[error("the device enrollment request did not complete: {0}")]
    Transport(String),
}

impl EnrollmentError {
    /// The stable `error.*` catalog code a client localizes, when the server sent one.
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::Refused { code, .. } => code.as_deref(),
            Self::UpgradeRequired(refusal) => Some(refusal.error_code()),
            _ => None,
        }
    }

    fn is_status(&self, wanted: u16) -> bool {
        matches!(self, Self::Refused { status, .. } if *status == wanted)
    }
}

/// Which of the two devices this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Initiator,
    Enrollee,
}

impl Side {
    /// The mailbox this side reads.
    fn own(self) -> &'static str {
        match self {
            Self::Initiator => "to_initiator",
            Self::Enrollee => "to_enrollee",
        }
    }

    /// The mailbox this side writes.
    fn other(self) -> &'static str {
        match self {
            Self::Initiator => Self::Enrollee.own(),
            Self::Enrollee => Self::Initiator.own(),
        }
    }
}

/// One end of a ceremony's relay channel.
pub struct EnrollmentChannel {
    client: Arc<AuthenticatedClient>,
    id: String,
    side: Side,
    /// Whether the channel answered before. Until the code is redeemed there is none.
    open: bool,
    /// Messages already taken from the relay, which delivers each once.
    waiting: VecDeque<EnrollmentPayload>,
    deadline: Instant,
    poll: Duration,
}

impl std::fmt::Debug for EnrollmentChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The id is the capability to post.
        f.debug_struct("EnrollmentChannel")
            .field("side", &self.side)
            .field("open", &self.open)
            .finish_non_exhaustive()
    }
}

/// A code another device can join with, and this device's end of the channel it opens.
#[derive(Debug)]
pub struct IssuedCode {
    /// The full-entropy code, for a QR image or a paste.
    pub code: String,
    /// The eight digits a person can type instead.
    pub text_fallback: String,
    /// The channel the other device reaches by redeeming either.
    pub channel: EnrollmentChannel,
}

/// Opens ceremonies.
pub struct EnrollmentClient {
    client: Arc<AuthenticatedClient>,
    poll: Duration,
}

impl EnrollmentClient {
    /// Build a client against the **API root** (e.g. `https://api.example.com`).
    ///
    /// # Errors
    ///
    /// [`EnrollmentError::InvalidBaseUrl`] when `api_base_url` does not parse.
    pub fn new(session: Session, api_base_url: &str) -> Result<Self, EnrollmentError> {
        let client = AuthenticatedClient::new(api_base_url, session).map_err(
            |ClientError::InvalidBaseUrl { url, reason }| EnrollmentError::InvalidBaseUrl {
                url,
                reason,
            },
        )?;
        Ok(Self {
            client: Arc::new(client),
            poll: ENROLLMENT_POLL,
        })
    }

    /// Ask the relay every `poll` while waiting.
    #[must_use]
    pub fn polling_every(mut self, poll: Duration) -> Self {
        self.poll = poll;
        self
    }

    /// Issue a code for this account, on the device that has it.
    ///
    /// # Errors
    ///
    /// The refusals [`EnrollmentError`] names: the sign-in must be recent.
    #[instrument(skip_all)]
    pub async fn issue(&self) -> Result<IssuedCode, EnrollmentError> {
        let issued = self
            .client
            .issue_enrollment_code(rest::IssueEnrollmentCodeParamsRequired {
                x_capsule_protocol: PROTOCOL_VERSION.into(),
            })
            .await
            .map_err(|error| refusal(error, issue_problem))?
            .into_inner();
        tracing::info!("enrollment: a code was issued");
        Ok(IssuedCode {
            code: issued.code,
            text_fallback: issued.text_fallback,
            channel: self.channel(issued.channel_id, Side::Initiator, false),
        })
    }

    /// Redeem `code`, in either spelling, on the device that joins.
    ///
    /// # Errors
    ///
    /// The refusals [`EnrollmentError`] names. A code that is unknown, used or too old is `404`.
    #[instrument(skip_all)]
    pub async fn redeem(&self, code: &str) -> Result<EnrollmentChannel, EnrollmentError> {
        let opened = self
            .client
            .redeem_enrollment_code(
                rest::RedeemEnrollmentCodeParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
                rest::types::RedeemRequest {
                    code: code.trim().to_owned(),
                },
            )
            .await
            .map_err(|error| refusal(error, redeem_problem))?
            .into_inner();
        tracing::info!("enrollment: a code was redeemed");
        Ok(self.channel(opened.channel_id, Side::Enrollee, true))
    }

    fn channel(&self, id: String, side: Side, open: bool) -> EnrollmentChannel {
        EnrollmentChannel {
            client: Arc::clone(&self.client),
            id,
            side,
            open,
            waiting: VecDeque::new(),
            deadline: Instant::now() + ENROLLMENT_WAIT,
            poll: self.poll,
        }
    }
}

impl EnrollmentChannel {
    /// Send `payload` to the other device.
    ///
    /// # Errors
    ///
    /// [`EnrollmentError::Closed`] when the channel is gone, and the refusals it names.
    pub async fn send(&self, payload: &EnrollmentPayload) -> Result<(), EnrollmentError> {
        self.client
            .relay_enrollment_payload(
                &self.id,
                rest::RelayEnrollmentPayloadParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
                rest::types::RelayRequest {
                    direction: self.side.other().to_owned(),
                    payload: payload.encode()?,
                },
            )
            .await
            .map_err(|error| closed(refusal(error, relay_problem)))?;
        Ok(())
    }

    /// Wait for the next message of the other device's.
    ///
    /// # Errors
    ///
    /// [`EnrollmentError::TimedOut`] when none comes in time, [`EnrollmentError::Closed`] when the
    /// channel is gone, and [`EnrollmentError::Payload`] for something that is no message.
    pub async fn receive(&mut self) -> Result<EnrollmentPayload, EnrollmentError> {
        loop {
            if let Some(payload) = self.waiting.pop_front() {
                return Ok(payload);
            }
            match self.drain().await {
                Ok(payloads) => {
                    self.open = true;
                    for payload in payloads {
                        self.waiting.push_back(EnrollmentPayload::decode(&payload)?);
                    }
                    if self.waiting.contains(&EnrollmentPayload::Stopped) {
                        return Err(EnrollmentError::Closed);
                    }
                    if !self.waiting.is_empty() {
                        continue;
                    }
                }
                Err(error) if !self.open && error.is_status(404) => {}
                Err(error) if error.is_status(429) => {
                    tracing::debug!("enrollment: the relay asks to wait");
                }
                Err(error) => return Err(closed(error)),
            }
            if Instant::now() + self.poll > self.deadline {
                return Err(EnrollmentError::TimedOut);
            }
            tokio::time::sleep(self.poll).await;
        }
    }

    async fn drain(&self) -> Result<Vec<String>, EnrollmentError> {
        Ok(self
            .client
            .drain_enrollment_channel(
                &self.id,
                rest::DrainEnrollmentChannelParamsRequired {
                    direction: self.side.own().into(),
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
            )
            .await
            .map_err(|error| refusal(error, drain_problem))?
            .into_inner()
            .payloads)
    }

    /// End the ceremony: the device that issued the code closes the channel, and what is not
    /// delivered is dropped, and the other says that it stopped. Best effort: the channel runs out
    /// by itself.
    pub async fn close(self) {
        if self.side == Side::Enrollee {
            if let Err(error) = self.send(&EnrollmentPayload::Stopped).await {
                tracing::debug!(%error, "enrollment: the other device was not told");
            }
            return;
        }
        let closed = self
            .client
            .close_enrollment_channel(
                &self.id,
                rest::CloseEnrollmentChannelParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
            )
            .await
            .map_err(|error| refusal(error, close_problem));
        if let Err(error) = closed {
            tracing::debug!(%error, "enrollment: the channel was not closed");
        }
    }
}

/// A `404` on a channel that was open means that it is gone.
fn closed(error: EnrollmentError) -> EnrollmentError {
    if error.is_status(404) {
        EnrollmentError::Closed
    } else {
        error
    }
}

/// Map a generated-client failure: a declared refusal through what `declared` takes out of it (the
/// code and the detail), everything else to a wire class.
fn refusal<E>(error: rest::Error<E>, declared: fn(E) -> (String, Option<String>)) -> EnrollmentError
where
    E: std::error::Error + 'static,
{
    if let Some(refusal) = crate::client::upgrade_required_of(&error) {
        return EnrollmentError::UpgradeRequired(Box::new(refusal));
    }
    match error {
        rest::Error::Api(response) => {
            let status = response.status().as_u16();
            let (code, detail) = declared(response.into_inner());
            tracing::debug!(status, %code, "enrollment: request refused");
            EnrollmentError::Refused {
                status,
                code: Some(code),
                detail: detail.unwrap_or_default(),
            }
        }
        rest::Error::UnexpectedStatus { status, .. } => EnrollmentError::Refused {
            status: status.as_u16(),
            code: None,
            detail: String::new(),
        },
        rest::Error::RequestConstruction(_) if is_token_failure(&error) => {
            EnrollmentError::Unauthorized
        }
        other => EnrollmentError::Transport(describe_error(&other)),
    }
}

/// Takes the code and the detail out of an operation's declared refusal.
macro_rules! problem {
    ($name:ident, $error:ident, $($status:ident)+) => {
        fn $name(error: rest::$error) -> (String, Option<String>) {
            match error {
                $(rest::$error::$status(problem) => (problem.code, problem.detail),)+
            }
        }
    };
}

problem!(issue_problem, IssueEnrollmentCodeError,
    Status400 Status401 Status403 Status413 Status425 Status426 Status429 Status503);
problem!(redeem_problem, RedeemEnrollmentCodeError,
    Status400 Status404 Status408 Status413 Status415 Status422 Status425 Status426 Status429
    Status503);
problem!(relay_problem, RelayEnrollmentPayloadError,
    Status400 Status404 Status408 Status413 Status415 Status422 Status425 Status426 Status429
    Status503);
problem!(drain_problem, DrainEnrollmentChannelError,
    Status400 Status404 Status413 Status429 Status503);
problem!(close_problem, CloseEnrollmentChannelError,
    Status400 Status401 Status403 Status404 Status413 Status425 Status426 Status503);

#[cfg(test)]
mod tests;

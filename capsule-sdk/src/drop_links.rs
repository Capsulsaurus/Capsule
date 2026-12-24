//! The owner's upload-link operations over the generated client: provision a link the library
//! issued (`POST /v1/drops/links`), list the account's links (`GET /v1/drops/links`), and revoke
//! one (`DELETE /v1/drops/links/{opaque_id}`).
//!
//! Orchestration only. The link is built in `capsule-core` by
//! [`UploadLinkIssuer::create_link`](capsule_core::drop::UploadLinkIssuer::create_link), which
//! mints the opaque id and the Drop Key. The server learns the id, the limits, what a passphrase
//! is proved against, and the Drop Key's private half sealed for the owner. The public half and
//! the passphrase salt go to the guest in the URL's fragment ([`upload_url`]) and nowhere else.
//!
//! The sealed private half is what lets a later session, or another device, open what guests sent:
//! [`DropLinkClient::list`] returns it, and
//! `Workspace::restore_upload_link` checks and opens it.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::keys::SealedSecret;
use capsule_core::crypto::primitives::{CRYPTO_SUITE_ID, PROTOCOL_VERSION};
use capsule_core::drop::{LinkCaps, UploadLink, UploadLinkId};
use jiff::Timestamp;
use tracing::instrument;

use crate::auth::Session;
use crate::client::{
    AuthenticatedClient, ClientError, absent_unless, describe_error, is_token_failure,
};
use crate::deadline::{seconds_until, shown_after};
use crate::rest;

/// Why an upload-link operation, or one on the drops that came through a link, did not complete.
#[derive(Debug, thiserror::Error)]
pub enum DropLinkError {
    /// The configured API root is not a URL operation paths can hang off.
    #[error("invalid base URL {url:?}: {reason}")]
    InvalidBaseUrl {
        /// The offending URL.
        url: String,
        /// Why it was refused.
        reason: String,
    },
    /// The link's expiry is not an RFC 3339 instant, so nothing was sent.
    #[error("the link's expiry cannot be read: {0}")]
    BadExpiry(String),
    /// The server refused the request, or answered a status this client does not model.
    #[error("the upload request was refused ({status}): {detail}")]
    Refused {
        /// The HTTP status.
        status: u16,
        /// The server's stable `error.*` code, when the body carried one.
        code: Option<String>,
        /// The server's English detail, empty when it gave none.
        detail: String,
    },
    /// The session could not produce a credential, so nothing was sent.
    #[error("the upload request was not authorized")]
    Unauthorized,
    /// The server will not take this client's writes (issue #674).
    #[error(transparent)]
    UpgradeRequired(Box<crate::net::negotiation::UpgradeRequired>),
    /// The server answered with something that is not an upload link's record.
    #[error("the server's answer is not an upload link's record: {0}")]
    BadAnswer(&'static str),
    /// The request did not complete.
    #[error("the upload request did not complete: {0}")]
    Transport(String),
    /// A waiting drop's bytes could not be fetched, or are not the ones it names.
    #[error("the drop could not be fetched: {0}")]
    Content(crate::fetch::FetchError),
}

impl DropLinkError {
    /// The stable `error.*` catalog code a client localizes, when the server sent one.
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::Refused { code, .. } => code.as_deref(),
            Self::UpgradeRequired(refusal) => Some(refusal.error_code()),
            Self::InvalidBaseUrl { .. }
            | Self::BadExpiry(_)
            | Self::Unauthorized
            | Self::BadAnswer(_)
            | Self::Transport(_) => None,
            Self::Content(error) => error.error_code(),
        }
    }
}

/// What the server returned as the private half of a link's Drop Key.
///
/// A state of the one link, never a failure of the list: a key this build cannot read must not
/// hide the other links, or the id its own link is revoked by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListedDropKey {
    /// The key, sealed for the owner.
    Sealed(SealedSecret),
    /// The server holds none, because the link was provisioned before it kept them. Nothing sent
    /// through such a link can be opened any more.
    Absent,
    /// The server holds something this build cannot read, such as a key sealed for a recipient a
    /// later version added.
    Unreadable,
}

impl ListedDropKey {
    /// Read the base64 the server returned for `link`, if it returned any.
    fn read(link: UploadLinkId, encoded: Option<String>) -> Self {
        let Some(encoded) = encoded else {
            return Self::Absent;
        };
        let secret = BASE64
            .decode(encoded)
            .map_err(|_| "it is not base64")
            .and_then(|bytes| {
                SealedSecret::from_bytes(&bytes).map_err(|_| "it is no sealed secret known here")
            });
        match secret {
            Ok(secret) => Self::Sealed(secret),
            Err(reason) => {
                tracing::warn!(opaque_id = %link.to_hex(), reason, "a link's sealed key is unreadable");
                Self::Unreadable
            }
        }
    }
}

/// One of the account's upload links, as the server keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionedLink {
    /// The link's id.
    pub link: UploadLinkId,
    /// When it was provisioned, RFC 3339.
    pub created_at: String,
    /// When it was revoked, if it was.
    pub revoked_at: Option<String>,
    /// The limits it was provisioned with.
    pub caps: LinkCaps,
    /// Whether a guest must also know a passphrase.
    pub has_passphrase: bool,
    /// How many ciphertext bytes have been spent of its limit.
    pub used_bytes: u64,
    /// How many files have been spent of its limit.
    pub used_files: u32,
    /// The Drop Key's private half.
    pub sealed_drop_key: ListedDropKey,
}

impl ProvisionedLink {
    /// Read `wire`, with its expiry placed on this device's clock at `now`.
    fn read(wire: rest::types::UploadLinkResponse, now: Timestamp) -> Result<Self, DropLinkError> {
        let link = UploadLinkId::from_hex(&wire.opaque_id)
            .ok_or(DropLinkError::BadAnswer("the opaque id is malformed"))?;
        Ok(Self {
            link,
            created_at: wire.created_at,
            revoked_at: wire.revoked_at.into_option(),
            caps: LinkCaps {
                expires_at: wire
                    .expires_in
                    .into_option()
                    .map(|seconds| shown_after(now, seconds)),
                max_total_bytes: wire.max_total_bytes.into_option(),
                max_file_count: wire.max_file_count.into_option(),
                max_file_size: wire.max_file_size.into_option(),
                single_use: wire.single_use,
            },
            has_passphrase: wire.has_passphrase,
            used_bytes: wire.used_bytes,
            used_files: wire.used_files,
            sealed_drop_key: ListedDropKey::read(link, wire.sealed_drop_key.into_option()),
        })
    }
}

/// The `POST /v1/drops/links` body for `link`.
///
/// The Drop Key's public half and the passphrase salt are not in it: a server that had them could
/// make drops of its own look like a guest's, or try passphrases. The expiry goes as the seconds
/// left at `now`, on the clock it was set on.
///
/// # Errors
///
/// [`DropLinkError::BadExpiry`] when the link's expiry is not RFC 3339.
pub fn provision_request(
    link: &UploadLink,
    now: Timestamp,
) -> Result<rest::types::ProvisionLinkRequest, DropLinkError> {
    let expires_in = link
        .caps
        .expires_at
        .as_deref()
        .map(|expiry| seconds_until(expiry, now))
        .transpose()
        .map_err(|error| DropLinkError::BadExpiry(error.to_string()))?;
    Ok(rest::types::ProvisionLinkRequest {
        opaque_id: link.link_id.to_hex(),
        crypto_suite_id: CRYPTO_SUITE_ID,
        expires_in: absent_unless(expires_in),
        max_total_bytes: absent_unless(link.caps.max_total_bytes),
        max_file_count: absent_unless(link.caps.max_file_count),
        max_file_size: absent_unless(link.caps.max_file_size),
        single_use: Some(link.caps.single_use),
        passphrase_verifier: absent_unless(
            link.passphrase
                .as_ref()
                .map(|gate| BASE64.encode(gate.verifier)),
        ),
        sealed_drop_key: BASE64.encode(link.sealed_drop_key.to_bytes()),
    })
}

/// The URL a guest opens: `{origin}/u/{opaque_id}#{fragment}`.
///
/// `origin` is the server's public origin; a trailing `/` is dropped so the path is not doubled.
/// A browser never sends the fragment to the server.
#[must_use]
pub fn upload_url(origin: &str, link: &UploadLink) -> String {
    format!(
        "{}/u/{}#{}",
        origin.trim_end_matches('/'),
        link.link_id.to_hex(),
        link.fragment()
    )
}

/// Provisions, lists and revokes the caller's upload links.
pub struct DropLinkClient {
    client: AuthenticatedClient,
}

impl DropLinkClient {
    /// Build a client against the **API root** (e.g. `https://api.example.com`), the origin the
    /// generated operation paths hang off.
    ///
    /// # Errors
    ///
    /// [`DropLinkError::InvalidBaseUrl`] when `api_base_url` does not parse.
    pub fn new(session: Session, api_base_url: &str) -> Result<Self, DropLinkError> {
        Ok(Self {
            client: api_client(session, api_base_url)?,
        })
    }

    /// Provision `link`, so guests can deposit through its URL.
    ///
    /// # Errors
    ///
    /// The refusals [`DropLinkError`] names, and [`DropLinkError::BadAnswer`] when the server
    /// confirms a different link.
    #[instrument(skip_all, fields(opaque_id = %link.link_id.to_hex(), protected = link.passphrase.is_some()))]
    pub async fn provision(&self, link: &UploadLink) -> Result<(), DropLinkError> {
        let echoed = self
            .client
            .provision_link(
                rest::ProvisionLinkParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
                provision_request(link, Timestamp::now())?,
            )
            .await
            .map_err(|error| refusal(error, provision_problem))?
            .into_inner()
            .opaque_id;
        if echoed != link.link_id.to_hex() {
            return Err(DropLinkError::BadAnswer("it confirms another link"));
        }
        tracing::info!("upload link provisioned");
        Ok(())
    }

    /// Every upload link of the caller's, live or not, oldest first.
    ///
    /// # Errors
    ///
    /// The refusals [`DropLinkError`] names, and [`DropLinkError::BadAnswer`] for a record that
    /// does not name its link. A key that does not decode is [`ListedDropKey::Unreadable`].
    #[instrument(skip(self))]
    pub async fn list(&self) -> Result<Vec<ProvisionedLink>, DropLinkError> {
        let links = self
            .client
            .list_upload_links(rest::ListUploadLinksParamsRequired {
                x_capsule_protocol: PROTOCOL_VERSION.into(),
            })
            .await
            .map_err(|error| refusal(error, list_problem))?
            .into_inner()
            .links;
        tracing::debug!(links = links.len(), "upload links listed");
        let now = Timestamp::now();
        links
            .into_iter()
            .map(|link| ProvisionedLink::read(link, now))
            .collect()
    }

    /// Revoke the caller's `link`. The server answers the same whether the link was the caller's,
    /// was already revoked, or never existed.
    ///
    /// # Errors
    ///
    /// The refusals [`DropLinkError`] names.
    #[instrument(skip_all, fields(opaque_id = %link.to_hex()))]
    pub async fn revoke(&self, link: UploadLinkId) -> Result<(), DropLinkError> {
        self.client
            .revoke_link(
                link.to_hex(),
                rest::RevokeLinkParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
            )
            .await
            .map_err(|error| refusal(error, revoke_problem))?;
        tracing::info!("upload link revocation accepted");
        Ok(())
    }
}

/// The generated client for the drop operations.
pub(crate) fn api_client(
    session: Session,
    api_base_url: &str,
) -> Result<AuthenticatedClient, DropLinkError> {
    AuthenticatedClient::new(api_base_url, session).map_err(|error| match error {
        ClientError::InvalidBaseUrl { url, reason } => {
            DropLinkError::InvalidBaseUrl { url, reason }
        }
    })
}

/// Map a generated-client failure: a declared refusal through the problem `declared` takes out of
/// it, everything else to a wire class.
pub(crate) fn refusal<E>(
    error: rest::Error<E>,
    declared: fn(E) -> Box<rest::types::CodedProblem>,
) -> DropLinkError
where
    E: std::error::Error + 'static,
{
    if let Some(refusal) = crate::client::upgrade_required_of(&error) {
        tracing::warn!("drop request refused: {refusal}");
        return DropLinkError::UpgradeRequired(Box::new(refusal));
    }
    match error {
        rest::Error::Api(response) => {
            let status = response.status().as_u16();
            let problem = declared(response.into_inner());
            tracing::warn!(status, code = %problem.code, "drop request refused");
            DropLinkError::Refused {
                status,
                code: Some(problem.code),
                detail: problem.detail.unwrap_or_default(),
            }
        }
        rest::Error::UnexpectedStatus { status, .. } => DropLinkError::Refused {
            status: status.as_u16(),
            code: None,
            detail: String::new(),
        },
        rest::Error::RequestConstruction(_) if is_token_failure(&error) => {
            DropLinkError::Unauthorized
        }
        other => DropLinkError::Transport(describe_error(&other)),
    }
}

fn provision_problem(error: rest::ProvisionLinkError) -> Box<rest::types::CodedProblem> {
    use rest::ProvisionLinkError as Refusal;
    match error {
        Refusal::Status400(problem)
        | Refusal::Status401(problem)
        | Refusal::Status403(problem)
        | Refusal::Status408(problem)
        | Refusal::Status413(problem)
        | Refusal::Status415(problem)
        | Refusal::Status422(problem)
        | Refusal::Status425(problem)
        | Refusal::Status426(problem)
        | Refusal::Status503(problem) => problem,
    }
}

fn list_problem(error: rest::ListUploadLinksError) -> Box<rest::types::CodedProblem> {
    use rest::ListUploadLinksError as Refusal;
    match error {
        Refusal::Status400(problem)
        | Refusal::Status401(problem)
        | Refusal::Status403(problem)
        | Refusal::Status413(problem)
        | Refusal::Status503(problem) => problem,
    }
}

fn revoke_problem(error: rest::RevokeLinkError) -> Box<rest::types::CodedProblem> {
    use rest::RevokeLinkError as Refusal;
    match error {
        Refusal::Status400(problem)
        | Refusal::Status401(problem)
        | Refusal::Status403(problem)
        | Refusal::Status413(problem)
        | Refusal::Status425(problem)
        | Refusal::Status426(problem)
        | Refusal::Status503(problem) => problem,
    }
}

#[cfg(test)]
mod tests;

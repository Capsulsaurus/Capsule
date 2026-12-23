//! Publishing and fetching the **signed device directory** (over the server's
//! directory surface).
//!
//! The directory is the user-IK-signed list of enrolled device signing keys that
//! [`verify_asset`] resolves a manifest's `created_by_device` against. Until a device's entry
//! is published, every asset it signs is [`RejectReason::UnknownDevice`] to every *other*
//! device — which is why first-device enrollment publishes before it uploads anything.
//!
//! Two rules shape this module:
//!
//! - **The bytes are opaque and travel verbatim.** The server projects exactly one field out
//!   of the document — `directory_version`, for the invariant-23 monotonicity check — and
//!   stores the rest byte-for-byte. Re-encoding the document here would detach it from the
//!   signature it carries, so the canonical CBOR `capsule-core` produced is what goes on the
//!   wire and what comes back off it.
//! - **A fetched directory is not trusted until it verifies.** [`DirectoryClient::fetch`]
//!   requires the pinned user identity key and refuses a document that does not verify under
//!   it, so a server cannot hand a client a directory listing devices the user never enrolled.
//!   The signature check itself is `capsule-core`'s ([`DeviceDirectory::verify`]); nothing
//!   cryptographic is re-implemented here.
//!
//! - **A publish names the key it is signed under.** The document carries the user identity
//!   key's signature but not the key, so [`DirectoryClient::publish`] sends the verifying key
//!   beside it, base64 in `X-Capsule-Identity-Key`. The server anchors that key on
//!   first publish, refuses any other thereafter, and refuses a document that does not verify
//!   under it — invariant 23's second clause. Without the header every publish is a `400`.
//!
//! Both operations are generated from the committed contract; their bodies are carried as the
//! signed bytes they are.
//!
//! [`verify_asset`]: capsule_core::crypto::verify_asset::verify_asset
//! [`RejectReason::UnknownDevice`]: capsule_core::crypto::verify_asset::RejectReason::UnknownDevice

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::keys::{DeviceDirectory, HybridVerifyingKey};
use capsule_core::crypto::primitives::PROTOCOL_VERSION;
use capsule_i18n::error_codes;
use tracing::instrument;
use uuid::Uuid;

use crate::auth::{AuthError, Session};
use crate::client::wire::{Caller, Failed};
use crate::rest;

/// What a failure names as the endpoint.
const ENDPOINT: &str = "device directory";

/// Everything the device-directory flows can fail with. Callers switch on the typed variant
/// (or its stable `error.*` code), never on a bare status.
#[derive(Debug, thiserror::Error)]
pub enum DirectoryError {
    /// The authenticated request itself failed (transport, session expiry, refresh).
    #[error(transparent)]
    Auth(#[from] AuthError),
    /// The server rejected the document as malformed (`400`).
    #[error("the server rejected the device directory as malformed")]
    Malformed,
    /// The presented identity key is not the account's anchored one (`403`): the
    /// document is well-formed and verifies, but under somebody else's key.
    #[error("the device directory is signed under a key that is not the account's identity anchor")]
    IdentityMismatch,
    /// The submitted `directory_version` does not advance the stored one (`409`, invariant 23 —
    /// the anti-rollback rule). Re-fetch, re-key, and re-publish at a higher version.
    #[error("device directory version does not advance the published one")]
    VersionConflict,
    /// No directory has been published for the requested user (`404`).
    #[error("no device directory published for this user")]
    NotPublished,
    /// The directory bytes could not be (de)serialized as the canonical `DeviceDirectory`.
    #[error("device directory codec error: {0}")]
    Codec(String),
    /// A fetched directory does not verify under the pinned user identity key — a foreign or
    /// forged document. Fail-closed: it is never returned to the caller.
    #[error("the fetched device directory does not verify under the pinned user identity key")]
    UntrustedSignature,
    /// The server returned an unmodeled status.
    #[error("unexpected {status} response from the device-directory endpoint")]
    Unexpected {
        /// The HTTP status code the server returned.
        status: u16,
    },
}

impl DirectoryError {
    /// The stable `error.*` catalog code for this failure, when one applies. Clients localize
    /// the code; the English detail message stays English.
    pub fn error_code(&self) -> Option<&'static str> {
        match self {
            Self::Malformed => Some(error_codes::DIRECTORY_MALFORMED),
            Self::IdentityMismatch => Some(error_codes::DIRECTORY_IDENTITY_MISMATCH),
            Self::VersionConflict => Some(error_codes::DIRECTORY_VERSION_CONFLICT),
            Self::UntrustedSignature => Some(error_codes::DIRECTORY_UNTRUSTED_SIGNATURE),
            _ => None,
        }
    }
}

/// The device-directory client. Borrows an authenticated [`Session`], so every call rides the
/// SDK's bearer/refresh machinery and no token is handled here.
#[derive(Clone)]
pub struct DirectoryClient {
    caller: Caller,
}

impl DirectoryClient {
    /// Build a client against the API base URL — the same base the auth session authenticates
    /// against (e.g. `https://api.example.com/v1/auth`).
    pub fn new(session: Session, api_base_url: &str) -> Self {
        Self {
            caller: Caller::with_session(session, api_base_url),
        }
    }

    /// Publish `directory` for the authenticated caller, returning the `directory_version` the
    /// server now stores.
    ///
    /// `identity_key` is the account's user identity **verifying** key — the key `directory` is
    /// signed under. It travels base64 in `X-Capsule-Identity-Key`; the server anchors it on
    /// the first publish, answers [`DirectoryError::Malformed`] for a document that does not
    /// verify under it, and [`DirectoryError::IdentityMismatch`] for a key other than the
    /// anchored one.
    ///
    /// Idempotent only at the *same* version is **not** the contract: invariant 23 requires the
    /// version to advance, so re-publishing an unchanged document answers
    /// [`DirectoryError::VersionConflict`]. Publish when the document actually changes — a
    /// device enrolled, a device revoked.
    #[instrument(skip_all, fields(directory_version = directory.core.directory_version))]
    pub async fn publish(
        &self,
        directory: &DeviceDirectory,
        identity_key: &HybridVerifyingKey,
    ) -> Result<u64, DirectoryError> {
        let body = capsule_core::cbor::to_canonical_vec(directory)
            .map_err(|e| DirectoryError::Codec(e.to_string()))?;
        let identity = BASE64.encode(identity_key.to_bytes());
        tracing::debug!(bytes = body.len(), "publishing the signed device directory");
        let answer = self
            .caller
            .call(|client| {
                let params: rest::PublishDeviceDirectoryParams =
                    rest::PublishDeviceDirectoryParamsRequired {
                        x_capsule_protocol: PROTOCOL_VERSION.into(),
                    }
                    .into();
                let params = rest::PublishDeviceDirectoryParams {
                    x_capsule_identity_key: Some(identity.clone()),
                    ..params
                };
                let body = body.clone();
                async move { client.publish_device_directory(params, body).await }
            })
            .await;
        let wire = match answer {
            Ok(answer) => answer.into_inner(),
            Err(Failed::Refused(refusal)) => return Err(publish_status_error(refusal.status)),
            Err(other) => return Err(other.into_auth(ENDPOINT).into()),
        };
        tracing::info!(
            directory_version = wire.directory_version,
            "device directory published"
        );
        Ok(wire.directory_version)
    }

    /// Fetch `user_id`'s signed device directory and **verify it under `pinned_user_ik`** before
    /// returning it. A document that does not verify is [`DirectoryError::UntrustedSignature`]
    /// and never reaches the caller.
    ///
    /// The anti-rollback high-water mark is the caller's to keep: compare
    /// `core.directory_version` against the highest version already seen for this user and
    /// refuse a regression, exactly as the sync feed's `sync_seq` is refused.
    #[instrument(skip_all, fields(user_id = %user_id))]
    pub async fn fetch(
        &self,
        user_id: Uuid,
        pinned_user_ik: &HybridVerifyingKey,
    ) -> Result<DeviceDirectory, DirectoryError> {
        let answer = self
            .caller
            .call(|client| async move {
                client
                    .fetch_device_directory(
                        user_id.hyphenated().to_string(),
                        rest::FetchDeviceDirectoryParamsRequired {
                            x_capsule_protocol: PROTOCOL_VERSION.into(),
                        },
                    )
                    .await
            })
            .await;
        let bytes = match answer {
            Ok(answer) => answer.into_inner(),
            Err(Failed::Refused(refusal)) if refusal.status == 404 => {
                return Err(DirectoryError::NotPublished);
            }
            Err(Failed::Refused(refusal)) => {
                return Err(DirectoryError::Unexpected {
                    status: refusal.status,
                });
            }
            Err(other) => return Err(other.into_auth(ENDPOINT).into()),
        };
        let directory: DeviceDirectory = capsule_core::cbor::from_slice(&bytes)
            .map_err(|e| DirectoryError::Codec(e.to_string()))?;

        // Fail closed: an unverified directory is worse than none, because it would let a
        // server introduce a device key of its choosing into the trusted set.
        if !directory.verify(pinned_user_ik) {
            tracing::warn!("fetched device directory failed its user-IK signature check");
            return Err(DirectoryError::UntrustedSignature);
        }
        tracing::info!(
            directory_version = directory.core.directory_version,
            devices = directory.core.devices.len(),
            "device directory fetched and verified"
        );
        Ok(directory)
    }
}

/// Map a publish refusal onto its typed variant. Kept separate so the status table is one
/// readable list rather than a match arm buried in the request path.
fn publish_status_error(status: u16) -> DirectoryError {
    match status {
        400 => DirectoryError::Malformed,
        403 => DirectoryError::IdentityMismatch,
        409 => DirectoryError::VersionConflict,
        other => DirectoryError::Unexpected { status: other },
    }
}

#[cfg(test)]
mod tests;

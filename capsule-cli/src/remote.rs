//! The CLI's networked commands — `auth login/logout`, `sync`, `list` — expressed
//! entirely over `capsule-sdk`.
//!
//! The CLI is a client: it **never hand-rolls a network flow**. Every request here
//! goes through an SDK primitive — [`AuthClient`]/[`Session`] for auth, and
//! [`SyncConsumer`]/[`SyncState`] for the feed — so token refresh, the protocol
//! handshake, the `401`/`Unauthenticated` retry, and the anti-rewind contract are
//! the SDK's, not re-implemented here. These functions are the testable core the
//! binary's command arms call and the E2E round-trip drives directly.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::PathBuf;

use capsule_core::backup::BackupError;
use capsule_core::crypto::CryptoError;
use capsule_core::crypto::escrow_write::RootEscrow;
use capsule_core::crypto::hash::hash_bytes;
use capsule_core::crypto::keys::{
    DeviceDirectory, HybridSigningKey, HybridVerifyingKey, MasterKey,
};
use capsule_core::crypto::primitives::{Argon2Params, DeviceTier};
use capsule_core::crypto::provenance::ProvenanceRecord;
use capsule_core::crypto::pwkdf::WrappedSecret;
use capsule_core::crypto::recovery_key::RecoveryAnchor;
use capsule_library::import::UploadPolicy;
use capsule_library::library::{KeyPinError, ReleaseDecision, StorageVerdict, StorageVerifier};
use capsule_library::lifecycle::{
    EscrowChange, LifecycleError, ReadBackSource, ResealRefusal, SeenEscrow, VerifiedHead,
    Workspace,
};
use capsule_sdk::albums::{AlbumClient, AlbumTransport, LifecycleOpError};
use capsule_sdk::auth::{AuthClient, AuthError, LoginOutcome, Session, SignInOptions};
use capsule_sdk::client::AuthenticatedClient;
use capsule_sdk::directory::{DirectoryClient, DirectoryError};
use capsule_sdk::enrollment::EnrollmentError;
use capsule_sdk::events::TransferEvents;
use capsule_sdk::fetch::{HttpBlobSource, RangedFetcher};
use capsule_sdk::moderation::ModerationError;
use capsule_sdk::net::ConnectionClass;
use capsule_sdk::net::admission::Admission;
use capsule_sdk::net::path::TransferPlan;
use capsule_sdk::push::custody::{
    self, AlbumKeyEscrows, SealedEscrows, ServerKeysError, server_origin,
};
use capsule_sdk::push::{self, PushError};
use capsule_sdk::recovery::{
    EscrowStanding, EscrowStored, MintedSecret, RecoveryClient, RecoveryError,
};
use capsule_sdk::staged::{HeldBlobs, StagedScheduler, TierSessionOutcome};
use capsule_sdk::sync::{
    ChangeKind, Continuity, FeedEntry, HeldHead, SyncConsumer, SyncCursor, SyncError, SyncPage,
    SyncState, continuity, descends,
};
use capsule_sdk::upload::queue::{LaneWindows, MAX_SESSIONS_WINDOW, ServerKey};
use capsule_sdk::upload::{UploadClient, UploadError, UploadTransport};
use capsule_sdk::verify::{
    AssetQuery, HeldRelease, ReleaseCoordinator, StorageVerifyClient, VerifiedAttestation,
    VerifyError, VerifyTransport, custody_batches,
};
use secrecy::SecretString;
use serde::Serialize;
use thiserror::Error;
use tracing::instrument;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::db::LocalDb;
use crate::left_behind::{self, LeftFile};
use crate::peering_state::PeeringStateError;
use crate::restore::{self, RestoreOptions, RestoreSummary};
use crate::server_wait;
use crate::session::{SessionError, SessionStore};
use crate::syncapply::{self, LibrarySync};
use crate::syncstore::{self, Landing, SyncStoreError, SyncedAssetView, Unverified, Which};
use crate::syncverify::{Claim, Hold, Judge, newer_version};
use crate::verify::{self, VerifyOptions, VerifySummary};

/// The default sync page size (matches the server's `DEFAULT_PAGE_SIZE`).
pub const DEFAULT_SYNC_PAGE_SIZE: u32 = 256;

/// The remote endpoints and the protocol pin the CLI speaks.
#[derive(Debug, Clone)]
pub struct RemoteConfig {
    /// Base URL of the auth service (`/login`, `/refresh`, `/logout` hang off it).
    pub auth_endpoint: String,
    /// Base URL of the gRPC sync feed (`capsule.sync.v1.SyncService`).
    pub sync_endpoint: String,
    /// Base URL of the upload surface — `POST` creates a session there, and
    /// `PATCH`/`HEAD`/`DELETE` hang under `{upload_endpoint}/{id}`.
    pub upload_endpoint: String,
    /// Base URL of the album surface — `POST` provisions the caller's derived album id
    /// there, and the lifecycle-write surface hangs under
    /// `{albums_endpoint}/{album_id}/ops`.
    pub albums_endpoint: String,
}

/// The default server origin — one host, one port, matching `mise run serve-memory`.
pub const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:3000";

impl RemoteConfig {
    /// Build from `CAPSULE_ENDPOINT` (one origin for the whole server), with
    /// `CAPSULE_AUTH_ENDPOINT` / `CAPSULE_SYNC_ENDPOINT` / `CAPSULE_UPLOAD_ENDPOINT` /
    /// `CAPSULE_ALBUMS_ENDPOINT` as per-surface overrides for split deployments.
    ///
    /// The protocol version is not configurable: it is the build's (system invariant 8), so
    /// the upload path can never send a different date from every other request this binary
    /// makes.
    ///
    /// The previous defaults pointed at `127.0.0.1:8080` and `:8081` — two ports that only
    /// ever existed in the integration test, which spins the auth and sync routers on
    /// separate listeners. A real server serves both from one port, so the defaults could
    /// never reach it and every CLI invocation needed two environment variables set by hand.
    pub fn from_env() -> Self {
        let base =
            std::env::var("CAPSULE_ENDPOINT").unwrap_or_else(|_| DEFAULT_ENDPOINT.to_string());
        let whole = Self::for_server(&base);
        Self {
            auth_endpoint: std::env::var("CAPSULE_AUTH_ENDPOINT").unwrap_or(whole.auth_endpoint),
            // The gRPC service mounts at the server root: tonic discards any path on the
            // endpoint URI (`AddOrigin` keeps scheme + authority only), so a prefixed sync
            // URL is silently unreachable. Pass the bare origin.
            upload_endpoint: std::env::var("CAPSULE_UPLOAD_ENDPOINT")
                .unwrap_or(whole.upload_endpoint),
            albums_endpoint: std::env::var("CAPSULE_ALBUMS_ENDPOINT")
                .unwrap_or(whole.albums_endpoint),
            sync_endpoint: std::env::var("CAPSULE_SYNC_ENDPOINT").unwrap_or(whole.sync_endpoint),
        }
    }

    /// Every surface of the one server at `origin`, whatever the environment says: for a client
    /// that asks the person for the address.
    #[must_use]
    pub fn for_server(origin: &str) -> Self {
        let base = origin.trim_end_matches('/');
        Self {
            auth_endpoint: Self::auth_endpoint_for(base),
            sync_endpoint: base.to_owned(),
            upload_endpoint: Self::upload_endpoint_for(base),
            albums_endpoint: Self::albums_endpoint_for(base),
        }
    }

    /// Trust the PEM file `CAPSULE_CA_FILE` names for the servers this configuration reaches,
    /// and for no other: what a server behind a private CA needs. Called once, before any
    /// client is built.
    ///
    /// A file that cannot be used is reported and nothing is trusted, rather than failing the
    /// command: most commands reach no server, and the ones that do then refuse the certificate.
    pub fn trust_configured_ca(&self) {
        let Some(path) = std::env::var_os("CAPSULE_CA_FILE") else {
            return;
        };
        let path = PathBuf::from(path);
        let pem = match std::fs::read(&path) {
            Ok(pem) => pem,
            Err(error) => {
                tracing::error!(path = %path.display(), %error, "CAPSULE_CA_FILE could not be read; trusting the public roots alone");
                return;
            }
        };
        for endpoint in [
            &self.auth_endpoint,
            &self.sync_endpoint,
            &self.upload_endpoint,
            &self.albums_endpoint,
        ] {
            if let Err(error) = capsule_sdk::net::trust::trust_ca(endpoint, &pem) {
                tracing::error!(path = %path.display(), %endpoint, %error, "CAPSULE_CA_FILE was not trusted for this server");
            }
        }
    }

    /// The auth surface hangs off `/v1/auth` on the shared origin.
    fn auth_endpoint_for(base: &str) -> String {
        format!("{base}/v1/auth")
    }

    /// The upload surface hangs off `/v1/upload` on the shared origin.
    fn upload_endpoint_for(base: &str) -> String {
        format!("{base}/v1/upload")
    }

    /// The album surface hangs off `/v1/albums` on the shared origin — the API root, not
    /// under `/upload`, per the authorization contract.
    fn albums_endpoint_for(base: &str) -> String {
        format!("{base}/v1/albums")
    }
}

/// Everything the networked commands can fail with. The binary maps these to
/// localized output; where an `error.*` catalog code applies it is surfaced via
/// [`RemoteError::error_code`].
#[derive(Debug, Error)]
pub enum RemoteError {
    /// An auth flow (login/refresh/logout) failed.
    #[error(transparent)]
    Auth(#[from] AuthError),
    /// A sync flow (feed pull / reconciliation) failed.
    #[error(transparent)]
    Sync(#[from] SyncError),
    /// The persistent session store failed.
    #[error(transparent)]
    Session(#[from] SessionError),
    /// The local sync store failed.
    #[error(transparent)]
    SyncStore(#[from] SyncStoreError),
    /// The purges the local store recorded could not be read.
    #[error(transparent)]
    PeeringState(#[from] PeeringStateError),
    /// Reading an asset's upload bundle out of the local library failed.
    #[error(transparent)]
    Lifecycle(#[from] LifecycleError),
    /// An asset's upload failed.
    #[error(transparent)]
    Push(#[from] PushError),
    /// The server's published attestation keys could not be fetched, so no custody receipt
    /// could be verified and a push could confirm nothing.
    #[error("the server's attestation keys could not be fetched: {0}")]
    AttestationKeys(#[source] VerifyError),
    /// The server's published attestation keys contradict the history this library pinned for
    /// it (a pinned key was dropped or replaced), or the pin could not be read or written. The
    /// run trusts nothing the server signs and the pin is left as it was.
    #[error(transparent)]
    AttestationKeyPin(#[from] KeyPinError),
    /// The server endpoint has no origin to key its attestation-key pin by.
    #[error(
        "the server endpoint {endpoint:?} has no origin to pin attestation keys under: {reason}"
    )]
    ServerOrigin {
        /// The endpoint as configured.
        endpoint: String,
        /// Why no origin could be derived from it.
        reason: String,
    },
    /// A command needing an authenticated session found none stored.
    #[error("not authenticated")]
    NotAuthenticated,
    /// The freshly-logged-in session held no exportable tokens (should not happen).
    #[error("login produced no session tokens")]
    EmptySession,
    /// An escrow or sealed-identity call failed (`capsule auth recover`).
    #[error(transparent)]
    Recovery(#[from] RecoveryError),
    /// Fetching or publishing the account's signed device directory failed
    /// (`capsule auth recover` joining the new device to it), or `capsule auth escrow` found it
    /// signed under an identity key other than the library's (`UntrustedSignature`).
    #[error(transparent)]
    Directory(#[from] DirectoryError),
    /// The account profile could not be read, so the account's server id is unknown.
    #[error("the account profile could not be read: {0}")]
    Profile(String),
    /// A call about the account's albums failed.
    #[error(transparent)]
    Album(#[from] capsule_sdk::albums::AlbumError),
    /// The account's moderation record, or a change to who it blocks, could not be had.
    #[error(transparent)]
    Moderation(#[from] ModerationError),
    /// The moderation entries this library keeps could not be read or written.
    #[error(transparent)]
    ModerationEvidence(#[from] capsule_library::library::ModerationEvidenceError),
    /// The account activity log could not be read (`capsule auth activity`).
    #[error("the account activity log could not be read: {0}")]
    Activity(String),
    /// The recovery secret did not open this account's escrow.
    #[error("the recovery secret does not open this account's escrow")]
    WrongRecoverySecret,
    /// The file given as a recovery kit does not read.
    #[error(transparent)]
    Kit(#[from] capsule_core::backup::kit::KitError),
    /// This library has no copy of the account's recovery backup.
    #[error("there is no copy of the account's recovery backup on this device")]
    NoRecoveryCopy,
    /// `capsule auth escrow` without `--replace` found an escrow already stored for the account:
    /// storing another would retire the recovery secret that opens it.
    #[error("this account already has a recovery escrow stored")]
    EscrowAlreadyStored,
    /// `capsule auth escrow` found no escrow, and the account's directory names a recovery key: the
    /// server lost it, and takes only a copy of it back.
    #[error("the server lost this account's recovery backup and takes only a copy of it")]
    RecoveryBackupLost,
    /// `capsule auth recovery --cancel` found no change that waits.
    #[error("no change to the account's recovery backup is waiting")]
    NoRecoveryChange,
    /// `capsule auth rotate-keys` found a recovery backup from before backups were signed, which
    /// names no recovery key.
    #[error("the account has no recovery key yet")]
    NoRecoveryKey,
    /// The relay leg of adding a device stopped (`capsule device`).
    #[error(transparent)]
    Enrollment(#[from] EnrollmentError),
    /// The other device did something else than the ceremony asks for next.
    #[error("the other device did not follow the ceremony: {0}")]
    BrokenCeremony(&'static str),
    /// The user said that the two devices show different codes, or did not say that they match.
    #[error("the codes were not confirmed to match")]
    CodeNotConfirmed,
    /// The device adding this one belongs to another account than the one signed in here.
    #[error("the other device belongs to another account")]
    OtherAccount,
    /// The user did not type the minted recovery secret back, so nothing was stored.
    #[error("the recovery secret was not confirmed")]
    RecoverySecretNotConfirmed,
    /// `capsule restore` could not prepare its output directory.
    #[error("the restore output directory could not be prepared: {0}")]
    RestoreOutput(#[source] std::io::Error),
}

impl From<ServerKeysError> for RemoteError {
    fn from(error: ServerKeysError) -> Self {
        match error {
            ServerKeysError::Origin { endpoint, reason } => Self::ServerOrigin { endpoint, reason },
            ServerKeysError::Fetch(source) => Self::AttestationKeys(source),
            ServerKeysError::Pin(source) => Self::AttestationKeyPin(source),
        }
    }
}

impl RemoteError {
    /// The stable `error.*` catalog code a client localizes, when one applies.
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::Auth(error) => error.error_code(),
            Self::Sync(error) => error.error_code(),
            Self::Push(error) => error.error_code(),
            Self::AttestationKeys(VerifyError::Status { code, .. })
            | Self::Moderation(ModerationError::Status { code, .. }) => code.as_deref(),
            Self::Recovery(error) => error.error_code(),
            Self::Directory(error) => error.error_code(),
            Self::Enrollment(error) => error.error_code(),
            _ => None,
        }
    }
}

/// Read how the server signs people in from its `server-info` record (`capsule server-info`).
#[instrument(skip_all)]
pub async fn sign_in_options(remote: &RemoteConfig) -> Result<SignInOptions, RemoteError> {
    let client = AuthClient::new(&remote.auth_endpoint)?;
    Ok(client.sign_in_options().await?)
}

/// How long a password sign-in waits for the `server-info` record before asking for the
/// password anyway.
pub const SIGN_IN_OPTIONS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether the server said it refuses passwords, so a password sign-in or registration is
/// refused before the password is asked for.
///
/// Advisory, and only a `true` the server published counts: a record that omits the field (an
/// older server), cannot be read, or does not answer within [`SIGN_IN_OPTIONS_TIMEOUT`] reads
/// `false`, and the sign-in goes on to ask for the password as it always did. The server still
/// refuses with `403 error.auth.password_disabled`, so a stale or missing answer here can cost a
/// prompt, never a sign-in.
pub async fn password_sign_in_disabled(remote: &RemoteConfig) -> bool {
    password_sign_in_disabled_within(remote, SIGN_IN_OPTIONS_TIMEOUT).await
}

/// [`password_sign_in_disabled`], waiting at most `bound` for the record.
async fn password_sign_in_disabled_within(
    remote: &RemoteConfig,
    bound: std::time::Duration,
) -> bool {
    match tokio::time::timeout(bound, sign_in_options(remote)).await {
        Ok(Ok(options)) => {
            tracing::info!(
                password_disabled = options.password_disabled,
                oidc = options.oidc,
                "read the server's sign-in options"
            );
            options.password_disabled
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "server-info unreadable; offering the password sign-in");
            false
        }
        Err(_) => {
            tracing::warn!(
                timeout_ms = u64::try_from(bound.as_millis()).unwrap_or(u64::MAX),
                "server-info did not answer in time; offering the password sign-in"
            );
            false
        }
    }
}

/// Authenticate with email + password and persist the session.
///
/// The whole flow is [`AuthClient::login`]; the CLI only exports the resulting
/// [`capsule_sdk::auth::PersistedSession`] to its store. Tokens are never logged.
#[instrument(skip(store, email, password))]
pub async fn auth_login(
    remote: &RemoteConfig,
    store: &SessionStore,
    email: &str,
    password: &str,
) -> Result<LoginStep, RemoteError> {
    let mut client = AuthClient::new(&remote.auth_endpoint)?;
    if let Some(token) = store.device_token(&remote.auth_endpoint) {
        client = client.with_device_token(token);
    }
    let outcome = client.login(email, password).await?;
    settle_login(remote, store, outcome).await
}

/// Act on what a sign-in answered: persist a session, or hand back the second-factor challenge.
///
/// One place for the password path and the identity-provider path (`capsule auth login
/// --oidc`), so the two ways a sign-in can answer cannot be settled differently.
pub(crate) async fn settle_login(
    remote: &RemoteConfig,
    store: &SessionStore,
    outcome: LoginOutcome,
) -> Result<LoginStep, RemoteError> {
    match outcome {
        LoginOutcome::Session(session) => {
            persist(remote, store, session).await?;
            tracing::info!("login persisted to the session store");
            Ok(LoginStep::Complete)
        }
        // The sign-in is not finished. Nothing is persisted: there is no session yet,
        // and writing a half-authentication to the store would leave a later command believing
        // it was signed in.
        LoginOutcome::SecondFactorRequired { mfa_token, .. } => {
            tracing::info!("login needs a second factor");
            Ok(LoginStep::SecondFactorRequired { mfa_token })
        }
    }
}

/// How far [`auth_login`] got.
///
/// The CLI is interactive, so it can finish the ceremony by asking for a code — which is why
/// this is a value the caller acts on rather than an error it reports.
#[derive(Debug)]
pub enum LoginStep {
    /// Signed in, and the session is in the store.
    Complete,
    /// The password verified; a code is needed.
    SecondFactorRequired {
        /// The challenge to hand to [`auth_verify_totp`]. Good once, and for five minutes.
        mfa_token: SecretString,
    },
}

/// Complete a sign-in with the code an authenticator app is showing, and persist the session.
#[instrument(skip(store, mfa_token, totp_code))]
pub async fn auth_verify_totp(
    remote: &RemoteConfig,
    store: &SessionStore,
    mfa_token: &SecretString,
    totp_code: &str,
) -> Result<(), RemoteError> {
    let client = AuthClient::new(&remote.auth_endpoint)?;
    let session = client.verify_second_factor(mfa_token, totp_code).await?;
    persist(remote, store, session).await?;
    tracing::info!("second factor accepted; session persisted");
    Ok(())
}

/// Export a freshly opened session and write it to the store.
///
/// One place, so the two ways a sign-in can finish cannot persist differently.
async fn persist(
    remote: &RemoteConfig,
    store: &SessionStore,
    session: Session,
) -> Result<(), RemoteError> {
    let persisted = session.export().await.ok_or(RemoteError::EmptySession)?;
    store.save(&persisted)?;
    if let Some(token) = session.device_token() {
        store.save_device_token(&remote.auth_endpoint, token);
    }
    Ok(())
}

/// What `capsule auth register` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Registered {
    /// The server's id for the new account.
    pub user_id: Uuid,
    /// The version of the device directory this library published. `None` when the library holds
    /// assets under its own id, which `capsule auth escrow` settles.
    pub directory_version: Option<u64>,
}

/// Create an account anchored to `workspace`'s identity key, persist the session exactly as
/// [`auth_login`] does, and list this device in the account's directory.
///
/// `workspace` is open, so its keys are on disk before the server hears of them. Whatever fails
/// after the account exists is finished by a sign-in and [`auth_escrow`] on the same library:
/// it binds the library and publishes the directory if this did not.
///
/// A library that already holds assets signed them under its own id and cannot be bound to the
/// new account's. The account is created all the same, and nothing is published for it.
///
/// # Errors
///
/// [`RemoteError::Auth`] when the server refuses the registration, which creates nothing.
/// Anything after that leaves the account created and the session stored:
/// [`RemoteError::Profile`], [`RemoteError::Lifecycle`] or [`RemoteError::Directory`].
#[instrument(skip_all, fields(library_user = %workspace.user_id()))]
pub async fn auth_register(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
    email: &str,
    password: &str,
) -> Result<Registered, RemoteError> {
    let client = AuthClient::new(&remote.auth_endpoint)?;
    let server_id = client.sign_in_options().await?.server_id;
    let proof = workspace.registration_proof(&server_id, email);
    let session = client.register(email.trim(), password, &proof).await?;
    persist(remote, store, session.clone()).await?;
    tracing::info!("registration persisted to the session store");
    let outcome = settle_registration(remote, session.clone(), workspace).await;
    checkpoint(store, &session).await;
    outcome
}

/// Bind `workspace` to the account just registered and publish its directory, unless it holds
/// assets under another id.
async fn settle_registration(
    remote: &RemoteConfig,
    session: Session,
    workspace: &mut Workspace,
) -> Result<Registered, RemoteError> {
    let user_id = account_id(&remote.sync_endpoint, session.clone()).await?;
    if workspace.user_id() != user_id && keeps_its_id(workspace) {
        tracing::info!(
            %user_id,
            library_user = %workspace.user_id(),
            "register: the library holds assets under its own id; nothing is published yet"
        );
        return Ok(Registered {
            user_id,
            directory_version: None,
        });
    }
    workspace.bind_account_id(user_id)?;
    let directory = DirectoryClient::new(session, &remote.auth_endpoint);
    let version = join_account_directory(&directory, workspace).await?;
    tracing::info!(%user_id, directory_version = version, "register: this device is published");
    Ok(Registered {
        user_id,
        directory_version: Some(version),
    })
}

/// Revoke the session server-side and clear the local store.
///
/// Returns `false` when there was no session to log out of. The local store is
/// cleared even if the server-side revoke fails on the wire — a local logout always
/// succeeds — and the revoke error is then propagated so the caller can warn.
#[instrument(skip(store))]
pub async fn auth_logout(remote: &RemoteConfig, store: &SessionStore) -> Result<bool, RemoteError> {
    let Some(persisted) = store.load()? else {
        return Ok(false);
    };
    let client = AuthClient::new(&remote.auth_endpoint)?;
    let session = client.resume(persisted)?;
    let revoke = session.logout().await;
    store.clear()?;
    revoke?;
    tracing::info!("logout revoked server-side and cleared the session store");
    Ok(true)
}

/// Prove the account's password again on the stored session (`capsule auth reauth`), so an
/// operation that asks for a recent credential is admitted.
///
/// # Errors
///
/// [`RemoteError::NotAuthenticated`] with no stored session, and [`RemoteError::Auth`] when the
/// server refuses.
#[instrument(skip_all)]
pub async fn auth_reauth(
    remote: &RemoteConfig,
    store: &SessionStore,
    password: &str,
) -> Result<(), RemoteError> {
    let session = resume_session(remote, store).await?;
    let proved = session.reauthenticate(password).await;
    checkpoint(store, &session).await;
    Ok(proved?)
}

/// Begin turning on a second factor (`capsule auth two-factor enable`): the address an authenticator
/// app takes. Never log it.
///
/// # Errors
///
/// As [`auth_reauth`].
#[instrument(skip_all)]
pub async fn two_factor_begin(
    remote: &RemoteConfig,
    store: &SessionStore,
) -> Result<SecretString, RemoteError> {
    let session = resume_session(remote, store).await?;
    let begun = session.begin_second_factor().await;
    checkpoint(store, &session).await;
    Ok(begun?)
}

/// Finish what [`two_factor_begin`] began, with a code from the app.
///
/// # Errors
///
/// As [`auth_reauth`].
#[instrument(skip_all)]
pub async fn two_factor_confirm(
    remote: &RemoteConfig,
    store: &SessionStore,
    code: &str,
) -> Result<(), RemoteError> {
    let session = resume_session(remote, store).await?;
    let confirmed = session.confirm_second_factor(code).await;
    checkpoint(store, &session).await;
    Ok(confirmed?)
}

/// Turn the second factor off (`capsule auth two-factor disable`), with a code from the app.
///
/// # Errors
///
/// As [`auth_reauth`].
#[instrument(skip_all)]
pub async fn two_factor_disable(
    remote: &RemoteConfig,
    store: &SessionStore,
    code: &str,
) -> Result<(), RemoteError> {
    let session = resume_session(remote, store).await?;
    let disabled = session.disable_second_factor(code).await;
    checkpoint(store, &session).await;
    Ok(disabled?)
}

/// One event of the signed-in account's activity log, as `capsule auth activity` prints it.
///
/// The server's own fields, unchanged: the kind is its stable token (`sign_in.password`,
/// `session.revoked`, ...), so a script matches on what the server sent rather than on a
/// rendering of it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ActivityEntry {
    /// The server's id for the event.
    pub event_id: String,
    /// What happened.
    pub kind: String,
    /// When, RFC 3339.
    pub at: String,
    /// The `X-Request-Id` of the request that caused it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// The session that acted, when one did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// What the event is about: a session, a share link, a drop link or a peer server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
}

/// `capsule auth activity`: the signed-in account's activity log, newest first.
///
/// At most `limit` events, or the server's default page when `None`.
///
/// # Errors
///
/// [`RemoteError::NotAuthenticated`] with no stored session, and [`RemoteError::Activity`] when
/// the server cannot be reached or refuses.
#[instrument(skip(store))]
pub async fn auth_activity(
    remote: &RemoteConfig,
    store: &SessionStore,
    limit: Option<u32>,
) -> Result<Vec<ActivityEntry>, RemoteError> {
    let session = resume_session(remote, store).await?;
    let read = read_activity(&remote.sync_endpoint, session.clone(), limit).await;
    checkpoint(store, &session).await;
    let events = read?;
    tracing::info!(events = events.len(), "read the account activity log");
    Ok(events)
}

/// The listing itself, over a session somebody else persists.
async fn read_activity(
    api_root: &str,
    session: Session,
    limit: Option<u32>,
) -> Result<Vec<ActivityEntry>, RemoteError> {
    let client = AuthenticatedClient::new(api_root, session)
        .map_err(|error| RemoteError::Activity(error.to_string()))?;
    let mut params = capsule_sdk::rest::ListActivityParams::from(
        capsule_sdk::rest::ListActivityParamsRequired {
            x_capsule_protocol: capsule_core::crypto::primitives::PROTOCOL_VERSION.into(),
        },
    );
    if let Some(limit) = limit {
        params = params.limit(limit);
    }
    let response = client
        .list_activity(params)
        .await
        .map_err(|error| RemoteError::Activity(error.to_string()))?
        .into_inner();
    Ok(response
        .events
        .into_iter()
        .map(|event| ActivityEntry {
            event_id: event.event_id,
            kind: event.kind,
            at: event.at,
            request_id: event.request_id.into_option(),
            session_id: event.session_id.into_option(),
            subject: event.subject.into_option(),
        })
        .collect())
}

/// Resume the stored session, and hand back a guard that persists whatever it rotated to.
///
/// # The bug this exists to close
///
/// The server rotates on refresh: `POST /v1/auth/refresh` mints a new pair and **closes the old
/// session**, so the refresh token in the store is dead the moment the SDK uses it. Only
/// `auth_login` and `auth_register` ever wrote the store, so every later command — `sync`,
/// `push`, `list` — refreshed, worked, and threw the rotated pair away on exit. Roughly fifteen
/// minutes after signing in, every command demanded an interactive login while the refresh token
/// it had been handed still had seven days left.
///
/// It is fixed here rather than inside the SDK because the store is the CLI's: the SDK's
/// `Session` is deliberately in-memory and says so, and a library that wrote to a caller's disk
/// would be the surprising thing.
pub(crate) async fn resume_session(
    remote: &RemoteConfig,
    store: &SessionStore,
) -> Result<Session, RemoteError> {
    let persisted = store.load()?.ok_or(RemoteError::NotAuthenticated)?;
    let client = AuthClient::new(&remote.auth_endpoint)?;
    Ok(client.resume(persisted)?)
}

/// Write back whatever the session now holds.
///
/// Called on the way out of **every** command that used one, on the success path and the error
/// path alike: a refresh that landed before a later failure still rotated the token, and
/// discarding it there would leave the store holding a pair the server has already closed —
/// which is the same bug, reached by a different route.
///
/// A session that has been logged out exports nothing; that is not an error, it is the store
/// having nothing left to hold.
pub(crate) async fn checkpoint(store: &SessionStore, session: &Session) {
    let Some(persisted) = session.export().await else {
        return;
    };
    match store.save(&persisted) {
        Ok(()) => tracing::debug!("the rotated session was written back to the store"),
        // Deliberately not fatal to the command that just succeeded. The work is done; the
        // cost of a failed write-back is one interactive login, and turning it into a command
        // failure would throw away work that landed.
        Err(error) => tracing::warn!(%error, "the rotated session could not be persisted"),
    }
}

// ─── Recovery (#544) ─────────────────────────────────────────────────────────

/// What [`auth_recover`] made.
pub struct Recovered {
    /// The library, as the account on a new device.
    pub workspace: Workspace,
    /// Whether the account was ended. The directory does not list this device then, and the server
    /// takes nothing from it: it is for exporting.
    pub account_ended: bool,
}

/// `capsule auth recover`: bootstrap a library on this machine **as the signed-in account**,
/// from what the server holds and the recovery secret alone.
///
/// The flow, every leg over the SDK:
///
/// 1. resume the stored session and read the account's server id (`GET /v1/auth/profile`) —
///    the id the new library must carry, because the server refuses a directory or a manifest
///    that names any other;
/// 2. fetch the escrow, which holds the sealed identity, and the album key escrows
///    (`GET /v1/auth/escrow`, `GET /v1/auth/escrow/albums`) — both before any key derivation, so an account that never stored its identity fails at once rather than after
///    an Argon2id pass;
/// 3. unwrap the master key with the recovery secret ([`recovery_secret_candidates`] says how
///    the typed secret is read);
/// 4. create the library at `library` with `Workspace::create_from_master`, which opens the
///    sealed identity under the recovered master key and refuses before writing anything if it
///    does not open;
/// 5. adopt every escrowed album with `Workspace::adopt_album_key_escrows` (#741), so the
///    library holds the account's albums — every epoch, as the device that escrowed them held
///    them — before any later command resolves its default album with `ensure_album`, which
///    would otherwise mint a fresh key under an album id the account already wrote under;
/// 6. join the account's device directory (#625): fetch the
///    account's signed directory (`GET /v1/auth/devices/directory/{user_id}`), verify it under
///    the identity key the sealed identity opened, append the new device with
///    `Workspace::extend_account_directory` and publish it at the stored version + 1. An
///    account that never published one gets the new library's own, at version 1.
///
/// An account its owner ended takes no new device, so step 6 is refused. The library stays then,
/// when the certificate that ended the account is signed by the identity key just recovered: it
/// opens everything the account holds, so its owner can export it, and nothing it signs is taken.
///
/// Steps 5 and 6 are otherwise part of the recovery, not a follow-up: a library missing an album would
/// mint over it, and a device the directory does not list signs nothing the account's other
/// devices accept. So a failure in either **removes the library step 4 created** — it holds
/// nothing but the keys minted for it moments earlier — and returns the error, which leaves the
/// path as it was and makes rerunning the command the retry. Every refusal before step 4 writes
/// nothing.
///
/// # Errors
///
/// [`RemoteError::NotAuthenticated`] with no stored session; [`RemoteError::Recovery`] for an
/// escrow, sealed-identity or album-key refusal (`IdentityNotStored` carries its own code);
/// [`RemoteError::WrongRecoverySecret`] when no reading of the secret opens the escrow;
/// [`RemoteError::Lifecycle`] when the library cannot be created, an album key escrow opens
/// under the recovered master key but is inconsistent (one sealed under another master key is
/// skipped, not refused), or the account's directory cannot be extended with the new device; [`RemoteError::Directory`] when the account's directory cannot be fetched, does
/// not verify, or the publish is refused.
#[instrument(skip(store, recovery_secret, passphrase, params), fields(library = %library.display()))]
pub async fn auth_recover(
    remote: &RemoteConfig,
    store: &SessionStore,
    library: &std::path::Path,
    recovery_secret: &str,
    passphrase: &[u8],
    params: Argon2Params,
) -> Result<Recovered, RemoteError> {
    let session = resume_session(remote, store).await?;
    let outcome = recover_with(
        remote,
        session.clone(),
        library,
        recovery_secret,
        passphrase,
        params,
    )
    .await;
    checkpoint(store, &session).await;
    outcome
}

/// Open the account's escrow under each reading of the recovery secret. An escrow whose declared
/// cost is refused is reported as that: no secret was tried, so none was wrong.
fn open_escrow(
    escrow: &WrappedSecret,
    recovery_secret: &str,
) -> Result<Zeroizing<[u8; 32]>, RemoteError> {
    for candidate in recovery_secret_candidates(recovery_secret) {
        match capsule_core::backup::recover_master_key(escrow, &candidate) {
            Ok(master) => return Ok(master),
            Err(BackupError::Crypto(error @ CryptoError::PasswordCost { .. })) => {
                tracing::warn!(%error, "recover: the server's escrow declares a refused cost");
                return Err(LifecycleError::Crypto(error).into());
            }
            Err(_) => {}
        }
    }
    tracing::warn!("recover: the recovery secret did not open the escrow");
    Err(RemoteError::WrongRecoverySecret)
}

/// The recovery itself, over a session somebody else is responsible for persisting.
async fn recover_with(
    remote: &RemoteConfig,
    session: Session,
    library: &std::path::Path,
    recovery_secret: &str,
    passphrase: &[u8],
    params: Argon2Params,
) -> Result<Recovered, RemoteError> {
    // `sync_endpoint` is the bare server origin, the base every generated operation hangs off.
    let api_root = &remote.sync_endpoint;
    let user_id = account_id(api_root, session.clone()).await?;
    let recovery = RecoveryClient::new(session.clone(), api_root)?;
    let escrow = recovery.fetch_escrow().await?;
    let sealed = escrow.sealed_identity()?;
    let album_keys: Vec<(Uuid, Vec<u8>)> = recovery
        .list_album_keys()
        .await?
        .into_iter()
        .map(|escrowed| (escrowed.album_id, escrowed.blob))
        .collect();
    tracing::info!(
        %user_id,
        albums = album_keys.len(),
        "recover: fetched the escrow, the sealed identity and the album key escrows"
    );

    let master = open_escrow(escrow.blob(), recovery_secret)?;

    // `create_from_master` refuses a non-empty root, so whatever is under `library` after it
    // returns is this run's alone; `existed` says whether the root itself is.
    let existed = library.exists();
    let mut workspace = Workspace::create_from_master(
        library,
        passphrase,
        params,
        MasterKey::from_bytes(*master),
        user_id,
        sealed,
    )?;
    tracing::info!(
        %user_id,
        device = %workspace.device_id(),
        "recover: the library opens as the recovered account on a new device"
    );

    let directory = DirectoryClient::new(session, &remote.auth_endpoint);
    let joined = match workspace.adopt_album_key_escrows(&album_keys) {
        Ok(adopted) => {
            tracing::info!(
                %user_id,
                albums = adopted.adopted,
                epochs = adopted.epochs,
                unopenable = adopted.unopenable,
                "recover: the account's albums are held before anything resolves one"
            );
            join_recovered(&directory, &mut workspace, escrow.escrow(), recovery_secret).await
        }
        Err(error) => Err(error.into()),
    };
    match joined {
        Ok(version) => {
            tracing::info!(
                %user_id,
                device = %workspace.device_id(),
                directory_version = version,
                "recover: the new device is listed in the account's directory"
            );
            // An account whose directory named no recovery key, or an older one, is brought level.
            // The recovery stands without it: every sync tries again.
            // The secret the person typed says that this is the one in force.
            let named = async {
                let typed = open_recovery_key(&workspace, escrow.escrow(), recovery_secret)?;
                let key = typed.map(|(_, key)| key);
                name_recovery_key(&directory, &mut workspace, escrow.escrow(), key.as_ref()).await
            };
            if let Err(error) = named.await {
                tracing::warn!(%error, "recover: the directory does not name the recovery key yet");
            }
            workspace.remember_own_escrow(escrow.escrow())?;
            Ok(Recovered {
                workspace,
                account_ended: false,
            })
        }
        Err(RemoteError::Directory(DirectoryError::AccountEnded))
            if ended_by_its_owner(&directory, &workspace).await =>
        {
            tracing::warn!(
                %user_id,
                "recover: the account was ended; the library is kept to export from, unlisted"
            );
            workspace.remember_own_escrow(escrow.escrow())?;
            Ok(Recovered {
                workspace,
                account_ended: true,
            })
        }
        Err(error) => {
            tracing::warn!(
                %user_id,
                device = %workspace.device_id(),
                %error,
                "recover: the new library could not adopt the account's albums or join its \
                 directory; removing the library"
            );
            // Close the library's files before removing them.
            drop(workspace);
            discard_new_library(library, existed);
            Err(error)
        }
    }
}

/// Whether the server has a certificate that ends this library's account, signed by its own key.
async fn ended_by_its_owner(directory: &DirectoryClient, workspace: &Workspace) -> bool {
    let user_id = workspace.user_id();
    match directory.account_revocation(user_id).await {
        Ok(Some(certificate)) => certificate.verify(user_id, &workspace.user_ik_public()),
        Ok(None) => false,
        Err(error) => {
            tracing::warn!(%error, "recover: the account's revocation could not be read");
            false
        }
    }
}

/// Join the directory of a recovered account. When the recovery backup was made by a replacement of
/// the account's keys that stopped before its directory was published, this publishes it.
async fn join_recovered(
    directory: &DirectoryClient,
    workspace: &mut Workspace,
    escrow: &RootEscrow,
    recovery_secret: &str,
) -> Result<u64, RemoteError> {
    match join_account_directory(directory, workspace).await {
        Err(RemoteError::Directory(DirectoryError::UntrustedSignature))
            if workspace.key_replacement_unfinished() =>
        {
            let (_, key) = open_recovery_key(workspace, escrow, recovery_secret)?
                .ok_or(RemoteError::NoRecoveryKey)?;
            new_keys::publish_own(directory, workspace, &key).await
        }
        joined => joined,
    }
}

/// Make `workspace`'s device a member of its account's published device directory, returning
/// the `directory_version` the server stores afterwards.
///
/// The account's directory is fetched and verified under the identity key `workspace` holds —
/// a document that does not verify is refused by the SDK and never reaches the extend. With one
/// published, the device is appended with `Workspace::extend_account_directory` and the result
/// is published at the stored version + 1, keeping every device already listed. A directory
/// that already lists the device under its key is adopted unchanged and nothing is published.
/// With none published ([`DirectoryError::NotPublished`]), the workspace's own directory — for
/// a recovered library this device alone at version 1, for an escrowed one every device it
/// lists at the version its account bind signed — is the account's first.
///
/// Both [`auth_recover`] and [`auth_escrow`] join through here, so a library either command
/// leaves behind can author uploads the server accepts.
async fn join_account_directory(
    directory: &DirectoryClient,
    workspace: &mut Workspace,
) -> Result<u64, RemoteError> {
    let identity = workspace.user_ik_public();
    let user_id = workspace.user_id();
    let to_publish = match directory.fetch(user_id, &identity).await {
        Ok(published) => {
            let stored = published.core.directory_version;
            tracing::debug!(
                %user_id,
                directory_version = stored,
                devices = published.core.devices.len(),
                "directory: the account's directory fetched and verified"
            );
            let Some(extended) = workspace.extend_account_directory(&published)? else {
                tracing::info!(
                    %user_id,
                    directory_version = stored,
                    "directory: the account's directory already lists this device"
                );
                return Ok(stored);
            };
            extended
        }
        Err(DirectoryError::NotPublished) => {
            tracing::info!(
                %user_id,
                "directory: the account has no directory yet; publishing this device's own"
            );
            workspace.device_directory().clone()
        }
        Err(error) => return Err(error.into()),
    };
    let version = directory.publish(&to_publish, &identity).await?;
    workspace.note_published_directory(&to_publish)?;
    Ok(version)
}

/// Remove the library a failed recovery created at `root`, restoring the path to how it was:
/// absent when `existed` is false, an empty directory when it is true (the only kind
/// `create_from_master` accepts).
///
/// Best effort: the recovery has already failed, and its error is the one the caller reports.
/// A removal that fails is logged with the path, so whatever it left can be found and removed.
fn discard_new_library(root: &std::path::Path, existed: bool) {
    let outcome = if existed {
        std::fs::read_dir(root).and_then(|entries| {
            entries.into_iter().try_for_each(|entry| {
                let path = entry?.path();
                if path.is_dir() {
                    std::fs::remove_dir_all(&path)
                } else {
                    std::fs::remove_file(&path)
                }
            })
        })
    } else {
        std::fs::remove_dir_all(root)
    };
    match outcome {
        Ok(()) => tracing::info!(root = %root.display(), "recover: the new library was removed"),
        Err(error) => tracing::warn!(
            root = %root.display(),
            %error,
            "recover: the new library could not be fully removed"
        ),
    }
}

/// The signed-in account's id, as the server assigned it.
async fn account_id(api_root: &str, session: Session) -> Result<Uuid, RemoteError> {
    let client = AuthenticatedClient::new(api_root, session)
        .map_err(|error| RemoteError::Profile(error.to_string()))?;
    let profile = client
        .get_profile(capsule_sdk::rest::GetProfileParamsRequired {
            x_capsule_protocol: capsule_core::crypto::primitives::PROTOCOL_VERSION.into(),
        })
        .await
        .map_err(|error| RemoteError::Profile(error.to_string()))?
        .into_inner();
    Uuid::parse_str(&profile.user_id).map_err(|error| {
        RemoteError::Profile(format!(
            "the account id {:?} is not a UUID: {error}",
            profile.user_id
        ))
    })
}

/// The byte strings a typed recovery secret may stand for, in the order they are tried.
///
/// A secret the SDK minted (`MintedSecret`) is 32 random bytes shown to the user as 64
/// lowercase hex characters, and the escrow is wrapped under the **bytes**, not the hex. A
/// secret the user chose is wrapped under its UTF-8 text. So a 64-character hex string is tried
/// decoded first and then as typed, and anything else only as typed. Trying both costs one
/// extra Argon2id pass in the rare case a chosen passphrase is itself 64 hex characters, and
/// guessing one reading would lock that user out.
///
/// Surrounding whitespace is dropped: it is never part of a secret a person copied.
#[must_use]
pub fn recovery_secret_candidates(typed: &str) -> Vec<Vec<u8>> {
    let typed = typed.trim();
    let mut candidates = Vec::with_capacity(2);
    if typed.len() == 64
        && let Ok(bytes) = hex::decode(typed)
    {
        candidates.push(bytes);
    }
    candidates.push(typed.as_bytes().to_vec());
    candidates
}

/// What `capsule auth escrow` stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EscrowSetup {
    /// The server's id for the account, which the library is now bound to.
    pub user_id: Uuid,
    /// Whether the escrow displaced an earlier one, so the previous recovery secret has
    /// stopped working and backups made under it need re-exporting or destroying.
    pub replaced: bool,
    /// The seconds until the new backup takes effect, when it waits: the previous recovery secret
    /// was not given, so it keeps working until then.
    pub effective_in: Option<u64>,
}

/// How the account's recovery backup stands, as `capsule auth recovery` and `capsule sync` report
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecoveryReport {
    /// The backup in force, or `null` when the account has none.
    pub backup: Option<StoredBackup>,
    /// How it differs from the one this library last saw. Absent when it does not, or when no
    /// library was given.
    pub change: Option<RecoveryChange>,
    /// The seconds until a change that waits takes effect.
    pub change_effective_in: Option<u64>,
    /// Whether `capsule auth rotate-keys` was begun on this library's account and not finished.
    pub keys_unfinished: bool,
    /// How the checks of the recovery secret stand. Absent without a library or a backup.
    pub checks: Option<recovery_kit::CheckReport>,
}

/// The recovery backup in force.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoredBackup {
    /// Its generation: each store is one above the last.
    pub generation: u64,
    /// When the server accepted it, RFC 3339.
    pub stored_at: String,
    /// Which key authorized it: `recovery`, `identity`, or `none` for one stored before stores
    /// were signed.
    pub signed_by: String,
}

/// A difference a person should hear of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryChange {
    /// Another device, or somebody with the account's keys, stored a new one.
    Replaced,
    /// The server serves an older one than this library saw.
    RolledBack,
    /// The server has none any more.
    Removed,
}

impl RecoveryReport {
    fn of(standing: &EscrowStanding, change: Option<EscrowChange>) -> Self {
        Self {
            backup: Some(StoredBackup {
                generation: standing.current.seen.generation,
                stored_at: standing.current.stored_at.to_string(),
                signed_by: standing.current.signed_by.clone(),
            }),
            change: match change {
                Some(EscrowChange::Replaced) => Some(RecoveryChange::Replaced),
                Some(EscrowChange::RolledBack) => Some(RecoveryChange::RolledBack),
                Some(EscrowChange::First | EscrowChange::Unchanged) | None => None,
            },
            change_effective_in: standing.pending.as_ref().map(|(_, seconds)| *seconds),
            keys_unfinished: false,
            checks: None,
        }
    }

    /// No backup: `removed` when this library saw one before.
    fn none(removed: bool) -> Self {
        Self {
            backup: None,
            change: removed.then_some(RecoveryChange::Removed),
            change_effective_in: None,
            keys_unfinished: false,
            checks: None,
        }
    }

    /// What the person should be told, one sentence each. Empty when nothing changed.
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        let mut lines = Vec::new();
        match self.change {
            Some(RecoveryChange::Replaced) => lines.push(
                "The account's recovery backup was replaced since this device last looked. If you \
                 did not do that, someone has your account's keys."
                    .to_owned(),
            ),
            Some(RecoveryChange::RolledBack) => lines.push(
                "The server went back to an older recovery backup. Your current recovery secret \
                 may not open it: set recovery up again."
                    .to_owned(),
            ),
            Some(RecoveryChange::Removed) => lines.push(
                "The server no longer has the account's recovery backup. Store it again with \
                 'capsule auth recovery --restore': until then your recovery secret opens nothing \
                 there."
                    .to_owned(),
            ),
            None => {}
        }
        if let Some(seconds) = self.change_effective_in {
            lines.push(format!(
                "A new recovery secret takes effect in {}. If you did not ask for it, stop it \
                 with 'capsule auth recovery --cancel' and your current recovery secret.",
                approximate_wait(seconds)
            ));
        }
        if self.keys_unfinished {
            lines.push(KEYS_UNFINISHED.to_owned());
        }
        if let Some(checks) = &self.checks {
            lines.extend(checks.warnings());
        }
        lines
    }
}

/// What is said wherever a replacement of the account's keys is found half done.
pub const KEYS_UNFINISHED: &str = "Replacing the account's keys is not finished. Run 'capsule \
                                   auth rotate-keys' with your recovery secret to finish it.";

/// `seconds` in the largest whole unit a person plans by, rounded up.
#[must_use]
pub fn approximate_wait(seconds: u64) -> String {
    let (count, unit) = match seconds {
        0..=5_400 => (seconds.div_ceil(60), "minute"),
        5_401..=172_800 => (seconds.div_ceil(3_600), "hour"),
        _ => (seconds.div_ceil(86_400), "day"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural}")
}

/// `capsule auth escrow`: set up recovery for `workspace` **as the signed-in account**, so
/// [`auth_recover`] can later restore it on a new machine from the recovery secret alone.
///
/// The flow, every network leg over the SDK:
///
/// 1. resume the stored session and read the account's server id (`GET /v1/auth/profile`),
///    then refuse with [`DirectoryError::UntrustedSignature`] when the account's published
///    device directory does not verify under the library's identity key — another library of
///    the account anchored its own, so a recovery from this escrow could never join it;
/// 2. unless `replace`, refuse with [`RemoteError::EscrowAlreadyStored`] when the account
///    already has an escrow (`GET /v1/auth/escrow`): storing another would retire the secret
///    that opens it, and that may belong to another library of the same account; and refuse a
///    session whose credential is too old for the server to take an escrow from
///    ([`RecoveryClient::ensure_fresh`]);
/// 3. make the two ids one: bind an empty library to the server's id
///    (`Workspace::bind_account_id`), or, for a library that already holds assets, have the
///    server give the account the library's id (`POST /v1/auth/account-id`, #1720), which it does
///    once and only for an account that holds nothing. A crash after either is finished by a
///    rerun, which finds the two equal, and after the second by signing in again first;
/// 4. make this device a member of the account's published device directory (#920), the way
///    [`auth_recover`] does: extend the directory step 1 verified, adopt it unchanged when it
///    already lists this device, or publish the library's own as the account's first. Without
///    it the server refuses every upload this device authored
///    (`error.upload.device_not_authorized`), so `capsule push` would back nothing up. The
///    server refuses here a library whose identity key is not the one the account registered,
///    which is why this comes before a secret is shown;
///    With no escrow stored and a directory that names a recovery key, the server lost the escrow
///    and takes only a copy of it: [`RemoteError::RecoveryBackupLost`], before a secret is shown;
/// 5. mint a recovery secret and hand it to `confirm`, which shows it once and runs the
///    type-back gate; `false` is [`RemoteError::RecoverySecretNotConfirmed`];
/// 6. wrap the master key under the secret at `tier`, sign it with the sealed identity and store
///    the two as one (`PUT /v1/auth/escrow`), then each album's key escrow the server does not
///    hold current (`PUT /v1/auth/escrow/albums/{id}`, #741), so a recovery from this escrow opens
///    the library's albums. An escrow that takes effect at once has its recovery key named in the
///    account's directory.
///
/// `current` is the recovery secret in force, for a replacement that takes effect at once. Without
/// it the server makes the replacement wait ([`EscrowSetup::effective_in`]).
///
/// Every refusal before step 3 writes nothing, locally or on the server. A failure after it
/// leaves the library bound, which a rerun treats as already done. The directory is joined
/// before the escrow is stored so that a rerun after any later failure finds no escrow in its
/// way and the directory already listing this device, which it adopts without publishing.
///
/// # Errors
///
/// [`RemoteError::NotAuthenticated`] with no stored session; [`RemoteError::Profile`] when the
/// account id cannot be read; the refusals above; [`RemoteError::Directory`] when the account's
/// directory does not verify under the library's identity key (code
/// `error.directory.untrusted_signature`), cannot be fetched, or its publish is refused;
/// [`RemoteError::Lifecycle`] for the bind, the directory extend or the wrap;
/// [`RemoteError::Recovery`] for an escrow or sealed-identity call.
#[instrument(skip_all, fields(library_user = %workspace.user_id(), ?replace))]
pub async fn auth_escrow(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
    replace: Replace<'_>,
    tier: DeviceTier,
    confirm: impl FnOnce(&MintedSecret) -> bool,
) -> Result<EscrowSetup, RemoteError> {
    let session = resume_session(remote, store).await?;
    let outcome = async {
        let ready = ready_for_escrow(remote, session.clone(), workspace, replace).await?;
        let secret = MintedSecret::generate();
        if !confirm(&secret) {
            tracing::warn!(
                user_id = %ready.user_id,
                "escrow: the recovery secret was not typed back; no escrow stored"
            );
            return Err(RemoteError::RecoverySecretNotConfirmed);
        }
        store_escrow(ready, workspace, tier, &secret).await
    }
    .await;
    checkpoint(store, &session).await;
    outcome
}

/// [`auth_escrow`] up to where it shows the secret, for a client that shows it on a screen and
/// must not hold the library while the person writes it down: steps 1 to 4, without `replace`.
/// Answers with the account's id. [`auth_escrow_confirmed`] does the rest.
///
/// This device is in the account's directory afterwards, so the server no longer deletes the
/// account for having published nothing.
///
/// # Errors
///
/// Those of [`auth_escrow`].
#[instrument(skip_all, fields(library_user = %workspace.user_id()))]
pub async fn auth_escrow_begin(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
) -> Result<Uuid, RemoteError> {
    let session = resume_session(remote, store).await?;
    let ready = ready_for_escrow(remote, session.clone(), workspace, Replace::No).await;
    checkpoint(store, &session).await;
    Ok(ready?.user_id)
}

/// [`auth_escrow`] with a `secret` that the person was shown and typed back already. The steps
/// before it are made again: they find what [`auth_escrow_begin`] did, and change nothing.
///
/// # Errors
///
/// Those of [`auth_escrow`]. The server wants a recent credential
/// (`error.auth.credential_stale`), and writing a secret down can take longer than it allows: sign
/// in again and repeat the call with the same secret.
#[instrument(skip_all, fields(library_user = %workspace.user_id()))]
pub async fn auth_escrow_confirmed(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
    tier: DeviceTier,
    secret: &MintedSecret,
) -> Result<EscrowSetup, RemoteError> {
    let session = resume_session(remote, store).await?;
    let outcome = async {
        let ready = ready_for_escrow(remote, session.clone(), workspace, Replace::No).await?;
        store_escrow(ready, workspace, tier, secret).await
    }
    .await;
    checkpoint(store, &session).await;
    outcome
}

/// An account that takes an escrow of the library, and what storing one needs.
struct EscrowReady {
    user_id: Uuid,
    directory: DirectoryClient,
    recovery: RecoveryClient,
    /// The generation of the escrow in force.
    generation: Option<u64>,
    /// The recovery key in force, when its secret was given.
    current: Option<HybridSigningKey>,
}

/// Steps 1 to 4 of [`auth_escrow`], over a session somebody else is responsible for persisting.
async fn ready_for_escrow(
    remote: &RemoteConfig,
    session: Session,
    workspace: &mut Workspace,
    replace: Replace<'_>,
) -> Result<EscrowReady, RemoteError> {
    let api_root = &remote.sync_endpoint;
    let user_id = account_id(api_root, session.clone()).await?;
    let directory = DirectoryClient::new(session.clone(), &remote.auth_endpoint);
    ensure_identity_anchors_account(&directory, user_id, workspace).await?;
    let recovery = RecoveryClient::new(session.clone(), api_root)?;
    let standing = recovery.standing().await?;
    if standing.is_some() && matches!(replace, Replace::No) {
        tracing::warn!(%user_id, "escrow: refused, an escrow is already stored");
        return Err(RemoteError::EscrowAlreadyStored);
    }

    // Before anything is written, and so that no secret is shown and typed back only to be
    // refused.
    recovery.ensure_fresh().await?;

    let user_id = settle_account_id(remote, &session, user_id, workspace).await?;
    let directory_version = join_account_directory(&directory, workspace).await?;
    tracing::info!(
        %user_id,
        device = %workspace.device_id(),
        directory_version,
        "escrow: this device is listed in the account's directory"
    );
    // The server refuses a new secret here, because it could not tell it from an old escrow.
    if standing.is_none() && names_recovery_key(workspace, None) {
        tracing::warn!(%user_id, "escrow: refused, the server lost the backup the directory names");
        return Err(RemoteError::RecoveryBackupLost);
    }
    // Before the new secret is shown, so that a wrong old one costs nothing.
    let current = match (&standing, replace) {
        (Some(_), Replace::AtOnce { current }) => {
            let held = recovery.fetch_escrow().await?;
            open_recovery_key(workspace, held.escrow(), current)?.map(|(_, key)| key)
        }
        _ => None,
    };
    Ok(EscrowReady {
        user_id,
        directory,
        recovery,
        generation: standing.map(|standing| standing.current.seen.generation),
        current,
    })
}

/// Step 6 of [`auth_escrow`], with the `secret` the person confirmed.
async fn store_escrow(
    ready: EscrowReady,
    workspace: &mut Workspace,
    tier: DeviceTier,
    secret: &MintedSecret,
) -> Result<EscrowSetup, RemoteError> {
    let EscrowReady {
        user_id,
        directory,
        recovery,
        generation,
        current,
    } = ready;
    let generation = workspace.next_escrow_generation(generation)?;
    let escrow = workspace.sign_root_escrow(
        secret.as_bytes(),
        tier.params(),
        generation,
        current.as_ref(),
    )?;
    let stored = recovery.store_escrow(&escrow).await?;
    settle_stored(&directory, workspace, &escrow, &stored, current.as_ref()).await?;
    let albums = escrow_album_keys(&recovery, workspace).await?;
    recovery_kit::refresh_albums(&recovery, workspace).await?;
    tracing::info!(
        %user_id,
        escrow_replaced = stored.replaced,
        albums = albums.stored,
        uncovered = albums.uncovered.len(),
        "escrow: the escrow and the album keys are stored"
    );
    Ok(EscrowSetup {
        user_id,
        replaced: stored.replaced,
        effective_in: stored.effective_in,
    })
}

/// Whether `capsule auth escrow` may replace a recovery backup the account already has.
#[derive(Clone, Copy)]
pub enum Replace<'a> {
    /// No: it is refused.
    No,
    /// Yes, with the account's identity key alone, which the server makes wait.
    AfterWait,
    /// Yes, with the recovery secret in force, which takes effect at once.
    AtOnce {
        /// That secret, as the person typed it.
        current: &'a str,
    },
}

impl std::fmt::Debug for Replace<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::No => "No",
            Self::AfterWait => "AfterWait",
            Self::AtOnce { .. } => "AtOnce",
        })
    }
}

/// What this device did about an escrow it stored: name its recovery key and remember it, unless
/// it waits. One that waits is named by whichever device syncs first once it is in force.
async fn settle_stored(
    directory: &DirectoryClient,
    workspace: &mut Workspace,
    escrow: &RootEscrow,
    stored: &EscrowStored,
    current: Option<&HybridSigningKey>,
) -> Result<(), RemoteError> {
    if let Some(seconds) = stored.effective_in {
        tracing::warn!(seconds, "escrow: the new recovery backup waits");
        return Ok(());
    }
    workspace.remember_own_escrow(escrow)?;
    name_recovery_key(directory, workspace, escrow, current).await?;
    // At once and not at the next sync, before which the server could lose it.
    workspace.keep_recovery_copy(escrow, Vec::new())?;
    Ok(())
}

/// Put the recovery key of `escrow`, which is in force, in the account's published directory.
/// Nothing is published when it is there.
async fn name_recovery_key(
    directory: &DirectoryClient,
    workspace: &mut Workspace,
    escrow: &RootEscrow,
    current: Option<&HybridSigningKey>,
) -> Result<(), RemoteError> {
    if let Some(named) = workspace.adopt_recovery_key(escrow, current)? {
        let version = directory
            .publish(&named, &workspace.user_ik_public())
            .await?;
        workspace.note_published_directory(&named)?;
        tracing::info!(
            directory_version = version,
            "the directory names the recovery key"
        );
    }
    Ok(())
}

/// A recovery secret in the reading that opened a backup, and the recovery key it derives.
type OpenedSecret = (Zeroizing<Vec<u8>>, HybridSigningKey);

/// The recovery key of `escrow` under each reading of the typed secret, with the reading that
/// opened it. `None` for an escrow stored before stores were signed, which names no key.
fn open_recovery_key(
    workspace: &Workspace,
    escrow: &RootEscrow,
    typed: &str,
) -> Result<Option<OpenedSecret>, RemoteError> {
    for candidate in recovery_secret_candidates(typed) {
        let candidate = Zeroizing::new(candidate);
        match workspace.open_recovery_key(escrow, &candidate) {
            Ok(key) => return Ok(key.map(|key| (candidate, key))),
            Err(error @ LifecycleError::Crypto(CryptoError::PasswordCost { .. })) => {
                return Err(error.into());
            }
            Err(_) => {}
        }
    }
    tracing::warn!("the recovery secret does not open the escrow in force");
    Err(RemoteError::WrongRecoverySecret)
}

/// `capsule auth recovery`: how the account's recovery backup stands.
/// With `library`, also how it differs from what that library last saw, which is then remembered.
///
/// # Errors
///
/// [`RemoteError::NotAuthenticated`] with no stored session, [`RemoteError::Recovery`] when the
/// server does not answer, and [`RemoteError::Lifecycle`] when what the library remembers does not
/// read.
#[instrument(skip_all)]
pub async fn auth_recovery(
    remote: &RemoteConfig,
    store: &SessionStore,
    library: Option<&mut Workspace>,
) -> Result<RecoveryReport, RemoteError> {
    let session = resume_session(remote, store).await?;
    let outcome = match library {
        Some(library) => watch_recovery(remote, session.clone(), library, false).await,
        None => {
            async {
                let standing = RecoveryClient::new(session.clone(), &remote.sync_endpoint)?
                    .standing()
                    .await?;
                Ok(standing.map_or_else(
                    || RecoveryReport::none(false),
                    |standing| RecoveryReport::of(&standing, None),
                ))
            }
            .await
        }
    };
    checkpoint(store, &session).await;
    outcome
}

/// `capsule auth recovery --cancel`: stop a change that waits by storing the backup again under the
/// recovery secret in force, which only the person who has it can do.
///
/// # Errors
///
/// [`RemoteError::NoRecoveryChange`] when none waits, [`RemoteError::WrongRecoverySecret`], and
/// those of [`auth_escrow`].
#[instrument(skip_all)]
pub async fn auth_recovery_cancel(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
    current: &str,
    tier: DeviceTier,
) -> Result<RecoveryReport, RemoteError> {
    let session = resume_session(remote, store).await?;
    let outcome = cancel_with(remote, session.clone(), workspace, current, tier).await;
    checkpoint(store, &session).await;
    outcome
}

async fn cancel_with(
    remote: &RemoteConfig,
    session: Session,
    workspace: &mut Workspace,
    current: &str,
    tier: DeviceTier,
) -> Result<RecoveryReport, RemoteError> {
    let recovery = RecoveryClient::new(session.clone(), &remote.sync_endpoint)?;
    let standing = recovery
        .standing()
        .await?
        .filter(|standing| standing.pending.is_some())
        .ok_or(RemoteError::NoRecoveryChange)?;
    recovery.ensure_fresh().await?;
    let held = recovery.fetch_escrow().await?;
    let (secret, key) = open_recovery_key(workspace, held.escrow(), current)?
        .ok_or(RemoteError::WrongRecoverySecret)?;
    let generation = workspace.next_escrow_generation(Some(standing.current.seen.generation))?;
    let escrow = workspace.sign_root_escrow(&secret, tier.params(), generation, Some(&key))?;
    let stored = recovery.store_escrow(&escrow).await?;
    let directory = DirectoryClient::new(session, &remote.auth_endpoint);
    settle_stored(&directory, workspace, &escrow, &stored, Some(&key)).await?;
    tracing::info!(generation, "recovery: the change that waited is stopped");
    let standing = recovery.standing().await?;
    let standing = standing.ok_or(RecoveryError::NotEnrolled)?;
    Ok(RecoveryReport::of(&standing, None))
}

/// Compare the account's recovery backup with what `library` last saw, and name its key in the
/// account's directory when another store changed it. A `dry_run` writes nothing.
async fn watch_recovery(
    remote: &RemoteConfig,
    session: Session,
    library: &mut Workspace,
    dry_run: bool,
) -> Result<RecoveryReport, RemoteError> {
    let recovery = RecoveryClient::new(session.clone(), &remote.sync_endpoint)?;
    let Some(standing) = recovery.standing().await? else {
        let mut report = RecoveryReport::none(library.seen_escrow()?.is_some());
        report.keys_unfinished = library.key_replacement_unfinished();
        for warning in report.warnings() {
            tracing::warn!("{warning}");
        }
        return Ok(report);
    };
    let mut change = library.compare_escrow(&standing.current.seen)?;
    if standing.recovery.is_none() && names_recovery_key(library, None) {
        // The directory names a key, so the backup in force was signed once.
        change = EscrowChange::RolledBack;
    }
    if !dry_run {
        let directory = DirectoryClient::new(session, &remote.auth_endpoint);
        change = settle_change(&recovery, &directory, library, &standing, change).await?;
    }
    let mut report = RecoveryReport::of(&standing, Some(change));
    report.keys_unfinished = library.key_replacement_unfinished();
    for warning in report.warnings() {
        tracing::warn!(generation = standing.current.seen.generation, "{warning}");
    }
    if dry_run {
        report.checks = Some(watch_checks(&recovery, library, &standing, true).await?);
        return Ok(report);
    }
    if change != EscrowChange::RolledBack {
        report.checks = Some(watch_checks(&recovery, library, &standing, false).await?);
        // The status is the server's word. A number it made up would make every later backup look
        // old, so only a backup this device holds and checked is remembered.
        let held = library
            .recovery_copy()?
            .is_some_and(|copy| SeenEscrow::of(&copy.root) == standing.current.seen);
        if held || standing.current.seen.generation == 0 {
            library.remember_escrow(&standing.current.seen)?;
        }
    }
    Ok(report)
}

/// Whether the account's directory names a recovery key other than `key`.
fn names_recovery_key(library: &Workspace, key: Option<&RecoveryAnchor>) -> bool {
    let named = library.device_directory().core.recovery.as_ref();
    named.is_some_and(|named| Some(&named.anchor) != key)
}

/// Judge by the escrow itself what the status alone does not tell, and name its key in the
/// account's directory when another store changed it. One that the account's keys do not vouch for
/// is [`EscrowChange::RolledBack`], and is fetched only once: each fetch is in the owner's log and
/// counts towards the few a recovery may need.
async fn settle_change(
    recovery: &RecoveryClient,
    directory: &DirectoryClient,
    library: &mut Workspace,
    standing: &EscrowStanding,
    change: EscrowChange,
) -> Result<EscrowChange, RemoteError> {
    let seen = &standing.current.seen;
    let named = &library.device_directory().core.recovery;
    let level = named.as_ref().map(|named| &named.anchor) == standing.recovery.as_ref();
    let back = change == EscrowChange::RolledBack;
    // An escrow brought back from before says nothing of which key is in force, unless it is under
    // the very key the directory names.
    if standing.recovery.is_none() || back != level {
        return Ok(change);
    }
    if recovery_kit::is_refused(library, seen)? {
        return Ok(EscrowChange::RolledBack);
    }
    let held = recovery.fetch_escrow().await?;
    let held = held.escrow();
    let vouched = if SeenEscrow::of(held) != *seen {
        tracing::warn!("the server serves another recovery backup than its status names");
        false
    } else if back {
        library.take_restarted_escrow(held)?
    } else {
        match name_recovery_key(directory, library, held, None).await {
            Ok(()) => true,
            Err(RemoteError::Lifecycle(LifecycleError::UntrustedEscrow(_))) => false,
            Err(error) => return Err(error),
        }
    };
    if !vouched {
        recovery_kit::refuse(library, seen)?;
        return Ok(EscrowChange::RolledBack);
    }
    Ok(if back { EscrowChange::Replaced } else { change })
}

async fn watch_checks(
    recovery: &RecoveryClient,
    library: &Workspace,
    standing: &EscrowStanding,
    dry_run: bool,
) -> Result<recovery_kit::CheckReport, RemoteError> {
    let checks = recovery_kit::watch(recovery, library, standing, dry_run).await?;
    for warning in checks.warnings() {
        tracing::warn!("{warning}");
    }
    Ok(checks)
}

/// Whether `workspace` cannot take another account id: its assets are signed under the one it has,
/// and so is its recovery backup, which opens to no other.
fn keeps_its_id(workspace: &Workspace) -> bool {
    !workspace.asset_ids().is_empty() || names_recovery_key(workspace, None)
}

/// Make the library and the signed-in account name each other, and answer with the id they share.
///
/// An empty library takes the server's id. One that already signed assets under its own id keeps
/// it, and the server is asked to take that one instead (#1720).
///
/// # Errors
///
/// [`RemoteError::Auth`] when the server refuses the library's id, which changes nothing, and
/// [`RemoteError::Lifecycle`] when the bind cannot be written.
async fn settle_account_id(
    remote: &RemoteConfig,
    session: &Session,
    account: Uuid,
    workspace: &mut Workspace,
) -> Result<Uuid, RemoteError> {
    let library = workspace.user_id();
    if library != account && keeps_its_id(workspace) {
        let server_id = sign_in_options(remote).await?.server_id;
        let proof = workspace.account_id_proof(&server_id, account);
        session.change_account_id(library, &proof).await?;
        tracing::info!(%account, %library, "escrow: the account took the library's id");
        return Ok(library);
    }
    workspace.bind_account_id(account)?;
    tracing::info!(%account, "escrow: the library is bound to the server's account id");
    Ok(account)
}

/// Refuse to escrow a library whose identity key is not the one account `user_id`'s published
/// device directory is signed under.
///
/// The directory is fetched under `workspace`'s identity key: a document that verifies, or none
/// published at all ([`DirectoryError::NotPublished`], so this escrow publishes the account's
/// first directory once the library is bound), passes. A document that does not verify
/// ([`DirectoryError::UntrustedSignature`]) means another library of the account anchored its
/// own key: a recovery from this library's escrow could never join that directory (#625), so
/// the escrow is refused before a secret is minted. Any other failure is returned as is, since
/// the question cannot be answered without the directory.
async fn ensure_identity_anchors_account(
    directory: &DirectoryClient,
    user_id: Uuid,
    workspace: &Workspace,
) -> Result<(), RemoteError> {
    match directory.fetch(user_id, &workspace.user_ik_public()).await {
        Ok(published) => {
            // A library that is not bound to the account yet has seen no directory of it.
            if workspace.user_id() == user_id {
                workspace.note_published_directory(&published)?;
            }
            tracing::debug!(
                %user_id,
                directory_version = published.core.directory_version,
                "escrow: the account's directory verifies under this library's identity key"
            );
            Ok(())
        }
        Err(DirectoryError::NotPublished) => {
            tracing::debug!(%user_id, "escrow: the account has no directory published yet");
            Ok(())
        }
        Err(DirectoryError::UntrustedSignature) => {
            tracing::warn!(
                %user_id,
                library_user = %workspace.user_id(),
                "escrow: refused before minting, the account's directory is signed under another \
                 library's identity key"
            );
            Err(DirectoryError::UntrustedSignature.into())
        }
        Err(error) => {
            tracing::warn!(
                %user_id,
                %error,
                "escrow: refused, the account's directory could not be fetched"
            );
            Err(error.into())
        }
    }
}

/// The outcome of a `capsule sync` run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SyncSummary {
    /// Feed entries applied across all pages. One that did not verify is not applied.
    pub applied: usize,
    /// Number of distinct albums touched this run.
    pub albums: usize,
    /// Number of feed pages drained.
    pub pages: usize,
    /// Whether this was a dry run (nothing persisted).
    pub dry_run: bool,
    /// Whether the server had moved the library to a new sync epoch, so the drain started over
    /// from zero (#697): what it no longer lists is for `capsule sync reannounce` to give back.
    pub resynced: bool,
    /// Assets whose entry in a resync does not descend from what this device holds for them, by
    /// id: what is held stands, and `capsule sync reannounce` gives it back to the server.
    pub held: Vec<String>,
    /// Assets the feed names that are not listed, because their records did not verify or no
    /// library was open to verify them. A dry run reports only the entries it drained.
    pub unverified: Vec<Unverified>,
    /// How the account's recovery backup stands. `null` when no library was open, or the server
    /// did not say.
    pub recovery: Option<RecoveryReport>,
    /// What the sync brought into the library. `null` when no library was open, and for a dry run,
    /// which writes nothing.
    pub library: Option<Box<LibrarySync>>,
}

/// Drain the sync feed into the local store.
///
/// With `library`, every entry's records are verified before it is applied ([`crate::syncverify`]),
/// after the account's device directory is brought up to date, and what an earlier run could not
/// verify is judged again. The library is then brought up to what verified, originals included
/// ([`crate::syncapply`]), unless `dry_run`. Without it nothing can be verified: every entry is kept
/// and none is listed.
///
/// Auth rides the resumed [`Session`] (pre-flight
/// refresh + one refresh-and-retry on `Unauthenticated`); the feed and the
/// anti-rewind contract ride [`SyncConsumer::pull_into`] over a [`SyncState`]
/// rehydrated from the local store. Each validated page is persisted in one
/// transaction (unless `dry_run`), and the cursor + high-water marks survive to the
/// next run.
///
/// `from_start` discards the persisted cursor and re-drains the feed from the beginning —
/// the recovery move when the local store has drifted or been partially lost. It does **not**
/// weaken the anti-rewind contract: the per-album high-water marks are still rehydrated from
/// the store, so a replayed entry older than what was already applied is still refused.
#[instrument(skip(store, db, library))]
pub async fn sync(
    remote: &RemoteConfig,
    store: &SessionStore,
    db: &LocalDb,
    library: Option<&mut Workspace>,
    page_size: u32,
    dry_run: bool,
    from_start: bool,
) -> Result<SyncSummary, RemoteError> {
    let session = resume_session(remote, store).await?;
    let mut library = library;
    let mut replaced = None;
    let mut backup = None;
    if let Some(library) = library.as_deref_mut() {
        replaced = refresh_directory(remote, session.clone(), library, dry_run).await?;
        // The feed is still worth having when this cannot be read; the next sync asks again.
        backup = watch_recovery(remote, session.clone(), library, dry_run)
            .await
            .inspect_err(|error| {
                tracing::warn!(%error, "sync: the account's recovery backup could not be checked");
            })
            .ok();
        if !dry_run {
            take_newer_epochs(remote, session.clone(), library).await;
            crate::album::take_default(remote, session.clone(), library).await;
        }
    }
    let mut outcome = sync_with(
        remote,
        db,
        session.clone(),
        library.as_deref(),
        page_size,
        dry_run,
        from_start,
    )
    .await;
    let drained = outcome.is_ok();
    if let (Ok(summary), Some(library), false) = (&mut outcome, library.as_deref_mut(), dry_run) {
        let source = blob_source(remote, session.clone());
        // A foreground request for the originals, as a restore is: the class sizes the windows and
        // never defers it.
        let class = crate::cache::transfer_plan(Admission::process().path()).class;
        let fetcher = restore::fetcher(class, restore::RESTORE_RANGE_WINDOW);
        match syncapply::apply(db, library, &source, &fetcher).await {
            Ok(applied) => summary.library = Some(Box::new(applied)),
            Err(error) => outcome = Err(error),
        }
    }
    // Before returning, and on the failing path too: the refresh that rotated the pair happened
    // whether or not the work after it succeeded.
    checkpoint(store, &session).await;
    if let (Some(library), Some(directory)) = (library, replaced) {
        library.use_account_directory(directory)?;
    }
    if drained && !dry_run {
        syncstore::record_completed_sync(db, jiff::Timestamp::now()).await?;
    }
    outcome.map(|summary| SyncSummary {
        recovery: backup,
        ..summary
    })
}

/// The drain itself, over a session somebody else is responsible for persisting.
async fn sync_with(
    remote: &RemoteConfig,
    db: &LocalDb,
    session: Session,
    library: Option<&Workspace>,
    page_size: u32,
    dry_run: bool,
    from_start: bool,
) -> Result<SyncSummary, RemoteError> {
    // One endpoint now: the feed is `GET /v1/sync` on the same REST base URL every other call
    // uses, so there is no second connection to dial and no second transport to configure.
    let chains_session = session.clone();
    let consumer = SyncConsumer::with_session(&remote.sync_endpoint, session)?;

    let mut state = syncstore::load_sync_state(db).await?;
    if from_start {
        tracing::info!("sync --force: re-draining the feed from the start of the cursor");
        // Rebuild with a start cursor but the SAME high-water marks: the cursor is only a
        // resume point, whereas the marks are the anti-rewind floor. Dropping them too would
        // let a replayed stale entry overwrite a newer one.
        let high_water: Vec<(Vec<u8>, u64)> = state
            .high_water_marks()
            .map(|(album, seq)| (album.to_vec(), seq))
            .collect();
        let epoch = state.epoch();
        state = SyncState::restore(SyncCursor::start(), high_water).in_epoch(epoch);
    }

    let mut summary = SyncSummary {
        dry_run,
        ..Default::default()
    };
    // A resync a previous run began and did not finish is judged as this run's own would be.
    let mut resyncing = syncstore::is_resyncing(db).await?;
    let chains = HttpBlobSource::new(
        chains_session,
        format!("{}/v1", remote.sync_endpoint.trim_end_matches('/')),
    );
    let fetcher = RangedFetcher::new(ConnectionClass::Unmetered);
    let judge = Judge {
        library,
        chains: &chains,
        fetcher: &fetcher,
    };
    if library.is_some() && !dry_run {
        judge_again(db, &judge, Which::All).await?;
    }
    let mut heads = Heads::load(db).await?;
    let mut albums = std::collections::HashSet::new();
    let mut resynced = false;
    // The latest server clock reading among the landed entries: the only instant the retention
    // sweep judges deadlines at.
    let mut server_clock = None;

    loop {
        // `pull_into` validates the page against the in-memory `SyncState`
        // (anti-rewind) and advances its cursor before returning.
        let page = match consumer.pull_into(&mut state, page_size).await {
            Ok(page) => page,
            // The server rebuilt this library's index and moved it to a new sync epoch (#697):
            // the cursor and the anti-rewind floor go, nothing held goes, and the drain starts
            // over. Once, and only to an epoch above the one held: a second stale answer, or one
            // that does not increase, is a server fault and resets nothing.
            Err(SyncError::StaleCursor { served }) if !resynced => {
                state.begin_resync(served)?;
                tracing::info!(
                    dry_run,
                    served,
                    "the server moved this library to a new sync epoch; resyncing from the start"
                );
                if !dry_run {
                    syncstore::begin_resync(db, served).await?;
                }
                resyncing = true;
                resynced = true;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if page.entries.is_empty() {
            break;
        }
        for entry in &page.entries {
            albums.insert(entry.album_id.clone());
        }
        let landings = judge_page(&judge, &page, resyncing, &mut heads).await;
        for (entry, landing) in page.entries.iter().zip(&landings) {
            if landing.kept {
                summary
                    .held
                    .push(String::from_utf8_lossy(&entry.asset_id).into_owned());
            }
            if dry_run {
                summary.applied += usize::from(landing.applies());
                let unverified = landing.hold.as_ref();
                summary
                    .unverified
                    .extend(unverified.map(|hold| Unverified::new(&entry.asset_id, hold)));
            }
        }
        if !dry_run {
            summary.applied += syncstore::persist_page(db, &page, &landings).await?;
            server_clock = server_clock.max(syncstore::latest_changed_at(&page));
        }
        summary.pages += 1;
    }
    if !dry_run {
        if library.is_some() {
            judge_again(db, &judge, Which::Passed).await?;
        }
        // Only here, at the feed's head: a delete landed on one page may be restored on a later
        // one, and sweeping before that page lands would tombstone a restored asset for good.
        // Judged by the server's clock as the drain saw it, never this device's: a run that
        // landed no entry has no reading, so it leaves the sweep to the next one that does.
        if let Some(at) = server_clock {
            syncstore::record_elapsed_purges(db, at).await?;
        } else {
            tracing::debug!("sync: the drain saw no server clock reading; no window is judged");
        }
    }

    if resyncing && !dry_run {
        syncstore::finish_resync(db).await?;
    }
    if dry_run {
        summary.unverified.sort_by(|a, b| a.asset.cmp(&b.asset));
    } else {
        summary.unverified = syncstore::unverified(db).await?;
    }
    summary.held.sort();
    summary.held.dedup();
    summary.albums = albums.len();
    summary.resynced = resynced;
    tracing::info!(
        applied = summary.applied,
        albums = summary.albums,
        pages = summary.pages,
        dry_run,
        "sync drained the feed"
    );
    Ok(summary)
}

/// Take the album epochs another device of the account opened and escrowed, so the assets it sealed
/// since open here. A sync goes on without them: what waits for a key is held and judged again.
async fn take_newer_epochs(remote: &RemoteConfig, session: Session, library: &mut Workspace) {
    let taken = async {
        let recovery = RecoveryClient::new(session, &remote.sync_endpoint)?;
        let listed = recovery.list_album_keys().await?;
        let escrowed = listed
            .iter()
            .map(|album| (album.album_id, album.blob.clone()))
            .collect();
        let taken = library.take_newer_epochs(&escrowed)?;
        // What another device stored belongs in this one's copy too.
        recovery_kit::keep_albums(library, listed)?;
        Ok::<_, RemoteError>(taken)
    };
    match taken.await {
        Ok(albums) => tracing::debug!(
            albums = albums.len(),
            "sync: the album key escrows were read"
        ),
        Err(error) => {
            tracing::warn!(%error, "sync: the album key escrows could not be read; newer epochs wait");
        }
    }
}

/// Bring `library`'s device directory up to the account's published one, so a record a device
/// enrolled since signed can be verified. A directory that does not list this device, or is not
/// newer, changes nothing, and neither does a server that has none. A `dry_run` judges by the
/// published one without storing it, and gets back the one to restore when it ends.
async fn refresh_directory(
    remote: &RemoteConfig,
    session: Session,
    library: &mut Workspace,
    dry_run: bool,
) -> Result<Option<DeviceDirectory>, RemoteError> {
    let client = DirectoryClient::new(session, &remote.auth_endpoint);
    let published = match client
        .fetch(library.user_id(), &library.user_ik_public())
        .await
    {
        Ok(published) => published,
        Err(DirectoryError::NotPublished) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    // Remembered even when nothing here is taken from it, such as one that no longer lists this
    // device: the server does not go back behind it.
    if dry_run {
        library.check_published_directory(&published)?;
    } else {
        library.note_published_directory(&published)?;
    }
    let own = library.device_id();
    let newer =
        published.core.directory_version > library.device_directory().core.directory_version;
    let lists_this = published
        .device(&own)
        .is_some_and(|device| device.revoked_at.is_none());
    if newer && lists_this {
        if dry_run {
            return Ok(Some(library.use_account_directory(published)?));
        }
        library.extend_account_directory(&published)?;
    }
    Ok(None)
}

/// Judge every held entry again after `library` admitted some.
pub(crate) async fn judge_held_again(
    remote: &RemoteConfig,
    session: Session,
    library: &Workspace,
    db: &LocalDb,
) -> Result<(), RemoteError> {
    let judge = Judge {
        library: Some(library),
        chains: &blob_source(remote, session),
        fetcher: &RangedFetcher::new(ConnectionClass::Unmetered),
    };
    judge_again(db, &judge, Which::All).await
}

/// Judge again what no earlier run verified, now that the library is open.
async fn judge_again(db: &LocalDb, judge: &Judge<'_>, which: Which) -> Result<(), RemoteError> {
    syncstore::judge_held(db, which, async |claim, head| {
        judge.judge(claim, head).await
    })
    .await?;
    Ok(())
}

/// The heads of the store as a drain moves them on, so that each entry is judged from what the
/// entries before it left, on its own page too.
struct Heads {
    /// What is held of each asset, for a resync to be judged by.
    held: HashMap<Vec<u8>, HeldHead>,
    /// The heads that verified.
    verified: HashMap<Vec<u8>, VerifiedHead>,
}

impl Heads {
    async fn load(db: &LocalDb) -> Result<Self, RemoteError> {
        Ok(Self {
            held: syncstore::held_heads(db).await?,
            verified: syncstore::verified_heads(db).await?,
        })
    }

    /// Move on past `entry`, as [`syncstore::persist_page`] stores it.
    fn pass(&mut self, entry: &FeedEntry, landing: &Landing) {
        let asset = &entry.asset_id;
        if !landing.applies() {
            // What was never verified does not stand beside an entry that is held.
            if landing.hold.is_some() && !self.verified.contains_key(asset) {
                self.held.remove(asset);
            }
            return;
        }
        let deleted = entry.kind == ChangeKind::Deleted;
        if let Ok(record) = ProvenanceRecord::decode(&entry.manifest_cbor) {
            let hash = hash_bytes(&entry.manifest_cbor);
            self.held.insert(asset.clone(), HeldHead { hash, deleted });
            self.verified
                .insert(asset.clone(), VerifiedHead::of(&record));
        } else if let Some(held) = self.held.get_mut(asset) {
            held.deleted = deleted;
        }
    }
}

/// How each entry of `page` lands, in the order the feed serves them. An asset may have several, and
/// each is judged by itself: what one waits for says nothing about the next. In a resync one that
/// does not descend from what is held is `kept` out. A purge serves no record, so it is not judged.
async fn judge_page(
    judge: &Judge<'_>,
    page: &SyncPage,
    resyncing: bool,
    heads: &mut Heads,
) -> Vec<Landing> {
    let mut landings = Vec::with_capacity(page.entries.len());
    for entry in &page.entries {
        let mut landing = if resyncing {
            against_the_held(judge, heads.held.get(&entry.asset_id), entry).await
        } else {
            Landing::default()
        };
        if !landing.kept && !syncstore::is_bare_purge(entry) {
            let from = heads.verified.get(&entry.asset_id).copied();
            landing.hold = judge.judge(&Claim::of(entry), from).await.err();
        }
        if let Some(hold) = &landing.hold {
            tracing::warn!(
                asset = %String::from_utf8_lossy(&entry.asset_id),
                sync_seq = entry.sync_seq,
                state = hold.state.as_str(),
                reason = hold.reason,
                detail = %hold.detail,
                "sync: an entry did not verify; it is kept and not listed"
            );
        }
        heads.pass(entry, &landing);
        landings.push(landing);
    }
    landings
}

/// Whether `entry` of a resync stands against `held`, what this device holds for its asset: it is
/// that head or descends from it.
///
/// An entry that is the held head is applied, which changes nothing but its position and whether
/// its original is held. One whose record names the held head applies. Any other is applied only
/// once its chain, walked back through the server's own records, is found to hold the held head.
///
/// One a newer version of Capsule wrote is not kept out: this build cannot say what it descends
/// from. It is judged like any other, which holds it, and what was verified stands beside it.
///
/// One whose chain could not be read is kept out and held too: nothing says whether it descends, so
/// it is judged again, though what is held stands for now.
async fn against_the_held(
    judge: &Judge<'_>,
    held: Option<&HeldHead>,
    entry: &FeedEntry,
) -> Landing {
    let applies = Landing::default();
    let Some(held) = held else {
        return applies;
    };
    if newer_version(&entry.manifest_cbor).is_some()
        || continuity(Some(held), entry) != Continuity::Unproven
    {
        return applies;
    }
    let hold = match descends(judge.fetcher, judge.chains, held, entry).await {
        Ok(true) => return applies,
        Ok(false) => None,
        Err(error) => Some(Hold::unwalked(&error)),
    };
    tracing::warn!(
        asset = %String::from_utf8_lossy(&entry.asset_id),
        held = %held.hash.to_hex(),
        deleted = held.deleted,
        "a resynced entry does not descend from what is held; what is held stands"
    );
    Landing { kept: true, hold }
}

// ─── Push ────────────────────────────────────────────────────────────

/// How a `capsule push` run is configured.
#[derive(Debug, Clone, Copy)]
pub struct PushOptions {
    /// Plan the run and report it without opening a single upload session.
    pub dry_run: bool,
    /// Ignore server truth and re-drive every blob. The server still answers
    /// `duplicate_blob` for what it holds, which resolves as a merge — so this costs
    /// requests, never correctness.
    pub force: bool,
    /// `Full` opens every tier eagerly; `Staged` gates the above-index tiers on the
    /// connection class.
    pub policy: UploadPolicy,
    /// The detected connection class: it sizes the upload chunks, and gates the staged tiers
    /// when there is no `path` plan.
    pub connection: ConnectionClass,
    /// The plan the path snapshot made ([`crate::cache::path_plan`]); when present it gates
    /// the staged tiers on the whole path — power, heat and the background deadline too — not
    /// the class alone.
    pub path: Option<TransferPlan>,
}

impl Default for PushOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            force: false,
            policy: UploadPolicy::Full,
            connection: ConnectionClass::Unmetered,
            path: None,
        }
    }
}

/// Where one asset ended up after a `capsule push` run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetPushStatus {
    /// Dry run: the work was planned and nothing left the device.
    Planned,
    /// The server reported every blob durable and a verified custody receipt for each is
    /// persisted in the library.
    Verified,
    /// The asset did not reach verified custody; `error` says where it stopped.
    Failed,
    /// Skipped: the asset is handed to another device of the account and its delegation is
    /// still inside its deadline ([`PushRun::delegated`]), so that device uploads it. Not a
    /// failure; a re-queued delegation is pushed like any other asset.
    Delegated,
    /// Skipped: the server already holds the asset's create (its feed lists the asset and holds
    /// the original the create pins), and a later record has superseded it, there or here, so
    /// nothing of it is left to upload. Not a failure; the records after the create reach the server in `live_records`.
    Indexed,
}

/// Why an asset failed, in the shape `--json` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssetPushFailure {
    /// A stable name for where the asset stopped: `bundle`, `album`, `upload`, `source_changed`,
    /// `create_refused`, `reseal`, `unknown_blob`, `verify_unavailable`, `not_durable`,
    /// `receipt_missing`, `receipt_rejected`, `receipt_store` or `album_keys_not_escrowed`.
    /// `source_changed` is a file that changed on disk while its original was uploading: its
    /// session was cancelled and nothing more of it was sent.
    pub kind: &'static str,
    /// The server's stable `error.*` code, when it supplied one. For a blob the server refused
    /// at finalization — `error.upload.content_hash_mismatch`, `envelope_rejected`,
    /// `replace_incomplete`, `stale_revival` — it is the code the session's terminal
    /// `failed_processing` state carried (`X-Capsule-Upload-Error`), which the transfer reads
    /// from `HEAD` once the server has finished finalizing. A `source_changed` failure carries
    /// the client's own `error.upload.source_changed`.
    pub code: Option<String>,
    /// The English detail.
    pub message: String,
}

/// What a `capsule push` run did for one asset — one line of the `--json` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssetPushOutcome {
    /// The asset id.
    pub asset_id: String,
    /// Where the asset ended up.
    pub status: AssetPushStatus,
    /// Blobs transferred to their terminal outcome this run: every byte sent and the session
    /// reported `completed` once the server finished finalizing it (planned, on a dry run). A
    /// blob finalization refused is the asset's `error` instead.
    pub uploaded: usize,
    /// Blobs the server already held and merged onto (`duplicate_blob`).
    pub merged: usize,
    /// Blobs skipped before any request because the feed says the server holds them.
    pub already_held: usize,
    /// Blobs a staged policy deferred to a later window.
    pub deferred: usize,
    /// Bytes handed to the upload client this run (planned, on a dry run).
    pub bytes: u64,
    /// Verified custody receipts persisted for the asset this run.
    pub receipts: usize,
    /// Whether the server refused the asset's create because the album's epoch had moved past
    /// it, and the run re-sealed it at the album's current epoch before pushing it again
    /// (issue #822).
    pub resealed: bool,
    /// Why the asset failed, for a [`AssetPushStatus::Failed`] asset only.
    pub error: Option<AssetPushFailure>,
}

impl AssetPushOutcome {
    fn new(asset_id: Uuid, status: AssetPushStatus) -> Self {
        Self {
            asset_id: asset_id.to_string(),
            status,
            uploaded: 0,
            merged: 0,
            already_held: 0,
            deferred: 0,
            bytes: 0,
            receipts: 0,
            resealed: false,
            error: None,
        }
    }
}

/// Why one asset failed inside a run that carries on past it.
#[derive(Debug, Error)]
enum AssetError {
    /// The library could not build the asset's upload bundle.
    #[error(transparent)]
    Bundle(#[from] LifecycleError),
    /// The transfer or the custody check failed.
    #[error(transparent)]
    Push(#[from] PushError),
    /// A verified receipt could not be written to the library.
    #[error("the custody receipt could not be stored in the library: {0}")]
    ReceiptStore(#[from] capsule_library::library::ReceiptStoreError),
    /// The server refused the asset's create and the library could not re-seal it at the
    /// album's current epoch (issue #822). When this device holds no newer epoch than the one
    /// the asset is sealed under, nothing says the epoch was why the server refused it (a
    /// revoked device or withdrawn write access is refused the same way), so that case keeps
    /// the `upload` kind any other refusal has.
    #[error("the server refused this create ({refused}); {error}")]
    Reseal {
        /// The server's refusal.
        refused: UploadError,
        /// Why the re-seal did not happen.
        error: LifecycleError,
    },
    /// The asset's album keys are not covered by the server's escrow, so the asset is held back:
    /// sent, it would be one a recovered device could never open.
    #[error(
        "album {0}'s keys are not escrowed on the server (its escrow disagrees with this \
         library's, or the account's escrows are full); the asset was not sent"
    )]
    KeysNotEscrowed(Uuid),
}

impl AssetError {
    fn failure(&self) -> AssetPushFailure {
        let (kind, code) = match self {
            Self::Bundle(_) => ("bundle", None),
            Self::Push(error) => (error.kind(), error.error_code().map(str::to_owned)),
            Self::ReceiptStore(_) => ("receipt_store", None),
            Self::Reseal { refused, error } => {
                let kind = match error {
                    LifecycleError::ResealRefused {
                        reason: ResealRefusal::NoNewerEpoch { .. },
                        ..
                    } => "upload",
                    _ => "reseal",
                };
                let code = match refused {
                    UploadError::Rejected { code, .. } => code.clone(),
                    _ => None,
                };
                (kind, code)
            }
            Self::KeysNotEscrowed(_) => ("album_keys_not_escrowed", None),
        };
        AssetPushFailure {
            kind,
            code,
            message: self.to_string(),
        }
    }
}

/// The outcome of a `capsule push` run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PushSummary {
    /// Managed assets considered.
    pub assets: usize,
    /// Assets for which at least one blob session was opened.
    pub pushed_assets: usize,
    /// Assets that reached verified custody this run.
    pub verified_assets: usize,
    /// Assets that did not; each is in `outcomes` with its error.
    pub failed_assets: usize,
    /// Assets skipped because another device of the account holds an open hand-off for them
    /// ([`AssetPushStatus::Delegated`]).
    pub delegated_assets: usize,
    /// Assets skipped because the server already holds their create and a later record has
    /// superseded it ([`AssetPushStatus::Indexed`]).
    pub indexed_assets: usize,
    /// Assets skipped because they are in the trash: a deleted asset's upload is redacted, so
    /// nothing of it is planned or sent and it has no entry in `outcomes`.
    pub trashed_assets: usize,
    /// What the run did with each trashed asset's lifecycle records the server does not hold
    /// yet: its `delete`, held until the server indexed the asset's create, is sent once the
    /// feed lists it, whichever device uploaded it (Organization — Deletion State Machine). One
    /// entry per trashed asset with a record to send or still held; none for one the server is
    /// level with, and none on a dry run or under `--force`, which read no server truth. A
    /// purged asset's kept chain is delivered the same way, from the tombstone, once the feed
    /// lists it with a head before the chain's.
    pub held_records: Vec<TrashOutcome>,
    /// What the run did with the records after the create of each live asset it considered:
    /// an upload carries only the create, so a delete, a restore or an edit signed since is sent
    /// as a lifecycle op once the server has indexed the create, read off a feed drained after
    /// this run's uploads (Organization — Deletion State Machine). One entry per live asset
    /// whose chain the server is not level with; none for a lone create, none for an asset
    /// handed to another device, and none on a dry run.
    pub live_records: Vec<TrashOutcome>,
    /// Verified custody receipts persisted to the library this run.
    pub receipts: usize,
    /// Blobs transferred and finalized: the server reported each session `completed`.
    pub uploaded_blobs: usize,
    /// Blobs the server already held and merged onto (`duplicate_blob`).
    pub merged_blobs: usize,
    /// Blobs skipped before any request because the feed says the server holds them.
    pub already_held_blobs: usize,
    /// Blobs a staged policy deferred to a later window.
    pub deferred_blobs: usize,
    /// Bytes handed to the upload client this run.
    pub bytes: u64,
    /// Distinct albums registered with the server this run. Provisioning is
    /// idempotent, so this counts requests made, not rows created.
    pub provisioned_albums: usize,
    /// How many of those registrations actually created a server-side album row. Zero on a
    /// re-run — the album was already bound.
    pub created_albums: usize,
    /// Albums whose key escrow (#741) was stored this run because the server's was missing or
    /// stale — a new album, or one rotated since. Zero on a re-run.
    pub album_keys_escrowed: usize,
    /// Albums that opened a new epoch when the run ended, because the last one was 30 days old. The
    /// next push escrows its keys before it sends anything sealed with them.
    pub rotated_albums: usize,
    /// Albums that were due for a new epoch when the run ended and stay at theirs, each with why.
    /// The next push tries them again. None while the account has another device, since the schedule
    /// then stands still.
    pub waiting_rotations: Vec<RotationWait>,
    /// The waits the server asked for during the run, one entry per reason.
    pub server_waits: Vec<ServerWaits>,
    /// Whether this was a dry run (nothing left the device).
    pub dry_run: bool,
    /// One entry per asset considered, in library order.
    pub outcomes: Vec<AssetPushOutcome>,
}

impl PushSummary {
    /// Whether the run moved nothing — the re-run-against-an-unchanged-library case.
    #[must_use]
    pub fn is_no_op(&self) -> bool {
        self.uploaded_blobs == 0 && self.merged_blobs == 0
    }

    /// The albums of `workspace` the server does not hold all of after this run: an asset did not
    /// reach custody whole, or a record of one waits to be sent.
    fn unsettled_albums(&self, workspace: &Workspace) -> HashSet<Uuid> {
        let assets = self.outcomes.iter().filter(|outcome| {
            outcome.deferred > 0
                || matches!(
                    outcome.status,
                    AssetPushStatus::Failed | AssetPushStatus::Delegated
                )
        });
        let records = self
            .held_records
            .iter()
            .chain(&self.live_records)
            .filter(|outcome| match outcome.status {
                TrashStatus::Applied => false,
                TrashStatus::Failed | TrashStatus::Local => true,
                // The other reason withholds the record for good.
                TrashStatus::Held => outcome
                    .held
                    .as_ref()
                    .is_none_or(|held| held.reason == HoldReason::NotIndexed),
            });
        assets
            .map(|outcome| &outcome.asset_id)
            .chain(records.map(|outcome| &outcome.asset_id))
            .filter_map(|id| Uuid::parse_str(id).ok())
            .filter_map(|id| {
                let kept = || Some(workspace.purged_chain(&id)?.first()?.manifest.core.album_id);
                workspace
                    .asset(&id)
                    .map(|asset| asset.album_id)
                    .or_else(kept)
            })
            .collect()
    }

    /// The assets that did not reach verified custody.
    pub fn failures(&self) -> impl Iterator<Item = &AssetPushOutcome> {
        self.outcomes
            .iter()
            .filter(|outcome| outcome.status == AssetPushStatus::Failed)
    }
}

/// The set of blob content addresses the server durably holds, folded off a **fresh** feed
/// pull — the server truth a push resumes from (there is no push-side state file).
///
/// Deliberately drained through a scratch [`SyncState`] rather than the persisted one: reading
/// what the server holds must not advance (or depend on) the cursor `capsule sync` owns.
#[instrument(skip(session))]
pub async fn held_blobs(
    remote: &RemoteConfig,
    session: Session,
    page_size: u32,
) -> Result<HashSet<String>, RemoteError> {
    let entries = drain_feed(remote, session, page_size).await?;
    Ok(HeldBlobs::from_feed(&entries).everything())
}

/// Send the lifecycle records of each of `assets` the server does not hold yet, now that
/// `chains` says which creates it has indexed ([`deliver_chain`]). An asset the server is level
/// with has no entry; one whose create is still not indexed is reported held. An outcome
/// carries a `retention_until` only for an asset in the trash.
async fn deliver_held_records(
    remote: &RemoteConfig,
    session: &Session,
    workspace: &mut Workspace,
    assets: &[Uuid],
    chains: &held::ServerChains,
) -> Vec<TrashOutcome> {
    let mut outcomes = Vec::new();
    for asset_id in assets {
        let Some(asset) = workspace.asset(asset_id) else {
            continue;
        };
        if chains.is_level(asset_id, asset.chain.records()) {
            tracing::debug!(%asset_id, "push: the server holds this asset's head; nothing to send");
            continue;
        }
        let trashed = workspace.is_trashed(asset_id);
        let delivered = deliver_chain(remote, session, workspace, asset_id, chains).await;
        if matches!(delivered, Delivered::Level) {
            continue;
        }
        // Read once the records are sent: a delete signed again on the way has a new date.
        let until = workspace.asset(asset_id).and_then(trashed_until);
        let outcome = TrashOutcome {
            retention_until: trashed.then(|| until.clone()).flatten(),
            ..trash_outcome(*asset_id, delivered, until)
        };
        tracing::info!(%asset_id, trashed, status = ?outcome.status, "push: an asset's held records");
        outcomes.push(outcome);
    }
    outcomes
}

/// Send the records after the create of each `live` asset, once this run's uploads are done:
/// the feed is drained afresh, so a create this run uploaded is indexed by the time its later
/// records are judged ([`deliver_held_records`]). A feed that cannot be read sends nothing, and
/// each asset fails as `unavailable`, which a re-run clears.
async fn deliver_live_records(
    remote: &RemoteConfig,
    session: &Session,
    workspace: &mut Workspace,
    live: &[Uuid],
) -> Vec<TrashOutcome> {
    if live.is_empty() {
        return Vec::new();
    }
    tracing::info!(
        assets = live.len(),
        "push: delivering the records after each live asset's create"
    );
    match server_chains(remote, session.clone()).await {
        Ok(chains) => deliver_held_records(remote, session, workspace, live, &chains).await,
        Err(message) => live
            .iter()
            .map(|asset_id| {
                failed_trash(
                    *asset_id,
                    TrashFailure {
                        kind: "unavailable",
                        code: None,
                        message: format!(
                            "the server's feed could not be read after the uploads, so whether \
                             it has indexed the asset is unknown; its later records are held in \
                             the library and nothing was sent: {message}"
                        ),
                        permanent: false,
                        retention_until: None,
                    },
                )
            })
            .collect(),
    }
}

/// Send the stretch of each `purged` asset's kept chain the server lacks, from the tombstone
/// ([`deliver_chain`]): the held `delete`, and the shorter-retention re-issue an early purge
/// appended, once another device's upload of the create is indexed. The server then purges by
/// that re-issued window.
///
/// Only an asset the feed lists with a head record, and not the chain's own head, has anything
/// to send. One the feed does not list has no entry: its create may never reach the server, and
/// a purged asset has no upload of its own to wait for, so it is not reported held on every
/// run. One listed by an entry that carries no record (the server purged it too, or an older
/// server) has no entry either: there is no head to chain onto.
async fn deliver_purged_records(
    remote: &RemoteConfig,
    session: &Session,
    workspace: &mut Workspace,
    purged: &[Uuid],
    chains: &held::ServerChains,
) -> Vec<TrashOutcome> {
    let mut outcomes = Vec::new();
    for asset_id in purged {
        let Some(records) = workspace.purged_chain(asset_id) else {
            continue;
        };
        if !matches!(chains.head(asset_id), Some(Some(_))) {
            tracing::debug!(%asset_id, "push: the feed lists no head for this purged asset; nothing to send");
            continue;
        }
        if chains.is_level(asset_id, records) {
            tracing::debug!(%asset_id, "push: the server holds this purged asset's head; nothing to send");
            continue;
        }
        let until = latest_delete_until(records);
        let delivered = deliver_chain(remote, session, workspace, asset_id, chains).await;
        let outcome = TrashOutcome {
            retention_until: until.clone(),
            ..trash_outcome(*asset_id, delivered, until)
        };
        tracing::info!(%asset_id, status = ?outcome.status, "push: a purged asset's held records, sent from its tombstone");
        outcomes.push(outcome);
    }
    outcomes
}

/// Every entry of a **fresh** feed drain, in feed order, through a scratch [`SyncState`]: start
/// cursor, no high-water marks, nothing persisted. Reading the server's truth must neither
/// advance nor depend on the cursor `capsule sync` owns.
async fn drain_feed(
    remote: &RemoteConfig,
    session: Session,
    page_size: u32,
) -> Result<Vec<FeedEntry>, RemoteError> {
    let consumer = SyncConsumer::with_session(&remote.sync_endpoint, session)?;
    let mut state = SyncState::new();
    let mut entries = Vec::new();
    loop {
        let page = consumer.pull_into(&mut state, page_size).await?;
        if page.entries.is_empty() {
            break;
        }
        entries.extend(page.entries);
    }
    Ok(entries)
}

// ─── Re-announce (#781) ──────────────────────────────────────────────────────

/// `capsule sync reannounce`: give the server back the signed manifests `workspace` holds and
/// the server's feed no longer lists.
///
/// The feed is drained fresh, as a push reads it, and every asset it does not list, or lists
/// behind what the library holds, a deletion included, is sent through the SDK's
/// [`reannounce_behind`](capsule_sdk::sync::reannounce::reannounce_behind):
/// manifests only, never bytes. The server restores what it still holds the blobs for and names
/// what it does not, which `capsule push` uploads again. A dry run drains the feed and sends
/// nothing.
///
/// # Errors
///
/// [`RemoteError::NotAuthenticated`] with no stored session; [`RemoteError::Sync`] when the feed
/// cannot be read or a batch is refused whole; [`RemoteError::Lifecycle`] when a held record
/// does not encode.
#[instrument(skip(store, workspace))]
pub async fn reannounce(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &Workspace,
    dry_run: bool,
) -> Result<crate::reannounce::ReannounceSummary, RemoteError> {
    let session = resume_session(remote, store).await?;
    let outcome = reannounce_with(remote, workspace, session.clone(), dry_run).await;
    checkpoint(store, &session).await;
    outcome
}

/// The re-announce itself, over a session somebody else is responsible for persisting.
async fn reannounce_with(
    remote: &RemoteConfig,
    workspace: &Workspace,
    session: Session,
    dry_run: bool,
) -> Result<crate::reannounce::ReannounceSummary, RemoteError> {
    use capsule_sdk::sync::reannounce::{behind, held_manifests, listed_heads, reannounce_behind};

    use crate::reannounce::ReannounceSummary;

    let held = held_manifests(workspace)?;
    let consumer = SyncConsumer::with_session(&remote.sync_endpoint, session)?;
    let listed = listed_heads(&consumer, DEFAULT_SYNC_PAGE_SIZE).await?;
    tracing::info!(
        held = held.len(),
        listed = listed.len(),
        dry_run,
        "re-announce: the library is compared with the feed"
    );
    let summary = if dry_run {
        ReannounceSummary::planned(held.len(), listed.len(), &behind(&held, &listed))
    } else {
        let answers = reannounce_behind(&consumer, &held, &listed).await?;
        ReannounceSummary::answered(held.len(), listed.len(), answers)
    };
    summary.log();
    Ok(summary)
}

// ─── Restore (#673) ──────────────────────────────────────────────────────────

/// `capsule restore`: download the originals in `options.scope` into `options.out` and verify
/// each byte for byte.
///
/// The feed is drained fresh, as a push reads it, and each live asset's head is restored by
/// [`restore::restore_entries`] over the SDK's
/// [`HttpBlobSource`] at `GET /v1/blob/{hash}`: a resumable ranged fetch, the library's
/// `verify_asset` chokepoint, decryption under the library's album keys, a check of the
/// plaintext against the signed sidecar's digest, and an atomic write.
///
/// What fails the whole run is what every asset needs: the session, the feed read, and the
/// output directory. One asset's failure is recorded in its outcome and the run moves on.
///
/// # Errors
///
/// [`RemoteError::NotAuthenticated`] with no stored session; [`RemoteError::Sync`] when the feed
/// cannot be read; [`RemoteError::RestoreOutput`] when the output directory cannot be prepared.
#[instrument(skip(store, workspace), fields(out = %options.out.display()))]
pub async fn restore(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &Workspace,
    options: &RestoreOptions,
) -> Result<RestoreSummary, RemoteError> {
    let session = resume_session(remote, store).await?;
    let outcome = restore_with(remote, workspace, session.clone(), options).await;
    checkpoint(store, &session).await;
    outcome
}

/// Fetch the `wanted` originals and put each in its place in the library
/// ([`crate::integrity::fetch_originals`]).
///
/// # Errors
///
/// As [`restore()`].
#[instrument(skip_all, fields(wanted = wanted.len()))]
pub async fn fetch_originals(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &Workspace,
    options: &RestoreOptions,
    wanted: &std::collections::BTreeSet<Uuid>,
) -> Result<crate::integrity::FetchedOriginals, RemoteError> {
    let session = resume_session(remote, store).await?;
    let outcome = async {
        let entries = drain_feed(remote, session.clone(), DEFAULT_SYNC_PAGE_SIZE).await?;
        crate::integrity::fetch_originals(
            workspace,
            &blob_source(remote, session.clone()),
            entries,
            options,
            wanted,
        )
        .await
        .map_err(RemoteError::RestoreOutput)
    }
    .await;
    checkpoint(store, &session).await;
    outcome
}

/// Run the export `plan`, fetching each of the `missing` originals just before it is written
/// ([`crate::export::FromServer`]). The inner result is the export's own.
///
/// # Errors
///
/// As [`restore()`], before anything is written.
#[instrument(skip_all, fields(missing = missing.len()))]
pub async fn export(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &Workspace,
    plan: &capsule_library::export::Plan,
    missing: &[Uuid],
    options: RestoreOptions,
    on_event: &mut dyn FnMut(capsule_library::export::Event<'_>) -> std::ops::ControlFlow<()>,
) -> Result<
    Result<capsule_library::export::ExportReport, capsule_library::export::RunError>,
    RemoteError,
> {
    let session = resume_session(remote, store).await?;
    let drained = drain_feed(remote, session.clone(), DEFAULT_SYNC_PAGE_SIZE).await;
    let outcome = drained.map(|entries| {
        let source = blob_source(remote, session.clone());
        let mut originals = crate::export::FromServer::new(&source, entries, missing, options);
        tokio::task::block_in_place(|| workspace.export(plan, &mut originals, on_event))
    });
    checkpoint(store, &session).await;
    outcome
}

pub(crate) fn blob_source(remote: &RemoteConfig, session: Session) -> HttpBlobSource {
    // `sync_endpoint` is the bare server origin; the blob route hangs off `/v1`.
    HttpBlobSource::new(
        session,
        format!("{}/v1", remote.sync_endpoint.trim_end_matches('/')),
    )
}

/// The restore itself, over a session somebody else is responsible for persisting.
async fn restore_with(
    remote: &RemoteConfig,
    workspace: &Workspace,
    session: Session,
    options: &RestoreOptions,
) -> Result<RestoreSummary, RemoteError> {
    let entries = drain_feed(remote, session.clone(), DEFAULT_SYNC_PAGE_SIZE).await?;
    tracing::info!(entries = entries.len(), "restore: the feed is drained");
    let source = blob_source(remote, session);
    restore::restore_entries(workspace, &source, entries, options)
        .await
        .map_err(RemoteError::RestoreOutput)
}

/// Push every managed asset of `workspace` to the server.
///
/// The CLI never hand-rolls a network flow: the album is provisioned through
/// `capsule_sdk::push::ensure_album`, the bytes ride `capsule_sdk::upload`'s resumable client,
/// the ordering rides `capsule_sdk::staged`'s scheduler, and the bundle comes from
/// `capsule_core`'s `Workspace::upload_bundle` — this function only stitches them together.
///
/// **Provisioning comes first**. An asset's album id is derived from the
/// account master key, so the server has never heard of it; invariant 6 refuses an upload
/// into an album that does not exist or is not writable by the caller. Each *distinct* album
/// the run touches is registered once, lazily, before its first blob session opens — and
/// because provisioning is idempotent, a second `capsule push` re-registers the same id, gets
/// the same success, and still moves nothing.
///
/// **A transfer is not custody** (issue #670). After an asset's ladder, the run asks the server
/// whether it durably holds every blob the asset relies on and requires a custody receipt per
/// blob that verifies under the server's attestation-key history as this library pinned it
/// (`capsule_sdk::push::verify_custody`); the verified receipts are appended to the asset's
/// `{uuid}.receipts.cbor` log in the library. Only then is the asset `Verified`.
///
/// **The key history is pinned, not trusted per run** (issue #714). The first run against a
/// server pins the history it publishes, keyed by the server's canonical origin; a later run
/// accepts only an extension of it, and a history that drops or replaces a pinned key fails
/// the run with [`RemoteError::AttestationKeyPin`] before anything is sent.
///
/// **Several assets are in flight at once.** The run's bundles go through the server's lane of
/// `capsule_sdk::push::push_lanes`: up to W assets' sessions open at once, each on its own
/// connection, every range reserving against one byte budget, and every outcome still
/// reported per asset in the run's order. The assets are taken in batches, so a library of any
/// size holds only one batch's bundles in memory.
///
/// **One asset's failure is that asset's.** An asset whose bundle, album, transfer, custody
/// check or receipt write fails is recorded as `Failed` with its error, and the run moves on to
/// the next one; the caller reports every failure and exits non-zero. What fails the whole run
/// is what every asset needs: the session, the feed read, and the pinned attestation keys.
///
/// Re-runnable by construction. The outstanding transfer work comes from server truth, so a
/// second run against an unchanged library uploads nothing; it re-confirms custody of every
/// asset, and re-persisting a receipt already in the log is a no-op.
#[instrument(skip(store, workspace), fields(endpoint = %remote.upload_endpoint))]
pub async fn push(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
    options: PushOptions,
) -> Result<PushSummary, RemoteError> {
    push_run(remote, store, workspace, options, PushRun::default()).await
}

/// [`push()`] over the assets `run` names, publishing to `run`'s transfer events and telling its
/// observer which asset the run is on. `capsule push --asset` and the TUI's push screen run
/// through here: a retry of failed assets is this over just those assets, so nothing is
/// re-imported and the assets that already reached custody are not asked about again.
///
/// # Errors
///
/// As [`push()`].
#[instrument(skip(store, workspace, run), fields(endpoint = %remote.upload_endpoint))]
pub async fn push_run(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
    options: PushOptions,
    run: PushRun<'_>,
) -> Result<PushSummary, RemoteError> {
    let session = resume_session(remote, store).await?;
    let outcome = push_with(remote, workspace, session.clone(), options, run).await;
    checkpoint(store, &session).await;
    outcome
}

/// Where a push stands for one asset, told to a [`PushRun`]'s observer as the run moves. The
/// transfer and custody steps themselves (finalize, merge, verify, receipt) are on the run's
/// [`TransferEvents`]; this only frames them by asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetProgress {
    /// The run built the asset's bundle and is about to send it. `blobs` are the content
    /// addresses of every blob the bundle holds, so an observer can tell which asset a
    /// blob-keyed transfer event belongs to. A create re-sealed at the album's current epoch is
    /// started again, with its new blobs.
    Started {
        /// The asset.
        asset_id: Uuid,
        /// Its blobs' content addresses (lowercase hex), in ladder order.
        blobs: Vec<String>,
    },
    /// The asset's outcome, exactly as the run's summary records it.
    Finished(AssetPushOutcome),
}

/// The optional parts of a push: which assets, and who watches it.
#[derive(Default)]
pub struct PushRun<'a> {
    /// The assets to push, in this order; `None` pushes every asset of the library. An id the
    /// library does not hold fails as that asset's `bundle` error, so a mistyped id is reported
    /// rather than skipped.
    pub assets: Option<Vec<Uuid>>,
    /// Where the run's uploads and custody checks publish their transfer events.
    pub events: TransferEvents,
    /// Told when each asset starts and finishes.
    pub observer: Option<&'a mut dyn FnMut(AssetProgress)>,
    /// Assets handed to another device whose delegation is still open and inside its deadline
    /// ([`crate::peer::open_delegations`]): each is reported [`AssetPushStatus::Delegated`] and
    /// nothing of it is sent, so the push does not spend the bandwidth the hand-off saves.
    /// Deduplication would make sending it safe; skipping it is only the cheaper of two correct
    /// runs.
    pub delegated: BTreeSet<Uuid>,
    /// The time the rotation schedule is judged at when the run ends; `None` is now.
    pub rotate_at: Option<jiff::Timestamp>,
    /// Given a line for each wait the server asks for that is worth one. `None` for a caller that
    /// shows the waits itself, off `events`.
    pub tell: Option<fn(&str)>,
}

impl std::fmt::Debug for PushRun<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushRun")
            .field("assets", &self.assets)
            .field("delegated", &self.delegated)
            .field("rotate_at", &self.rotate_at)
            .field("events", &self.events)
            .field("observed", &self.observer.is_some())
            .field("told", &self.tell.is_some())
            .finish()
    }
}

impl PushRun<'_> {
    /// Tell the observer, building what to tell it only when there is one.
    fn tell(&mut self, progress: impl FnOnce() -> AssetProgress) {
        if let Some(observer) = self.observer.as_mut() {
            observer(progress());
        }
    }
}

/// `assets` with repeats dropped, the first occurrence kept.
pub(crate) fn distinct(assets: Vec<Uuid>) -> Vec<Uuid> {
    let mut seen = HashSet::new();
    assets.into_iter().filter(|id| seen.insert(*id)).collect()
}

/// The push itself, over a session somebody else is responsible for persisting.
pub(crate) async fn push_with(
    remote: &RemoteConfig,
    workspace: &mut Workspace,
    session: Session,
    options: PushOptions,
    mut run: PushRun<'_>,
) -> Result<PushSummary, RemoteError> {
    // Only a run over the whole library knows what the server still lacks.
    let whole = run.assets.is_none() && !options.dry_run;
    let rotate_at = run.rotate_at;
    let tell = run.tell;
    if run.events.subscribe().is_none() {
        run.events = TransferEvents::default_channel();
    }
    let events = run.events.clone();
    let pushing = push_in_windows(
        remote,
        workspace,
        session.clone(),
        options,
        run,
        LaneWindows::default(),
    );
    let (pushed, waits) =
        server_wait::watch(&remote.upload_endpoint, &events, tell, Box::pin(pushing)).await;
    let mut summary = pushed?;
    summary.server_waits = waits;
    if whole {
        let now = rotate_at.unwrap_or_else(jiff::Timestamp::now);
        Box::pin(summary.rotate_due_albums(remote, session, workspace, now)).await?;
    }
    Ok(summary)
}

/// The most assets a run holds upload bundles for at once. The run pushes its assets in
/// batches of this many, every batch's bundles through one lane of
/// [`push_lanes`](push::push_lanes): enough to keep the widest sessions window full for most of
/// a batch, while a library of any size holds at most this many bundles' derivatives in memory.
const PUSH_BATCH: usize = 4 * MAX_SESSIONS_WINDOW as usize;

/// [`push_with`], with the server's lane holding up to `windows` sessions and ranges in flight.
async fn push_in_windows(
    remote: &RemoteConfig,
    workspace: &mut Workspace,
    session: Session,
    options: PushOptions,
    mut run: PushRun<'_>,
    windows: LaneWindows,
) -> Result<PushSummary, RemoteError> {
    // A purged asset has nothing to upload, but its kept chain may still hold a `delete` (and an
    // early purge's re-issue) the server never saw: another device may upload its create later,
    // and the stretch is then sent from the tombstone. Every tombstone on a whole-library run;
    // only the named ones on a scoped run.
    let (asset_ids, purged): (Vec<Uuid>, Vec<Uuid>) = match run.assets.take() {
        Some(assets) => distinct(assets)
            .into_iter()
            .partition(|asset_id| workspace.purge_record(asset_id).is_none()),
        None => (
            workspace.asset_ids(),
            workspace.tombstones().into_iter().collect(),
        ),
    };
    let mut summary = PushSummary {
        assets: asset_ids.len(),
        dry_run: options.dry_run,
        ..Default::default()
    };
    // A trashed asset's upload is redacted (Organization — Deletion State Machine): this device
    // sends no further byte of it, so none of its tiers is planned, deferred or opened. Its
    // `delete` reaches the server as a lifecycle op, never as an upload: `capsule trash` sends it
    // when the server has indexed the create, and this run sends one held until it has.
    let (trashed, asset_ids): (Vec<Uuid>, Vec<Uuid>) = asset_ids
        .into_iter()
        .partition(|asset_id| workspace.is_trashed(asset_id));
    summary.trashed_assets = trashed.len();
    for asset_id in &trashed {
        tracing::info!(%asset_id, "push: skipped; the asset is in the trash, so its upload is redacted");
    }
    // The album keys go first (#741): an asset on the server whose album key the server does not
    // also hold, sealed under the master key, is one a recovered device could never open. So a
    // refused escrow fails the run before any byte of any asset is sent — and it runs even with
    // no asset to push, so an album created here is escrowed before another device of the
    // account can be recovered without it.
    // An album whose escrow could not be made to cover this device's epochs (it disagrees with
    // the server's, or the account's escrows are full) holds its assets back: each fails with
    // `album_keys_not_escrowed` rather than landing where no recovery could open it.
    let mut uncovered = HashSet::new();
    if !options.dry_run {
        let recovery = RecoveryClient::new(session.clone(), &remote.sync_endpoint)?;
        let escrows = escrow_album_keys(&recovery, workspace).await?;
        summary.album_keys_escrowed = escrows.stored;
        if escrows.stored > 0
            && let Err(error) = recovery_kit::refresh_albums(&recovery, workspace).await
        {
            tracing::warn!(%error, "push: the copy of the recovery backup is behind; the next push tries again");
        }
        uncovered = escrows.uncovered;
    }
    let nothing_held = trashed.is_empty() && purged.is_empty();
    if asset_ids.is_empty() && (nothing_held || options.dry_run || options.force) {
        tracing::info!("push: the library holds no assets to push");
        return Ok(summary);
    }

    // Server truth first — the whole resume story. `--force` deliberately reads nothing.
    let (held, indexed) = if options.force {
        tracing::info!("push: --force, re-driving every blob regardless of server truth");
        (HeldBlobs::default(), HashMap::new())
    } else {
        let entries = drain_feed(remote, session.clone(), DEFAULT_SYNC_PAGE_SIZE).await?;
        let mut held = HeldBlobs::from_feed(&entries);
        tracing::info!(
            entries = entries.len(),
            blobs = held.everything().len(),
            "push: server truth read off the sync feed"
        );
        let chains = held::ServerChains::from_feed(&entries);
        chains.note_in(workspace, &asset_ids);
        if !options.dry_run {
            summary.held_records =
                deliver_held_records(remote, &session, workspace, &trashed, &chains).await;
            summary.held_records.extend(
                deliver_purged_records(remote, &session, workspace, &purged, &chains).await,
            );
        }
        let indexed = creates_on_server(workspace, &asset_ids, &chains, &held);
        hold_others_creates(workspace, &indexed, &mut held);
        (held, indexed)
    };
    if asset_ids.is_empty() {
        summary.log();
        return Ok(summary);
    }

    let upload = UploadClient::new(UploadTransport::with_session(
        session.clone(),
        &remote.upload_endpoint,
    ))
    .with_connection_class(options.connection)
    .with_events(run.events.clone());
    let albums = AlbumClient::new(AlbumTransport::with_session(
        session.clone(),
        &remote.albums_endpoint,
    ));
    let verify = storage_verify_client(remote, session.clone());
    let scheduler = match &options.path {
        Some(plan) => StagedScheduler::from_plan(plan, options.policy),
        None => StagedScheduler::new(options.policy, options.connection),
    };

    if options.dry_run {
        for asset_id in asset_ids {
            let outcome = if run.delegated.contains(&asset_id) {
                delegated(asset_id)
            } else {
                plan_asset(
                    workspace,
                    &scheduler,
                    &held,
                    &indexed,
                    options.force,
                    asset_id,
                )
            };
            run.tell(|| AssetProgress::Finished(outcome.clone()));
            summary.record(outcome);
        }
        summary.log();
        return Ok(summary);
    }

    // Every receipt is checked under the server's pinned key history, so without it no asset
    // could be confirmed: that is a failure of the run, not of an asset.
    let attestation_keys = pinned_attestation_keys(remote, workspace, &verify).await?;

    // An upload carries only an asset's create, so every live asset whose chain moved past it
    // (a delete and a restore, or an edit) has records to deliver as lifecycle ops once the
    // server indexes the create, whether this run uploads it or another device did. An asset
    // handed to another device is left to its hand-off.
    let later_records: Vec<Uuid> = asset_ids
        .iter()
        .filter(|asset_id| !run.delegated.contains(asset_id))
        .filter(|asset_id| {
            workspace
                .asset(asset_id)
                .is_some_and(|asset| asset.chain.records().len() > 1)
        })
        .copied()
        .collect();

    let mut pusher = AssetPusher {
        workspace,
        server: ServerKey::new(
            server_origin(&remote.upload_endpoint)
                .unwrap_or_else(|_| remote.upload_endpoint.clone()),
        ),
        upload,
        albums,
        verify,
        events: run.events.clone(),
        attestation_keys,
        scheduler,
        held,
        indexed,
        force: options.force,
        windows,
        provisioned: HashSet::new(),
        uncovered,
    };
    for batch in asset_ids.chunks(PUSH_BATCH) {
        pusher.push_batch(batch, &mut summary, &mut run).await;
    }
    summary.live_records =
        deliver_live_records(remote, &session, pusher.workspace, &later_records).await;
    summary.log();
    Ok(summary)
}

/// The storage-verify and receipt client over `session`. `sync_endpoint` is the bare server
/// origin; those routes hang off `/v1`.
pub(crate) fn storage_verify_client(
    remote: &RemoteConfig,
    session: Session,
) -> StorageVerifyClient {
    StorageVerifyClient::new(VerifyTransport::with_session(
        session,
        format!("{}/v1", remote.sync_endpoint.trim_end_matches('/')),
    ))
}

/// Fetch the server's published attestation-key history and check it against the history this
/// library pinned for the server's origin ([`custody::pinned_attestation_keys`]).
pub(crate) async fn pinned_attestation_keys(
    remote: &RemoteConfig,
    workspace: &Workspace,
    verify: &StorageVerifyClient,
) -> Result<Vec<HybridVerifyingKey>, RemoteError> {
    Ok(custody::pinned_attestation_keys(verify, &remote.sync_endpoint, workspace.root()).await?)
}

/// Bring the server's album key escrows level with `workspace` ([`custody::escrow_album_keys`]), once
/// `workspace` has taken from them the epochs another device opened.
async fn escrow_album_keys(
    recovery: &RecoveryClient,
    workspace: &mut Workspace,
) -> Result<AlbumKeyEscrows, RemoteError> {
    custody::escrow_album_keys(recovery, |held| {
        let sealed = held
            .iter()
            .map(|(album_id, escrowed)| (*album_id, escrowed.blob.clone()))
            .collect();
        workspace.take_newer_epochs(&sealed)?;
        SealedEscrows::plan(workspace, held).map_err(RemoteError::from)
    })
    .await
}

/// A dry run's plan for one asset: what would be sent, from server truth, with nothing sent.
fn plan_asset(
    workspace: &Workspace,
    scheduler: &StagedScheduler,
    held: &HeldBlobs,
    indexed: &HashMap<Uuid, bool>,
    force: bool,
    asset_id: Uuid,
) -> AssetPushOutcome {
    let mut outcome = AssetPushOutcome::new(asset_id, AssetPushStatus::Planned);
    match create_bundle(workspace, indexed, asset_id) {
        Ok(None) => outcome.status = AssetPushStatus::Indexed,
        Ok(Some(bundle)) => {
            let planned = push::plan(scheduler, &bundle, held.of(&asset_id), force);
            outcome.uploaded = planned.blobs.len();
            outcome.already_held = planned.already_held;
            outcome.deferred = planned.deferred;
            outcome.bytes = planned.bytes;
            tracing::info!(
                %asset_id,
                planned = planned.blobs.len(),
                "push: dry run — would open these tier sessions"
            );
        }
        Err(error) => {
            tracing::warn!(%asset_id, %error, "push: dry run could not build the bundle");
            outcome.status = AssetPushStatus::Failed;
            outcome.error = Some(AssetError::from(error).failure());
        }
    }
    outcome
}

/// The assets of `asset_ids` whose create the server already holds: its feed lists the asset
/// and holds the original that create pins. Nothing of such a create is left to upload. Each says
/// whether the server's head is a later record.
fn creates_on_server(
    workspace: &Workspace,
    asset_ids: &[Uuid],
    chains: &held::ServerChains,
    held: &HeldBlobs,
) -> HashMap<Uuid, bool> {
    let indexed: HashMap<Uuid, bool> = asset_ids
        .iter()
        .filter_map(|asset_id| {
            let head = chains.head(asset_id)?;
            let create = workspace.asset(asset_id)?.chain.records().first()?;
            let original = create.manifest.core.ciphertext_hash.to_hex();
            held.of(asset_id)
                .contains(&original)
                .then(|| (*asset_id, head != Some(create.record_hash())))
        })
        .collect();
    tracing::debug!(
        assets = asset_ids.len(),
        indexed = indexed.len(),
        "push: assets whose create the server already holds"
    );
    indexed
}

/// Add to `held` the record and the metadata of each create of `indexed` that another device signed,
/// as a sync brought it into this library. The feed names an asset only once both are there, and
/// this device may not send them again: the server refuses a create whose signer is revoked.
fn hold_others_creates(workspace: &Workspace, indexed: &HashMap<Uuid, bool>, held: &mut HeldBlobs) {
    let this_device = workspace.device_id();
    for asset_id in indexed.keys() {
        let create = workspace
            .asset(asset_id)
            .and_then(|asset| asset.chain.records().first());
        if let Some(create) = create
            && create.manifest.core.created_by_device != this_device
        {
            let metadata = create.manifest.core.metadata_blob_hash;
            let there = [Some(create.record_hash()), metadata];
            held.insert(
                *asset_id,
                there.into_iter().flatten().map(|hash| hash.to_hex()),
            );
        }
    }
}

/// `asset_id`'s upload bundle, or `None` when there is nothing of its create to upload: the
/// server already holds it (`indexed`), and its head is a later record, an edit here replaced the
/// metadata blob the create binds, or the original is no longer on this device. Sending the create
/// again under a later head would be refused, and always is when another device signed it.
/// Such an asset is skipped before its bundle is built, whether or not the library kept the
/// create's blob ([`Workspace::create_metadata_blob_path`]): the create's index rung is on the
/// server already, and a library edited before the blob was kept could not rebuild it
/// ([`LifecycleError::CreateMetadataSuperseded`]). The records after the create are delivered
/// as lifecycle ops ([`deliver_live_records`]), so such an asset is never a failure.
///
/// One the server does not hold yet uploads its create with the kept blob; only a library that
/// kept none still fails, because its create has to be uploaded and cannot be.
fn create_bundle(
    workspace: &Workspace,
    indexed: &HashMap<Uuid, bool>,
    asset_id: Uuid,
) -> Result<Option<capsule_library::lifecycle::UploadBundle>, LifecycleError> {
    if indexed.get(&asset_id).is_some_and(|&has_later| {
        has_later
            || create_metadata_superseded(workspace, &asset_id)
            || !workspace.has_original(&asset_id)
    }) {
        tracing::info!(
            %asset_id,
            "push: skipped; the server holds this asset's create, and a later record has \
             superseded it or its original is not on this device, so nothing of it is uploaded"
        );
        return Ok(None);
    }
    workspace.upload_bundle(&asset_id).map(Some)
}

/// Whether an edit replaced the metadata blob `asset_id`'s create binds, so the asset's current
/// blob is no longer the create's. `false` for an unknown asset and for a create that binds none.
fn create_metadata_superseded(workspace: &Workspace, asset_id: &Uuid) -> bool {
    workspace.asset(asset_id).is_some_and(|asset| {
        asset
            .chain
            .records()
            .first()
            .and_then(|create| create.manifest.core.metadata_blob_hash)
            .is_some_and(|bound| asset.metadata_blob.hash() != Some(bound))
    })
}

/// The outcome of an asset skipped because another device holds its open hand-off: nothing of
/// it was read or sent.
fn delegated(asset_id: Uuid) -> AssetPushOutcome {
    tracing::info!(
        %asset_id,
        "push: skipped; handed to another device and still inside its deadline"
    );
    AssetPushOutcome::new(asset_id, AssetPushStatus::Delegated)
}

/// Everything a run shares across its assets.
struct AssetPusher<'a> {
    workspace: &'a mut Workspace,
    /// The upload server's lane key: its canonical origin.
    server: ServerKey,
    upload: UploadClient,
    albums: AlbumClient,
    verify: StorageVerifyClient,
    /// Where the custody check publishes its verdict and receipts.
    events: TransferEvents,
    attestation_keys: Vec<HybridVerifyingKey>,
    scheduler: StagedScheduler,
    held: HeldBlobs,
    /// Assets whose create the server already holds ([`creates_on_server`]).
    indexed: HashMap<Uuid, bool>,
    force: bool,
    /// The lane's own in-flight caps: W bundles' sessions at once, P ranges per session.
    windows: LaneWindows,
    /// Albums registered this run. Provisioning is idempotent server-side, so this only saves
    /// making the same request once per asset; an album whose registration failed is not in
    /// it, so the next asset in that album tries again.
    provisioned: HashSet<Uuid>,
    /// Albums whose keys the server's escrow does not cover (#741); their assets are not sent.
    uncovered: HashSet<Uuid>,
}

/// One asset of a batch, as the batch moves it from its bundle to its outcome.
struct BatchSlot {
    outcome: AssetPushOutcome,
    /// The bundle to send, once built; `None` for an asset that sends nothing (delegated,
    /// indexed, or failed before its transfer).
    bundle: Option<capsule_library::lifecycle::UploadBundle>,
    /// How its transfer ended, once it ran.
    pushed: Option<Result<push::AssetPushReport, PushError>>,
}

impl BatchSlot {
    fn new(outcome: AssetPushOutcome) -> Self {
        Self {
            outcome,
            bundle: None,
            pushed: None,
        }
    }

    /// Fail the asset with `error`, before or at its transfer: nothing more of it is sent.
    fn fail(&mut self, error: &AssetError) {
        self.bundle = None;
        fail(&mut self.outcome, error);
    }
}

/// Record `error` as the asset's failure; the run carries on with the others.
fn fail(outcome: &mut AssetPushOutcome, error: &AssetError) {
    tracing::warn!(asset_id = %outcome.asset_id, %error, "push: asset failed; continuing with the others");
    outcome.status = AssetPushStatus::Failed;
    outcome.error = Some(error.failure());
}

impl AssetPusher<'_> {
    /// Push one batch of assets, confirm each one's custody and persist its receipts, then
    /// record every outcome in the batch's order.
    ///
    /// Three passes. Each asset is prepared in order (its bundle built, its album provisioned),
    /// because that needs the library and provisions an album once. Every prepared bundle is
    /// then transferred through the server's lane ([`push::push_lanes`]), up to W at once; a
    /// create the server refused is re-sealed and the re-sealed bundles go through the lane once
    /// more. Last, each asset's custody is checked and its receipts stored, in order.
    ///
    /// One asset's failure is its own. A transfer that fails partway leaves `uploaded`, `merged`
    /// and `bytes` at zero for the asset even when some of its blobs landed, because the
    /// transfer returns only its error; a re-run derives the remaining work from server truth.
    #[instrument(skip_all, fields(assets = batch.len()))]
    async fn push_batch(
        &mut self,
        batch: &[Uuid],
        summary: &mut PushSummary,
        run: &mut PushRun<'_>,
    ) {
        let mut slots = Vec::with_capacity(batch.len());
        for &asset_id in batch {
            if run.delegated.contains(&asset_id) {
                slots.push(BatchSlot::new(delegated(asset_id)));
                continue;
            }
            let mut slot =
                BatchSlot::new(AssetPushOutcome::new(asset_id, AssetPushStatus::Verified));
            match self
                .prepare(asset_id, &mut slot.outcome, summary, run)
                .await
            {
                Ok(bundle) => slot.bundle = bundle,
                Err(error) => slot.fail(&error),
            }
            slots.push(slot);
        }

        let sent: Vec<usize> = (0..slots.len())
            .filter(|&at| slots[at].bundle.is_some())
            .collect();
        let results = self.transfer(&slots, &sent).await;
        let mut resealed = Vec::new();
        for (at, result) in sent.into_iter().zip(results) {
            match result {
                // Issue #822: the album's epoch moved past the one this create is sealed under,
                // so the server refused it for good. Re-seal it at the album's current epoch and
                // push it once more; a second refusal fails the asset like any other.
                Err(PushError::CreateRefused { source, .. }) => {
                    if self.reseal(&mut slots[at], *source, run) {
                        resealed.push(at);
                    }
                }
                other => slots[at].pushed = Some(other),
            }
        }
        let results = self.transfer(&slots, &resealed).await;
        for (at, result) in resealed.into_iter().zip(results) {
            slots[at].pushed = Some(result);
        }

        for slot in slots {
            let BatchSlot {
                mut outcome,
                bundle,
                pushed,
            } = slot;
            if let (Some(bundle), Some(pushed)) = (bundle, pushed)
                && let Err(error) = self.settle(&bundle, pushed, &mut outcome).await
            {
                fail(&mut outcome, &error);
            }
            run.tell(|| AssetProgress::Finished(outcome.clone()));
            summary.record(outcome);
        }
    }

    /// Build `asset_id`'s bundle and provision its album, so it is ready to send. `None` is an
    /// asset with nothing of its create to upload ([`create_bundle`]).
    #[instrument(skip(self, outcome, summary, run), fields(%asset_id))]
    #[allow(
        clippy::result_large_err,
        reason = "AssetError is consumed by the caller at once"
    )]
    async fn prepare(
        &mut self,
        asset_id: Uuid,
        outcome: &mut AssetPushOutcome,
        summary: &mut PushSummary,
        run: &mut PushRun<'_>,
    ) -> Result<Option<capsule_library::lifecycle::UploadBundle>, AssetError> {
        let Some(bundle) = create_bundle(self.workspace, &self.indexed, asset_id)? else {
            outcome.status = AssetPushStatus::Indexed;
            return Ok(None);
        };
        run.tell(|| started(&bundle));
        if self.uncovered.contains(&bundle.album_id) {
            return Err(AssetError::KeysNotEscrowed(bundle.album_id));
        }

        // Invariant 6 needs the album to exist and be writable before the first session
        // opens; a dry run deliberately reaches nothing, so it never provisions either.
        if !self.provisioned.contains(&bundle.album_id) {
            let album =
                push::ensure_album(&self.albums, bundle.album_id, bundle.album_retention_secs)
                    .await
                    .map_err(PushError::Album)?;
            self.provisioned.insert(bundle.album_id);
            summary.provisioned_albums += 1;
            if album.created {
                summary.created_albums += 1;
            }
        }

        Ok(Some(bundle))
    }

    /// Re-seal the create the server refused (`refused`) at its album's current epoch, and put
    /// the re-sealed bundle in `slot` to be sent again. Returns whether it is to be sent; an
    /// asset that could not be re-sealed fails in `slot`.
    #[instrument(skip_all, fields(asset_id = %slot.outcome.asset_id))]
    fn reseal(
        &mut self,
        slot: &mut BatchSlot,
        refused: UploadError,
        run: &mut PushRun<'_>,
    ) -> bool {
        let Some((asset_id, amk_version)) = slot
            .bundle
            .as_ref()
            .map(|bundle| (bundle.asset_id, bundle.amk_version))
        else {
            slot.fail(&AssetError::Push(PushError::Upload(refused)));
            return false;
        };
        tracing::warn!(
            amk_version,
            "push: the server refused this create; re-sealing it at the album's current epoch"
        );
        let resealed = match self.workspace.reseal_create(&asset_id) {
            Ok(resealed) => resealed,
            Err(error) => {
                slot.fail(&AssetError::Reseal { refused, error });
                return false;
            }
        };
        slot.outcome.resealed = true;
        tracing::info!(
            from_epoch = resealed.from_epoch,
            to_epoch = resealed.to_epoch,
            derivatives = resealed.derivatives,
            "push: create re-sealed; pushing it again"
        );
        match self.workspace.upload_bundle(&asset_id) {
            Ok(bundle) => {
                run.tell(|| started(&bundle));
                slot.bundle = Some(bundle);
                true
            }
            Err(error) => {
                slot.fail(&AssetError::Bundle(error));
                false
            }
        }
    }

    /// Send the bundles of `slots` at `which` through the server's lane, up to W at once, and
    /// return how each transfer ended, in the order of `which`.
    async fn transfer(
        &self,
        slots: &[BatchSlot],
        which: &[usize],
    ) -> Vec<Result<push::AssetPushReport, PushError>> {
        if which.is_empty() {
            return Vec::new();
        }
        let bundles = which
            .iter()
            .filter_map(|&at| slots[at].bundle.as_ref())
            .map(|bundle| push::LaneBundle {
                bundle,
                held: self.held.of(&bundle.asset_id),
            })
            .collect();
        let lanes = [push::LanePush {
            server: self.server.clone(),
            client: &self.upload,
            bundles,
            // The server publishes no live-session cap; its advice narrows W instead.
            session_cap: None,
        }];
        push::push_lanes(
            &self.scheduler,
            &lanes,
            self.force,
            push::PUSH_BYTE_BUDGET,
            self.windows,
        )
        .await
        .into_iter()
        .flatten()
        .collect()
    }

    /// Fold `pushed`, the transfer of `bundle`, into `outcome`, then confirm custody and persist
    /// the receipts.
    #[instrument(skip_all, fields(asset_id = %bundle.asset_id))]
    #[allow(
        clippy::result_large_err,
        reason = "AssetError is consumed by the caller at once"
    )]
    async fn settle(
        &mut self,
        bundle: &capsule_library::lifecycle::UploadBundle,
        pushed: Result<push::AssetPushReport, PushError>,
        outcome: &mut AssetPushOutcome,
    ) -> Result<(), AssetError> {
        let report = pushed?;
        outcome.already_held = report.already_held;
        outcome.deferred = report.deferred;
        outcome.bytes = report.bytes;
        for blob in &report.pushed {
            match blob.outcome {
                TierSessionOutcome::Uploaded { .. } => outcome.uploaded += 1,
                TierSessionOutcome::AlreadyStored { .. } => outcome.merged += 1,
            }
        }

        let custody = push::verify_custody_with_events(
            &self.verify,
            &self.attestation_keys,
            bundle,
            &report,
            jiff::Timestamp::now().as_second(),
            &self.events,
        )
        .await?;

        // The receipt log lives beside the provenance chain, in the same capture-month shard.
        let capture_utc = self
            .workspace
            .asset(&bundle.asset_id)
            .map(|asset| asset.capture_utc);
        custody::keep_receipts(self.workspace.root(), capture_utc, &custody.receipts)?;
        outcome.receipts = custody.receipts.len();
        tracing::info!(
            receipts = outcome.receipts,
            checked_at = %custody.checked_at,
            "push: custody verified and receipts persisted"
        );
        // Every blob of the bundle is held: the original's source guard has done its work.
        // A deferred tier keeps it, since the original is still to be sent under its nonces.
        // Forgetting it is housekeeping, so a refusal costs a log line, never the push.
        if report.deferred == 0
            && let Err(error) = self.workspace.release_upload_guard(&bundle.asset_id)
        {
            tracing::warn!(%error, "push: the original's upload guard could not be released");
        }
        Ok(())
    }
}

/// The [`AssetProgress::Started`] for `bundle`.
fn started(bundle: &capsule_library::lifecycle::UploadBundle) -> AssetProgress {
    AssetProgress::Started {
        asset_id: bundle.asset_id,
        blobs: push::bundle_blobs(bundle)
            .into_iter()
            .map(|(_, hash)| hash)
            .collect(),
    }
}

impl PushSummary {
    /// Fold one asset's outcome into the run's totals.
    fn record(&mut self, outcome: AssetPushOutcome) {
        self.uploaded_blobs += outcome.uploaded;
        self.merged_blobs += outcome.merged;
        self.already_held_blobs += outcome.already_held;
        self.deferred_blobs += outcome.deferred;
        self.bytes += outcome.bytes;
        self.receipts += outcome.receipts;
        if outcome.uploaded + outcome.merged > 0 {
            self.pushed_assets += 1;
        }
        match outcome.status {
            AssetPushStatus::Verified => self.verified_assets += 1,
            AssetPushStatus::Failed => self.failed_assets += 1,
            AssetPushStatus::Delegated => self.delegated_assets += 1,
            AssetPushStatus::Indexed => self.indexed_assets += 1,
            AssetPushStatus::Planned => {}
        }
        self.outcomes.push(outcome);
    }

    /// Log the run's totals, one structured event.
    fn log(&self) {
        tracing::info!(
            assets = self.assets,
            provisioned_albums = self.provisioned_albums,
            created_albums = self.created_albums,
            album_keys_escrowed = self.album_keys_escrowed,
            pushed_assets = self.pushed_assets,
            verified_assets = self.verified_assets,
            failed_assets = self.failed_assets,
            delegated_assets = self.delegated_assets,
            indexed_assets = self.indexed_assets,
            trashed_assets = self.trashed_assets,
            held_records = self.held_records.len(),
            live_records = self.live_records.len(),
            receipts = self.receipts,
            uploaded = self.uploaded_blobs,
            merged = self.merged_blobs,
            already_held = self.already_held_blobs,
            deferred = self.deferred_blobs,
            bytes = self.bytes,
            dry_run = self.dry_run,
            "push complete"
        );
    }
}

/// The custody line after a push: how many assets reached verified custody, and how many
/// receipts the run stored. English inline, as every CLI line is going to be (issue #680).
#[must_use]
pub fn custody_line(summary: &PushSummary) -> String {
    let mut line = format!(
        "Custody verified for {} of {} assets; {} receipts stored in the library.",
        summary.verified_assets, summary.assets, summary.receipts
    );
    if summary.delegated_assets > 0 {
        let _ = write!(
            line,
            " Skipped {} handed to another device; `capsule peer status` follows them.",
            summary.delegated_assets
        );
    }
    if summary.indexed_assets > 0 {
        let _ = write!(
            line,
            " Skipped {} the server already holds; what changed since their upload is sent by \
             itself.",
            summary.indexed_assets
        );
    }
    if summary.trashed_assets > 0 {
        let _ = write!(
            line,
            " Skipped {} in the trash; nothing of a deleted asset is uploaded.",
            summary.trashed_assets
        );
    }
    let count = |outcomes: &[TrashOutcome], status| {
        outcomes
            .iter()
            .filter(|outcome| outcome.status == status)
            .count()
    };
    let (sent, held, failed) = (
        count(&summary.held_records, TrashStatus::Applied),
        count(&summary.held_records, TrashStatus::Held),
        count(&summary.held_records, TrashStatus::Failed),
    );
    if sent > 0 {
        let _ = write!(
            line,
            " Sent the held delete of {sent} deleted assets the server now indexes."
        );
    }
    if held > 0 {
        let _ = write!(
            line,
            " {held} deleted assets keep their delete held in the library."
        );
    }
    if failed > 0 {
        let _ = write!(
            line,
            " {failed} deleted assets' held records were not applied; `--json` says why."
        );
    }
    let (sent, held, failed) = (
        count(&summary.live_records, TrashStatus::Applied),
        count(&summary.live_records, TrashStatus::Held),
        count(&summary.live_records, TrashStatus::Failed),
    );
    if sent > 0 {
        let _ = write!(
            line,
            " Sent the records after the create of {sent} assets the server now indexes."
        );
    }
    if held > 0 {
        let _ = write!(
            line,
            " {held} assets keep the records after their create held in the library."
        );
    }
    if failed > 0 {
        let _ = write!(
            line,
            " {failed} assets' records after their create were not applied; `--json` says why."
        );
    }
    if !summary.waiting_rotations.is_empty() {
        let _ = write!(
            line,
            " {} albums are due for new keys and keep the ones they have for now; `--json` says why.",
            summary.waiting_rotations.len()
        );
    }
    line
}

/// One failed asset, as the line the human output prints for it.
#[must_use]
pub fn failure_line(outcome: &AssetPushOutcome) -> String {
    let detail = outcome
        .error
        .as_ref()
        .map_or("no detail", |error| error.message.as_str());
    format!("asset {} failed: {detail}", outcome.asset_id)
}

/// Why a finished run exits non-zero, or `None` when every asset reached its goal.
#[must_use]
pub fn failed_run_reason(summary: &PushSummary) -> Option<String> {
    (summary.failed_assets > 0).then(|| {
        format!(
            "{} of {} assets did not reach verified custody",
            summary.failed_assets, summary.assets
        )
    })
}

// ─── Lifecycle ops ───────────────────────────────────────────────────────────

/// The `POST /v1/albums/{album}/ops` body for `asset_id`'s chain head when that head is a
/// `delete`, encoded as the JSON the request carries: the signed delete a delegated asset's
/// origin ledger holds until the create's custody exists
/// ([`OriginLedger::hold_delete`](capsule_sdk::peering::OriginLedger::hold_delete)).
///
/// Self-contained, so a held delete is sent later without the library: the manifest's
/// canonical CBOR (the server's new chain head is its hash), the envelope projected from it,
/// and the sealed metadata blob whenever the manifest binds one. `None` for an asset whose head
/// is not a delete, or one the library does not hold.
///
/// # Errors
///
/// [`LifecycleError::Cbor`] when the record does not encode, which is a corrupt library.
pub fn delete_op(
    workspace: &Workspace,
    asset_id: &Uuid,
) -> Result<Option<Vec<u8>>, LifecycleError> {
    let Some(asset) = workspace.asset(asset_id) else {
        return Ok(None);
    };
    let Some(head) = asset.chain.records().last() else {
        return Ok(None);
    };
    if head.manifest.core.action != capsule_core::crypto::provenance::Action::Delete {
        return Ok(None);
    }
    encode_op(workspace, asset_id, head).map(Some)
}

/// The `POST /v1/albums/{album}/ops` bodies that carry `asset_id`'s chain from the record whose
/// hash is `after` up to the library's head, in chain order, when that stretch holds a
/// `delete`: what a delegated asset's origin ledger holds until the create's custody exists.
///
/// The server's chain head once the delegate uploads is the record the hand-off sealed
/// (`after`), and invariant 17 refuses an op that does not chain onto it. So a delete made
/// after an edit, or after a restore of an earlier delete, is sent with every record between
/// the sealed head and it, each chaining onto the one before, rather than alone. With `after`
/// unknown or not in the chain, only a head `delete` is returned (as [`delete_op`]).
///
/// Each op is [`delete_op`]'s shape. A record that binds a metadata blob carries the library's
/// blob only when it is the one the record commits to: the library keeps the latest blob, so an
/// edit superseded by a later edit goes without it, and the server refuses that op for good.
///
/// # Errors
///
/// [`LifecycleError::Cbor`] when a record does not encode, which is a corrupt library.
pub fn lifecycle_ops_after(
    workspace: &Workspace,
    asset_id: &Uuid,
    after: Option<capsule_core::crypto::hash::Hash32>,
) -> Result<Vec<Vec<u8>>, LifecycleError> {
    use capsule_core::crypto::provenance::Action;
    // A purged asset's stretch is read from the chain its purge kept, the tombstone.
    let Some(chain) = held::local_chain(workspace, asset_id) else {
        return Ok(Vec::new());
    };
    let tail = held::after_head(chain.records, after);
    if !tail
        .iter()
        .any(|r| r.manifest.core.action == Action::Delete)
    {
        return Ok(Vec::new());
    }
    tracing::debug!(%asset_id, records = tail.len(), "lifecycle ops: the stretch after the sealed head");
    tail.iter()
        .map(|record| encode_op(workspace, asset_id, record))
        .collect()
}

/// One provenance record of `asset_id` as the JSON body of a lifecycle op. A record that binds a
/// metadata blob carries the one `workspace` has for the asset only when it is the one the record
/// commits to; a purge removed it.
///
/// # Errors
///
/// [`LifecycleError::MetadataChanged`] when that blob cannot be read as it was. The record is not
/// made without it then, because a server refuses such an op for good.
fn encode_op(
    workspace: &Workspace,
    asset_id: &Uuid,
    record: &capsule_core::crypto::provenance::ProvenanceRecord,
) -> Result<Vec<u8>, LifecycleError> {
    use base64::Engine as _;
    let core = &record.manifest.core;
    let manifest = capsule_core::cbor::to_canonical_vec(record)
        .map_err(|e| LifecycleError::Cbor(format!("encoding the provenance record: {e}")))?;
    let base64 = base64::engine::general_purpose::STANDARD;
    let blob = if let Some(hash) = core.metadata_blob_hash {
        let asset = workspace.asset(asset_id);
        let held = asset.is_some_and(|asset| asset.metadata_blob.hash() == Some(hash));
        if !held {
            tracing::warn!(
                %asset_id,
                action = ?core.action,
                purged = asset.is_none(),
                "lifecycle op: the library no longer holds the metadata blob this record binds; sent without it"
            );
        }
        let blob = held
            .then(|| workspace.sealed_metadata(asset_id))
            .transpose()?;
        blob.map(|blob| base64.encode(blob))
    } else {
        None
    };
    let request = capsule_sdk::rest::types::OpRequest {
        manifest_envelope: capsule_sdk::albums::op_envelope(core),
        manifest_cbor: base64.encode(&manifest),
        metadata_blob: blob.map_or(
            capsule_sdk::rest::Nullable::Absent,
            capsule_sdk::rest::Nullable::Value,
        ),
    };
    serde_json::to_vec(&request)
        .map_err(|e| LifecycleError::Cbor(format!("encoding the lifecycle op: {e}")))
}

/// The hash of the provenance record a lifecycle op ([`lifecycle_ops_after`]'s shape) carries,
/// or `None` for bytes that are not such an op.
///
/// This is the op's identity: the same record encodes to different bytes once a later edit
/// supersedes the metadata blob it binds (the blob is then left out), so held ops are told
/// apart by it rather than by their bytes.
#[must_use]
pub fn op_record_hash(op: &[u8]) -> Option<capsule_core::crypto::hash::Hash32> {
    use base64::Engine as _;
    let request: capsule_sdk::rest::types::OpRequest = serde_json::from_slice(op).ok()?;
    let manifest = base64::engine::general_purpose::STANDARD
        .decode(request.manifest_cbor)
        .ok()?;
    let record: capsule_core::crypto::provenance::ProvenanceRecord =
        capsule_core::cbor::from_slice(&manifest).ok()?;
    Some(record.record_hash())
}

/// What the server did with one lifecycle op.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OpApplied {
    /// The action it applied.
    pub action: String,
    /// The feed position it occupies.
    pub sync_seq: u64,
    /// Whether the server had applied it already (a replay is not an error).
    pub replayed: bool,
}

/// Why a lifecycle op was not applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OpFailure {
    /// A stable name for why: one of [`LifecycleOpError::kind`]'s (`retention_elapsed`,
    /// `stale_revival`, `refused`, `forbidden`, `unauthenticated`, `upgrade_required`,
    /// `unavailable`, `malformed`), or `not_an_op` for held bytes that do not parse as one.
    pub kind: &'static str,
    /// The server's stable `error.*` code, when it gave one.
    pub code: Option<String>,
    /// The English detail.
    pub message: String,
    /// Whether sending the same bytes again can only be refused again: the server judged the op
    /// itself (`400`, `409`, `413`, `415`, `422` — a stale chain, a regressed epoch, a closed
    /// retention window, a malformed op), or the held bytes are not an op. An unreachable server,
    /// a session it did not accept, an upgrade it asked for and a server fault are not.
    pub permanent: bool,
}

/// Send one lifecycle op [`delete_op`] encoded, under `session`.
///
/// # Errors
///
/// [`OpFailure`] when the bytes are not a lifecycle op, or the server refused or could not be
/// reached.
#[instrument(skip_all)]
pub(crate) async fn send_op(
    remote: &RemoteConfig,
    session: Session,
    op: &[u8],
) -> Result<OpApplied, OpFailure> {
    let not_an_op = |message: String| OpFailure {
        kind: "not_an_op",
        code: None,
        message,
        permanent: true,
    };
    let request: capsule_sdk::rest::types::OpRequest = serde_json::from_slice(op)
        .map_err(|error| not_an_op(format!("the held op does not parse: {error}")))?;
    // Checked here as well as in the SDK so that bytes no resend can fix stay permanent.
    if !request.manifest_envelope.album_id.is_value() {
        return Err(not_an_op("the held op names no album".to_owned()));
    }
    let client = AlbumClient::new(AlbumTransport::with_session(
        session,
        remote.albums_endpoint.clone(),
    ));
    let applied = client
        .apply_op(&request)
        .await
        .map_err(|error| op_failure(&error))?;
    Ok(OpApplied {
        action: applied.action,
        sync_seq: applied.sync_seq,
        replayed: applied.replayed,
    })
}

/// A refused or undelivered lifecycle op, as the CLI reports it.
fn op_failure(error: &LifecycleOpError) -> OpFailure {
    OpFailure {
        kind: error.kind(),
        code: error.error_code().map(str::to_owned),
        message: error.to_string(),
        permanent: error.is_permanent(),
    }
}

// ─── Trash (`capsule trash delete|restore`) ─────────────────────────────────

/// Which way a `capsule trash` run moves its assets. Serialized as the lifecycle action the
/// run signs and sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrashAction {
    /// Move each asset to the trash: a signed `delete` carrying its retention floor.
    Delete,
    /// Bring each asset back out of the trash: a signed `trash-restore`.
    TrashRestore,
}

impl TrashAction {
    /// The provenance action this run's records carry.
    fn action(self) -> capsule_core::crypto::provenance::Action {
        match self {
            Self::Delete => capsule_core::crypto::provenance::Action::Delete,
            Self::TrashRestore => capsule_core::crypto::provenance::Action::TrashRestore,
        }
    }
}

/// One `capsule trash` run's inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashRequest {
    /// Which lifecycle op every asset gets.
    pub action: TrashAction,
    /// The assets, in the order given; repeats are dropped.
    pub assets: Vec<Uuid>,
    /// The retention window, in days, a fresh delete signs, or `None` for the album's. Unused by a restore, and by an
    /// asset whose latest record already is a delete: that record is resent with its own
    /// window, which the outcome's `retention_until` reports.
    pub retain_days: Option<i64>,
}

/// Where one asset ended up after a `capsule trash` run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrashStatus {
    /// The server applied the op (or had applied it already: see `replayed`), or already held the
    /// asset as the op leaves it, and nothing was sent.
    Applied,
    /// The record is signed in the library and held there, not sent; `held` says why. Not a
    /// failure: a later `capsule trash` or `capsule push` sends it once it may be sent.
    Held,
    /// The record is signed in the library and no server was asked, because no account is signed in
    /// here. Not a failure: a library with an account sends it with a later `capsule trash` or
    /// `capsule push`, and one without has nobody to send it to.
    Local,
    /// The op was not applied; `error` says why.
    Failed,
}

/// Why one asset's records were held rather than sent, in the shape `--json` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrashHold {
    /// `not_indexed` (the server has not indexed the asset's create, so it may see no lifecycle
    /// record of it yet) or `restore_too_late` (the restore undoes a delete the server has not
    /// seen and which asks for no window; withheld for good, the server keeps the asset live).
    pub reason: HoldReason,
    /// For `restore_too_late`, the signed window (RFC 3339) of the delete the restore undoes.
    pub retention_until: Option<String>,
}

/// Why one asset's op was not applied, in the shape `--json` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrashFailure {
    /// A stable name for why. The server's: `retention_elapsed`, `stale_revival`, `refused`,
    /// `forbidden`, `unauthenticated`, `upgrade_required`, `unavailable`, `malformed`
    /// ([`LifecycleOpError::kind`]). The library's: `not_found` (the library holds no such
    /// asset), `not_in_trash` (a restore of an asset that is not in the trash), `library` (the
    /// record could not be signed or written).
    pub kind: &'static str,
    /// The stable `error.*` code, when there is one: the server's, or
    /// `error.upload.retention_elapsed` when the library already knew the window had closed.
    pub code: Option<String>,
    /// The English detail.
    pub message: String,
    /// Whether running the same command again can only fail the same way. A permanent failure
    /// is not retried; a `retention_elapsed` one is final for the asset, which stays in the
    /// trash on the server until the purge removes it.
    pub permanent: bool,
    /// On a `retention_elapsed` failure, the `retention_until` the delete it would undo signs
    /// (RFC 3339). The server counts the window from its receipt of that delete, so its own
    /// deadline may be later.
    pub retention_until: Option<String>,
}

/// What a `capsule trash` run did for one asset — one line of the `--json` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrashOutcome {
    /// The asset id.
    pub asset_id: String,
    /// Where the asset ended up.
    pub status: TrashStatus,
    /// The feed position the applied op occupies, or `None` when nothing had to be sent.
    pub sync_seq: Option<u64>,
    /// Whether the server had applied this op already (a resend after a lost answer), or needed
    /// none.
    pub replayed: bool,
    /// Why the op was not applied, for a [`TrashStatus::Failed`] asset only.
    pub error: Option<TrashFailure>,
    /// For a delete, the signed retention floor (RFC 3339) of the delete record that was sent.
    /// An asset whose latest record already is a delete (a rerun, or a delete `capsule cull
    /// --sweep` signed) has that record resent with the window it was signed with, so this can
    /// differ from what `--retain-days` asked for. `None` for a restore.
    pub retention_until: Option<String>,
    /// For a delete the library signed, what aborting the asset's open upload sessions did.
    /// `None` for a restore, and for an asset whose delete was not signed.
    pub redaction: Option<TrashRedaction>,
    /// Why the records were held, for a [`TrashStatus::Held`] asset only.
    pub held: Option<TrashHold>,
}

/// What a delete did to its asset's in-flight upload — the redaction the deletion state
/// machine requires before the `delete` op is sent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TrashRedaction {
    /// Open upload sessions of the asset the server cancelled.
    pub cancelled: usize,
    /// Sessions whose finalization was already running, so the server would not cancel them
    /// (`409`). Their blob lands, and the `delete` sent after supersedes the create.
    pub finalizing: usize,
    /// Why the sessions could not be listed or cancelled, when they could not. The delete is
    /// still sent: this device uploads nothing more of a trashed asset either way, and a
    /// session nobody drives is evicted by the server.
    pub error: Option<String>,
}

/// The outcome of a `capsule trash` run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrashSummary {
    /// The lifecycle op every asset was sent.
    pub action: TrashAction,
    /// Assets whose op the server applied.
    pub applied: usize,
    /// Assets whose record is signed and held in the library, not sent; each is in `outcomes`
    /// with why.
    pub held: usize,
    /// Assets whose record is signed in the library alone, because no account is signed in here.
    pub local: usize,
    /// Assets whose op was not applied; each is in `outcomes` with its error.
    pub failed: usize,
    /// One entry per asset, in the order given.
    pub outcomes: Vec<TrashOutcome>,
    /// The files that did not go where their photo went, to the trash or back.
    pub left_behind: Vec<LeftFile>,
}

impl TrashSummary {
    /// The summary of a run that has done nothing yet.
    fn new(action: TrashAction) -> Self {
        Self {
            action,
            applied: 0,
            held: 0,
            local: 0,
            failed: 0,
            outcomes: Vec::new(),
            left_behind: Vec::new(),
        }
    }

    /// Count `outcome` and add it.
    fn push(&mut self, outcome: TrashOutcome) {
        match outcome.status {
            TrashStatus::Applied => self.applied += 1,
            TrashStatus::Held => self.held += 1,
            TrashStatus::Local => self.local += 1,
            TrashStatus::Failed => self.failed += 1,
        }
        self.outcomes.push(outcome);
    }

    /// The assets whose op was not applied.
    pub fn failures(&self) -> impl Iterator<Item = &TrashOutcome> {
        self.outcomes
            .iter()
            .filter(|outcome| outcome.status == TrashStatus::Failed)
    }
}

/// Move `request.assets` to the trash, or restore them from it, in the library and on the
/// server: sign the lifecycle record locally, then send it to `POST /v1/albums/{album}/ops`.
///
/// An asset whose chain head already is the record this run would sign (a run whose send did
/// not land) has nothing new signed, and neither has one whose restore only metadata records follow. No op is retried within the run, and a
/// [`permanent`](TrashFailure::permanent) failure is one a re-run only repeats.
///
/// **A record goes only to a server that has indexed the asset's create** (Organization —
/// Deletion State Machine). The run drains the feed once, fresh: an asset it does not list is
/// [`Held`](TrashStatus::Held) (`not_indexed`), its record kept in the library and sent by a
/// later `capsule trash` or `capsule push` that finds the create indexed, whichever device
/// uploaded it. A listed asset is sent every record after the head the server holds, in chain
/// order, so a delete held earlier reaches the server before the restore that undoes it, and its
/// window starts then; where the server already holds the head, the head is resent and answered as a
/// replay. A restore that undoes a held delete which asks for no window is withheld for good
/// (`restore_too_late`).
///
/// **A delete redacts the asset's in-flight upload first** ([`push::redact_asset`]): every open
/// upload session the server lists for it is cancelled before the `delete` op is sent, and a
/// session whose finalization was already running is left to land, so the `delete` supersedes
/// the create it completes. `capsule push` then skips the trashed asset, so no pending tier of
/// it is ever opened; a restore returns it to Live and so to the next push.
///
/// A restore of an asset whose window has closed on the server, by the deadline the feed gave, is
/// refused before anything is signed (`retention_elapsed`), so the library never holds a restore it knows the
/// server will refuse. The server's clock is the one that decides, so a restore this device
/// still thought was in time can be refused the same way; the library then keeps its signed
/// restore (nothing is lost, and the original stays in the library), while the server keeps the
/// asset in the trash.
///
/// **With no stored session it asks no server**: the records are signed in the library, each asset is
/// [`Local`](TrashStatus::Local), and a restore is judged by the window its delete signs.
///
/// # Errors
///
/// When the stored session cannot be read or resumed. Every per-asset failure is an outcome in the
/// summary, not an error.
#[instrument(skip(store, workspace), fields(action = ?request.action, assets = request.assets.len()))]
pub async fn trash(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
    request: &TrashRequest,
) -> Result<TrashSummary, RemoteError> {
    let session = match resume_session(remote, store).await {
        Err(RemoteError::NotAuthenticated) => return Ok(trash_in_library(workspace, request)),
        session => session?,
    };
    let summary = trash_with(remote, workspace, session.clone(), request).await;
    checkpoint(store, &session).await;
    Ok(summary)
}

/// The trash run of a library no account is signed in for: the records are signed, and stay here.
fn trash_in_library(workspace: &mut Workspace, request: &TrashRequest) -> TrashSummary {
    let mut summary = TrashSummary::new(request.action);
    for asset_id in distinct(request.assets.clone()) {
        let now = jiff::Timestamp::now();
        summary.push(
            match prepare_trash_op(workspace, &asset_id, request, None, now) {
                Err(failure) => failed_trash(asset_id, failure),
                Ok(prepared) => TrashOutcome {
                    asset_id: asset_id.to_string(),
                    status: TrashStatus::Local,
                    sync_seq: None,
                    replayed: false,
                    error: None,
                    retention_until: prepared
                        .retention_until
                        .filter(|_| request.action == TrashAction::Delete),
                    redaction: None,
                    held: None,
                },
            },
        );
    }
    summary.left_behind = left_behind::of(workspace, &request.assets);
    tracing::info!(
        local = summary.local,
        failed = summary.failed,
        "trash: run finished in the library alone; no account is signed in"
    );
    summary
}

/// The trash run itself, over a session somebody else is responsible for persisting.
async fn trash_with(
    remote: &RemoteConfig,
    workspace: &mut Workspace,
    session: Session,
    request: &TrashRequest,
) -> TrashSummary {
    let mut summary = TrashSummary::new(request.action);
    let assets = distinct(request.assets.clone());
    if assets.is_empty() {
        return summary;
    }
    let upload = UploadClient::new(UploadTransport::with_session(
        session.clone(),
        &remote.upload_endpoint,
    ));
    // Which assets the server has indexed, and the head it holds for each: read once, fresh, so
    // a record goes only to a server that has the create it continues.
    let chains = server_chains(remote, session.clone()).await;
    for asset_id in assets {
        let now = jiff::Timestamp::now();
        let outcome = match prepare_trash_op(
            workspace,
            &asset_id,
            request,
            chains.as_ref().ok(),
            now,
        ) {
            Err(failure) => failed_trash(asset_id, failure),
            Ok(prepared) => {
                // Redaction first: no further byte of a deleted asset leaves this device, and a
                // session already finalizing lands before the delete that supersedes it.
                let redaction = if request.action == TrashAction::Delete {
                    Some(redact_upload(&upload, asset_id).await)
                } else {
                    None
                };
                let delivered = match &chains {
                    Ok(_) if prepared.is_level => Delivered::Level,
                    Ok(chains) => {
                        deliver_chain(remote, &session, workspace, &asset_id, chains).await
                    }
                    Err(message) => Delivered::Failed(OpFailure {
                        kind: "unavailable",
                        code: None,
                        message: format!(
                            "the server's feed could not be read, so whether it has indexed the \
                             asset is unknown; the record is held in the library and nothing was \
                             sent: {message}"
                        ),
                        permanent: false,
                    }),
                };
                // The window a delete actually carries: the sent record's, which a resend keeps
                // whatever `--retain-days` says, and which one signed again on the way dates anew.
                let until = workspace
                    .asset(&asset_id)
                    .map_or(prepared.retention_until, trashed_until);
                TrashOutcome {
                    retention_until: until
                        .clone()
                        .filter(|_| request.action == TrashAction::Delete),
                    redaction,
                    ..trash_outcome(asset_id, delivered, until)
                }
            }
        };
        summary.push(outcome);
    }
    summary.left_behind = left_behind::of(workspace, &request.assets);
    tracing::info!(
        applied = summary.applied,
        held = summary.held,
        failed = summary.failed,
        "trash: run finished"
    );
    summary
}

fn failed_trash(asset_id: Uuid, failure: TrashFailure) -> TrashOutcome {
    TrashOutcome {
        asset_id: asset_id.to_string(),
        status: TrashStatus::Failed,
        sync_seq: None,
        replayed: false,
        error: Some(failure),
        retention_until: None,
        redaction: None,
        held: None,
    }
}

/// One asset's outcome from what delivering its chain did. `trashed_until` is the signed
/// window of the delete the asset is in the trash under, which a `retention_elapsed` refusal
/// reports.
fn trash_outcome(
    asset_id: Uuid,
    delivered: Delivered,
    trashed_until: Option<String>,
) -> TrashOutcome {
    match delivered {
        Delivered::Applied(applied) => TrashOutcome {
            asset_id: asset_id.to_string(),
            status: TrashStatus::Applied,
            sync_seq: Some(applied.sync_seq),
            replayed: applied.replayed,
            error: None,
            retention_until: None,
            redaction: None,
            held: None,
        },
        Delivered::Level => TrashOutcome {
            asset_id: asset_id.to_string(),
            status: TrashStatus::Applied,
            sync_seq: None,
            replayed: true,
            error: None,
            retention_until: None,
            redaction: None,
            held: None,
        },
        Delivered::Held(hold) => TrashOutcome {
            asset_id: asset_id.to_string(),
            status: TrashStatus::Held,
            sync_seq: None,
            replayed: false,
            error: None,
            retention_until: None,
            redaction: None,
            held: Some(hold),
        },
        Delivered::Failed(failure) => {
            let retention_until = (failure.kind == "retention_elapsed")
                .then_some(trashed_until)
                .flatten();
            failed_trash(
                asset_id,
                TrashFailure {
                    kind: failure.kind,
                    code: failure.code,
                    message: failure.message,
                    permanent: failure.permanent,
                    retention_until,
                },
            )
        }
    }
}

/// The server's chain heads off a fresh feed drain, or why the feed could not be read.
pub(crate) async fn server_chains(
    remote: &RemoteConfig,
    session: Session,
) -> Result<held::ServerChains, String> {
    match drain_feed(remote, session, DEFAULT_SYNC_PAGE_SIZE).await {
        Ok(entries) => Ok(held::ServerChains::from_feed(&entries)),
        Err(error) => {
            tracing::warn!(%error, "held records: the feed could not be read; nothing is sent");
            Err(error.to_string())
        }
    }
}

/// What delivering one asset's chain did.
#[derive(Debug)]
pub(crate) enum Delivered {
    /// Every record sent was applied; the last one's answer.
    Applied(OpApplied),
    /// Nothing was left to send: once the records of a closed epoch were signed again, the server
    /// already held the head. A delete and the restore that undid it come to that.
    Level,
    /// Nothing was sent.
    Held(TrashHold),
    /// A record was not applied; those after it were not sent.
    Failed(OpFailure),
}

/// Send what of `asset_id`'s chain may go to the server now ([`held::plan`]): nothing while the
/// server has not indexed the asset's create, otherwise every record after the head it holds,
/// in chain order, each once the one before it was applied. The chain is the library's
/// ([`held::local_chain`]): a purged asset's is the one its purge kept, so the held `delete` and
/// the re-issue an early purge appended are sent from the tombstone. A library holding neither
/// is a failure that is not [`permanent`](OpFailure::permanent): nothing shows the records
/// cannot be delivered by a later run.
///
/// Records this device signed under an epoch that closed before they were sent are signed again
/// first ([`Workspace::sign_unsent_again`]): the server takes nothing below an album's newest epoch.
#[instrument(skip(remote, session, workspace, chains))]
pub(crate) async fn deliver_chain(
    remote: &RemoteConfig,
    session: &Session,
    workspace: &mut Workspace,
    asset_id: &Uuid,
    chains: &held::ServerChains,
) -> Delivered {
    let library_failure = |message: String, permanent| {
        Delivered::Failed(OpFailure {
            kind: "library",
            code: None,
            message,
            permanent,
        })
    };
    let level = |workspace: &Workspace| {
        held::local_chain(workspace, asset_id)
            .is_some_and(|chain| chains.is_level(asset_id, chain.records))
    };
    let was_level = level(workspace);
    if let Some(Some(head)) = chains.head(asset_id)
        && let Err(error) = workspace.sign_unsent_again(asset_id, head)
    {
        tracing::warn!(%asset_id, %error, "held records: records of a closed epoch could not be signed again; nothing sent");
        return library_failure(error.to_string(), false);
    }
    let workspace: &Workspace = workspace;
    // A chain that was level before is sent its head again, for the answer that was lost. One that
    // only became level holds nothing new, and its head may be a create, which is no op.
    if !was_level && level(workspace) {
        tracing::info!(%asset_id, "held records: nothing is left to send of the records of a closed epoch");
        return Delivered::Level;
    }
    // A purged asset's chain is the one its purge kept, so its held records outlive the purge.
    // A library that holds neither the asset nor its tombstone (one this build could not read,
    // say) has nothing to send now, but the records it owes the server are not shown to be
    // undeliverable: the failure is not permanent, so a caller that keeps work for a later run
    // keeps it rather than dropping a delete the server never received.
    let Some(chain) = held::local_chain(workspace, asset_id) else {
        tracing::warn!(%asset_id, "held records: the library holds neither the asset nor its tombstone; nothing sent");
        return library_failure(format!("the library holds no asset {asset_id}"), false);
    };
    let records = chain.records;
    let stretch = match held::plan(records, chains.head(asset_id)) {
        held::Delivery::Held {
            reason,
            retention_until,
        } => {
            tracing::info!(%asset_id, ?reason, retention_until = ?retention_until, "held records: nothing sent");
            return Delivered::Held(TrashHold {
                reason,
                retention_until,
            });
        }
        held::Delivery::Send(stretch) => stretch,
    };
    let mut last = None;
    for record in stretch {
        let op = match encode_op(workspace, asset_id, record) {
            Ok(op) => op,
            // Such as a read of the disk that failed. The server never saw the record, so whoever keeps
            // it for a later run has to go on keeping it.
            Err(error) => {
                tracing::warn!(%asset_id, %error, "held records: a record could not be made into an op; it and those after it are not sent");
                return library_failure(error.to_string(), false);
            }
        };
        match send_op(remote, session.clone(), &op).await {
            Ok(applied) => {
                tracing::info!(%asset_id, action = %applied.action, sync_seq = applied.sync_seq, replayed = applied.replayed, "held records: op applied");
                last = Some(applied);
            }
            Err(failure) => {
                tracing::warn!(%asset_id, kind = failure.kind, code = ?failure.code, permanent = failure.permanent, error = %failure.message, "held records: op not applied; the rest of the stretch is not sent");
                return Delivered::Failed(failure);
            }
        }
    }
    last.map_or_else(
        || library_failure(format!("asset {asset_id} has no provenance"), true),
        Delivered::Applied,
    )
}

/// Abort `asset_id`'s open upload sessions before its `delete` is sent, so this device sends no
/// further byte of it. Best-effort: a failure is reported in the outcome, never a reason to
/// withhold the delete.
async fn redact_upload(upload: &UploadClient, asset_id: Uuid) -> TrashRedaction {
    match push::redact_asset(upload, &asset_id.to_string()).await {
        Ok(redaction) => TrashRedaction {
            cancelled: redaction.cancelled.len(),
            finalizing: redaction.finalizing.len(),
            error: None,
        },
        Err(error) => {
            tracing::warn!(%asset_id, %error, "trash: the asset's open upload sessions could not be aborted; sending the delete anyway");
            TrashRedaction {
                error: Some(error.to_string()),
                ..TrashRedaction::default()
            }
        }
    }
}

/// One asset's record, signed in the library and ready to deliver.
#[derive(Debug)]
struct PreparedTrashOp {
    /// The signed retention floor of the delete the asset is in the trash under, when it is.
    retention_until: Option<String>,
    /// Only files of it were brought, and its own chain is a create, which is no op.
    is_level: bool,
}

/// Sign `request.action` for `asset_id` in the library, unless its chain head already is such
/// a record, or a restore that only metadata records follow. A restore the server refuses by now, as `chains` has it, is refused before anything is
/// signed; without the feed, the date the delete signs decides. What of the chain is then sent is [`deliver_chain`]'s to decide.
fn prepare_trash_op(
    workspace: &mut Workspace,
    asset_id: &Uuid,
    request: &TrashRequest,
    chains: Option<&held::ServerChains>,
    now: jiff::Timestamp,
) -> Result<PreparedTrashOp, TrashFailure> {
    use capsule_core::crypto::provenance::Action;
    let local = |kind: &'static str, message: String| TrashFailure {
        kind,
        code: None,
        message,
        permanent: true,
        retention_until: None,
    };
    let unsigned = |error: &LifecycleError| TrashFailure {
        permanent: !may_pass(error),
        ..local("library", error.to_string())
    };
    // A photo that is where it is asked to be may have left files behind, which are brought now.
    let is_there = workspace.is_trashed(asset_id) == (request.action == TrashAction::Delete);
    let brought =
        is_there && (workspace.bring_left_behind(asset_id)).map_err(|error| unsigned(&error))?;
    let Some(asset) = workspace.asset(asset_id) else {
        return Err(local(
            "not_found",
            format!("the library holds no asset {asset_id}"),
        ));
    };
    let head = asset
        .chain
        .records()
        .last()
        .map(|record| record.manifest.core.action);
    let retention_until = trashed_until(asset);
    let wanted = request.action.action();
    let is_signed = match request.action {
        TrashAction::Delete => head == Some(wanted),
        TrashAction::TrashRestore => is_restored(asset.chain.records()),
    };
    if is_signed || brought {
        // A delete head keeps the window it was signed with: `retain_days` signs only a fresh
        // delete, and a second delete over the first would not chain onto the server's head.
        tracing::debug!(%asset_id, action = ?wanted, retention_until = ?retention_until, "trash: this record is already signed; resending what the server may lack");
    } else {
        let signed = match request.action {
            TrashAction::Delete => workspace.soft_delete(asset_id, request.retain_days),
            TrashAction::TrashRestore => {
                if head != Some(Action::Delete) {
                    return Err(local(
                        "not_in_trash",
                        format!("asset {asset_id} is not in the trash"),
                    ));
                }
                let elapsed = match chains {
                    Some(chains) => chains.past_restore(asset_id, now),
                    // Without the server's word, the date the delete signs.
                    None => workspace
                        .trash_entry(asset_id)
                        .is_some_and(|entry| entry.is_expired_at(now)),
                };
                if elapsed {
                    let until = retention_until.unwrap_or_default();
                    tracing::warn!(%asset_id, retention_until = %until, "trash: the retention window has closed; nothing signed or sent");
                    return Err(TrashFailure {
                        kind: "retention_elapsed",
                        code: Some(capsule_i18n::error_codes::UPLOAD_RETENTION_ELAPSED.to_owned()),
                        message: format!(
                            "asset {asset_id}'s retention window has closed{}, so it can no longer \
                             be restored",
                            if chains.is_some() {
                                " on the server"
                            } else {
                                ""
                            }
                        ),
                        permanent: true,
                        retention_until: Some(until),
                    });
                }
                workspace.restore_judged(asset_id)
            }
        };
        signed.map_err(|error| unsigned(&error))?;
        tracing::info!(%asset_id, action = ?wanted, "trash: signed the record in the library");
    }
    let asset = workspace.asset(asset_id).ok_or_else(|| {
        local(
            "not_found",
            format!("the library holds no asset {asset_id}"),
        )
    })?;
    Ok(PreparedTrashOp {
        retention_until: trashed_until(asset),
        is_level: brought && head == Some(Action::Create),
    })
}

/// Whether the last of `records` (a chain, oldest first) that is not about metadata is a restore. A
/// restore may sign such a record right after its own, the mark that the photo got a copy of a file.
fn is_restored(records: &[capsule_core::crypto::provenance::ProvenanceRecord]) -> bool {
    use capsule_core::crypto::provenance::Action;
    let mut actions = records
        .iter()
        .rev()
        .map(|record| record.manifest.core.action);
    actions.find(|action| *action != Action::MetadataUpdate) == Some(Action::TrashRestore)
}

/// Whether the same write can go through later: the disk, the index or a file was at fault, or what an
/// earlier write left could not be settled yet, and not what was asked for.
fn may_pass(error: &LifecycleError) -> bool {
    matches!(
        error,
        LifecycleError::MetadataChanged { .. }
            | LifecycleError::Io(_)
            | LifecycleError::Cbor(_)
            | LifecycleError::Db(_)
            | LifecycleError::Library(_)
    )
}

/// The signed retention floor of the latest `delete` in `asset`'s chain: the one a restore
/// undoes, and so the one the server judges it against.
fn trashed_until(asset: &capsule_library::lifecycle::AssetState) -> Option<String> {
    latest_delete_until(asset.chain.records())
}

/// The signed `retention_until` of the latest `delete` in `records` (a chain, oldest first).
fn latest_delete_until(
    records: &[capsule_core::crypto::provenance::ProvenanceRecord],
) -> Option<String> {
    records
        .iter()
        .rev()
        .find(|record| {
            record.manifest.core.action == capsule_core::crypto::provenance::Action::Delete
        })
        .and_then(|record| record.manifest.core.retention_until.clone())
}

/// The one-line human summary of a `capsule trash` run.
#[must_use]
pub fn trash_line(summary: &TrashSummary) -> String {
    let verb = match summary.action {
        TrashAction::Delete => "moved to the trash",
        TrashAction::TrashRestore => "restored from the trash",
    };
    let assets = |count: usize| {
        let noun = if count == 1 { "asset" } else { "assets" };
        format!("{count} {noun}")
    };
    // One run asks a server for every asset or for none.
    let asked = summary.applied + summary.held > 0;
    let mut line = if summary.local > 0 && !asked {
        format!(
            "{} {verb} in the library; no account is signed in, so no server was told",
            assets(summary.local)
        )
    } else {
        format!("{} {verb} on the server", assets(summary.applied))
    };
    if summary.held > 0 {
        let _ = write!(
            line,
            ", {} held in the library until the server may take it",
            summary.held
        );
    }
    if summary.failed > 0 {
        let _ = write!(line, ", {} failed", summary.failed);
    }
    line
}

/// The human line for one asset whose op was not applied.
#[must_use]
pub fn trash_failure_line(outcome: &TrashOutcome) -> String {
    let Some(error) = &outcome.error else {
        return format!("{}: failed", outcome.asset_id);
    };
    let mut line = format!("{}: {} ({})", outcome.asset_id, error.message, error.kind);
    if error.permanent {
        line.push_str("; not retried");
    }
    line
}

// ─── Move release (#671) ─────────────────────────────────────────────────────

/// A source file `capsule import --move` left in place, and the library asset that holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedSource {
    /// The source file.
    pub source: PathBuf,
    /// The asset whose signed original it must match.
    pub asset_id: Uuid,
}

/// What happened to one moved source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MoveReleaseOutcome {
    /// The source file.
    pub source: String,
    /// The asset that holds it.
    pub asset_id: String,
    /// Whether the source was deleted.
    pub released: bool,
    /// Why it was kept, for a kept source only: `not_durable`, `receipt_missing`,
    /// `verify_unavailable`, `receipt_unavailable`, `read_back_mismatch`, `in_trash` or
    /// `unknown_asset`.
    pub kept_because: Option<&'static str>,
}

/// The outcome of releasing a Move import's sources.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MoveReleaseSummary {
    /// Sources deleted on server custody.
    pub released: usize,
    /// Sources kept.
    pub kept: usize,
    /// One entry per source, in the order given.
    pub outcomes: Vec<MoveReleaseOutcome>,
}

/// Delete each of `moved` that the server holds — the Move half of `capsule import --move`.
///
/// Invariant 7: a source is deleted only on server custody. One batch at a time, both copies of
/// each photo are read back against the signed original
/// ([`Workspace::read_back_move_source`]); the server's facts are then fetched through
/// [`ReleaseCoordinator::resolve_custody`] (a verified receipt and a fresh, re-read verdict for
/// the original, the metadata blob and the signed manifest); and the gate decides at once, so no
/// verdict waits behind the rest of a long import. A source whose asset is not confirmed is kept
/// and reported; a re-run releases it once the server holds the asset.
///
/// # Errors
///
/// [`RemoteError::NotAuthenticated`] with no stored session, and
/// [`RemoteError::AttestationKeys`] when the server's keys cannot be fetched, and
/// [`RemoteError::AttestationKeyPin`] when they contradict the history pinned for the server.
/// Either way no source has been touched.
#[instrument(skip(store, workspace, moved), fields(sources = moved.len()))]
pub async fn release_moved_sources(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &Workspace,
    moved: &[MovedSource],
) -> Result<MoveReleaseSummary, RemoteError> {
    let session = resume_session(remote, store).await?;
    let outcome = release_moved_with(remote, workspace, session.clone(), moved).await;
    checkpoint(store, &session).await;
    outcome
}

/// The release itself, over a session somebody else is responsible for persisting.
pub(crate) async fn release_moved_with(
    remote: &RemoteConfig,
    workspace: &Workspace,
    session: Session,
    moved: &[MovedSource],
) -> Result<MoveReleaseSummary, RemoteError> {
    let events = TransferEvents::default_channel();
    let verify = storage_verify_client(remote, session).with_events(events.clone());
    let attestation_keys = pinned_attestation_keys(remote, workspace, &verify).await?;
    let coordinator = ReleaseCoordinator::new(verify, attestation_keys);
    let mut summary = MoveReleaseSummary::default();
    let sized = moved
        .iter()
        .map(|m| {
            let bytes = workspace
                .asset(&m.asset_id)
                .map_or(0, |asset| HeldRelease::for_head(asset).bytes());
            (m, bytes)
        })
        .collect();
    for batch in custody_batches(sized, |(_, bytes)| *bytes) {
        let checked = read_back(workspace, batch.into_iter().map(|(m, _)| m));
        let held = held_releases(&checked);
        let (verifier, _) = server_wait::watch(
            &remote.sync_endpoint,
            &events,
            Some(server_wait::on_stderr),
            coordinator.resolve_custody(&held),
        )
        .await;
        release_sources(&verifier, checked, &mut summary);
    }
    tracing::info!(
        released = summary.released,
        kept = summary.kept,
        "move release complete"
    );
    Ok(summary)
}

/// One source and what reading it back found: a source ready for the gate, or why it is kept.
type CheckedSource<'a> = (&'a MovedSource, Result<ReadBackSource, &'static str>);

/// Read back each of `moved` and the library's copy of it.
fn read_back<'a>(
    workspace: &Workspace,
    moved: impl Iterator<Item = &'a MovedSource>,
) -> Vec<CheckedSource<'a>> {
    moved
        .map(|m| {
            let checked = match workspace.read_back_move_source(m.asset_id, &m.source) {
                Ok(checked) => checked.map_err(|reason| reason.as_str()),
                Err(error) => {
                    tracing::warn!(asset_id = %m.asset_id, %error, "move release: the library does not hold the asset; the source is kept");
                    Err("unknown_asset")
                }
            };
            (m, checked)
        })
        .collect()
}

/// The custody question for each distinct asset behind `checked`, exactly as its gate declares
/// it. A source that will be kept whatever the server says is not asked about.
fn held_releases(checked: &[CheckedSource<'_>]) -> Vec<HeldRelease> {
    let mut seen = HashSet::new();
    checked
        .iter()
        .filter_map(|(_, checked)| checked.as_ref().ok())
        .filter(|source| seen.insert(source.asset_id()))
        .map(|source| HeldRelease {
            asset_id: source.asset_id(),
            blobs: source.blobs().to_vec(),
        })
        .collect()
}

/// Put every source in `checked` through the release gate over `verifier`, adding to `summary`.
fn release_sources<V: StorageVerifier>(
    verifier: &V,
    checked: Vec<CheckedSource<'_>>,
    summary: &mut MoveReleaseSummary,
) {
    for (m, checked) in checked {
        let kept = match checked.map(|source| source.release(verifier)) {
            Ok(ReleaseDecision::Release) => None,
            Ok(ReleaseDecision::Retain(reason)) => Some(reason.as_str()),
            Err(reason) => Some(reason),
        };
        if kept.is_some() {
            summary.kept += 1;
        } else {
            summary.released += 1;
        }
        summary.outcomes.push(MoveReleaseOutcome {
            source: m.source.display().to_string(),
            asset_id: m.asset_id.to_string(),
            released: kept.is_none(),
            kept_because: kept,
        });
    }
}

/// The line after a Move release: how many sources were deleted and how many kept.
#[must_use]
pub fn move_release_line(summary: &MoveReleaseSummary) -> String {
    format!(
        "Deleted {} source files the server holds; kept {}.",
        summary.released, summary.kept
    )
}

/// One kept source, as the line the human output prints for it.
#[must_use]
pub fn kept_source_line(outcome: &MoveReleaseOutcome) -> String {
    format!(
        "kept {}: {}",
        outcome.source,
        outcome.kept_because.unwrap_or("not released")
    )
}

/// Why a Move release that kept `count` sources is not a success.
#[must_use]
pub fn kept_sources_line(count: usize) -> String {
    format!(
        "{count} source file(s) were kept, because it could not be confirmed that deleting them is \
         safe; the same command tries again"
    )
}

/// The line `capsule import --move` prints when it keeps every source because no server was
/// asked: without `--push` the import stays offline, and the local copy is not custody.
#[must_use]
pub fn sources_kept_offline_line(count: usize) -> String {
    format!(
        "Kept {count} source files: --move deletes a source only once the server holds it. \
         Re-run with --push to upload and release them."
    )
}

// ─── Verify (#747) ───────────────────────────────────────────────────────────

/// `capsule verify`: ask the server whether it durably holds each asset in `options`, and with
/// `options.signed` keep its signed answer in each asset's attestation log.
///
/// The orchestration is `verify::verify_assets`; this function supplies its network legs over
/// the SDK. A signed run first checks the server's attestation-key history against the pin, as
/// a push does, and every attestation is verified under the pinned history, bound to a nonce drawn fresh per request
/// ([`ReleaseCoordinator::fetch_verified_attestation`]). An attestation that does not verify is
/// reported against its assets and never stored.
///
/// # Errors
///
/// [`RemoteError::NotAuthenticated`] with no stored session, and, on a signed run,
/// [`RemoteError::AttestationKeys`] when the server's keys cannot be fetched, or
/// [`RemoteError::AttestationKeyPin`] when they contradict the history pinned for the server.
/// Either way nothing has been stored.
#[instrument(skip(store, workspace), fields(signed = options.signed, deep = options.deep))]
pub async fn verify_storage(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &Workspace,
    options: &VerifyOptions,
) -> Result<VerifySummary, RemoteError> {
    let session = resume_session(remote, store).await?;
    let outcome = verify_storage_with(remote, workspace, session.clone(), options).await;
    checkpoint(store, &session).await;
    outcome
}

/// The verify itself, over a session somebody else is responsible for persisting.
async fn verify_storage_with(
    remote: &RemoteConfig,
    workspace: &Workspace,
    session: Session,
    options: &VerifyOptions,
) -> Result<VerifySummary, RemoteError> {
    // `sync_endpoint` is the bare server origin; the storage route hangs off `/v1`.
    let client = storage_verify_client(remote, session);
    let coordinator = if options.signed {
        let keys = pinned_attestation_keys(remote, workspace, &client).await?;
        Some(ReleaseCoordinator::new(client.clone(), keys))
    } else {
        None
    };
    let source = SdkVerdictSource {
        client,
        coordinator,
    };
    Ok(verify::verify_assets(workspace, &source, options).await)
}

/// [`verify::VerdictSource`] over the SDK's storage-verify client.
struct SdkVerdictSource {
    client: StorageVerifyClient,
    /// Present on a signed run: it holds the attestation keys and draws each nonce.
    coordinator: Option<ReleaseCoordinator>,
}

impl verify::VerdictSource for SdkVerdictSource {
    async fn verdicts(
        &self,
        assets: &[AssetQuery],
        deep: bool,
    ) -> Result<Vec<StorageVerdict>, VerifyError> {
        self.client.verify(assets, deep).await
    }

    async fn attestation(
        &self,
        assets: &[AssetQuery],
        deep: bool,
    ) -> Result<VerifiedAttestation, VerifyError> {
        let coordinator = self.coordinator.as_ref().ok_or_else(|| {
            VerifyError::Malformed("a signed verdict needs the attestation keys".to_owned())
        })?;
        coordinator.fetch_verified_attestation(assets, deep).await
    }
}

/// Query the sync-fed local store — the client-side library `capsule list` renders.
#[instrument(skip(db))]
pub async fn list(
    db: &LocalDb,
    include_tombstoned: bool,
) -> Result<Vec<SyncedAssetView>, RemoteError> {
    Ok(syncstore::list_assets(db, include_tombstoned).await?)
}

pub mod contacts;
pub mod devices;
pub(crate) mod held;
pub mod new_keys;
pub mod recovery_kit;
mod rotation;

pub use held::HoldReason;
pub use rotation::{RotationWait, RotationWaitReason};

pub use crate::server_wait::ServerWaits;

#[cfg(test)]
pub(crate) mod tests;

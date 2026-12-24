//! Recovery-secret verification cadence and the guided re-wrap flow (
//! SSoT: [Backup — Recovery Verification Cadence] and [§ On Repeated Failure: Guided
//! Re-Wrap]).
//!
//! This module owns the **client half** of the master-key recovery story that the
//! server escrow surface (`PUT`/`GET /v1/auth/escrow`) and the core
//! crypto ([`capsule_core::backup`]) make possible. It has two cohesive halves:
//!
//! - **[`cadence`]** — the pure, network-free scheduler and prompt state machine
//!   ([`RecoveryCadence`] → [`VerificationState`]): the 7 d → 90 d → 180 d ladder,
//!   re-arm triggers, snooze caps, and the escalation to a guided re-wrap. It is driven
//!   by a mocked clock and never blocks any flow.
//! - **[`RecoveryClient`]** — the networked side: the cached copy of the escrow blob
//!   ([`EscrowCache`]), the stale-cache-aware [`verify`](RecoveryClient::verify), and the
//!   [`guided_rewrap`](RecoveryClient::guided_rewrap) that takes a fresh, typed-back secret, re-wraps
//!   the **same** master key, and replaces the server escrow through the server's
//!   escrow endpoint. And it stores and lists the account's **album key escrows**
//!   ([`store_album_keys`](RecoveryClient::store_album_keys),
//!   [`list_album_keys`](RecoveryClient::list_album_keys), `/v1/auth/escrow/albums`, #741):
//!   each album's keys sealed under the master key, which a recovered device adopts so it can
//!   open the account's assets.
//!
//! What it stores is signed by the account's own keys, which a session does not have
//! ([`capsule_core::crypto::escrow_write`]). A new recovery secret that only the identity key
//! signs waits on the server, and [`standing`](RecoveryClient::standing) says so to every device.
//!
//! The escrow on the wire is the canonical CBOR of a [`RootEscrow`]: the wrapped master key, the
//! identity sealed under it (#544) and the statement that authorizes the two.
//!
//! # The wire is the generated client, not a path this module builds
//!
//! Both escrow operations are `application/octet-stream` in each direction, which is a media
//! type `spargen` lowers, so both are **generated** and neither is narrowed out in
//! `build.rs`. [`RecoveryClient`] therefore orchestrates
//! [`AuthenticatedClient::fetch_escrow`](crate::rest::Client::fetch_escrow) and
//! [`store_escrow`](crate::rest::Client::store_escrow) and hand-writes no request. That is
//! not a preference: `.claude/rules/capsule-sdk.md` requires that everything which parses or
//! serializes is generated, *including* the byte-serving endpoints, and the reason is this
//! module's own history. It used to build `{api_root}/backup/escrow` from a `const` — the
//! Salvo document's path — and when the contract was re-sourced from Kynos to `/v1/auth/escrow` nothing
//! noticed, because a route in a string constant is checked by no gate and this module's own
//! mock answered whichever path it was handed.
//!
//! [Backup — Recovery Verification Cadence]: https://docs/design/backup-recovery/#recovery-verification-cadence
//! [§ On Repeated Failure: Guided Re-Wrap]: https://docs/design/backup-recovery/#on-repeated-failure-guided-re-wrap

pub mod cadence;

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
pub use cadence::{
    BACKOFF_INTERVAL_SECS, CAP_INTERVAL_SECS, INITIAL_INTERVAL_SECS, MAX_CONSECUTIVE_SNOOZES,
    REWRAP_FAILURE_THRESHOLD, REWRAP_MIN_SESSIONS, RearmTrigger, RecoveryCadence, SnoozeDuration,
    VerificationState,
};
use capsule_core::backup::{VerifyOutcome, split_seed_2of3, verify_recovery_secret};
use capsule_core::crypto::escrow_write::{AlbumEscrow, RootEscrow};
use capsule_core::crypto::keys::HybridSigningKey;
use capsule_core::crypto::primitives::{Argon2Params, DeviceTier};
use capsule_core::crypto::pwkdf::WrappedSecret;
use capsule_core::crypto::recovery_key::RecoveryAnchor;
use capsule_core::crypto::rng;
use capsule_i18n::error_codes;
use capsule_library::lifecycle::{SeenEscrow, Workspace};
use jiff::Timestamp;
use tracing::instrument;
use uuid::Uuid;
use zeroize::ZeroizeOnDrop;

use crate::auth::Session;
use crate::client::{
    AuthenticatedClient, ClientError, describe_error, is_token_failure, upgrade_required_of,
};
use crate::rest;

/// Everything the networked recovery flows can fail with. Callers switch on the typed
/// variant (or its stable `error.*` code), never a bare HTTP status.
#[derive(Debug, thiserror::Error)]
pub enum RecoveryError {
    // There is deliberately no `Auth(AuthError)` variant any more. The session used to build
    // these requests itself, so a dead session surfaced as its own typed `AuthError`; the
    // generated client attaches the bearer through a token-provider seam that flattens our
    // `AuthError` to a string, so the same event now arrives as `Unauthorized` — which is
    // where the FFI's `Auth` mapping reads it from. An unconstructible variant would be a
    // promise no code path can keep.
    /// The API root is not a URL the generated client can hang operation paths off.
    #[error("invalid base URL {url:?}: {reason}")]
    InvalidBaseUrl {
        /// The offending URL.
        url: String,
        /// Why the generated client rejected it.
        reason: String,
    },
    /// The call never reached a server answer: DNS, connection refused, a TLS handshake, a
    /// timeout, a reset mid-body, or a refusal this client could not parse. Transient — the
    /// cadence's next tick tries again.
    ///
    /// The generated taxonomy files a connection failure under `Transport` and a genuine
    /// pre-flight one under `RequestConstruction`; both land here, except a session that could
    /// not mint a bearer, which is [`RecoveryError::Unauthorized`].
    #[error("the escrow endpoint could not be reached: {0}")]
    Transport(String),
    /// The credential was refused (`401`/`403`) and a refresh did not recover it — the user
    /// must re-authenticate.
    ///
    /// `code` is whatever the server stamped on the problem body. Today Capsule stamps one
    /// code (`error.request.unauthenticated`) on every `401` it renders, so this does not yet
    /// separate an expired token from an unreadable revocation ledger; the field carries the
    /// code so that it will the moment the server distinguishes them.
    #[error("the escrow endpoint refused the credential: {detail}")]
    Unauthorized {
        /// The stable `error.*` catalog code from the problem body, when the failure came
        /// with one. `None` when the credential could not be produced at all — there was no
        /// server answer to carry a code.
        code: Option<String>,
        /// English detail from the problem body.
        detail: String,
    },
    /// The caller has no escrow stored yet (server returned a coded `404`). Enroll one first.
    #[error("no escrow stored for this account")]
    NotEnrolled,
    /// The caller's escrow holds no sealed identity, as one stored in two steps could. The escrow
    /// alone cannot open the account as itself: a device that still holds the identity has to
    /// store a new one first.
    #[error("no sealed identity stored for this account")]
    IdentityNotStored,
    /// The server refused the blob as one that cannot be an escrow at any version — empty or
    /// past the coarse ceiling (`400`), not the declared media type (`415`), or past the
    /// transport's body limit (`413`). Retrying the same bytes changes nothing.
    #[error("the server rejected the escrow blob: {detail}")]
    Malformed {
        /// The stable `error.*` catalog code the refusal carried.
        code: Option<String>,
        /// English detail from the problem body.
        detail: String,
    },
    /// The account's keys did not sign this store (`403`, `error.escrow.proof_invalid`): the
    /// recovery key in force is another one, or this device is not in the account's directory.
    #[error("the server does not take this store as the account's: {detail}")]
    Unproven {
        /// The stable `error.*` catalog code the refusal carried.
        code: String,
        /// English detail from the problem body.
        detail: String,
    },
    /// Another device stored first (`409`, `error.escrow.generation_conflict`). Read what is in
    /// force and build on it.
    #[error("another device changed the escrow first: {detail}")]
    GenerationConflict {
        /// The stable `error.*` catalog code the refusal carried.
        code: String,
        /// English detail from the problem body.
        detail: String,
    },
    /// The account's album key escrows are at the server's per-account bound (`409`, coded
    /// `error.escrow.album_keys_full`): nothing was stored, and resending will not fit either.
    #[error("the account's album key escrows are full: {detail}")]
    AlbumKeysFull {
        /// The stable `error.*` catalog code the refusal carried.
        code: Option<String>,
        /// English detail from the problem body.
        detail: String,
    },
    /// The server cannot serve this right now: the store is out (`503`,
    /// `error.escrow.unavailable`) or the account's fetches are over budget (`429`,
    /// `error.auth.rate_limited`). Transient, and coded — which is why it is not folded into
    /// [`Transport`](RecoveryError::Transport): a caller that localizes codes has one to show.
    #[error("the server cannot serve the escrow right now: {detail}")]
    Unavailable {
        /// The stable `error.*` catalog code the refusal carried.
        code: Option<String>,
        /// English detail from the problem body.
        detail: String,
    },
    /// The escrow bytes could not be (de)serialized as the canonical `WrappedSecret`.
    #[error("escrow blob codec error: {0}")]
    Codec(String),
    /// A success answer this client could not read — a `stored_at` that is not an RFC 3339
    /// instant. The server *did* answer `200`, so the escrow may well be stored; this is the
    /// answer being unreadable, not the write being refused.
    #[error("the escrow endpoint's answer could not be read: {0}")]
    InvalidResponse(String),
    /// The person did not type the new recovery secret back as it was shown, so nothing was
    /// stored and the old one still works.
    #[error("the new recovery secret was not typed back")]
    SecretNotTypedBack,
    /// The library could not wrap and sign the new escrow.
    #[error("signing the new escrow failed: {0}")]
    Wrap(String),
    /// The server returned a status this client does not model as an escrow outcome — an
    /// unmodeled status, or the body-size backstop's `413` on a read.
    #[error("unexpected {status} response from the escrow endpoint")]
    Unexpected {
        /// The HTTP status code the server returned.
        status: u16,
        /// The stable `error.*` catalog code the response carried, when it came with a coded
        /// problem body. `None` when there was no body to read a code from.
        code: Option<String>,
    },
    /// The server will not take this client's writes: the protocol gate's `426`, or a window
    /// it advertised that already refuses this build, so the write never left (issue #674).
    /// Nothing about the escrow is wrong — update the client.
    #[error(transparent)]
    UpgradeRequired(Box<crate::net::negotiation::UpgradeRequired>),
}

impl RecoveryError {
    /// The stable `error.*` catalog code a client localizes, when one applies. The English
    /// [`Display`](std::fmt::Display) form stays the developer/log detail.
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::Unauthorized { code, .. }
            | Self::Malformed { code, .. }
            | Self::AlbumKeysFull { code, .. }
            | Self::Unavailable { code, .. }
            | Self::Unexpected { code, .. } => code.as_deref(),
            Self::Unproven { code, .. } | Self::GenerationConflict { code, .. } => Some(code),
            Self::UpgradeRequired(refusal) => Some(refusal.error_code()),
            // The one code this module states rather than reads. `NotEnrolled` is a *state*
            // ("this account has escrowed nothing"), not a message, and the server's own code
            // for that state is this constant — see `capsule-server/src/routes/escrow.rs`.
            Self::NotEnrolled => Some(error_codes::ESCROW_NOT_STORED),
            // The same reasoning, for an escrow that holds no identity.
            Self::IdentityNotStored => Some(error_codes::ESCROW_IDENTITY_NOT_STORED),
            _ => None,
        }
    }
}

/// What storing an escrow did: the server's `StoreEscrowResponse`, read.
///
/// Both members are for a client. [`stored_at`](Self::stored_at) is what lets it tell
/// whether a cached copy is current (the [stale-cache rule](RecoveryClient::verify));
/// [`replaced`](Self::replaced) separates a first escrow, which completes account setup,
/// from a replacement, which means the *previous* recovery secret has stopped working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EscrowStored {
    /// When the server accepted the blob, on the server's clock.
    pub stored_at: Timestamp,
    /// Whether this displaced an earlier escrow.
    pub replaced: bool,
    /// The generation stored.
    pub generation: u64,
    /// The seconds until it takes effect, when the recovery key in force did not sign it. The
    /// earlier escrow opens until then.
    pub effective_in: Option<u64>,
}

/// One escrow as the server's status names it: the one in force, or one that waits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscrowRevision {
    /// Its generation and the hash of its blobs, which a device compares with what it last saw.
    pub seen: SeenEscrow,
    /// When the server accepted it, on the server's clock.
    pub stored_at: Timestamp,
    /// Which key authorized it: `recovery`, `identity`, or `none` for one stored before stores
    /// were signed. The server's word, for a person to read.
    pub signed_by: String,
}

/// How the account's escrow stands ([`RecoveryClient::standing`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscrowStanding {
    /// The one in force.
    pub current: EscrowRevision,
    /// The recovery key it names, unless it is unsigned. The server's word: what a device puts in
    /// the directory comes from the signed escrow itself.
    pub recovery: Option<RecoveryAnchor>,
    /// A change that waits, and the seconds until it takes effect.
    pub pending: Option<(EscrowRevision, u64)>,
}

impl EscrowStored {
    /// The guidance about backup artifacts under the old secret that this store calls for:
    /// [`ReexportOrDestroy`](OldArtifactGuidance::ReexportOrDestroy) when it displaced an
    /// earlier escrow, and none for a first enrollment — there was no earlier secret for an
    /// artifact to be bound to.
    #[must_use]
    pub fn old_artifact_guidance(&self) -> Option<OldArtifactGuidance> {
        self.replaced
            .then_some(OldArtifactGuidance::ReexportOrDestroy)
    }
}

/// What storing an album key escrow did: the server's `StoreAlbumKeysResponse`, read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlbumKeysStored {
    /// When the server accepted the blob, on the server's clock.
    pub stored_at: Timestamp,
    /// Whether this displaced an earlier escrow of the same album's keys.
    pub replaced: bool,
}

/// One album's key escrow as the server holds it: the album's whole key state, sealed under the
/// master key by `Workspace::album_key_escrow`, and opened by
/// `Workspace::adopt_album_key_escrows`. The seal is what a reader checks; the signature around it
/// was for the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscrowedAlbumKeys {
    /// The album the keys are of.
    pub album_id: Uuid,
    /// The sealed keys, exactly as stored.
    pub blob: Vec<u8>,
    /// The generation of the slot; a store names the one after it.
    pub generation: u64,
    /// When the server accepted them.
    pub stored_at: Timestamp,
}

/// A client-side cached copy of the server escrow blob.
///
/// Fetched at enrollment and refreshed opportunistically (SSoT § Local Verification);
/// the [stale-cache rule](RecoveryClient::verify) refreshes it before ever recording a
/// verification failure, so a rotation on another device can never manufacture a false
/// failure here.
///
/// It carries the blob's [`stored_at`](Self::stored_at) when this client knows it — from
/// its own [`store_escrow`](RecoveryClient::store_escrow), or from a
/// [`verify`](RecoveryClient::verify) that refreshed against a known instant. A blob
/// fetched with `GET /v1/auth/escrow` alone has none: that operation serves the bytes and
/// nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscrowCache {
    escrow: RootEscrow,
    blob: WrappedSecret,
    stored_at: Option<Timestamp>,
}

impl EscrowCache {
    /// Hold `escrow`, with no known `stored_at`.
    ///
    /// # Errors
    ///
    /// [`RecoveryError::Codec`] when its wrapped master key does not decode.
    pub fn new(escrow: RootEscrow) -> Result<Self, RecoveryError> {
        let blob = capsule_core::cbor::from_slice(&escrow.blobs.wrapped_master)
            .map_err(|error| RecoveryError::Codec(error.to_string()))?;
        Ok(Self {
            escrow,
            blob,
            stored_at: None,
        })
    }

    /// The same copy, whose server `stored_at` is known.
    #[must_use]
    pub fn at(self, stored_at: Timestamp) -> Self {
        Self {
            stored_at: Some(stored_at),
            ..self
        }
    }

    /// The whole record: both blobs and the statement that authorized them.
    #[must_use]
    pub fn escrow(&self) -> &RootEscrow {
        &self.escrow
    }

    /// The account's identity sealed under the master key.
    ///
    /// # Errors
    ///
    /// [`RecoveryError::IdentityNotStored`] when the escrow holds none.
    pub fn sealed_identity(&self) -> Result<&[u8], RecoveryError> {
        match self.escrow.blobs.sealed_identity.as_slice() {
            [] => Err(RecoveryError::IdentityNotStored),
            sealed => Ok(sealed),
        }
    }

    /// The cached wrapped-master-key escrow blob.
    #[must_use]
    pub fn blob(&self) -> &WrappedSecret {
        &self.blob
    }

    /// When the server stored the cached blob, when this client knows it.
    #[must_use]
    pub fn stored_at(&self) -> Option<Timestamp> {
        self.stored_at
    }

    /// Whether an escrow stored at `latest` is newer than this copy. A copy with no known
    /// `stored_at` cannot prove it is current, so it counts as older.
    #[must_use]
    pub fn is_older_than(&self, latest: Timestamp) -> bool {
        self.stored_at.is_none_or(|stored_at| stored_at < latest)
    }

    /// Decode an escrow cache from the opaque canonical-CBOR wire bytes.
    fn from_wire(bytes: &[u8]) -> Result<Self, RecoveryError> {
        let escrow = RootEscrow::from_bytes(bytes)
            .map_err(|error| RecoveryError::Codec(error.to_string()))?;
        Self::new(escrow)
    }
}

/// A freshly minted recovery secret, presented to the user exactly once. It doubles as
/// the escrow wrap passphrase and (when enrolled) the Shamir-split seed — the single
/// root of the [single-root invariant](https://docs/design/backup-recovery/#single-root-invariant).
///
/// Surface the bytes to the user (as a BIP39-style phrase or hex) and then let this drop. The
/// seed held here is zeroed on drop; a rendering of it ([`to_hex`](Self::to_hex)) is the caller's
/// own copy and is not.
#[derive(ZeroizeOnDrop)]
pub struct MintedSecret {
    seed: [u8; 32],
}

impl MintedSecret {
    /// Draw a fresh 32-byte (256-bit — well over the ≥128-bit floor) recovery secret.
    #[must_use]
    pub fn generate() -> Self {
        Self {
            seed: rng::random_array::<32>(),
        }
    }

    /// The raw secret bytes (the escrow wrap passphrase and Shamir seed).
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.seed
    }

    /// Lowercase-hex rendering, for surfacing the secret to the user.
    #[must_use]
    pub fn to_hex(&self) -> String {
        hex::encode(self.seed)
    }

    /// The setup-style **type-back gate**: confirm the user re-entered the secret they
    /// were just shown. A constant-time compare over the decoded bytes.
    #[must_use]
    pub fn matches(&self, typed: &[u8]) -> bool {
        typed.len() == self.seed.len()
            && typed
                .iter()
                .zip(self.seed.iter())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                == 0
    }
}

impl std::fmt::Debug for MintedSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the secret material.
        f.debug_struct("MintedSecret").finish_non_exhaustive()
    }
}

/// Guidance the client surfaces after a rotation about backup **artifacts** exported
/// under the *old* secret — pure data (a stable variant), never a localized string, so
/// the client maps it to a catalog key.
///
/// Per the [single-root invariant] versioning seam: an already-exported backup artifact
/// stays bound to the passphrase in force at export, so rotating the recovery secret
/// ends with "re-export or destroy old artifacts" guidance.
///
/// [single-root invariant]: https://docs/design/backup-recovery/#single-root-invariant
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OldArtifactGuidance {
    /// Backup artifacts exported before this rotation still open only with the *old*
    /// secret. Re-export them under the new secret, or destroy them.
    ReexportOrDestroy,
}

/// The Shamir shares re-issued during a guided re-wrap when the account had social
/// recovery enrolled. The old shares are explicitly invalidated (they split the *old*
/// seed) and surfaced as such.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShamirReissue {
    /// The fresh 2-of-3 shares splitting the **new** seed.
    pub shares: Vec<Vec<u8>>,
    /// Always `true`: the previously issued shares split the old seed and no longer
    /// reconstruct anything useful — the client must tell the user to discard them.
    pub old_shares_invalidated: bool,
}

/// The outcome of a guided re-wrap: everything the UX needs, surfaced as data.
///
/// The master key is **unchanged** — this is wrap rotation, not key rotation (SSoT
/// § On Repeated Failure). [`new_escrow`](Self::new_escrow) wraps the same master key
/// under the new recovery secret; no asset blob is touched or re-encrypted.
#[derive(Debug)]
pub struct GuidedRewrap {
    /// The new escrow blob (already stored on the server), cached locally with the
    /// server's `stored_at`.
    pub new_escrow: EscrowCache,
    /// What the store did — in particular whether it displaced an earlier escrow.
    pub stored: EscrowStored,
    /// Re-issued Shamir shares, when the account had social recovery enrolled.
    pub shamir: Option<ShamirReissue>,
    /// Guidance about backup artifacts exported under the old secret: present only when the
    /// store [replaced](EscrowStored::replaced) an earlier escrow. A re-wrap on an account
    /// that had none retired no secret, so there is no old artifact to warn about.
    pub old_artifact_guidance: Option<OldArtifactGuidance>,
}

/// The networked recovery client: escrow cache/refresh, stale-cache-aware local
/// verification, and the guided re-wrap.
///
/// It holds one [`AuthenticatedClient`], so every call rides the generated operation paths
/// and the SDK's bearer/refresh machinery, and this module states no route of its own. The
/// client is behind an [`Arc`] only so [`RecoveryClient`] stays [`Clone`] — the cadence hands
/// one client to several prompts. There is deliberately no repoint/session-swap accessor:
/// `AuthenticatedClient`'s own take `&mut self` and are unreachable through the `Arc`, and an
/// escrow client that changed origin mid-cadence would be a way to pull one account's escrow
/// into another's cache. Build a new one instead.
#[derive(Clone)]
pub struct RecoveryClient {
    client: Arc<AuthenticatedClient>,
}

impl RecoveryClient {
    /// Build a recovery client against the **API root** — the origin the generated operation
    /// paths hang off (e.g. `https://api.example.com`), which is the same base
    /// [`AuthenticatedClient`] and [`crate::sync::SyncConsumer`] take.
    ///
    /// # Errors
    ///
    /// [`RecoveryError::InvalidBaseUrl`] when `api_base_url` is not a URL operation paths can
    /// hang off. Fallible where the old hand-written `format!` was not, because the generated
    /// client parses the base once at construction rather than per call.
    pub fn new(session: Session, api_base_url: &str) -> Result<Self, RecoveryError> {
        let client =
            AuthenticatedClient::new(api_base_url, session).map_err(|error| match error {
                ClientError::InvalidBaseUrl { url, reason } => {
                    RecoveryError::InvalidBaseUrl { url, reason }
                }
            })?;
        Ok(Self {
            client: Arc::new(client),
        })
    }

    /// Fetch the current escrow blob from the server (`GET /v1/auth/escrow`) into a fresh
    /// [`EscrowCache`]. `404` maps to [`RecoveryError::NotEnrolled`].
    #[instrument(skip_all)]
    pub async fn fetch_escrow(&self) -> Result<EscrowCache, RecoveryError> {
        // The protocol date is a required parameter of every gated operation in the document,
        // so the generated signature asks for it; the value is the build's own, the same one the
        // transport's default header carries. The suite and sidecar schema ride the transport.
        let bytes = self
            .client
            .fetch_escrow(rest::FetchEscrowParamsRequired {
                x_capsule_protocol: capsule_core::crypto::primitives::PROTOCOL_VERSION.into(),
            })
            .await
            .map_err(fetch_escrow_error)?
            .into_inner();
        tracing::debug!(len = bytes.len(), "fetched escrow blob");
        EscrowCache::from_wire(&bytes)
    }

    /// Whether the server would take a new escrow from this session now, before a person is
    /// shown a secret that a refusal would throw away.
    ///
    /// The server takes one only from a session whose credential was presented in the last few
    /// minutes, and it alone knows its clock and its window. It checks that before it reads the
    /// body, so an empty body is the question: a session that is too old is refused for being old,
    /// and any other for being empty. Nothing is written either way.
    ///
    /// # Errors
    ///
    /// [`RecoveryError::Unauthorized`] with `error.auth.credential_stale` when the person has to
    /// present a credential first ([`Session::reauthenticate`]), and the refusals
    /// [`store_escrow`](Self::store_escrow) maps for anything else.
    #[instrument(skip_all)]
    pub async fn ensure_fresh(&self) -> Result<(), RecoveryError> {
        let answer = self
            .client
            .store_escrow(
                rest::StoreEscrowParamsRequired {
                    x_capsule_protocol: capsule_core::crypto::primitives::PROTOCOL_VERSION.into(),
                },
                rest::types::StoreEscrowBody::from(Vec::new()),
            )
            .await
            .map_err(store_escrow_error);
        match answer {
            Err(RecoveryError::Malformed { .. }) => Ok(()),
            Err(error) => Err(error),
            Ok(_) => Err(RecoveryError::InvalidResponse(
                "the server stored an empty escrow".to_owned(),
            )),
        }
    }

    /// Store or replace the caller's escrow (`PUT /v1/auth/escrow`), as
    /// `Workspace::sign_root_escrow` signed it. Single active escrow: the server overwrites any
    /// prior one in the same transaction.
    ///
    /// The answer comes back as [`EscrowStored`]: `stored_at` for the stale-cache rule,
    /// `replaced` to tell a first enrollment from a rotation, `effective_in` when it waits.
    ///
    /// # Errors
    ///
    /// The refusals `store_escrow_error` maps, and [`RecoveryError::InvalidResponse`] when
    /// the server's `stored_at` is not an RFC 3339 instant.
    #[instrument(skip_all)]
    pub async fn store_escrow(&self, escrow: &RootEscrow) -> Result<EscrowStored, RecoveryError> {
        let stored = self
            .client
            .store_escrow(
                rest::StoreEscrowParamsRequired {
                    x_capsule_protocol: capsule_core::crypto::primitives::PROTOCOL_VERSION.into(),
                },
                rest::types::StoreEscrowBody::from(escrow.to_bytes()),
            )
            .await
            .map_err(store_escrow_error)?
            .into_inner();
        let stored_at = stored_instant(&stored.stored_at, "escrow")?;
        tracing::info!(
            %stored_at,
            replaced = stored.replaced,
            generation = stored.generation,
            effective_in = ?stored.effective_in,
            "escrow stored (single active escrow: any prior one replaced once it takes effect)"
        );
        Ok(EscrowStored {
            stored_at,
            replaced: stored.replaced,
            generation: stored.generation,
            effective_in: match stored.effective_in {
                rest::Nullable::Value(seconds) => Some(seconds),
                rest::Nullable::Null | rest::Nullable::Absent => None,
            },
        })
    }

    /// How the account's escrow stands (`GET /v1/auth/escrow/status`), or `None` when nothing is
    /// stored. Cheap, unbudgeted and holding nothing secret: a device asks on every sync.
    ///
    /// # Errors
    ///
    /// The credential and store refusals [`fetch_escrow`](Self::fetch_escrow) maps, and
    /// [`RecoveryError::InvalidResponse`] for an instant or a recovery key that does not read.
    #[instrument(skip_all)]
    pub async fn standing(&self) -> Result<Option<EscrowStanding>, RecoveryError> {
        let answer = self
            .client
            .escrow_status(rest::EscrowStatusParamsRequired {
                x_capsule_protocol: capsule_core::crypto::primitives::PROTOCOL_VERSION.into(),
            })
            .await
            .map_err(escrow_status_error);
        let status = match answer {
            Ok(status) => status.into_inner(),
            Err(RecoveryError::NotEnrolled) => return Ok(None),
            Err(error) => return Err(error),
        };
        let recovery = match &status.current.recovery {
            rest::Nullable::Value(encoded) => Some(read_anchor(encoded)?),
            rest::Nullable::Null | rest::Nullable::Absent => None,
        };
        let pending = match (status.pending, status.effective_in) {
            (rest::Nullable::Value(pending), rest::Nullable::Value(seconds)) => {
                let revision = read_revision(
                    pending.generation,
                    &pending.stored_at,
                    pending.digest,
                    pending.signed_by,
                )?;
                Some((revision, seconds))
            }
            _ => None,
        };
        Ok(Some(EscrowStanding {
            current: read_revision(
                status.current.generation,
                &status.current.stored_at,
                status.current.digest,
                status.current.signed_by,
            )?,
            recovery,
            pending,
        }))
    }

    /// Store or replace one album's **key escrow** (`PUT /v1/auth/escrow/albums/{album_id}`,
    /// #741): the album's whole key state sealed under the master key and signed by this device, as
    /// `Workspace::sign_album_key_escrow` returns it. One slot per album; storing it never touches
    /// another album's or the escrow.
    ///
    /// # Errors
    ///
    /// [`RecoveryError::Malformed`] for a blob the server refuses (empty, past the album keys'
    /// ceiling, or an album id that is not canonical), the credential and store refusals
    /// [`store_escrow`](Self::store_escrow) maps, and [`RecoveryError::InvalidResponse`] for an
    /// unreadable `stored_at`.
    #[instrument(skip(self, escrow), fields(len = escrow.len()))]
    pub async fn store_album_keys(
        &self,
        album_id: Uuid,
        escrow: &[u8],
    ) -> Result<AlbumKeysStored, RecoveryError> {
        let stored = self
            .client
            .store_album_keys(
                album_id.to_string(),
                rest::StoreAlbumKeysParamsRequired {
                    x_capsule_protocol: capsule_core::crypto::primitives::PROTOCOL_VERSION.into(),
                },
                rest::types::StoreAlbumKeysBody::from(escrow.to_vec()),
            )
            .await
            .map_err(store_album_keys_error)?
            .into_inner();
        let stored_at = stored_instant(&stored.stored_at, "album key escrow")?;
        tracing::info!(
            %album_id,
            %stored_at,
            replaced = stored.replaced,
            "album key escrow stored (one per album: any prior one replaced)"
        );
        Ok(AlbumKeysStored {
            stored_at,
            replaced: stored.replaced,
        })
    }

    /// Every album key escrow the account holds (`GET /v1/auth/escrow/albums`), each blob
    /// verbatim, in album order. Empty for an account that has escrowed no album.
    ///
    /// # Errors
    ///
    /// The credential and store refusals [`fetch_escrow`](Self::fetch_escrow) maps, and
    /// [`RecoveryError::InvalidResponse`] when an entry's album id, blob or `stored_at` cannot
    /// be read.
    #[instrument(skip_all)]
    pub async fn list_album_keys(&self) -> Result<Vec<EscrowedAlbumKeys>, RecoveryError> {
        let listing = self
            .client
            .list_album_keys(rest::ListAlbumKeysParamsRequired {
                x_capsule_protocol: capsule_core::crypto::primitives::PROTOCOL_VERSION.into(),
            })
            .await
            .map_err(list_album_keys_error)?
            .into_inner();
        let albums = listing
            .albums
            .into_iter()
            .map(read_escrowed_album_keys)
            .collect::<Result<Vec<_>, RecoveryError>>()?;
        tracing::debug!(albums = albums.len(), "fetched the album key escrows");
        Ok(albums)
    }

    /// Local recovery-secret verification with the **stale-cache rule** (SSoT § Local
    /// Verification): run the offline derived-tag compare against the cached blob; if it
    /// does not verify, refresh the blob from the server **once** and retry before
    /// returning a failure — so a rotation on another device cannot manufacture a false
    /// failure here.
    ///
    /// `latest_stored_at` is the newest escrow `stored_at` the caller has seen — an
    /// [`EscrowStored`] from any device, however it reached this one. When the cache is
    /// [older](EscrowCache::is_older_than) than it, the cache is known stale: it is refreshed
    /// **before** the compare and stamped with `latest_stored_at`, and the compare against
    /// the fresh blob is the answer, with no second fetch on a failure. `None`, or a cache at
    /// least that new, keeps the refresh-on-failure rule above.
    ///
    /// Purely local crypto (`capsule_core::backup::verify_recovery_secret`); the only
    /// network I/O is the single conditional refresh. Never blocks anything.
    #[instrument(skip_all, fields(cache_stored_at = ?cache.stored_at(), ?latest_stored_at))]
    pub async fn verify(
        &self,
        cache: &mut EscrowCache,
        passphrase: &[u8],
        device_master: &[u8; 32],
        latest_stored_at: Option<Timestamp>,
    ) -> Result<VerifyOutcome, RecoveryError> {
        if let Some(latest) = latest_stored_at.filter(|latest| cache.is_older_than(*latest)) {
            // Known stale: refresh before comparing, so the compare is against the current
            // blob and a failure is genuine on the first try.
            tracing::info!(%latest, "cached escrow predates the latest stored_at; refreshing first");
            let refreshed = self.fetch_escrow().await?;
            *cache = refreshed.at(latest);
            let outcome = verify_recovery_secret(cache.blob(), passphrase, device_master);
            tracing::debug!(
                ?outcome,
                "verified against the proactively refreshed escrow"
            );
            return Ok(outcome);
        }

        let cached = verify_recovery_secret(cache.blob(), passphrase, device_master);
        if cached == VerifyOutcome::Verified {
            tracing::debug!("recovery secret verified against the cached escrow");
            return Ok(cached);
        }

        // Stale-cache rule: the cached blob may be stale after a rotation elsewhere.
        // Refresh once and retry before recording a failure.
        tracing::info!("cached-escrow verify failed; refreshing escrow and retrying once");
        let refreshed = self.fetch_escrow().await?;
        let changed = refreshed.blob != cache.blob;
        if changed {
            // A different blob: the cached `stored_at` described the old one, and `GET` does
            // not say when this one was stored, so the refreshed copy carries none.
            *cache = refreshed;
            let outcome = verify_recovery_secret(cache.blob(), passphrase, device_master);
            tracing::debug!(?outcome, "retried verify against refreshed escrow");
            Ok(outcome)
        } else {
            // The blob is genuinely current — this is a real failure.
            tracing::debug!(
                ?cached,
                "escrow unchanged on refresh; recording a genuine failure"
            );
            Ok(cached)
        }
    }

    /// Run the guided re-wrap (SSoT § On Repeated Failure): **re-wrap the same master key**, the
    /// one `workspace` holds, under `secret`, replace the server escrow (single active — the old blob is deleted, so
    /// the lost secret unwraps nothing), re-issue Shamir shares when enrolled, and surface the
    /// old-artifact guidance when the store displaced an earlier escrow. Wrap rotation, not key
    /// rotation: no data re-encryption, no blob-hash changes.
    ///
    /// The caller mints `secret` ([`MintedSecret::generate`]), shows it once, and passes what the
    /// person typed back. Nothing is stored until the two match: the old escrow is gone once the
    /// new one is stored, so a secret copied wrong would have cost the account its recovery. Ask
    /// [`ensure_fresh`](Self::ensure_fresh) before showing it, so a refusal does not waste it.
    ///
    /// With `current`, the recovery key the old secret derives, it takes effect at once. Without it
    /// the old secret keeps working until [`EscrowStored::effective_in`] has passed, and whoever
    /// has it can stop the change.
    ///
    /// After this succeeds, the caller should
    /// [`rearm`](RecoveryCadence::rearm)`(now, RearmTrigger::SecretRotated)` its cadence
    /// when [`GuidedRewrap::stored`] says it [replaced](EscrowStored::replaced) an escrow; a
    /// store that replaced nothing is a first enrollment, which arms a fresh ladder with
    /// [`RecoveryCadence::armed_at_setup`].
    ///
    /// # Errors
    ///
    /// [`RecoveryError::SecretNotTypedBack`] when `typed` is not `secret`; the caller may ask
    /// again for the same one. Otherwise the refusals [`store_escrow`](Self::store_escrow) maps.
    #[instrument(skip_all)]
    pub async fn guided_rewrap(
        &self,
        secret: &MintedSecret,
        typed: &[u8],
        workspace: &Workspace,
        current: Option<&HybridSigningKey>,
        tier: DeviceTier,
        shamir_enrolled: bool,
    ) -> Result<GuidedRewrap, RecoveryError> {
        self.guided_rewrap_with_params(
            secret,
            typed,
            workspace,
            current,
            tier.params(),
            shamir_enrolled,
        )
        .await
    }

    /// The [`guided_rewrap`](Self::guided_rewrap) body with explicit Argon2id parameters
    /// — the seam tests drive with fast params so the crypto does not dominate a smoke.
    #[instrument(skip_all)]
    async fn guided_rewrap_with_params(
        &self,
        secret: &MintedSecret,
        typed: &[u8],
        workspace: &Workspace,
        current: Option<&HybridSigningKey>,
        params: Argon2Params,
        shamir_enrolled: bool,
    ) -> Result<GuidedRewrap, RecoveryError> {
        if !secret.matches(typed) {
            tracing::warn!("guided re-wrap: the new secret was not typed back; nothing stored");
            return Err(RecoveryError::SecretNotTypedBack);
        }

        let at = self
            .standing()
            .await?
            .map(|standing| standing.current.seen.generation);
        let generation = workspace
            .next_escrow_generation(at)
            .map_err(|error| RecoveryError::Wrap(error.to_string()))?;
        // The SAME master key under the fresh secret: the escrow is the only thing that changes.
        let escrow = workspace
            .sign_root_escrow(secret.as_bytes(), params, generation, current)
            .map_err(|error| RecoveryError::Wrap(error.to_string()))?;
        let stored = self.store_escrow(&escrow).await?;
        tracing::info!(
            stored_at = %stored.stored_at,
            replaced = stored.replaced,
            "guided re-wrap: server escrow set to the new-secret wrap"
        );

        // Re-issue Shamir shares of the NEW seed when the account had them enrolled.
        let shamir = shamir_enrolled.then(|| ShamirReissue {
            shares: split_seed_2of3(secret.as_bytes()),
            old_shares_invalidated: true,
        });

        Ok(GuidedRewrap {
            new_escrow: EscrowCache::new(escrow)?.at(stored.stored_at),
            stored,
            shamir,
            old_artifact_guidance: stored.old_artifact_guidance(),
        })
    }
}

/// Map a `GET /v1/auth/escrow` refusal onto its typed variant.
///
/// One readable status table rather than a match buried in the request path. The *inner*
/// match is exhaustive over the generated enum, so a status the document adds to this
/// operation stops the build here; a new `rest::Error` **class** still falls through to
/// [`wire_error`]'s catch-all.
fn fetch_escrow_error(error: rest::Error<rest::FetchEscrowError>) -> RecoveryError {
    if let Some(refusal) = upgrade_required_of(&error) {
        return RecoveryError::UpgradeRequired(Box::new(refusal));
    }
    match error {
        rest::Error::Api(response) => match response.into_inner() {
            rest::FetchEscrowError::Status404(_) => RecoveryError::NotEnrolled,
            // The protocol gate's malformed-handshake answer (issue #404): a read is admitted at
            // any grammatical protocol date, so the only `400` this operation renders is a
            // request whose handshake headers did not parse. Unreachable from this client — the
            // transport always sends the build's own — and carried with its code rather than
            // swallowed, so a caller that localizes codes still has the server's.
            rest::FetchEscrowError::Status400(problem) => RecoveryError::Malformed {
                code: Some(problem.code.clone()),
                detail: detail(&problem),
            },
            rest::FetchEscrowError::Status401(problem)
            | rest::FetchEscrowError::Status403(problem) => refused(&problem),
            // `429` is the account's fetch budget: like an outage, the same call works later.
            rest::FetchEscrowError::Status429(problem)
            | rest::FetchEscrowError::Status503(problem) => unavailable(&problem),
            // Declared by the transport backstop and unreachable on a body-less `GET`; kept
            // honest rather than folded into a class it does not belong to.
            rest::FetchEscrowError::Status413(problem) => RecoveryError::Unexpected {
                status: 413,
                code: Some(problem.code.clone()),
            },
        },
        other => wire_error(&other),
    }
}

/// Map a `PUT /v1/auth/escrow` refusal onto its typed variant.
fn store_escrow_error(error: rest::Error<rest::StoreEscrowError>) -> RecoveryError {
    if let Some(refusal) = upgrade_required_of(&error) {
        return RecoveryError::UpgradeRequired(Box::new(refusal));
    }
    match error {
        rest::Error::Api(response) => match response.into_inner() {
            // `400` and `415` are the same answer to the caller: these bytes are not an
            // escrow, and sending them again will not help.
            rest::StoreEscrowError::Status400(problem)
            | rest::StoreEscrowError::Status415(problem) => RecoveryError::Malformed {
                code: Some(problem.code.clone()),
                detail: detail(&problem),
            },
            // Unreachable: every `426` is taken as `UpgradeRequired` above. Kept because the
            // generated enum is matched exhaustively.
            rest::StoreEscrowError::Status426(problem) => RecoveryError::Unexpected {
                status: 426,
                code: Some(problem.code.clone()),
            },
            rest::StoreEscrowError::Status403(problem) => forbidden_store(&problem),
            rest::StoreEscrowError::Status401(problem) => refused(&problem),
            rest::StoreEscrowError::Status409(problem) => {
                conflict(&problem.code, problem.detail.as_deref())
            }
            // A write that reached the server as TLS early data: re-sent later, it lands.
            rest::StoreEscrowError::Status425(problem)
            | rest::StoreEscrowError::Status503(problem) => unavailable(&problem),
            // The body-size backstop carries no problem body at all, so there is no code to
            // carry and this client does not invent one. Every other code in this module is
            // the server's own, and a code minted here would assert that the server said
            // something it did not — a client localizing it would be reading the SDK's guess
            // as the server's judgement. The English detail says what happened instead; the
            // variant already says "these bytes will not do, do not resend them".
            rest::StoreEscrowError::Status413(problem) => RecoveryError::Malformed {
                code: Some(problem.code.clone()),
                detail: "the escrow blob exceeds the server's request-body limit".to_owned(),
            },
        },
        other => wire_error(&other),
    }
}

/// Map a `GET /v1/auth/escrow/status` refusal onto its typed variant: the escrow fetch's table,
/// with no budget.
fn escrow_status_error(error: rest::Error<rest::EscrowStatusError>) -> RecoveryError {
    if let Some(refusal) = upgrade_required_of(&error) {
        return RecoveryError::UpgradeRequired(Box::new(refusal));
    }
    match error {
        rest::Error::Api(response) => match response.into_inner() {
            rest::EscrowStatusError::Status404(_) => RecoveryError::NotEnrolled,
            rest::EscrowStatusError::Status400(problem) => RecoveryError::Malformed {
                code: Some(problem.code.clone()),
                detail: detail(&problem),
            },
            rest::EscrowStatusError::Status401(problem)
            | rest::EscrowStatusError::Status403(problem) => refused(&problem),
            rest::EscrowStatusError::Status503(problem) => unavailable(&problem),
            rest::EscrowStatusError::Status413(problem) => RecoveryError::Unexpected {
                status: 413,
                code: Some(problem.code.clone()),
            },
        },
        other => wire_error(&other),
    }
}

/// Read one revision of the status: what a device compares, and an RFC 3339 `stored_at`.
fn read_revision(
    generation: u64,
    stored_at: &str,
    digest: String,
    signed_by: String,
) -> Result<EscrowRevision, RecoveryError> {
    Ok(EscrowRevision {
        stored_at: stored_instant(stored_at, "escrow")?,
        seen: SeenEscrow { generation, digest },
        signed_by,
    })
}

/// Read the recovery key of a status: standard base64 of its canonical CBOR.
fn read_anchor(encoded: &str) -> Result<RecoveryAnchor, RecoveryError> {
    let unreadable =
        |error: String| RecoveryError::InvalidResponse(format!("the recovery key: {error}"));
    let bytes = BASE64_STANDARD
        .decode(encoded)
        .map_err(|error| unreadable(error.to_string()))?;
    capsule_core::cbor::from_slice(&bytes).map_err(|error| unreadable(error.to_string()))
}

/// Read one entry of the album key listing: a UUID album id, a standard-base64 blob and an
/// RFC 3339 `stored_at`, or [`RecoveryError::InvalidResponse`] naming the one that is not.
fn read_escrowed_album_keys(
    entry: rest::types::EscrowedAlbumKeys,
) -> Result<EscrowedAlbumKeys, RecoveryError> {
    let album_id = Uuid::parse_str(&entry.album_id).map_err(|error| {
        RecoveryError::InvalidResponse(format!(
            "album id {:?} is not a UUID: {error}",
            entry.album_id
        ))
    })?;
    let blob = BASE64_STANDARD.decode(&entry.blob).map_err(|error| {
        RecoveryError::InvalidResponse(format!(
            "album {album_id}'s key escrow is not standard base64: {error}"
        ))
    })?;
    let stored_at = stored_instant(&entry.stored_at, "album key escrow")?;
    // One stored before stores were signed is the sealed keys alone.
    let (blob, generation) = match AlbumEscrow::from_bytes(&blob) {
        Ok(escrow) => (escrow.sealed, escrow.generation),
        Err(_) => (blob, 0),
    };
    Ok(EscrowedAlbumKeys {
        album_id,
        blob,
        generation,
        stored_at,
    })
}

/// Map a `PUT /v1/auth/escrow/albums/{album_id}` refusal onto its typed variant — the escrow
/// store's table, status for status.
fn store_album_keys_error(error: rest::Error<rest::StoreAlbumKeysError>) -> RecoveryError {
    if let Some(refusal) = upgrade_required_of(&error) {
        return RecoveryError::UpgradeRequired(Box::new(refusal));
    }
    match error {
        rest::Error::Api(response) => match response.into_inner() {
            rest::StoreAlbumKeysError::Status400(problem)
            | rest::StoreAlbumKeysError::Status415(problem) => RecoveryError::Malformed {
                code: Some(problem.code.clone()),
                detail: detail(&problem),
            },
            // Unreachable: every `426` is taken as `UpgradeRequired` above.
            rest::StoreAlbumKeysError::Status426(problem) => RecoveryError::Unexpected {
                status: 426,
                code: Some(problem.code.clone()),
            },
            rest::StoreAlbumKeysError::Status409(problem)
                if problem.code == error_codes::ESCROW_GENERATION_CONFLICT =>
            {
                conflict(&problem.code, problem.detail.as_deref())
            }
            rest::StoreAlbumKeysError::Status409(problem) => RecoveryError::AlbumKeysFull {
                code: Some(problem.code.clone()),
                detail: detail(&problem),
            },
            rest::StoreAlbumKeysError::Status403(problem) => forbidden_store(&problem),
            rest::StoreAlbumKeysError::Status401(problem) => refused(&problem),
            rest::StoreAlbumKeysError::Status425(problem)
            | rest::StoreAlbumKeysError::Status503(problem) => unavailable(&problem),
            rest::StoreAlbumKeysError::Status413(problem) => RecoveryError::Malformed {
                code: Some(problem.code.clone()),
                detail: "the album key escrow exceeds the server's request-body limit".to_owned(),
            },
        },
        other => wire_error(&other),
    }
}

/// Map a `GET /v1/auth/escrow/albums` refusal onto its typed variant: the escrow fetch's table,
/// with no `404` — an account with no album escrowed lists none.
fn list_album_keys_error(error: rest::Error<rest::ListAlbumKeysError>) -> RecoveryError {
    if let Some(refusal) = upgrade_required_of(&error) {
        return RecoveryError::UpgradeRequired(Box::new(refusal));
    }
    match error {
        rest::Error::Api(response) => match response.into_inner() {
            rest::ListAlbumKeysError::Status400(problem) => RecoveryError::Malformed {
                code: Some(problem.code.clone()),
                detail: detail(&problem),
            },
            rest::ListAlbumKeysError::Status401(problem)
            | rest::ListAlbumKeysError::Status403(problem) => refused(&problem),
            rest::ListAlbumKeysError::Status503(problem) => unavailable(&problem),
            rest::ListAlbumKeysError::Status413(problem) => RecoveryError::Unexpected {
                status: 413,
                code: Some(problem.code.clone()),
            },
        },
        other => wire_error(&other),
    }
}

/// Read a success answer's `stored_at`, which the server renders as RFC 3339.
///
/// The server *did* answer `200`, so the blob may well be stored; an unreadable instant is the
/// answer being unreadable, which is [`RecoveryError::InvalidResponse`] rather than a refusal.
fn stored_instant(stored_at: &str, what: &str) -> Result<Timestamp, RecoveryError> {
    stored_at.parse::<Timestamp>().map_err(|error| {
        tracing::warn!(
            %stored_at,
            %error,
            what,
            "stored, but the server's stored_at is not an RFC 3339 instant"
        );
        RecoveryError::InvalidResponse(format!(
            "stored_at {stored_at:?} is not an RFC 3339 instant: {error}"
        ))
    })
}

/// A refused credential, carrying the problem body's stable code. `CodedProblem.code` is a
/// required member, so a refusal that parsed always has one.
fn refused(problem: &rest::types::CodedProblem) -> RecoveryError {
    RecoveryError::Unauthorized {
        code: Some(problem.code.clone()),
        detail: detail(problem),
    }
}

/// A store's `403`: the account's keys did not sign it, or else the credential is refused.
fn forbidden_store(problem: &rest::types::CodedProblem) -> RecoveryError {
    if problem.code == error_codes::ESCROW_PROOF_INVALID {
        RecoveryError::Unproven {
            code: problem.code.clone(),
            detail: detail(problem),
        }
    } else {
        refused(problem)
    }
}

/// The slot moved on since this device read it.
fn conflict(code: &str, detail: Option<&str>) -> RecoveryError {
    RecoveryError::GenerationConflict {
        code: code.to_owned(),
        detail: detail.unwrap_or(code).to_owned(),
    }
}

/// The store could not answer — transient, and the caller's cadence retries.
fn unavailable(problem: &rest::types::CodedProblem) -> RecoveryError {
    RecoveryError::Unavailable {
        code: Some(problem.code.clone()),
        detail: detail(problem),
    }
}

/// The problem body's English detail, or its code when the server sent no detail.
fn detail(problem: &rest::types::CodedProblem) -> String {
    problem
        .detail
        .clone()
        .unwrap_or_else(|| problem.code.clone())
}

/// Map the generated client's non-`Api` taxonomy classes: an undocumented status keeps its
/// number, and everything else is a wire failure with its source chain preserved.
fn wire_error<E>(error: &rest::Error<E>) -> RecoveryError
where
    E: std::error::Error + 'static,
{
    match error {
        rest::Error::UnexpectedStatus { status, .. } => RecoveryError::Unexpected {
            status: status.as_u16(),
            code: None,
        },
        // Reading `RequestConstruction` as an auth failure by class alone would report every
        // request the runtime could not assemble as "sign in again"; the shared classifier
        // reads the source instead, so only a dead session is one.
        rest::Error::RequestConstruction(_) if is_token_failure(error) => {
            RecoveryError::Unauthorized {
                code: None,
                detail: describe_error(error),
            }
        }
        // A *declared* refusal whose body was not the coded problem the document promises.
        // Deliberately a wire failure and not [`RecoveryError::NotEnrolled`], even though an
        // uncoded `404` is its commonest shape: reading any `404` as "this account has
        // escrowed nothing" is exactly what let a wrong route look like an empty escrow for a
        // whole slice. An intermediary answering `404 text/html` is a broken path, not an
        // enrollment state.
        rest::Error::Decode { path, .. } => RecoveryError::Transport(format!(
            "the escrow endpoint answered a refusal this client could not parse ({path})"
        )),
        other => RecoveryError::Transport(describe_error(other)),
    }
}

#[cfg(test)]
mod tests;

//! uniffi bindings: an async-capable wrapper over the SDK's user-flow primitives, so iOS/macOS
//! (Swift), Android (Kotlin), and Linux consumers call
//! one SDK instead of reimplementing login/upload/sync flows.
//!
//! # Surface
//!
//! [`FfiCapsuleClient`] is the unauthenticated entry point (auth + upload endpoints
//! and the protocol pin). [`FfiCapsuleClient::login`]/[`register`](crate::ffi::FfiCapsuleClient::register)
//! return an [`FfiSession`] **handle** — an opaque object that owns the token store
//! internally. Every subsequent call ([`upload`](crate::ffi::FfiSession::upload),
//! [`push_asset`](crate::ffi::FfiSession::push_asset),
//! [`push_assets`](crate::ffi::FfiSession::push_assets),
//! [`upload_status`](crate::ffi::FfiSession::upload_status),
//! [`fetch_blob_to_path`](crate::ffi::FfiSession::fetch_blob_to_path),
//! [`apply_lifecycle_op`](crate::ffi::FfiSession::apply_lifecycle_op),
//! [`deliver_purge`](crate::ffi::FfiSession::deliver_purge),
//! [`deliver_lifecycle_at_hash`](crate::ffi::FfiSession::deliver_lifecycle_at_hash),
//! [`sync_pull`](crate::ffi::FfiSession::sync_pull),
//! [`logout`](crate::ffi::FfiSession::logout)) rides that handle, and
//! [`transfer_events`](crate::ffi::FfiSession::transfer_events) subscribes to the step-by-step
//! progress of the uploads and fetches it drives. **Tokens never cross the FFI
//! boundary raw**: the SDK session store injects and auto-refreshes the bearer
//! behind the handle, so foreign code never sees access/refresh token material.
//!
//! [`FfiCapsuleClient`]: crate::ffi::FfiCapsuleClient
//! [`FfiCapsuleClient::login`]: crate::ffi::FfiCapsuleClient::login
//! [`FfiSession`]: crate::ffi::FfiSession
//!
//! # Async
//!
//! The flows are inherently networked, so the exported methods are `async fn` under
//! `#[uniffi::export(async_runtime = "tokio")]`: uniffi drives the returned future on
//! the tokio runtime `reqwest`/`tonic` require, and foreign callers see idiomatic
//! `suspend` (Kotlin) / `async` (Swift) functions. The Rust methods stay plain
//! `async fn`, so the in-crate smoke exercises them with a direct `.await`.
//!
//! # Types
//!
//! Following `capsule-core`'s FFI philosophy, the surface is deliberately minimal:
//! ids/hashes/paths cross as `String`, blobs/manifests/cursors as `bytes`, and the
//! rich SDK enums/records are flattened into `Ffi*` mirrors so the Rust API stays
//! free to evolve behind the boundary. Errors carry the stable `error.*` catalog
//! `code` (which clients localize) plus the English `detail` (which stays
//! English) — mirroring the server's `{ error, code }` contract. The field is `detail`, not
//! `message`, because uniffi turns each variant into a Kotlin `Throwable` subclass whose own
//! `message` property a `val message` field would clash with.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use capsule_core::crypto::escrow_write::RootEscrow;
use capsule_library::import::UploadPolicy;
use capsule_library::lifecycle::{LifecycleError, UploadBundle};
use secrecy::{ExposeSecret as _, SecretString};

use crate::auth::{AuthClient, AuthError, LoginOutcome, Session};
use crate::client::absent_unless;
use crate::directory::{DirectoryClient, DirectoryError};
use crate::events::TransferEvents;
use crate::fetch::{FetchError, HttpBlobSource, RangedFetcher};
use crate::net::admission::{Admission, AdmissionPolicy, RequestClass, as_class};
use crate::net::path::{GenerationPool, PathMonitor, PathSample};
use crate::push::custody::{self, SealedEscrows, ServerKeysError};
use crate::push::{
    self, AssetPushReport, LaneBundle, LanePush, PUSH_BATCH_BUNDLES, PUSH_BYTE_BUDGET, PushError,
    PushedBlob, push_lanes,
};
use crate::recovery::{EscrowStanding, EscrowStored, RecoveryClient, RecoveryError};
use crate::rest::Nullable;
use crate::staged::{HeldBlobs, TierSessionOutcome, run_under_path};
use crate::sync::position::{Pulled, SyncPosition};
use crate::sync::reannounce::{ReannounceOutcome, listed_heads, reannounce_behind};
use crate::sync::{BlobManifest, BlobRef, ChangeKind, FeedEntry, SyncConsumer, SyncError};
use crate::upload::queue::{LaneWindows, ServerKey};
use crate::upload::{
    BlobRole, CreateUploadRequest, HeadInfo, ManifestEnvelope, UploadClient, UploadError,
    UploadOutcome, UploadTransport,
};
use crate::verify::{StorageVerifyClient, VerifyTransport};

/// The `capsule-core`-facing workspace verbs: enroll/open, albums, seal + import,
/// verify, sync-apply, escrow minting, the signed device directory, and labels and regions. Separated from the
/// networked client/session surface below because it is the half that touches no transport.
mod workspace;

pub use workspace::{
    FfiAlbum, FfiAssetFacts, FfiAssetMetadata, FfiClientBuild, FfiDeviceTier, FfiFeedDrain,
    FfiHardwareKeyAgreement, FfiHardwareSigner, FfiHardwareSignerError, FfiLabelRefusal,
    FfiLabelTarget, FfiOpenedOriginal, FfiPurgeOutcome, FfiRegion, FfiRegionShape,
    FfiSyncApplyOutcome, FfiSyncEntry, FfiSyncHead, FfiTrashEntry, FfiTrashRefusal, FfiUploadBlob,
    FfiVerifyOutcome, FfiWorkspace, p256_hardware_dek_round_trip,
};

/// The cull verbs on [`FfiWorkspace`]: flag an asset or a stack, read a stack's derived state,
/// list by flag, list stack membership, and the reject sweep. Its own module because culling is one workflow with one
/// destructive step, and reads better as a unit than as another section of `workspace`.
mod culling;

pub use culling::{FfiCullFlag, FfiStackCullState, FfiStackMember};

/// The transfer event stream: the flattened mirror of `crate::events` and the subscription a
/// real-time transfer view polls. Separated because it is the one surface that is a stream
/// rather than a call.
mod events;
mod import_events;

/// What may spend the user's data: the policy, the questions and the waiting work.
mod admission;
mod info;

pub use admission::{
    FfiAdmissionRow, FfiAdmissionRule, FfiApprovalAnswer, FfiApprovalRequired,
    FfiApprovalSubscription, FfiCostClass, FfiHeldReason, FfiOriginalFetch, FfiRequestClass,
    FfiWaitingWork,
};
pub use events::{
    FfiRetryReason, FfiStampedTransferEvent, FfiTransferEvent, FfiTransferFeedItem,
    FfiTransferSubscription,
};
pub use import_events::{FfiImportFeedItem, FfiImportStage, FfiImportSubscription};
pub use info::{FfiLength, FfiLengthUnit, length_in_region};

/// The local-alert surface: the shared `capsule_core::notify` predicate, flattened.
/// Separated from both blocks above because it touches neither a transport nor a workspace —
/// it is a pure function of caller-supplied device state, and the two free exports say so.
mod notify;

pub use notify::{
    FfiAlert, FfiAlertClass, FfiAlertSeverity, FfiClassDeadline, FfiNotifyInput, FfiQuotaAdvisory,
    evaluate_alerts, next_alert_deadline, pre_arm_deadlines,
};

/// The developer page: what a session is doing, as lines and as a text report.
mod diagnostics;

pub use diagnostics::{FfiDiagnosticsRow, FfiDiagnosticsSnapshot};

/// The path snapshot an app's OS listeners report, flattened, and what a finished push tells
/// the adverse detector. Separated because it is the session's one input that is device state
/// rather than a request.
mod path;

pub use path::{FfiPathCost, FfiPathInterface, FfiPathSnapshot, FfiPowerState, FfiThermalState};

/// Place names: the offline geocoder and its datasets as one object, and the workspace verbs that
/// name a library's places and read one back.
mod places;

pub use places::{
    FfiNamingProgress, FfiPlaceCredit, FfiPlaceName, FfiPlaces, FfiPlacesError, FfiPlacesFailure,
    FfiPlacesFetchObserver, FfiPlacesPlan,
};

/// The render ladder: the one order every app renders by, and the embedded-preview read that
/// feeds it. Separated for the reason `notify` is: pure functions of caller-supplied state.
mod ladder;

pub use ladder::{
    FfiEmbeddedPreview, FfiLocalHoldings, FfiNextStep, FfiRenderRequest, FfiRenderStep,
    FfiRendition, FfiRepresentation, FfiRungSource, embedded_preview, render_step,
};

/// Lifecycle ops from an app: a signed `delete` or `trash-restore` record, judged at the
/// boundary and sent to its album's ops surface, and a purge's delivery from the chain the
/// workspace kept. Separated because it is the one surface where a workspace record meets the
/// network, and where the rule that holds a delete until its create is indexed lives.
mod ops;

pub use ops::{FfiLifecycleOpOutcome, MAX_OP_RECORD_BYTES};

// ─── Errors ──────────────────────────────────────────────────────────────────

/// Every failure the FFI flows can surface, flattened by originating layer. Each
/// variant carries the stable `error.*` catalog `code` (when one applies — clients
/// localize it) and the English `detail` (stays English), mirroring the
/// SDK's `{ error, code }` contract so foreign apps switch on the code, never a
/// bare HTTP status.
#[derive(Debug, Clone, thiserror::Error, uniffi::Error)]
pub enum FfiError {
    /// An authentication flow (login/register/refresh/logout) failed.
    #[error("authentication failed ({code:?}): {detail}")]
    Auth {
        /// Stable `error.*` catalog code, when the SDK mapped one.
        code: Option<String>,
        /// English detail (developer/log message).
        detail: String,
    },
    /// An upload flow (create/transfer/status) failed.
    #[error("upload failed ({code:?}): {detail}")]
    Upload {
        /// Stable `error.*` catalog code, when the server supplied one.
        code: Option<String>,
        /// English detail (developer/log message).
        detail: String,
    },
    /// A sync flow (pull/reconcile) failed.
    #[error("sync failed ({code:?}): {detail}")]
    Sync {
        /// Stable `error.*` catalog code, when one applies.
        code: Option<String>,
        /// English detail (developer/log message).
        detail: String,
    },
    /// A local workspace operation failed — opening the library, sealing an asset, reading a
    /// managed asset. This is the *workspace* failing, never an entry being refused: a refused
    /// sync entry is a [`FfiSyncApplyOutcome::Quarantined`] verdict, not an error.
    #[error("workspace error: {detail}")]
    Workspace {
        /// English detail (developer/log message).
        detail: String,
    },
    /// A label or region edit was refused before anything was written: its target does not
    /// exist, the label rule refused the label, or the shape broke the normalized-coordinate
    /// contract. `refusal` says which, so an editor shows the reason rather than parsing
    /// `detail`.
    #[error("label edit refused ({refusal:?}): {detail}")]
    Label {
        /// Why the edit was refused.
        refusal: FfiLabelRefusal,
        /// English detail (developer/log message).
        detail: String,
    },
    /// A trash verb (delete, restore, purge) was refused before anything was written: the asset
    /// is unknown, not in the trash, or past its signed retention window. `refusal` says which.
    #[error("trash verb refused ({refusal:?}): {detail}")]
    Trash {
        /// Why the verb was refused.
        refusal: FfiTrashRefusal,
        /// Stable `error.*` catalog code, when one applies: `error.upload.retention_elapsed`
        /// for [`FfiTrashRefusal::RetentionElapsed`], the code the server answers the same
        /// refusal with.
        code: Option<String>,
        /// The signed retention floor (RFC 3339) a refused restore came too late for.
        retention_until: Option<String>,
        /// English detail (developer/log message).
        detail: String,
    },
    /// A master-key escrow flow (store/fetch) failed.
    #[error("escrow failed ({code:?}): {detail}")]
    Escrow {
        /// Stable `error.*` catalog code, when the server supplied one — `error.escrow.*`
        /// separates "you have no recovery backup" (a setup prompt) from "we could not read
        /// it" (a retry), which is the whole reason the catalog distinguishes them. A push
        /// that holds an asset back because its album's keys are not escrowed answers
        /// `album_keys_not_escrowed`: the asset is only on this device and not yet recoverable.
        code: Option<String>,
        /// English detail (developer/log message).
        detail: String,
    },
    /// A device-directory flow (publish/fetch) failed.
    #[error("device directory failed ({code:?}): {detail}")]
    Directory {
        /// Stable `error.*` catalog code, when one applies.
        code: Option<String>,
        /// English detail (developer/log message).
        detail: String,
    },
    /// A blob fetch ([`FfiSession::fetch_blob_to_path`]) failed: the blob is gone, still
    /// awaiting its original, refused, did not hash to its content address, or could not be
    /// written locally. Nothing is left at the destination path.
    #[error("blob fetch failed ({code:?}): {detail}")]
    Fetch {
        /// Stable `error.*` catalog code, when one applies (e.g. `error.blob.pending_upload`;
        /// `error.blob.gone` for a blob or record the server will never serve again: a `410`
        /// past a retention window or under a takedown, or a `404`).
        code: Option<String>,
        /// English detail (developer/log message).
        detail: String,
    },
    /// A foreign argument was structurally invalid (e.g. an un-parseable URL) before
    /// any network call.
    #[error("invalid argument: {detail}")]
    InvalidArgument {
        /// What was wrong with the argument.
        detail: String,
    },
}

impl From<LifecycleError> for FfiError {
    fn from(err: LifecycleError) -> Self {
        Self::Workspace {
            detail: err.to_string(),
        }
    }
}

impl From<RecoveryError> for FfiError {
    fn from(err: RecoveryError) -> Self {
        // A refused credential under an escrow call keeps its auth identity so callers can
        // trigger interactive re-authentication, exactly as the upload mapping does. Before
        // the escrow calls moved onto the generated client this arrived as
        // `RecoveryError::Auth`; routing `Unauthorized` here is what stops the move from
        // silently downgrading "sign in again" into "escrow failed".
        if let RecoveryError::Unauthorized { code, detail } = err {
            return Self::Auth { code, detail };
        }
        // A malformed argument is the caller's, not the escrow surface's.
        if let RecoveryError::InvalidBaseUrl { .. } = err {
            return Self::InvalidArgument {
                detail: err.to_string(),
            };
        }
        Self::Escrow {
            code: err.error_code().map(str::to_owned),
            detail: err.to_string(),
        }
    }
}

impl From<DirectoryError> for FfiError {
    fn from(err: DirectoryError) -> Self {
        if let DirectoryError::Auth(auth) = err {
            return auth.into();
        }
        Self::Directory {
            code: err.error_code().map(str::to_string),
            detail: err.to_string(),
        }
    }
}

impl From<AuthError> for FfiError {
    fn from(err: AuthError) -> Self {
        let code = err.error_code().map(str::to_string);
        match &err {
            AuthError::InvalidBaseUrl { .. } => Self::InvalidArgument {
                detail: err.to_string(),
            },
            _ => Self::Auth {
                code,
                detail: err.to_string(),
            },
        }
    }
}

impl From<UploadError> for FfiError {
    fn from(err: UploadError) -> Self {
        // Auth failures under an upload keep their auth identity so callers can
        // trigger interactive re-authentication.
        if let UploadError::Auth(auth) = err {
            return auth.into();
        }
        let code = match &err {
            UploadError::UpgradeRequired { .. } => {
                Some(capsule_i18n::error_codes::PROTOCOL_VERSION_UNSUPPORTED.to_owned())
            }
            _ => err.error_code().map(str::to_owned),
        };
        Self::Upload {
            code,
            detail: err.to_string(),
        }
    }
}

impl From<PushError> for FfiError {
    fn from(err: PushError) -> Self {
        // A transfer failure keeps the upload mapping (and with it the auth identity of a
        // refused credential); everything else a push can say is an upload-flow failure.
        match err {
            PushError::Upload(upload) => return upload.into(),
            PushError::CreateRefused { source, .. } => return (*source).into(),
            _ => {}
        }
        Self::Upload {
            code: err.error_code().map(str::to_string),
            detail: err.to_string(),
        }
    }
}

impl From<ServerKeysError> for FfiError {
    fn from(err: ServerKeysError) -> Self {
        match err {
            ServerKeysError::Fetch(source) => PushError::from(source).into(),
            ServerKeysError::Origin { .. } => Self::InvalidArgument {
                detail: err.to_string(),
            },
            ServerKeysError::Pin(_) => Self::Workspace {
                detail: err.to_string(),
            },
        }
    }
}

impl From<FetchError> for FfiError {
    fn from(err: FetchError) -> Self {
        // A fetch the session could not authorize keeps its auth identity, as the upload and
        // sync mappings do, so the app re-authenticates rather than retrying.
        if let FetchError::Unauthenticated { code, message } = err {
            return Self::Auth {
                code,
                detail: message,
            };
        }
        Self::Fetch {
            code: err.error_code().map(str::to_string),
            detail: err.to_string(),
        }
    }
}

impl From<crate::sync::HistoryError> for FfiError {
    fn from(err: crate::sync::HistoryError) -> Self {
        match err {
            // The fetch's own mapping, so a refused refresh stays an auth error, with the link
            // that could not be followed named.
            crate::sync::HistoryError::Fetch { hash, source } => match Self::from(source) {
                Self::Fetch { code, detail } => Self::Fetch {
                    code,
                    detail: format!("provenance record {hash}: {detail}"),
                },
                other => other,
            },
            other => Self::Sync {
                code: None,
                detail: other.to_string(),
            },
        }
    }
}

impl From<SyncError> for FfiError {
    fn from(err: SyncError) -> Self {
        if let SyncError::Auth(auth) = err {
            return auth.into();
        }
        let code = err.error_code().map(str::to_string);
        Self::Sync {
            code,
            detail: err.to_string(),
        }
    }
}

// ─── Upload request mirrors ──────────────────────────────────────────────────

/// FFI mirror of [`BlobRole`] (snake_case on the wire, closed enum).
#[derive(uniffi::Enum)]
pub enum FfiBlobRole {
    /// The source asset.
    Original,
    /// A client-generated thumbnail/preview.
    Derivative,
    /// The CBOR metadata document.
    Metadata,
    /// Append-only provenance.
    Provenance,
    /// A library backup artifact.
    Backup,
    /// A derivative tier's signed manifest.
    DerivativeManifest,
}

impl From<FfiBlobRole> for BlobRole {
    fn from(role: FfiBlobRole) -> Self {
        match role {
            FfiBlobRole::Original => Self::Original,
            FfiBlobRole::Derivative => Self::Derivative,
            FfiBlobRole::Metadata => Self::Metadata,
            FfiBlobRole::Provenance => Self::Provenance,
            FfiBlobRole::Backup => Self::Backup,
            FfiBlobRole::DerivativeManifest => Self::DerivativeManifest,
        }
    }
}

impl From<BlobRole> for FfiBlobRole {
    fn from(role: BlobRole) -> Self {
        match role {
            BlobRole::Original => Self::Original,
            BlobRole::Derivative => Self::Derivative,
            BlobRole::Metadata => Self::Metadata,
            BlobRole::Provenance => Self::Provenance,
            BlobRole::Backup => Self::Backup,
            BlobRole::DerivativeManifest => Self::DerivativeManifest,
        }
    }
}

/// FFI mirror of [`ManifestEnvelope`] — the server-visible envelope fields the
/// import pipeline builds and signs; opaque to this layer, carried verbatim.
#[derive(uniffi::Record)]
pub struct FfiManifestEnvelope {
    /// Crypto suite the blob is sealed under.
    pub crypto_suite_id: u16,
    /// Protocol date (`YYYY-MM-DD`).
    pub protocol_version: String,
    /// Optional album this blob belongs to.
    pub album_id: Option<String>,
    /// The asset id this blob belongs to (UUIDv7).
    pub file_id: String,
    /// AMK epoch the blob is sealed under.
    pub amk_version: u32,
    /// Ciphertext content hash, lowercase hex.
    pub ciphertext_hash: String,
    /// Plaintext size in bytes.
    pub plaintext_size: u64,
    /// STREAM plaintext chunk size.
    pub chunk_size: u32,
    /// `derived | wrapped`.
    pub key_mode: String,
    /// Hash of the bundle's metadata blob, when known.
    pub metadata_blob_hash: Option<String>,
    /// A derivative blob's role (`thumbnail | preview | embedding`); `None` for every other
    /// blob.
    pub derivative_role: Option<String>,
    /// A derivative blob's format, e.g. `image/jxl`; set exactly when `derivative_role` is.
    pub derivative_format: Option<String>,
    /// The authoring user.
    pub created_by_user: String,
    /// The authoring device.
    pub created_by_device: String,
    /// The exact client build.
    pub client_version: String,
    /// RFC 3339 authoring timestamp.
    pub timestamp: String,
    /// Lifecycle action (`create` for a fresh bundle).
    pub action: String,
    /// Prior provenance hash, for append-only chains.
    pub prior_provenance_hash: Option<String>,
    /// Optional retention floor.
    pub retention_until: Option<String>,
}

impl From<FfiManifestEnvelope> for ManifestEnvelope {
    fn from(env: FfiManifestEnvelope) -> Self {
        Self {
            crypto_suite_id: env.crypto_suite_id,
            protocol_version: env.protocol_version,
            album_id: absent_unless(env.album_id),
            file_id: env.file_id,
            amk_version: env.amk_version,
            ciphertext_hash: env.ciphertext_hash,
            plaintext_size: env.plaintext_size,
            chunk_size: env.chunk_size,
            key_mode: env.key_mode,
            metadata_blob_hash: absent_unless(env.metadata_blob_hash),
            original_blob_hash: Nullable::Absent,
            derivative_role: absent_unless(env.derivative_role),
            derivative_format: absent_unless(env.derivative_format),
            created_by_user: env.created_by_user,
            created_by_device: env.created_by_device,
            client_version: env.client_version,
            timestamp: env.timestamp,
            action: env.action,
            prior_provenance_hash: absent_unless(env.prior_provenance_hash),
            retention_until: absent_unless(env.retention_until),
        }
    }
}

impl From<ManifestEnvelope> for FfiManifestEnvelope {
    fn from(env: ManifestEnvelope) -> Self {
        Self {
            crypto_suite_id: env.crypto_suite_id,
            protocol_version: env.protocol_version,
            album_id: env.album_id.into_option(),
            file_id: env.file_id,
            amk_version: env.amk_version,
            ciphertext_hash: env.ciphertext_hash,
            plaintext_size: env.plaintext_size,
            chunk_size: env.chunk_size,
            key_mode: env.key_mode,
            metadata_blob_hash: env.metadata_blob_hash.into_option(),
            derivative_role: env.derivative_role.into_option(),
            derivative_format: env.derivative_format.into_option(),
            created_by_user: env.created_by_user,
            created_by_device: env.created_by_device,
            client_version: env.client_version,
            timestamp: env.timestamp,
            action: env.action,
            prior_provenance_hash: env.prior_provenance_hash.into_option(),
            retention_until: env.retention_until.into_option(),
        }
    }
}

/// FFI mirror of [`CreateUploadRequest`] — the `POST /upload` body.
#[derive(uniffi::Record)]
pub struct FfiUploadRequest {
    /// Ciphertext size in bytes.
    pub size: u64,
    /// Ciphertext content hash, lowercase hex.
    pub hash: String,
    /// MIME type (closed enum per protocol version).
    pub content_type: String,
    /// Crypto suite the blob is sealed under.
    pub crypto_suite_id: u16,
    /// Protocol date (`YYYY-MM-DD`) this client speaks.
    pub protocol_version: String,
    /// This blob's role in its bundle.
    pub blob_role: FfiBlobRole,
    /// The unencrypted manifest fields the server validates.
    pub manifest_envelope: FfiManifestEnvelope,
    /// Optional album to add the asset to.
    pub album_id: Option<String>,
    /// Optional owner id (defaults to the authenticated uploader).
    pub owner_id: Option<String>,
    /// Album-upgrade intent id (album upgrade ceremony only).
    pub intent_id: Option<String>,
}

impl From<FfiUploadRequest> for CreateUploadRequest {
    fn from(req: FfiUploadRequest) -> Self {
        Self {
            size: req.size,
            hash: req.hash,
            content_type: req.content_type,
            crypto_suite_id: req.crypto_suite_id,
            protocol_version: req.protocol_version,
            blob_role: req.blob_role.into(),
            manifest_envelope: req.manifest_envelope.into(),
            album_id: absent_unless(req.album_id),
            owner_id: absent_unless(req.owner_id),
            intent_id: absent_unless(req.intent_id),
            // The apps have no peering: they upload only what is their own.
            hand_off_id: Nullable::Absent,
        }
    }
}

/// The reverse mapping, so [`FfiWorkspace::upload_blobs`] can hand back exactly what
/// [`FfiSession::upload`] takes. It reuses `capsule_sdk::push`'s envelope projection wholesale
/// — the invariant-15 per-blob `ciphertext_hash` rule has one implementation, in `push`, and
/// this is a shape conversion over its output.
impl From<CreateUploadRequest> for FfiUploadRequest {
    fn from(req: CreateUploadRequest) -> Self {
        Self {
            size: req.size,
            hash: req.hash,
            content_type: req.content_type,
            crypto_suite_id: req.crypto_suite_id,
            protocol_version: req.protocol_version,
            blob_role: req.blob_role.into(),
            manifest_envelope: req.manifest_envelope.into(),
            album_id: req.album_id.into_option(),
            owner_id: req.owner_id.into_option(),
            intent_id: req.intent_id.into_option(),
        }
    }
}

// ─── Upload outcome / status mirrors ─────────────────────────────────────────

/// FFI mirror of [`UploadOutcome`] — how a full upload resolved.
#[derive(uniffi::Enum)]
pub enum FfiUploadOutcome {
    /// Every declared byte transferred; the server has begun finalization.
    Completed {
        /// The session driven to completion.
        session_id: String,
    },
    /// The blob was already stored server-side (the `duplicate_blob` → merge path).
    AlreadyStored {
        /// The existing asset the caller merges onto.
        asset_ref: String,
    },
}

impl From<UploadOutcome> for FfiUploadOutcome {
    fn from(outcome: UploadOutcome) -> Self {
        match outcome {
            UploadOutcome::Completed { session_id } => Self::Completed { session_id },
            UploadOutcome::AlreadyStored { asset_ref } => Self::AlreadyStored { asset_ref },
        }
    }
}

/// FFI mirror of [`HeadInfo`] — the `HEAD /upload/{id}` resumption/status primitive.
#[derive(uniffi::Record)]
pub struct FfiUploadStatus {
    /// Next expected byte (authoritative received-byte count).
    pub offset: u64,
    /// Declared total size, when known.
    pub total_size: Option<u64>,
    /// Session state (`X-Capsule-Upload-Status`).
    pub status: String,
}

impl From<HeadInfo> for FfiUploadStatus {
    fn from(info: HeadInfo) -> Self {
        Self {
            offset: info.offset,
            total_size: info.total_size,
            status: info.status,
        }
    }
}

// ─── Push report mirrors ─────────────────────────────────────────────────────

/// How one blob of a pushed asset resolved — FFI mirror of [`PushedBlob`].
#[derive(uniffi::Record)]
pub struct FfiPushedBlob {
    /// The ladder tier the blob occupies (`index` / `preview` / `original`), the vocabulary
    /// [`FfiUploadBlob::tier`] uses.
    pub tier: String,
    /// The blob's content address (lowercase hex).
    pub hash: String,
    /// Whether it transferred or merged onto a blob the server already held.
    pub outcome: FfiUploadOutcome,
}

impl From<PushedBlob> for FfiPushedBlob {
    fn from(blob: PushedBlob) -> Self {
        Self {
            tier: workspace::tier_name(blob.tier),
            hash: blob.hash,
            outcome: match blob.outcome {
                TierSessionOutcome::Uploaded { session_id } => {
                    FfiUploadOutcome::Completed { session_id }
                }
                TierSessionOutcome::AlreadyStored { asset_ref } => {
                    FfiUploadOutcome::AlreadyStored { asset_ref }
                }
            },
        }
    }
}

/// What [`FfiSession::push_asset`] did — FFI mirror of [`AssetPushReport`].
#[derive(uniffi::Record)]
pub struct FfiPushReport {
    /// The asset id (UUID string).
    pub asset_id: String,
    /// Every blob whose session was opened, in ladder order.
    pub pushed: Vec<FfiPushedBlob>,
    /// Total bytes handed to the upload client, the original included.
    pub bytes: u64,
    /// Blobs the reported path held back ([`FfiSession::set_path`]): push the asset again once
    /// the path allows them. Zero when the whole ladder ran.
    pub deferred: u32,
}

impl From<AssetPushReport> for FfiPushReport {
    fn from(report: AssetPushReport) -> Self {
        Self {
            asset_id: report.asset_id,
            pushed: report.pushed.into_iter().map(FfiPushedBlob::from).collect(),
            bytes: report.bytes,
            deferred: u32::try_from(report.deferred).unwrap_or(u32::MAX),
        }
    }
}

/// How one asset of an [`FfiSession::push_assets`] call ended.
#[derive(uniffi::Enum)]
pub enum FfiPushAssetResult {
    /// The asset's admitted ladder ran: what [`FfiSession::push_asset`] would have returned.
    Pushed {
        /// What the push did, the asset id included.
        report: FfiPushReport,
    },
    /// The asset did not push: the error [`FfiSession::push_asset`] would have failed with.
    /// It stays local, and pushing it again is safe.
    Failed {
        /// The asset id, as the caller passed it.
        asset_id: String,
        /// Why the asset did not push.
        error: FfiError,
    },
}

// ─── Sync mirrors ────────────────────────────────────────────────────────────

/// FFI mirror of [`ChangeKind`].
#[derive(uniffi::Enum)]
pub enum FfiChangeKind {
    /// A new asset became visible in the album.
    Created,
    /// An existing asset advanced — new metadata, new bytes, or a restore.
    Updated,
    /// The asset was tombstoned.
    Deleted,
}

impl From<ChangeKind> for FfiChangeKind {
    fn from(kind: ChangeKind) -> Self {
        match kind {
            ChangeKind::Created => Self::Created,
            ChangeKind::Updated => Self::Updated,
            ChangeKind::Deleted => Self::Deleted,
        }
    }
}

/// FFI mirror of [`BlobRef`] — a blob's content address and role.
#[derive(uniffi::Record)]
pub struct FfiBlobRef {
    /// Ciphertext content address (lowercase hex).
    pub ciphertext_hash: String,
    /// `original | metadata | derivative | provenance`.
    pub role: String,
    /// Ciphertext size in bytes.
    pub size: u64,
}

impl From<BlobRef> for FfiBlobRef {
    fn from(blob: BlobRef) -> Self {
        Self {
            ciphertext_hash: blob.ciphertext_hash,
            role: blob.role,
            size: blob.size,
        }
    }
}

/// FFI mirror of [`BlobManifest`] — an asset's blobs by role.
#[derive(uniffi::Record)]
pub struct FfiBlobManifest {
    /// The original ciphertext blob, when this entry carries one.
    pub original: Option<FfiBlobRef>,
    /// Derivative / metadata / provenance blobs.
    pub derivatives: Vec<FfiBlobRef>,
}

impl From<BlobManifest> for FfiBlobManifest {
    fn from(manifest: BlobManifest) -> Self {
        Self {
            original: manifest.original.map(FfiBlobRef::from),
            derivatives: manifest
                .derivatives
                .into_iter()
                .map(FfiBlobRef::from)
                .collect(),
        }
    }
}

/// FFI mirror of [`HistorySources`](crate::sync::HistorySources): the blobs adopting an asset
/// from its fetched history needs beyond its records.
#[derive(uniffi::Record)]
pub struct FfiHistorySources {
    /// The asset's live metadata blob's content address (lowercase hex), for
    /// [`FfiSession::fetch_metadata_blob`]; its bytes are the [`FfiSyncHead::metadata_blob`]
    /// [`FfiWorkspace::open_synced_history`] takes.
    pub metadata_blob_hash: String,
    /// The original the head commits to, role `original`, sized for
    /// [`FfiSession::fetch_blob_to_path`]; that file is the `ciphertext_path`
    /// [`FfiWorkspace::open_synced_history`] takes.
    pub original: FfiBlobRef,
}

impl From<crate::sync::HistorySources> for FfiHistorySources {
    fn from(sources: crate::sync::HistorySources) -> Self {
        Self {
            metadata_blob_hash: sources.metadata_blob_hash.to_hex(),
            original: FfiBlobRef {
                ciphertext_hash: sources.original_hash.to_hex(),
                role: "original".to_owned(),
                size: sources.original_size,
            },
        }
    }
}

/// **Name what adopting an asset from its history fetches**: the live metadata blob and the
/// original, read off the asset's latest record `manifest_cbor` (a feed entry's) and `history`,
/// the records before it that [`FfiSession::fetch_provenance_history`] returned.
///
/// An album page — the one a writer member's device reads — serves a `delete` with no metadata
/// blob and no blob, so a device that first sees the asset there has only its records. The live
/// metadata blob is the newest record that binds one, and the delete commits to the original;
/// the server serves both to the asset's readers until its retention window closes. Fetch them
/// with [`FfiSession::fetch_metadata_blob`] and [`FfiSession::fetch_blob_to_path`], set the
/// entry's `metadata_blob` to the first, and hand the second to
/// [`FfiWorkspace::open_synced_history`]: the asset is held in this device's trash and its
/// `trash-restore` can be signed. An entry that names its metadata blob (the owner's own feed)
/// agrees with this answer.
///
/// Pure and offline. Nothing is trusted for being named: the adoption binds the metadata blob and
/// the original to the records, and refuses what does not.
///
/// # Errors
///
/// [`FfiError::Sync`] when a record does not decode or none binds a metadata blob.
#[uniffi::export]
pub fn synced_history_sources(
    manifest_cbor: Vec<u8>,
    history: Vec<Vec<u8>>,
) -> Result<FfiHistorySources, FfiError> {
    Ok(crate::sync::history_sources(&manifest_cbor, &history)?.into())
}

/// **Whether a tombstone's retention window had closed** at `changed_at` (RFC 3339, a feed
/// entry's own): `manifest_cbor` is a `delete` record that asks for no time after the server
/// received it. The server counts the window from then, not from the date in the record.
///
/// A device that first sees an asset at an album page's tombstone reads this before it calls
/// [`FfiSession::fetch_provenance_history`]: once the window has closed the server refuses the
/// asset's records and bytes to its readers, so there is nothing left to adopt, and passing the
/// entry loses nothing. A record that is not a `delete`, or a `delete` whose window is absent or
/// unreadable, answers `false`.
///
/// Pure and offline.
///
/// # Errors
///
/// [`FfiError::InvalidArgument`] when `changed_at` is not an RFC 3339 instant;
/// [`FfiError::Sync`] when `manifest_cbor` does not decode.
#[uniffi::export]
pub fn synced_retention_closed(
    manifest_cbor: Vec<u8>,
    changed_at: String,
) -> Result<bool, FfiError> {
    let at = changed_at
        .parse::<jiff::Timestamp>()
        .map_err(|error| FfiError::InvalidArgument {
            detail: format!("changed_at {changed_at:?} is not an RFC 3339 instant: {error}"),
        })?;
    Ok(crate::sync::retention_closed(&manifest_cbor, at)?)
}

/// FFI mirror of [`FeedEntry`] — one decoded sync feed entry. Ids/manifest/metadata
/// cross as opaque bytes.
#[derive(uniffi::Record)]
pub struct FfiFeedEntry {
    /// The album this entry belongs to.
    pub album_id: Vec<u8>,
    /// Per-album, strictly-increasing anti-rewind high-water mark.
    pub sync_seq: u64,
    /// The album protocol pin (`YYYY-MM-DD`).
    pub protocol_version: String,
    /// What changed.
    pub kind: FfiChangeKind,
    /// The asset id.
    pub asset_id: Vec<u8>,
    /// The signed `AssetManifest` as opaque canonical CBOR.
    pub manifest_cbor: Vec<u8>,
    /// The encrypted metadata blob's content address, as UTF-8 bytes. On a delete in trash, the
    /// asset's live metadata blob, which a restore needs; empty for a purged delete.
    pub metadata_blob: Vec<u8>,
    /// Content addresses of the asset's blobs by role. On a delete in trash, only its original;
    /// none for a purged delete.
    pub blobs: FfiBlobManifest,
    /// Whether the original blob is finalized server-side.
    pub original_held: bool,
    /// When the change happened, RFC 3339, on the server's clock.
    pub changed_at: String,
    /// For a delete in the trash, how long after `changed_at` the server still takes a restore, in
    /// seconds: the window counted from when it received the delete. The deadline a retention sweep
    /// reads ([`FfiFeedDrain::deadlines`]). `None` for one that never closes.
    #[uniffi(default = None)]
    pub retention_secs: Option<u64>,
}

impl From<FeedEntry> for FfiFeedEntry {
    fn from(entry: FeedEntry) -> Self {
        Self {
            album_id: entry.album_id,
            sync_seq: entry.sync_seq,
            protocol_version: entry.protocol_version,
            kind: entry.kind.into(),
            asset_id: entry.asset_id,
            manifest_cbor: entry.manifest_cbor,
            metadata_blob: entry.metadata_blob,
            blobs: entry.blobs.into(),
            original_held: entry.original_held,
            retention_secs: entry.retention_secs,
            changed_at: entry.changed_at,
        }
    }
}

/// FFI mirror of [`Pulled`] — a decoded page and the state to pull the next one from.
#[derive(uniffi::Record)]
pub struct FfiSyncPage {
    /// The changes in this page, in strictly-increasing per-album `sync_seq` order.
    pub entries: Vec<FfiFeedEntry>,
    /// The state to keep once this page is applied, and to hand to the next
    /// [`FfiSession::sync_pull`]. Opaque: the server's cursor, the sync epoch and each album's
    /// high-water mark, which are only ever kept together.
    pub next_state: Vec<u8>,
    /// Whether the server holds changes beyond this page.
    pub has_more: bool,
    /// Whether this page is one of a resync: the server moved the library to a new sync epoch,
    /// so the feed is read again from its start. Nothing held is dropped. An entry whose record
    /// neither is nor descends from the head held for its asset is kept out, and once the feed
    /// ends [`FfiSession::sync_reannounce`] gives the server back what it lost.
    pub resyncing: bool,
}

/// Entries a re-announcement asks for per feed page.
const REANNOUNCE_PAGE_SIZE: u32 = 500;

/// What [`FfiSession::sync_reannounce`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, uniffi::Record)]
pub struct FfiReannounceReport {
    /// Assets re-announced: those the feed did not list, or listed behind the library.
    pub reannounced: u32,
    /// Rows the server restored.
    pub restored: u32,
    /// Rows the server already held.
    pub already_indexed: u32,
    /// Assets whose blobs the server lacks. An upload of them again restores them.
    pub missing_blobs: u32,
    /// Assets the server refused.
    pub refused: u32,
}

/// FFI mirror of [`EscrowStored`] — what [`FfiSession::escrow_put`] did.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiEscrowStored {
    /// When the server accepted the blob, RFC 3339, on the server's clock.
    pub stored_at: String,
    /// Whether this displaced an earlier escrow: `false` is a first enrollment (recovery set
    /// up), `true` a replacement (the previous recovery secret has stopped working).
    pub replaced: bool,
    /// The generation stored.
    pub generation: u64,
    /// The seconds until it takes effect, when it does not at once. The earlier secret works
    /// until then, and the person who has it can stop the change.
    pub effective_in: Option<u64>,
}

/// How the account's escrow stands: what a device compares with what it last saw, and a change
/// that waits.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiEscrowStanding {
    /// The generation in force.
    pub generation: u64,
    /// The hash of the escrow in force, lowercase hex.
    pub digest: String,
    /// When the server accepted it, RFC 3339.
    pub stored_at: String,
    /// Which key authorized it: `recovery`, `identity` or `none`.
    pub signed_by: String,
    /// The seconds until a waiting change takes effect, when there is one. Show it to the person.
    pub change_effective_in: Option<u64>,
}

impl From<EscrowStanding> for FfiEscrowStanding {
    fn from(standing: EscrowStanding) -> Self {
        Self {
            generation: standing.current.seen.generation,
            digest: standing.current.seen.digest,
            stored_at: standing.current.stored_at.to_string(),
            signed_by: standing.current.signed_by,
            change_effective_in: standing.pending.map(|(_, seconds)| seconds),
        }
    }
}

impl From<EscrowStored> for FfiEscrowStored {
    fn from(stored: EscrowStored) -> Self {
        Self {
            stored_at: stored.stored_at.to_string(),
            replaced: stored.replaced,
            generation: stored.generation,
            effective_in: stored.effective_in,
        }
    }
}

// ─── Client (entry point) ────────────────────────────────────────────────────

/// Trust the certificates in the PEM file `pem` for the server at `server_url`, beside the public
/// ones and for no other server: what a server behind a private CA needs. Call it before building
/// that server's [`FfiCapsuleClient`]. Returns how many certificates were added.
///
/// # Errors
///
/// [`FfiError::InvalidArgument`] when the address is not an `https` one or the file holds no
/// usable certificate.
#[uniffi::export]
pub fn trust_server_ca(server_url: String, pem: Vec<u8>) -> Result<u32, FfiError> {
    let added = crate::net::trust::trust_ca(&server_url, &pem).map_err(|error| {
        FfiError::InvalidArgument {
            detail: error.to_string(),
        }
    })?;
    Ok(u32::try_from(added).unwrap_or(u32::MAX))
}

/// The protocol date this build speaks: the core's constant, which every request carries. An app
/// that shows or records the date reads it here and states none itself.
#[uniffi::export]
#[must_use]
pub fn core_protocol_version() -> String {
    capsule_core::crypto::primitives::PROTOCOL_VERSION.to_owned()
}

/// The unauthenticated entry point over the SDK's auth + upload endpoints. Turns
/// credentials into an [`FfiSession`] handle; the endpoints are
/// captured once here and reused by every session this client mints.
#[derive(uniffi::Object)]
pub struct FfiCapsuleClient {
    auth: AuthClient,
    upload_base_url: String,
}

#[uniffi::export]
impl FfiCapsuleClient {
    /// Build a client.
    ///
    /// - `auth_base_url` is the auth endpoint root (e.g. `https://api.example.com/auth`).
    /// - `upload_base_url` is the upload endpoint root (`POST` target; chunk/HEAD hang
    ///   under `{upload_base_url}/{id}`).
    /// - `cohort_hash` is the optional advisory device-cohort digest; `None`
    ///   sends nothing (the server behaves identically).
    /// - `device_token` is what [`FfiSession::device_token`] returned from the last sign-in at
    ///   this server; it keeps this device from waiting while strangers guess at its address.
    #[uniffi::constructor]
    pub fn new(
        auth_base_url: String,
        upload_base_url: String,
        cohort_hash: Option<String>,
        device_token: Option<String>,
    ) -> Result<Arc<Self>, FfiError> {
        let mut auth = AuthClient::new(&auth_base_url)?;
        if let Some(cohort) = cohort_hash {
            auth = auth.with_cohort_hash(cohort);
        }
        if let Some(token) = device_token {
            auth = auth.with_device_token(SecretString::from(token));
        }
        Ok(Arc::new(Self {
            auth,
            upload_base_url: upload_base_url.trim_end_matches('/').to_string(),
        }))
    }
}

/// What a password login answered with, across the FFI.
///
/// An enum rather than an optional session handle: "signed in" and "needs a code" are different
/// states an app renders differently, and a `null` handle beside a `mfaToken` string would let a
/// caller read one while acting on the other.
#[derive(uniffi::Enum)]
pub enum FfiLoginOutcome {
    /// The account has no second factor, and this is its session.
    Session {
        /// The authenticated session handle.
        session: Arc<FfiSession>,
    },
    /// The password verified and a code is still needed.
    SecondFactorRequired {
        /// The challenge to hand to `verifySecondFactor`.
        mfa_token: String,
        /// How long the challenge is honoured, in seconds from the sign-in.
        expires_in: u64,
    },
}

#[uniffi::export(async_runtime = "tokio")]
impl FfiCapsuleClient {
    /// Authenticate with email + password, returning an authenticated session handle.
    pub async fn login(
        &self,
        email: String,
        password: String,
    ) -> Result<FfiLoginOutcome, FfiError> {
        match self.auth.login(&email, &password).await? {
            LoginOutcome::Session(session) => Ok(FfiLoginOutcome::Session {
                session: self.session_handle(session),
            }),
            // The password verified and the sign-in is not finished. No session
            // handle is produced, because there is no session — an app that got one here would
            // hold a handle to a half-authentication.
            LoginOutcome::SecondFactorRequired {
                mfa_token,
                expires_in,
            } => Ok(FfiLoginOutcome::SecondFactorRequired {
                mfa_token: mfa_token.expose_secret().to_owned(),
                expires_in,
            }),
        }
    }

    /// Complete a sign-in with the code an authenticator app is showing.
    ///
    /// `mfa_token` is what [`FfiLoginOutcome::SecondFactorRequired`] carried. It is good once
    /// and for five minutes.
    pub async fn verify_second_factor(
        &self,
        mfa_token: String,
        totp_code: String,
    ) -> Result<Arc<FfiSession>, FfiError> {
        let session = self
            .auth
            .verify_second_factor(&SecretString::from(mfa_token), &totp_code)
            .await?;
        Ok(self.session_handle(session))
    }

    /// Create an account and return an authenticated session handle (the server
    /// issues tokens on registration).
    ///
    /// `workspace` is the library the account is for: its identity key signs the registration and
    /// becomes the account's anchor. A display name is a fact about a person, and the profile surface that would hold one is
    /// owed rather than assumed.
    pub async fn register(
        &self,
        email: String,
        password: String,
        workspace: Arc<FfiWorkspace>,
    ) -> Result<Arc<FfiSession>, FfiError> {
        let server_id = self.auth.sign_in_options().await?.server_id;
        let proof = workspace.with(|ws| Ok(ws.registration_proof(&server_id, &email)))?;
        let session = self.auth.register(&email, &password, &proof).await?;
        Ok(self.session_handle(session))
    }
}

impl FfiCapsuleClient {
    fn session_handle(&self, session: Session) -> Arc<FfiSession> {
        let path = Arc::new(PathMonitor::new(
            PathSample::unreported(),
            LaneWindows::default(),
        ));
        Arc::new(FfiSession {
            session,
            upload_base_url: self.upload_base_url.clone(),
            events: TransferEvents::default_channel(),
            admission: Admission::new(Arc::clone(&path), AdmissionPolicy::default()),
            path,
            pool: GenerationPool::sdk(&self.upload_base_url),
        })
    }
}

// ─── Session (authenticated handle) ──────────────────────────────────────────

/// An authenticated session handle. Owns the SDK token store internally (auto
/// pre-flight refresh, single-flight, `401`-retry-once); **no session token ever
/// crosses the FFI boundary**. Every flow rides this handle.
#[derive(uniffi::Object)]
pub struct FfiSession {
    session: Session,
    upload_base_url: String,
    /// Where every upload, push and fetch this session drives publishes its steps. Nothing is
    /// built while nobody is subscribed.
    events: TransferEvents,
    /// The path the app last reported and the link behaviour seen on it: every push and fetch
    /// plans from it. Until the app reports one, a reachable path that costs money.
    path: Arc<PathMonitor>,
    /// Which of this session's requests may spend the user's data on that path. Every verb runs
    /// under it.
    admission: Arc<Admission>,
    /// The HTTP client uploads ride, rebuilt on each new path generation so no pooled
    /// connection outlives its path.
    pool: GenerationPool,
}

#[uniffi::export]
impl FfiSession {
    /// The device token this sign-in returned, for the app to keep across sign-outs and pass to
    /// the next [`FfiCapsuleClient`] it builds for this server.
    ///
    /// Not a session credential: it opens nothing, and only exempts this device from the wait
    /// strangers' failed guesses impose on its address.
    #[must_use]
    pub fn device_token(&self) -> Option<String> {
        self.session
            .device_token()
            .map(|token| token.expose_secret().to_owned())
    }

    /// Report the path as the app's OS listeners see it now, and return its path generation.
    ///
    /// Call it once before the first transfer and whenever a listener fires. Until then the
    /// session plans as metered: it pushes the index tier and holds previews and originals. The generation advances only when reachability, the
    /// interface or the cost changes; it then drops this session's pooled connections, forgets
    /// the resets and stalls seen on the old path, and cancels — within one scheduling tick —
    /// any push work the new path forbids, which re-plans and resumes. Power, thermal and
    /// background-deadline changes re-plan without a new generation.
    pub fn set_path(&self, snapshot: FfiPathSnapshot) -> u64 {
        let update = self.path.observe(snapshot.into());
        update.plan().generation.0
    }

    /// What this session is doing now, for the app's developer page: the path and what admission
    /// holds on it, each server's window, and the tallies of the transfers. Reads memory only and
    /// sends nothing. Call it while the page is open.
    pub fn diagnostics_snapshot(&self) -> FfiDiagnosticsSnapshot {
        crate::diagnostics::snapshot(&self.admission, self.events.tally()).into()
    }

    /// Subscribe to the step-by-step progress of every upload, push and fetch this session
    /// drives from now on, each event stamped with the milliseconds since this call on a
    /// monotonic clock.
    ///
    /// Progress is advisory: a transfer never waits on its observer, so a subscriber that
    /// falls behind reads [`FfiTransferFeedItem::Lagged`] with the count it missed. The
    /// subscription ends once this session is dropped.
    pub fn transfer_events(&self) -> Arc<FfiTransferSubscription> {
        FfiTransferSubscription::open(&self.events)
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl FfiSession {
    /// Whether the session currently holds tokens (`false` after logout).
    pub async fn is_authenticated(&self) -> bool {
        self.session.is_authenticated().await
    }

    /// Upload a full ciphertext blob (`data`) under `request`, driving the adaptive,
    /// resumable protocol with the code-driven recovery matrix.
    ///
    /// `data` crosses the boundary whole, so this is for blobs an app already holds in memory.
    /// To push a sealed asset, original included, use [`push_asset`](Self::push_asset), which
    /// never holds the original whole.
    pub async fn upload(
        &self,
        request: FfiUploadRequest,
        data: Vec<u8>,
    ) -> Result<FfiUploadOutcome, FfiError> {
        let request: CreateUploadRequest = request.into();
        let class = match request.blob_role {
            BlobRole::Original | BlobRole::Derivative => RequestClass::Backup,
            _ => RequestClass::Index,
        };
        let outcome = self
            .admission
            .run(as_class(
                class,
                self.upload_client().upload(&request, &data),
            ))
            .await?;
        Ok(outcome.into())
    }

    /// Query an upload session's progress (`HEAD /upload/{id}`). `None` means the
    /// session is gone (discarded/expired/never-existent).
    pub async fn upload_status(
        &self,
        session_id: String,
    ) -> Result<Option<FfiUploadStatus>, FfiError> {
        let info = self
            .admission
            .run(as_class(
                RequestClass::Interactive,
                self.upload_client().head(&session_id),
            ))
            .await?;
        Ok(info.map(FfiUploadStatus::from))
    }

    /// **Push** one sealed asset of `workspace` — every blob of its bundle, in ladder order
    /// (provenance and metadata, then derivative manifests and derivatives, then the
    /// original) — driving `capsule_sdk::push::push_bundle` inside the SDK.
    ///
    /// The original never crosses the boundary: its ciphertext is re-derived from the
    /// plaintext on disk one upload chunk window at a time, so memory is bounded by the
    /// transfer window whatever the original's size. The workspace lock is held only while the
    /// bundle is built, never across the network.
    ///
    /// The albums' keys are escrowed before anything is sent, and an asset whose album stays
    /// uncovered is held back ([`FfiError::Escrow`]). What the server already holds is not sent.
    /// The push succeeds only once the server's custody is confirmed under its pinned keys and
    /// the receipts are kept in the library.
    ///
    /// Every blob the reported path admits is driven ([`set_path`](Self::set_path)); the tiers
    /// it holds back are counted in [`FfiPushReport::deferred`] and wait for the next push. A
    /// blob the server already holds answers `duplicate_blob` and comes back
    /// [`FfiUploadOutcome::AlreadyStored`], so pushing twice is safe. The album must already be
    /// provisioned on the server.
    ///
    /// **A create the server refused is re-sealed and retried once** (issue #822). When the
    /// album's epoch moved past the one the asset was sealed under, the server refuses its
    /// create for good; if this device holds a newer epoch, the asset is re-sealed at it
    /// (`Workspace::reseal_create`) and pushed again, once. A second refusal fails the push.
    /// When this device holds no newer epoch the push fails with [`FfiError::Upload`] carrying
    /// the server's code and a detail saying there is no newer epoch to re-seal at, and the
    /// asset stays local. That detail names no missing key: the refusal may have had nothing to
    /// do with the epoch (a revoked device, withdrawn write access), or another device rotated
    /// the album and its key has not reached this one yet.
    ///
    /// To push several assets, use [`push_assets`](Self::push_assets): one call here is one
    /// bundle on the server's lane, so the lane never holds more than one session open.
    pub async fn push_asset(
        &self,
        workspace: Arc<FfiWorkspace>,
        asset_id: String,
    ) -> Result<FfiPushReport, FfiError> {
        let report = self
            .push_batch(&workspace, std::slice::from_ref(&asset_id))
            .await
            .into_iter()
            .next()
            .expect("push_batch returns one result per asset id")?;
        Ok(report.into())
    }

    /// **Push** several sealed assets of `workspace` in one call, returning one
    /// [`FfiPushAssetResult`] per id, in the order of `asset_ids`.
    ///
    /// Every asset is pushed exactly as [`push_asset`](Self::push_asset) pushes one — its
    /// original streamed in bounded windows, the tiers the reported path holds back counted in
    /// [`FfiPushReport::deferred`], and a create the server refused re-sealed and retried once —
    /// but the assets share one run of the server's lane: up to W of them have their sessions
    /// open at once, every range any of them sends reserves against one device-wide byte
    /// budget, and their retries spend from one lane budget. Calling `push_asset` concurrently
    /// instead gives each call its own budget, so the budgets add up rather than being shared.
    ///
    /// The ids are pushed in batches of a bounded size, so a list of any length holds only one
    /// batch's bundles in memory at a time. One asset's failure is its own
    /// ([`FfiPushAssetResult::Failed`], carrying the error `push_asset` would have returned for
    /// it): the others still push, and the call itself never fails. An id repeated in
    /// `asset_ids` pushes once, at its first occurrence; each later occurrence is
    /// [`FfiPushAssetResult::Failed`] with [`FfiError::InvalidArgument`].
    ///
    /// The adverse-link detector hears each batch's outcomes when that batch's run ends, so a
    /// link that degrades mid-batch re-plans the push from the next batch on.
    pub async fn push_assets(
        &self,
        workspace: Arc<FfiWorkspace>,
        asset_ids: Vec<String>,
    ) -> Vec<FfiPushAssetResult> {
        self.push_assets_in(&workspace, &asset_ids, PUSH_BATCH_BUNDLES)
            .await
    }

    /// **Fetch** the blob at content address `hash` (`size` bytes, as the sync feed's
    /// [`FfiBlobRef`] declares) into the file at `path`, replacing one already there.
    ///
    /// The blob streams to disk as it arrives, so memory is bounded whatever its size. It lands
    /// in `{path}.partial` and is renamed to `path` only once its content address checks out:
    /// `path` never holds part of a blob, and keeps what it held before on any error. A fetch
    /// that is cut off, or meets a full disk, leaves the partial, and the next call with the
    /// same `path` resumes from it, also after the app restarts. A caller that gives up for good
    /// deletes both files.
    /// A session that cannot authorize the fetch is [`FfiError::Auth`], so the app signs in
    /// again; every other failure is [`FfiError::Fetch`].
    ///
    /// `blob_base_url` is the root the blob route hangs off (`{blob_base_url}/blob/{hash}`),
    /// the server's `/v1` root.
    ///
    /// It is for what is on screen and is never held for what the path costs. An original the
    /// user asked for is [`fetch_original_to_path`](Self::fetch_original_to_path).
    pub async fn fetch_blob_to_path(
        &self,
        blob_base_url: String,
        hash: String,
        size: u64,
        path: String,
    ) -> Result<(), FfiError> {
        self.admission
            .run(as_class(
                RequestClass::Interactive,
                Box::pin(self.fetch_blob(blob_base_url, hash, size, path)),
            ))
            .await
    }

    /// **Fetch the metadata blob** at content address `hash`, which a sync feed entry names by
    /// address only (its `metadata_blob`): the feed lists no size for it, so it is read in
    /// bounded `Range` windows until the server's answer ends, and returned whole once it hashes
    /// to `hash`. This is the bytes [`FfiSyncHead::metadata_blob`] carries into
    /// [`FfiWorkspace::open_synced_original`] or [`FfiWorkspace::open_synced_history`].
    ///
    /// A sealed sidecar is a few KiB; a blob that grows past [`MAX_METADATA_BLOB_BYTES`] is
    /// refused rather than buffered without bound. On a `delete` in trash the server serves the
    /// asset's live metadata blob to its readers until the retention window closes, so an asset
    /// first seen at its delete can be adopted and restored; where the entry names no metadata
    /// blob (an album page's tombstone), [`synced_history_sources`] names its address.
    ///
    /// `blob_base_url` is as for [`fetch_blob_to_path`](Self::fetch_blob_to_path). A `hash` that
    /// is not a lowercase hex SHA-256 is [`FfiError::InvalidArgument`] and reaches no network; a
    /// session that cannot authorize the fetch is [`FfiError::Auth`]; a blob the server refuses,
    /// that does not hash to its address, or that runs past the bound is [`FfiError::Fetch`].
    pub async fn fetch_metadata_blob(
        &self,
        blob_base_url: String,
        hash: String,
    ) -> Result<Vec<u8>, FfiError> {
        check_content_address(&hash)?;
        tracing::info!(%hash, "ffi: fetching a metadata blob of unlisted size");
        let source = HttpBlobSource::new(self.path_session(), blob_base_url);
        let fetcher = RangedFetcher::new(self.path.plan().class).with_events(self.events.clone());
        let fetched = self
            .admission
            .run(as_class(
                RequestClass::Index,
                Box::pin(fetcher.fetch_unsized(&source, &hash, MAX_METADATA_BLOB_BYTES)),
            ))
            .await;
        match &fetched {
            Ok(bytes) => tracing::debug!(%hash, bytes = bytes.len(), "ffi: metadata blob fetched"),
            Err(error) => tracing::warn!(%hash, %error, "ffi: metadata blob fetch failed"),
        }
        Ok(fetched?)
    }

    /// **Fetch the earlier provenance records** of the asset whose latest record is
    /// `manifest_cbor` (a feed entry's): each record the one after it names by
    /// `prior_provenance_hash`, back to the asset's `create`, from the blob route the server
    /// serves an asset's superseded records on. Returned oldest first, each the exact bytes the
    /// server holds, checked against its content address; empty for a `create`.
    ///
    /// For an asset this workspace does not hold, first seen past its create — an entry
    /// [`FfiWorkspace::apply_sync_entry_from_file`] quarantines as `Rejected.ForgedChain` when
    /// the app's catalog holds no head for it, or applies without adopting
    /// ([`FfiAssetFacts::adopted`] `false`) when it does — hand the records to
    /// [`FfiWorkspace::open_synced_history`], which verifies them in order and holds the asset
    /// from its create. Nothing is verified here: the walk only follows links.
    ///
    /// An asset first seen at its `delete` is fetched the same way while it is in trash: the
    /// server serves a trashed asset's records, and its live metadata blob and original, to
    /// its readers until the retention window closes, so the adopted asset can be restored. An
    /// album page's tombstone names neither blob; [`synced_history_sources`] names both from
    /// these records.
    ///
    /// `blob_base_url` is as for [`fetch_blob_to_path`](Self::fetch_blob_to_path). A record the
    /// server refuses (a deleted asset's past its retention window, a purged asset's, or one the
    /// caller may not read) or that does not hash
    /// to its address is [`FfiError::Fetch`]; a session that cannot authorize the fetch is
    /// [`FfiError::Auth`]; a record that does not decode, or a chain longer than
    /// [`MAX_HISTORY_RECORDS`](crate::sync::MAX_HISTORY_RECORDS), is [`FfiError::Sync`].
    pub async fn fetch_provenance_history(
        &self,
        blob_base_url: String,
        manifest_cbor: Vec<u8>,
    ) -> Result<Vec<Vec<u8>>, FfiError> {
        let source = HttpBlobSource::new(self.path_session(), blob_base_url);
        let fetcher = RangedFetcher::new(self.path.plan().class).with_events(self.events.clone());
        self.admission
            .run(as_class(
                RequestClass::Index,
                Box::pin(crate::sync::fetch_history(
                    &fetcher,
                    &source,
                    &manifest_cbor,
                )),
            ))
            .await
            .map_err(FfiError::from)
    }

    /// Pull the page of the key-free sync feed after `state` from `api_base_url`
    /// (`http[s]://host:port`). Pass an empty `state` for the first page; once the page is
    /// applied, keep its `next_state` and pass that back. The bearer rides the `Authorization`
    /// header (auto-refreshed); it never crosses the FFI boundary.
    ///
    /// The anti-rewind rules are kept here: a page behind what `state` has seen, or of a sync
    /// epoch that does not follow the one it is in, is [`FfiError::Sync`] and gives no state to
    /// keep. When the server moves the library to a new epoch the pull starts over by itself and
    /// says so ([`FfiSyncPage::resyncing`]). Bytes that are not a state this build wrote are
    /// [`FfiError::InvalidArgument`]; the caller starts over from an empty one.
    pub async fn sync_pull(
        &self,
        api_base_url: String,
        state: Vec<u8>,
        page_size: u32,
    ) -> Result<FfiSyncPage, FfiError> {
        let mut position =
            SyncPosition::decode(&state).map_err(|error| FfiError::InvalidArgument {
                detail: error.to_string(),
            })?;
        let consumer = SyncConsumer::with_session(&api_base_url, self.session.clone())?;
        let Pulled { page, resync } = self
            .admission
            .run(position.pull(&consumer, page_size))
            .await?;
        Ok(FfiSyncPage {
            entries: page.entries.into_iter().map(FfiFeedEntry::from).collect(),
            next_state: position.encode(),
            has_more: page.has_more,
            resyncing: resync,
        })
    }

    /// Give the server back the signed records `workspace` holds that its feed no longer lists,
    /// or lists behind them, deletions included: what a client does after a resync
    /// ([`FfiSyncPage::resyncing`]). Records only, never a blob. The feed is read whole first,
    /// apart from any state a sync keeps.
    ///
    /// Running it again is safe: what the server already restored it answers as held.
    pub async fn sync_reannounce(
        &self,
        api_base_url: String,
        workspace: Arc<FfiWorkspace>,
    ) -> Result<FfiReannounceReport, FfiError> {
        let held = workspace.held_manifests()?;
        let consumer = SyncConsumer::with_session(&api_base_url, self.session.clone())?;
        let answers = self
            .admission
            .run(async {
                let listed = listed_heads(&consumer, REANNOUNCE_PAGE_SIZE).await?;
                reannounce_behind(&consumer, &held, &listed).await
            })
            .await?;
        let mut report = FfiReannounceReport::default();
        for (_, answer) in answers {
            report.reannounced += 1;
            *match answer.outcome {
                ReannounceOutcome::Restored { .. } => &mut report.restored,
                ReannounceOutcome::AlreadyIndexed => &mut report.already_indexed,
                ReannounceOutcome::MissingBlobs(_) => &mut report.missing_blobs,
                ReannounceOutcome::Refused { .. } => &mut report.refused,
            } += 1;
        }
        tracing::info!(?report, "re-announce: finished");
        Ok(report)
    }

    /// Store or replace this account's **master-key escrow blob** (`PUT /v1/auth/escrow`).
    /// `blob` is the opaque canonical CBOR
    /// [`FfiWorkspace::escrow_blob`](FfiWorkspace::escrow_blob) minted — the master key itself
    /// never crosses this boundary in either direction.
    ///
    /// Single active escrow: the server replaces any prior blob in the same transaction, so the
    /// secret a rotation retired unwraps nothing.
    ///
    /// `api_base_url` is the API root the session authenticates against (the per-call endpoint
    /// convention this surface already uses for `sync_pull`). A URL operation paths cannot hang
    /// off is [`FfiError::InvalidArgument`]; a refused credential is [`FfiError::Auth`], so a
    /// caller re-authenticates rather than retrying; everything else is
    /// [`FfiError::Escrow`] with the server's `error.escrow.*` code when it sent one.
    ///
    /// The answer says what the store did: [`FfiEscrowStored::replaced`] separates "recovery
    /// set up" from "recovery key replaced" (the previous secret has stopped working).
    pub async fn escrow_put(
        &self,
        api_base_url: String,
        blob: Vec<u8>,
    ) -> Result<FfiEscrowStored, FfiError> {
        let blob = RootEscrow::from_bytes(&blob).map_err(|e| FfiError::InvalidArgument {
            detail: format!("escrow blob is not a signed escrow: {e}"),
        })?;
        let client = RecoveryClient::new(self.session.clone(), &api_base_url)?;
        let stored = self.admission.run(client.store_escrow(&blob)).await?;
        Ok(stored.into())
    }

    /// Fetch this account's escrow blob (`GET /v1/auth/escrow`) as opaque canonical CBOR — the
    /// bytes [`FfiWorkspace::verify_escrow_blob`](FfiWorkspace::verify_escrow_blob) checks and
    /// a recovery flow unwraps.
    ///
    /// No escrow enrolled yet is [`FfiError::Escrow`] carrying `error.escrow.not_stored` — the
    /// code that separates "set up a recovery key" from "we could not read the one you have".
    /// A refused credential is [`FfiError::Auth`].
    pub async fn escrow_get(&self, api_base_url: String) -> Result<Vec<u8>, FfiError> {
        let client = RecoveryClient::new(self.session.clone(), &api_base_url)?;
        let cache = self.admission.run(client.fetch_escrow()).await?;
        Ok(cache.escrow().to_bytes())
    }

    /// How this account's escrow stands (`GET /v1/auth/escrow/status`), or nothing when none is
    /// stored. A device asks on every sync, and tells the person of a change it did not make and
    /// of one that waits.
    pub async fn escrow_standing(
        &self,
        api_base_url: String,
    ) -> Result<Option<FfiEscrowStanding>, FfiError> {
        let client = RecoveryClient::new(self.session.clone(), &api_base_url)?;
        let standing = self.admission.run(client.standing()).await?;
        Ok(standing.map(Into::into))
    }

    /// Publish this device's **signed device directory**, returning the `directory_version` the
    /// server now stores. `directory_cbor` is the opaque document
    /// [`FfiWorkspace::signed_device_directory`](FfiWorkspace::signed_device_directory)
    /// produced; it travels verbatim, because re-encoding it would detach it from the signature
    /// it carries. `user_ik` is the account's user identity **public** key the document is
    /// signed under — the bytes [`FfiWorkspace::user_ik_public`](FfiWorkspace::user_ik_public)
    /// returns — which the server anchors on first publish and verifies every publish against.
    ///
    /// Publish when the document changes (a device enrolled or revoked). The version must
    /// advance — republishing an unchanged document answers the version-conflict code.
    pub async fn publish_device_directory(
        &self,
        api_base_url: String,
        directory_cbor: Vec<u8>,
        user_ik: Vec<u8>,
    ) -> Result<u64, FfiError> {
        let directory = capsule_core::cbor::from_slice(&directory_cbor).map_err(|e| {
            FfiError::InvalidArgument {
                detail: format!("not a canonical DeviceDirectory: {e}"),
            }
        })?;
        let identity_key = capsule_core::crypto::keys::HybridVerifyingKey::from_bytes(&user_ik)
            .map_err(|e| FfiError::InvalidArgument {
                detail: format!("user_ik is not a hybrid verifying key: {e}"),
            })?;
        let client = DirectoryClient::new(self.session.clone(), &api_base_url);
        let version = self
            .admission
            .run(client.publish(&directory, &identity_key))
            .await?;
        Ok(version)
    }

    /// Fetch a user's signed device directory, **verified under `pinned_user_ik`** (the bytes
    /// [`FfiWorkspace::user_ik_public`](FfiWorkspace::user_ik_public) returns) before it is
    /// handed back. A document that does not verify is an error, never a return value.
    pub async fn fetch_device_directory(
        &self,
        api_base_url: String,
        user_id: String,
        pinned_user_ik: Vec<u8>,
    ) -> Result<Vec<u8>, FfiError> {
        let user_id = uuid::Uuid::parse_str(&user_id).map_err(|e| FfiError::InvalidArgument {
            detail: format!("user_id: {user_id:?} is not a UUID ({e})"),
        })?;
        let pinned = capsule_core::crypto::keys::HybridVerifyingKey::from_bytes(&pinned_user_ik)
            .map_err(|e| FfiError::InvalidArgument {
                detail: format!("pinned_user_ik is not a hybrid verifying key: {e}"),
            })?;
        let client = DirectoryClient::new(self.session.clone(), &api_base_url);
        let directory = self.admission.run(client.fetch(user_id, &pinned)).await?;
        capsule_core::cbor::to_canonical_vec(&directory).map_err(|e| FfiError::Directory {
            code: None,
            detail: format!("re-encoding the verified directory failed: {e}"),
        })
    }

    /// Revoke the session server-side and clear the local store (idempotent).
    pub async fn logout(&self) -> Result<(), FfiError> {
        self.session.logout().await?;
        Ok(())
    }
}

impl FfiSession {
    /// Fetch a blob to disk, as the class the caller runs it under.
    async fn fetch_blob(
        &self,
        blob_base_url: String,
        hash: String,
        size: u64,
        path: String,
    ) -> Result<(), FfiError> {
        check_content_address(&hash)?;
        let path = PathBuf::from(path);
        tracing::info!(%hash, size, path = %path.display(), "ffi: fetching a blob to disk");
        let source = HttpBlobSource::new(self.path_session(), blob_base_url);
        // The path sizes the range windows (bounded under `adverse`).
        let class = self.path.plan().class;
        RangedFetcher::new(class)
            .with_events(self.events.clone())
            .fetch_to_file(&source, &hash, size, &path)
            .await
            .inspect_err(|error| tracing::warn!(%hash, %error, "ffi: blob fetch failed"))?;
        Ok(())
    }

    /// The session, sending through the current path generation's pooled connections.
    fn path_session(&self) -> Session {
        let generation = self.path.snapshot().generation;
        // Requests routed through the HTTP/3 transport start on the same network.
        #[cfg(feature = "http3")]
        crate::net::h3::route::observe_generation(generation);
        match self.pool.client(generation) {
            Ok(http) => self.session.with_http_client(&self.upload_base_url, http),
            Err(error) => {
                // Building a client fails only where the platform lacks something the builder
                // needs; the session's own client still sends, on the pool it already has.
                tracing::warn!(%error, generation = generation.0, "ffi: no client for the new path; sending on the session's own");
                self.session.clone()
            }
        }
    }

    /// An upload client on the current path's pooled connections, sizing its chunks to the
    /// current plan's class: under `adverse` each chunk request targets the shorter duration.
    fn upload_client(&self) -> UploadClient {
        let transport =
            UploadTransport::with_session(self.path_session(), self.upload_base_url.clone());
        UploadClient::new(transport)
            .with_events(self.events.clone())
            .with_connection_class(self.path.plan().class)
    }

    /// [`push_assets`](Self::push_assets) in batches of at most `batch_size` distinct ids, so
    /// tests reach more than one batch without sealing [`PUSH_BATCH_BUNDLES`] assets.
    async fn push_assets_in(
        &self,
        workspace: &FfiWorkspace,
        asset_ids: &[String],
        batch_size: usize,
    ) -> Vec<FfiPushAssetResult> {
        tracing::info!(
            assets = asset_ids.len(),
            batch = batch_size,
            "ffi: pushing several sealed assets through one lane"
        );
        // A repeated id is refused in its own slot: pushing it twice would open two sessions
        // for one asset in one lane. Its first occurrence pushes as usual.
        let mut seen = HashSet::with_capacity(asset_ids.len());
        let mut slots: Vec<Option<FfiPushAssetResult>> = Vec::with_capacity(asset_ids.len());
        let mut distinct = Vec::with_capacity(asset_ids.len());
        for (at, asset_id) in asset_ids.iter().enumerate() {
            if seen.insert(asset_id.as_str()) {
                distinct.push(at);
                slots.push(None);
            } else {
                tracing::warn!(%asset_id, "ffi: the asset id is repeated; refusing the repeat");
                slots.push(Some(FfiPushAssetResult::Failed {
                    asset_id: asset_id.clone(),
                    error: FfiError::InvalidArgument {
                        detail: format!(
                            "asset_ids: {asset_id:?} is repeated; it is pushed once, at its first occurrence"
                        ),
                    },
                }));
            }
        }
        for batch in distinct.chunks(batch_size.max(1)) {
            let ids: Vec<String> = batch.iter().map(|&at| asset_ids[at].clone()).collect();
            let pushed = self.push_batch(workspace, &ids).await;
            for ((&at, asset_id), pushed) in batch.iter().zip(ids).zip(pushed) {
                slots[at] = Some(match pushed {
                    Ok(report) => FfiPushAssetResult::Pushed {
                        report: report.into(),
                    },
                    Err(error) => FfiPushAssetResult::Failed { asset_id, error },
                });
            }
        }
        let results: Vec<FfiPushAssetResult> = slots
            .into_iter()
            .map(|slot| slot.expect("every requested id ended exactly once"))
            .collect();
        let failed = results
            .iter()
            .filter(|result| matches!(result, FfiPushAssetResult::Failed { .. }))
            .count();
        tracing::info!(
            assets = results.len(),
            failed,
            "ffi: pushed several sealed assets"
        );
        results
    }

    /// Push the assets `asset_ids` names — at most one batch — and return how each ended, in
    /// the order of `asset_ids`. The workspace lock is held only while a bundle is built or
    /// re-sealed, or its upload guard released, never across the network.
    ///
    /// The album keys are escrowed first, and an asset whose album stays uncovered is held back.
    /// A blob the server already holds for its asset is not sent again. An asset ends `Ok` only
    /// once the server's custody of every blob it relied on is confirmed and the receipts are
    /// kept ([`settle`](Self::settle)).
    ///
    /// Every bundle that builds goes through one [`push_bundles`](Self::push_bundles) run. A
    /// create the server refused for good is re-sealed at the album's current epoch (issue
    /// #822), and every re-sealed bundle goes through one more run, once: a second refusal
    /// fails its asset.
    async fn push_batch(
        &self,
        workspace: &FfiWorkspace,
        asset_ids: &[String],
    ) -> Vec<Result<AssetPushReport, FfiError>> {
        // Each blob names its own class; the rest of a push is the records that publish it.
        self.admission
            .run(as_class(
                RequestClass::Index,
                Box::pin(self.push_batch_admitted(workspace, asset_ids)),
            ))
            .await
    }

    async fn push_batch_admitted(
        &self,
        workspace: &FfiWorkspace,
        asset_ids: &[String],
    ) -> Vec<Result<AssetPushReport, FfiError>> {
        if asset_ids.is_empty() {
            return Vec::new();
        }
        // Before any byte of any asset: the album keys, and the keys its receipts are checked
        // under. Without either, nothing this batch sends could be confirmed or recovered.
        let mut server = match self.push_server(workspace).await {
            Ok(server) => server,
            Err(error) => {
                tracing::warn!(%error, "ffi: the server is not ready for a push; nothing was sent");
                return asset_ids.iter().map(|_| Err(error.clone())).collect();
            }
        };
        let mut outcomes: Vec<Option<Result<AssetPushReport, FfiError>>> =
            Vec::with_capacity(asset_ids.len());
        let mut bundles = Vec::with_capacity(asset_ids.len());
        let mut bundled_at = Vec::with_capacity(asset_ids.len());
        for (at, asset_id) in asset_ids.iter().enumerate() {
            match workspace
                .bundle(asset_id)
                .and_then(|bundle| server.admit(bundle))
            {
                Ok(bundle) => {
                    bundles.push(bundle);
                    bundled_at.push(at);
                    outcomes.push(None);
                }
                Err(error) => {
                    tracing::warn!(%asset_id, %error, "ffi: the asset's bundle could not be built");
                    outcomes.push(Some(Err(error)));
                }
            }
        }

        let held = match custody::held_blobs(&server.verify, &bundles).await {
            Ok(held) => held,
            Err(error) => {
                let error = FfiError::from(PushError::from(error));
                for at in bundled_at {
                    outcomes[at] = Some(Err(error.clone()));
                }
                return collect_batch(outcomes);
            }
        };
        let pushed = self.push_bundles(&bundles, &held).await;
        let mut resealed = Vec::new();
        let mut resealed_at = Vec::new();
        // The first run's bundles are consumed one by one, each dropped before its re-sealed
        // replacement is built, so the batch never holds both at once.
        for ((bundle, at), pushed) in bundles.into_iter().zip(bundled_at).zip(pushed) {
            let refused = match pushed {
                Err(PushError::CreateRefused { source, .. }) => source,
                other => {
                    outcomes[at] = Some(self.settle(workspace, &server, &bundle, other).await);
                    continue;
                }
            };
            tracing::warn!(
                asset_id = %bundle.asset_id,
                amk_version = bundle.amk_version,
                "ffi: the server refused this create; re-sealing it at the album's current epoch"
            );
            let asset_id = bundle.asset_id;
            drop(bundle);
            match workspace
                .reseal(&asset_id, &refused)
                .and_then(|()| workspace.bundle(&asset_ids[at]))
            {
                Ok(bundle) => {
                    resealed.push(bundle);
                    resealed_at.push(at);
                }
                Err(error) => outcomes[at] = Some(Err(error)),
            }
        }
        if !resealed.is_empty() {
            tracing::info!(
                resealed = resealed.len(),
                "ffi: pushing the re-sealed creates again, once"
            );
            // The album may have reached its new epoch after the batch began, so its escrow is
            // brought level again before anything sealed at that epoch leaves.
            match self.push_server(workspace).await {
                Ok(level) => server = level,
                Err(error) => {
                    for at in resealed_at {
                        outcomes[at] = Some(Err(error.clone()));
                    }
                    return collect_batch(outcomes);
                }
            }
            let (mut admitted, mut admitted_at) = (Vec::new(), Vec::new());
            for (bundle, at) in resealed.into_iter().zip(resealed_at) {
                match server.admit(bundle) {
                    Ok(bundle) => {
                        admitted.push(bundle);
                        admitted_at.push(at);
                    }
                    Err(error) => outcomes[at] = Some(Err(error)),
                }
            }
            let retried = self.push_bundles(&admitted, &HeldBlobs::default()).await;
            for ((bundle, at), pushed) in admitted.iter().zip(admitted_at).zip(retried) {
                outcomes[at] = Some(self.settle(workspace, &server, bundle, pushed).await);
            }
        }
        collect_batch(outcomes)
    }

    /// Ready the server for a push of `workspace`: every album's keys escrowed
    /// ([`custody::escrow_album_keys`]), and the attestation keys its receipts are checked under
    /// read against this library's pin ([`custody::pinned_attestation_keys`]). The workspace
    /// lock is held only while keys are sealed.
    async fn push_server(&self, workspace: &FfiWorkspace) -> Result<PushServer, FfiError> {
        let session = self.path_session();
        let v1_root = self
            .upload_base_url
            .strip_suffix("/upload")
            .unwrap_or(&self.upload_base_url);
        let recovery = RecoveryClient::new(session.clone(), &crate::fetch::api_root(v1_root))?;
        let escrows = custody::escrow_album_keys(&recovery, |held| {
            workspace.with(|ws| {
                let blobs = held
                    .iter()
                    .map(|(album_id, escrowed)| (*album_id, escrowed.blob.clone()))
                    .collect();
                ws.take_newer_epochs(&blobs)?;
                Ok(SealedEscrows::plan(ws, held)?)
            })
        })
        .await?;
        let verify = StorageVerifyClient::new(VerifyTransport::with_session(session, v1_root));
        let root = workspace.with(|ws| Ok(ws.root().to_owned()))?;
        let attestation_keys = custody::pinned_attestation_keys(&verify, v1_root, &root).await?;
        Ok(PushServer {
            root,
            verify,
            attestation_keys,
            uncovered: escrows.uncovered,
        })
    }

    /// End one asset's push: confirm the server's custody of every blob the push relied on, keep
    /// the verified receipts in the library, and release the original's upload source guard once
    /// no tier is left to send.
    async fn settle(
        &self,
        workspace: &FfiWorkspace,
        server: &PushServer,
        bundle: &UploadBundle,
        pushed: Result<AssetPushReport, PushError>,
    ) -> Result<AssetPushReport, FfiError> {
        let report = pushed?;
        let custody = push::verify_custody_with_events(
            &server.verify,
            &server.attestation_keys,
            bundle,
            &report,
            jiff::Timestamp::now().as_second(),
            &self.events,
        )
        .await?;
        let capture_utc =
            workspace.with(|ws| Ok(ws.asset(&bundle.asset_id).map(|asset| asset.capture_utc)))?;
        custody::keep_receipts(&server.root, capture_utc, &custody.receipts).map_err(|error| {
            FfiError::Workspace {
                detail: format!("the custody receipts could not be kept: {error}"),
            }
        })?;
        tracing::info!(
            asset_id = %bundle.asset_id,
            receipts = custody.receipts.len(),
            "ffi: custody verified and receipts kept"
        );
        // A deferred tier keeps the guard: the original is still to be sent under its nonces.
        if report.deferred == 0 {
            workspace.release_upload_guard(&bundle.asset_id);
        }
        Ok(report)
    }

    /// Drive `bundles` through one run of this server's lane, returning each bundle's result
    /// in their order. The workspace lock is not held: the bundles are owned.
    ///
    /// The bundles are the jobs of this server's lane in [`push_lanes`], so up to W of them
    /// have sessions open at once, their ranges reserve against the one push byte budget, the
    /// server's advice narrows the lane's windows, and their retries spend from the lane's
    /// budget. The run happens under the reported path ([`run_under_path`]): a path change that
    /// closes a running tier cancels and re-plans it. Each outcome observed on the path the run
    /// started on feeds the adverse detector.
    async fn push_bundles(
        &self,
        bundles: &[UploadBundle],
        held: &HeldBlobs,
    ) -> Vec<Result<AssetPushReport, PushError>> {
        if bundles.is_empty() {
            return Vec::new();
        }
        for bundle in bundles {
            tracing::info!(
                asset_id = %bundle.asset_id,
                amk_version = bundle.amk_version,
                original_bytes = bundle.original.size(),
                "ffi: pushing a sealed asset"
            );
        }
        // Full ordering where the path allows it; the plan stages the push where it holds bulk
        // back, and a path change that closes a running tier cancels and re-plans the push.
        let started_on = self.path.snapshot().generation;
        let pushed = run_under_path(&self.admission, UploadPolicy::Full, |scheduler| {
            let client = self.upload_client();
            async move {
                let lanes = [LanePush {
                    server: ServerKey::new(self.upload_base_url.clone()),
                    client: &client,
                    bundles: bundles
                        .iter()
                        .map(|bundle| LaneBundle {
                            bundle,
                            held: held.of(&bundle.asset_id),
                        })
                        .collect(),
                    // The server publishes no live-session cap; its advice narrows W instead.
                    session_cap: None,
                }];
                push_lanes(
                    &scheduler,
                    &lanes,
                    false,
                    PUSH_BYTE_BUDGET,
                    LaneWindows::default(),
                )
                .await
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
            }
        })
        .await;
        debug_assert_eq!(
            pushed.len(),
            bundles.len(),
            "push_lanes returns one result per queued bundle"
        );
        // Only outcomes on the path the push started on: if the path changed under it, the
        // detector was reset for a link these outcomes never measured.
        for result in &pushed {
            if let Some(signal) = path::link_signal(result)
                && let Some(plan) = self.path.record_on(started_on, signal)
            {
                tracing::debug!(?signal, class = ?plan.class, "ffi: the push's outcome fed the adverse detector");
            }
        }
        pushed
    }
}

/// What a push of one batch relies on at the server ([`FfiSession::push_server`]).
struct PushServer {
    /// The library the receipts are kept in.
    root: std::path::PathBuf,
    verify: StorageVerifyClient,
    attestation_keys: Vec<capsule_core::crypto::keys::HybridVerifyingKey>,
    /// Albums whose keys the server's escrow does not cover.
    uncovered: HashSet<uuid::Uuid>,
}

impl PushServer {
    /// `bundle`, unless its album's keys are not escrowed: sent, it would be an asset a
    /// recovered device could never open.
    fn admit(&self, bundle: UploadBundle) -> Result<UploadBundle, FfiError> {
        if !self.uncovered.contains(&bundle.album_id) {
            return Ok(bundle);
        }
        tracing::warn!(
            asset_id = %bundle.asset_id,
            album_id = %bundle.album_id,
            "ffi: the album's keys are not escrowed; the asset is held back"
        );
        Err(FfiError::Escrow {
            code: Some(KEYS_NOT_ESCROWED.to_owned()),
            detail: format!(
                "album {}'s keys are not escrowed on the server, so the asset was not sent",
                bundle.album_id
            ),
        })
    }
}

/// The [`FfiError::Escrow`] code of an asset held back because its album's keys are not
/// escrowed: the name the CLI's push reports it under.
const KEYS_NOT_ESCROWED: &str = "album_keys_not_escrowed";

/// Every slot of a batch, once each has ended.
fn collect_batch(
    outcomes: Vec<Option<Result<AssetPushReport, FfiError>>>,
) -> Vec<Result<AssetPushReport, FfiError>> {
    outcomes
        .into_iter()
        .map(|outcome| outcome.expect("every asset of the batch ended exactly once"))
        .collect()
}

/// The most [`FfiSession::fetch_metadata_blob`] reads of a metadata blob whose size the feed
/// does not list (16 MiB, the bound of every payload that is sealed whole), the bound the CLI's restore
/// reads one under. A sealed sidecar is a few KiB; the cap only stops a server that keeps
/// answering full windows from growing the buffer without bound.
pub const MAX_METADATA_BLOB_BYTES: u64 = capsule_core::crypto::encryption::MAX_BLOB_LEN as u64;

/// Refuse a `hash` that is not a lowercase hex SHA-256 before it reaches a blob route.
fn check_content_address(hash: &str) -> Result<(), FfiError> {
    if hash.len() != 64 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(FfiError::InvalidArgument {
            detail: format!("hash: {hash:?} is not a lowercase hex SHA-256"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests;

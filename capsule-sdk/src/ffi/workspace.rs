//! The **workspace verbs** of the `capsule_sdk` uniffi namespace — enroll,
//! create an album, seal + import an asset, verify, sync-apply, mint an escrow, publish a
//! directory, label regions, stacks and albums, move assets through the trash — over
//! `capsule-core`'s [`Workspace`].
//!
//! # What this layer is, and is not
//!
//! It is **orchestration and shape**: it locks one `Workspace`, converts ids and blobs at the
//! boundary, and flattens core's rich enums into `Ffi*` mirrors an app can switch on. Every
//! cryptographic step — key derivation, STREAM encryption, manifest signing, the
//! [`verify_asset`] chokepoint, metadata sealing and opening, escrow wrapping — happens inside
//! `capsule-core`, reached through exactly one call per verb. There is no second implementation
//! of any of it here, and adding one would be a defect rather than an optimization.
//!
//! # Core's seams, declared in this namespace
//!
//! `capsule-core` exports no uniffi namespace (ADR-0005): its hardware seams are plain Rust
//! traits. So the seams a native element implements are declared here in *this* namespace —
//! [`FfiHardwareSigner`], [`FfiHardwareKeyAgreement`] and [`FfiHardwareSignerError`] mirror
//! core's `HardwareSigner`, `HardwareKeyAgreement` and `HardwareSignerError`, and
//! `ForeignHardwareSigner` / `ForeignKeyAgreement` adapt one to the other. They are declarations of the same contract,
//! not a second implementation of it: not a byte of signing or key-agreement logic lives here.
//!
//! # Transport independence
//!
//! Every verb below is `capsule-core`-facing. None of them names the SDK's network stack, so
//! the pending re-fronting of the sync half on REST changes nothing in this file's signatures:
//! the bytes a feed entry carries are the same bytes whatever delivered them, and
//! [`FfiWorkspace::upload_blobs`] hands back requests that
//! [`FfiSession::upload`](crate::ffi::FfiSession::upload) drives regardless of what is
//! underneath it.
//!
//! [`verify_asset`]: capsule_core::crypto::verify_asset::verify_asset
//! [`Workspace`]: capsule_library::lifecycle::Workspace

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use capsule_core::backup::VerifyOutcome as RecoveryVerdict;
use capsule_core::crypto::encryption::Unreadable;
use capsule_core::crypto::escrow_write::RootEscrow;
use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::crypto::keys::{
    HardwareBackedSigner, HardwareKeyAgreement, HardwareSigner, HardwareSignerError,
    HybridSigningKey, P256HybridDek, Signer, encapsulate_to_p256_public,
};
use capsule_core::crypto::primitives::DeviceTier;
use capsule_core::crypto::provenance::ProvenanceRecord;
use capsule_core::crypto::verify_asset::{BindingReject, VerifyOutcome};
use capsule_core::sidecar::{
    LabelError, Region, RegionError, RegionShape, SidecarV1, normalize_label,
};
use capsule_library::lifecycle::{
    Adoption, FeedDrain, HardwareSignerBinding, LifecycleError, QuarantineReason, RemoteAssetFacts,
    RemoteEntry, RemoteHead, RemoteOriginal, SyncApplyOutcome, TrashEntry, UploadBundle, Workspace,
    hash_ciphertext_from,
};
use jiff::Timestamp;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::import_events::{FfiImportSubscription, StageFeed};
use super::{FfiError, FfiUploadRequest};
use crate::sync::reannounce::{HeldManifest, held_manifests};
use crate::upload::UploadError;

// ─── Hardware-signer seam (this namespace's declaration of core's contract) ───

/// Failure surfaced by a foreign [`FfiHardwareSigner`]. Mirrors `capsule-core`'s
/// `HardwareSignerError` variant for variant — it is the same contract, declared in the
/// `capsule_sdk` namespace because core's own type carries no uniffi derive.
///
/// The error is **thrown by foreign code** — it is the declared error of the
/// [`FfiHardwareSigner`] and [`FfiHardwareKeyAgreement`] foreign traits — so Rust must *lift*
/// it, and uniffi lifts only a non-flat error. Every variant therefore carries a named
/// `detail` field (the element's own English diagnostic), which also gives the Kotlin
/// exceptions and Swift cases the same `(detail)` shape. Core's error keeps `detail` only on
/// [`Backend`](Self::Backend); for the other variants it is logged at the seam and dropped.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum FfiHardwareSignerError {
    /// The user cancelled the biometric / the element refused authentication.
    #[error("hardware authentication cancelled: {detail}")]
    AuthCancelled {
        /// The element's English diagnostic.
        detail: String,
    },
    /// No secure element is available on this device.
    #[error("hardware secure element unavailable: {detail}")]
    Unavailable {
        /// The element's English diagnostic.
        detail: String,
    },
    /// No key exists for the requested alias.
    #[error("hardware key not found: {detail}")]
    NotFound {
        /// The element's English diagnostic.
        detail: String,
    },
    /// The private key was readable — non-exportability is violated (a failure).
    #[error("hardware private key is exportable: {detail}")]
    Exportable {
        /// The element's English diagnostic.
        detail: String,
    },
    /// Any other backend error.
    #[error("hardware backend error: {detail}")]
    Backend {
        /// The element's English diagnostic.
        detail: String,
    },
}

/// A foreign element that throws something other than [`FfiHardwareSignerError`] (an
/// unchecked `KeyStoreException`, a Swift error of another type) or breaks the FFI contract
/// reaches Rust as an *unexpected* callback error. Without this conversion uniffi panics on
/// it — inside a workspace call, with the workspace lock held — so it is lifted as a typed
/// [`Backend`](FfiHardwareSignerError::Backend) failure instead.
impl From<uniffi::UnexpectedUniFFICallbackError> for FfiHardwareSignerError {
    fn from(err: uniffi::UnexpectedUniFFICallbackError) -> Self {
        tracing::warn!(reason = %err.reason, "ffi: hardware element threw an undeclared error");
        Self::Backend { detail: err.reason }
    }
}

impl From<FfiHardwareSignerError> for HardwareSignerError {
    fn from(err: FfiHardwareSignerError) -> Self {
        tracing::debug!(error = %err, "ffi: hardware element refused");
        match err {
            FfiHardwareSignerError::AuthCancelled { .. } => Self::AuthCancelled,
            FfiHardwareSignerError::Unavailable { .. } => Self::Unavailable,
            FfiHardwareSignerError::NotFound { .. } => Self::NotFound,
            FfiHardwareSignerError::Exportable { .. } => Self::Exportable,
            FfiHardwareSignerError::Backend { detail } => Self::Backend(detail),
        }
    }
}

/// The per-platform secure element (Secure Enclave, StrongBox, TPM), implemented by native
/// Swift/Kotlin over the uniffi foreign-trait boundary.
///
/// The byte shapes are fixed by the constructor the element is handed to, not by the trait:
///
/// - [`FfiWorkspace::create_with_p256_hardware_signer`] and
///   [`FfiWorkspace::open_with_p256_hardware_signer`] — the **P-256** shape shipping
///   elements actually provide: [`enroll`](Self::enroll) /
///   [`classical_public_key`](Self::classical_public_key) return a SEC1 public key and
///   [`sign_classical`](Self::sign_classical) a **DER-encoded ECDSA** signature over
///   `SHA-256(msg)`.
/// - [`FfiWorkspace::create_with_hardware_signer`] — the **Ed25519** shape: a 32-byte public
///   key and a 64-byte signature over `msg`. No shipping secure element holds Ed25519 keys, so
///   this is the software/TPM reference path.
///
/// Either way Rust composes the classical half with a software-sealed ML-DSA-65 half into the
/// published hybrid device key.
#[uniffi::export(with_foreign)]
pub trait FfiHardwareSigner: Send + Sync {
    /// Generate (or bind to) the hardware keypair for `key_alias`, returning its public key in
    /// the constructor's shape: a SEC1 P-256 key for
    /// [`FfiWorkspace::create_with_p256_hardware_signer`], a 32-byte Ed25519 key for
    /// [`FfiWorkspace::create_with_hardware_signer`]. Idempotent per alias.
    fn enroll(&self, key_alias: String) -> Result<Vec<u8>, FfiHardwareSignerError>;

    /// The public key for an already-enrolled `key_alias`, in the same constructor-dependent
    /// shape [`enroll`](Self::enroll) returns (SEC1 P-256, or 32-byte Ed25519).
    fn classical_public_key(&self, key_alias: String) -> Result<Vec<u8>, FfiHardwareSignerError>;

    /// Sign `msg` with the hardware key for `key_alias`, in the constructor's shape: a
    /// DER-encoded ECDSA signature over `SHA-256(msg)` for
    /// [`FfiWorkspace::create_with_p256_hardware_signer`], a 64-byte Ed25519 signature over
    /// `msg` for [`FfiWorkspace::create_with_hardware_signer`].
    fn sign_classical(
        &self,
        key_alias: String,
        msg: Vec<u8>,
    ) -> Result<Vec<u8>, FfiHardwareSignerError>;

    /// Non-exportability assertion: a conforming element MUST refuse to reveal the private
    /// bytes, returning [`FfiHardwareSignerError::Exportable`] if they can be read.
    fn assert_non_exportable(&self, key_alias: String) -> Result<(), FfiHardwareSignerError>;
}

/// Adapts a foreign [`FfiHardwareSigner`] to `capsule-core`'s `HardwareSigner`, so the core
/// composition (`P256HybridSigningKey::enroll`) drives the native element unchanged. Pure
/// delegation — every call forwards, and only the error type is translated.
struct ForeignHardwareSigner(Arc<dyn FfiHardwareSigner>);

impl HardwareSigner for ForeignHardwareSigner {
    fn enroll(&self, key_alias: String) -> Result<Vec<u8>, HardwareSignerError> {
        self.0.enroll(key_alias).map_err(Into::into)
    }
    fn classical_public_key(&self, key_alias: String) -> Result<Vec<u8>, HardwareSignerError> {
        self.0.classical_public_key(key_alias).map_err(Into::into)
    }
    fn sign_classical(
        &self,
        key_alias: String,
        msg: Vec<u8>,
    ) -> Result<Vec<u8>, HardwareSignerError> {
        self.0.sign_classical(key_alias, msg).map_err(Into::into)
    }
    fn assert_non_exportable(&self, key_alias: String) -> Result<(), HardwareSignerError> {
        self.0.assert_non_exportable(key_alias).map_err(Into::into)
    }
}

/// The per-platform **key-agreement** element (Secure Enclave `P256.KeyAgreement`, StrongBox
/// ECDH, TPM 2.0 ECDH), implemented by native Swift/Kotlin over the uniffi foreign-trait
/// boundary — the ECDH analogue of [`FfiHardwareSigner`], and this namespace's declaration of
/// `capsule-core`'s `HardwareKeyAgreement` contract.
///
/// It backs the hardware-bound classical half of the device **encryption** key:
/// the element holds a static P-256 private key and performs the ECDH, so the scalar never
/// leaves hardware, while Rust drives the software-sealed ML-KEM-768 half and the hybrid
/// combiner. Failures reuse [`FfiHardwareSignerError`], exactly as core's trait reuses its
/// signer error.
#[uniffi::export(with_foreign)]
pub trait FfiHardwareKeyAgreement: Send + Sync {
    /// Generate (or bind to) the hardware P-256 key-agreement keypair for `key_alias`,
    /// returning its public key as **uncompressed SEC1** (`0x04‖x‖y`, 65 bytes). Idempotent per
    /// alias.
    fn enroll(&self, key_alias: String) -> Result<Vec<u8>, FfiHardwareSignerError>;

    /// The uncompressed-SEC1 P-256 public key for an already-enrolled `key_alias`.
    fn public_key(&self, key_alias: String) -> Result<Vec<u8>, FfiHardwareSignerError>;

    /// ECDH against `peer_public` (the sender's ephemeral P-256 public key, uncompressed SEC1)
    /// with the hardware key for `key_alias`, returning the **raw 32-byte shared secret** (the
    /// big-endian x-coordinate, before any KDF).
    fn key_agreement(
        &self,
        key_alias: String,
        peer_public: Vec<u8>,
    ) -> Result<Vec<u8>, FfiHardwareSignerError>;

    /// Non-exportability assertion: a conforming element MUST refuse to reveal the private
    /// bytes, returning [`FfiHardwareSignerError::Exportable`] if they can be read.
    fn assert_non_exportable(&self, key_alias: String) -> Result<(), FfiHardwareSignerError>;
}

/// Adapts a foreign [`FfiHardwareKeyAgreement`] to `capsule-core`'s `HardwareKeyAgreement`, so
/// the core composition (`P256HybridDek::enroll`) drives the native element unchanged. Pure
/// delegation — only the error type is translated.
struct ForeignKeyAgreement(Arc<dyn FfiHardwareKeyAgreement>);

impl HardwareKeyAgreement for ForeignKeyAgreement {
    fn enroll(&self, key_alias: String) -> Result<Vec<u8>, HardwareSignerError> {
        self.0.enroll(key_alias).map_err(Into::into)
    }
    fn public_key(&self, key_alias: String) -> Result<Vec<u8>, HardwareSignerError> {
        self.0.public_key(key_alias).map_err(Into::into)
    }
    fn key_agreement(
        &self,
        key_alias: String,
        peer_public: Vec<u8>,
    ) -> Result<Vec<u8>, HardwareSignerError> {
        self.0
            .key_agreement(key_alias, peer_public)
            .map_err(Into::into)
    }
    fn assert_non_exportable(&self, key_alias: String) -> Result<(), HardwareSignerError> {
        self.0.assert_non_exportable(key_alias).map_err(Into::into)
    }
}

/// Parse the 32-byte software-sealed post-quantum seed every hardware composition takes, as a
/// typed error rather than a panic at the boundary.
fn parse_ml_seed(bytes: &[u8]) -> Result<[u8; 32], FfiError> {
    bytes.try_into().map_err(|_| FfiError::InvalidArgument {
        detail: "ml_seed must be exactly 32 bytes".into(),
    })
}

/// An escrow about to be replaced, with the secret that opens it.
#[derive(uniffi::Record)]
pub struct FfiReplacedEscrow {
    /// The bytes [`FfiSession::escrow_get`](crate::ffi::FfiSession::escrow_get) returned.
    pub escrow: Vec<u8>,
    /// Its recovery secret.
    pub recovery_secret: Vec<u8>,
}

impl FfiReplacedEscrow {
    fn recovery_key(self, ws: &Workspace) -> Result<Option<HybridSigningKey>, FfiError> {
        let secret = Zeroizing::new(self.recovery_secret);
        Ok(ws.open_recovery_key(&read_escrow(&self.escrow)?, &secret)?)
    }
}

fn read_escrow(bytes: &[u8]) -> Result<RootEscrow, FfiError> {
    RootEscrow::from_bytes(bytes).map_err(|e| FfiError::InvalidArgument {
        detail: format!("these bytes are not an escrow: {e}"),
    })
}

/// Smoke the **hardware-bound P-256 device encryption key** across the FFI seam:
/// enroll a key-agreement key in `hardware` under `key_alias`, publish the hybrid public key,
/// encapsulate a fresh shared secret to it **in software** (the sender side), then
/// **decapsulate through the element's ECDH**. Returns `true` iff the two secrets match —
/// proving the element's ECDH composes into the hybrid KEM without the private scalar leaving
/// hardware. `ml_seed` (32 bytes) is the software-sealed ML-KEM-768 half.
///
/// The DEK is not yet wired into workspace creation, so this focused round-trip is the
/// composition's on-device check — the DEK analogue of
/// [`FfiWorkspace::create_with_p256_hardware_signer`]. Every step is one `capsule-core` call.
#[uniffi::export]
pub fn p256_hardware_dek_round_trip(
    hardware: Arc<dyn FfiHardwareKeyAgreement>,
    key_alias: String,
    ml_seed: Vec<u8>,
) -> Result<bool, FfiError> {
    let seed = parse_ml_seed(&ml_seed)?;
    let dek = P256HybridDek::enroll(Arc::new(ForeignKeyAgreement(hardware)), key_alias, &seed)
        .map_err(|e| FfiError::Workspace {
            detail: format!("hardware P-256 DEK enrollment failed: {e}"),
        })?;
    let workspace_error = |e: capsule_core::crypto::CryptoError| FfiError::Workspace {
        detail: e.to_string(),
    };
    let (ciphertext, sender_secret) =
        encapsulate_to_p256_public(&dek.public_bytes()).map_err(workspace_error)?;
    let receiver_secret = dek.decapsulate(&ciphertext).map_err(workspace_error)?;
    let matched = sender_secret == receiver_secret;
    tracing::debug!(matched, "hardware P-256 DEK round trip");
    Ok(matched)
}

// ─── Small mirrors ───────────────────────────────────────────────────────────

/// Device hardware tier, selecting the Argon2id cost at wrap time. Mirrors core's `DeviceTier`
/// in this namespace (see the module docs on why it is not shared).
#[derive(Debug, Clone, Copy, uniffi::Enum)]
pub enum FfiDeviceTier {
    /// ≤ 2 GiB total RAM (entry-level Android / embedded).
    LowRam,
    /// Default for phones and laptops.
    Normal,
    /// ≥ 8 GiB; used when wrapping new escrow blobs from a desktop.
    Desktop,
}

impl From<FfiDeviceTier> for DeviceTier {
    fn from(tier: FfiDeviceTier) -> Self {
        match tier {
            FfiDeviceTier::LowRam => Self::LowRam,
            FfiDeviceTier::Normal => Self::Normal,
            FfiDeviceTier::Desktop => Self::Desktop,
        }
    }
}

/// A foreign client's self-reported build identity: its product id and own semver.
/// The git commit + dirty flag come from the core this app links, together composing the
/// `client_id/semver+commit` `client_version` every manifest carries — so a defect in a shipped
/// app build is traceable across the assets it produced.
#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiClientBuild {
    /// The app's product id, e.g. `capsule-ios`.
    pub client_id: String,
    /// The app's own semantic version, e.g. `1.4.2`.
    pub semver: String,
}

/// One album this workspace holds key material for.
#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiAlbum {
    /// Album id (UUID string).
    pub album_id: String,
    /// Display name, which lives only in the client's own state — it never crosses the wire.
    pub name: String,
}

/// The verification verdict, flattened for FFI (reasons as stable reason-code strings).
#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiVerifyOutcome {
    /// The asset verified and may enter the trusted set.
    Accept,
    /// The asset is permanently rejected (quarantined); `reason` is the reason code.
    TerminalReject {
        /// Stable reason-code string (e.g. `RemovedWriter`).
        reason: String,
    },
    /// The asset is recoverable-pending (held + retried); `reason` is the reason code.
    Pending {
        /// Stable reason-code string (e.g. `AmkNotYetLocal`).
        reason: String,
    },
}

impl From<VerifyOutcome> for FfiVerifyOutcome {
    fn from(outcome: VerifyOutcome) -> Self {
        match outcome {
            VerifyOutcome::Accept => Self::Accept,
            VerifyOutcome::TerminalReject(reason) => Self::TerminalReject {
                reason: format!("{reason:?}"),
            },
            VerifyOutcome::Pending(reason) => Self::Pending {
                reason: format!("{reason:?}"),
            },
        }
    }
}

// ─── Seal + import → upload bridge ───────────────────────────────────────────

/// One transferable blob of a sealed asset, paired with the `POST /upload` body that declares
/// it. Hand [`request`](Self::request) and [`bytes`](Self::bytes) straight to
/// [`FfiSession::upload`](crate::ffi::FfiSession::upload) — this record exists so an app never
/// has to assemble a manifest envelope itself.
///
/// The blobs come back in **ladder order**: the metadata blob (T0 — the index tier that makes
/// the asset visible), then derivatives (T1), then the original (T2).
///
/// [`bytes`](Self::bytes) holds each blob whole, the original included, so an original costs
/// its full size in memory here. [`FfiSession::push_asset`](crate::ffi::FfiSession::push_asset)
/// pushes the same blobs with the original streamed, and is the path for an original of any
/// size.
#[derive(uniffi::Record)]
pub struct FfiUploadBlob {
    /// The ladder tier this blob occupies (`index` / `preview` / `original`).
    pub tier: String,
    /// The blob's content address (lowercase hex) — the value the server dedups on.
    pub hash: String,
    /// The `POST /upload` body for this blob, with the manifest envelope already projected.
    pub request: FfiUploadRequest,
    /// The bytes to transfer.
    pub bytes: Vec<u8>,
}

// ─── Sync-apply ──────────────────────────────────────────────────────────────

/// One remote feed entry to apply, as a sync feed delivers it.
///
/// `album_id` and the two id-bearing fields carry the feed's own **16-byte UUID** form (the
/// `bytes album_id` of `capsule.sync.v1.SyncEntry`), so an entry from
/// [`FfiSession::sync_pull`](crate::ffi::FfiSession::sync_pull) is passed through unchanged.
#[derive(Debug, uniffi::Record)]
pub struct FfiSyncEntry {
    /// The album the feed claims this entry belongs to — 16 raw UUID bytes. Cross-checked
    /// against the manifest by the chokepoint itself, never trusted on its own.
    pub album_id: Vec<u8>,
    /// The signed `AssetManifest` as opaque canonical CBOR, carried verbatim.
    pub manifest_cbor: Vec<u8>,
    /// The sealed metadata blob the manifest commits to.
    pub metadata_blob: Vec<u8>,
    /// The asset's original ciphertext. Required: the chokepoint's content-integrity step
    /// hashes it against the manifest's declared content address, and there is no variant of
    /// that check which skips it — so fetch the original blob before applying.
    ///
    /// It crosses whole, so this record costs the original's full size in memory. An original
    /// of any size is received with
    /// [`FfiSession::fetch_blob_to_path`](crate::ffi::FfiSession::fetch_blob_to_path), and
    /// applied and opened from that file with an [`FfiSyncHead`] through
    /// [`FfiWorkspace::apply_sync_entry_from_file`] and [`FfiWorkspace::open_synced_original`],
    /// in bounded memory.
    pub original_ciphertext: Vec<u8>,
    /// The 32-byte provenance head your catalog already holds for this asset, or `None` if it
    /// has never seen it. This is what decides replay and fork; feed back
    /// [`FfiAssetFacts::provenance_head`] after a successful apply.
    pub local_chain_head: Option<Vec<u8>>,
}

/// One remote feed entry whose original is **on disk** rather than in hand: an
/// [`FfiSyncEntry`] without its `original_ciphertext`, which
/// [`FfiWorkspace::apply_sync_entry_from_file`] and [`FfiWorkspace::open_synced_original`] read
/// from the file [`FfiSession::fetch_blob_to_path`](crate::ffi::FfiSession::fetch_blob_to_path)
/// produced, in memory bounded by one STREAM chunk whatever the original's size.
#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiSyncHead {
    /// As [`FfiSyncEntry::album_id`].
    pub album_id: Vec<u8>,
    /// As [`FfiSyncEntry::manifest_cbor`].
    pub manifest_cbor: Vec<u8>,
    /// As [`FfiSyncEntry::metadata_blob`].
    pub metadata_blob: Vec<u8>,
    /// As [`FfiSyncEntry::local_chain_head`].
    pub local_chain_head: Option<Vec<u8>>,
}

/// How [`FfiWorkspace::open_synced_original`] resolved. Only `Opened` leaves anything at the
/// destination path.
// `Opened` and the other verdicts carry a whole flattened facts record or apply outcome; see
// `FfiSyncApplyOutcome` for why the payload is not boxed.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiOpenedOriginal {
    /// Verified end to end and decrypted: the destination now holds the original's plaintext,
    /// which hashes to the signed sidecar's digest.
    Opened {
        /// The verified facts of the entry.
        facts: FfiAssetFacts,
    },
    /// The entry did not apply, exactly as
    /// [`apply_sync_entry`](FfiWorkspace::apply_sync_entry) would say: held pending or
    /// quarantined. A ciphertext file that is not the original the manifest commits to is
    /// quarantined as `Rejected.CiphertextHashMismatch`.
    Refused {
        /// The verdict, never `Applied`.
        outcome: FfiSyncApplyOutcome,
    },
    /// The entry applied and the file is the one it names, but it does not open.
    Undecryptable {
        /// The verified facts of the entry.
        facts: FfiAssetFacts,
        /// Why, which decides what the app offers.
        state: FfiUnreadable,
    },
    /// The file is not the one the entry names, and a custody receipt this library holds says the
    /// server did hold that one. Keep the file and report it.
    AddressDisagreement {
        /// The asset, as a UUID string.
        asset_id: String,
        /// The content address the entry and the receipt name.
        expected: String,
    },
    /// The ciphertext opened, but the plaintext does not hash to the signed sidecar's digest.
    DigestMismatch {
        /// The verified facts of the entry.
        facts: FfiAssetFacts,
    },
}

/// What a sealed blob that will not open is: exactly one of these, each with its own action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiUnreadable {
    /// The copy is damaged: fetch it again.
    Corrupt,
    /// It needs a newer version of Capsule: keep it and offer the update.
    Unsupported,
    /// It is not the blob its record describes: only its author can repair it.
    BadStructure,
    /// Its key is not on this device yet: wait for it.
    KeyNotHeld,
    /// The key held for it is another one: fetch the album key again.
    WrongKey,
    /// Its author sealed it badly: only its author can repair it.
    SealedBad,
}

impl From<Unreadable> for FfiUnreadable {
    fn from(state: Unreadable) -> Self {
        match state {
            Unreadable::Corrupt => Self::Corrupt,
            Unreadable::Unsupported => Self::Unsupported,
            Unreadable::BadStructure => Self::BadStructure,
            Unreadable::KeyNotHeld => Self::KeyNotHeld,
            Unreadable::WrongKey => Self::WrongKey,
            Unreadable::SealedBad => Self::SealedBad,
        }
    }
}

impl<W> From<RemoteOriginal<W>> for FfiOpenedOriginal {
    fn from(original: RemoteOriginal<W>) -> Self {
        match original {
            RemoteOriginal::Opened { facts, .. } => Self::Opened {
                facts: (*facts).into(),
            },
            RemoteOriginal::Refused(outcome) => Self::Refused {
                outcome: outcome.into(),
            },
            RemoteOriginal::Undecryptable { facts, state } => Self::Undecryptable {
                facts: (*facts).into(),
                state: state.into(),
            },
            RemoteOriginal::AddressDisagreement { asset_id, expected } => {
                Self::AddressDisagreement {
                    asset_id: asset_id.to_string(),
                    expected: expected.to_hex(),
                }
            }
            RemoteOriginal::DigestMismatch { facts } => Self::DigestMismatch {
                facts: (*facts).into(),
            },
        }
    }
}

impl FfiSyncHead {
    /// The entry's structural arguments, parsed: the album id and the caller's chain head.
    /// Cheap, so a verb checks them before it reads any file.
    fn parsed(&self) -> Result<(Uuid, Option<Hash32>), FfiError> {
        Ok((
            uuid_from_bytes("album_id", &self.album_id)?,
            chain_head(self.local_chain_head.as_deref())?,
        ))
    }

    /// The core head for this entry, its original named by `original_ciphertext_hash`.
    fn remote(&self, original_ciphertext_hash: Hash32) -> Result<RemoteHead<'_>, FfiError> {
        let (album_id, local_chain_head) = self.parsed()?;
        Ok(RemoteHead {
            album_id,
            manifest_cbor: &self.manifest_cbor,
            metadata_blob: &self.metadata_blob,
            original_ciphertext_hash,
            local_chain_head,
        })
    }
}

/// The verified facts one applied entry contributes, flattened for a catalog upsert.
#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiAssetFacts {
    /// The asset id (UUID string).
    pub asset_id: String,
    /// The album id (UUID string).
    pub album_id: String,
    /// The AMK epoch the asset is sealed under.
    pub amk_version: u32,
    /// The original's ciphertext content address (lowercase hex).
    pub ciphertext_hash: String,
    /// The original's plaintext length in bytes.
    pub plaintext_size: u64,
    /// The head manifest's lifecycle action (`create`, `metadata-update`, `delete`, …).
    pub action: String,
    /// RFC3339 authoring timestamp of the head manifest.
    pub timestamp: String,
    /// The device that authored it (UUID string), resolved in the signed device directory.
    pub created_by_device: String,
    /// The 32-byte provenance head this entry establishes — persist it and pass it back as
    /// [`FfiSyncEntry::local_chain_head`] next time.
    pub provenance_head: Vec<u8>,
    /// The decrypted, signature-checked metadata.
    ///
    /// `None` exactly when the action mints no metadata blob — a `delete` tombstone or a
    /// `trash-restore`. Those are fully-verified entries that simply carry no metadata, so an
    /// app applies the lifecycle change and leaves the row's metadata as it stands.
    pub metadata: Option<FfiAssetMetadata>,
    /// Whether this workspace now holds the asset at this entry's record: it adopted the
    /// entry, writing the asset's chain, sidecar, sealed metadata and original under `media/`
    /// and its index row and user tags into the library catalog, so the trash verbs and tag
    /// edits work on it. When `true` the catalog already describes the asset and an app writes
    /// nothing of its own for it. Edits this device made on an older record, which the server
    /// refused, are then made again on this one, and the asset is ready to send. When `false` (an
    /// asset first seen past its create, one several records behind, or a verb that applies
    /// without adopting) the facts are the app's to upsert. Either asset is adopted from its
    /// earlier records:
    /// [`FfiSession::fetch_provenance_history`](crate::ffi::FfiSession::fetch_provenance_history),
    /// then [`FfiWorkspace::open_synced_history`].
    #[uniffi(default = false)]
    pub adopted: bool,
}

/// The decrypted sidecar's facts, flattened for a catalog upsert.
#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiAssetMetadata {
    /// Sidecar schema version.
    pub sidecar_schema: u16,
    /// The original's MIME type.
    pub content_type: String,
    /// RFC3339 capture time the asset is dated by: the user's correction when one is recorded,
    /// else the as-imported value. Without an offset when nobody recorded one: such a time is
    /// what the camera's clock showed, and is shown as that.
    pub capture_timestamp: String,
    /// Pixel width, when the sidecar records dimensions.
    pub width: Option<u32>,
    /// Pixel height, when the sidecar records dimensions.
    pub height: Option<u32>,
    /// LQIP chromahash bytes — renderable the instant metadata syncs, at zero extra request.
    pub lqip_chromahash: Option<Vec<u8>>,
    /// LQIP dominant colour, as three RGB bytes.
    pub lqip_dominant_color: Option<Vec<u8>>,
    /// The caption LWW register's current value, if any.
    pub caption: Option<String>,
    /// The user-tag OR-set's current members, sorted.
    pub tags: Vec<String>,
    /// The rating LWW register's current value, if any.
    pub rating: Option<u8>,
    /// Whether the asset is hidden from default views.
    pub hidden: bool,
}

impl From<SidecarV1> for FfiAssetMetadata {
    fn from(sidecar: SidecarV1) -> Self {
        let capture_timestamp = sidecar.effective_capture_timestamp().to_owned();
        Self {
            sidecar_schema: sidecar.sidecar_schema,
            content_type: sidecar.content_type,
            capture_timestamp,
            width: sidecar.dimensions.as_ref().map(|d| d.width),
            height: sidecar.dimensions.as_ref().map(|d| d.height),
            lqip_chromahash: sidecar.lqip.as_ref().map(|l| l.chromahash.clone()),
            lqip_dominant_color: sidecar.lqip.as_ref().map(|l| l.dominant_color.to_vec()),
            caption: sidecar.caption.get().cloned(),
            tags: sidecar.tags_user.value().into_iter().collect(),
            rating: sidecar.rating.get().copied(),
            hidden: sidecar.hidden.get().copied().unwrap_or(false),
        }
    }
}

impl From<RemoteAssetFacts> for FfiAssetFacts {
    fn from(facts: RemoteAssetFacts) -> Self {
        Self {
            asset_id: facts.asset_id.to_string(),
            album_id: facts.album_id.to_string(),
            amk_version: facts.amk_version,
            ciphertext_hash: facts.ciphertext_hash.to_hex(),
            plaintext_size: facts.plaintext_size,
            action: wire_enum(&facts.action),
            timestamp: facts.timestamp,
            created_by_device: facts.created_by_device.to_string(),
            provenance_head: facts.provenance_head.as_bytes().to_vec(),
            metadata: facts.sidecar.map(FfiAssetMetadata::from),
            adopted: false,
        }
    }
}

impl FfiSyncApplyOutcome {
    /// This verdict with its facts marked [`adopted`](FfiAssetFacts::adopted) when `adoption`
    /// left the workspace holding the asset.
    fn adopted(mut self, adoption: Option<Adoption>) -> Self {
        if let Self::Applied { facts } = &mut self {
            facts.adopted = adoption.is_some_and(Adoption::holds);
        }
        self
    }
}

/// How applying one remote entry resolved — the three verdicts the client validation duties
/// permit. There is no "ignored" case: a failure is always a named quarantine or a hold.
// The `Applied` variant is a whole flattened facts record and the refusal variants are two
// strings, so the sizes are inherently lopsided. Boxing the payload is the usual fix and is not
// available here: uniffi lowers a record by value, and an indirection it cannot express would
// buy nothing on a type that crosses the FFI boundary once per feed entry.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, uniffi::Enum)]
pub enum FfiSyncApplyOutcome {
    /// Verified end to end; upsert the facts.
    Applied {
        /// The verified facts.
        facts: FfiAssetFacts,
    },
    /// Authorization is intact but the epoch's AMK has not arrived locally yet. Hold and retry
    /// — never quarantine.
    Pending {
        /// Stable reason-code string (`AmkNotYetLocal`).
        reason: String,
    },
    /// Refused. `reason` is a stable, switchable code; `detail` is English developer text.
    Quarantined {
        /// A stable code, dotted where a sub-reason applies — e.g. `Rejected.ForgedChain`,
        /// `Binding.BlobHashMismatch`, `Binding.Unreadable.WrongKey` (the last part is an
        /// `FfiUnreadable`), `SidecarSignature`, `LegacyInheritedDevice` (a pre-fix
        /// continuation attributed to the wrong device of the same account; not a forgery),
        /// `Purged` (this device purged the asset; its tombstone refuses every later entry).
        reason: String,
        /// English detail, when the refusal carries one (a parse message, an album or asset id).
        detail: Option<String>,
    },
}

impl From<SyncApplyOutcome> for FfiSyncApplyOutcome {
    fn from(outcome: SyncApplyOutcome) -> Self {
        match outcome {
            SyncApplyOutcome::Applied(facts) => Self::Applied {
                facts: (*facts).into(),
            },
            SyncApplyOutcome::Pending(reason) => Self::Pending {
                reason: format!("{reason:?}"),
            },
            SyncApplyOutcome::Quarantined(reason) => {
                let (reason, detail) = match reason {
                    QuarantineReason::MalformedManifest(detail) => {
                        ("MalformedManifest".to_string(), Some(detail))
                    }
                    QuarantineReason::NewerVersion(newer) => {
                        ("NewerVersion".to_string(), Some(newer.to_string()))
                    }
                    QuarantineReason::UnknownAlbum(album) => {
                        ("UnknownAlbum".to_string(), Some(album.to_string()))
                    }
                    QuarantineReason::Rejected(reject) => (format!("Rejected.{reject:?}"), None),
                    QuarantineReason::LegacyInheritedDevice {
                        named_device,
                        signing_device,
                        record_hash,
                    } => (
                        "LegacyInheritedDevice".to_string(),
                        Some(format!(
                            "record {record_hash} names device {named_device} but was signed by \
                             device {signing_device}; the chain stalls at this record"
                        )),
                    ),
                    QuarantineReason::Binding(BindingReject::Unreadable(state)) => {
                        (format!("Binding.Unreadable.{state:?}"), None)
                    }
                    QuarantineReason::Binding(binding) => (format!("Binding.{binding:?}"), None),
                    QuarantineReason::MalformedSidecar(detail) => {
                        ("MalformedSidecar".to_string(), Some(detail))
                    }
                    QuarantineReason::SidecarSignature => ("SidecarSignature".to_string(), None),
                    QuarantineReason::Purged(asset) => {
                        ("Purged".to_string(), Some(asset.to_string()))
                    }
                };
                Self::Quarantined { reason, detail }
            }
        }
    }
}

// ─── Labels and regions ──────────────────────────────────────────────────────

/// A region's outline, in coordinates normalized to `[0, 1]` over the original's display
/// orientation. Mirrors `capsule_core::sidecar::RegionShape`, single precision included, so a
/// shape that validates on one side validates on the other.
#[derive(Debug, Clone, Copy, PartialEq, uniffi::Enum)]
pub enum FfiRegionShape {
    /// A circle centred at `(cx, cy)` (fractions of width and height) with radius `r`, a
    /// fraction of the image's shorter side.
    Circle {
        /// Centre, horizontal.
        cx: f32,
        /// Centre, vertical.
        cy: f32,
        /// Radius.
        r: f32,
    },
    /// A rectangle with its top-left corner at `(x, y)`.
    Rect {
        /// Left edge.
        x: f32,
        /// Top edge.
        y: f32,
        /// Width.
        w: f32,
        /// Height.
        h: f32,
    },
}

impl From<FfiRegionShape> for RegionShape {
    fn from(shape: FfiRegionShape) -> Self {
        match shape {
            FfiRegionShape::Circle { cx, cy, r } => Self::Circle { cx, cy, r },
            FfiRegionShape::Rect { x, y, w, h } => Self::Rect { x, y, w, h },
        }
    }
}

impl From<RegionShape> for FfiRegionShape {
    fn from(shape: RegionShape) -> Self {
        match shape {
            RegionShape::Circle { cx, cy, r } => Self::Circle { cx, cy, r },
            RegionShape::Rect { x, y, w, h } => Self::Rect { x, y, w, h },
        }
    }
}

/// One live region of an asset and its labels.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct FfiRegion {
    /// The region id (UUIDv7, minted fresh per create, never reused).
    pub region_id: String,
    /// The outline.
    pub shape: FfiRegionShape,
    /// The region's labels, sorted.
    pub labels: Vec<String>,
}

impl FfiRegion {
    fn new(region_id: Uuid, region: &Region) -> Self {
        Self {
            region_id: region_id.to_string(),
            shape: region.shape.into(),
            labels: region.labels.value().into_iter().collect(),
        }
    }
}

/// What a label attaches to beyond the asset itself, whose own labels are its user tags. The
/// label rule is the same at every level.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FfiLabelTarget {
    /// A region of an asset.
    Region {
        /// The asset (UUID string).
        asset_id: String,
        /// The region (UUID string).
        region_id: String,
    },
    /// A stack (UUID string).
    Stack {
        /// The stack.
        stack_id: String,
    },
    /// A container album (UUID string).
    Album {
        /// The album.
        album_id: String,
    },
}

/// A label target with its ids parsed.
#[derive(Debug, Clone, Copy)]
enum LabelTarget {
    Region { asset_id: Uuid, region_id: Uuid },
    Stack(Uuid),
    Album(Uuid),
}

impl TryFrom<&FfiLabelTarget> for LabelTarget {
    type Error = FfiError;

    fn try_from(target: &FfiLabelTarget) -> Result<Self, FfiError> {
        Ok(match target {
            FfiLabelTarget::Region {
                asset_id,
                region_id,
            } => Self::Region {
                asset_id: parse_uuid("asset_id", asset_id)?,
                region_id: parse_uuid("region_id", region_id)?,
            },
            FfiLabelTarget::Stack { stack_id } => Self::Stack(parse_uuid("stack_id", stack_id)?),
            FfiLabelTarget::Album { album_id } => Self::Album(parse_uuid("album_id", album_id)?),
        })
    }
}

/// Why a label or region edit was refused ([`FfiError::Label`]). Nothing was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiLabelRefusal {
    /// The asset, region, stack or album does not exist, or no longer does.
    NotFound,
    /// The label is empty once trimmed.
    LabelEmpty,
    /// The normalized label is this many UTF-8 bytes, past the 256-byte bound.
    LabelTooLong {
        /// The normalized label's length.
        bytes: u64,
    },
    /// A coordinate is not a finite number in `[0, 1]`.
    RegionOutOfRange,
    /// A radius, width or height is zero.
    RegionEmpty,
    /// The shape extends past an edge of the image.
    RegionPastEdge,
}

/// A label or region verb's failure: the refusals an editor names as [`FfiError::Label`],
/// everything else as the workspace failure it is.
fn label_error(error: LifecycleError) -> FfiError {
    let refusal = match &error {
        LifecycleError::NotFound(_) => FfiLabelRefusal::NotFound,
        LifecycleError::InvalidLabel(LabelError::Empty) => FfiLabelRefusal::LabelEmpty,
        LifecycleError::InvalidLabel(LabelError::TooLong(bytes)) => FfiLabelRefusal::LabelTooLong {
            bytes: u64::try_from(*bytes).unwrap_or(u64::MAX),
        },
        LifecycleError::InvalidRegion(RegionError::OutOfRange) => FfiLabelRefusal::RegionOutOfRange,
        LifecycleError::InvalidRegion(RegionError::Empty) => FfiLabelRefusal::RegionEmpty,
        LifecycleError::InvalidRegion(RegionError::PastEdge) => FfiLabelRefusal::RegionPastEdge,
        _ => return error.into(),
    };
    tracing::debug!(?refusal, %error, "ffi: label edit refused");
    FfiError::Label {
        refusal,
        detail: error.to_string(),
    }
}

/// The labels `target` carries, sorted.
fn target_labels(ws: &Workspace, target: LabelTarget) -> Result<Vec<String>, LifecycleError> {
    Ok(match target {
        LabelTarget::Region {
            asset_id,
            region_id,
        } => ws
            .regions(&asset_id)
            .into_iter()
            .find(|(id, _)| *id == region_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("region {region_id} of {asset_id}")))?
            .1
            .labels
            .value()
            .into_iter()
            .collect(),
        LabelTarget::Stack(stack_id) => ws.stack_labels(stack_id)?.into_iter().collect(),
        LabelTarget::Album(album_id) => ws.album_labels(&album_id)?.into_iter().collect(),
    })
}

/// `asset_id`'s live regions, oldest first, or [`LifecycleError::NotFound`] for an asset the
/// workspace does not hold.
fn asset_regions(ws: &Workspace, asset_id: Uuid) -> Result<Vec<FfiRegion>, LifecycleError> {
    if ws.asset(&asset_id).is_none() {
        return Err(LifecycleError::NotFound(format!("asset {asset_id}")));
    }
    // Region ids are UUIDv7 and the map is ordered by id, so id order is creation order.
    Ok(ws
        .regions(&asset_id)
        .iter()
        .map(|(id, region)| FfiRegion::new(*id, region))
        .collect())
}

// ─── Trash ───────────────────────────────────────────────────────────────────

/// One asset in the trash, as its latest signed `delete` record describes it.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiTrashEntry {
    /// The trashed asset (UUID string).
    pub asset_id: String,
    /// When the `delete` was signed (RFC 3339, UTC).
    pub deleted_at: String,
    /// The signed retention floor (RFC 3339, UTC): a restore is refused at or after it. `None`
    /// for a `delete` that carries no readable window, which never expires.
    pub retention_until: Option<String>,
    /// Whether a restore is accepted now, by this device's clock. Computed by the workspace so
    /// no app re-implements the window; the server judges the same floor by its own clock.
    pub restorable: bool,
}

impl FfiTrashEntry {
    fn new(entry: &TrashEntry, now: Timestamp) -> Self {
        Self {
            asset_id: entry.asset_id.to_string(),
            deleted_at: entry.deleted_at.to_string(),
            retention_until: entry.retention_until.map(|until| until.to_string()),
            restorable: entry.is_restorable_at(now),
        }
    }
}

/// A file that did not go to the trash, or come back from it, with its photo.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiLeftFile {
    /// The file's own asset (UUID string).
    pub asset_id: String,
    /// The photo it is attached to (UUID string).
    pub photo: String,
    /// The name it was imported under.
    pub name: Option<String>,
    /// Whether the file is in the trash and the photo is not, or the other way round. In the trash it
    /// is purged once its time is over.
    pub in_trash: bool,
    /// Why, in English.
    pub reason: String,
}

/// What a [`FfiWorkspace::purge_asset`] did.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiPurgeOutcome {
    /// The purged asset (UUID string).
    pub asset_id: String,
    /// The signed shorter-retention `delete` an early purge appended, as the opaque canonical
    /// CBOR provenance record [`FfiWorkspace::provenance_head`] would have returned. It goes to
    /// the album's ops surface so the server may purge too, through
    /// [`FfiSession::deliver_purge`](super::FfiSession::deliver_purge), which sends it with any
    /// `delete` it chains onto that the server never saw; when that delivery fails,
    /// [`FfiWorkspace::purged_record`] hands the same record back from the kept chain. `None`
    /// when the window had closed.
    pub reissue_record: Option<Vec<u8>>,
}

/// A sync that drained the feed to its head, the evidence [`FfiWorkspace::expired_trash`]
/// needs before it judges a retention deadline.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiFeedDrain {
    /// The latest server `changed_at` the drain saw (RFC 3339), or `None` for a drain that saw
    /// no entry. Deadlines are judged at it alone, never by this device's clock, so with
    /// `None` nothing has expired.
    pub latest_changed_at: Option<String>,
    /// Every asset the server's feed lists, keyed by its id as the feed names it, with the
    /// `manifest_cbor` of its latest entry (empty for an entry that carries no record). An
    /// asset whose latest `delete` is not that head or before it is a held delete, which
    /// never expires. Ids that are not UUIDs name no asset of this workspace and are ignored.
    ///
    /// The map must cover the whole feed: a drain from the feed's start (no cursor), or the
    /// heads this app kept, entry by entry, across every cursored drain since one. A drain
    /// resumed from a cursor lists only the assets that changed after it, so passing it alone
    /// leaves out every asset whose `delete` an earlier sync indexed: each is judged held and
    /// never expires, and the trash grows until the user empties it. That loses nothing, but
    /// the sweep stops working.
    pub server_heads: HashMap<String, Vec<u8>>,
    /// When the server purges each asset in its trash (RFC 3339, on its clock), keyed as
    /// `server_heads` is and covering as much: an entry's `changed_at` and its `retention_secs`
    /// after it. The server counts the window from when it received the delete, so a deadline is
    /// read here and never from the record. An asset with none here does not expire.
    #[uniffi(default)]
    pub deadlines: HashMap<String, String>,
}

impl FfiFeedDrain {
    fn parse(&self) -> Result<FeedDrain, FfiError> {
        let latest_changed_at = self
            .latest_changed_at
            .as_deref()
            .map(str::parse::<Timestamp>)
            .transpose()
            .map_err(|e| FfiError::InvalidArgument {
                detail: format!("latest_changed_at: not an RFC 3339 timestamp ({e})"),
            })?;
        let server_heads = self
            .server_heads
            .iter()
            .filter_map(|(asset_id, head)| {
                let asset_id = Uuid::parse_str(asset_id).ok()?;
                let head = (!head.is_empty()).then(|| hash_bytes(head));
                Some((asset_id, head))
            })
            .collect();
        let deadlines = self
            .deadlines
            .iter()
            .filter_map(|(asset_id, at)| Some((Uuid::parse_str(asset_id).ok()?, at)))
            .map(|(asset_id, at)| {
                let at = at
                    .parse::<Timestamp>()
                    .map_err(|e| FfiError::InvalidArgument {
                        detail: format!("deadlines: not an RFC 3339 timestamp ({e})"),
                    })?;
                Ok((asset_id, at))
            })
            .collect::<Result<_, FfiError>>()?;
        Ok(FeedDrain {
            latest_changed_at,
            server_heads,
            deadlines,
        })
    }
}

/// Why a trash verb was refused ([`FfiError::Trash`]). Nothing was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiTrashRefusal {
    /// The workspace holds no such asset.
    NotFound,
    /// The asset is not in the trash: a restore has nothing to undo, and a purge never skips
    /// the trash.
    NotInTrash,
    /// The signed retention window has closed, so the asset can no longer be restored. It
    /// stays in the trash until it is purged.
    RetentionElapsed,
}

/// A trash verb's failure: the refusals a trash view names as [`FfiError::Trash`], everything
/// else as the workspace failure it is.
pub(super) fn trash_error(error: LifecycleError) -> FfiError {
    let (refusal, code, retention_until) = match &error {
        LifecycleError::NotFound(_) => (FfiTrashRefusal::NotFound, None, None),
        LifecycleError::NotInTrash(_) => (FfiTrashRefusal::NotInTrash, None, None),
        LifecycleError::RetentionElapsed {
            retention_until, ..
        } => (
            FfiTrashRefusal::RetentionElapsed,
            Some(capsule_i18n::error_codes::UPLOAD_RETENTION_ELAPSED.to_owned()),
            Some(retention_until.clone()),
        ),
        _ => return error.into(),
    };
    tracing::debug!(?refusal, %error, "ffi: trash verb refused");
    FfiError::Trash {
        refusal,
        code,
        retention_until,
        detail: error.to_string(),
    }
}

// ─── The workspace object ────────────────────────────────────────────────────

/// A Capsule workspace, callable from Swift/Kotlin: the durable library at a filesystem root
/// plus everything an app does with it.
///
/// `Workspace` mutates through `&mut self` while uniffi objects expose only `&self`; the
/// `Mutex` supplies the interior mutability and serializes concurrent foreign calls.
#[derive(uniffi::Object)]
pub struct FfiWorkspace {
    inner: Mutex<Workspace>,
    /// The library's root, for what is answered without waiting for the lock.
    root: PathBuf,
    /// Where imports publish their stages, outside the lock an import holds.
    stages: Arc<StageFeed>,
}

#[uniffi::export]
impl FfiWorkspace {
    /// Subscribe to the stages of every import this workspace runs from now on. While nobody is
    /// subscribed, no event and no provisional thumbnail is made.
    pub fn import_events(&self) -> Arc<FfiImportSubscription> {
        self.stages.subscribe()
    }

    /// The thumbnail to show for `asset_id` while its import is still sealing the original, or
    /// `None` when there is none: before `ThumbnailReady`, and from `Done` on, when the signed
    /// derivative takes over. Never waits for a running import. The file is an AVIF that nobody
    /// signed; it must not leave the device.
    pub fn provisional_thumbnail_path(&self, asset_id: String) -> Result<Option<String>, FfiError> {
        let asset_id = parse_uuid("asset_id", &asset_id)?;
        let path = capsule_library::library::provisional_thumbnail_path(&self.root, &asset_id);
        Ok(path.is_file().then(|| path.to_string_lossy().into_owned()))
    }
}

impl FfiWorkspace {
    /// Open `entry`'s original to `destination_path` and adopt the entry, with `history` for an
    /// asset held several records behind it.
    fn open_and_adopt(
        &self,
        entry: &FfiSyncHead,
        history: &[Vec<u8>],
        ciphertext_path: String,
        destination_path: String,
    ) -> Result<FfiOpenedOriginal, FfiError> {
        let source = PathBuf::from(ciphertext_path);
        let destination = PathBuf::from(destination_path);
        // The claim the chokepoint checks first is the manifest's own content address, because
        // nothing has read the file yet. It is a claim only: `open_remote_original_from` hashes
        // every byte it decrypts and refuses the original unless that hash is this address. A
        // record that does not decode is quarantined by the apply before the claim is looked at.
        let committed = ProvenanceRecord::decode(&entry.manifest_cbor)
            .map_or(Hash32::from_bytes([0; 32]), |record| {
                record.manifest.core.ciphertext_hash
            });
        let head = entry.remote(committed)?;
        let ciphertext = std::fs::File::open(&source)
            .map_err(|e| local_io("opening the ciphertext file", &source, &e))?;
        let (spool, sink) = Spool::beside(&destination)?;
        self.with(|ws| {
            let (facts, sink) = match ws.open_remote_original_from(head, ciphertext, sink) {
                Ok(RemoteOriginal::Opened { facts, plaintext }) => (facts, plaintext),
                Ok(refused) => {
                    tracing::warn!(source = %source.display(), "ffi: synced original not opened; nothing placed");
                    return Ok(refused.into());
                }
                Err(error) => return Err(error.into()),
            };
            finish(sink)
                .and_then(|()| spool.place(&destination))
                .map_err(|e| local_io("moving the original into place at", &destination, &e))?;
            tracing::info!(
                asset_id = %facts.asset_id,
                destination = %destination.display(),
                "ffi: synced original verified and opened to disk"
            );
            // Still under the lock the open took, so the workspace is the one that verified it.
            let (_, adoption) = ws.adopt_remote_history(head, history, &destination)?;
            let mut facts = FfiAssetFacts::from(*facts);
            facts.adopted = adoption.is_some_and(Adoption::holds);
            Ok(FfiOpenedOriginal::Opened { facts })
        })
    }

    /// Every held asset's chain head, as a re-announcement sends it.
    pub(super) fn held_manifests(&self) -> Result<Vec<HeldManifest>, FfiError> {
        self.with(|ws| Ok(held_manifests(ws)?))
    }

    /// Run `f` under the workspace lock, surfacing a poisoned lock as a typed error rather
    /// than a panic across the boundary.
    pub(super) fn with<T>(
        &self,
        f: impl FnOnce(&mut Workspace) -> Result<T, FfiError>,
    ) -> Result<T, FfiError> {
        let mut guard = self.inner.lock().map_err(|_| FfiError::Workspace {
            detail: "workspace lock poisoned".into(),
        })?;
        f(&mut guard)
    }

    fn wrap(mut workspace: Workspace) -> Arc<Self> {
        let stages = StageFeed::new();
        workspace.observe_import(Some(stages.clone()));
        Arc::new(Self {
            root: workspace.root().to_path_buf(),
            stages,
            inner: Mutex::new(workspace),
        })
    }

    /// The asset's upload bundle, built under the lock and returned owned, so a push drives it
    /// across the network without holding the workspace. Its original is a re-derivable
    /// source, never a buffer.
    pub(super) fn bundle(&self, asset_id: &str) -> Result<UploadBundle, FfiError> {
        let asset_id = parse_uuid("asset_id", asset_id)?;
        self.with(|ws| Ok(ws.upload_bundle(&asset_id)?))
    }

    /// Forget `asset_id`'s upload source guard, under the lock: every blob of its bundle is
    /// `Completed`, or nothing will re-derive its original again. Forgetting it is
    /// housekeeping, so a refusal costs a log line, never the push it follows.
    pub(super) fn release_upload_guard(&self, asset_id: &Uuid) {
        match self.with(|ws| Ok(ws.release_upload_guard(asset_id)?)) {
            Ok(released) => {
                tracing::debug!(%asset_id, released, "ffi: the original's upload guard released");
            }
            Err(error) => {
                tracing::warn!(%asset_id, %error, "ffi: the original's upload guard could not be released");
            }
        }
    }

    /// Re-seal a create the server `refused` at the album's current epoch, under the lock
    /// (issue #822).
    ///
    /// A re-seal that cannot happen is reported as the push failure it is: an
    /// [`FfiError::Upload`] carrying the server's code, with a detail naming why the asset
    /// cannot be re-sealed. When this device holds no newer epoch than the asset's, the detail
    /// says only that there is no newer epoch to re-seal at, because the server refuses a revoked
    /// device or withdrawn write access the same way and no key need be missing.
    pub(super) fn reseal(&self, asset_id: &Uuid, refused: &UploadError) -> Result<(), FfiError> {
        self.with(|ws| match ws.reseal_create(asset_id) {
            Ok(outcome) => {
                tracing::info!(
                    asset_id = %asset_id,
                    from_epoch = outcome.from_epoch,
                    to_epoch = outcome.to_epoch,
                    derivatives = outcome.derivatives,
                    "ffi: refused create re-sealed at the album's current epoch"
                );
                Ok(())
            }
            Err(error) => {
                tracing::warn!(asset_id = %asset_id, %error, "ffi: the refused create cannot be re-sealed");
                let code = match refused {
                    UploadError::Rejected { code, .. } => code.clone(),
                    _ => None,
                };
                Err(FfiError::Upload {
                    code,
                    detail: format!("the server refused this create ({refused}); {error}"),
                })
            }
        })
    }
}

/// Parse a UUID from foreign code into a typed error rather than panicking at the boundary.
pub(super) fn parse_uuid(field: &str, value: &str) -> Result<Uuid, FfiError> {
    Uuid::parse_str(value).map_err(|e| FfiError::InvalidArgument {
        detail: format!("{field}: {value:?} is not a UUID ({e})"),
    })
}

/// Parse the feed's 16-byte UUID form.
fn uuid_from_bytes(field: &str, bytes: &[u8]) -> Result<Uuid, FfiError> {
    Uuid::from_slice(bytes).map_err(|e| FfiError::InvalidArgument {
        detail: format!("{field}: expected 16 UUID bytes ({e})"),
    })
}

/// Parse an optional 32-byte provenance head.
fn chain_head(head: Option<&[u8]>) -> Result<Option<Hash32>, FfiError> {
    head.map(|head| {
        <[u8; 32]>::try_from(head)
            .map(Hash32::from_bytes)
            .map_err(|_| FfiError::InvalidArgument {
                detail: "local_chain_head must be exactly 32 bytes".into(),
            })
    })
    .transpose()
}

/// A local file failure, as the workspace error it is.
fn local_io(action: &str, path: &Path, error: &std::io::Error) -> FfiError {
    FfiError::Workspace {
        detail: format!("{action} {}: {error}", path.display()),
    }
}

/// The hidden file an original is decrypted into, beside its destination so that renaming it into
/// place is atomic. It removes itself unless it is placed, whatever ends the open: a refusal, an
/// error, a workspace that cannot be locked, or a panic.
struct Spool {
    path: PathBuf,
    placed: bool,
}

impl Spool {
    /// Create an empty one, named uniquely so that two opens never share it.
    fn beside(destination: &Path) -> Result<(Self, std::io::BufWriter<std::fs::File>), FfiError> {
        let name = destination
            .file_name()
            .ok_or_else(|| FfiError::InvalidArgument {
                detail: format!("destination_path: {} names no file", destination.display()),
            })?;
        let mut hidden = std::ffi::OsString::from(".");
        hidden.push(name);
        hidden.push(format!(".{}.part", Uuid::now_v7()));
        let path = destination.with_file_name(hidden);
        let file = std::fs::File::create_new(&path)
            .map_err(|e| local_io("creating the staging file", &path, &e))?;
        let spool = Self {
            path,
            placed: false,
        };
        Ok((spool, std::io::BufWriter::new(file)))
    }

    /// Rename the finished file into place as `target`, which is untouched until then.
    fn place(mut self, target: &Path) -> std::io::Result<()> {
        std::fs::rename(&self.path, target)?;
        self.placed = true;
        // Persist the rename itself. Best effort: not every platform opens a directory for sync.
        if let Some(parent) = target.parent()
            && let Ok(dir) = std::fs::File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        if self.placed {
            return;
        }
        match std::fs::remove_file(&self.path) {
            Ok(()) => {
                tracing::debug!(staged = %self.path.display(), "ffi: unverified staging file removed");
            }
            Err(error) => {
                tracing::warn!(staged = %self.path.display(), %error, "ffi: staging file could not be removed");
            }
        }
    }
}

/// Flush and sync a fully written staging file, so it can be read back and placed.
fn finish(sink: std::io::BufWriter<std::fs::File>) -> std::io::Result<()> {
    sink.into_inner()
        .map_err(std::io::IntoInnerError::into_error)?
        .sync_all()
}

/// The ladder tier's stable lowercase name (`index` / `preview` / `original`) — the same three
/// rungs the transfer download tier ladder names, so an app's progress UI can key on one vocabulary
/// in both directions.
pub(super) fn tier_name(tier: capsule_library::import::UploadTier) -> String {
    use capsule_library::import::UploadTier;
    match tier {
        UploadTier::Index => "index",
        UploadTier::Preview => "preview",
        UploadTier::Original => "original",
    }
    .to_string()
}

/// Serialize a wire enum (`Action`, …) to its bare protocol string, the same projection the
/// upload envelope uses.
fn wire_enum<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

#[uniffi::export]
impl FfiWorkspace {
    /// **Enroll**: create a brand-new library at `root`, guarded by `passphrase` at the
    /// Argon2id cost for `tier`. Mints the account, the device key, and the signed device
    /// directory, and seeds the durable album keystore.
    ///
    /// `client` is the app's own build identity: every manifest this workspace authors then
    /// reports `client_id/semver+commit` rather than the bare `capsule-core` default.
    #[uniffi::constructor]
    pub fn create(
        root: String,
        passphrase: Vec<u8>,
        tier: FfiDeviceTier,
        client: FfiClientBuild,
    ) -> Result<Arc<Self>, FfiError> {
        let workspace = Workspace::create(&PathBuf::from(root), &passphrase, tier.into())?
            .with_client_id(&client.client_id, &client.semver);
        tracing::info!(user_id = %workspace.user_id(), "workspace created");
        Ok(Self::wrap(workspace))
    }

    /// **Enroll with a hardware-bound Ed25519 device key**: as [`create`](Self::create), but
    /// the classical half of the device signing key is produced by `hardware` under
    /// `key_alias` over **Ed25519** (a 32-byte public key, 64-byte signatures). The
    /// post-quantum ML-DSA-65 half is the software-sealed `ml_seed` (32 bytes).
    ///
    /// No shipping secure element holds Ed25519 keys, so this is the software/TPM reference
    /// composition; phones use
    /// [`create_with_p256_hardware_signer`](Self::create_with_p256_hardware_signer). It is the
    /// same core call (`HardwareBackedSigner::enroll`) reached through this namespace's
    /// [`FfiHardwareSigner`] seam.
    #[uniffi::constructor]
    pub fn create_with_hardware_signer(
        root: String,
        passphrase: Vec<u8>,
        tier: FfiDeviceTier,
        hardware: Arc<dyn FfiHardwareSigner>,
        key_alias: String,
        ml_seed: Vec<u8>,
        client: FfiClientBuild,
    ) -> Result<Arc<Self>, FfiError> {
        let seed = parse_ml_seed(&ml_seed)?;
        let signer = HardwareBackedSigner::enroll(
            Arc::new(ForeignHardwareSigner(hardware)),
            key_alias,
            &seed,
        )
        .map_err(|e| FfiError::Workspace {
            detail: format!("hardware Ed25519 key enrollment failed: {e}"),
        })?;
        let workspace = Workspace::create_with_hardware_signer(
            &PathBuf::from(root),
            &passphrase,
            DeviceTier::from(tier).params(),
            Box::new(signer) as Box<dyn Signer>,
        )?
        .with_client_id(&client.client_id, &client.semver);
        tracing::info!(
            user_id = %workspace.user_id(),
            "workspace created with a hardware-bound Ed25519 device key"
        );
        Ok(Self::wrap(workspace))
    }

    /// **Enroll with a hardware-bound device key**: as [`create`](Self::create), but the
    /// classical half of the device signing key is produced by `hardware` (a native Secure
    /// Enclave / StrongBox / TPM element) under `key_alias`, over **ECDSA-P256** — the
    /// composition shipping secure elements actually provide, none of which do Ed25519. The
    /// post-quantum ML-DSA-65 half is the software-sealed `ml_seed` (32 bytes).
    ///
    /// The published device key carries the P-256 tag and `verify_asset` dispatches on it. The
    /// library records the binding (the alias, `ml_seed` sealed under the account master key,
    /// and the published key), so every later launch reopens it with
    /// [`open_with_p256_hardware_signer`](Self::open_with_p256_hardware_signer) on the same
    /// key; plain [`open`](Self::open) refuses such a library. An element that refuses
    /// enrollment fails this call before anything is written under `root`.
    #[uniffi::constructor]
    pub fn create_with_p256_hardware_signer(
        root: String,
        passphrase: Vec<u8>,
        tier: FfiDeviceTier,
        hardware: Arc<dyn FfiHardwareSigner>,
        key_alias: String,
        ml_seed: Vec<u8>,
        client: FfiClientBuild,
    ) -> Result<Arc<Self>, FfiError> {
        let seed = parse_ml_seed(&ml_seed)?;
        let workspace = Workspace::create_with_p256_hardware_signer(
            &PathBuf::from(root),
            &passphrase,
            DeviceTier::from(tier).params(),
            HardwareSignerBinding {
                element: Arc::new(ForeignHardwareSigner(hardware)),
                key_alias,
            },
            &seed,
        )?
        .with_client_id(&client.client_id, &client.semver);
        tracing::info!(
            user_id = %workspace.user_id(),
            "workspace created with a hardware-bound P-256 device key"
        );
        Ok(Self::wrap(workspace))
    }

    /// **Open** the existing library at `root` as [`open`](Self::open) does, re-attaching
    /// `hardware`, the element that holds this device's P-256 signing key. Required for a
    /// library made by
    /// [`create_with_p256_hardware_signer`](Self::create_with_p256_hardware_signer): the element
    /// is asked for the key under the alias the library recorded, never to make a new one, and
    /// the rebuilt key must be the one this device published. An element that lost the key or
    /// is unavailable fails the open with [`FfiError::Workspace`] rather than letting the
    /// library sign with another key.
    ///
    /// The library's record decides, not the caller: a library created with the software key
    /// opens on it and `hardware` is not used. `key_alias` is used only when `root` holds a
    /// laid-out library with no account yet, whose fresh account is then enrolled under it.
    #[uniffi::constructor]
    pub fn open_with_p256_hardware_signer(
        root: String,
        passphrase: Vec<u8>,
        tier: FfiDeviceTier,
        hardware: Arc<dyn FfiHardwareSigner>,
        key_alias: String,
        client: FfiClientBuild,
    ) -> Result<Arc<Self>, FfiError> {
        let workspace = Workspace::open_with_hardware_signer(
            &PathBuf::from(root),
            &passphrase,
            DeviceTier::from(tier).params(),
            HardwareSignerBinding {
                element: Arc::new(ForeignHardwareSigner(hardware)),
                key_alias,
            },
        )?
        .with_client_id(&client.client_id, &client.semver);
        tracing::info!(
            user_id = %workspace.user_id(),
            albums = workspace.albums().len(),
            "workspace opened with a hardware signing element attached"
        );
        Ok(Self::wrap(workspace))
    }

    /// **Open** the existing library at `root` under `passphrase`, restoring its album keys and
    /// authorities, every managed asset, and the `add_id` counter from disk. This is
    /// what makes an app relaunch resume rather than re-enroll.
    #[uniffi::constructor]
    pub fn open(
        root: String,
        passphrase: Vec<u8>,
        tier: FfiDeviceTier,
        client: FfiClientBuild,
    ) -> Result<Arc<Self>, FfiError> {
        let workspace = Workspace::open(
            &PathBuf::from(root),
            &passphrase,
            DeviceTier::from(tier).params(),
        )?
        .with_client_id(&client.client_id, &client.semver);
        tracing::info!(
            user_id = %workspace.user_id(),
            albums = workspace.albums().len(),
            "workspace opened"
        );
        Ok(Self::wrap(workspace))
    }

    /// The account owner's user id (UUID string).
    pub fn user_id(&self) -> Result<String, FfiError> {
        self.with(|ws| Ok(ws.user_id().to_string()))
    }

    /// This device's id (UUID string) — the `created_by_device` of every manifest it authors,
    /// and the id to report as the session's `device_id`.
    pub fn device_id(&self) -> Result<String, FfiError> {
        self.with(|ws| Ok(ws.device_id().to_string()))
    }

    /// The default album's id, derived deterministically from the account master key — so every
    /// device of this account computes the same value with nothing to synchronize.
    pub fn default_album_id(&self) -> Result<String, FfiError> {
        self.with(|ws| Ok(ws.default_album_id().to_string()))
    }

    /// Create an album (minting AMK_v1, its write-tier and admin keys, and an attested
    /// authority, then persisting the keystore). Returns the album id.
    pub fn create_album(&self, name: String) -> Result<String, FfiError> {
        self.with(|ws| Ok(ws.create_album(&name)?.to_string()))
    }

    /// Resolve `album_id` to the album this workspace already holds, or create it under `name`.
    /// This is the verb first-run wiring wants for the default album: it is idempotent across
    /// relaunches, where [`create_album`](Self::create_album) would refuse.
    pub fn ensure_album(&self, album_id: String, name: String) -> Result<String, FfiError> {
        let album_id = parse_uuid("album_id", &album_id)?;
        self.with(|ws| Ok(ws.ensure_album(album_id, &name)?.to_string()))
    }

    /// Every album this workspace holds key material for, in the one album order every app
    /// shows as is: the album with the most recent visible, untrashed asset first, an empty
    /// album by its creation time, ties by ascending id (`Workspace::albums`).
    pub fn albums(&self) -> Result<Vec<FfiAlbum>, FfiError> {
        self.with(|ws| {
            Ok(ws
                .albums()
                .into_iter()
                .map(|(album_id, name)| FfiAlbum {
                    album_id: album_id.to_string(),
                    name,
                })
                .collect())
        })
    }

    /// **Seal + import**: take bytes the app already holds (a PhotoKit / MediaStore export),
    /// derive the file key, STREAM-encrypt, author and sign the create manifest, seal the
    /// signed sidecar into its metadata blob, append the provenance chain, and self-verify
    /// through the `verify_asset` chokepoint. Returns the asset id.
    ///
    /// `file_name` is consulted for its extension and nothing else. One call, one core call:
    /// the whole sealing order is `capsule-core`'s.
    pub fn seal_asset(
        &self,
        album_id: String,
        file_name: String,
        bytes: Vec<u8>,
    ) -> Result<String, FfiError> {
        let album_id = parse_uuid("album_id", &album_id)?;
        self.with(|ws| Ok(ws.import_bytes(album_id, &file_name, &bytes)?.to_string()))
    }

    /// Everything needed to push one sealed asset, in ladder order: for each blob, the
    /// `POST /upload` body (manifest envelope projected per the server's invariant-15 rule)
    /// and the bytes. Feed each straight to
    /// [`FfiSession::upload`](crate::ffi::FfiSession::upload).
    ///
    /// The index tier (`T0`) is **two** blobs — the provenance record then the sealed metadata
    /// blob — because the server publishes an asset to other devices only once it holds both
    /// roles. Push all of them: an app that stopped after the metadata blob would upload an
    /// asset no device, its own included, could ever see.
    ///
    /// The original's ciphertext is re-derived from the manifest's recorded nonce prefix and
    /// gated on the manifest's own content address, so what reaches the network is what the
    /// signed manifest vouches for.
    ///
    /// Every blob comes back whole, the original included. To push without holding the
    /// original in memory, use [`FfiSession::push_asset`](crate::ffi::FfiSession::push_asset).
    ///
    /// Building the bundle records the original's upload source guard, which stays: it is the
    /// library's lasting mark that the asset may have been sent, and this call does not learn what
    /// becomes of the blobs. [`FfiSession::push_asset`](crate::ffi::FfiSession::push_asset)
    /// releases it once the server's receipts are kept, and a purge forgets it.
    pub fn upload_blobs(&self, asset_id: String) -> Result<Vec<FfiUploadBlob>, FfiError> {
        let asset_id = parse_uuid("asset_id", &asset_id)?;
        self.with(|ws| {
            let bundle = ws.upload_bundle(&asset_id)?;
            crate::push::bundle_blobs(&bundle)
                .into_iter()
                .map(|(blob, hash)| {
                    // The FFI hands each blob across as one buffer, so the original is
                    // materialised here; the SDK's own push streams it instead.
                    let bytes = blob.bytes.to_vec().map_err(|e| FfiError::Workspace {
                        detail: format!("reading the original of {asset_id}: {e}"),
                    })?;
                    Ok(FfiUploadBlob {
                        tier: tier_name(blob.tier),
                        request: crate::push::create_request(&bundle, &blob, &hash).into(),
                        bytes,
                        hash,
                    })
                })
                .collect()
        })
    }

    /// Run the `verify_asset` chokepoint over a managed asset, regenerating its ciphertext
    /// deterministically. This is the same single chokepoint sync-apply routes through — it is
    /// exposed here so an app can re-check its own library (an integrity sweep), never as a
    /// second verification path.
    pub fn verify_asset(&self, asset_id: String) -> Result<FfiVerifyOutcome, FfiError> {
        let asset_id = parse_uuid("asset_id", &asset_id)?;
        self.with(|ws| Ok(ws.verify(&asset_id)?.into()))
    }

    /// The plaintext bytes of a managed asset (what a gallery renders for a locally-held
    /// original).
    pub fn read_plaintext(&self, asset_id: String) -> Result<Vec<u8>, FfiError> {
        let asset_id = parse_uuid("asset_id", &asset_id)?;
        self.with(|ws| Ok(ws.read_plaintext(&asset_id)?))
    }

    /// Every managed asset id (UUID strings).
    pub fn asset_ids(&self) -> Result<Vec<String>, FfiError> {
        self.with(|ws| Ok(ws.asset_ids().iter().map(Uuid::to_string).collect()))
    }

    /// The asset's **head provenance record** as opaque canonical CBOR — the exact bytes the
    /// `provenance` blob carries, the feed serves back as `manifest_cbor`, and a receiving
    /// device runs through [`apply_sync_entry`](Self::apply_sync_entry).
    ///
    /// The record wraps the head signed manifest with its chain position. That wrapper is not
    /// optional: the server's chain head is the SHA-256 of these bytes while a client's next
    /// `prior_provenance_hash` is the record's own hash, so the bare manifest is the one
    /// encoding under which no lifecycle op can ever chain. Canonical CBOR is deterministic, so
    /// the manifest inside is byte-identical to its own signed bytes — nothing is re-authored
    /// and the two signatures still verify over exactly what they covered.
    ///
    /// Use [`signed_manifest`](Self::signed_manifest) when the *manifest* is what is wanted.
    pub fn provenance_head(&self, asset_id: String) -> Result<Vec<u8>, FfiError> {
        let asset_id = parse_uuid("asset_id", &asset_id)?;
        // Read off the chain head directly: the upload bundle carries the create record, which
        // is the head only until the first delete, restore or edit.
        self.with(|ws| {
            let asset = ws.asset(&asset_id).ok_or_else(|| FfiError::Workspace {
                detail: format!("asset {asset_id} is not managed by this workspace"),
            })?;
            let head = asset
                .chain
                .records()
                .last()
                .ok_or_else(|| FfiError::Workspace {
                    detail: format!("asset {asset_id} has an empty provenance chain"),
                })?;
            capsule_core::cbor::to_canonical_vec(head).map_err(|e| FfiError::Workspace {
                detail: format!("reading the provenance head of {asset_id}: {e}"),
            })
        })
    }

    /// The asset's **head signed manifest** as opaque canonical CBOR.
    ///
    /// This is a serialization of an already-signed structure, not a re-authoring: the two
    /// signatures the manifest carries are covered by these bytes, which is why they travel
    /// verbatim and are never re-modeled on any wire.
    ///
    /// **Not what the sync feed carries** — that is
    /// [`provenance_head`](Self::provenance_head), the record that wraps this manifest with its
    /// chain position. Handing these bytes to
    /// [`apply_sync_entry`](Self::apply_sync_entry) is refused as malformed.
    pub fn signed_manifest(&self, asset_id: String) -> Result<Vec<u8>, FfiError> {
        let asset_id = parse_uuid("asset_id", &asset_id)?;
        self.with(|ws| {
            let asset = ws.asset(&asset_id).ok_or_else(|| FfiError::Workspace {
                detail: format!("asset {asset_id} is not managed by this workspace"),
            })?;
            let head = asset
                .chain
                .records()
                .last()
                .ok_or_else(|| FfiError::Workspace {
                    detail: format!("asset {asset_id} has an empty provenance chain"),
                })?;
            capsule_core::cbor::to_canonical_vec(&head.manifest).map_err(|e| FfiError::Workspace {
                detail: format!("encoding the signed manifest failed: {e}"),
            })
        })
    }

    /// **Sync-apply**: verify one remote feed entry through the `verify_asset` chokepoint,
    /// bind and decrypt its metadata blob, and return either the facts to upsert or a named
    /// quarantine/hold verdict.
    ///
    /// Never silently drops and never silently accepts: a refused entry is a
    /// [`FfiSyncApplyOutcome::Quarantined`] the app must surface, not an error that aborts the
    /// page. Errors are reserved for a failure of this workspace itself.
    ///
    /// An applied record that chains onto an asset this workspace holds is **adopted**: appended
    /// to the asset's chain with the metadata it binds, written and indexed, and the facts say
    /// so ([`FfiAssetFacts::adopted`]). A `create` is adopted only by
    /// [`open_synced_original`](Self::open_synced_original), which has its original.
    pub fn apply_sync_entry(&self, entry: FfiSyncEntry) -> Result<FfiSyncApplyOutcome, FfiError> {
        let album_id = uuid_from_bytes("album_id", &entry.album_id)?;
        let local_chain_head = chain_head(entry.local_chain_head.as_deref())?;
        self.with(|ws| {
            let (outcome, adoption) = ws.adopt_remote_head(
                RemoteEntry {
                    album_id,
                    manifest_cbor: &entry.manifest_cbor,
                    metadata_blob: &entry.metadata_blob,
                    original_ciphertext: &entry.original_ciphertext,
                    local_chain_head,
                }
                .head(),
            )?;
            Ok(FfiSyncApplyOutcome::from(outcome).adopted(adoption))
        })
    }

    /// [`apply_sync_entry`](Self::apply_sync_entry) for an entry whose original ciphertext is
    /// the file at `ciphertext_path` — the one
    /// [`FfiSession::fetch_blob_to_path`](crate::ffi::FfiSession::fetch_blob_to_path) wrote —
    /// read in memory bounded by one STREAM chunk whatever the original's size.
    ///
    /// The same chokepoint and verdicts: the file is hashed, and that digest is what the
    /// content-integrity step checks against the manifest's content address, so a file that is
    /// not the committed ciphertext is quarantined as `Rejected.CiphertextHashMismatch`, as
    /// `apply_sync_entry` quarantines those bytes. The ciphertext file is only read.
    ///
    /// An applied record is adopted as [`apply_sync_entry`](Self::apply_sync_entry) adopts one:
    /// a `delete`, `trash-restore` or edit of an asset this workspace holds is appended to its
    /// chain, written under `media/` and indexed, and the facts say so
    /// ([`FfiAssetFacts::adopted`]).
    ///
    /// A malformed `album_id` or `local_chain_head` is refused before the file is opened, so a
    /// bad argument never costs a read of the original. The file is hashed before the workspace
    /// is locked, so other verbs are not held up while a large original is read.
    pub fn apply_sync_entry_from_file(
        &self,
        entry: FfiSyncHead,
        ciphertext_path: String,
    ) -> Result<FfiSyncApplyOutcome, FfiError> {
        let (album_id, local_chain_head) = entry.parsed()?;
        let path = PathBuf::from(ciphertext_path);
        let file = std::fs::File::open(&path)
            .map_err(|e| local_io("opening the ciphertext file", &path, &e))?;
        let (digest, bytes) = hash_ciphertext_from(file)?;
        tracing::debug!(path = %path.display(), bytes, "ffi: synced original hashed from disk");
        let head = RemoteHead {
            album_id,
            manifest_cbor: &entry.manifest_cbor,
            metadata_blob: &entry.metadata_blob,
            original_ciphertext_hash: digest,
            local_chain_head,
        };
        self.with(|ws| {
            let (outcome, adoption) = ws.adopt_remote_head(head)?;
            Ok(FfiSyncApplyOutcome::from(outcome).adopted(adoption))
        })
    }

    /// What a feed entry **waits for**, as the verdict the apply verbs would answer, or `None`
    /// when nothing it needs is missing here. Only its record is read, so an app asks before it
    /// downloads an original it may never have the key of, and asks again at each sync.
    ///
    /// The verdicts are `Pending` with `AmkNotYetLocal` or `NotAdmitted`, and `Quarantined` with
    /// `UnknownAlbum` or `Rejected.WrongEpoch`. Hold the entry, show it as waiting and go on with
    /// the feed: a member may never be given the keys of an album's earlier epochs. `None` says
    /// nothing else of the entry, which may still be refused.
    ///
    /// # Errors
    ///
    /// [`FfiError::InvalidArgument`] for a malformed `album_id`; [`FfiError::Workspace`] when the
    /// workspace itself fails.
    pub fn sync_entry_waits_for(
        &self,
        album_id: Vec<u8>,
        manifest_cbor: Vec<u8>,
    ) -> Result<Option<FfiSyncApplyOutcome>, FfiError> {
        let album_id = uuid_from_bytes("album_id", &album_id)?;
        self.with(|ws| {
            let waiting = ws.waiting_for(album_id, &manifest_cbor)?;
            Ok(waiting.map(FfiSyncApplyOutcome::from))
        })
    }

    /// [`apply_sync_entry_from_file`](Self::apply_sync_entry_from_file) for an entry of an asset
    /// this workspace **holds**, with no original fetched: the original is the one the held
    /// chain's head commits to, which this workspace verified when it adopted or imported it.
    ///
    /// This is how a `delete` on an album page — which names no metadata blob and no blob — is
    /// applied to an asset held here: the delete binds no metadata blob and commits to the
    /// original the asset already has, so the same chokepoint and adoption as the apply verb
    /// verify it against the entry's `local_chain_head`, and the asset moves to this device's
    /// trash. A record committing to another original than the held one is quarantined as
    /// `Rejected.CiphertextHashMismatch`, and one that binds a metadata blob the entry does not
    /// carry is refused by the binding check: neither is adopted.
    ///
    /// # Errors
    ///
    /// [`FfiError::InvalidArgument`] for a malformed `album_id` or `local_chain_head`;
    /// [`FfiError::Workspace`] when the record names an asset this workspace does not hold, or
    /// the workspace itself fails. A record that does not decode is a quarantined verdict, as the
    /// apply verb answers one.
    pub fn apply_held_sync_entry(
        &self,
        entry: FfiSyncHead,
    ) -> Result<FfiSyncApplyOutcome, FfiError> {
        entry.parsed()?;
        self.with(|ws| {
            // A record that does not decode names no asset; the chokepoint quarantines it before
            // the digest is looked at.
            let committed = match ProvenanceRecord::decode(&entry.manifest_cbor) {
                Ok(record) => {
                    let asset_id = record.manifest.core.file_id;
                    let held = ws
                        .asset(&asset_id)
                        .and_then(|asset| asset.chain.records().last())
                        .map(|head| head.manifest.core.ciphertext_hash);
                    held.ok_or_else(|| FfiError::Workspace {
                        detail: format!("asset {asset_id} is not managed by this workspace"),
                    })?
                }
                Err(_) => Hash32::from_bytes([0; 32]),
            };
            let head = entry.remote(committed)?;
            let (outcome, adoption) = ws.adopt_remote_head(head)?;
            tracing::info!(
                ?adoption,
                "ffi: a held asset's entry applied against its held original"
            );
            Ok(FfiSyncApplyOutcome::from(outcome).adopted(adoption))
        })
    }

    /// **Open a synced original** from the ciphertext file at `ciphertext_path` to its plaintext
    /// at `destination_path`, in memory bounded by a few STREAM chunks whatever its size.
    ///
    /// The entry goes through the chokepoint as
    /// [`apply_sync_entry_from_file`](Self::apply_sync_entry_from_file) would take it, then the
    /// file is hashed while it is decrypted: it opens only if it is the ciphertext the manifest
    /// commits to, every chunk authenticates, and the plaintext hashes to the signed sidecar's
    /// digest. The plaintext is written to a hidden staging file beside the destination and
    /// renamed into place only once all of that holds, so `destination_path` is untouched by
    /// any other verdict and never holds a partial or unverified original. An existing file there
    /// is replaced only by a verified one.
    ///
    /// An opened entry is then **adopted**: a `create` of an asset this workspace does not hold
    /// makes it held, with its chain, sidecar and sealed metadata written under `media/`, the
    /// opened original copied there as its own library copy, and its row and user
    /// tags indexed; a later record of a held asset is appended as
    /// [`apply_sync_entry_from_file`](Self::apply_sync_entry_from_file) appends one. The facts
    /// say whether it was ([`FfiAssetFacts::adopted`]). `destination_path` still holds the
    /// plaintext either way, for the caller to keep or remove.
    ///
    /// The workspace stays locked while the original decrypts and is adopted.
    ///
    /// # Errors
    ///
    /// [`FfiError::Workspace`] when a file cannot be read or written, or the workspace itself
    /// fails (an adoption whose write failed included, after the original was placed at
    /// `destination_path`); [`FfiError::InvalidArgument`] for a malformed entry or a destination
    /// with no file name. A refused entry is a verdict, never an error.
    pub fn open_synced_original(
        &self,
        entry: FfiSyncHead,
        ciphertext_path: String,
        destination_path: String,
    ) -> Result<FfiOpenedOriginal, FfiError> {
        self.open_and_adopt(&entry, &[], ciphertext_path, destination_path)
    }

    /// [`open_synced_original`](Self::open_synced_original) for an asset this workspace does not
    /// hold and first sees **past its create**, with `history` the records before the entry's,
    /// oldest first from the create — what
    /// [`FfiSession::fetch_provenance_history`](crate::ffi::FfiSession::fetch_provenance_history)
    /// returns for the entry's `manifest_cbor`.
    ///
    /// The entry is applied against the last record of `history`, whatever its
    /// `local_chain_head` says, and its original opened from `ciphertext_path` as
    /// `open_synced_original` opens one. Then every record of `history` is verified through
    /// the chokepoint in order from the create, the sidecar is opened from the entry's
    /// `metadata_blob` (the asset's live one, which the server's metadata role names: a
    /// superseded metadata blob is collected), and the asset is **adopted**, held from its
    /// create with the opened original as its library copy. The facts say whether it was
    /// ([`FfiAssetFacts::adopted`]); a held asset's `delete`, `trash-restore` or edit then works
    /// on this device as on one it imported.
    ///
    /// An entry that names no metadata blob or original — a `delete` on an album page, the
    /// surface a writer member's device reads — is opened the same way once they are fetched:
    /// [`synced_history_sources`](crate::ffi::synced_history_sources) names both from the entry
    /// and `history`, the fetched metadata blob goes in the entry's `metadata_blob`, and the
    /// fetched original is `ciphertext_path`. Left empty, the `metadata_blob` binds to nothing
    /// and the entry is refused.
    ///
    /// A history that does not verify, or a live metadata blob that does not bind, is
    /// [`FfiOpenedOriginal::Refused`] with the verdict that refused it, and
    /// `destination_path` is untouched: the original is placed there only once the asset it
    /// belongs to verifies from its create. An empty `history` is `open_synced_original`, and so
    /// is an entry of an asset this workspace already holds, applied against its own
    /// `local_chain_head` or the last record of `history`: the history is read only where the entry does not follow a record held
    /// here, to fill the gap. Edits this device made that the server never accepted are then made
    /// again on the entry's record.
    ///
    /// # Errors
    ///
    /// As [`open_synced_original`](Self::open_synced_original); an adoption whose write failed
    /// leaves nothing at `destination_path`.
    pub fn open_synced_history(
        &self,
        mut entry: FfiSyncHead,
        history: Vec<Vec<u8>>,
        ciphertext_path: String,
        destination_path: String,
    ) -> Result<FfiOpenedOriginal, FfiError> {
        // The entry is opened against the last record handed over, which the adoption verifies with
        // every one before it, from the create. One of an asset held here that does not follow that
        // record is opened against its own `local_chain_head`, as `open_synced_original` opens it.
        let mut held = false;
        if let Ok(record) = ProvenanceRecord::decode(&entry.manifest_cbor) {
            let head = self.with(|ws| {
                held = ws.asset(&record.manifest.core.file_id).is_some();
                Ok(ws.head_of_history(&record, &history))
            })?;
            if let Some(head) = head {
                entry.local_chain_head = Some(head.as_bytes().to_vec());
            }
        }
        if history.is_empty() || held {
            return self.open_and_adopt(&entry, &history, ciphertext_path, destination_path);
        }
        let source = PathBuf::from(ciphertext_path);
        let destination = PathBuf::from(destination_path);
        // The claim the chokepoint checks first, as `open_synced_original` makes it.
        let committed = ProvenanceRecord::decode(&entry.manifest_cbor)
            .map_or(Hash32::from_bytes([0; 32]), |record| {
                record.manifest.core.ciphertext_hash
            });
        let head = entry.remote(committed)?;
        let ciphertext = std::fs::File::open(&source)
            .map_err(|e| local_io("opening the ciphertext file", &source, &e))?;
        let (spool, sink) = Spool::beside(&destination)?;
        self.with(|ws| {
            let (facts, sink) = match ws.open_remote_original_from(head, ciphertext, sink) {
                Ok(RemoteOriginal::Opened { facts, plaintext }) => (facts, plaintext),
                Ok(refused) => {
                    tracing::warn!(source = %source.display(), "ffi: synced original not opened; nothing placed");
                    return Ok(refused.into());
                }
                Err(error) => return Err(error.into()),
            };
            finish(sink).map_err(|e| local_io("writing the staging file", &spool.path, &e))?;
            // Adopted from the staged plaintext, which the library copies, so the destination
            // is written only once the asset verifies from its create.
            let (outcome, adoption) = ws.adopt_remote_history(head, &history, &spool.path)?;
            if !matches!(outcome, SyncApplyOutcome::Applied(_)) {
                tracing::warn!(
                    asset_id = %facts.asset_id,
                    records = history.len(),
                    "ffi: a synced history did not verify; nothing adopted or placed"
                );
                return Ok(FfiOpenedOriginal::Refused {
                    outcome: outcome.into(),
                });
            }
            spool
                .place(&destination)
                .map_err(|e| local_io("moving the original into place at", &destination, &e))?;
            tracing::info!(
                asset_id = %facts.asset_id,
                records = history.len(),
                ?adoption,
                destination = %destination.display(),
                "ffi: synced original opened and its asset adopted from its history"
            );
            let mut facts = FfiAssetFacts::from(*facts);
            facts.adopted = adoption.is_some_and(Adoption::holds);
            Ok(FfiOpenedOriginal::Opened { facts })
        })
    }

    /// Mint the account's **signed escrow** under `recovery_secret`, as opaque canonical CBOR —
    /// the bytes [`FfiSession::escrow_put`](crate::ffi::FfiSession::escrow_put) stores.
    ///
    /// `generation` is one above the one in force
    /// ([`FfiSession::escrow_standing`](crate::ffi::FfiSession::escrow_standing)), or 1. `replaces`
    /// is the escrow in force with its secret. With it the new one takes effect at once; without
    /// it the server makes a replacement wait.
    ///
    /// The master key never crosses this boundary: it is wrapped inside `capsule-core` and only
    /// the wrapped blob comes out. `recovery_secret` is the ≥128-bit secret shown to the user
    /// exactly once at first-device enrollment.
    pub fn escrow_blob(
        &self,
        recovery_secret: Vec<u8>,
        tier: FfiDeviceTier,
        generation: u64,
        replaces: Option<FfiReplacedEscrow>,
    ) -> Result<Vec<u8>, FfiError> {
        self.with(|ws| {
            let current = replaces.map_or(Ok(None), |held| held.recovery_key(ws))?;
            let params = DeviceTier::from(tier).params();
            let escrow =
                ws.sign_root_escrow(&recovery_secret, params, generation, current.as_ref())?;
            Ok(escrow.to_bytes())
        })
    }

    /// Name the recovery key of `escrow`, the one in force, in the account's device directory.
    /// Returns the directory to publish, or nothing when it is named already. An escrow no key of
    /// the account signed is refused.
    ///
    /// `replaces` is the escrow it replaced, with its secret, when the caller has them: other
    /// accounts then follow the change without a warning.
    pub fn adopt_recovery_key(
        &self,
        escrow: Vec<u8>,
        replaces: Option<FfiReplacedEscrow>,
    ) -> Result<Option<Vec<u8>>, FfiError> {
        let escrow = read_escrow(&escrow)?;
        self.with(|ws| {
            let current = replaces.map_or(Ok(None), |held| held.recovery_key(ws))?;
            ws.adopt_recovery_key(&escrow, current.as_ref())?
                .map(|directory| {
                    capsule_core::cbor::to_canonical_vec(&directory).map_err(|e| {
                        FfiError::Workspace {
                            detail: format!("encoding the device directory failed: {e}"),
                        }
                    })
                })
                .transpose()
        })
    }

    /// Local, network-free check that `recovery_secret` still opens `blob` to *this* device's
    /// master key — the recovery verification cadence's predicate. `blob` is the canonical CBOR
    /// [`FfiSession::escrow_get`](crate::ffi::FfiSession::escrow_get) returns.
    ///
    /// A `false` is not necessarily a wrong secret: the cached blob may be stale after a
    /// rotation on another device, so refresh it and re-check once before telling the user
    /// anything. A blob that declares a cost no writer uses is refused as an invalid argument, and
    /// never as a wrong secret.
    pub fn verify_escrow_blob(
        &self,
        blob: Vec<u8>,
        recovery_secret: Vec<u8>,
    ) -> Result<bool, FfiError> {
        let escrow = read_escrow(&blob)?;
        let blob = capsule_core::cbor::from_slice(&escrow.blobs.wrapped_master).map_err(|e| {
            FfiError::InvalidArgument {
                detail: format!("the escrow holds no wrapped master key: {e}"),
            }
        })?;
        self.with(|ws| match ws.verify_escrow(&blob, &recovery_secret) {
            RecoveryVerdict::Verified => Ok(true),
            RecoveryVerdict::NotVerified => Ok(false),
            RecoveryVerdict::CostRefused => Err(FfiError::InvalidArgument {
                detail: "the escrow blob declares a derivation cost out of bounds".to_owned(),
            }),
        })
    }

    /// This workspace's **signed device directory** as opaque canonical CBOR — the bytes
    /// [`FfiSession::publish_device_directory`](crate::ffi::FfiSession::publish_device_directory)
    /// sends. Until this is published, every asset this device signs is an unknown device to
    /// every other device, so first-device enrollment publishes before it uploads.
    pub fn signed_device_directory(&self) -> Result<Vec<u8>, FfiError> {
        self.with(|ws| {
            capsule_core::cbor::to_canonical_vec(ws.device_directory()).map_err(|e| {
                FfiError::Workspace {
                    detail: format!("encoding the device directory failed: {e}"),
                }
            })
        })
    }

    /// This account's user identity **public** key — the pin a fetched device directory is
    /// verified against.
    pub fn user_ik_public(&self) -> Result<Vec<u8>, FfiError> {
        self.with(|ws| Ok(ws.user_ik_public().to_bytes()))
    }

    // ── Labels and regions ───────────────────────────────────────────────────
    //
    // Every edit is metadata-only: a region edit is a `metadata-update` of the asset's signed
    // sidecar, a stack or album label edit rewrites that record. Labels go in as typed; the
    // workspace normalizes them (NFC, trimmed, 1–256 bytes) and refuses one the rule refuses
    // before anything is written. Every write answers with what its target holds afterwards.

    /// The labels `target` carries, sorted. An unknown target is [`FfiError::Label`] with
    /// [`FfiLabelRefusal::NotFound`].
    pub fn labels(&self, target: FfiLabelTarget) -> Result<Vec<String>, FfiError> {
        let target = LabelTarget::try_from(&target)?;
        self.with(|ws| target_labels(ws, target).map_err(label_error))
    }

    /// Add `label` to `target` and return its labels afterwards.
    pub fn add_label(
        &self,
        target: FfiLabelTarget,
        label: String,
    ) -> Result<Vec<String>, FfiError> {
        let target = LabelTarget::try_from(&target)?;
        self.with(|ws| {
            match target {
                LabelTarget::Region {
                    asset_id,
                    region_id,
                } => ws.add_region_label(&asset_id, &region_id, &label),
                LabelTarget::Stack(stack_id) => ws.add_stack_label(stack_id, &label),
                LabelTarget::Album(album_id) => ws.add_album_label(album_id, &label),
            }
            .map_err(label_error)?;
            tracing::info!(?target, "ffi: label added");
            target_labels(ws, target).map_err(label_error)
        })
    }

    /// Remove `label` from `target` (every add of it this device has observed) and return its
    /// labels afterwards. A label the target does not carry writes nothing and answers the
    /// unchanged list.
    pub fn remove_label(
        &self,
        target: FfiLabelTarget,
        label: String,
    ) -> Result<Vec<String>, FfiError> {
        let target = LabelTarget::try_from(&target)?;
        self.with(|ws| {
            let removed = match target {
                LabelTarget::Region {
                    asset_id,
                    region_id,
                } => ws.remove_region_label(&asset_id, &region_id, &label),
                LabelTarget::Stack(stack_id) => ws.remove_stack_label(stack_id, &label),
                LabelTarget::Album(album_id) => ws.remove_album_label(album_id, &label),
            }
            .map_err(label_error)?;
            tracing::info!(?target, removed, "ffi: label removed");
            target_labels(ws, target).map_err(label_error)
        })
    }

    /// The asset's live regions, oldest first.
    pub fn regions(&self, asset_id: String) -> Result<Vec<FfiRegion>, FfiError> {
        let asset_id = parse_uuid("asset_id", &asset_id)?;
        self.with(|ws| asset_regions(ws, asset_id).map_err(label_error))
    }

    /// Mark a region of `asset_id` with its first `labels`, and return it.
    ///
    /// Every label is checked before the region is written, so a refused label leaves no
    /// unlabelled region behind; then the shape, then the asset. A refusal writes nothing.
    pub fn add_region(
        &self,
        asset_id: String,
        shape: FfiRegionShape,
        labels: Vec<String>,
    ) -> Result<FfiRegion, FfiError> {
        let asset_id = parse_uuid("asset_id", &asset_id)?;
        for label in &labels {
            normalize_label(label)
                .map_err(LifecycleError::from)
                .map_err(label_error)?;
        }
        self.with(|ws| {
            let region_id = ws
                .add_region(&asset_id, shape.into())
                .map_err(label_error)?;
            for label in &labels {
                ws.add_region_label(&asset_id, &region_id, label)
                    .map_err(label_error)?;
            }
            tracing::info!(%asset_id, %region_id, labels = labels.len(), "ffi: region added");
            ws.regions(&asset_id)
                .iter()
                .find(|(id, _)| *id == region_id)
                .map(|(id, region)| FfiRegion::new(*id, region))
                .ok_or_else(|| FfiError::Workspace {
                    detail: format!("region {region_id} was written and is not live"),
                })
        })
    }

    /// Delete a region. **Final**: a concurrent or later edit of it on another device does not
    /// bring it back once the two merge, and its id is never live again.
    pub fn delete_region(&self, asset_id: String, region_id: String) -> Result<(), FfiError> {
        let asset_id = parse_uuid("asset_id", &asset_id)?;
        let region_id = parse_uuid("region_id", &region_id)?;
        self.with(|ws| {
            ws.delete_region(&asset_id, &region_id)
                .map_err(label_error)?;
            tracing::info!(%asset_id, %region_id, "ffi: region deleted");
            Ok(())
        })
    }

    // ── Trash ────────────────────────────────────────────────────────────────
    //
    // The whole deletion state machine is the workspace's: every transition is a signed
    // provenance record, so it syncs and survives an index rebuild, and every judgement of the
    // retention window reads the `retention_until` signed into the `delete` record. An app
    // calls these and keeps no retention logic of its own. A refusal is [`FfiError::Trash`].

    /// Move an asset to the trash: sign a `delete` whose retention window is `retain_days` days
    /// from now, or as many as its album was made to keep deleted photos when those are more, and
    /// return its trash entry. An asset already in the trash keeps the window it
    /// was deleted with and signs nothing, so a retried delete never extends it.
    pub fn delete_asset(
        &self,
        asset_id: String,
        retain_days: u32,
    ) -> Result<FfiTrashEntry, FfiError> {
        let asset_id = parse_uuid("asset_id", &asset_id)?;
        self.with(|ws| {
            if let Some(entry) = ws.trash_entry(&asset_id) {
                ws.bring_left_behind(&asset_id).map_err(trash_error)?;
                tracing::debug!(%asset_id, "ffi: delete of an asset already in the trash; nothing signed on it");
                return Ok(FfiTrashEntry::new(&entry, Timestamp::now()));
            }
            ws.soft_delete(&asset_id, ws.at_least_the_albums(&asset_id, i64::from(retain_days)))
                .map_err(trash_error)?;
            tracing::info!(%asset_id, retain_days, "ffi: asset moved to the trash");
            let entry = ws.trash_entry(&asset_id).ok_or_else(|| FfiError::Workspace {
                detail: format!("asset {asset_id} was deleted and is not in the trash"),
            })?;
            Ok(FfiTrashEntry::new(&entry, Timestamp::now()))
        })
    }

    /// The files attached to `asset_ids` that did not go where their photo went, to the trash or back,
    /// because they could not be written then. Ask after [`delete_asset`](Self::delete_asset),
    /// [`restore_asset`](Self::restore_asset) and [`reject_sweep`](Self::reject_sweep), which do not
    /// fail for them. The same call again, or the next edit of the photo, takes them along.
    pub fn files_left_behind(&self, asset_ids: Vec<String>) -> Result<Vec<FfiLeftFile>, FfiError> {
        let photos = asset_ids
            .iter()
            .map(|id| parse_uuid("asset_id", id))
            .collect::<Result<Vec<_>, _>>()?;
        self.with(|ws| {
            let left = ws.left_behind(&photos).into_iter();
            Ok(left
                .map(|file| FfiLeftFile {
                    asset_id: file.asset_id.to_string(),
                    photo: file.photo.to_string(),
                    name: file.name,
                    in_trash: file.in_trash,
                    reason: file.reason,
                })
                .collect())
        })
    }

    /// Restore an asset from the trash: sign a `trash-restore`. Refused with
    /// [`FfiTrashRefusal::RetentionElapsed`] (and the `error.upload.retention_elapsed` code) at
    /// or after the signed `retention_until`, and with [`FfiTrashRefusal::NotInTrash`] for an
    /// asset that is not in the trash.
    pub fn restore_asset(&self, asset_id: String) -> Result<(), FfiError> {
        let asset_id = parse_uuid("asset_id", &asset_id)?;
        self.with(|ws| {
            ws.restore(&asset_id).map_err(trash_error)?;
            tracing::info!(%asset_id, "ffi: asset restored from the trash");
            Ok(())
        })
    }

    /// Permanently delete a trashed asset: its original, every derivative and local cache
    /// entry, its sidecar and its index row. The provenance chain is kept as the record of the
    /// deletion. Before `retention_until` a signed shorter-retention `delete` is appended first
    /// and handed back in [`FfiPurgeOutcome::reissue_record`] to send to the server.
    pub fn purge_asset(&self, asset_id: String) -> Result<FfiPurgeOutcome, FfiError> {
        let asset_id = parse_uuid("asset_id", &asset_id)?;
        self.with(|ws| {
            let outcome = ws.purge(&asset_id).map_err(trash_error)?;
            let reissue_record = outcome
                .reissue
                .as_ref()
                .map(capsule_core::cbor::to_canonical_vec)
                .transpose()
                .map_err(|e| FfiError::Workspace {
                    detail: format!("encoding the re-issued delete of {asset_id}: {e}"),
                })?;
            tracing::info!(%asset_id, removed_files = outcome.removed_files, reissued = reissue_record.is_some(), "ffi: asset purged");
            Ok(FfiPurgeOutcome {
                asset_id: asset_id.to_string(),
                reissue_record,
            })
        })
    }

    /// Every asset in the trash with its signed retention window, most recently deleted first. An
    /// asset whose photo was moved to another album is not among them while the photo is there.
    ///
    /// This is the retention data, not the Recently Deleted *view*: a surface that shows the
    /// trash still opens it behind the SR1 fresh-local-auth gate, as `Catalog::query_trash`
    /// does.
    pub fn trash(&self) -> Result<Vec<FfiTrashEntry>, FfiError> {
        let now = Timestamp::now();
        self.with(|ws| {
            Ok(ws
                .trash_listing()
                .iter()
                .map(|entry| FfiTrashEntry::new(entry, now))
                .collect())
        })
    }

    /// The trash entries whose retention window has closed on the server: the retention sweep's
    /// input, each one ready for [`purge_asset`](Self::purge_asset).
    ///
    /// A deadline is judged only after a sync drained the feed to its head, so a restore on a
    /// later page lands first: pass that drain as `drain`, its `server_heads` covering the whole
    /// feed as [`FfiFeedDrain::server_heads`] requires. A deadline is the one the server
    /// gave ([`FfiFeedDrain::deadlines`]), judged by the drain's latest server `changed_at` alone, never by this device's clock, and an asset
    /// whose `delete` the server has not indexed (a held delete) never expires. With no drain
    /// (`None`: the sync failed, or this device has no server), or a drain that saw no entry,
    /// nothing has expired, and the trash keeps every asset until the user empties it.
    ///
    /// # Errors
    ///
    /// [`FfiError::InvalidArgument`] for a `latest_changed_at` or a deadline that is not RFC 3339.
    pub fn expired_trash(
        &self,
        drain: Option<FfiFeedDrain>,
    ) -> Result<Vec<FfiTrashEntry>, FfiError> {
        let drain = drain.as_ref().map(FfiFeedDrain::parse).transpose()?;
        // Every entry the sweep returns was judged at this reading; with none it returns none.
        let judged_at = drain.as_ref().and_then(FeedDrain::judged_at);
        self.with(|ws| {
            Ok(ws
                .expired_trash_after_drain(drain.as_ref())
                .iter()
                .filter_map(|entry| judged_at.map(|at| FfiTrashEntry::new(entry, at)))
                .collect())
        })
    }

    /// The signed `delete` that ended a purged asset, the head of its kept provenance chain, as
    /// the opaque canonical CBOR record [`FfiPurgeOutcome::reissue_record`] carries. After an
    /// early purge it is that same re-issue, so a delivery to the album's ops surface that
    /// failed can be resent from here, also after a reopen
    /// ([`FfiSession::apply_lifecycle_op`](super::FfiSession::apply_lifecycle_op), or
    /// [`FfiSession::deliver_purge`](super::FfiSession::deliver_purge) for the whole stretch).
    /// `None` for an asset this workspace has not purged.
    pub fn purged_record(&self, asset_id: String) -> Result<Option<Vec<u8>>, FfiError> {
        let asset_id = parse_uuid("asset_id", &asset_id)?;
        self.with(|ws| {
            ws.purge_record(&asset_id)
                .map(capsule_core::cbor::to_canonical_vec)
                .transpose()
                .map_err(|e| FfiError::Workspace {
                    detail: format!("encoding the purge record of {asset_id}: {e}"),
                })
        })
    }
}

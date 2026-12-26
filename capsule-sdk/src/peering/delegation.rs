//! Upload delegation: a device hands sealed, signed upload bundles to another device of the same
//! account, which uploads them later as an opaque courier (SSoT: [Peering § Delegation]).
//!
//! ```text
//! origin: seal + sign bundle ──hand-off──▶ delegate: verify, fsync, ack, upload ──▶ server
//!    ▲                                                                                │
//!    └──────── origin verifies custody of the hashes it computed itself ◀────────────┘
//! ```
//!
//! # What moves
//!
//! A [`HandOff`] is one asset's upload bundle exactly as the origin would upload it: every
//! blob's `POST /v1/upload` body ([`CreateUploadRequest`], built by [`crate::push`]) and the
//! blob's bytes, which are ciphertext or signed CBOR. The delegate never holds an album key or
//! plaintext for it, never re-signs, re-encrypts or re-derives anything, and uploads the requests
//! byte for byte under its **own** session. The server admits the manifest on the origin's
//! signature, never on who uploads it (`capsule-server::upload::signer`).
//!
//! A hand-off is per asset and all or nothing: the delegate verifies every member against the
//! signed manifest before it persists any of it, so it never uploads an incomplete bundle.
//!
//! # The origin ([`OriginLedger`])
//!
//! [`seal`] builds the hand-off and records the hashes the origin computed itself. The
//! [`OriginLedger`] holds each [`Delegation`] with a **monotonic** deadline: on expiry, when the
//! delegate is revoked, or when the clock the deadline was set on is gone (a reboot), the asset
//! is re-queued for the origin to upload itself or delegate again ([`OriginLedger::due`]). It is
//! released only through the verify-before-destroy gate over custody facts the origin fetched
//! with its own session for its own hashes, plus a read-back of its own copy
//! ([`OriginLedger::release`]); an acknowledgement is never custody, and nothing the delegate
//! relays is consulted. A signed delete of a handed-off asset is held until the create's custody
//! is confirmed ([`OriginLedger::hold_delete`]), so the server never sees a delete for an asset
//! it has not indexed.
//!
//! # The delegate
//!
//! [`accept_hand_off`] verifies a hand-off ([`verify_hand_off`]), persists it durably through a
//! [`DelegateInbox`] and only then returns the [`HandOffAck`]. [`upload_hand_off`] drives the
//! requests in ladder order under the delegate's own [`StagedScheduler`] (its own battery and
//! metering policy), and [`settle`] deletes the delegate's copy once custody of every blob it
//! sent is confirmed. A delegate copy is never a library asset. A held hand-off that can never
//! succeed — its origin revoked after acceptance, its bytes no longer verifying, or a server
//! refusal the delegate cannot act on — is **quarantined** by [`dispose_failure`], never deleted:
//! a revoked origin is often a lost device, and the delegate's copy may be the only one left. A
//! quarantined copy keeps its bytes, is no longer retried, and is deleted only when the user
//! asks ([`DelegateInbox::discard`]). A transient failure keeps the copy for the next run
//! ([`DelegationError::is_permanent`]).
//!
//! # The server's record
//!
//! The origin registers each hand-off before the delegate can have it, and the delegate starts it
//! before its first create ([`super::registration`]). The server closes one whose delegate does
//! not start or progress in time, and then refuses every create that names it, so the origin can
//! read that the upload is its own again ([`OriginLedger::stands`]) and a late delegate stops
//! ([`DelegationError::is_closed`]). It is coordination: custody is still what releases.
//!
//! # Transport
//!
//! The hand-off is a self-verifying byte string with a content address, in a file and never whole
//! in memory ([`Contents`]),
//! so it rides any channel: the peering channel ([`offer_hand_offs`] on the origin,
//! [`take_hand_offs`] on the delegate, a resumable ranged pull and the acknowledgement over the
//! same verified TLS session), or a file a CLI writes and another reads. Integrity never depends
//! on the channel: the delegate re-verifies every hash and the manifest's signature, the server
//! verifies the signature again, and the origin trusts only custody it fetched itself. What the
//! channel adds is identity: a peer serves only hand-offs it sealed itself, and an
//! acknowledgement counts only from the device the hand-off was sealed for.
//!
//! [Peering § Delegation]: https://docs/design/peering/#delegation

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufWriter, Write as _};
use std::path::Path;
use std::sync::Mutex;
use std::{fmt, io};

use capsule_core::cbor;
use capsule_core::crypto::encryption::{BlobHeader, DescribedBlob, HEADER_LEN};
use capsule_core::crypto::hand_off::{MAX_WINDOW_SECS, Registration, Start};
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::primitives::PROTOCOL_VERSION;
use capsule_core::crypto::provenance::{DerivativeManifest, ProvenanceRecord};
use capsule_core::crypto::verify_asset::verify_device_signature;
use capsule_core::derivative_format::verify_derivative_format;
use capsule_library::import::UploadTier;
use capsule_library::library::{
    BlobRole as CoreBlobRole, ReceiptExpectations, ReleaseDecision, ReleaseGate, RetainReason,
    StorageVerifier,
};
use capsule_library::lifecycle::UploadBundle;
use serde::{Deserialize, Serialize};
use tracing::instrument;
use uuid::Uuid;

use super::PeeringError;
use super::channel::{
    Offering, PeerChannel, PeerClient, PinnedTrust, ServeReport, admit_device, admit_directory,
    serve,
};
use super::contents::{Contents, Hashing, copy_source};
use super::registration::{HandOffState, HandOffStatus, RegistrationError};
use super::session::{DirectoryVersions, TrustSource};
use super::transfer::pull_over_channel_to;
use crate::push::{bundle_blobs, create_request};
use crate::rest::Nullable;
use crate::staged::{StagedAsset, StagedScheduler, TierBlob};
use crate::upload::{BlobRole, CreateUploadRequest, UploadClient, UploadError, UploadOutcome};
use crate::verify::{HeldRelease, ReleaseClock, ReleaseCoordinator};

/// The hand-off container format this build writes, and the newest it reads.
///
/// Format 1 has no hand-off id: it was never registered, and is uploaded without naming one.
pub const HAND_OFF_FORMAT: u16 = 2;

/// The bytes every hand-off starts with.
const MAGIC: &[u8; 8] = b"CAPSHOF1";

/// The largest header a hand-off may declare. The header is a few kilobytes of JSON (one upload
/// request per blob); the ceiling bounds a malicious length prefix.
pub const MAX_HAND_OFF_HEADER: usize = 1024 * 1024;

/// The largest signed document a hand-off may carry as a member: a manifest, or a derivative's.
/// These are read whole; every other member is only hashed and sent.
const MAX_SIGNED_MEMBER: usize = 4 * 1024 * 1024;

/// How long a delegate has, by default, to start a hand-off, and then between one sign of progress
/// and the next, before the upload is the origin's again.
pub const DEFAULT_HAND_OFF_DEADLINE_MS: u64 = 24 * 60 * 60 * 1000;

/// Why a hand-off could not be sealed, accepted, uploaded or settled.
#[derive(Debug, thiserror::Error)]
pub enum DelegationError {
    /// The device directory or a device in it was refused (unknown, revoked, rolled back,
    /// foreign).
    #[error(transparent)]
    Peering(#[from] PeeringError),
    /// The origin named itself as the delegate.
    #[error("a device cannot delegate to itself")]
    SelfDelegation,
    /// The bytes are not a hand-off this build reads.
    #[error("malformed hand-off: {0}")]
    Malformed(String),
    /// The hand-off is in a container format newer than this build reads.
    #[error("hand-off format {found} is newer than this build reads ({HAND_OFF_FORMAT})")]
    UnsupportedFormat {
        /// The format the container declares.
        found: u16,
    },
    /// The server's record of the hand-off could not be written or read.
    #[error(transparent)]
    Registration(#[from] RegistrationError),
    /// The hand-off was sealed for another delegate.
    #[error("the hand-off is addressed to device {addressed}, not to this device")]
    WrongDelegate {
        /// The delegate the origin named.
        addressed: Uuid,
    },
    /// The bundle's protocol version is newer than this delegate speaks. The delegate refuses
    /// the hand-off and the origin keeps the upload.
    #[error("the bundle speaks protocol {bundle}; this device speaks up to {ours}")]
    ProtocolUnsupported {
        /// The bundle's `protocol_version`.
        bundle: String,
        /// The newest protocol this delegate speaks.
        ours: String,
    },
    /// A member of the bundle does not match what the signed manifest commits to, or its bytes
    /// do not hash to what its request declares. Carries what failed.
    #[error("the hand-off does not verify: {0}")]
    Tampered(String),
    /// Persisting, reading or removing the delegate's copy failed.
    #[error("delegate inbox: {0}")]
    Inbox(String),
    /// The upload itself failed.
    #[error(transparent)]
    Upload(#[from] UploadError),
    /// The origin ledger knows no delegation for the asset.
    #[error("no delegation is recorded for asset {0}")]
    UnknownDelegation(Uuid),
    /// An acknowledgement names another hand-off or another delegate than the one recorded.
    #[error("the acknowledgement does not match the recorded hand-off")]
    AckMismatch,
    /// A hand-off pulled over the peering channel was sealed by another device than the peer the
    /// handshake verified: a peer serves only its own hand-offs.
    #[error("the hand-off was sealed by device {origin}, not by the verified peer {peer}")]
    WrongOrigin {
        /// The origin the hand-off names.
        origin: Uuid,
        /// The peer the channel verified.
        peer: Uuid,
    },
}

/// The server's `error.*` codes that refuse a hand-off's requests for good. The delegate sends
/// the origin's signed requests verbatim and can change none of them, so no later run of the
/// same hand-off can succeed:
///
/// - `error.upload.envelope_rejected`: finalization re-validated the manifest and refused it —
///   a create sealed under an album epoch the album has moved past (invariant 18), a signer
///   revoked or not the account's, a signature that does not verify, or a role conflict.
/// - `error.upload.envelope_mismatch`: a request contradicts its own manifest envelope.
/// - `error.upload.stale_revival`: the asset's chain has moved past the one the manifest
///   extends — a conflicting provenance only the origin can rebase.
/// - `error.upload.nonce_reused`: the asset has used the manifest's nonce prefix for another file,
///   so the same bytes are refused every time.
///
/// The create-time answers to the conditions finalization answers with `envelope_rejected` are
/// permanent for the same reason, so a condition is classified the same whichever step meets it:
///
/// - `error.upload.timestamp_out_of_range`: the signed manifest's timestamp is outside the
///   accepted window (past the drift allowance); the timestamp is signed and cannot change.
/// - `error.upload.album_access_denied`: the album is missing, closed, or not writable by the
///   uploader.
/// - `error.upload.device_not_authorized`: the signing device is not authorized in the
///   uploader's directory.
pub const PERMANENT_UPLOAD_REFUSALS: [&str; 7] = [
    capsule_i18n::error_codes::UPLOAD_ENVELOPE_REJECTED,
    capsule_i18n::error_codes::UPLOAD_ENVELOPE_MISMATCH,
    capsule_i18n::error_codes::UPLOAD_STALE_REVIVAL,
    capsule_i18n::error_codes::UPLOAD_NONCE_REUSED,
    capsule_i18n::error_codes::UPLOAD_TIMESTAMP_OUT_OF_RANGE,
    capsule_i18n::error_codes::UPLOAD_ALBUM_ACCESS_DENIED,
    capsule_i18n::error_codes::UPLOAD_DEVICE_NOT_AUTHORIZED,
];

impl DelegationError {
    /// The stable name a `--json` report and a channel refusal carry this error under. A refused
    /// device or directory is named by its [`PeeringError::kind`]; every other variant has its
    /// own name, never renamed.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Peering(error) => error.kind(),
            Self::SelfDelegation => "self_delegation",
            Self::Malformed(_) => "malformed",
            Self::UnsupportedFormat { .. } => "unsupported_format",
            Self::WrongDelegate { .. } => "wrong_delegate",
            Self::Registration(RegistrationError::Closed | RegistrationError::NotFound) => {
                "hand_off_closed"
            }
            Self::Registration(_) => "registration",
            Self::ProtocolUnsupported { .. } => "protocol_unsupported",
            Self::Tampered(_) => "tampered",
            Self::Inbox(_) => "inbox",
            Self::Upload(_) => "upload",
            Self::UnknownDelegation(_) => "unknown_delegation",
            Self::AckMismatch => "ack_mismatch",
            Self::WrongOrigin { .. } => "wrong_origin",
        }
    }

    /// The stable `error.*` code the server supplied, when there was one.
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::Upload(UploadError::UpgradeRequired { .. }) => {
                Some(capsule_i18n::error_codes::PROTOCOL_VERSION_UNSUPPORTED)
            }
            Self::Upload(error) => error.error_code(),
            Self::Registration(error) => error.error_code(),
            _ => None,
        }
    }

    /// Whether the server no longer waits for this device: the hand-off was forfeited or withdrawn,
    /// or its record is gone. The delegate stops, and keeps its copy until it finds every member in
    /// custody ([`settle`]), whoever uploaded it.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        match self {
            Self::Registration(error) => matches!(
                error,
                RegistrationError::Closed | RegistrationError::NotFound
            ),
            Self::Upload(error) => {
                error.error_code() == Some(capsule_i18n::error_codes::UPLOAD_HANDOFF_CLOSED)
            }
            _ => false,
        }
    }

    /// Whether a hand-off the delegate holds, failing with this error, can never succeed, so
    /// [`dispose_failure`] quarantines the delegate's copy rather than retrying it.
    ///
    /// Permanent: the origin is no longer an unrevoked device of the pinned directory (revoked
    /// or removed after the hand-off was accepted); the held bytes no longer verify (malformed,
    /// addressed to another device, tampered with); or the server refused the requests with one
    /// of [`PERMANENT_UPLOAD_REFUSALS`]. Everything else is transient and keeps the copy for
    /// the next run: this device's directory or trust state, a container or protocol newer
    /// than this build (an update reads it), the inbox, the network, an outage, quota, rate
    /// limits, and any other refusal.
    #[must_use]
    pub fn is_permanent(&self) -> bool {
        match self {
            Self::Peering(PeeringError::UnknownDevice(_) | PeeringError::RevokedDevice(_))
            | Self::Malformed(_)
            | Self::WrongDelegate { .. }
            | Self::Tampered(_) => true,
            Self::Upload(UploadError::Rejected {
                code: Some(code), ..
            }) => PERMANENT_UPLOAD_REFUSALS.contains(&code.as_str()),
            _ => false,
        }
    }
}

/// The ladder tier a blob role belongs to (transfer upload doc, §Upload Tiering).
#[must_use]
pub fn tier_of(role: BlobRole) -> UploadTier {
    match role {
        BlobRole::Provenance | BlobRole::Metadata | BlobRole::Backup => UploadTier::Index,
        BlobRole::DerivativeManifest | BlobRole::Derivative => UploadTier::Preview,
        BlobRole::Original => UploadTier::Original,
    }
}

// ─── The hand-off container ───────────────────────────────────────────────────

/// The hand-off's header: who handed what to whom, and each member's upload request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandOffHeader {
    /// The container format ([`HAND_OFF_FORMAT`]).
    pub format: u16,
    /// The hand-off, as the server knows it. Every member's request names it too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hand_off_id: Option<Uuid>,
    /// The asset the bundle uploads.
    pub asset_id: Uuid,
    /// The device that sealed and signed the bundle.
    pub origin_device: Uuid,
    /// The device the origin handed it to.
    pub delegate_device: Uuid,
    /// The bundle's protocol version — the one every request declares.
    pub protocol_version: String,
    /// Each member's `POST /v1/upload` body, in ladder order. The member's bytes follow the
    /// header in the same order, each exactly `request.size` long.
    pub members: Vec<CreateUploadRequest>,
}

/// One asset's sealed upload bundle, as it moves from the origin to the delegate.
#[derive(Clone)]
pub struct HandOff {
    /// The header.
    pub header: HandOffHeader,
    /// Each member's bytes, in header order.
    pub blobs: Vec<Contents>,
}

impl fmt::Debug for HandOff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HandOff")
            .field("header", &self.header)
            .field("bytes", &self.blobs.iter().map(Contents::len).sum::<u64>())
            .finish()
    }
}

fn unreadable(error: io::Error) -> DelegationError {
    DelegationError::Inbox(format!("read the hand-off: {error}"))
}

/// Write everything that precedes the members: the magic, the header's length and the header.
fn write_header(header: &HandOffHeader, out: &mut impl io::Write) -> Result<(), DelegationError> {
    let header = serde_json::to_vec(header)
        .map_err(|error| DelegationError::Malformed(error.to_string()))?;
    let length = u32::try_from(header.len())
        .ok()
        .filter(|_| header.len() <= MAX_HAND_OFF_HEADER)
        .ok_or_else(|| DelegationError::Malformed("the header exceeds its ceiling".into()))?;
    out.write_all(MAGIC)
        .and_then(|()| out.write_all(&length.to_be_bytes()))
        .and_then(|()| out.write_all(&header))
        .map_err(|error| DelegationError::Inbox(format!("write the hand-off: {error}")))
}

impl HandOff {
    /// Write the container to `out`: the magic `CAPSHOF1`, the header's length (`u32`,
    /// big-endian), the header as JSON, then every member's bytes in header order.
    ///
    /// # Errors
    ///
    /// [`DelegationError::Malformed`] when the header does not serialize or exceeds
    /// [`MAX_HAND_OFF_HEADER`], and [`DelegationError::Inbox`] when a byte cannot be read or
    /// written.
    pub fn write_to(&self, out: &mut impl io::Write) -> Result<(), DelegationError> {
        write_header(&self.header, out)?;
        for blob in &self.blobs {
            blob.copy_to(out)
                .map_err(|error| DelegationError::Inbox(format!("copy a member: {error}")))?;
        }
        Ok(())
    }

    /// Read a container back: its header, and that the members' lengths fill the rest exactly. No
    /// member is read. [`verify_hand_off`] decides whether to trust it.
    ///
    /// # Errors
    ///
    /// [`DelegationError::Malformed`] for anything that is not a well-formed container,
    /// [`DelegationError::UnsupportedFormat`] for one a newer build wrote, and
    /// [`DelegationError::Inbox`] when it cannot be read.
    pub fn decode(contents: &Contents) -> Result<Self, DelegationError> {
        const PREFIX: usize = MAGIC.len() + 4;
        let malformed = |what: &str| DelegationError::Malformed(what.to_owned());
        if contents.len() < PREFIX as u64 {
            return Err(malformed("not a hand-off"));
        }
        let prefix = contents.read(0, PREFIX).map_err(unreadable)?;
        let length = prefix
            .strip_prefix(MAGIC.as_slice())
            .and_then(|length| length.first_chunk::<4>())
            .ok_or_else(|| malformed("not a hand-off"))?;
        let length = u32::from_be_bytes(*length) as usize;
        let mut at = (PREFIX + length) as u64;
        if length > MAX_HAND_OFF_HEADER || at > contents.len() {
            return Err(malformed("header length out of bounds"));
        }
        let header = contents.read(PREFIX as u64, length).map_err(unreadable)?;
        let format = serde_json::from_slice::<serde_json::Value>(&header)
            .ok()
            .and_then(|value| value.get("format").and_then(serde_json::Value::as_u64))
            .ok_or_else(|| malformed("the header names no format"))?;
        if format > u64::from(HAND_OFF_FORMAT) {
            return Err(DelegationError::UnsupportedFormat {
                found: u16::try_from(format).unwrap_or(u16::MAX),
            });
        }
        let header: HandOffHeader = serde_json::from_slice(&header)
            .map_err(|error| DelegationError::Malformed(error.to_string()))?;
        let mut blobs = Vec::with_capacity(header.members.len());
        for member in &header.members {
            let blob = contents
                .part(at, member.size)
                .ok_or_else(|| malformed("truncated member"))?;
            blobs.push(blob);
            at += member.size;
        }
        if at != contents.len() {
            return Err(malformed("trailing bytes after the last member"));
        }
        Ok(Self { header, blobs })
    }
}

// ─── The origin ───────────────────────────────────────────────────────────────

/// One blob the origin handed off, as the origin itself computed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnBlob {
    /// The blob's role.
    pub role: BlobRole,
    /// The content address the origin computed.
    pub hash: Hash32,
    /// Its size.
    pub size: u64,
}

/// A sealed hand-off: the container to send and what the origin records about it.
#[derive(Debug, Clone)]
pub struct SealedHandOff {
    /// The container, in the file it was sealed into.
    pub contents: Contents,
    /// Its content address, in lowercase hex: what an acknowledgement names and a ranged pull
    /// verifies.
    pub address: String,
    /// The hand-off, as the server is to know it.
    pub hand_off_id: Uuid,
    /// The asset.
    pub asset_id: Uuid,
    /// This device.
    pub origin: Uuid,
    /// The delegate it is addressed to.
    pub delegate: Uuid,
    /// Every blob, as the origin computed it.
    pub own: Vec<OwnBlob>,
}

impl SealedHandOff {
    /// What the origin signs for the server before it releases the bundle. The delegate has
    /// `window_ms` to start, and then as long between one sign of progress and the next.
    ///
    /// # Errors
    ///
    /// [`DelegationError::Malformed`] when the address is not one.
    pub fn registration(&self, window_ms: u64) -> Result<Registration, DelegationError> {
        let window = (window_ms / 1000).clamp(1, MAX_WINDOW_SECS);
        Ok(Registration {
            hand_off_id: self.hand_off_id,
            asset_id: self.asset_id,
            origin_device: self.origin,
            courier_device: self.delegate,
            address: address_of(&self.address)?,
            members: self
                .own
                .iter()
                .map(|blob| blob.hash)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            start_within_secs: window,
            liveness_secs: window,
        })
    }
}

/// The content address `hex` spells.
fn address_of(hex: &str) -> Result<Hash32, DelegationError> {
    Hash32::from_hex(hex).map_err(|_| DelegationError::Malformed("not a content address".into()))
}

/// Seal `bundle` for `delegate` into the file `to`: the full upload bundle exactly as the origin
/// would upload it, and the hashes the origin computed itself. The file is flushed to disk; no
/// member is held in memory.
///
/// The delegate must be a device of `trust`'s directory that is not revoked, and not the device
/// that signed the bundle.
///
/// The caller registers the hand-off ([`SealedHandOff::registration`]) before anybody else can
/// read the file, and deletes the file when sealing fails.
///
/// # Errors
///
/// [`DelegationError::SelfDelegation`], a [`PeeringError`] for a delegate the directory does not
/// admit, [`DelegationError::Inbox`] when the original cannot be read or the file not written, or
/// [`DelegationError::Malformed`] when the container cannot be encoded.
#[instrument(skip_all, fields(asset_id = %bundle.asset_id, %delegate))]
pub fn seal(
    bundle: &UploadBundle,
    delegate: Uuid,
    trust: &PinnedTrust,
    to: &Path,
) -> Result<SealedHandOff, DelegationError> {
    if delegate == bundle.created_by_device {
        return Err(DelegationError::SelfDelegation);
    }
    admit_device(trust, delegate)?;
    let hand_off_id = Uuid::now_v7();
    let blobs = bundle_blobs(bundle);
    let header = HandOffHeader {
        format: HAND_OFF_FORMAT,
        hand_off_id: Some(hand_off_id),
        asset_id: bundle.asset_id,
        origin_device: bundle.created_by_device,
        delegate_device: delegate,
        protocol_version: bundle.protocol_version.clone(),
        members: blobs
            .iter()
            .map(|(blob, hash)| CreateUploadRequest {
                hand_off_id: Nullable::Value(hand_off_id.to_string()),
                ..create_request(bundle, blob, hash)
            })
            .collect(),
    };
    let written = |error: io::Error| DelegationError::Inbox(format!("write the hand-off: {error}"));
    let file = File::create(to).map_err(written)?;
    let mut out = Hashing::new(BufWriter::new(&file));
    write_header(&header, &mut out)?;
    let mut own = Vec::new();
    for (blob, hash) in &blobs {
        let size = blob.bytes.size();
        let computed = copy_source(&blob.bytes, size, &mut out)
            .map_err(|error| DelegationError::Inbox(format!("copy the bundle: {error}")))?;
        if computed.to_hex() != *hash {
            // The bundle's own address disagrees with its bytes: the library is damaged, and
            // handing it off would only move the damage.
            return Err(DelegationError::Tampered(format!(
                "the origin's {:?} blob does not hash to its address",
                blob.role
            )));
        }
        own.push(OwnBlob {
            role: blob.role,
            hash: computed,
            size,
        });
    }
    out.flush().map_err(written)?;
    let (address, bytes) = out.finish();
    file.sync_all().map_err(written)?;
    let address = address.to_hex();
    tracing::info!(%address, %hand_off_id, members = own.len(), bytes, "delegation: hand-off sealed");
    Ok(SealedHandOff {
        contents: Contents::open(to).map_err(unreadable)?,
        address,
        hand_off_id,
        asset_id: bundle.asset_id,
        origin: bundle.created_by_device,
        delegate,
        own,
    })
}

/// Where a delegation stands on the origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationState {
    /// Sealed and handed over; the delegate has not acknowledged it yet.
    HandedOff,
    /// The delegate verified and persisted it. Not custody.
    Acknowledged,
    /// The origin takes the upload back: it uploads the asset itself or delegates again.
    Requeued,
    /// The server holds the asset, by the origin's own check: the original may be released.
    Released,
}

/// Why a delegation was re-queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequeueReason {
    /// The monotonic deadline passed without custody.
    DeadlineExpired,
    /// The delegate is no longer an unrevoked device of the directory.
    DelegateRevoked,
    /// The deadline was set on a monotonic clock that is gone (the device rebooted), so it can
    /// no longer be measured; the upload is taken back rather than trusted to a stale clock.
    ClockReset,
    /// The server closed the hand-off: the delegate did not start or progress in time, was
    /// revoked, or the origin withdrew it.
    Forfeited,
}

/// One delegated asset, as the origin records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delegation {
    /// The asset.
    pub asset_id: Uuid,
    /// The device it was handed to.
    pub delegate: Uuid,
    /// The hand-off's content address.
    pub hand_off: String,
    /// The hand-off, as the server knows it. Absent on one recorded before there were any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hand_off_id: Option<Uuid>,
    /// Every blob, as the origin computed it.
    pub own: Vec<OwnBlob>,
    /// The monotonic clock the deadline is on (a boot identity).
    pub clock_epoch: String,
    /// The deadline, in that clock's milliseconds.
    pub deadline_ms: u64,
    /// Where it stands.
    pub state: DelegationState,
    /// Why it was re-queued, once it was.
    pub requeued_because: Option<RequeueReason>,
    /// Signed deletes held until the create's custody exists, in the order they were made.
    pub held_deletes: Vec<Vec<u8>>,
}

impl Delegation {
    /// What releasing the original waits on: the original, metadata blob and signed manifest the
    /// origin handed off, with the hashes and sizes it computed itself.
    ///
    /// From the hand-off's record rather than the library's current head, which may have moved
    /// since: a delete binds no metadata blob, so its head would no longer name the one the
    /// create did, and the custody check would never answer for it.
    #[must_use]
    pub fn held_release(&self) -> HeldRelease {
        let find = |role: BlobRole, core: CoreBlobRole| {
            self.own
                .iter()
                .find(|blob| blob.role == role)
                .map(|blob| ReceiptExpectations {
                    ciphertext_hash: blob.hash,
                    size: blob.size,
                    role: core,
                    envelope_hash: (role == BlobRole::Provenance).then_some(blob.hash),
                })
        };
        HeldRelease {
            asset_id: self.asset_id,
            blobs: [
                find(BlobRole::Original, CoreBlobRole::Original),
                find(BlobRole::Metadata, CoreBlobRole::Metadata),
                find(BlobRole::Provenance, CoreBlobRole::Provenance),
            ]
            .into_iter()
            .flatten()
            .collect(),
        }
    }

    /// The line an origin shows for the asset while it waits: the delegate it was handed to,
    /// awaiting the server.
    #[must_use]
    pub fn status_line(&self, delegate_name: &str) -> String {
        match self.state {
            DelegationState::HandedOff | DelegationState::Acknowledged => {
                format!("handed to {delegate_name}, awaiting server")
            }
            DelegationState::Requeued => "re-queued to upload from this device".to_owned(),
            DelegationState::Released => "held by the server".to_owned(),
        }
    }

    /// Whether the origin still leaves the upload to the delegate.
    #[must_use]
    pub fn is_open(&self) -> bool {
        matches!(
            self.state,
            DelegationState::HandedOff | DelegationState::Acknowledged
        )
    }
}

/// A delegate's acknowledgement: it verified the hand-off and persisted it durably. Not custody.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandOffAck {
    /// The asset.
    pub asset_id: Uuid,
    /// The hand-off's content address, as the delegate computed it over what it received.
    pub hand_off: String,
    /// The acknowledging device.
    pub delegate_device: Uuid,
}

/// What [`OriginLedger::hold_delete`] did with a signed delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteDisposition {
    /// The asset's create has no confirmed custody yet: the delete is held, and
    /// [`OriginLedger::release`] hands it back once custody is confirmed.
    Held,
    /// No open delegation: send it now.
    SendNow(Vec<u8>),
}

/// What [`OriginLedger::release`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseOutcome {
    /// Custody is confirmed: the original may be released, and these held deletes may now be
    /// sent, in order.
    Released {
        /// The deletes held for the asset.
        deletes: Vec<Vec<u8>>,
    },
    /// Not yet: the original stays pinned.
    Retained(RetainReason),
}

/// The origin's record of every asset it handed off: pinned until its own custody check
/// passes, re-queued on a deadline or a revocation.
///
/// Serializable whole, so a client persists it beside its own state and reloads it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginLedger {
    delegations: BTreeMap<Uuid, Delegation>,
}

impl OriginLedger {
    /// An empty ledger.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Every recorded delegation, by asset.
    pub fn delegations(&self) -> impl Iterator<Item = &Delegation> {
        self.delegations.values()
    }

    /// The delegation recorded for `asset_id`.
    #[must_use]
    pub fn get(&self, asset_id: &Uuid) -> Option<&Delegation> {
        self.delegations.get(asset_id)
    }

    /// Record `sealed` as handed over now: pinned, with a deadline `deadline_ms` from `now_ms`
    /// on the monotonic clock `clock_epoch` names.
    ///
    /// Recording an asset that already has an open delegation replaces it: the origin delegated
    /// again, and only the newest hand-off is waited on (the older one, if its delegate still
    /// uploads it, is resolved by deduplication).
    pub fn hand_off(
        &mut self,
        sealed: &SealedHandOff,
        clock_epoch: &str,
        now_ms: u64,
        deadline_ms: u64,
    ) {
        let held_deletes = self
            .delegations
            .remove(&sealed.asset_id)
            .map_or_default(|previous| previous.held_deletes);
        tracing::info!(
            asset_id = %sealed.asset_id,
            delegate = %sealed.delegate,
            hand_off = %sealed.address,
            deadline_ms,
            "delegation: recorded hand-off; the original stays pinned"
        );
        self.delegations.insert(
            sealed.asset_id,
            Delegation {
                asset_id: sealed.asset_id,
                delegate: sealed.delegate,
                hand_off: sealed.address.clone(),
                hand_off_id: Some(sealed.hand_off_id),
                own: sealed.own.clone(),
                clock_epoch: clock_epoch.to_owned(),
                deadline_ms: now_ms.saturating_add(deadline_ms),
                state: DelegationState::HandedOff,
                requeued_because: None,
                held_deletes,
            },
        );
    }

    /// Take the delegate's acknowledgement. It must name the recorded hand-off and delegate.
    /// Changes nothing about custody.
    ///
    /// # Errors
    ///
    /// [`DelegationError::UnknownDelegation`] or [`DelegationError::AckMismatch`].
    pub fn acknowledge(&mut self, ack: &HandOffAck) -> Result<(), DelegationError> {
        let delegation = self
            .delegations
            .get_mut(&ack.asset_id)
            .ok_or(DelegationError::UnknownDelegation(ack.asset_id))?;
        if delegation.hand_off != ack.hand_off || delegation.delegate != ack.delegate_device {
            tracing::warn!(asset_id = %ack.asset_id, "delegation: an acknowledgement did not match");
            return Err(DelegationError::AckMismatch);
        }
        if delegation.state == DelegationState::HandedOff {
            delegation.state = DelegationState::Acknowledged;
        }
        tracing::info!(asset_id = %ack.asset_id, "delegation: delegate acknowledged; not custody");
        Ok(())
    }

    /// Take the server's word for how `asset_id`'s hand-off stands. One the server closed is
    /// re-queued, and `true` is returned. One it waits for gets the server's deadline in place of
    /// this device's, from `now_ms` on the clock `clock_epoch` names, so a delegate that makes
    /// progress is left to it. `standing` is `None` when the server has no record any more.
    ///
    /// The server's word moves only the question of who uploads. It releases nothing.
    pub fn stands(
        &mut self,
        asset_id: &Uuid,
        standing: Option<&HandOffStatus>,
        clock_epoch: &str,
        now_ms: u64,
    ) -> bool {
        let Some(delegation) = self.delegations.get_mut(asset_id).filter(|d| d.is_open()) else {
            return false;
        };
        let closed = match standing.map(|status| status.state) {
            // The custody of a completed one is what releases it, and is about to be asked for.
            Some(HandOffState::Registered | HandOffState::Started | HandOffState::Completed) => {
                false
            }
            Some(HandOffState::Forfeited | HandOffState::Withdrawn) | None => true,
        };
        if closed {
            tracing::warn!(%asset_id, delegate = %delegation.delegate, "delegation: closed by the server; the origin takes the upload back");
            delegation.state = DelegationState::Requeued;
            delegation.requeued_because = Some(RequeueReason::Forfeited);
            return true;
        }
        let lapses_in = standing.and_then(|status| status.lapses_in.as_option().copied());
        clock_epoch.clone_into(&mut delegation.clock_epoch);
        delegation.deadline_ms =
            now_ms.saturating_add(lapses_in.map_or(DEFAULT_HAND_OFF_DEADLINE_MS, |secs| {
                secs.saturating_mul(1000)
            }));
        false
    }

    /// Re-queue every open delegation whose deadline passed on `clock_epoch` at `now_ms`, whose
    /// deadline was set on another clock, or whose delegate `trust` no longer admits. Returns
    /// the assets re-queued, for the caller to upload itself or delegate again.
    pub fn due(
        &mut self,
        trust: &PinnedTrust,
        clock_epoch: &str,
        now_ms: u64,
    ) -> Vec<(Uuid, RequeueReason)> {
        let mut requeued = Vec::new();
        for delegation in self.delegations.values_mut().filter(|d| d.is_open()) {
            let reason = if admit_device(trust, delegation.delegate).is_err() {
                Some(RequeueReason::DelegateRevoked)
            } else if delegation.clock_epoch != clock_epoch {
                Some(RequeueReason::ClockReset)
            } else if now_ms >= delegation.deadline_ms {
                Some(RequeueReason::DeadlineExpired)
            } else {
                None
            };
            if let Some(reason) = reason {
                tracing::warn!(
                    asset_id = %delegation.asset_id,
                    delegate = %delegation.delegate,
                    ?reason,
                    "delegation: re-queued; the origin takes the upload back"
                );
                delegation.state = DelegationState::Requeued;
                delegation.requeued_because = Some(reason);
                requeued.push((delegation.asset_id, reason));
            }
        }
        requeued
    }

    /// Release `asset_id`'s original only through the verify-before-destroy gate: `verifier`
    /// answers for the **origin's own** hashes and must be backed by facts the origin fetched
    /// with its own session ([`ReleaseCoordinator::resolve_custody`]), never anything the
    /// delegate relayed. `verify_asset_accepted` is the origin's own `verify_asset` of the asset,
    /// and `read_back` whether the origin's copy still hashes to the signed original.
    ///
    /// A released asset hands back its held deletes. Either upload's custody releases it — the
    /// gate names content hashes, not who uploaded them — so a re-queued asset the origin
    /// uploaded itself releases through here too.
    ///
    /// # Errors
    ///
    /// [`DelegationError::UnknownDelegation`].
    pub fn release<V: StorageVerifier + ?Sized>(
        &mut self,
        asset_id: Uuid,
        verifier: &V,
        verify_asset_accepted: bool,
        read_back: bool,
    ) -> Result<ReleaseOutcome, DelegationError> {
        let delegation = self
            .delegations
            .get_mut(&asset_id)
            .ok_or(DelegationError::UnknownDelegation(asset_id))?;
        if delegation.state == DelegationState::Released {
            return Ok(ReleaseOutcome::Released {
                deletes: Vec::new(),
            });
        }
        if !read_back {
            tracing::warn!(%asset_id, "delegation: the origin's copy does not read back; kept");
            return Ok(ReleaseOutcome::Retained(RetainReason::ReadBackMismatch));
        }
        let hashes = delegation.held_release().blob_hashes();
        match ReleaseGate::new(verifier).may_release(asset_id, &hashes, verify_asset_accepted) {
            ReleaseDecision::Release => {
                delegation.state = DelegationState::Released;
                let deletes = std::mem::take(&mut delegation.held_deletes);
                tracing::info!(
                    %asset_id,
                    held_deletes = deletes.len(),
                    "delegation: custody confirmed by the origin's own check; released"
                );
                Ok(ReleaseOutcome::Released { deletes })
            }
            ReleaseDecision::Retain(reason) => {
                tracing::debug!(%asset_id, ?reason, "delegation: not yet held; still pinned");
                Ok(ReleaseOutcome::Retained(reason))
            }
        }
    }

    /// A signed delete of `asset_id`: held while its create has no confirmed custody (an open
    /// or re-queued delegation), so the server never sees a delete for an asset it has not
    /// indexed; otherwise returned to send now.
    pub fn hold_delete(&mut self, asset_id: Uuid, delete: Vec<u8>) -> DeleteDisposition {
        match self.delegations.get_mut(&asset_id) {
            Some(delegation) if delegation.state != DelegationState::Released => {
                tracing::info!(%asset_id, "delegation: delete held until the create's custody");
                delegation.held_deletes.push(delete);
                DeleteDisposition::Held
            }
            _ => DeleteDisposition::SendNow(delete),
        }
    }

    /// Forget a released or re-queued delegation the caller has finished with.
    pub fn forget(&mut self, asset_id: &Uuid) -> Option<Delegation> {
        self.delegations.remove(asset_id)
    }
}

// ─── The delegate ─────────────────────────────────────────────────────────────

/// A hand-off the delegate verified: every member hashes to what its request declares, the
/// signed manifest verifies under the origin's published key, and every member is the one the
/// manifest commits to.
#[derive(Debug, Clone)]
pub struct VerifiedHandOff {
    /// The container's content address.
    pub address: String,
    /// The verified container.
    pub hand_off: HandOff,
}

impl VerifiedHandOff {
    /// The asset.
    #[must_use]
    pub fn asset_id(&self) -> Uuid {
        self.hand_off.header.asset_id
    }

    /// Each member's request and bytes, in ladder order.
    pub fn members(&self) -> impl Iterator<Item = (&CreateUploadRequest, &Contents)> {
        self.hand_off
            .header
            .members
            .iter()
            .zip(&self.hand_off.blobs)
    }

    /// What this device signs before its first create, for a hand-off the server knows.
    ///
    /// # Errors
    ///
    /// [`DelegationError::Malformed`] when the address is not one.
    pub fn start(&self) -> Result<Option<Start>, DelegationError> {
        let header = &self.hand_off.header;
        let address = address_of(&self.address)?;
        Ok(header.hand_off_id.map(|hand_off_id| Start {
            hand_off_id,
            courier_device: header.delegate_device,
            address,
        }))
    }

    /// What custody of every member the server can receipt looks like, for [`settle`].
    #[must_use]
    pub fn held_release(&self) -> HeldRelease {
        let blobs = self
            .members()
            .filter_map(|(request, _)| {
                let role = match request.blob_role {
                    BlobRole::Original => CoreBlobRole::Original,
                    BlobRole::Derivative => CoreBlobRole::Derivative,
                    BlobRole::Metadata => CoreBlobRole::Metadata,
                    BlobRole::Provenance => CoreBlobRole::Provenance,
                    BlobRole::Backup | BlobRole::DerivativeManifest => return None,
                };
                // The hash its bytes were found to have when the hand-off was verified.
                let hash = address_of(&request.hash).ok()?;
                Some(ReceiptExpectations {
                    ciphertext_hash: hash,
                    size: request.size,
                    role,
                    envelope_hash: (request.blob_role == BlobRole::Provenance).then_some(hash),
                })
            })
            .collect();
        HeldRelease {
            asset_id: self.asset_id(),
            blobs,
        }
    }
}

/// Check that `blob` begins with the header its signed manifest describes. One that does not opens
/// for nobody, and the server refuses it only once it is uploaded.
fn begins_as(blob: &Contents, described: &DescribedBlob) -> Result<(), DelegationError> {
    let length = usize::try_from(blob.len()).map_or(HEADER_LEN, |len| len.min(HEADER_LEN));
    let first = blob.read(0, length).map_err(unreadable)?;
    BlobHeader::parse(&first)
        .and_then(|header| header.agrees(described))
        .map_err(|error| DelegationError::Tampered(format!("a member's blob header: {error}")))
}

/// Verify a hand-off addressed to `delegate_device`, all or nothing.
///
/// `trust` is the account's directory as this device pins it (admitted against `versions`, so a
/// stale directory cannot readmit a revoked origin). A bundle of a later protocol date than
/// this build speaks is refused.
///
/// # Errors
///
/// The [`DelegationError`] naming the first check that failed. Nothing is persisted.
#[instrument(skip_all, fields(bytes = contents.len(), delegate = %delegate_device))]
pub fn verify_hand_off(
    contents: &Contents,
    trust: &PinnedTrust,
    versions: &dyn DirectoryVersions,
    delegate_device: Uuid,
) -> Result<VerifiedHandOff, DelegationError> {
    admit_directory(trust, versions)?;
    let hand_off = HandOff::decode(contents)?;
    let header = &hand_off.header;
    if header.delegate_device != delegate_device {
        return Err(DelegationError::WrongDelegate {
            addressed: header.delegate_device,
        });
    }
    if header.protocol_version.as_str() > PROTOCOL_VERSION {
        tracing::info!(
            bundle = %header.protocol_version,
            ours = PROTOCOL_VERSION,
            "delegation: refusing a bundle newer than this device speaks"
        );
        return Err(DelegationError::ProtocolUnsupported {
            bundle: header.protocol_version.clone(),
            ours: PROTOCOL_VERSION.to_owned(),
        });
    }
    let origin = admit_device(trust, header.origin_device)?;

    let tampered = |what: String| DelegationError::Tampered(what);
    // Every member: its bytes are what its request declares, and its request is this bundle's.
    let mut hashes = Vec::with_capacity(hand_off.blobs.len());
    let named = header.hand_off_id.map(|id| id.to_string());
    for (request, blob) in header.members.iter().zip(&hand_off.blobs) {
        let actual = blob.hash().map_err(unreadable)?;
        hashes.push(actual);
        if request.hand_off_id.as_option() != named.as_ref() {
            return Err(tampered("a member names another hand-off".into()));
        }
        if actual.to_hex() != request.hash
            || request.manifest_envelope.ciphertext_hash != request.hash
        {
            return Err(tampered(format!(
                "a {:?} member does not hash to its declared address",
                request.blob_role
            )));
        }
        if request.protocol_version != header.protocol_version
            || request.manifest_envelope.protocol_version != header.protocol_version
        {
            return Err(tampered("a member declares another protocol".into()));
        }
        if request.manifest_envelope.file_id != header.asset_id.to_string()
            || request.manifest_envelope.created_by_device != header.origin_device.to_string()
        {
            return Err(tampered("a member names another asset or device".into()));
        }
    }

    let only = |role: BlobRole| {
        let mut found = header
            .members
            .iter()
            .zip(hand_off.blobs.iter().zip(&hashes))
            .filter(|(request, _)| request.blob_role == role)
            .map(|(_, member)| member);
        let first = found.next();
        if found.next().is_some() {
            return Err(tampered(format!("more than one {role:?} member")));
        }
        Ok(first)
    };
    let signed_document = |blob: &Contents| {
        if blob.len() > MAX_SIGNED_MEMBER as u64 {
            return Err(tampered("a signed member is too large to be one".into()));
        }
        blob.read_up_to(MAX_SIGNED_MEMBER).map_err(unreadable)
    };
    let (provenance, _) =
        only(BlobRole::Provenance)?.ok_or_else(|| tampered("no provenance member".into()))?;
    let provenance = signed_document(provenance)?;
    let (original_bytes, original) =
        only(BlobRole::Original)?.ok_or_else(|| tampered("no original member".into()))?;
    let metadata = only(BlobRole::Metadata)?;

    // The signed manifest: the origin's, verifying under the key its directory entry publishes.
    let record = ProvenanceRecord::decode(&provenance)
        .map_err(|error| tampered(format!("the provenance member: {error}")))?;
    // The chain head is the hash of these bytes, so a re-spelling of the same values is not the
    // record the origin produced: the server would refuse it, and the delegate refuses it first.
    if cbor::to_canonical_vec(&record).ok().as_deref() != Some(&provenance[..]) {
        return Err(tampered(
            "the provenance record is not canonically encoded".into(),
        ));
    }
    if record.asset_id != header.asset_id || !record.mirrors_manifest() {
        return Err(tampered(
            "the provenance record disagrees with its manifest".into(),
        ));
    }
    let manifest = &record.manifest;
    let core = &manifest.core;
    if core.file_id != header.asset_id || core.created_by_device != header.origin_device {
        return Err(tampered(
            "the manifest names another asset or device".into(),
        ));
    }
    verify_device_signature(manifest, &trust.directory)
        .map_err(|reason| tampered(format!("the manifest's signature: {reason:?}")))?;

    // Every member the manifest commits to is the member carried.
    if core.ciphertext_hash != *original {
        return Err(tampered(
            "the original is not the one the manifest signs".into(),
        ));
    }
    begins_as(original_bytes, &core.described_original())?;
    match (core.metadata_blob_hash, metadata) {
        (Some(signed), Some((bytes, carried))) if signed == *carried => {
            let described = core.described_metadata().ok_or_else(|| {
                tampered("the manifest does not describe its metadata blob".into())
            })?;
            begins_as(bytes, &described)?;
        }
        (None, None) => {}
        _ => {
            return Err(tampered(
                "the metadata blob is not the one the manifest signs".into(),
            ));
        }
    }
    for request in &header.members {
        let envelope = &request.manifest_envelope;
        let agrees = envelope.created_by_user == core.created_by_user.to_string()
            && envelope.album_id.as_option() == Some(&core.album_id.to_string())
            && envelope.amk_version == core.amk_version.0
            && envelope.timestamp == core.timestamp
            && envelope.metadata_blob_hash.as_option()
                == core.metadata_blob_hash.map(|hash| hash.to_hex()).as_ref()
            && envelope.prior_provenance_hash.as_option()
                == core
                    .prior_provenance_hash
                    .map(|hash| hash.to_hex())
                    .as_ref();
        if !agrees {
            return Err(tampered(format!(
                "a {:?} member's envelope is not the signed manifest's",
                request.blob_role
            )));
        }
    }

    // Derivatives: each derivative manifest is the origin's, for this asset, and each
    // derivative is one a derivative manifest signs.
    let mut signed_derivatives = BTreeMap::new();
    for (request, blob) in header.members.iter().zip(&hand_off.blobs) {
        if request.blob_role != BlobRole::DerivativeManifest {
            continue;
        }
        let blob = signed_document(blob)?;
        let derivative: DerivativeManifest = cbor::from_slice(&blob)
            .map_err(|error| tampered(format!("a derivative manifest: {error}")))?;
        if cbor::to_canonical_vec(&derivative).ok().as_deref() != Some(&blob[..]) {
            return Err(tampered(
                "a derivative manifest is not canonically encoded".into(),
            ));
        }
        let signed_by_origin = derivative.core.generated_by_device == header.origin_device
            && derivative.device_sig.classical_algorithm()
                == origin.dsk_public.classical_algorithm()
            && origin.dsk_public.verify(
                capsule_core::crypto::signed_kind::SignedKind::DerivativeManifest,
                &derivative.signing_bytes(),
                &derivative.device_sig,
            );
        if derivative.core.source_asset_id != header.asset_id || !signed_by_origin {
            return Err(tampered(
                "a derivative manifest is not the origin's for this asset".into(),
            ));
        }
        if verify_derivative_format(&derivative).is_err() {
            return Err(tampered(format!(
                "a derivative manifest names the format {:?}",
                derivative.core.format
            )));
        }
        let described = derivative.core.described_blob();
        signed_derivatives.insert(
            (derivative.core.ciphertext_hash, derivative.core.format),
            described,
        );
    }
    let carried = header.members.iter().zip(&hand_off.blobs).zip(&hashes);
    for ((request, blob), hash) in carried {
        if request.blob_role == BlobRole::Derivative {
            let described = signed_derivatives
                .get(&(*hash, request.content_type.clone()))
                .ok_or_else(|| tampered("a derivative no derivative manifest signs".into()))?;
            begins_as(blob, described)?;
        }
    }

    let address = contents.hash().map_err(unreadable)?.to_hex();
    tracing::info!(
        %address,
        asset_id = %header.asset_id,
        origin = %header.origin_device,
        members = header.members.len(),
        "delegation: hand-off verified"
    );
    Ok(VerifiedHandOff { address, hand_off })
}

/// Why a held hand-off was quarantined, recorded beside its copy when it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quarantine {
    /// The asset the hand-off uploads; nil when its header could not be read.
    pub asset_id: Uuid,
    /// The caller's stable name for the failure (the CLI's `--json` `kind`).
    pub kind: String,
    /// The server's stable `error.*` code, when it supplied one.
    pub code: Option<String>,
    /// The English detail.
    pub message: String,
}

impl Quarantine {
    /// The note for a held hand-off of `asset_id` that failed for good with `error`, named
    /// `kind`.
    #[must_use]
    pub fn new(asset_id: Uuid, kind: &str, error: &DelegationError) -> Self {
        Self {
            asset_id,
            kind: kind.to_owned(),
            code: error.error_code().map(str::to_owned),
            message: error.to_string(),
        }
    }
}

/// Where a delegate keeps the hand-offs it accepted until custody is confirmed. Never a library:
/// a delegate copy is not an asset of the delegate's.
///
/// A copy is either **held** (listed by [`addresses`](Self::addresses) and uploaded on every
/// run) or **quarantined** (kept byte for byte with its [`Quarantine`] note, never retried, and
/// deleted only by [`discard`](Self::discard)).
pub trait DelegateInbox: Send + Sync {
    /// Persist `contents` under `address` **durably** — written and synced, its directory entry
    /// too — before returning. An acknowledgement follows only after this returns.
    fn persist(&self, address: &str, contents: &Contents) -> io::Result<()>;
    /// What is held under `address`.
    fn load(&self, address: &str) -> io::Result<Option<Contents>>;
    /// Every address held. A quarantined copy is not held.
    fn addresses(&self) -> io::Result<Vec<String>>;
    /// Delete the copy under `address`. Removing an absent one is not an error.
    fn remove(&self, address: &str) -> io::Result<()>;
    /// Move the held copy under `address` to quarantine with `note`, **durably**, keeping its
    /// bytes. Quarantining an absent copy is not an error.
    fn quarantine(&self, address: &str, note: &Quarantine) -> io::Result<()>;
    /// Every quarantined copy's address and note, each once.
    fn quarantined(&self) -> io::Result<Vec<(String, Quarantine)>>;
    /// The bytes of the quarantined copy under `address`.
    fn load_quarantined(&self, address: &str) -> io::Result<Option<Contents>>;
    /// Delete the quarantined copy under `address`, returning its note, or `None` when no copy
    /// under `address` is quarantined (a held copy is left alone).
    fn discard(&self, address: &str) -> io::Result<Option<Quarantine>>;
}

/// An in-memory [`DelegateInbox`]: durable for the life of the process.
#[derive(Debug, Default)]
pub struct MemoryInbox(Mutex<MemoryHeld>);

#[derive(Debug, Default)]
struct MemoryHeld {
    held: BTreeMap<String, Contents>,
    quarantined: BTreeMap<String, (Contents, Quarantine)>,
}

impl MemoryInbox {
    fn held(&self) -> io::Result<std::sync::MutexGuard<'_, MemoryHeld>> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("the inbox lock is poisoned"))
    }
}

impl DelegateInbox for MemoryInbox {
    fn persist(&self, address: &str, contents: &Contents) -> io::Result<()> {
        let mut bytes = Vec::new();
        contents.copy_to(&mut bytes)?;
        self.held()?.held.insert(address.to_owned(), bytes.into());
        Ok(())
    }

    fn load(&self, address: &str) -> io::Result<Option<Contents>> {
        Ok(self.held()?.held.get(address).cloned())
    }

    fn addresses(&self) -> io::Result<Vec<String>> {
        Ok(self.held()?.held.keys().cloned().collect())
    }

    fn remove(&self, address: &str) -> io::Result<()> {
        self.held()?.held.remove(address);
        Ok(())
    }

    fn quarantine(&self, address: &str, note: &Quarantine) -> io::Result<()> {
        let mut inbox = self.held()?;
        if let Some(bytes) = inbox.held.remove(address) {
            inbox
                .quarantined
                .insert(address.to_owned(), (bytes, note.clone()));
        }
        Ok(())
    }

    fn quarantined(&self) -> io::Result<Vec<(String, Quarantine)>> {
        Ok(self
            .held()?
            .quarantined
            .iter()
            .map(|(address, (_, note))| (address.clone(), note.clone()))
            .collect())
    }

    fn load_quarantined(&self, address: &str) -> io::Result<Option<Contents>> {
        Ok(self
            .held()?
            .quarantined
            .get(address)
            .map(|(bytes, _)| bytes.clone()))
    }

    fn discard(&self, address: &str) -> io::Result<Option<Quarantine>> {
        Ok(self
            .held()?
            .quarantined
            .remove(address)
            .map(|(_, note)| note))
    }
}

/// Take a hand-off: verify it ([`verify_hand_off`]), persist it durably in `inbox`, and only
/// then acknowledge it.
///
/// # Errors
///
/// Whatever [`verify_hand_off`] refused, or [`DelegationError::Inbox`] when it could not be
/// persisted — in which case there is no acknowledgement and the origin keeps the upload.
pub fn accept_hand_off(
    contents: &Contents,
    trust: &PinnedTrust,
    versions: &dyn DirectoryVersions,
    delegate_device: Uuid,
    inbox: &dyn DelegateInbox,
) -> Result<(VerifiedHandOff, HandOffAck), DelegationError> {
    let verified = verify_hand_off(contents, trust, versions, delegate_device)?;
    persist_and_acknowledge(verified, contents, delegate_device, inbox)
}

/// [`accept_hand_off`] for a hand-off pulled over a peering channel from `peer`, the device the
/// channel's handshake verified: the hand-off must also have been sealed by that peer, so a
/// peer can hand over only its own uploads.
///
/// # Errors
///
/// Whatever [`accept_hand_off`] refuses, or [`DelegationError::WrongOrigin`] — checked before
/// anything is persisted.
pub fn accept_hand_off_from(
    contents: &Contents,
    peer: Uuid,
    trust: &PinnedTrust,
    versions: &dyn DirectoryVersions,
    delegate_device: Uuid,
    inbox: &dyn DelegateInbox,
) -> Result<(VerifiedHandOff, HandOffAck), DelegationError> {
    let verified = verify_hand_off(contents, trust, versions, delegate_device)?;
    let origin = verified.hand_off.header.origin_device;
    if origin != peer {
        tracing::warn!(%origin, %peer, "delegation: a peer served a hand-off it did not seal");
        return Err(DelegationError::WrongOrigin { origin, peer });
    }
    persist_and_acknowledge(verified, contents, delegate_device, inbox)
}

fn persist_and_acknowledge(
    verified: VerifiedHandOff,
    contents: &Contents,
    delegate_device: Uuid,
    inbox: &dyn DelegateInbox,
) -> Result<(VerifiedHandOff, HandOffAck), DelegationError> {
    inbox
        .persist(&verified.address, contents)
        .map_err(|error| DelegationError::Inbox(format!("persist the hand-off: {error}")))?;
    let ack = HandOffAck {
        asset_id: verified.asset_id(),
        hand_off: verified.address.clone(),
        delegate_device,
    };
    tracing::info!(asset_id = %ack.asset_id, hand_off = %ack.hand_off, "delegation: persisted and acknowledged");
    Ok((verified, ack))
}

// ─── Over the peering channel ─────────────────────────────────────────────────

/// **The origin's side** of a hand-off over a verified peering channel: offer each sealed
/// hand-off to the channel's peer, serve its ranged pulls, and take its acknowledgements,
/// authorizing every request against `trust` ([`serve`]).
///
/// Every hand-off must be sealed for the peer the handshake verified. An acknowledgement must
/// name that peer and one of these hand-offs, and the asset it was sealed for, before `on_ack`
/// (which records it in the origin ledger) sees it.
///
/// # Errors
///
/// [`DelegationError::WrongDelegate`] for a hand-off sealed for another device (nothing is sent),
/// or the [`PeeringError`] that ended the session.
#[instrument(skip_all, fields(peer = %channel.peer().device_id, hand_offs = sealed.len()))]
pub async fn offer_hand_offs<T, F>(
    channel: &mut PeerChannel,
    sealed: &[SealedHandOff],
    trust: &T,
    versions: &dyn DirectoryVersions,
    mut on_ack: F,
) -> Result<ServeReport, DelegationError>
where
    T: TrustSource,
    F: FnMut(&HandOffAck) -> Result<(), DelegationError> + Send,
{
    let peer = channel.peer().device_id;
    let mut offering = Offering::new();
    let mut assets = BTreeMap::new();
    for hand_off in sealed {
        if hand_off.delegate != peer {
            return Err(DelegationError::WrongDelegate {
                addressed: hand_off.delegate,
            });
        }
        let address = offering.offer(hand_off.contents.clone())?;
        assets.insert(address, hand_off.asset_id);
    }
    let report = serve(channel, &offering, trust, versions, |ack| {
        if assets.get(&ack.hand_off) != Some(&ack.asset_id) {
            return Err(DelegationError::AckMismatch);
        }
        on_ack(ack)
    })
    .await?;
    Ok(report)
}

/// What became of one hand-off a peer offered.
#[derive(Debug)]
pub struct TakenHandOff {
    /// The hand-off's content address, as offered.
    pub address: String,
    /// The acknowledgement, when the hand-off verified and was persisted durably: the delegate
    /// holds it and uploads it, whether or not the origin took the acknowledgement.
    pub ack: Option<HandOffAck>,
    /// Why it was not taken (`ack` is `None`), or why its acknowledgement did not reach the
    /// origin (`ack` is `Some`).
    pub error: Option<DelegationError>,
}

/// What one session of [`take_hand_offs`] did.
#[derive(Debug, Default)]
pub struct TakenHandOffs {
    /// Each offered hand-off this session reached, in listing order.
    pub taken: Vec<TakenHandOff>,
    /// Whether the channel failed before every offered hand-off was reached: the partial pulls
    /// are kept, and a later session with the same origin resumes them.
    pub severed: bool,
}

/// **The delegate's side** of a hand-off over a verified peering channel: pull each hand-off the
/// peer offers, verify it ([`accept_hand_off_from`], so it must be the verified peer's own),
/// persist it durably, and only then acknowledge it over the same channel.
///
/// Each pull lands in a file of the directory `incoming`, which exists, and leaves it once the
/// hand-off is persisted or refused. A pull severed with its channel leaves what it received there,
/// and the next session with the same `incoming` resumes after it and re-fetches none of it. A
/// hand-off the inbox already holds (taken in an earlier session whose
/// acknowledgement was lost) is re-verified from the inbox and acknowledged again, not pulled.
///
/// The session ends with [`PeerClient::finish`] unless the channel broke or the peer refused a
/// request, which ends it on the peer's side.
#[allow(clippy::too_many_arguments)]
#[instrument(skip_all, fields(peer = %client.peer().device_id, offered = client.listing().len()))]
pub async fn take_hand_offs(
    client: &PeerClient,
    trust: &PinnedTrust,
    versions: &dyn DirectoryVersions,
    delegate_device: Uuid,
    inbox: &dyn DelegateInbox,
    incoming: &Path,
) -> TakenHandOffs {
    let peer = client.peer().device_id;
    let mut outcome = TakenHandOffs::default();
    let mut ended = false;
    for offered in client.listing() {
        let address = offered.address.clone();
        let held = match inbox.load(&address) {
            Ok(held) => held,
            Err(error) => {
                outcome.taken.push(TakenHandOff {
                    address,
                    ack: None,
                    error: Some(DelegationError::Inbox(format!("read the inbox: {error}"))),
                });
                continue;
            }
        };
        let pulled = incoming.join(&address);
        let contents = if let Some(held) = held {
            held
        } else {
            let opened = match pull_over_channel_to(client, &address, offered.len, &pulled).await {
                Ok(()) => Contents::open(&pulled)
                    .map_err(|error| PeeringError::Io(format!("open what was pulled: {error}"))),
                Err(error) => Err(error),
            };
            match opened {
                Ok(contents) => contents,
                Err(error) => {
                    let refused = matches!(error, PeeringError::PeerRefused { .. });
                    outcome.taken.push(TakenHandOff {
                        address,
                        ack: None,
                        error: Some(error.into()),
                    });
                    if client.is_broken() {
                        outcome.severed = true;
                        ended = true;
                        break;
                    }
                    if refused {
                        ended = true;
                        break;
                    }
                    continue;
                }
            }
        };
        let accepted =
            accept_hand_off_from(&contents, peer, trust, versions, delegate_device, inbox);
        drop(contents);
        // The inbox has its own copy, or has taken this one, or the hand-off was refused.
        if let Err(error) = std::fs::remove_file(&pulled)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%address, %error, "delegation: what was pulled could not be deleted");
        }
        let ack = match accepted {
            Ok((_, ack)) => ack,
            Err(error) => {
                tracing::warn!(%address, %error, "delegation: an offered hand-off was refused");
                outcome.taken.push(TakenHandOff {
                    address,
                    ack: None,
                    error: Some(error),
                });
                continue;
            }
        };
        // A refused acknowledgement is the origin's verdict on that one hand-off, and the
        // session goes on; a broken channel ends it.
        let delivered = client.acknowledge(&ack).await;
        outcome.taken.push(TakenHandOff {
            address,
            ack: Some(ack),
            error: delivered.err().map(DelegationError::from),
        });
        if client.is_broken() {
            outcome.severed = true;
            ended = true;
            break;
        }
    }
    if !ended && let Err(error) = client.finish().await {
        tracing::debug!(%error, "delegation: could not end the session cleanly");
    }
    tracing::info!(
        taken = outcome.taken.iter().filter(|t| t.ack.is_some()).count(),
        offered = client.listing().len(),
        severed = outcome.severed,
        "delegation: hand-off session over"
    );
    outcome
}

/// What [`upload_hand_off`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DelegatedUpload {
    /// The members whose sessions this run drove, with how each resolved: `true` when the
    /// server already held the bytes (a merge), `false` when they were transferred.
    pub pushed: Vec<(String, bool)>,
    /// The members the delegate's own policy deferred to a later window.
    pub deferred: Vec<String>,
}

/// Upload a verified hand-off under the delegate's own session, in the order the delegate's own
/// `scheduler` permits — its battery and metering policy, not the origin's. Each member's
/// request is sent exactly as the origin built it.
///
/// # Errors
///
/// [`DelegationError::Upload`] for a member the server refused or a transfer that failed.
#[instrument(skip_all, fields(asset_id = %hand_off.asset_id(), hand_off = %hand_off.address))]
pub async fn upload_hand_off(
    client: &UploadClient,
    scheduler: &StagedScheduler,
    hand_off: &VerifiedHandOff,
) -> Result<DelegatedUpload, DelegationError> {
    let staged = StagedAsset::new(
        hand_off.asset_id().to_string(),
        hand_off
            .members()
            .map(|(request, _)| {
                TierBlob::new(tier_of(request.blob_role), &request.hash, request.size)
            })
            .collect(),
    );
    let planned = scheduler.plan_sessions(&staged);
    let mut report = DelegatedUpload {
        deferred: staged
            .blobs
            .iter()
            .filter(|blob| !planned.iter().any(|p| p.hash == blob.hash))
            .map(|blob| blob.hash.clone())
            .collect(),
        ..DelegatedUpload::default()
    };
    for tier_blob in planned {
        let Some((request, contents)) = hand_off
            .members()
            .find(|(request, _)| request.hash == tier_blob.hash)
        else {
            continue;
        };
        tracing::info!(role = ?request.blob_role, hash = %request.hash, "delegation: uploading a member");
        let merged = match client.upload(request, contents).await? {
            UploadOutcome::Completed { .. } => false,
            UploadOutcome::AlreadyStored { .. } => true,
        };
        report.pushed.push((request.hash.clone(), merged));
    }
    tracing::info!(
        pushed = report.pushed.len(),
        deferred = report.deferred.len(),
        "delegation: upload run done"
    );
    Ok(report)
}

/// What [`settle`] did with the delegate's copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settled {
    /// Custody of every member is confirmed: the copy is deleted.
    Removed,
    /// Not yet: the copy is kept and the upload is retried later.
    Kept(RetainReason),
}

/// Delete the delegate's copy of `hand_off` once the server holds every member it can receipt,
/// by custody facts the delegate fetched with its own session through `coordinator`. Deferred
/// members (`deferred` non-empty) keep the copy.
///
/// # Errors
///
/// [`DelegationError::Inbox`] when the copy could not be deleted.
pub async fn settle<C: ReleaseClock + 'static>(
    coordinator: &ReleaseCoordinator<C>,
    hand_off: &VerifiedHandOff,
    deferred: &[String],
    inbox: &dyn DelegateInbox,
) -> Result<Settled, DelegationError> {
    if !deferred.is_empty() {
        return Ok(Settled::Kept(RetainReason::NotDurable));
    }
    let held = hand_off.held_release();
    let hashes = held.blob_hashes();
    let verifier = coordinator
        .resolve_custody(std::slice::from_ref(&held))
        .await;
    // The delegate cannot run `verify_asset` (it holds no album key); what it verified is the
    // manifest's device signature and every member's hash, which `verify_hand_off` required.
    match ReleaseGate::new(&verifier).may_release(hand_off.asset_id(), &hashes, true) {
        ReleaseDecision::Release => {
            inbox
                .remove(&hand_off.address)
                .map_err(|error| DelegationError::Inbox(format!("delete the copy: {error}")))?;
            tracing::info!(asset_id = %hand_off.asset_id(), "delegation: custody confirmed; delegate copy deleted");
            Ok(Settled::Removed)
        }
        ReleaseDecision::Retain(reason) => {
            tracing::info!(asset_id = %hand_off.asset_id(), ?reason, "delegation: copy kept until custody");
            Ok(Settled::Kept(reason))
        }
    }
}

/// What [`dispose_failure`] did with a held hand-off a run could not deliver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldFailure {
    /// The failure is transient: the copy stays for the next run.
    Kept,
    /// The failure is permanent ([`DelegationError::is_permanent`]): the copy is quarantined,
    /// its bytes kept, and no later run retries it.
    Quarantined,
}

/// Decide the fate of the hand-off of `asset_id` held under `address` after `error`: a
/// permanent refusal quarantines the delegate's copy under a [`Quarantine`] note naming `kind`,
/// so it neither fails every later run nor is lost; a transient one keeps it held.
///
/// The copy is never deleted here. A revoked origin is often a lost device whose original is
/// gone, and a refused bundle may be the account's only copy of the asset; only the user deletes
/// a quarantined copy ([`DelegateInbox::discard`]).
///
/// # Errors
///
/// [`DelegationError::Inbox`] when a permanently refused copy could not be quarantined; it then
/// stays held and is tried again.
#[instrument(skip_all, fields(hand_off = %address, %asset_id, permanent = error.is_permanent()))]
pub fn dispose_failure(
    inbox: &dyn DelegateInbox,
    address: &str,
    asset_id: Uuid,
    kind: &str,
    error: &DelegationError,
) -> Result<HeldFailure, DelegationError> {
    if !error.is_permanent() {
        tracing::info!(%error, "delegation: transient failure; the copy is kept");
        return Ok(HeldFailure::Kept);
    }
    inbox
        .quarantine(address, &Quarantine::new(asset_id, kind, error))
        .map_err(|io| DelegationError::Inbox(format!("quarantine the copy: {io}")))?;
    tracing::warn!(%error, kind, "delegation: permanently refused; the copy is quarantined");
    Ok(HeldFailure::Quarantined)
}

#[cfg(test)]
mod tests;

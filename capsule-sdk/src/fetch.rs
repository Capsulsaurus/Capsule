//! Tiered, on-demand **blob fetch** (SSoT: [Download & Sync]).
//!
//! Where [`crate::sync`] discovers *what* changed, this module fetches *the
//! smallest representation that satisfies the user's current intent, and nothing
//! more*. It owns four things the transfer download doc specifies:
//!
//! - **Tiered fetch + cross-asset dedup.** [`plan_eager_fetches`] returns only the
//!   content addresses the configured [`FetchScope`] wants that are not already in
//!   the local cache (blobs are content-addressed, so a representation shared
//!   between assets — an identical thumbnail — is fetched at most once).
//! - **The degrade ladder.** When an above-tier representation cannot be fetched,
//!   the client distinguishes *permanent* (`410 Gone` / purged) from *authorization
//!   change* (`403`) from *transient*, and degrades gracefully to the best
//!   representation already in hand ([`best_available`]) — down to the always-present
//!   LQIP — never removing the asset's metadata or index entry
//!   ([`open_representation`]).
//! - **The render ladder.** [`render_step`] extends that ladder with what the device holds,
//!   a RAW original's embedded preview included, and answers what a surface shows now and what
//!   to fetch or generate next; it is the one ladder the apps reach over the FFI.
//! - **Resumable ranged fetch.** [`fetch_blob`] fetches a blob with HTTP `Range`
//!   windows; an interrupted transfer resumes from the last persisted byte instead
//!   of restarting, and re-fetches zero bytes it already holds. [`fetch_blob_into`]
//!   streams the same loop into a writer in bounded windows, so an original of any size
//!   is fetched — and, through a `StreamDecryptor` sink, restored — in bounded memory.
//!   [`RangedFetcher::fetch_to_file`] lands a blob in a file: it writes a fsynced partial
//!   beside the destination, resumes from that partial's length across a process restart,
//!   and renames it into place only once the content address verifies.
//! - **Self-verification.** The client recomputes the ciphertext content hash
//!   against the requested content address; any mismatch discards the blob.
//! - **Opening a derivative.** Derivative bytes are ciphertext on the server
//!   ([Encryption]). [`open_representation`] decrypts a fetched thumbnail or preview with
//!   the material its signed `DerivativeManifest` records — the epoch, the source asset
//!   id and the nonce prefix — after running the closed still-format check a receiver
//!   owes a manifest it did not author. A blob that does not open is
//!   discarded and the open degrades so the caller regenerates from the original. A
//!   tier whose manifest carries the `format = "original"` sentinel is satisfied by the
//!   original and is never fetched.
//! - **Chunk hashes.** [`RangedFetcher::fetch_chunk_hashes`] fetches the hashes of a file's
//!   ciphertext chunks and proves them against the root its manifest signs, so a photo that is
//!   only shown can be opened chunk by chunk as it arrives.
//! - **Admitting derivative manifests.** [`verify_derivative_manifests`] decodes the exact
//!   bytes a feed entry carries and runs each through core's `verify_derivative` chokepoint,
//!   walking each `(asset, role)` chain from its start. Only what it accepts goes into
//!   [`AssetBlobs::derivative_manifests`]; what fails is quarantined and returned, never
//!   dropped.
//!
//! The [`BlobSource`] seam abstracts the wire so the resume loop and degrade ladder
//! are driven by deterministic mocks; [`HttpBlobSource`] is the production
//! `reqwest`-over-`Range` implementation against the media server's `GET /blob/{hash}`.
//!
//! [Download & Sync]: https://docs/design/transfer/download/
//! [Encryption]: https://docs/design/cryptography/encryption/

use std::collections::{BTreeMap, BTreeSet};

use capsule_core::cbor;
use capsule_core::crypto::authority::AlbumAuthority;
use capsule_core::crypto::encryption::{
    AddressCheck, ChunkHashes, MAX_BLOB_LEN, StreamDecryptor, StreamError, StreamId, Unreadable,
};
use capsule_core::crypto::hash::{Hash32, Sha256Hasher, hash_bytes};
use capsule_core::crypto::keys::{Amk, AmkVersion, DeviceDirectory};
use capsule_core::crypto::provenance::{DerivativeManifest, DerivativeRole};
use capsule_core::crypto::verify_asset::{RejectReason, VerifyOutcome};
use capsule_core::crypto::verify_derivative::verify_derivative;
use capsule_core::derivative_format::{
    is_original_marker, original_satisfies, verify_derivative_format,
};
use capsule_core::doctor::Code;
use capsule_i18n::error_codes;
use tracing::instrument;

use crate::events::{TransferEvent, TransferEvents, millis};
use crate::net::{
    ConnectionClass, MonotonicClock, RetryClass, RetryDecision, RetryEngine, Sleeper, StallConfig,
    StallDetector, SystemClock, TokioSleeper, TransferSignal,
};
use crate::rest;

mod ladder;
mod resumable;

pub use ladder::{
    LocalHoldings, NextStep, PixelSize, RenderRequest, RenderStep, Rendition, RungSource,
    render_step, thumbnail_long_edge,
};
pub use resumable::{PARTIAL_SUFFIX, fetch_blob_to_file, partial_path};

// ─── Representation ladder ───────────────────────────────────────────────────

/// The ladder of an asset's representations, cheapest first. `Ord` is the ladder
/// order, so [`best_available`] can degrade with a plain `max`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Representation {
    /// Embedded in the metadata blob; available the instant metadata syncs, at
    /// zero extra request. Always present.
    Lqip,
    /// Fetched when the asset scrolls into (or near) a grid.
    Thumbnail,
    /// A screen-resolution derivative, fetched when the asset is opened.
    Preview,
    /// Full fidelity, fetched only on explicit demand.
    Original,
}

/// The per-library synchronization-scope setting: the eager fetch ceiling. LQIP is
/// always present (embedded); Preview is *always* on-demand (fetched on open), so
/// it never appears in the eager set even at the highest scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchScope {
    /// Fetch nothing beyond the synced metadata (LQIP is embedded).
    MetadataOnly,
    /// Eagerly fetch thumbnails.
    MetadataThumbnails,
    /// Eagerly fetch thumbnails and originals.
    MetadataThumbnailsOriginal,
}

impl FetchScope {
    /// The representations fetched eagerly (on sync) under this scope.
    #[must_use]
    pub fn eager_representations(self) -> &'static [Representation] {
        match self {
            Self::MetadataOnly => &[],
            Self::MetadataThumbnails => &[Representation::Thumbnail],
            Self::MetadataThumbnailsOriginal => {
                &[Representation::Thumbnail, Representation::Original]
            }
        }
    }
}

/// A single representation's content address and ciphertext size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepBlob {
    /// Ciphertext content address (lowercase hex).
    pub hash: String,
    /// Ciphertext size in bytes.
    pub size: u64,
}

/// An asset's fetchable representations, resolved from a sync feed entry's blob
/// manifest, plus the signed derivative manifests that open them. LQIP is not here —
/// it rides the metadata blob.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssetBlobs {
    /// The thumbnail derivative, when present.
    pub thumbnail: Option<RepBlob>,
    /// The preview derivative, when present.
    pub preview: Option<RepBlob>,
    /// The original, when present (absent while `awaiting-original`).
    pub original: Option<RepBlob>,
    /// The `DerivativeManifest`s of each derivative role this asset carries, already verified:
    /// [`verify_derivative_manifests`]'s [`VerifiedDerivatives::accepted`], which ran each
    /// through core's `verify_derivative` chokepoint. The open path checks nothing a signature
    /// covers.
    ///
    /// A derivative's ciphertext is opened with `AMK(amk_version).derive_file_key(
    /// source_asset_id, nonce_prefix)`, and those three values live here and nowhere else: the
    /// blob manifest carries only content addresses. A thumbnail or preview with no manifest
    /// describing its blob is not opened ([`DegradeReason::NoManifest`]).
    ///
    /// A receiver gets them from the sync feed, as the exact signed bytes in
    /// [`FeedEntry::derivative_manifests`](crate::sync::FeedEntry::derivative_manifests); they
    /// are decoded and verified before they are put here.
    pub derivative_manifests: Vec<DerivativeManifest>,
    /// The original's width and height, from the signed sidecar's `dimensions`. They are how a
    /// reader knows that a small original is its own thumbnail and that none is missing.
    pub dimensions: Option<(u32, u32)>,
    /// The original's media type, from the signed sidecar's `content_type`. An original in a format
    /// that not every client shows stands for no tier, and neither does one whose type is not given.
    pub content_type: Option<String>,
}

impl AssetBlobs {
    /// The manifest that describes `role`'s tier: the one committing to the blob the feed
    /// names, else whichever manifest of that role comes first (which the caller's
    /// [`open_representation`] then rejects as not describing the blob).
    fn manifest_for(
        &self,
        role: DerivativeRole,
        blob: Option<&RepBlob>,
    ) -> Option<&DerivativeManifest> {
        let of_role = || {
            self.derivative_manifests
                .iter()
                .filter(move |manifest| manifest.core.role == role)
        };
        blob.and_then(|blob| {
            of_role().find(|manifest| manifest.core.ciphertext_hash.to_hex() == blob.hash)
        })
        .or_else(|| of_role().next())
    }

    /// The blob backing a representation (`None` for [`Representation::Lqip`], which
    /// is embedded, and for any representation this asset does not carry).
    #[must_use]
    pub fn blob_for(&self, representation: Representation) -> Option<&RepBlob> {
        match representation {
            Representation::Lqip => None,
            Representation::Thumbnail => self.thumbnail.as_ref(),
            Representation::Preview => self.preview.as_ref(),
            Representation::Original => self.original.as_ref(),
        }
    }
}

// ─── Admitting derivative manifests ──────────────────────────────────────────

/// Why a received derivative manifest was quarantined rather than admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DerivativeQuarantine {
    /// The bytes are not a `DerivativeManifest` in CBOR.
    Undecodable,
    /// Core's `verify_derivative` refused it. [`RejectReason::ForgedChain`] also covers a
    /// manifest no chain from its role's start reaches, and every manifest at a fork — two
    /// that name the same predecessor, which a receiver cannot choose between.
    Rejected(RejectReason),
    /// It is the `original` marker, which its writer keeps to itself. It verifies, so the role's
    /// chain goes on behind it, and nothing acts on it: the sidecar's `dimensions` and
    /// `content_type` say whether the original is the tier.
    LocalMarker,
}

/// One quarantined derivative manifest: surfaced with its reason, never silently dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuarantinedDerivative {
    /// The manifest blob's content address (lowercase hex of the digest of its exact bytes) —
    /// the same address [`crate::staged::held_from_feed`] names it by.
    pub address: String,
    /// Why it was quarantined.
    pub reason: DerivativeQuarantine,
}

/// The outcome of [`verify_derivative_manifests`] over one feed entry's manifests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifiedDerivatives {
    /// Accepted manifests, in chain order per role — what [`AssetBlobs::derivative_manifests`]
    /// takes.
    pub accepted: Vec<DerivativeManifest>,
    /// Manifests that verify but whose epoch AMK has not arrived locally: hold and retry once
    /// the key lands, never quarantine. They still advance their role's chain, so a later
    /// manifest of the same role is placed behind them.
    pub pending: Vec<DerivativeManifest>,
    /// Manifests that failed, each with its reason.
    pub quarantined: Vec<QuarantinedDerivative>,
}

/// The roles walked, in a fixed order so the output is deterministic.
const DERIVATIVE_ROLES: [DerivativeRole; 3] = [
    DerivativeRole::Thumbnail,
    DerivativeRole::Preview,
    DerivativeRole::Embedding,
];

/// Decode and verify a feed entry's derivative manifests
/// ([`FeedEntry::derivative_manifests`](crate::sync::FeedEntry::derivative_manifests)) for the
/// asset `asset_id`, so that only verified ones reach [`AssetBlobs::derivative_manifests`].
///
/// The feed serves **every** manifest the asset has accumulated, in content-address order —
/// not in chain order, and not only the heads — so each role's chain is rebuilt from its start
/// here rather than resumed from a stored head: beginning with the manifest whose
/// `prior_provenance_hash` is `None`, each next link is the one manifest naming the previous
/// one's [`link_hash`](DerivativeManifest::link_hash), and each link is checked by core's
/// `verify_derivative` against exactly that head.
///
/// The walk of a role stops at the first link that is refused, and at a fork. What it never
/// reached is quarantined with the reason `verify_derivative` gives it against the head the walk
/// stopped at. So a poisoned `derivative-replace` — one that does not chain to the role's head —
/// is quarantined and the head it tried to displace stays accepted: the existing derivative is
/// preserved.
///
/// `directory` is the published directory of the account whose devices generate this asset's
/// derivatives (as for `verify_asset`, the caller resolves whose it is); `authority` is the
/// album's MLS-attested authority.
#[instrument(
    level = "debug",
    skip(encoded, directory, authority),
    fields(%asset_id, manifests = encoded.len())
)]
pub fn verify_derivative_manifests(
    encoded: &[Vec<u8>],
    asset_id: uuid::Uuid,
    directory: &DeviceDirectory,
    authority: &dyn AlbumAuthority,
) -> VerifiedDerivatives {
    let mut out = VerifiedDerivatives::default();
    let mut decoded: Vec<(String, DerivativeManifest)> = Vec::with_capacity(encoded.len());
    for bytes in encoded {
        let address = hash_hex(bytes);
        match cbor::from_slice::<DerivativeManifest>(bytes) {
            Ok(manifest) => decoded.push((address, manifest)),
            Err(error) => {
                tracing::warn!(%address, %error, "derivative manifest is undecodable; quarantined");
                out.quarantined.push(QuarantinedDerivative {
                    address,
                    reason: DerivativeQuarantine::Undecodable,
                });
            }
        }
    }
    for role in DERIVATIVE_ROLES {
        let remaining: Vec<(String, DerivativeManifest)> = decoded
            .iter()
            .filter(|(_, manifest)| manifest.core.role == role)
            .cloned()
            .collect();
        walk_role_chain(remaining, asset_id, directory, authority, &mut out);
    }
    tracing::debug!(
        accepted = out.accepted.len(),
        pending = out.pending.len(),
        quarantined = out.quarantined.len(),
        "derivative manifests verified"
    );
    out
}

/// Walk one role's chain from its start, sorting each manifest into `out`.
fn walk_role_chain(
    mut remaining: Vec<(String, DerivativeManifest)>,
    asset_id: uuid::Uuid,
    directory: &DeviceDirectory,
    authority: &dyn AlbumAuthority,
    out: &mut VerifiedDerivatives,
) {
    let quarantine = |out: &mut VerifiedDerivatives, address: String, reason: RejectReason| {
        tracing::warn!(%address, ?reason, "derivative manifest rejected; quarantined");
        out.quarantined.push(QuarantinedDerivative {
            address,
            reason: DerivativeQuarantine::Rejected(reason),
        });
    };
    let mut head: Option<Hash32> = None;
    loop {
        let (mut next, rest): (Vec<_>, Vec<_>) = remaining
            .into_iter()
            .partition(|(_, manifest)| manifest.core.prior_provenance_hash == head);
        remaining = rest;
        let (address, manifest) = match (next.pop(), next.is_empty()) {
            (Some(link), true) => link,
            // No successor (the chain ends), or a fork: links naming one predecessor are all
            // refused, since nothing a receiver holds can say which is the real one.
            (popped, _) => {
                for (address, _) in popped.into_iter().chain(next) {
                    quarantine(out, address, RejectReason::ForgedChain);
                }
                break;
            }
        };
        match verify_derivative(&manifest, asset_id, directory, authority, head) {
            VerifyOutcome::Accept | VerifyOutcome::Pending(_) if is_original_marker(&manifest) => {
                tracing::info!(%address, "a derivative manifest is a local marker; quarantined");
                head = Some(manifest.link_hash());
                out.quarantined.push(QuarantinedDerivative {
                    address,
                    reason: DerivativeQuarantine::LocalMarker,
                });
            }
            VerifyOutcome::Accept => {
                head = Some(manifest.link_hash());
                out.accepted.push(manifest);
            }
            VerifyOutcome::Pending(_) => {
                head = Some(manifest.link_hash());
                out.pending.push(manifest);
            }
            VerifyOutcome::TerminalReject(reason) => {
                quarantine(out, address, reason);
                break;
            }
        }
    }
    // Whatever the walk never reached: report why, against the head it stopped at.
    for (address, manifest) in remaining {
        let reason = match verify_derivative(&manifest, asset_id, directory, authority, head) {
            VerifyOutcome::TerminalReject(reason) => reason,
            VerifyOutcome::Accept | VerifyOutcome::Pending(_) => RejectReason::ForgedChain,
        };
        quarantine(out, address, reason);
    }
}

/// The album keys a reader holds, by epoch — what opens a derivative.
///
/// A seam rather than a concrete key store, so the SDK never owns AMKs: the caller's
/// workspace answers from its album store, and tests answer from a map.
pub trait AmkSource {
    /// The AMK for `version`, or `None` when this reader does not hold that epoch.
    fn amk(&self, version: AmkVersion) -> Option<Amk>;
}

impl AmkSource for BTreeMap<AmkVersion, Amk> {
    fn amk(&self, version: AmkVersion) -> Option<Amk> {
        self.get(&version).cloned()
    }
}

/// A read-only view of the local content-addressed blob cache, for dedup.
pub trait BlobCache {
    /// Whether a blob with this content address is already cached.
    fn contains(&self, hash: &str) -> bool;
}

/// A cache that holds nothing — every planned representation is fetched.
#[derive(Debug, Clone, Copy, Default)]
pub struct EmptyCache;

impl BlobCache for EmptyCache {
    fn contains(&self, _hash: &str) -> bool {
        false
    }
}

/// Plan the eager fetches for one asset under `scope`: the content addresses the
/// scope wants that are not already cached, de-duplicated within the plan. A blob
/// already in `cache` (looked up by content address) is skipped — the cross-asset
/// dedup guarantee.
#[must_use]
pub fn plan_eager_fetches(
    scope: FetchScope,
    asset: &AssetBlobs,
    cache: &impl BlobCache,
) -> Vec<String> {
    let mut planned: Vec<String> = Vec::new();
    for &representation in scope.eager_representations() {
        if let Some(blob) = asset.blob_for(representation)
            && !cache.contains(&blob.hash)
            && !planned.contains(&blob.hash)
        {
            planned.push(blob.hash.clone());
        }
    }
    planned
}

/// The best locally-held representation no higher than `desired` — the degrade
/// target. LQIP is always present, so this is `Some` whenever `held` contains it.
#[must_use]
pub fn best_available(
    desired: Representation,
    held: &BTreeSet<Representation>,
) -> Option<Representation> {
    held.iter()
        .copied()
        .filter(|representation| *representation <= desired)
        .max()
}

// ─── Blob source seam ────────────────────────────────────────────────────────

/// The outcome of one ranged request to a [`BlobSource`].
#[derive(Debug, Clone)]
pub enum RangeOutcome {
    /// The remaining bytes from the requested `start` through end-of-blob arrived.
    Complete {
        /// The bytes from `start` to the end of the blob.
        bytes: Vec<u8>,
    },
    /// A prefix of the remaining bytes arrived, then the stream dropped
    /// (transient) — resume from the new offset.
    Partial {
        /// The bytes received before the drop.
        bytes: Vec<u8>,
    },
    /// The server answered a status with no usable body (`403`/`410`/`5xx`/pending).
    Status {
        /// The HTTP status (`0` for a transport error with no response).
        status: u16,
        /// The stable `error.*` code from the body, when present.
        code: Option<String>,
    },
    /// The session could not authorize the request: its refresh was refused or it holds no
    /// tokens. Retrying cannot help; the user has to sign in again.
    Unauthenticated {
        /// The stable `error.*` code, when the refusal carried one.
        code: Option<String>,
        /// English detail (developer/log message).
        message: String,
    },
}

/// How one ranged request that streams into a sink ended ([`BlobSource::stream_range`]). The
/// bytes it delivered are the ones the sink was given.
#[derive(Debug)]
pub enum StreamedRange {
    /// The body ended as the source meant it to.
    Ended,
    /// The connection dropped before the body ended. The caller asks again from where the sink
    /// stopped.
    Cut,
    /// As [`RangeOutcome::Status`]: no byte reached the sink.
    Status {
        /// The HTTP status (`0` for a transport error with no response).
        status: u16,
        /// The stable `error.*` code, when present.
        code: Option<String>,
    },
    /// As [`RangeOutcome::Unauthenticated`].
    Unauthenticated {
        /// The stable `error.*` code, when the refusal carried one.
        code: Option<String>,
        /// English detail (developer/log message).
        message: String,
    },
    /// The sink refused bytes; the rest of the body was not read.
    Sink(std::io::Error),
}

/// Where [`BlobSource::stream_range`] puts the bytes of one response, piece by piece.
pub type RangeSink<'a> = dyn FnMut(&[u8]) -> std::io::Result<()> + Send + 'a;

/// The ranged blob transport. Abstracted so the resume loop and degrade ladder are
/// exercised by deterministic mocks; [`HttpBlobSource`] is the production impl.
pub trait BlobSource: Sync {
    /// Fetch the blob `hash` from byte offset `start` (an HTTP `Range` request).
    ///
    /// `max_len` caps how many bytes this one request asks for: `Some(w)` requests
    /// the bounded window `bytes={start}-{start+w-1}` (the adverse-network posture's
    /// bounded transfer windows), and `None` requests the open-ended remainder
    /// `bytes={start}-`. A source may return fewer bytes than requested — the loop
    /// resumes from wherever it actually reached.
    fn get_range(
        &self,
        hash: &str,
        start: u64,
        max_len: Option<u64>,
    ) -> impl std::future::Future<Output = RangeOutcome> + Send;

    /// [`get_range`](Self::get_range) without holding the window: each piece of the body goes to
    /// `sink` as it arrives, so a connection that drops mid-window keeps what had landed.
    ///
    /// The default hands over what `get_range` read, for a source whose windows are already in
    /// memory. A source that reads from a connection overrides it.
    fn stream_range(
        &self,
        hash: &str,
        start: u64,
        max_len: Option<u64>,
        sink: &mut RangeSink<'_>,
    ) -> impl std::future::Future<Output = StreamedRange> + Send {
        async move {
            match self.get_range(hash, start, max_len).await {
                RangeOutcome::Complete { bytes } => match sink(&bytes) {
                    Ok(()) => StreamedRange::Ended,
                    Err(error) => StreamedRange::Sink(error),
                },
                RangeOutcome::Partial { bytes } => match sink(&bytes) {
                    Ok(()) => StreamedRange::Cut,
                    Err(error) => StreamedRange::Sink(error),
                },
                RangeOutcome::Status { status, code } => StreamedRange::Status { status, code },
                RangeOutcome::Unauthenticated { code, message } => {
                    StreamedRange::Unauthenticated { code, message }
                }
            }
        }
    }

    /// [`stream_range`](Self::stream_range) over the list of chunk hashes the server derives from
    /// the file at `hash`, which is served beside the blob and is not one itself.
    ///
    /// The default has no such list. The file can still be fetched whole.
    fn stream_chunk_hashes(
        &self,
        hash: &str,
        _start: u64,
        _max_len: Option<u64>,
        _sink: &mut RangeSink<'_>,
    ) -> impl std::future::Future<Output = StreamedRange> + Send {
        tracing::debug!(hash, "this source serves no chunk hashes");
        std::future::ready(StreamedRange::Status {
            status: 404,
            code: None,
        })
    }
}

/// The chunk-hash lists of a source, as the blobs the fetch loop reads.
struct ChunkHashLists<'a, B>(&'a B);

impl<B: BlobSource> BlobSource for ChunkHashLists<'_, B> {
    async fn get_range(&self, hash: &str, start: u64, max_len: Option<u64>) -> RangeOutcome {
        collect_range(self, hash, start, max_len).await
    }

    async fn stream_range(
        &self,
        hash: &str,
        start: u64,
        max_len: Option<u64>,
        sink: &mut RangeSink<'_>,
    ) -> StreamedRange {
        self.0.stream_chunk_hashes(hash, start, max_len, sink).await
    }
}

// ─── Errors ──────────────────────────────────────────────────────────────────

/// Why a representation could not be fetched. The variants drive the degrade
/// ladder: [`FetchError::Gone`] is permanent, [`FetchError::AuthorizationChanged`]
/// triggers a membership re-sync, [`FetchError::PendingUpload`] is the transient
/// `awaiting-original` state, and the rest are transient/structural.
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    /// `410 Gone` / `404` / purged origin — permanently unavailable; degrade.
    #[error("blob permanently unavailable")]
    Gone,
    /// `403` — an authorization change, not a durability loss. Re-sync membership
    /// then retry; only then degrade (the asset may have been unshared).
    ///
    /// Carries the stable code, because the `403`s on this route no longer say one thing: an
    /// account's `error.blob.access_revoked` means re-sync membership, while a federated
    /// peer's `error.federation.scope_insufficient` means the grant never covered this blob and
    /// re-syncing anything will not change that. A caller that could not tell them apart would
    /// retry the second forever.
    #[error("blob authorization changed")]
    AuthorizationChanged {
        /// Stable `error.*` code, when the refusal carried one.
        code: Option<String>,
    },
    /// `error.blob.pending_upload` — the original has not landed yet
    /// (`awaiting-original`); show the badge, never a failure, and re-fetch when
    /// the feed flips `original_held`. Explicitly distinct from `410 Gone`.
    #[error("blob pending upload (awaiting-original)")]
    PendingUpload,
    /// A transient failure of the link or of the whole server (network drop, `502`, `503`, `504`):
    /// retry with backoff and resume.
    #[error("transient fetch failure: {0}")]
    Transient(String),
    /// The server is there and failed on this request (`500` and any `5xx` that does not say it is
    /// out of reach). Trying again may help, and the next blob may be fine.
    #[error("the server failed to serve the blob (status {status})")]
    ServerFailed {
        /// HTTP status.
        status: u16,
        /// Stable `error.*` code, when present.
        code: Option<String>,
    },
    /// A structural server rejection the client does not model.
    #[error("blob fetch rejected (status {status}, code {code:?})")]
    Rejected {
        /// HTTP status.
        status: u16,
        /// Stable `error.*` code, when present.
        code: Option<String>,
    },
    /// The reassembled ciphertext did not hash to the requested content address —
    /// the blob is discarded.
    #[error("integrity check failed: ciphertext hash mismatch for {expected}")]
    IntegrityFailed {
        /// The requested content address.
        expected: String,
    },
    /// The session could not authorize the fetch — a refused refresh, no tokens, or a `401`
    /// that survived the session's one refresh-and-retry. Not transient: the caller signs in
    /// again rather than retrying.
    #[error("blob fetch unauthenticated ({code:?}): {message}")]
    Unauthenticated {
        /// Stable `error.*` code, when the refusal carried one.
        code: Option<String>,
        /// English detail (developer/log message).
        message: String,
    },
    /// The bounded resume budget was spent without completing the transfer.
    #[error("fetch gave up after exhausting the resume budget: {0}")]
    Exhausted(String),
    /// A blob fetched without a known size ([`RangedFetcher::fetch_unsized`]) kept going past
    /// the caller's limit; the bytes held are discarded rather than grown without bound.
    #[error("blob exceeds the {limit}-byte limit for a blob of unlisted size")]
    TooLarge {
        /// The limit the caller set, in bytes.
        limit: u64,
    },
    /// The destination of a streamed fetch ([`RangedFetcher::fetch_into`]) refused bytes: a
    /// local write failed, or a decrypting sink rejected a chunk. Whatever the sink holds is
    /// unverified and must be discarded. For [`RangedFetcher::fetch_to_file`] it is a failure
    /// reading, writing or renaming the partial file, a full disk included; the partial is kept,
    /// unverified, for the next attempt to resume and verify. A failure to sync the
    /// destination's directory after the rename is logged, not returned here.
    #[error("writing the fetched blob failed: {0}")]
    Sink(#[source] std::io::Error),
    /// The disk took the bytes and then failed to make them durable, twice in a row
    /// ([`RangedFetcher::fetch_to_file`]). What a file holds after a failed flush cannot be
    /// known, so the partial is deleted. This is a fault of this device's storage, not of the
    /// server or the network.
    #[error("this device's storage failed to save the blob: {0}")]
    LocalStorage(#[source] std::io::Error),
    /// A derivative's ciphertext is the blob its manifest names, and it does not open. Discarded.
    #[error("derivative {hash} does not open: {state}")]
    Unreadable {
        /// The content address that would not open.
        hash: String,
        /// Why, which decides what can be done about it.
        state: Unreadable,
    },
    /// The list of chunk hashes a server sent does not make the root the manifest signs.
    #[error("the chunk hashes sent for {hash} are not the signed file's")]
    ChunkHashesRefused {
        /// The content address of the file.
        hash: String,
    },
}

impl FetchError {
    /// The stable `error.*` catalog code, when one applies.
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::PendingUpload => Some(error_codes::BLOB_PENDING_UPLOAD),
            // A `404` folds in here too: either way the blob is not coming back, which is what a
            // caller telling a permanent refusal from a transient one needs to read.
            Self::Gone => Some(error_codes::BLOB_GONE),
            Self::AuthorizationChanged { code }
            | Self::ServerFailed { code, .. }
            | Self::Rejected { code, .. }
            | Self::Unauthenticated { code, .. } => code.as_deref(),
            _ => None,
        }
    }

    /// Its row in the table of findings, which says who acts on it and how.
    ///
    /// Without a fallback: a new variant does not compile until it has a row.
    #[must_use]
    pub fn finding(&self) -> Code {
        match self {
            Self::Gone => Code::BlobGone,
            Self::AuthorizationChanged { .. } => Code::AccessRevoked,
            Self::PendingUpload => Code::OriginalPending,
            Self::Transient(_) | Self::Exhausted(_) => Code::TransferStalled,
            Self::ServerFailed { .. } => Code::ServerFailed,
            Self::Rejected { .. } => Code::RequestRefused,
            Self::IntegrityFailed { .. } | Self::ChunkHashesRefused { .. } => Code::HashMismatch,
            Self::Unauthenticated { .. } => Code::SignedOut,
            Self::TooLarge { .. } => Code::BlobTooLarge,
            Self::Sink(error) if error.kind() == std::io::ErrorKind::StorageFull => Code::DiskFull,
            Self::Sink(_) | Self::LocalStorage(_) => Code::DeviceStorageFailed,
            Self::Unreadable { state, .. } => match state {
                Unreadable::Corrupt => Code::HashMismatch,
                Unreadable::Unsupported => Code::BlobUnsupported,
                Unreadable::BadStructure | Unreadable::SealedBad => Code::SealedBadAtSource,
                Unreadable::KeyNotHeld => Code::KeyPending,
                Unreadable::WrongKey => Code::KeyWrong,
            },
        }
    }

    /// Whether the failure is permanent (degrade) rather than retryable.
    #[must_use]
    pub fn is_permanent(&self) -> bool {
        matches!(self, Self::Gone)
    }
}

/// Map a status/code with no usable body onto a typed [`FetchError`]. The stable
/// `error.*` code is authoritative; the bare status is the fallback.
fn classify_status(status: u16, code: Option<String>) -> FetchError {
    if code.as_deref() == Some(error_codes::BLOB_PENDING_UPLOAD) {
        return FetchError::PendingUpload;
    }
    match status {
        // The session already refreshed and retried a refused token, so this `401` is final.
        401 => FetchError::Unauthenticated {
            code,
            message: "the server refused the session's credential".to_string(),
        },
        403 => FetchError::AuthorizationChanged { code },
        404 | 410 => FetchError::Gone,
        0 => FetchError::Transient("transport error".to_string()),
        // What stands before a server answers for it: it is down, starting or overloaded.
        502..=504 => FetchError::Transient(format!("server status {status}")),
        500..600 => FetchError::ServerFailed { status, code },
        s => FetchError::Rejected { status: s, code },
    }
}

// ─── Resumable ranged fetch (adverse-hardened) ───────────────────────────────

/// The resumable ranged-fetch engine: stall-cut-resume, bounded
/// transfer windows under `adverse`, and the shared [`RetryEngine`] backoff — the
/// `bulk-transfer` retry class the download-resume ladder instantiates.
///
/// Behavior per the networking doc's adverse-network posture:
/// - **Bounded windows.** Every request asks for a bounded `Range`: at most [`SINK_WINDOW`],
///   and under [`ConnectionClass::Adverse`] the smaller
///   [`ADVERSE_RANGE_WINDOW`](crate::net::ADVERSE_RANGE_WINDOW), so it usually completes
///   between mid-transfer resets. No fetch asks for an open-ended remainder.
/// - **Stall detection over total timeouts.** A [`StallDetector`] cuts on
///   *no-bytes-for-T* (never a total-duration timeout); the cut abandons the
///   in-flight request and resumes from the persisted offset — re-fetching **zero**
///   bytes already held. A stall emits a [`TransferSignal::Stall`] the caller folds
///   into `adverse` promotion.
/// - **Bounded give-up.** No-progress reads consume the `bulk-transfer` retry
///   budget; a persistently black-holing source gives up
///   ([`FetchError::Exhausted`]) rather than hot-looping.
///
/// The [`MonotonicClock`] and [`Sleeper`] are injected so the whole loop — the
/// stall cut and the backoff — is a deterministic, sleep-free test.
#[derive(Debug, Clone)]
pub struct RangedFetcher<S = TokioSleeper, C = SystemClock> {
    class: ConnectionClass,
    stall: StallConfig,
    window_override: Option<u64>,
    sleeper: S,
    clock: C,
    events: TransferEvents,
}

impl RangedFetcher {
    /// A production fetcher for the given connection class (real clock + real
    /// tokio sleeper). The window is derived from the class: [`ConnectionClass::Adverse`]
    /// asks for less than the [`SINK_WINDOW`] every other class does.
    #[must_use]
    pub fn new(class: ConnectionClass) -> Self {
        Self {
            class,
            stall: StallConfig::default(),
            window_override: None,
            sleeper: TokioSleeper,
            clock: SystemClock::new(),
            events: TransferEvents::disabled(),
        }
    }
}

impl<S: Sleeper, C: MonotonicClock> RangedFetcher<S, C> {
    /// Assemble a fetcher from explicit parts — the seam the deterministic
    /// stall-cut-resume test drives (a mock clock + a no-op recording sleeper).
    #[must_use]
    pub fn from_parts(
        class: ConnectionClass,
        stall: StallConfig,
        window_override: Option<u64>,
        sleeper: S,
        clock: C,
    ) -> Self {
        Self {
            class,
            stall,
            window_override,
            sleeper,
            clock,
            events: TransferEvents::disabled(),
        }
    }

    /// Publish every fetch this fetcher drives to `events` (range requested and received,
    /// retry, verified, integrity-rejected). Without a subscriber it costs nothing.
    #[must_use]
    pub fn with_events(mut self, events: TransferEvents) -> Self {
        self.events = events;
        self
    }

    /// The `Range` window the link asks for, or `None` when only [`SINK_WINDOW`] bounds it. An
    /// explicit override wins; otherwise the connection class decides.
    #[must_use]
    fn window(&self) -> Option<u64> {
        self.window_override.or_else(|| self.class.range_window())
    }

    /// Fetch a whole blob into memory, resumable and stall-cut, verifying the reassembled
    /// ciphertext against its content address. The requests are as bounded as
    /// [`fetch_into`](Self::fetch_into)'s, but the result is the whole blob: for the small ones.
    /// An original takes [`fetch_into`](Self::fetch_into) or
    /// [`fetch_to_file`](Self::fetch_to_file). Bytes that do not hash to the address are dropped
    /// and fetched once more.
    pub async fn fetch<B: BlobSource>(
        &self,
        source: &B,
        hash: &str,
        expected_len: u64,
    ) -> Result<Vec<u8>, FetchError> {
        Ok(self.run(source, hash, expected_len).await?.0)
    }

    /// As [`fetch`](Self::fetch), also returning the [`TransferSignal`] trail (clean
    /// windows and stall cuts) the caller folds into `adverse` promotion.
    pub async fn fetch_with_signals<B: BlobSource>(
        &self,
        source: &B,
        hash: &str,
        expected_len: u64,
    ) -> Result<(Vec<u8>, Vec<TransferSignal>), FetchError> {
        self.run(source, hash, expected_len).await
    }

    /// Fetch a whole blob into `sink` as it arrives, never holding more than one `Range`
    /// window of it — the path an original takes, at any size the server accepts.
    ///
    /// Each request asks for at most [`SINK_WINDOW`] bytes (or the class's smaller window), so
    /// the memory a fetch holds is bounded by the window rather than the blob. The content
    /// address is computed incrementally and checked once the last byte has landed: until this
    /// returns `Ok`, what `sink` holds is **unverified** and a caller writing to a file must
    /// discard it on any error. A sink cannot be taken back to its start, so the one repeat a
    /// [`FetchError::IntegrityFailed`] is worth is the caller's. Composing the sink with a
    /// [`StreamDecryptor`] restores an
    /// original to plaintext in the same bounded memory, each STREAM chunk authenticated
    /// before it is written.
    pub async fn fetch_into<B: BlobSource, W: std::io::Write + Send>(
        &self,
        source: &B,
        hash: &str,
        expected_len: u64,
        sink: &mut W,
    ) -> Result<Vec<TransferSignal>, FetchError> {
        self.run_into(source, hash, expected_len, self.sink_window(), sink)
            .await
    }

    /// [`fetch_into`](Self::fetch_into) from where an earlier attempt stopped: `held` is the
    /// blob's first bytes, already in the caller's hands and hashed, and `sink` receives only
    /// what follows them. The content address is still checked over every byte, held ones
    /// included, so a prefix that was not the blob's ends in [`FetchError::IntegrityFailed`].
    pub async fn fetch_rest_into<B: BlobSource, W: std::io::Write + Send>(
        &self,
        source: &B,
        hash: &str,
        expected_len: u64,
        held: HeldPrefix,
        sink: &mut W,
    ) -> Result<Vec<TransferSignal>, FetchError> {
        self.run_from(
            source,
            hash,
            expected_len,
            self.sink_window(),
            held,
            sink,
            |_| Ok(()),
        )
        .await
    }

    /// The window a streamed fetch asks for: [`SINK_WINDOW`], or the class's smaller one.
    fn sink_window(&self) -> Option<u64> {
        Some(self.window().map_or(SINK_WINDOW, |w| w.min(SINK_WINDOW)))
    }

    /// Fetch a whole blob whose size nobody listed, e.g. a metadata blob the sync feed names by
    /// address only, verifying it against its content address.
    ///
    /// Each request asks for a bounded window ([`UNSIZED_WINDOW`], or the class's smaller one).
    /// The blob ends at the first window that comes back short, or at a `416` for a range that
    /// starts exactly at its end. No-progress reads back off through the same `bulk-transfer`
    /// retry engine and status classification as [`fetch`](Self::fetch). The blob may not grow
    /// past `limit` bytes: a source that keeps answering full windows gets
    /// [`FetchError::TooLarge`], never an unbounded buffer.
    ///
    /// Bytes that do not hash to the address are dropped and fetched once more.
    #[instrument(skip(self, source), fields(class = ?self.class))]
    pub async fn fetch_unsized<B: BlobSource>(
        &self,
        source: &B,
        hash: &str,
        limit: u64,
    ) -> Result<Vec<u8>, FetchError> {
        match self.fetch_unsized_once(source, hash, limit).await {
            Err(FetchError::IntegrityFailed { .. }) => {
                note_repeat(hash);
                self.fetch_unsized_once(source, hash, limit).await
            }
            outcome => outcome,
        }
    }

    async fn fetch_unsized_once<B: BlobSource>(
        &self,
        source: &B,
        hash: &str,
        limit: u64,
    ) -> Result<Vec<u8>, FetchError> {
        let window = self
            .window()
            .map_or(UNSIZED_WINDOW, |w| w.min(UNSIZED_WINDOW))
            .max(1);
        let mut bytes: Vec<u8> = Vec::new();
        let mut engine: RetryEngine = RetryClass::BulkTransfer.engine();
        let mut stall = StallDetector::new(self.stall, self.clock.now_millis());
        loop {
            let start = bytes.len() as u64;
            self.emit_requested(hash, start, Some(window));
            let outcome = source.get_range(hash, start, Some(window)).await;
            let now = self.clock.now_millis();
            match outcome {
                RangeOutcome::Complete { bytes: landed } if !landed.is_empty() || start > 0 => {
                    if !landed.is_empty() {
                        self.emit_received(hash, start, landed.len() as u64);
                    }
                    let short = (landed.len() as u64) < window;
                    bytes.extend_from_slice(&landed);
                    if bytes.len() as u64 > limit {
                        return Err(FetchError::TooLarge { limit });
                    }
                    if short {
                        break;
                    }
                    stall.on_progress(now);
                    engine.reset();
                }
                RangeOutcome::Partial { bytes: landed } if !landed.is_empty() => {
                    self.emit_received(hash, start, landed.len() as u64);
                    bytes.extend_from_slice(&landed);
                    if bytes.len() as u64 > limit {
                        return Err(FetchError::TooLarge { limit });
                    }
                    stall.on_progress(now);
                    engine.reset();
                }
                RangeOutcome::Complete { .. } | RangeOutcome::Partial { .. } => {
                    let stalled = stall.is_stalled(now);
                    if stalled {
                        tracing::debug!(offset = start, "unsized fetch stalled; resuming");
                    }
                    match engine.next_backoff(None) {
                        RetryDecision::GiveUp => {
                            return Err(FetchError::Exhausted(format!(
                                "no progress fetching {hash} after {} retries",
                                engine.policy().max_retries
                            )));
                        }
                        RetryDecision::Retry { after } => {
                            self.emit_retried(hash, start, stalled, after);
                            self.sleeper.sleep(after).await;
                        }
                    }
                }
                RangeOutcome::Status { status: 416, .. } if start > 0 => break,
                RangeOutcome::Status { status, code } => {
                    return Err(classify_status(status, code));
                }
                RangeOutcome::Unauthenticated { code, message } => {
                    tracing::warn!(hash, ?code, %message, "blob fetch unauthenticated; not retrying");
                    return Err(FetchError::Unauthenticated { code, message });
                }
            }
        }
        if hash_hex(&bytes) != hash {
            tracing::warn!(hash, "unsized blob content-hash mismatch; discarding");
            self.emit_verdict(hash, bytes.len() as u64, false);
            return Err(FetchError::IntegrityFailed {
                expected: hash.to_string(),
            });
        }
        self.emit_verdict(hash, bytes.len() as u64, true);
        tracing::debug!(hash, bytes = bytes.len(), "unsized blob fetched");
        Ok(bytes)
    }

    /// The whole blob in memory, fetched once more when the first bytes are not the blob's.
    async fn run<B: BlobSource>(
        &self,
        source: &B,
        hash: &str,
        expected_len: u64,
    ) -> Result<(Vec<u8>, Vec<TransferSignal>), FetchError> {
        match self.run_once(source, hash, expected_len).await {
            Err(FetchError::IntegrityFailed { .. }) => {
                note_repeat(hash);
                self.run_once(source, hash, expected_len).await
            }
            outcome => outcome,
        }
    }

    async fn run_once<B: BlobSource>(
        &self,
        source: &B,
        hash: &str,
        expected_len: u64,
    ) -> Result<(Vec<u8>, Vec<TransferSignal>), FetchError> {
        // The length is the server's claim, so nothing is reserved on its word.
        let mut buffer: Vec<u8> = Vec::new();
        let signals = self
            .run_into(source, hash, expected_len, self.sink_window(), &mut buffer)
            .await?;
        Ok((buffer, signals))
    }

    async fn run_into<B: BlobSource, W: std::io::Write + Send>(
        &self,
        source: &B,
        hash: &str,
        expected_len: u64,
        window: Option<u64>,
        sink: &mut W,
    ) -> Result<Vec<TransferSignal>, FetchError> {
        let held = HeldPrefix::default();
        self.run_from(source, hash, expected_len, window, held, sink, |_| Ok(()))
            .await
    }

    /// The resume loop: fetch `hash` from the end of `held` to `expected_len` into `sink`, then
    /// verify the content address over every byte, the held ones and the ones fetched here.
    ///
    /// Each piece of a body goes to `sink` as it arrives, so no window is ever held whole and a
    /// connection that drops keeps what it delivered. `checkpoint` runs after each response is
    /// written and before the next is requested: a file-backed fetch makes it durable there. A
    /// checkpoint that fails is [`FetchError::LocalStorage`], a write that fails
    /// [`FetchError::Sink`].
    #[instrument(
        skip(self, source, held, sink, checkpoint),
        fields(hash, expected_len, ?window, held = held.len, class = ?self.class)
    )]
    #[allow(clippy::too_many_arguments)]
    async fn run_from<B: BlobSource, W: std::io::Write + Send>(
        &self,
        source: &B,
        hash: &str,
        expected_len: u64,
        window: Option<u64>,
        held: HeldPrefix,
        sink: &mut W,
        checkpoint: impl FnMut(&mut W) -> std::io::Result<()>,
    ) -> Result<Vec<TransferSignal>, FetchError> {
        let (signals, received, address) = self
            .pull(source, hash, expected_len, window, held, sink, checkpoint)
            .await?;
        // The server can only attest to ciphertext; the client verifies the content
        // address itself before trusting the bytes.
        if received != expected_len || address.to_hex() != hash {
            tracing::warn!(hash, "ciphertext content-hash mismatch; discarding blob");
            self.emit_verdict(hash, received, false);
            return Err(FetchError::IntegrityFailed {
                expected: hash.to_string(),
            });
        }
        sink.flush().map_err(FetchError::Sink)?;
        self.emit_verdict(hash, received, true);
        Ok(signals)
    }

    /// Fetch the hashes of the ciphertext chunks of the original or derivative at `hash`, and
    /// prove them against `chunk_root`, which its verified manifest signs beside
    /// `plaintext_size`. A [`StreamDecryptor`] that holds them
    /// ([`with_chunk_hashes`](StreamDecryptor::with_chunk_hashes)) can release a photo's first
    /// chunks before its last one has arrived. Nobody else can: another member of the album can
    /// seal a file whose every tag verifies.
    ///
    /// # Errors
    ///
    /// [`FetchError::ChunkHashesRefused`] when the server sent another list, and
    /// [`FetchError::TooLarge`], before anything is asked for, when the list would be over
    /// [`MAX_BLOB_LEN`]. The file may still be fetched whole, where its content address decides.
    #[instrument(skip(self, source, chunk_root), fields(class = ?self.class))]
    pub async fn fetch_chunk_hashes<B: BlobSource>(
        &self,
        source: &B,
        hash: &str,
        plaintext_size: u64,
        chunk_root: &Hash32,
    ) -> Result<ChunkHashes, FetchError> {
        let expected_len = ChunkHashes::wire_len(plaintext_size);
        // The list is held whole. A file whose list is longer is no photo, and is fetched whole.
        let limit = MAX_BLOB_LEN as u64;
        if expected_len > limit {
            return Err(FetchError::TooLarge { limit });
        }
        let mut wire = Vec::new();
        self.pull(
            &ChunkHashLists(source),
            hash,
            expected_len,
            self.sink_window(),
            HeldPrefix::default(),
            &mut wire,
            |_| Ok(()),
        )
        .await?;
        ChunkHashes::verified(&wire, plaintext_size, chunk_root).ok_or_else(|| {
            tracing::warn!(
                hash,
                "the server's chunk hashes do not make the signed root"
            );
            FetchError::ChunkHashesRefused {
                hash: hash.to_string(),
            }
        })
    }

    /// The resume loop alone: bring the bytes of `hash` after `held` into `sink`, and
    /// answer how many bytes there are and the hash over all of them, which the caller judges.
    #[allow(clippy::too_many_arguments)]
    async fn pull<B: BlobSource, W: std::io::Write + Send>(
        &self,
        source: &B,
        hash: &str,
        expected_len: u64,
        window: Option<u64>,
        held: HeldPrefix,
        sink: &mut W,
        mut checkpoint: impl FnMut(&mut W) -> std::io::Result<()>,
    ) -> Result<(Vec<TransferSignal>, u64, Hash32), FetchError> {
        let HeldPrefix {
            len: mut received,
            mut hasher,
        } = held;
        let mut signals: Vec<TransferSignal> = Vec::new();
        // The shared retry engine, `bulk-transfer` class: resume-first, patient,
        // backoff between attempts, bounded give-up.
        let mut engine: RetryEngine = RetryClass::BulkTransfer.engine();
        let mut stall = StallDetector::new(self.stall, self.clock.now_millis());

        while received < expected_len {
            let start = received;
            let remaining = expected_len - start;
            let max_len = window.map(|w| w.min(remaining));
            self.emit_requested(hash, start, max_len);
            // More than was asked for is not this blob: stop reading it, and let the content
            // address refuse what landed.
            let mut overlong = false;
            let outcome = {
                let mut land = |piece: &[u8]| {
                    if received + piece.len() as u64 > expected_len {
                        overlong = true;
                        return Err(std::io::ErrorKind::InvalidData.into());
                    }
                    sink.write_all(piece)?;
                    hasher.update(piece);
                    received += piece.len() as u64;
                    Ok(())
                };
                source.stream_range(hash, start, max_len, &mut land).await
            };
            let now = self.clock.now_millis();
            if overlong {
                tracing::warn!(
                    hash,
                    expected_len,
                    "the source sent more than the blob holds"
                );
                break;
            }

            match outcome {
                StreamedRange::Sink(error) => return Err(FetchError::Sink(error)),
                // Progress: bytes landed. Rearm the stall timer, refresh the retry
                // budget (each resumed window earns a fresh one), and continue —
                // every request resumes from the bytes received, so zero held bytes are
                // ever re-requested.
                StreamedRange::Ended | StreamedRange::Cut if received > start => {
                    stall.on_progress(now);
                    engine.reset();
                    self.emit_received(hash, start, received - start);
                    signals.push(TransferSignal::Clean);
                    tracing::trace!(
                        resumed_from = start,
                        now = received,
                        "range window landed; resuming from persisted offset"
                    );
                    checkpoint(sink).map_err(FetchError::LocalStorage)?;
                }
                // A no-byte read: the request stalled or was black-holed. Cut on
                // no-bytes-for-T (a stall counts toward `adverse`), back off through
                // the shared engine, and resume from the SAME offset — the sink is
                // untouched, so the resume re-fetches zero duplicate bytes.
                StreamedRange::Ended | StreamedRange::Cut => {
                    let stalled = stall.is_stalled(now);
                    if stalled {
                        tracing::debug!(
                            offset = start,
                            stall_after = ?stall.stall_after(),
                            "no-bytes-for-T stall cut; resuming from persisted offset"
                        );
                        signals.push(TransferSignal::Stall);
                    }
                    match engine.next_backoff(None) {
                        RetryDecision::GiveUp => {
                            return Err(FetchError::Exhausted(format!(
                                "no progress fetching {hash} after {} retries",
                                engine.policy().max_retries
                            )));
                        }
                        RetryDecision::Retry { after } => {
                            self.emit_retried(hash, start, stalled, after);
                            self.sleeper.sleep(after).await;
                        }
                    }
                }
                StreamedRange::Status { status, code } => {
                    return Err(classify_status(status, code));
                }
                StreamedRange::Unauthenticated { code, message } => {
                    tracing::warn!(hash, ?code, %message, "blob fetch unauthenticated; not retrying");
                    return Err(FetchError::Unauthenticated { code, message });
                }
            }
        }

        Ok((signals, received, hasher.finalize()))
    }

    fn emit_requested(&self, hash: &str, offset: u64, max_len: Option<u64>) {
        self.events.emit(|| TransferEvent::RangeRequested {
            blob: hash.to_string(),
            offset,
            max_len,
        });
    }

    fn emit_received(&self, hash: &str, offset: u64, len: u64) {
        self.events.emit(|| TransferEvent::RangeReceived {
            blob: hash.to_string(),
            offset,
            len,
        });
    }

    fn emit_retried(&self, hash: &str, offset: u64, stalled: bool, wait: std::time::Duration) {
        self.events.emit(|| TransferEvent::FetchRetried {
            blob: hash.to_string(),
            offset,
            stalled,
            wait_ms: millis(wait),
        });
    }

    /// The content-address check's outcome over `size` fetched bytes.
    fn emit_verdict(&self, hash: &str, size: u64, verified: bool) {
        self.events.emit(|| {
            let blob = hash.to_string();
            if verified {
                TransferEvent::FetchVerified { blob, size }
            } else {
                TransferEvent::IntegrityRejected { blob, size }
            }
        });
    }
}

/// Log the one repeat of a fetch whose bytes did not hash to `hash`. Damage on the way passes; a
/// second mismatch is the server's copy and stands.
fn note_repeat(hash: &str) {
    tracing::warn!(hash, "the bytes were not the blob's; fetching it once more");
}

/// Where a fetch starts: the blob's first bytes a caller already holds, by their count and the
/// content hash over exactly them. The default holds nothing.
#[derive(Default)]
pub struct HeldPrefix {
    len: u64,
    hasher: Sha256Hasher,
}

impl HeldPrefix {
    /// The first `len` bytes of a blob, already hashed into `hasher`.
    #[must_use]
    pub fn hashed(len: u64, hasher: Sha256Hasher) -> Self {
        Self { len, hasher }
    }

    /// Take the next ciphertext bytes the caller holds, in blob order.
    pub fn absorb(&mut self, ciphertext: &[u8]) {
        self.hasher.update(ciphertext);
        self.len += ciphertext.len() as u64;
    }

    /// How many bytes are held.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether nothing is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl std::fmt::Debug for HeldPrefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldPrefix")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

/// The `Range` window [`RangedFetcher::fetch_unsized`] asks for (64 KiB). A sealed sidecar is a
/// few KiB, so one window is the usual whole fetch.
pub const UNSIZED_WINDOW: u64 = 64 * 1024;

/// The largest `Range` window [`RangedFetcher::fetch_into`] asks for: the memory a streamed
/// fetch holds is one of these, whatever the blob's size. It is the upload protocol's largest
/// chunk ([`PROTOCOL_MAX_CHUNK`](crate::upload::PROTOCOL_MAX_CHUNK), 16 MiB), so a transfer
/// holds the same bound in either direction.
pub const SINK_WINDOW: u64 = crate::upload::PROTOCOL_MAX_CHUNK;

/// Fetch a whole blob into `sink` with bounded `Range` windows, verifying it against its
/// content address — the unmetered convenience over [`RangedFetcher::fetch_into`], and the
/// bounded-memory counterpart of [`fetch_blob`]. `sink` holds unverified bytes until this
/// returns `Ok`.
pub async fn fetch_blob_into<S: BlobSource, W: std::io::Write + Send>(
    source: &S,
    hash: &str,
    expected_len: u64,
    sink: &mut W,
) -> Result<(), FetchError> {
    RangedFetcher::new(ConnectionClass::Unmetered)
        .fetch_into(source, hash, expected_len, sink)
        .await
        .map(drop)
}

/// Fetch a whole blob into memory with resumable, bounded `Range` windows, verifying the
/// reassembled ciphertext against its content address. A caller that can stream takes
/// [`fetch_blob_into`].
///
/// The unmetered convenience over [`RangedFetcher`]: each request resumes from the
/// current buffer length, so an interruption re-fetches **zero** bytes already
/// held, and on completion the SHA-256 of the assembled ciphertext must equal
/// `hash` or the blob is discarded ([`FetchError::IntegrityFailed`]). A caller on a
/// detected [`ConnectionClass::Adverse`] link builds `RangedFetcher::new(Adverse)`
/// instead to get its smaller transfer windows.
pub async fn fetch_blob<S: BlobSource>(
    source: &S,
    hash: &str,
    expected_len: u64,
) -> Result<Vec<u8>, FetchError> {
    RangedFetcher::new(ConnectionClass::Unmetered)
        .fetch(source, hash, expected_len)
        .await
}

// ─── On-demand open with degrade ladder ──────────────────────────────────────

/// Why an asset is shown at a lower representation than requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DegradeReason {
    /// The representation is permanently gone (`410` / purged).
    PermanentlyGone,
    /// Authorization changed (`403`) and, after a membership re-sync, the fetch
    /// still failed — the asset was likely unshared.
    AuthorizationChanged,
    /// A transient failure; the asset stays listed and re-fetches automatically.
    TemporarilyUnavailable,
    /// No signed derivative manifest describes the blob the feed names, so there is no key
    /// to open it with. Nothing was fetched. Recovery-first: the derivative is rebuildable
    /// from the original.
    NoManifest,
    /// The derivative's manifest names a format outside the closed set or one that is no still, or
    /// records no AMK epoch — a structural rejection of a manifest this reader did not author.
    /// Nothing was fetched.
    ManifestRejected,
    /// This reader does not hold the AMK epoch the manifest names. Nothing was fetched.
    KeyUnavailable,
    /// The ciphertext matched its content address and does not open; the copy was discarded.
    /// Recovery-first: regenerate from the original, except where the state says otherwise.
    Unreadable(Unreadable),
}

/// The resolution of an on-demand open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchResolution {
    /// A thumbnail or preview was fetched, integrity-verified, and **decrypted**.
    Opened {
        /// Which representation landed.
        representation: Representation,
        /// The derivative's plaintext (an encoded still in the manifest's format).
        plaintext: Vec<u8>,
    },
    /// The original was fetched. Its bytes stay **ciphertext**: the original opens through its
    /// signed `AssetManifest` (which may carry a wrapped file key), not through this module.
    ///
    /// They are held whole, so this is for a small original. A client that keeps or restores
    /// originals streams them ([`RangedFetcher::fetch_into`], [`RangedFetcher::fetch_to_file`]).
    Fetched {
        /// Which representation landed (always [`Representation::Original`]).
        representation: Representation,
        /// The ciphertext bytes (integrity-verified).
        bytes: Vec<u8>,
    },
    /// The original's dimensions are within the tier's cap and every client shows its format, so the
    /// original is the tier and nothing was fetched. Never a missing derivative.
    ReferencesOriginal {
        /// The representation that the original satisfies.
        representation: Representation,
    },
    /// The desired representation is unavailable; the asset is shown at the best
    /// locally-held representation instead. The asset's metadata and index entry
    /// are untouched — nothing is removed.
    Degraded {
        /// The representation shown instead (down to the always-present LQIP).
        shown: Representation,
        /// Why.
        reason: DegradeReason,
    },
    /// The original has not landed yet (`awaiting-original`): show the badge at the
    /// best-held representation, never a failure.
    Pending {
        /// The representation shown while awaiting the original.
        shown: Representation,
    },
}

/// Fetch `desired` for an asset, applying the degrade ladder on failure.
///
/// Before any byte moves, a thumbnail or preview is resolved against its signed manifest
/// in [`AssetBlobs::derivative_manifests`]:
///
/// - no blob, and an original within the tier's cap in a format every client shows →
///   [`FetchResolution::ReferencesOriginal`], no fetch.
/// - a format outside the closed still set, or no AMK epoch →
///   [`DegradeReason::ManifestRejected`], no fetch (the receiver half of the tier table's
///   "every receiver compares `DerivativeManifest.format` against this list").
/// - no manifest committing to the blob the feed names → [`DegradeReason::NoManifest`].
/// - an epoch `keys` does not hold → [`DegradeReason::KeyUnavailable`].
///
/// Then the blob is fetched:
///
/// - Success → [`FetchResolution::Opened`] (a derivative, decrypted) or
///   [`FetchResolution::Fetched`] (the original, still ciphertext).
/// - a derivative that does not open → the copy is discarded, [`DegradeReason::Unreadable`].
/// - `403` → invoke `on_authorization_change` (re-sync membership/capability),
///   retry once; if it still fails, [`FetchResolution::Degraded`] with
///   [`DegradeReason::AuthorizationChanged`] (a revocation surfaced as such, not
///   masked as a missing file).
/// - `410`/purged → [`FetchResolution::Degraded`] / [`DegradeReason::PermanentlyGone`].
/// - `pending_upload` → [`FetchResolution::Pending`].
/// - transient → [`FetchResolution::Degraded`] / [`DegradeReason::TemporarilyUnavailable`]
///   (the asset stays listed and re-fetches automatically later).
///
/// The degrade target is [`best_available`] over `locally_held`, so it steps down
/// preview → thumbnail → LQIP. The asset's metadata / index entry is never removed
/// — degrade only changes what is *shown*.
#[instrument(
    skip(source, asset, locally_held, keys, on_authorization_change),
    fields(?desired)
)]
pub async fn open_representation<S, K, H>(
    source: &S,
    asset: &AssetBlobs,
    desired: Representation,
    locally_held: &BTreeSet<Representation>,
    keys: &K,
    mut on_authorization_change: H,
) -> FetchResolution
where
    S: BlobSource,
    K: AmkSource,
    H: AsyncFnMut(),
{
    let opening = match plan_opening(asset, desired, keys) {
        Ok(opening) => opening,
        Err(PreFetch::ReferencesOriginal) => {
            tracing::debug!("the original is this tier; satisfied without a fetch");
            return FetchResolution::ReferencesOriginal {
                representation: desired,
            };
        }
        Err(PreFetch::Degrade(reason)) => return degrade(desired, locally_held, reason),
    };
    let opening = opening.as_ref();
    match fetch_representation(source, asset, desired, opening).await {
        Ok(bytes) => landed(desired, opening, bytes),
        Err(FetchError::AuthorizationChanged { .. }) => {
            tracing::info!("403 on fetch — re-syncing album membership before retrying");
            on_authorization_change().await;
            match fetch_representation(source, asset, desired, opening).await {
                Ok(bytes) => landed(desired, opening, bytes),
                // The re-sync admitted the fetch; the bytes themselves would not open.
                Err(FetchError::Unreadable { state, .. }) => {
                    degrade(desired, locally_held, DegradeReason::Unreadable(state))
                }
                Err(_) => degrade(desired, locally_held, DegradeReason::AuthorizationChanged),
            }
        }
        Err(FetchError::Gone) => degrade(desired, locally_held, DegradeReason::PermanentlyGone),
        Err(FetchError::PendingUpload) => FetchResolution::Pending {
            shown: best_available(desired, locally_held).unwrap_or(Representation::Lqip),
        },
        Err(FetchError::Unreadable { state, .. }) => {
            degrade(desired, locally_held, DegradeReason::Unreadable(state))
        }
        Err(_) => degrade(desired, locally_held, DegradeReason::TemporarilyUnavailable),
    }
}

/// The key material that opens one derivative's ciphertext, resolved from its manifest.
struct Opening {
    file_key: [u8; 32],
    id: StreamId,
    key_commitment: Hash32,
}

/// An open that resolves before any byte is fetched.
enum PreFetch {
    /// The original is the tier.
    ReferencesOriginal,
    /// The tier cannot be opened; degrade for this reason.
    Degrade(DegradeReason),
}

/// The derivative role a ladder rung is backed by, or `None` for a rung that is not a
/// derivative (LQIP rides the metadata blob; the original opens through its asset manifest).
fn derivative_role(representation: Representation) -> Option<DerivativeRole> {
    match representation {
        Representation::Thumbnail => Some(DerivativeRole::Thumbnail),
        Representation::Preview => Some(DerivativeRole::Preview),
        Representation::Lqip | Representation::Original => None,
    }
}

/// Resolve how `desired` will be opened, before fetching anything. `Ok(None)` is a rung that
/// is fetched as-is (the original; LQIP, which then degrades as it always has).
fn plan_opening<K: AmkSource>(
    asset: &AssetBlobs,
    desired: Representation,
    keys: &K,
) -> Result<Option<Opening>, PreFetch> {
    let Some(role) = derivative_role(desired) else {
        return Ok(None);
    };
    let blob = asset.blob_for(desired);
    if blob.is_none()
        && let Some((width, height)) = asset.dimensions
        && let Some(content_type) = &asset.content_type
        && original_satisfies(role, content_type, width, height)
    {
        return Err(PreFetch::ReferencesOriginal);
    }
    let Some(manifest) = asset.manifest_for(role, blob) else {
        // No manifest and no blob is the absent derivative it always was: the fetch answers
        // `Gone` and the ladder degrades. A blob nobody describes cannot be opened.
        return if blob.is_none() {
            Ok(None)
        } else {
            tracing::warn!(
                ?role,
                "no derivative manifest describes this blob; not fetching"
            );
            Err(PreFetch::Degrade(DegradeReason::NoManifest))
        };
    };
    let core = &manifest.core;
    match verify_derivative_format(manifest) {
        Ok(Some(format)) if format.is_still() => {}
        // A video preview is in the set, and this path opens stills only. `None` is an
        // embedding-role manifest, which `manifest_for` never returns for a still rung; reject it
        // rather than guess.
        Ok(_) | Err(_) => {
            tracing::warn!(?role, format = %core.format, "not a still format this path opens");
            return Err(PreFetch::Degrade(DegradeReason::ManifestRejected));
        }
    }
    let Some(blob) = blob else {
        // A real derivative the server does not list: permanently unavailable.
        return Ok(None);
    };
    if core.ciphertext_hash.to_hex() != blob.hash {
        tracing::warn!(
            ?role,
            "derivative manifest commits to different bytes than the feed names"
        );
        return Err(PreFetch::Degrade(DegradeReason::NoManifest));
    }
    let Some(version) = core.amk_version else {
        tracing::warn!(?role, "derivative manifest records no AMK epoch");
        return Err(PreFetch::Degrade(DegradeReason::ManifestRejected));
    };
    let Some(amk) = keys.amk(version) else {
        tracing::info!(
            ?role,
            epoch = version.0,
            "AMK epoch not held; cannot open derivative"
        );
        return Err(PreFetch::Degrade(DegradeReason::KeyUnavailable));
    };
    Ok(Some(Opening {
        file_key: amk.derive_file_key(&core.source_asset_id, &core.nonce_prefix),
        id: core.stream_id(),
        key_commitment: core.key_commitment,
    }))
}

/// The resolution for bytes that landed: plaintext when they were opened, ciphertext when
/// the rung is not a derivative.
fn landed(desired: Representation, opening: Option<&Opening>, bytes: Vec<u8>) -> FetchResolution {
    if opening.is_some() {
        FetchResolution::Opened {
            representation: desired,
            plaintext: bytes,
        }
    } else {
        FetchResolution::Fetched {
            representation: desired,
            bytes,
        }
    }
}

fn degrade(
    desired: Representation,
    locally_held: &BTreeSet<Representation>,
    reason: DegradeReason,
) -> FetchResolution {
    let shown = best_available(desired, locally_held).unwrap_or(Representation::Lqip);
    tracing::info!(
        ?shown,
        ?reason,
        "degrading to best locally-held representation"
    );
    FetchResolution::Degraded { shown, reason }
}

/// Fetch exactly one representation's blob (no degrade), and open it when `opening` says
/// how. A representation the asset does not carry is treated as permanently gone (degrade
/// upstream).
///
/// A derivative is decrypted as its windows arrive, so its ciphertext is never held whole. The
/// plaintext leaves here only once the whole ciphertext matched its address and every chunk
/// authenticated. Bytes that are not the blob's are dropped and fetched once more.
///
/// A blob that does not open is discarded as [`FetchError::Unreadable`] and is
/// **not** re-fetched: [`fetch_blob_into`] has already verified the bytes against their content
/// address, so a second fetch can only return the same bytes and fail the same way. The
/// recovery is the thumbnails doc's — regenerate from the original — and it is the caller's,
/// signalled by [`DegradeReason::Unreadable`].
async fn fetch_representation<S: BlobSource>(
    source: &S,
    asset: &AssetBlobs,
    representation: Representation,
    opening: Option<&Opening>,
) -> Result<Vec<u8>, FetchError> {
    let blob = asset.blob_for(representation).ok_or(FetchError::Gone)?;
    let Some(opening) = opening else {
        return fetch_blob(source, &blob.hash, blob.size).await;
    };
    let fresh = || {
        let decryptor = StreamDecryptor::new(&opening.file_key, &opening.id, Vec::new());
        OpeningSink(Ok(decryptor.with_commitment(opening.key_commitment)))
    };
    let mut sink = fresh();
    match fetch_blob_into(source, &blob.hash, blob.size, &mut sink).await {
        Err(FetchError::IntegrityFailed { .. }) => {
            note_repeat(&blob.hash);
            sink = fresh();
            fetch_blob_into(source, &blob.hash, blob.size, &mut sink).await?;
        }
        outcome => outcome?,
    }
    sink.0.and_then(StreamDecryptor::finish).map_err(|error| {
        let state = Unreadable::of_stream(&error, AddressCheck::Matches)
            .unwrap_or(Unreadable::SealedBad);
        tracing::warn!(hash = %blob.hash, %error, state = state.as_str(), "a derivative does not open; discarding");
        FetchError::Unreadable {
            hash: blob.hash.clone(),
            state,
        }
    })
}

/// Decrypts a derivative as it arrives. A chunk that does not open ends the decryption and the
/// fetch goes on: only the content address, checked at the end, tells bytes damaged on the way
/// ([`FetchError::IntegrityFailed`], worth another fetch) from a blob that will never open
/// ([`FetchError::Unreadable`]).
struct OpeningSink(Result<StreamDecryptor<Vec<u8>>, StreamError>);

impl std::io::Write for OpeningSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(decryptor) = &mut self.0
            && let Err(error) = decryptor.update(buf)
        {
            self.0 = Err(error);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// ─── Production HTTP source ──────────────────────────────────────────────────

/// The production ranged blob source: the generated `get_blob` with a `Range`, authorized through
/// the SDK session, its body streamed as it arrives.
#[derive(Clone)]
pub struct HttpBlobSource {
    session: crate::auth::Session,
    /// The generated client, or why the server's address does not make one.
    client: Result<rest::Client, String>,
}

impl HttpBlobSource {
    /// Build a source against the server's `/v1` root, where the blob route hangs off
    /// (`{base_url}/blob/{hash}`). A `base_url` that is not a URL fails every request.
    pub fn new(session: crate::auth::Session, base_url: impl Into<String>) -> Self {
        let client = session.api_client(&api_root(&base_url.into()));
        Self { session, client }
    }

    fn client(&self) -> Result<&rest::Client, StreamedRange> {
        self.client.as_ref().map_err(|reason| {
            tracing::error!(%reason, "the blob root is not a server address");
            StreamedRange::Status {
                status: 0,
                code: None,
            }
        })
    }
}

/// The API root the generated operation paths hang off, for a caller that names the `/v1` root.
pub(crate) fn api_root(v1_root: &str) -> String {
    let root = v1_root.trim_end_matches('/');
    root.strip_suffix("/v1").unwrap_or(root).to_owned()
}

/// The `Range` a request for `max_len` bytes at `start` carries. A zero-length window would be
/// malformed; the fetcher never asks for one when bytes remain, so it is read as the open-ended
/// remainder.
pub(crate) fn range_header(start: u64, max_len: Option<u64>) -> String {
    match max_len {
        Some(len) if len > 0 => format!("bytes={start}-{}", start + len - 1),
        _ => format!("bytes={start}-"),
    }
}

/// Collect a streamed range, for the callers that want one window in memory.
pub(crate) async fn collect_range<S: BlobSource>(
    source: &S,
    hash: &str,
    start: u64,
    max_len: Option<u64>,
) -> RangeOutcome {
    let mut bytes = Vec::new();
    let ended = source
        .stream_range(hash, start, max_len, &mut |piece: &[u8]| {
            bytes.extend_from_slice(piece);
            Ok(())
        })
        .await;
    match ended {
        StreamedRange::Ended => RangeOutcome::Complete { bytes },
        StreamedRange::Cut | StreamedRange::Sink(_) => RangeOutcome::Partial { bytes },
        StreamedRange::Status { status, code } => RangeOutcome::Status { status, code },
        StreamedRange::Unauthenticated { code, message } => {
            RangeOutcome::Unauthenticated { code, message }
        }
    }
}

/// Stream a generated answer of raw bytes into `sink`, or say what refused it.
pub(crate) async fn stream_blob_answer<A: RangeAnswer>(
    answer: Result<rest::ResponseValue<A>, rest::Error<A::Refusal>>,
    start: u64,
    sink: &mut RangeSink<'_>,
) -> StreamedRange {
    let mut body = match answer.map(|answer| answer.into_inner().into_parts()) {
        // A server that ignored the `Range` answers from the blob's first byte, which is only
        // what was asked for when that is where the request started.
        Ok((200, _)) if start > 0 => {
            tracing::warn!(
                start,
                "the server ignored the range and sent the whole blob"
            );
            return StreamedRange::Status {
                status: 200,
                code: None,
            };
        }
        Ok((_, body)) => body,
        Err(rest::Error::Api(refusal)) => {
            let (status, code) = A::refusal(refusal.into_inner());
            return StreamedRange::Status { status, code };
        }
        Err(error) => {
            tracing::debug!(error = %crate::client::describe_error(&error), "a blob range request failed");
            return StreamedRange::Status {
                status: error.status().map_or(0, |status| status.as_u16()),
                code: None,
            };
        }
    };
    while let Some(piece) = body.next().await {
        match piece {
            Ok(piece) => {
                if let Err(error) = sink(&piece) {
                    return StreamedRange::Sink(error);
                }
            }
            Err(error) => {
                tracing::debug!(%error, "a blob body was cut short");
                return StreamedRange::Cut;
            }
        }
    }
    StreamedRange::Ended
}

/// An operation of the contract that answers a range of raw bytes.
pub(crate) trait RangeAnswer {
    /// The refusals the contract declares for it.
    type Refusal: std::error::Error + 'static;
    /// The status that answered and the unread body.
    fn into_parts(self) -> (u16, rest::ByteStream);
    /// The status and the stable code a declared refusal carries.
    fn refusal(error: Self::Refusal) -> (u16, Option<String>);
}

/// [`RangeAnswer`] for an operation that serves ranges, with the statuses it has beside theirs.
///
/// Exhaustive over the generated enum on purpose: a status the contract adds later is a compile
/// error here rather than a silent `0` the fetcher would read as a transport failure.
macro_rules! range_answer {
    ($answer:ident, $refusal:ident $(, $status:ident = $code:literal)*) => {
        impl RangeAnswer for rest::$answer {
            type Refusal = rest::$refusal;

            fn into_parts(self) -> (u16, rest::ByteStream) {
                (self.status().as_u16(), self.into_body())
            }

            fn refusal(error: Self::Refusal) -> (u16, Option<String>) {
                let coded = |status: u16, problem: Box<rest::types::CodedProblem>| {
                    (status, Some(problem.code.clone()))
                };
                match error {
                    rest::$refusal::Status304 => (304, None),
                    rest::$refusal::Status400(problem) => coded(400, problem),
                    rest::$refusal::Status401(problem) => coded(401, problem),
                    rest::$refusal::Status403(problem) => coded(403, problem),
                    rest::$refusal::Status404(problem) => coded(404, problem),
                    rest::$refusal::Status412 => (412, None),
                    rest::$refusal::Status413(problem) => coded(413, problem),
                    rest::$refusal::Status416(problem) => coded(416, problem),
                    rest::$refusal::Status503(problem) => coded(503, problem),
                    $(rest::$refusal::$status(problem) => coded($code, problem),)*
                }
            }
        }
    };
}

range_answer!(
    GetBlobStreamResponse,
    GetBlobError,
    Status409 = 409,
    Status410 = 410,
    Status429 = 429
);
range_answer!(
    GetBlobChunkHashesStreamResponse,
    GetBlobChunkHashesError,
    Status409 = 409,
    Status410 = 410,
    Status429 = 429
);
range_answer!(GetDropContentStreamResponse, GetDropContentError);

impl BlobSource for HttpBlobSource {
    async fn get_range(&self, hash: &str, start: u64, max_len: Option<u64>) -> RangeOutcome {
        collect_range(self, hash, start, max_len).await
    }

    async fn stream_range(
        &self,
        hash: &str,
        start: u64,
        max_len: Option<u64>,
        sink: &mut RangeSink<'_>,
    ) -> StreamedRange {
        let client = match self.client() {
            Ok(client) => client,
            Err(refused) => return refused,
        };
        let range = range_header(start, max_len);
        let answer = self
            .session
            .call(client, crate::auth::token_refused, |client| {
                let params = rest::GetBlobParams {
                    range: Some(range.clone()),
                    ..rest::GetBlobParams::from(rest::GetBlobParamsRequired {
                        x_capsule_protocol: capsule_core::crypto::primitives::PROTOCOL_VERSION
                            .into(),
                    })
                };
                let hash = hash.to_owned();
                async move { client.get_blob_stream(hash, params).await }
            })
            .await;
        match answer {
            Ok(answer) => stream_blob_answer(answer, start, sink).await,
            Err(error) => session_failure(&error),
        }
    }

    async fn stream_chunk_hashes(
        &self,
        hash: &str,
        start: u64,
        max_len: Option<u64>,
        sink: &mut RangeSink<'_>,
    ) -> StreamedRange {
        let client = match self.client() {
            Ok(client) => client,
            Err(refused) => return refused,
        };
        let range = range_header(start, max_len);
        let answer = self
            .session
            .call(client, crate::auth::token_refused, |client| {
                let params = rest::GetBlobChunkHashesParams {
                    range: Some(range.clone()),
                    ..rest::GetBlobChunkHashesParams::from(rest::GetBlobChunkHashesParamsRequired {
                        x_capsule_protocol: capsule_core::crypto::primitives::PROTOCOL_VERSION
                            .into(),
                    })
                };
                let hash = hash.to_owned();
                async move { client.get_blob_chunk_hashes_stream(hash, params).await }
            })
            .await;
        match answer {
            Ok(answer) => stream_blob_answer(answer, start, sink).await,
            Err(error) => session_failure(&error),
        }
    }
}

/// How a session that could not send a range request reads to the fetch loop.
///
/// Only a session that is over — refresh refused or revoked, no tokens, or a `401`-class
/// answer from the refresh — is [`StreamedRange::Unauthenticated`], which tells the app to sign
/// in again. Everything else (a transport drop, an unreachable or rate-limited refresh, a
/// refresh `5xx`, a malformed refresh body) is temporary: it reads as a transient status, so a
/// blip never costs the user their session.
pub(crate) fn session_failure(error: &crate::auth::AuthError) -> StreamedRange {
    use crate::auth::AuthError;
    match error {
        AuthError::SessionExpired
        | AuthError::NotAuthenticated
        | AuthError::Unexpected { status: 401, .. } => {
            tracing::debug!(%error, "blob range request could not be authorized");
            StreamedRange::Unauthenticated {
                code: error.error_code().map(str::to_string),
                message: error.to_string(),
            }
        }
        AuthError::Unexpected { status, code, .. } if (500..600).contains(status) => {
            tracing::debug!(%error, "blob range request: the session's refresh failed server-side");
            StreamedRange::Status {
                status: *status,
                code: code.clone(),
            }
        }
        _ => {
            tracing::debug!(%error, "blob range request: transient session or transport failure");
            StreamedRange::Status {
                status: 0,
                code: None,
            }
        }
    }
}

/// SHA-256 of the ciphertext as bare lowercase hex — computed by the
/// function the server computes its content address with.
fn hash_hex(bytes: &[u8]) -> String {
    hash_bytes(bytes).to_hex()
}

#[cfg(test)]
mod tests;

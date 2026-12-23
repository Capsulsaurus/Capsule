//! The key-free **sync consumer** (SSoT: [Download & Sync]).
//!
//! [`SyncConsumer`] drives `GET /v1/sync` through the **generated REST client** — the same
//! paged `(cursor, page_size)` feed the server serves — authorizing through the
//! SDK session and retrying once on a `401`. The opaque, server-MAC'd cursor is round-tripped
//! verbatim: the client stores `next_cursor` and hands it back untouched.
//!
//! **There was a second transport here and there is not any more**. The feed rode
//! `capsule.sync.v1.SyncService` over tonic, which meant the SDK described one wire contract in
//! a `.proto` and every other in an OpenAPI document. Nothing below the transport moved:
//! [`SyncState`] and its two rules were never about gRPC.
//!
//! [`SyncState`] is the **client-side anti-rewind + forward-version layer**, split
//! out as a pure, network-free state machine so every rejection rule is a
//! deterministic unit test (sync doc, "Cursor Authenticity and Anti-Rewind"):
//!
//! - **Forward-version rejection.** A feed entry whose `protocol_version` is above
//!   the client's max known is rejected *without partial application* — the whole
//!   page is validated before any high-water mark advances (the tightened Postel's
//!   Law).
//! - **Rewind rejection.** The client holds a per-album `sync_seq` high-water mark;
//!   a page whose `sync_seq` regresses against it is surfaced, not applied. This is
//!   the independent anti-rewind layer that the server's cursor MAC cannot provide:
//!   a malicious server can always hand back one of its own *older*, validly-MAC'd
//!   cursors, and only the client-held high-water mark defeats that
//!   ([Download & Sync — cursor authenticity]).
//!
//! Blob bytes never ride this surface; on-demand ranged blob fetch is [`crate::fetch`].
//!
//! The feed carries only an asset's latest provenance record. [`fetch_history`] walks the
//! chain back from it to the asset's `create` through that blob fetch, for a device that first
//! sees an asset past its create and adopts it from its whole chain; [`history_sources`] names
//! the live metadata blob and the original that adoption fetches, which an album page's
//! tombstone does not.
//!
//! [Download & Sync]: https://docs/design/sync/
//! [Download & Sync — cursor authenticity]: https://docs/design/sync/#cursor-authenticity-and-anti-rewind

use std::collections::HashMap;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_i18n::error_codes;
use tracing::instrument;

use crate::auth::{AuthError, Session};
use crate::client::Bearer;
use crate::federation::RequestSigner;
use crate::net::{RetryClass, RetryDecision, RetryEngine, Sleeper, TokioSleeper};
use crate::rest;

pub mod reannounce;

// ─── Cursor ──────────────────────────────────────────────────────────────────

/// The opaque, server-MAC'd sync cursor. The client never interprets it — it is
/// round-tripped verbatim: empty on first sync, then whatever the server last
/// returned as `next_cursor`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncCursor(Vec<u8>);

impl SyncCursor {
    /// The first-sync sentinel (empty cursor).
    #[must_use]
    pub fn start() -> Self {
        Self(Vec::new())
    }

    /// Wrap raw cursor bytes handed back by the server.
    #[must_use]
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// The opaque bytes, for persistence across restarts.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The cursor as the wire spells it, or `None` if it is not text.
    ///
    /// The REST feed carries the cursor as a string; it is stored as bytes because that is what
    /// a client persists and because the *client* is not entitled to an opinion about the
    /// encoding — it round-trips whatever it was handed. A non-UTF-8 cursor is one this client
    /// never received, so it is answered as absent and the next pull starts from the beginning
    /// rather than sending something the server will refuse.
    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok()
    }

    /// Whether this is the first-sync sentinel.
    #[must_use]
    pub fn is_start(&self) -> bool {
        self.0.is_empty()
    }
}

// ─── Decoded feed entry ──────────────────────────────────────────────────────

/// What changed, mirroring `capsule.sync.v1.ChangeKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    /// A new asset became visible in the album.
    Created,
    /// An existing asset's metadata (or `original_held`) advanced.
    Updated,
    /// The asset was tombstoned (the manifest itself is the delete).
    Deleted,
}

/// A single blob's content address and role, carried on a feed entry (never blob bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobRef {
    /// Ciphertext content address (lowercase hex).
    pub ciphertext_hash: String,
    /// `original | metadata | derivative | provenance` (closed enum, server-set).
    pub role: String,
    /// Ciphertext size in bytes.
    pub size: u64,
}

/// The asset's blobs by role.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlobManifest {
    /// The original ciphertext blob, when this entry carries one.
    pub original: Option<BlobRef>,
    /// Derivative / metadata / provenance blobs.
    pub derivatives: Vec<BlobRef>,
}

/// One decoded sync feed entry. Ids arrive as opaque bytes (UTF-8 nanoids / raw
/// UUIDs); the manifest and metadata blob pass through as opaque bytes.
#[derive(Debug, Clone)]
pub struct FeedEntry {
    /// The album this entry belongs to.
    pub album_id: Vec<u8>,
    /// Per-album, strictly-increasing sequence — the anti-rewind high-water mark.
    pub sync_seq: u64,
    /// The album protocol pin (`YYYY-MM-DD`) this entry conforms to.
    pub protocol_version: String,
    /// What changed.
    pub kind: ChangeKind,
    /// The asset id.
    pub asset_id: Vec<u8>,
    /// The asset's head **provenance record** as opaque canonical CBOR — the `provenance`
    /// blob's bytes, served back unchanged, carrying the signed `AssetManifest` inside it
    /// (decoded and verified by core's `apply_remote_entry`). Never re-encoded here.
    pub manifest_cbor: Vec<u8>,
    /// The encrypted metadata blob's **content address**, as its UTF-8 bytes; empty when the
    /// entry carries none (a purged tombstone, or any tombstone from a server that predates
    /// naming it). A tombstone in trash names the asset's live metadata blob, which a device
    /// that first sees the asset at its delete opens the sidecar from to adopt and restore it.
    ///
    /// An address, not the bytes: blob bytes never ride the feed. The field name predates the
    /// REST port and the type is kept so a caller's storage does not move.
    pub metadata_blob: Vec<u8>,
    /// Content addresses of the asset's blobs by role. A tombstone in trash names only its
    /// original, the blob a restore needs; a purged one names none.
    pub blobs: BlobManifest,
    /// The asset's signed derivative manifests, each the **exact** canonical CBOR of one
    /// `derivative_manifest` blob, served back unchanged (#556). Empty on a tombstone.
    ///
    /// What opens a thumbnail or preview: each names its derivative's `ciphertext_hash`,
    /// `nonce_prefix` and AMK epoch, which [`BlobManifest`] does not carry.
    /// [`crate::fetch::verify_derivative_manifests`] decodes and verifies them; hand its
    /// `accepted` list to [`crate::fetch::AssetBlobs::derivative_manifests`]. Never re-encoded
    /// here, for the reason [`Self::manifest_cbor`] is not.
    pub derivative_manifests: Vec<Vec<u8>>,
    /// Whether the original blob is finalized on the server (`awaiting-original`
    /// derived state when `false`; staged uploads).
    pub original_held: bool,
    /// Whether the server has purged the asset (#885): its retention window closed and its
    /// references are gone, so no `trash-restore` can bring it back. Only ever set on a
    /// [`ChangeKind::Deleted`] entry, and `false` from a server that predates the signal.
    ///
    /// The positive evidence of a purge. An empty [`Self::manifest_cbor`] is not: the server
    /// also serves none when it cannot produce the blob.
    pub purged: bool,
    /// When the change happened, RFC 3339, on the server's clock.
    pub changed_at: String,
}

/// The derived per-asset **original availability** — the badge a client's timeline
/// reads (staged uploads; transfer download doc, "The `awaiting-original`
/// state"). It is **always derived** from the feed's `original_held` fact, never
/// stored as a second source of truth: an asset whose original has not yet landed
/// on the server shows in the timeline immediately (LQIP, then T1 tiers as they
/// arrive) with an "original still on device" badge, and its full-resolution fetch
/// returns the transient `error.blob.pending_upload` rather than a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OriginalAvailability {
    /// The original is finalized on the server; full resolution is fetchable.
    Held,
    /// The original has not landed yet — the `awaiting-original` state. Show the
    /// badge, keep the asset listed, and re-fetch when the feed flips `original_held`.
    AwaitingOriginal,
}

impl FeedEntry {
    /// The derived [`OriginalAvailability`] badge state for this asset — a pure
    /// projection of [`original_held`](Self::original_held), so the "awaiting-original"
    /// badge is never a stored second source of truth (staged uploads).
    #[must_use]
    pub fn original_availability(&self) -> OriginalAvailability {
        if self.original_held {
            OriginalAvailability::Held
        } else {
            OriginalAvailability::AwaitingOriginal
        }
    }

    /// Whether this asset is in the derived **awaiting-original** state (its original
    /// is still on the source device). The UI shows the "original still on *device*"
    /// badge while this holds and never removes the asset's metadata or index entry.
    #[must_use]
    pub fn is_awaiting_original(&self) -> bool {
        !self.original_held
    }
}

/// A decoded page of the feed plus the cursor for the next page.
#[derive(Debug, Clone)]
pub struct SyncPage {
    /// The changes in this page, in strictly-increasing per-album `sync_seq` order.
    pub entries: Vec<FeedEntry>,
    /// The opaque cursor to pass to the next [`SyncConsumer::pull`].
    pub next_cursor: SyncCursor,
    /// Whether the server holds changes beyond this page.
    ///
    /// Answered from the owner's high-water mark rather than by fetching one more entry, so a
    /// caught-up client learns it is caught up without paying for an empty page.
    pub has_more: bool,
    /// The sync epoch of the library the page is read from.
    pub sync_epoch: u64,
}

// ─── Errors ──────────────────────────────────────────────────────────────────

/// Everything the sync consumer / reconciliation can fail with. Callers switch on
/// the typed variant (never a bare gRPC status); [`SyncError::error_code`] yields
/// the stable `error.*` catalog code where one applies.
#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    /// A feed entry's `protocol_version` is above the client's max known — the
    /// forward-version rejection. The whole page is refused with no partial apply.
    #[error(
        "feed entry protocol {entry_version} exceeds the client's max known {max_known} (album {album})"
    )]
    ForwardVersion {
        /// The offending album (lossy UTF-8 of the id bytes).
        album: String,
        /// The entry's protocol version.
        entry_version: String,
        /// The client's max known protocol version.
        max_known: String,
    },
    /// A feed entry's `sync_seq` regresses against the locally-seen high-water mark
    /// for its album — a malicious/buggy server attempting to rewind the client.
    #[error(
        "feed entry sync_seq {entry_seq} regresses against high-water {high_water} (album {album})"
    )]
    Rewind {
        /// The offending album (lossy UTF-8 of the id bytes).
        album: String,
        /// The entry's (regressing) `sync_seq`.
        entry_seq: u64,
        /// The high-water mark the client already applied for the album.
        high_water: u64,
    },
    /// A feed entry carried a `protocol_version` that is not a `YYYY-MM-DD` date.
    #[error("malformed feed entry protocol version {0:?}")]
    MalformedProtocol(String),
    /// A feed entry's `manifest_cbor`, or one of its `derivative_manifests`, is not base64.
    ///
    /// The feed is JSON and a manifest is CBOR, so the signed bytes ride base64. A body that
    /// fails to decode is a server that cannot be talked to, not an asset to quarantine.
    #[error("a feed entry's manifest is not base64: {0}")]
    MalformedManifest(String),
    /// The server moved the library to another sync epoch: it refused the cursor as one from
    /// before, or answered a page of an epoch above the one this client is in.
    ///
    /// The recovery is [`SyncState::begin_resync`] with the epoch it names, and a pull from the
    /// start.
    #[error("the library moved to sync epoch {served}")]
    StaleCursor {
        /// The epoch the server says the library is in.
        served: u64,
    },
    /// The server named a sync epoch that does not increase on the one this client holds. An
    /// epoch only rises, so this is not a rebuild: nothing is reset and nothing is applied.
    #[error("the server named sync epoch {served}, which does not follow epoch {held}")]
    EpochNotAdvanced {
        /// The epoch this client holds.
        held: u64,
        /// The epoch the server named.
        served: u64,
    },
    /// The server rejected the call (cursor invalid, forward-version, auth, …).
    /// Carries the stable `error.*` code when the server supplied one.
    #[error("sync rejected (code {code:?}): {message}")]
    Rejected {
        /// The stable `error.*` code from `x-capsule-error-code`, when present.
        code: Option<String>,
        /// The English detail message from the gRPC status.
        message: String,
    },
    /// Transport-level failure (connection, TLS, timeout, malformed metadata).
    #[error("sync transport error: {0}")]
    Transport(String),
    /// The session's auth layer failed (not authenticated, refresh rejected).
    #[error("authentication error: {0}")]
    Auth(#[from] AuthError),
}

impl SyncError {
    /// The stable `error.*` catalog code a client localizes, when one applies.
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::ForwardVersion { .. } => Some(error_codes::PROTOCOL_VERSION_UNSUPPORTED),
            Self::StaleCursor { .. } => Some(error_codes::SYNC_CURSOR_STALE),
            Self::Rejected { code, .. } => code.as_deref(),
            _ => None,
        }
    }

    /// Whether the server refused the cursor because the library's sync epoch moved: the server
    /// rebuilt its index and could not prove the numbering the cursor resumes (#697).
    ///
    /// The recovery is [`SyncState::begin_resync`] and a pull from the start. Nothing the client
    /// holds is discarded, and nothing it holds is taken back: the resync re-delivers what the
    /// server holds, each entry is judged against the head the client holds
    /// ([`continuity`]), and what the server no longer holds is for the client to re-announce.
    #[must_use]
    pub fn is_stale_cursor(&self) -> bool {
        self.error_code() == Some(error_codes::SYNC_CURSOR_STALE)
    }
}

// ─── Reconciliation state (pure) ─────────────────────────────────────────────

/// The client-side reconciliation state: the per-album `sync_seq` high-water
/// marks, the max-known protocol version, and the opaque cursor. Pure and
/// network-free — [`SyncState::apply_page`] is the whole anti-rewind /
/// forward-version contract in one testable function.
#[derive(Debug, Clone)]
pub struct SyncState {
    max_known_protocol: String,
    high_water: HashMap<Vec<u8>, u64>,
    cursor: SyncCursor,
    /// The sync epoch the cursor and the marks belong to; `None` before the first page.
    epoch: Option<u64>,
}

impl SyncState {
    /// A fresh state pinned to the client's max-known protocol version.
    #[must_use]
    pub fn new(max_known_protocol: impl Into<String>) -> Self {
        Self {
            max_known_protocol: max_known_protocol.into(),
            high_water: HashMap::new(),
            cursor: SyncCursor::start(),
            epoch: None,
        }
    }

    /// Rehydrate a state from a durably-persisted cursor and per-album high-water
    /// marks (the client's store loaded at startup), pinned to the client's
    /// current max-known protocol. The inverse of [`SyncState::cursor`] +
    /// [`SyncState::high_water_marks`]: a client persists those two after every
    /// [`apply_page`](SyncState::apply_page) and restores here on the next run so
    /// the anti-rewind high-water mark survives process restarts (the CLI's
    /// `capsule sync`). `max_known_protocol` is intentionally *not*
    /// persisted — it is the running build's own ceiling, so a client that
    /// upgraded raises it here rather than restoring a stale one.
    #[must_use]
    pub fn restore(
        max_known_protocol: impl Into<String>,
        cursor: SyncCursor,
        high_water: impl IntoIterator<Item = (Vec<u8>, u64)>,
    ) -> Self {
        Self {
            max_known_protocol: max_known_protocol.into(),
            high_water: high_water.into_iter().collect(),
            cursor,
            epoch: None,
        }
    }

    /// The same state, in the sync epoch a client persisted beside its cursor.
    #[must_use]
    pub fn in_epoch(mut self, epoch: Option<u64>) -> Self {
        self.epoch = epoch;
        self
    }

    /// The sync epoch this state is in, for persistence beside the cursor.
    #[must_use]
    pub fn epoch(&self) -> Option<u64> {
        self.epoch
    }

    /// Every applied per-album high-water mark, for persistence across restarts.
    /// Pair with [`SyncState::cursor`] and reload through [`SyncState::restore`].
    pub fn high_water_marks(&self) -> impl Iterator<Item = (&[u8], u64)> {
        self.high_water
            .iter()
            .map(|(album, seq)| (album.as_slice(), *seq))
    }

    /// Start over after the server moved the library to sync epoch `served`
    /// ([`SyncError::StaleCursor`]): the cursor goes back to the start and every high-water mark
    /// is dropped.
    ///
    /// The marks go too, unlike a `--force` re-drain, because the rebuilt numbering may sit
    /// below them, and a floor the server can no longer honour would refuse every entry as a
    /// rewind. What stops the server taking back an asset while they are gone is the head the
    /// client holds for it ([`continuity`]), which no epoch resets.
    ///
    /// # Errors
    ///
    /// [`SyncError::EpochNotAdvanced`] when `served` is not above the epoch held: the state is
    /// left as it is.
    pub fn begin_resync(&mut self, served: u64) -> Result<(), SyncError> {
        let held = self.epoch.unwrap_or(0);
        if served <= held {
            tracing::warn!(
                held,
                served,
                "a resync to an epoch that does not increase was refused"
            );
            return Err(SyncError::EpochNotAdvanced { held, served });
        }
        tracing::info!(
            albums = self.high_water.len(),
            held,
            served,
            "the server moved this library to a new sync epoch; resyncing from the start"
        );
        self.high_water.clear();
        self.cursor = SyncCursor::start();
        self.epoch = Some(served);
        Ok(())
    }

    /// The cursor to hand to the next pull (round-tripped verbatim).
    #[must_use]
    pub fn cursor(&self) -> &SyncCursor {
        &self.cursor
    }

    /// The applied per-album high-water mark, if the album has been seen.
    #[must_use]
    pub fn high_water(&self, album_id: &[u8]) -> Option<u64> {
        self.high_water.get(album_id).copied()
    }

    /// Validate and apply a page: check every entry (forward-version, then
    /// per-album `sync_seq` monotonicity against the high-water mark) **before**
    /// mutating any state, then advance the high-water marks and the cursor.
    ///
    /// On any rejection nothing is applied — no high-water mark moves and the
    /// cursor does not advance — so a poisoned page can never partially land.
    #[instrument(skip(self, page), fields(entries = page.entries.len()))]
    pub fn apply_page(&mut self, page: &SyncPage) -> Result<(), SyncError> {
        self.validate(page)?;
        for entry in &page.entries {
            let slot = self.high_water.entry(entry.album_id.clone()).or_insert(0);
            *slot = (*slot).max(entry.sync_seq);
        }
        self.epoch = Some(page.sync_epoch);
        self.cursor = page.next_cursor.clone();
        tracing::debug!(
            entries = page.entries.len(),
            "sync page applied; high-water marks advanced"
        );
        Ok(())
    }

    /// The full validation pass, sharing nothing with the apply pass so a failure
    /// leaves `self` untouched.
    fn validate(&self, page: &SyncPage) -> Result<(), SyncError> {
        // A page belongs to the epoch the marks belong to. Another one is either a rebuild this
        // client has not resynced for, or no rebuild at all.
        match self.epoch {
            Some(held) if page.sync_epoch > held => {
                return Err(SyncError::StaleCursor {
                    served: page.sync_epoch,
                });
            }
            Some(held) if page.sync_epoch < held => {
                return Err(SyncError::EpochNotAdvanced {
                    held,
                    served: page.sync_epoch,
                });
            }
            _ => {}
        }
        // Per-album working floor: the max of the persisted high-water mark and the
        // highest seq seen earlier in this page (enforces strictly-increasing
        // within the page too).
        let mut seen: HashMap<&[u8], u64> = HashMap::new();
        for entry in &page.entries {
            if !is_protocol_date(&entry.protocol_version) {
                return Err(SyncError::MalformedProtocol(entry.protocol_version.clone()));
            }
            // Forward-version: refuse any entry beyond the client's max known.
            if entry.protocol_version.as_str() > self.max_known_protocol.as_str() {
                return Err(SyncError::ForwardVersion {
                    album: lossy(&entry.album_id),
                    entry_version: entry.protocol_version.clone(),
                    max_known: self.max_known_protocol.clone(),
                });
            }
            // Rewind: the sequence must strictly exceed the album's floor.
            let floor = seen
                .get(entry.album_id.as_slice())
                .copied()
                .or_else(|| self.high_water.get(&entry.album_id).copied());
            if let Some(hw) = floor
                && entry.sync_seq <= hw
            {
                return Err(SyncError::Rewind {
                    album: lossy(&entry.album_id),
                    entry_seq: entry.sync_seq,
                    high_water: hw,
                });
            }
            seen.insert(entry.album_id.as_slice(), entry.sync_seq);
        }
        Ok(())
    }
}

// ─── Continuity across a resync (pure) ───────────────────────────────────────

/// What a client holds for one asset, as far as a resync is judged by it: the chain head and
/// whether that head deleted the asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldHead {
    /// The SHA-256 of the head's provenance record, as the feed served it.
    pub hash: capsule_core::crypto::hash::Hash32,
    /// Whether the asset is deleted here.
    pub deleted: bool,
}

/// How an entry of a resync stands to the head a client holds for its asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Continuity {
    /// Nothing is held for the asset: the entry applies.
    New,
    /// The entry is the held head, deleted or live as it is held: there is nothing to apply.
    Same,
    /// The entry's record names the held head as its predecessor: it applies.
    Extends,
    /// The entry is neither. It may descend from the held head through records it does not
    /// carry, which [`descends`] establishes; until then what is held stands.
    Unproven,
}

/// The chain head `entry` serves: its record's hash, when the record decodes and is one of the
/// asset the entry names.
#[must_use]
pub fn served_head(entry: &FeedEntry) -> Option<capsule_core::crypto::hash::Hash32> {
    let record =
        capsule_core::crypto::provenance::ProvenanceRecord::decode(&entry.manifest_cbor).ok()?;
    let named = String::from_utf8_lossy(&entry.asset_id);
    (named == record.asset_id.to_string() || entry.asset_id == record.asset_id.as_bytes())
        .then(|| capsule_core::crypto::hash::hash_bytes(&entry.manifest_cbor))
}

/// Judge one entry of a resync against what is held for its asset.
///
/// The server's word that the numbering was rebuilt resets the marks, so during a resync they
/// order nothing. The chain does: every record names its predecessor, so an entry is newer than
/// what is held exactly when it descends from it, whatever number it was given. A purge carries
/// no record; it ends an asset already deleted here and takes back nothing else.
#[must_use]
pub fn continuity(held: Option<&HeldHead>, entry: &FeedEntry) -> Continuity {
    let Some(held) = held else {
        return Continuity::New;
    };
    let Some(served) = served_head(entry) else {
        let purges = entry.kind == ChangeKind::Deleted && entry.purged && held.deleted;
        return if purges {
            Continuity::Extends
        } else {
            Continuity::Unproven
        };
    };
    if served == held.hash {
        // A delete can land with no record of its own, so the head alone does not say that the
        // asset is live: one entry's word for that is not a restore.
        return if (entry.kind == ChangeKind::Deleted) == held.deleted {
            Continuity::Same
        } else {
            Continuity::Unproven
        };
    }
    match prior_of(&entry.manifest_cbor, "head") {
        Ok(Some(prior)) if prior == held.hash => Continuity::Extends,
        _ => Continuity::Unproven,
    }
}

/// Whether `entry` descends from `held` through records it does not carry: its chain, walked back
/// through `source` ([`fetch_history`]), holds the held head.
///
/// `false` for a chain that cannot be walked: what is not proven to be newer does not replace
/// what is held.
pub async fn descends<B, S, C>(
    fetcher: &crate::fetch::RangedFetcher<S, C>,
    source: &B,
    held: &HeldHead,
    entry: &FeedEntry,
) -> bool
where
    B: crate::fetch::BlobSource,
    S: Sleeper,
    C: crate::net::MonotonicClock,
{
    if served_head(entry).is_none() {
        return false;
    }
    match fetch_history(fetcher, source, &entry.manifest_cbor).await {
        Ok(history) => history
            .iter()
            .any(|record| capsule_core::crypto::hash::hash_bytes(record) == held.hash),
        Err(error) => {
            tracing::warn!(asset = %lossy(&entry.asset_id), %error, "a resynced entry's chain could not be walked; what is held stands");
            false
        }
    }
}

// ─── REST consumer ───────────────────────────────────────────────────────────

/// How the feed's `Authorization` header is populated. Closed on purpose, mirroring the upload
/// client: either the SDK session (pre-flight refresh, single-flight coalescing, and one
/// refresh-and-retry on a `401`) or a fixed bearer for tests and callers that already hold a
/// live token.
#[derive(Clone)]
enum SyncAuth {
    Session(Session),
    /// A fixed token, held by the client itself. The variant carries nothing because there is
    /// nothing left to do with it: the credential is already registered on the generated client,
    /// and what this arm decides is that a `401` is **final** — a static token cannot be
    /// refreshed, so retrying would only ask the same question twice.
    Static,
    /// A federation capability, held by the client like [`Self::Static`], whose every request
    /// also carries the puller's request signature. Its `401` is final for the same reason.
    Signed {
        token: Arc<str>,
        signer: Arc<dyn RequestSigner>,
    },
}

/// The path the feed is signed over: the operation's own, whatever prefix the base URL has,
/// because the issuer verifies against the path it routes (design/federation/index.md, `path`).
const FEED_PATH: &str = "/v1/sync";

/// The sync consumer, over the **generated REST client**.
///
/// It used to drive `capsule.sync.v1.SyncService` over tonic. The feed is `GET /v1/sync` now and
/// is a generated operation like every other, which removes the SDK's second transport and, with
/// it, the second place a wire contract could be described. What did **not** change is
/// everything below the transport: [`SyncState`], the anti-rewind high-water marks and the
/// forward-version rule are the same pure state machine, because none of them was ever about
/// gRPC.
#[derive(Clone)]
pub struct SyncConsumer {
    client: rest::Client,
    auth: SyncAuth,
}

impl SyncConsumer {
    /// A consumer for the API at `base_url`, authorizing through an SDK [`Session`] — the
    /// sanctioned production path.
    ///
    /// # Errors
    ///
    /// [`SyncError::Transport`] when `base_url` is not a URL the client can hang paths off.
    pub fn with_session(base_url: &str, session: Session) -> Result<Self, SyncError> {
        Ok(Self {
            client: build_client(base_url, bearer_provider(session.clone()))?,
            auth: SyncAuth::Session(session),
        })
    }

    /// A consumer over a fixed bearer token (tests; callers holding a live token).
    ///
    /// # Errors
    ///
    /// [`SyncError::Transport`] when `base_url` is not a URL the client can hang paths off.
    pub fn with_static_token(base_url: &str, token: impl Into<String>) -> Result<Self, SyncError> {
        let token = token.into();
        Ok(Self {
            client: build_client(base_url, Bearer::Token(token))?,
            auth: SyncAuth::Static,
        })
    }

    /// A consumer presenting a federation capability `token`, each request signed by `signer` —
    /// the puller's key, which the home server pinned for the peer the capability names.
    ///
    /// # Errors
    ///
    /// [`SyncError::Transport`] when `base_url` is not a URL the client can hang paths off.
    pub fn with_signed_capability(
        base_url: &str,
        token: impl Into<String>,
        signer: Arc<dyn RequestSigner>,
    ) -> Result<Self, SyncError> {
        let token: String = token.into();
        Ok(Self {
            client: build_client(base_url, Bearer::Token(token.clone()))?,
            auth: SyncAuth::Signed {
                token: token.into(),
                signer,
            },
        })
    }

    /// Pull one page after `cursor`.
    ///
    /// On a `401` under a session, refreshes once and retries — the reactive half of the session
    /// contract, which the pre-flight refresh cannot cover when a token is revoked mid-flight.
    /// A `503` or a transport failure rides the shared retry engine's `interactive` class: short
    /// timeout, at most two retries, then a visible failure — no configuration hot-loops.
    #[instrument(skip(self, cursor), fields(page_size, entries))]
    pub async fn pull(&self, cursor: &SyncCursor, page_size: u32) -> Result<SyncPage, SyncError> {
        self.pull_scoped(cursor, page_size, None).await
    }

    /// The body both [`Self::pull`] and [`Self::pull_album`] run: one album or the whole feed.
    async fn pull_scoped(
        &self,
        cursor: &SyncCursor,
        page_size: u32,
        album_id: Option<&str>,
    ) -> Result<SyncPage, SyncError> {
        let mut engine: RetryEngine = RetryClass::Interactive.engine();
        let mut page_size = page_size;
        let response = loop {
            match self
                .call(cursor, page_size, album_id, self.signature()?)
                .await
            {
                Ok(page) => break page,
                Err(error) if is_unauthenticated(&error) => match &self.auth {
                    SyncAuth::Session(session) => {
                        tracing::info!("the feed answered 401; refreshing once and retrying");
                        session.refresh().await?;
                        break self
                            .call(cursor, page_size, album_id, None)
                            .await
                            .map_err(map_error)?;
                    }
                    SyncAuth::Static | SyncAuth::Signed { .. } => return Err(map_error(error)),
                },
                // A page of large manifests may pass the cap on an answer. Asked for again as it was,
                // it would be cut again and the feed would never move, so fewer entries are.
                Err(rest::Error::Protocol(error))
                    if page_size > 1 && crate::net::ceiling::is_over(&error) =>
                {
                    page_size /= 2;
                    tracing::info!(
                        page_size,
                        "a feed page passed the cap; asking for a shorter one"
                    );
                }
                Err(error) if is_transient(&error) => match engine.next_backoff(None) {
                    RetryDecision::GiveUp => {
                        tracing::info!("the feed is unavailable; retry budget spent");
                        return Err(map_error(error));
                    }
                    RetryDecision::Retry { after } => {
                        tracing::debug!(?after, "the feed is unavailable; backing off");
                        TokioSleeper.sleep(after).await;
                    }
                },
                Err(error) => return Err(map_error(error)),
            }
        };
        let page = decode_page(response)?;
        tracing::Span::current().record("entries", page.entries.len());
        Ok(page)
    }

    /// The request signature for one attempt at the feed, when this consumer presents a
    /// capability.
    ///
    /// Made per attempt, retries included, so each carries a fresh nonce: the home server
    /// accepts each signature once.
    fn signature(&self) -> Result<Option<String>, SyncError> {
        match &self.auth {
            SyncAuth::Signed { token, signer } => {
                crate::federation::request_signature(signer.as_ref(), "GET", FEED_PATH, token)
                    .map(Some)
                    .map_err(|error| {
                        tracing::error!(%error, "a federated feed request could not be signed");
                        SyncError::Transport(error)
                    })
            }
            SyncAuth::Session(_) | SyncAuth::Static => Ok(None),
        }
    }

    /// Pull one page of **one album** after `cursor`.
    ///
    /// The album arm of the same operation: an account reads it as the album's
    /// owner or a member of its current roster, and a federated peer reads it under a capability
    /// whose audience is that album. Same retry and same refresh-once behaviour as
    /// [`Self::pull`]; the only difference is the parameter, because the *server* is where the
    /// two arms differ and the client has one feed.
    ///
    /// # Errors
    ///
    /// As [`Self::pull`], plus the album refusals the server renders — a peer's revoked or
    /// out-of-audience capability among them.
    #[instrument(skip(self, cursor), fields(page_size, entries))]
    pub async fn pull_album(
        &self,
        cursor: &SyncCursor,
        page_size: u32,
        album_id: &str,
    ) -> Result<SyncPage, SyncError> {
        self.pull_scoped(cursor, page_size, Some(album_id)).await
    }

    /// Pull the next page for `state` (using its stored cursor), validate and apply it, and
    /// return it. The one call that ties the opaque-cursor round-trip to the anti-rewind layer.
    #[instrument(skip(self, state), fields(page_size))]
    pub async fn pull_into(
        &self,
        state: &mut SyncState,
        page_size: u32,
    ) -> Result<SyncPage, SyncError> {
        let cursor = state.cursor().clone();
        let page = self.pull(&cursor, page_size).await?;
        state.apply_page(&page)?;
        Ok(page)
    }

    #[allow(
        clippy::result_large_err,
        reason = "the error type is the generated client's"
    )]
    async fn call(
        &self,
        cursor: &SyncCursor,
        page_size: u32,
        album_id: Option<&str>,
        signature: Option<String>,
    ) -> Result<rest::types::SyncPageResponse, rest::Error<rest::SyncFeedError>> {
        let params = rest::SyncFeedParams {
            x_capsule_request_signature: signature,
            // Absent is the caller's own feed; present is one album's page.
            album_id: album_id.map(str::to_owned),
            // The cursor is round-tripped verbatim. Empty means "from the beginning", which the
            // server spells as an absent parameter rather than an empty one.
            cursor: cursor
                .as_text()
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            page_size: Some(page_size),
            // The suite and the sidecar schema are validated when present and a feed pull has
            // no use for either; the suite already rides the transport's default headers.
            //
            // The protocol date is a required parameter of every gated operation in the
            // document, so the generated `…ParamsRequired` asks for it; the value is the build's
            // own, the same one the transport's default header carries.
            ..rest::SyncFeedParams::from(rest::SyncFeedParamsRequired {
                x_capsule_protocol: capsule_core::crypto::primitives::PROTOCOL_VERSION.into(),
            })
        };
        Ok(self.client.sync_feed(params).await?.into_inner())
    }
}

/// A generated client for `base_url` carrying `credential` under the bearer scheme.
fn build_client(base_url: &str, credential: Bearer) -> Result<rest::Client, SyncError> {
    // The SDK's one HTTP client, so the feed pull carries the protocol handshake.
    let http = crate::net::trust::http_client_for(base_url)
        .map_err(|error| SyncError::Transport(error.to_string()))?;
    let client = crate::client::negotiated_client(http, base_url).map_err(SyncError::Transport)?;
    Ok(credential.attach(client))
}

/// A credential that pulls a fresh access token from `session` on every request.
fn bearer_provider(session: Session) -> Bearer {
    let provider: rest::TokenProvider = Arc::new(move || {
        let session = session.clone();
        Box::pin(async move {
            session
                .bearer()
                .await
                .map_err(|error| rest::AuthError::new(error.to_string()))
        })
    });
    Bearer::Provider(provider)
}

/// Whether the feed refused the credential.
fn is_unauthenticated(error: &rest::Error<rest::SyncFeedError>) -> bool {
    matches!(
        error,
        rest::Error::Api(response) if matches!(response.inner(), rest::SyncFeedError::Status401(_))
    )
}

/// Whether the failure is one worth backing off and retrying.
///
/// A `500` is included deliberately: the feed's only `500` is *"a collaborator could not
/// answer"*, which is exactly the transient the retry engine exists for. A `400` (bad cursor) or
/// a `403` (wrong credential kind) is not — retrying either changes nothing.
fn is_transient(error: &rest::Error<rest::SyncFeedError>) -> bool {
    match error {
        rest::Error::Transport(_)
        | rest::Error::Timeout(_)
        // A connection that gave out partway through the page.
        | rest::Error::InterruptedBody(_) => true,
        // An answer that is not HTTP is retried; one that is too long would be cut again.
        rest::Error::Protocol(error) => !crate::net::ceiling::is_over(error),
        rest::Error::Api(response) => {
            matches!(response.inner(), rest::SyncFeedError::Status503(_))
        }
        _ => false,
    }
}

// ─── Wire decoding ───────────────────────────────────────────────────────────

/// Map a generated client error to a typed [`SyncError`], keeping the stable `error.*` code the
/// problem body carries (the server always sends it and always describes it).
fn map_error(error: rest::Error<rest::SyncFeedError>) -> SyncError {
    match error {
        rest::Error::Api(response) => {
            let (code, message) = match response.into_inner() {
                // The 400 includes the protocol gate's malformed-handshake answer (issue #404).
                // There is no 426 to map: the feed is a read, and a read is admitted at any
                // grammatical protocol date — the window rides the response headers instead.
                // The 429 is a federated peer's events budget: a capability puller
                // over its hour. Rejected rather than retried, because the window is an hour
                // and the interactive retry class would give up long before it turned.
                // The 409 is a cursor from before the library's sync epoch moved (#697).
                rest::SyncFeedError::Status409(problem) => {
                    return SyncError::StaleCursor {
                        // Zero follows no epoch: an answer that names none resets nothing.
                        served: problem.sync_epoch.unwrap_or(0),
                    };
                }
                rest::SyncFeedError::Status400(problem)
                | rest::SyncFeedError::Status401(problem)
                | rest::SyncFeedError::Status403(problem)
                // Answered only to a client that refuses every coding and the plain answer too.
                | rest::SyncFeedError::Status406(problem)
                | rest::SyncFeedError::Status429(problem)
                | rest::SyncFeedError::Status503(problem) => (
                    Some(problem.code.clone()),
                    problem.detail.clone().unwrap_or_default(),
                ),
                // The body-size backstop.
                rest::SyncFeedError::Status413(problem) => (
                    Some(problem.code.clone()),
                    "the request was too large".into(),
                ),
            };
            SyncError::Rejected { code, message }
        }
        other => SyncError::Transport(other.to_string()),
    }
}

fn decode_page(page: rest::types::SyncPageResponse) -> Result<SyncPage, SyncError> {
    let entries = page
        .entries
        .into_iter()
        .map(decode_entry)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(SyncPage {
        entries,
        next_cursor: SyncCursor::from_bytes(page.next_cursor.into_bytes()),
        has_more: page.has_more,
        // Absent is the epoch every library starts in.
        sync_epoch: page.sync_epoch.unwrap_or(0),
    })
}

fn decode_entry(entry: rest::types::SyncEntry) -> Result<FeedEntry, SyncError> {
    let kind = match entry.change {
        rest::types::WireChangeKind::Created => ChangeKind::Created,
        rest::types::WireChangeKind::Updated => ChangeKind::Updated,
        rest::types::WireChangeKind::Deleted => ChangeKind::Deleted,
    };
    // Base64, because the manifest is CBOR and the feed is JSON. Decoded here so a caller holds
    // the *exact* signed bytes `verify_asset` needs — re-encoding them anywhere would be the
    // corruption that carrying the signed bytes verbatim exists to prevent.
    let manifest_cbor = match entry.manifest_cbor.as_option() {
        Some(encoded) => BASE64
            .decode(encoded)
            .map_err(|error| SyncError::MalformedManifest(error.to_string()))?,
        None => Vec::new(),
    };
    // Optional on the wire: a server that predates the field sends no key, which is an asset
    // with no manifests to hand over rather than a malformed entry.
    let derivative_manifests = entry
        .derivative_manifests
        .iter()
        .flatten()
        .map(|encoded| {
            BASE64
                .decode(encoded)
                .map_err(|error| SyncError::MalformedManifest(error.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(FeedEntry {
        album_id: entry.album_id.into_bytes(),
        sync_seq: entry.sync_seq,
        protocol_version: entry.protocol_version,
        kind,
        asset_id: entry.asset_id.into_bytes(),
        manifest_cbor,
        metadata_blob: entry
            .metadata_blob
            .into_option()
            .unwrap_or_default()
            .into_bytes(),
        blobs: decode_blobs(entry.blobs),
        derivative_manifests,
        original_held: entry.original_held,
        // Optional on the wire: a server that predates the signal sends no key, and that is no
        // purge. A signal on anything but a tombstone is not one either.
        purged: kind == ChangeKind::Deleted && entry.purged.unwrap_or(false),
        changed_at: entry.changed_at,
    })
}

/// Split the feed's flat blob list into the by-role shape a caller reads.
///
/// The wire carries one list because the server has no reason to group it; the SDK groups it
/// because every caller asks "is there an original" first.
fn decode_blobs(blobs: Vec<rest::types::SyncBlobRef>) -> BlobManifest {
    let mut manifest = BlobManifest::default();
    for blob in blobs {
        let reference = BlobRef {
            ciphertext_hash: blob.hash,
            role: role_str(&blob.role).to_owned(),
            size: blob.size,
        };
        if matches!(blob.role, rest::types::WireBlobRole::Original) {
            manifest.original = Some(reference);
        } else {
            manifest.derivatives.push(reference);
        }
    }
    manifest
}

/// The wire token for a blob role.
fn role_str(role: &rest::types::WireBlobRole) -> &'static str {
    match role {
        rest::types::WireBlobRole::Original => "original",
        rest::types::WireBlobRole::Metadata => "metadata",
        rest::types::WireBlobRole::Derivative => "derivative",
        rest::types::WireBlobRole::Provenance => "provenance",
        rest::types::WireBlobRole::Backup => "backup",
        // The server never lists this role in `blobs` — the manifests ride the entry's own
        // `derivative_manifests` — but the wire enum is shared with the upload body, so the
        // arm exists and spells the token the server would.
        rest::types::WireBlobRole::DerivativeManifest => "derivative_manifest",
    }
}

// ─── Provenance history ──────────────────────────────────────────────────────

/// The most records [`fetch_history`] walks back from a head: a chain longer than this is
/// refused ([`HistoryError::TooLong`]) rather than held in memory without bound. Every record of
/// a chain is one lifecycle write of one asset, so a real chain is far shorter.
pub const MAX_HISTORY_RECORDS: usize = 4096;

/// The largest provenance record [`fetch_history`] accepts (1 MiB). A record is a signed
/// manifest and its chain link, a few KiB; anything past this is not one.
pub const MAX_RECORD_BYTES: u64 = 1024 * 1024;

/// Why an asset's earlier provenance records could not be fetched, or the blobs its adoption
/// needs could not be named from them ([`history_sources`]). Nothing is verified here —
/// [`Workspace::adopt_remote_history`](capsule_library::lifecycle::Workspace::adopt_remote_history)
/// does that — so each variant is a fact about the walk, not a verdict on the chain.
#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    /// A record does not decode, so the link to the record before it cannot be read. `hash` is
    /// the record's address, or `head` for the record the walk started from.
    #[error("the provenance record {hash} does not decode: {detail}")]
    Malformed {
        /// The record's content address, or `head`.
        hash: String,
        /// English detail (developer/log message).
        detail: String,
    },
    /// The record a link names could not be fetched: the server refused it (an asset the caller
    /// may not read, a deleted one past its retention window, or a purged one), it did not hash
    /// to its address, or the transport failed.
    #[error("fetching the provenance record {hash} failed: {source}")]
    Fetch {
        /// The content address the link names.
        hash: String,
        /// Why the fetch failed.
        #[source]
        source: crate::fetch::FetchError,
    },
    /// The chain is longer than [`MAX_HISTORY_RECORDS`].
    #[error("the provenance chain is longer than {limit} records")]
    TooLong {
        /// The bound, [`MAX_HISTORY_RECORDS`].
        limit: usize,
    },
    /// Neither the head nor any record of its history binds a metadata blob, so there is no live
    /// metadata blob to name. A chain starts at a `create`, which binds one, so a history that
    /// reaches its create never answers this.
    #[error("no record of the chain binds a metadata blob")]
    Unbound,
}

/// The blobs adopting an asset from its fetched history needs beyond its records, by content
/// address: what [`history_sources`] reads off a head and the records before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySources {
    /// The asset's live metadata blob: the head's own when it binds one, else the newest record
    /// of the history that binds one.
    pub metadata_blob_hash: capsule_core::crypto::hash::Hash32,
    /// The original the head commits to (its `ciphertext_hash`).
    pub original_hash: capsule_core::crypto::hash::Hash32,
    /// The original's exact ciphertext length, from the head's `plaintext_size`.
    pub original_size: u64,
}

/// Name the live metadata blob and the original an asset's adoption needs, from its head record
/// (a feed entry's `manifest_cbor`) and the records before it ([`fetch_history`]'s answer).
///
/// This is how a device that first sees an asset at its `delete` on an album page, which names
/// no byte reference on a tombstone, finds what to fetch: the delete binds no metadata blob, so
/// the live one is the newest record of the history that binds one, and the delete still commits
/// to the asset's original. Both are served by the blob route to the asset's readers until its
/// retention window closes. A head that binds a metadata blob names its own, so an entry that
/// names one agrees with this.
///
/// Nothing is trusted for being read here: the adoption binds the metadata blob to the record
/// that names it and the original to the head's content address, so a wrong answer is refused
/// there, never adopted.
///
/// # Errors
///
/// [`HistoryError::Malformed`] when the head or a history record does not decode (`hash` is
/// `head` or the record's position), and [`HistoryError::Unbound`] when no record binds a
/// metadata blob.
#[instrument(skip_all, fields(head_bytes = head_record.len(), records = history.len()))]
pub fn history_sources(
    head_record: &[u8],
    history: &[Vec<u8>],
) -> Result<HistorySources, HistoryError> {
    use capsule_core::crypto::provenance::ProvenanceRecord;

    let decode = |bytes: &[u8], at: String| {
        ProvenanceRecord::decode(bytes).map_err(|error| HistoryError::Malformed {
            hash: at,
            detail: error.to_string(),
        })
    };
    let head = decode(head_record, "head".to_owned())?;
    let mut metadata_blob_hash = head.manifest.core.metadata_blob_hash;
    for (position, bytes) in history.iter().enumerate().rev() {
        if metadata_blob_hash.is_some() {
            break;
        }
        let record = decode(bytes, format!("history[{position}]"))?;
        if record.manifest.core.action.binds_metadata_blob() {
            metadata_blob_hash = record.manifest.core.metadata_blob_hash;
        }
    }
    let Some(metadata_blob_hash) = metadata_blob_hash else {
        tracing::warn!(
            records = history.len(),
            "sync-history: no record of the chain binds a metadata blob"
        );
        return Err(HistoryError::Unbound);
    };
    let sources = HistorySources {
        metadata_blob_hash,
        original_hash: head.manifest.core.ciphertext_hash,
        original_size: capsule_core::crypto::encryption::ciphertext_len(
            head.manifest.core.plaintext_size,
        ),
    };
    tracing::debug!(
        metadata = %sources.metadata_blob_hash.to_hex(),
        original = %sources.original_hash.to_hex(),
        original_size = sources.original_size,
        action = ?head.manifest.core.action,
        "sync-history: the blobs an adoption needs were named from the chain"
    );
    Ok(sources)
}

/// Whether the retention window of the `delete` that is `head_record` (a feed entry's
/// `manifest_cbor`) had closed at `at`: `at` is at or after the `retention_until` signed into
/// it, the instant from which the server refuses a `trash-restore` and stops serving the asset's
/// records and bytes to its readers.
///
/// A device that first sees an asset at an album page's tombstone reads this before it fetches
/// the asset's history: a closed window means the fetch is refused, and there is nothing left to
/// adopt or restore. A record that is not a `delete`, or a `delete` whose `retention_until` is
/// absent or unreadable, has no closed window (`false`), as the trash judges one: a guessed
/// deadline could only ever lose data.
///
/// # Errors
///
/// [`HistoryError::Malformed`] (`hash` is `head`) when `head_record` does not decode.
#[instrument(skip_all, fields(head_bytes = head_record.len(), %at))]
pub fn retention_closed(head_record: &[u8], at: jiff::Timestamp) -> Result<bool, HistoryError> {
    use capsule_core::crypto::provenance::{Action, ProvenanceRecord};

    let head = ProvenanceRecord::decode(head_record).map_err(|error| HistoryError::Malformed {
        hash: "head".to_owned(),
        detail: error.to_string(),
    })?;
    let core = &head.manifest.core;
    if core.action != Action::Delete {
        tracing::trace!(action = ?core.action, "sync-retention: not a delete; no window");
        return Ok(false);
    }
    let Some(until) = core.retention_until.as_deref() else {
        tracing::debug!(asset_id = %core.file_id, "sync-retention: the delete signs no retention_until; the window is open");
        return Ok(false);
    };
    let until = match until.parse::<jiff::Timestamp>() {
        Ok(until) => until,
        Err(error) => {
            tracing::warn!(asset_id = %core.file_id, retention_until = %until, %error, "sync-retention: unreadable retention_until; treating the window as open");
            return Ok(false);
        }
    };
    let closed = at >= until;
    tracing::debug!(asset_id = %core.file_id, %until, closed, "sync-retention: the delete's window judged");
    Ok(closed)
}

/// Walk an asset's provenance chain back from `head_record` (the `manifest_cbor` a feed entry
/// carries) to its `create`, fetching each record the one after it names by
/// `prior_provenance_hash` through `source` (`GET /v1/blob/{hash}`, where the server keeps an
/// asset's superseded records under the live record's read authority).
///
/// Returns the records **before** the head, oldest first, each the exact bytes the server
/// holds, verified against its content address by the fetch: what
/// [`Workspace::adopt_remote_history`](capsule_library::lifecycle::Workspace::adopt_remote_history)
/// takes. A head that is its asset's `create` has no history, and the walk fetches nothing.
///
/// Nothing is trusted for being fetched: the walk only follows links, and the chain is verified
/// record by record when it is adopted.
///
/// # Errors
///
/// [`HistoryError`]; the walk stops at the first record it cannot fetch or decode.
#[instrument(skip_all, fields(head_bytes = head_record.len()))]
pub async fn fetch_history<B, S, C>(
    fetcher: &crate::fetch::RangedFetcher<S, C>,
    source: &B,
    head_record: &[u8],
) -> Result<Vec<Vec<u8>>, HistoryError>
where
    B: crate::fetch::BlobSource,
    S: Sleeper,
    C: crate::net::MonotonicClock,
{
    let mut prior = prior_of(head_record, "head")?;
    let mut history = Vec::new();
    while let Some(link) = prior {
        if history.len() == MAX_HISTORY_RECORDS {
            tracing::warn!(
                limit = MAX_HISTORY_RECORDS,
                "sync-history: the chain is longer than the walk's bound"
            );
            return Err(HistoryError::TooLong {
                limit: MAX_HISTORY_RECORDS,
            });
        }
        let hash = link.to_hex();
        let record = fetcher
            .fetch_unsized(source, &hash, MAX_RECORD_BYTES)
            .await
            .map_err(|source| {
                tracing::warn!(%hash, error = %source, "sync-history: an earlier record could not be fetched");
                HistoryError::Fetch {
                    hash: hash.clone(),
                    source,
                }
            })?;
        prior = prior_of(&record, &hash)?;
        tracing::debug!(%hash, bytes = record.len(), at_create = prior.is_none(), "sync-history: an earlier record fetched");
        history.push(record);
    }
    history.reverse();
    tracing::info!(
        records = history.len(),
        "sync-history: the chain was walked back to its create"
    );
    Ok(history)
}

/// The `prior_provenance_hash` of the record `bytes`, read off its decode.
fn prior_of(
    bytes: &[u8],
    hash: &str,
) -> Result<Option<capsule_core::crypto::hash::Hash32>, HistoryError> {
    capsule_core::crypto::provenance::ProvenanceRecord::decode(bytes)
        .map(|record| record.prior_provenance_hash)
        .map_err(|error| HistoryError::Malformed {
            hash: hash.to_owned(),
            detail: error.to_string(),
        })
}

/// Lossy UTF-8 of an id byte string, for error display only.
fn lossy(id: &[u8]) -> String {
    String::from_utf8_lossy(id).into_owned()
}

/// True if `v` is a well-formed `YYYY-MM-DD` date (the only grammar
/// `protocol_version` accepts). Lexicographic comparison of valid values equals
/// chronological order — mirrors `capsule_core::validation::protocol`'s server-side
/// gate on the client side.
fn is_protocol_date(v: &str) -> bool {
    let b = v.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..].iter().all(u8::is_ascii_digit)
}

#[cfg(test)]
mod tests;

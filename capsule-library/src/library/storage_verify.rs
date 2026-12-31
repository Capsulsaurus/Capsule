//! The verify-before-destroy gate — client half of storage verification (SSoT:
//! [Transfer — Durability](https://docs/design/transfer/durability/)).
//!
//! Before any post-write local cleanup of irreplaceable bytes (releasing a device-owned
//! original, deleting a Move-import source, a streaming-mode release), a client requires
//! all of: `verify_asset` accepts the asset (crypto validity, decided offline), the server's
//! `POST /storage/verify` verdict is `durable` for exactly the blobs the client declared, a
//! custody receipt verifies for each of them, and that same verdict re-read their bytes and
//! found them intact. [`release_blobs`] is what a client declares, [`ReleaseGate`] the one
//! decision those call sites consume; the server's facts come through the
//! [`StorageVerifier`] seam.

use std::fs;
use std::path::Path;

use capsule_core::cbor;
use capsule_core::crypto::encryption::ciphertext_len;
use capsule_core::crypto::hash::{Hash32, hash_bytes};
/// A blob's role within an asset, as the storage-verification endpoint reports it.
///
/// Defined in [`capsule_core::crypto::receipts`] and re-exported here, because a custody receipt's
/// `blob_role` is written from the same enum and the issuer and the verifier must not each
/// have their own. This path is the one the transfer durability doc names, so it
/// stays.
pub use capsule_core::crypto::receipts::BlobRole;
use capsule_core::crypto::receipts::ReceiptExpectations;
use uuid::Uuid;

use crate::db::DatabaseDriver;
use crate::lifecycle::AssetState;

/// The server's key-free per-blob verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobVerdict {
    /// The content address the client declared it relies on.
    pub hash: Hash32,
    /// The blob's role on the asset.
    pub role: BlobRole,
    /// Present in the blob store at its content address (`stat`), not merely in-flight.
    pub stored: bool,
    /// Referenced by a committed, `uploaded = true` index row.
    pub indexed: bool,
    /// Refcount > 0, not mid-GC (`collectable_since`), not quarantined.
    pub retrievable: bool,
    /// What re-reading and re-hashing the stored bytes found, when the server did so for this
    /// answer. `None` is "nobody looked", never "fine".
    pub deep: Option<DeepResult>,
}

/// What a deep check of one blob found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeepResult {
    /// The stored bytes, re-read, hash to their address.
    Intact,
    /// They do not.
    Corrupt,
    /// The server did not re-read them: the account's budget is spent for now.
    RateLimited,
    /// A result this build does not know. It confirms nothing.
    Unknown,
}

impl DeepResult {
    /// The result a server names `name` on the wire.
    #[must_use]
    pub fn from_wire(name: &str) -> Self {
        match name {
            "intact" => Self::Intact,
            "corrupt" => Self::Corrupt,
            "rate_limited" => Self::RateLimited,
            _ => Self::Unknown,
        }
    }
}

impl BlobVerdict {
    /// One blob's contribution to durability: all three independent facts hold.
    pub fn safely_stored(&self) -> bool {
        self.stored && self.indexed && self.retrievable
    }
}

/// The per-asset verdict from `POST /storage/verify`. `durable` attests **this home
/// server's** storage only — never replicas or peers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageVerdict {
    /// The asset the verdict is for.
    pub asset_id: Uuid,
    /// Server-computed: every required blob is stored ∧ indexed ∧ retrievable.
    pub durable: bool,
    /// Per-blob detail, one entry per hash the client declared.
    pub blobs: Vec<BlobVerdict>,
    /// The server's trusted clock at verification (RFC 3339, like `received_at`).
    pub checked_at: String,
}

impl StorageVerdict {
    /// Whether this verdict says the server durably holds every blob in `declared`.
    ///
    /// The aggregate must say so, the per-blob detail must answer for exactly the declared
    /// blobs in the order they were declared, and each of them must re-check as safely stored:
    /// a verdict that leaves a declared blob out has not confirmed it, whatever its aggregate
    /// claims. Declaring nothing confirms nothing.
    #[must_use]
    pub fn holds(&self, declared: &[Hash32]) -> bool {
        self.durable
            && !declared.is_empty()
            && self.blobs.len() == declared.len()
            && self
                .blobs
                .iter()
                .zip(declared)
                .all(|(blob, hash)| blob.hash == *hash && blob.safely_stored())
    }

    /// What the server's re-read of the blobs says about releasing them: `None` when it read
    /// every one back intact, otherwise why the local copy must be kept.
    fn reread_refusal(&self) -> Option<RetainReason> {
        let found = |result| self.blobs.iter().any(|blob| blob.deep == Some(result));
        if found(DeepResult::Corrupt) {
            Some(RetainReason::ServerCopyCorrupt)
        } else if self
            .blobs
            .iter()
            .all(|blob| blob.deep == Some(DeepResult::Intact))
        {
            None
        } else {
            Some(RetainReason::NotReread)
        }
    }
}

/// The blobs the server must hold before `asset`'s original may be released, with what the
/// client sent for each: the original, the sealed metadata blob when the head binds one, and
/// the head's signed manifest. Without the manifest the server never serves the asset, so
/// holding the other two is not holding the photo.
///
/// Read off the chain **head**, so an edited asset is asked about as it now stands. The one
/// definition every release declares from.
///
/// # Panics
///
/// Never for an asset a workspace built: its chain holds at least the create.
#[must_use]
pub fn release_blobs(asset: &AssetState) -> Vec<ReceiptExpectations> {
    let head = asset
        .chain
        .records()
        .last()
        .expect("provenance chain is never empty");
    let core = &head.manifest.core;
    let mut blobs = vec![ReceiptExpectations {
        ciphertext_hash: core.ciphertext_hash,
        size: ciphertext_len(core.plaintext_size),
        role: BlobRole::Original,
        envelope_hash: None,
    }];
    if let Some(hash) = core.metadata_blob_hash {
        blobs.push(ReceiptExpectations {
            ciphertext_hash: hash,
            size: asset.metadata_blob.size(),
            role: BlobRole::Metadata,
            envelope_hash: None,
        });
    }
    // The record's address is the digest of exactly this encoding (`record_hash`), which is what
    // the server indexes it under and what its receipt names as `envelope_hash`.
    let manifest = cbor::to_canonical_vec(head).expect("a held record always encodes");
    let hash = hash_bytes(&manifest);
    blobs.push(ReceiptExpectations {
        ciphertext_hash: hash,
        size: manifest.len() as u64,
        role: BlobRole::Provenance,
        envelope_hash: Some(hash),
    });
    blobs
}

// ─── The release gate seam ────────────────────────────────────────────────────

/// A transport error fetching a verdict or receipt from the server. A gate that cannot reach a
/// definitive `durable`/receipt answer **never** destroys — the caller retains and retries.
#[derive(Debug, thiserror::Error)]
pub enum VerifierError {
    /// The `POST /storage/verify` or receipt fetch failed on the wire or server-side.
    #[error("storage verifier transport: {0}")]
    Transport(String),
    /// The verdict was reached too long ago to act on; ask again.
    #[error("the storage verdict is older than the re-verify window")]
    Expired,
}

/// The client's source of the server-side facts the gate needs: the key-free `/storage/verify`
/// verdict and whether a **verified** custody receipt is held for the write. The `capsule-sdk`
/// fills this over HTTP (`POST /storage/verify` + `GET …/receipt` verified under the pinned
/// attestation key); tests fill it with deterministic mocks. Sync by construction — the offline
/// data plane calls it; async callers resolve the futures before invoking the gate.
pub trait StorageVerifier {
    /// Fetch a fresh `/storage/verify` verdict for the asset's declared blob hashes.
    fn verify(
        &self,
        asset_id: Uuid,
        blob_hashes: &[Hash32],
    ) -> Result<StorageVerdict, VerifierError>;

    /// Whether a custody receipt covering the write is held **and verifies** under the pinned
    /// attestation key with fields matching what the client sent. `false` (not an error) means
    /// missing-or-unverified, which the gate treats as refuse-to-release.
    fn receipt_verified(
        &self,
        asset_id: Uuid,
        blob_hashes: &[Hash32],
    ) -> Result<bool, VerifierError>;
}

/// Why the gate refused to release. Every variant retains the local bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetainReason {
    /// The server's verdict was not `durable` (or a per-blob re-check disagreed, or it did not
    /// answer for every declared blob, or `verify_asset` rejected the asset).
    NotDurable,
    /// The server holds the blobs and did not re-read them for this answer, or its budget for
    /// re-reading is spent. Ask again later.
    NotReread,
    /// The server re-read a blob and its bytes are damaged. The local copy is the good one.
    ServerCopyCorrupt,
    /// The verdict was older than the re-verify window when the gate was reached.
    VerdictExpired,
    /// No verified custody receipt is held for the write (missing or unverified).
    ReceiptMissing,
    /// The verdict fetch failed on the wire — retry with backoff.
    VerifyUnavailable,
    /// The receipt fetch failed on the wire — retry with backoff.
    ReceiptUnavailable,
    /// The read-back check failed: the library copy, or the Move source itself, no longer
    /// hashes to the asset's signed original. Deleting the source could lose the only copy of
    /// those bytes, so it is kept whatever the server says.
    ReadBackMismatch,
    /// The asset of a Move source is in the trash, so the library's copy and the server's go when the
    /// trash is emptied.
    InTrash,
}

impl RetainReason {
    /// The stable name a client reports this reason under.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NotDurable => "not_durable",
            Self::NotReread => "not_reread",
            Self::ServerCopyCorrupt => "server_copy_corrupt",
            Self::VerdictExpired => "verdict_expired",
            Self::ReceiptMissing => "receipt_missing",
            Self::VerifyUnavailable => "verify_unavailable",
            Self::ReceiptUnavailable => "receipt_unavailable",
            Self::ReadBackMismatch => "read_back_mismatch",
            Self::InTrash => "in_trash",
        }
    }
}

/// The gate's decision. `Release` is returned **only** when every check passes: a durable
/// verdict that answers for each declared blob, `verify_asset`, a verified receipt for each,
/// and the server's own re-read of the bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseDecision {
    /// Every check passed; destroying the local bytes is safe.
    Release,
    /// A check did not pass; the local bytes are retained.
    Retain(RetainReason),
}

impl ReleaseDecision {
    /// Whether this decision permits destroying the local bytes.
    #[must_use]
    pub fn is_release(&self) -> bool {
        matches!(self, ReleaseDecision::Release)
    }
}

/// The verify-before-destroy gate over a [`StorageVerifier`]. It never destroys anything itself:
/// [`may_release`](Self::may_release) is the pure decision the three destructive paths
/// (device-owned-original release, Move-import source deletion, streaming-mode release) consult
/// before any local cleanup, and streaming import drives its per-asset release window
/// through the same call.
pub struct ReleaseGate<'a, V: StorageVerifier + ?Sized> {
    verifier: &'a V,
}

impl<'a, V: StorageVerifier + ?Sized> ReleaseGate<'a, V> {
    /// Build a gate over a verifier.
    pub fn new(verifier: &'a V) -> Self {
        Self { verifier }
    }

    /// Decide whether the write's local bytes may be released. All of these are required: a
    /// verdict that [`holds`](StorageVerdict::holds) exactly `blob_hashes`, `verify_asset`
    /// having accepted the asset, a verified custody receipt, and a deep check in that same
    /// verdict that read every one of the blobs back intact. A failure to fetch any of them
    /// yields a `Retain`, never a destroy.
    pub fn may_release(
        &self,
        asset_id: Uuid,
        blob_hashes: &[Hash32],
        verify_asset_accepted: bool,
    ) -> ReleaseDecision {
        let reason = match self.verifier.verify(asset_id, blob_hashes) {
            Err(VerifierError::Expired) => Some(RetainReason::VerdictExpired),
            Err(VerifierError::Transport(_)) => Some(RetainReason::VerifyUnavailable),
            Ok(verdict) if !verify_asset_accepted || !verdict.holds(blob_hashes) => {
                Some(RetainReason::NotDurable)
            }
            Ok(verdict) => match self.verifier.receipt_verified(asset_id, blob_hashes) {
                Ok(true) => verdict.reread_refusal(),
                Ok(false) => Some(RetainReason::ReceiptMissing),
                Err(_) => Some(RetainReason::ReceiptUnavailable),
            },
        };
        reason.map_or(ReleaseDecision::Release, ReleaseDecision::Retain)
    }
}

// ─── The three destructive paths, gated ───────────────────────────────────────

/// **Device-owned-original release** (the cache-eviction sweep's counterpart for owned
/// originals, which [`cache_sweep`](crate::library::cache_sweep) never touches
/// automatically). An original the device itself uploaded is the source of truth until the
/// server durably holds it; it is released — its local file deleted and its owned-original
/// representation row dropped, after which it becomes an ordinary server-only, re-fetchable
/// asset — **only** on a `Release` decision. On any `Retain` the file and row are untouched.
pub fn release_owned_original<V: StorageVerifier + ?Sized>(
    db: &DatabaseDriver,
    verifier: &V,
    asset_id: Uuid,
    local_path: &Path,
    blob_hashes: &[Hash32],
    verify_asset_accepted: bool,
) -> Result<ReleaseDecision, rusqlite::Error> {
    let decision =
        ReleaseGate::new(verifier).may_release(asset_id, blob_hashes, verify_asset_accepted);
    if decision.is_release() {
        let _ = fs::remove_file(local_path);
        db.remove_representation(&asset_id.to_string(), "original")?;
    }
    Ok(decision)
}

/// **Move-import source deletion.** Deleting the external source after a Move-mode import waits
/// on the server's `durable` verdict + a verified receipt — never on the local library copy
/// alone — so a crash mid-import cannot lose the only copy. Returns the decision; the source is
/// unlinked only on `Release`. The gate alone: a caller holding the library uses
/// [`Workspace::release_move_source`](crate::lifecycle::Workspace::release_move_source), which
/// adds the read-back hash check before it reaches here.
pub fn release_move_source<V: StorageVerifier + ?Sized>(
    verifier: &V,
    asset_id: Uuid,
    src_path: &Path,
    blob_hashes: &[Hash32],
    verify_asset_accepted: bool,
) -> ReleaseDecision {
    let decision =
        ReleaseGate::new(verifier).may_release(asset_id, blob_hashes, verify_asset_accepted);
    if decision.is_release() {
        let _ = fs::remove_file(src_path);
    }
    decision
}

#[cfg(test)]
mod tests;

//! The upload module: the envelope gate, the session lifecycle, and the collaborators both
//! need.
//!
//! One cohesive module (see the crate docs' Structure) — the operations
//! themselves live in [`crate::routes::upload`], because a route is a description of a surface
//! and this is the machinery behind it. The same split [`crate::auth`] uses.
//!
//! # What it owns, and what it borrows
//!
//! | Concern | Lives | Why |
//! | --- | --- | --- |
//! | Session records, chunk replay, the finalize claim | [`crate::store::UploadSessionStore`] | landed already; consumed, not re-declared |
//! | Staged bytes and the content-addressed store | [`crate::blob::BlobStore`] | landed already; the **only** path to bytes |
//! | The keyless invariants | [`capsule_core::validation`] | shared with the client's own `verify_asset`; a second implementation would be a second answer |
//! | The durable asset row, and the sequence its changes mint | [`crate::index::AssetIndex`] | landed already; consumed, not re-declared |
//! | Album capability, album pin, device floor | [`WriteAuthority`] | the two facts the request cannot carry |
//! | Which device uploads another's bundle, and until when | [`hand_off::HandOffStore`] | owned here: the one state of an upload that outlives its sessions |
//! | The tunable half of the contract | [`UploadPolicy`] | protocol window, ceiling, closed content-type enum, drift, chunk-body read deadline |
//!
//! # The three things this port refuses to do
//!
//! - **It never produces manifest bytes.** The signed manifest arrives as a `provenance` blob
//!   and is stored verbatim; [`envelope::ManifestEnvelope`] is the server's
//!   *projection* for validation and is never re-encoded into anything a client is handed.
//! - **It never touches the filesystem.** Staging, appending, verifying and committing all go
//!   through the blob port, which is why finalization reads the stage back through
//!   [`crate::blob::BlobStore::read_staged_at`] rather than opening a file.
//! - **It never splits chunk accounting.** Committing a range is one call —
//!   [`crate::store::UploadSessionStore::record_range`] — because the committed set, the progress
//!   clock and the status describe one event. The Salvo server issued three writes and a crash
//!   between them left all three disagreeing.
//!
//! # The asset id comes from the manifest, not from here
//!
//! A session's `asset_id` is the envelope's `file_id` — "the same id across the bundle's
//! members" — and **not** a fresh UUID per session. Minting one per session, which is what this
//! surface did before the index existed, gave every blob of one bundle a different asset: the
//! bundle was ungroupable, the visibility gate had nothing to be a conjunction over, and the
//! feed would have served one asset per blob. The id is client-chosen, so
//! [`crate::index::Reservation::Conflict`] is what stops a guessed id from joining somebody
//! else's bundle.
//!
//! # What this port still does not carry
//!
//! Quota and custody receipts are owned elsewhere and consumed here. The quota ledger is one
//! of the collaborators because every way a session ends without its bytes — a cancellation, a
//! `FailedProcessing` — gives its reservation back through [`reservation::release`], one rule
//! for every terminal path rather than one copy per path.
//!
//! # A duplicate is adopted, not merely refused
//!
//! The **adoption path** cross-asset deduplication needs is [`adopt`]: a create refused as
//! `409 duplicate_blob` because another asset of the same owner and album holds the bytes first
//! records the blob against the requesting asset, so the collector counts both holders (#672).
//!
//! # A boot reconciles stages and sessions first
//!
//! A session's creation and its end each write a stage and a record in two steps, and a process
//! can die between them. [`scrub::startup`] runs before boot recovery and repairs both halves:
//! a stage no session holds is abandoned, and an evictable session whose stage is missing is
//! discarded with its reservation given back.

pub mod adopt;
pub mod advice;
pub mod authority;
pub mod body;
pub mod checkpoint;
pub mod chunk;
pub mod driving;
pub mod envelope;
pub mod finalize;
pub mod hand_off;
mod header;
pub mod members;
mod nonce;
pub mod policy;
pub mod reservation;
pub mod scrub;
pub mod signer;
pub mod upkeep;
pub mod visibility;

use std::sync::Arc;

pub use self::authority::{
    AlbumWriteAccess, AuthorityError, AuthorityFuture, DeviceFault, DeviceInForce, WriteAuthority,
    WriteRole,
};
pub use self::envelope::{DeclaredBlob, GateContext, GateReject, ManifestEnvelope};
use self::hand_off::{HandOffStore, InMemoryHandOffs};
pub use self::policy::{ChunkPace, ChunkReadPace, UploadPolicy};
use crate::blob::BlobStore;
use crate::drop::DropStore;
use crate::index::AssetIndex;
use crate::quota::{QuotaContext, QuotaStore};
use crate::store::{Clock, UploadSessionStore};

/// Everything the upload operations reach for, as one injectable value.
///
/// `Clone` is cheap and required — a Kynos provider hands a value out per request — and every
/// field is an `Arc`, so cloning shares the one store, the one blob store and the one policy
/// the process was built with.
#[derive(Debug, Clone)]
pub struct UploadContext {
    sessions: Arc<dyn UploadSessionStore>,
    blobs: Arc<dyn BlobStore>,
    index: Arc<dyn AssetIndex>,
    authority: Arc<dyn WriteAuthority>,
    quota: QuotaContext,
    drops: Arc<dyn DropStore>,
    clock: Arc<dyn Clock>,
    policy: Arc<UploadPolicy>,
    hand_offs: Arc<dyn HandOffStore>,
}

impl UploadContext {
    /// Assembles the module from its collaborators.
    ///
    /// `clock` is passed in rather than read off one of the stores for the reason
    /// [`crate::auth::AuthContext`] records: a session's `created_at`, its progress clock and
    /// the drift bound the envelope is judged against must be the *same* instant source, and
    /// handing it in once makes that a fact about construction rather than a convention.
    ///
    /// `drops` is the store the guest-drop module uses: an ended session may be a guest's, and
    /// then its link gets its caps back with the quota.
    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per collaborator, all of them required"
    )]
    pub fn new(
        sessions: Arc<dyn UploadSessionStore>,
        blobs: Arc<dyn BlobStore>,
        index: Arc<dyn AssetIndex>,
        authority: Arc<dyn WriteAuthority>,
        quota: QuotaContext,
        drops: Arc<dyn DropStore>,
        clock: Arc<dyn Clock>,
        policy: UploadPolicy,
    ) -> Self {
        Self {
            sessions,
            blobs,
            index,
            authority,
            quota,
            drops,
            clock,
            policy: Arc::new(policy),
            hand_offs: Arc::new(InMemoryHandOffs::default()),
        }
    }

    /// The same module keeping its hand-offs in `store`, and not in this process.
    #[must_use]
    pub fn with_hand_offs(mut self, store: Arc<dyn HandOffStore>) -> Self {
        self.hand_offs = store;
        self
    }

    /// Which device uploads another's bundle ([`hand_off`]).
    pub fn hand_offs(&self) -> &dyn HandOffStore {
        self.hand_offs.as_ref()
    }

    /// The upload-session store.
    pub fn sessions(&self) -> &dyn UploadSessionStore {
        self.sessions.as_ref()
    }

    /// The blob store — the only path to bytes.
    pub fn blobs(&self) -> &dyn BlobStore {
        self.blobs.as_ref()
    }

    /// The durable asset index. The **same** index the feed reads, which is what
    /// makes an upload observable rather than merely stored.
    pub fn index(&self) -> &dyn AssetIndex {
        self.index.as_ref()
    }

    /// The album and device authority invariants 6 and 7 are decided against.
    pub fn authority(&self) -> &dyn WriteAuthority {
        self.authority.as_ref()
    }

    /// The quota ledger a session's reservation is charged to and released from.
    pub fn quotas(&self) -> &dyn QuotaStore {
        self.quota.quotas()
    }

    /// The quota module's collaborators, for a charge that must pass the same limit and
    /// suspension checks session creation applies ([`crate::quota::charge_upload`]).
    pub fn quota(&self) -> &QuotaContext {
        &self.quota
    }

    /// The blob store, for a response body that outlives the request's borrow of this context.
    pub fn blob_handle(&self) -> Arc<dyn BlobStore> {
        Arc::clone(&self.blobs)
    }

    /// Where a guest drop's link gets its caps back ([`reservation::refund_drop_logged`]).
    pub fn drops(&self) -> &dyn DropStore {
        self.drops.as_ref()
    }

    /// The sweep that gives back what expired sessions reserved, over these collaborators.
    pub fn reservation_sweep(&self) -> reservation::ReservationSweep {
        reservation::ReservationSweep::new(
            self.quota.shared(),
            Arc::clone(&self.blobs),
            Arc::clone(&self.sessions),
            self.quota.limits(),
        )
    }

    /// The clock every record, deadline and drift bound is stamped from.
    pub fn clock(&self) -> &dyn Clock {
        self.clock.as_ref()
    }

    /// The tunable half of the contract.
    pub fn policy(&self) -> &UploadPolicy {
        &self.policy
    }
}

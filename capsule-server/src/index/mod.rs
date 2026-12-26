//! The asset index — the durable half of the upload path, and the sync feed's only source.
//!
//! # Why this is not in [`crate::store`]
//!
//! Everything in `store` is **volatile**: an upload session, a login session, a ceremony. Each
//! has a TTL that is a property of its store and is reconstructible from a retry. Nothing here
//! is either of those things.
//! An asset row is the library — losing one loses a photo's existence, not a transfer's
//! progress — so it has no TTL, no expiry semantics, and exactly one production adapter shape:
//! PostgreSQL. Folding it into `AuthStateStore`'s neighbourhood would put a permanent record
//! behind a port whose whole contract is "this disappears on schedule", which is how the Salvo
//! grab-bag started.
//!
//! # One sequence, not two — a fix rather than a patch
//!
//! The retired feed had **two** ordering keys: a per-album `sync_seq` the client checked for
//! rewinds, and a global `bigserial feed_seq` the cursor paged over. The race lived in the
//! second one and only because it was a second one. A PostgreSQL sequence is deliberately
//! **non-transactional**: `nextval` hands out 5 and 6 to two concurrent finalizations and does
//! not roll back, so if 6 commits first a reader can page past it and 5 becomes permanently
//! invisible. No amount of care at the reader fixes that, because the gap is indistinguishable
//! from a rolled-back write.
//!
//! This port has one sequence per **owner**, and its numbers are allocated from a row the
//! allocating transaction locks until it commits (`UPDATE … SET next_seq = next_seq + 1 …
//! RETURNING`). Allocation order is therefore commit order, and the skip window is not
//! expressible.
//!
//! # And one per album, for the album's readers (#1498)
//!
//! An album's entries are a subsequence of its owner's, so the owner's numbers would order an
//! album page too. They would also tell every member, and every peer pulling for one, how much
//! the owner writes to albums they cannot see. So a write that takes the owner's number takes the
//! album's in the same transaction, under the album's index lock: the owner's feed and its
//! cursors carry [`AssetRow::sync_seq`], an album page and its cursors carry
//! [`AssetRow::album_seq`], and no answer given to anyone but the owner carries the first.
//!
//! The cost is honest and worth stating: finalizations **within one library** serialize on that
//! library's counter row for the length of one `UPDATE`. Across libraries there is no
//! contention at all. That is the price of a feed with no skip window, and it is the right
//! trade for a per-user photo library.
//!
//! # Visibility is a predicate over the bundle, not over one blob
//!
//! [`crate::upload::visibility`] owns the definition and this port consumes it. Note what the
//! definition became: the upload protocol says an asset becomes visible "once its **manifest
//! and metadata blob** are finalized", and the manifest is a blob of its own — so
//! the gate is two finalized sessions, and a per-role `did this one flip visibility` function
//! cannot express it. See [`crate::upload::visibility::bundle_is_publishable`].
//!
//! # What this port never does
//!
//! - **It never touches bytes.** It holds content *addresses*; the provenance blob's bytes are
//!   read through [`crate::blob::BlobStore`] by whoever serves them. That is what keeps
//!   the verbatim-manifest rule enforceable: there is no path from the index to a byte, so the
//!   index cannot re-serialize a manifest even by accident.
//! - **It never decides what a change means to a reader.** [`ChangeKind`] is computed per page
//!   against the reader's own cursor, because "created" and "updated" are facts about the
//!   *reader's* history, not about the asset. A row knows when it was first published; only the
//!   cursor knows whether that was before or after this client last looked.
//! - **It never hands a row to a caller who did not reserve it.** See [`Reservation::Conflict`].

pub mod authority;
pub mod conformance;
pub mod memory;
pub mod postgres;
pub mod retention;

use std::collections::BTreeSet;

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::receipts::CustodyReceipt;
use jiff::Timestamp;

pub use self::retention::DeleteTerms;
use crate::attestation::{ReceiptDraft, ReceiptSigner};
use crate::blob::ContentAddress;
use crate::index::authority::{AuthorityFault, WritePrecondition};
use crate::ledger::LedgerHead;
use crate::store::{AlbumId, AssetId, BlobRole, OwnerId, StoreFuture, UserId};

/// The future every index operation returns.
///
/// The same [`StoreFuture`] the state ports use, and deliberately the same [`crate::store::StoreError`]
/// behind it: "the backend is unreachable / refused / holds something undecodable" is the same
/// three-way distinction whichever durable thing failed, and a second taxonomy saying the same
/// three things would only give routes two shapes to map onto one set of `error.*` codes.
pub type IndexFuture<'a, T> = StoreFuture<'a, T>;

/// Where an asset row is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AssetState {
    /// Reserved by an upload session; its index tier is incomplete, so it is invisible to every
    /// device including the one uploading it.
    Pending,
    /// Publishable: the manifest and metadata blobs are both held.
    Visible,
    /// Deleted. The row is retained deliberately — a device that has been offline learns of the
    /// deletion from the tombstone, and a dropped row would read as "never existed", which is
    /// exactly the stale-revival shape the provenance chain exists to refuse.
    Tombstoned,
}

/// Why the server refuses to serve an asset whose bytes it still holds.
///
/// Orthogonal to [`AssetState`] rather than a fourth variant of it, and deliberately: a hold is
/// **reversible**, and lifting one has to restore whatever state the asset was already in. A
/// state machine that swallowed `Visible` on takedown would have to remember what to put back,
/// which is a second copy of a fact the row already holds.
///
/// A hold never deletes bytes. design/moderation.md is explicit that a takedown is a serving
/// constraint and not a destruction — the user owns the data and can still restore from their
/// own backup — so this changes what the server hands out and nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ServingHold {
    /// An admin takedown. Reversible at admin discretion.
    Takedown,
    /// A legal hold: unservable while the law requires it.
    ///
    /// Distinguished from [`ServingHold::Takedown`] because who may lift it differs — a legal
    /// hold ends when the obligation does, not when an admin decides. The distinction is
    /// carried here rather than in an admin surface's policy code so that a store, a log line
    /// and an audit record all say the same thing about why an asset stopped serving.
    LegalHold,
}

impl ServingHold {
    /// The name this hold travels under, for a log field.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Takedown => "takedown",
            Self::LegalHold => "legal_hold",
        }
    }
}

/// What applying a hold did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldOutcome {
    /// The row's hold is now what was asked for, and was not before.
    Applied,
    /// The row already carried exactly that hold, or already carried none. Nothing was written.
    ///
    /// Distinguished from [`HoldOutcome::Applied`] so a moderation action that is a no-op is
    /// visible as one: re-applying a takedown must not append a second provenance record
    /// claiming the asset was taken down twice.
    Unchanged,
    /// No such asset.
    NotFound,
}

/// A blob the server lost, and whether it is stored again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loss {
    /// The blob's address.
    pub address: ContentAddress,
    /// When it was found damaged or gone.
    pub found_at: Timestamp,
    /// When an upload stored it again; `None` while it is lost.
    pub repaired_at: Option<Timestamp>,
}

/// What [`AssetIndex::record_loss`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LossRecord {
    /// The loss is recorded, and this many feed entries were published again without the blob.
    Recorded {
        /// How many.
        entries: usize,
    },
    /// It was recorded already.
    Known,
    /// No row names the address, so nothing is lost and nothing was recorded.
    Unreferenced,
}

/// What [`AssetIndex::repair_blob_size`] did to one blob reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeRepair {
    /// The reference was recorded at size `0` and now carries the size asked for.
    Repaired,
    /// Nothing was written: the reference already carries a non-zero size, the asset holds no
    /// reference with that role and address, or the size asked for is itself `0`.
    ///
    /// One answer for all three, because each means the same thing to the repair pass — this
    /// reference needs nothing — and because a second run over a repaired index must answer
    /// exactly this for every row, which is what makes the pass idempotent.
    Unchanged,
    /// No such asset.
    NotFound,
}

/// One blob the asset holds, as the index knows it: a role and an address, never bytes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlobRef {
    /// The blob's role in its bundle.
    pub role: BlobRole,
    /// Its ciphertext content address.
    pub address: ContentAddress,
    /// Its size in bytes, as finalization measured it — what lets a client budget a fetch
    /// before issuing one.
    pub size: u64,
}

/// The blobs an asset's manifest names: what its original and metadata slots may hold.
///
/// Set when the manifest lands and moved by every op that re-points one of them, so whichever
/// side of a bundle lands second is compared with the one that landed first (invariant 36's
/// hash half). Derivatives are not here: an asset manifest does not name them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamedBlobs {
    /// The original the manifest commits to.
    pub original: Option<ContentAddress>,
    /// The metadata blob the manifest commits to.
    pub metadata: Option<ContentAddress>,
}

impl NamedBlobs {
    /// Whether these names admit `address` in `role`. A role they do not cover is admitted.
    pub(crate) fn admit(&self, role: BlobRole, address: &ContentAddress) -> bool {
        match role {
            BlobRole::Original => self.original.as_ref() == Some(address),
            BlobRole::Metadata => self.metadata.as_ref() == Some(address),
            _ => true,
        }
    }
}

/// The durable row an upload session reserves before any byte lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAsset {
    /// The asset the bundle belongs to.
    pub asset_id: AssetId,
    /// The billing and namespace entity it is filed under.
    pub owner_id: OwnerId,
    /// The album it is filed into.
    pub album_id: AlbumId,
    /// The album's pinned protocol date (`YYYY-MM-DD`) at reservation.
    pub protocol_version: String,
    /// The crypto suite the bundle was sealed under.
    pub crypto_suite_id: u16,
    /// The account that makes the asset.
    pub created_by: UserId,
    /// When the first session of this bundle reserved the row.
    pub created_at: Timestamp,
}

/// An asset as the index holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetRow {
    /// The asset's identifier.
    pub asset_id: AssetId,
    /// The owner the row is filed under.
    pub owner_id: OwnerId,
    /// The album it belongs to.
    pub album_id: AlbumId,
    /// The album's pinned protocol date at reservation.
    pub protocol_version: String,
    /// The crypto suite the bundle was sealed under.
    pub crypto_suite_id: u16,
    /// The account that made the asset, which decides the retention window of a delete beside
    /// the album's owner ([`DeleteTerms`]). `None` when nothing recorded it.
    pub created_by: Option<UserId>,
    /// Where the row is in its life.
    pub state: AssetState,
    /// Every blob finalized against this asset, ordered by role then address.
    pub blobs: Vec<BlobRef>,
    /// The sequence number the row was **first** published at, if it ever was.
    ///
    /// Never moves once set. It is what makes [`ChangeKind`] answerable: a reader whose cursor
    /// is below this number has never seen the asset, whatever has happened to it since.
    pub first_seq: Option<u64>,
    /// The sequence number of the row's most recent publishable change, if any.
    ///
    /// `None` while the row is [`AssetState::Pending`] — a row nothing can see yet has no place
    /// in the feed, which is what keeps an abandoned half-bundle from consuming a number.
    pub sync_seq: Option<u64>,
    /// The album sequence number the row was first published at: [`Self::first_seq`] in the
    /// numbers an album page carries.
    pub album_first_seq: Option<u64>,
    /// The album sequence number of the row's most recent publishable change. Present exactly
    /// when [`Self::sync_seq`] is, and minted with it.
    pub album_seq: Option<u64>,
    /// The content hash of the last manifest accepted for this asset — invariant 17's
    /// *stored chain head*.
    ///
    /// `None` until a lifecycle manifest has been accepted. It is **not** the provenance blob's
    /// content address, even though the two are equal today: a content address is whatever
    /// digest the crypto suite selects, while `prior_provenance_hash` is fixed at SHA-256. The
    /// value arrives on [`BlobRecord::manifest_sha256`], computed by finalization over the bytes
    /// it committed, so the equality is never relied on.
    pub chain_head: Option<Hash32>,
    /// The album-key epoch the last accepted manifest was written under — invariant 18's
    /// subject.
    ///
    /// Per **row**, with the album's high-water mark taken as the maximum over its rows. A
    /// separate album table would be a second home for the same fact, and the two would
    /// eventually disagree about an album whose newest asset was rolled back.
    pub amk_version: u64,
    /// The blobs the accepted manifest names. `None` until one has been accepted.
    pub named: Option<NamedBlobs>,
    /// Every manifest this asset's chain has moved past, oldest first.
    ///
    /// The current manifest is **not** here — it is the [`BlobRole::Provenance`] entry in
    /// [`Self::blobs`], and one fact has one home. Together they are the asset's provenance
    /// chain as the server holds it.
    ///
    /// # Why the server holds it at all
    ///
    /// Three documented capabilities rest on it, and the first two were quietly lost while a
    /// lifecycle write simply dropped the manifest it superseded:
    ///
    /// - the integrity scrub's *envelope chain ⇄ index agreement* check has something to walk
    ///   (without the superseded manifests it has nothing);
    /// - the takedown rebuttal is **evidentiary**. A server accused of losing an asset
    ///   answers with the user's own signed `delete` manifest and its elapsed `retention_until`.
    ///   A superseded manifest that has been collected is a rebuttal that is gone precisely when
    ///   a chain has history worth disputing;
    /// - and a device that first sees the asset past its `create` fetches the chain back to it
    ///   by address, so it can hold the asset from its start
    ///   ([`AssetIndex::find_references`] reports these as provenance references).
    ///
    /// These count as references for the collector, so a manifest an asset has moved past is
    /// **not** an orphan. That is the whole retention: content addressing does the rest, and two
    /// assets whose chains pass through the same manifest share one object. The asset's owner ends
    /// it for the edits a checkpoint replaces ([`Released`]).
    pub superseded: Vec<ContentAddress>,
    /// The serving hold moderation has placed on the asset, if any.
    ///
    /// `None` is the ordinary case. A held row keeps every one of its blobs and its place in
    /// the feed; what changes is that the serving path and storage verification both refuse to
    /// hand the bytes over or to promise they can be fetched.
    pub hold: Option<ServingHold>,
    /// When the asset may be purged: the window its signed `delete` asked for, counted from when
    /// the server received it ([`retention`]).
    ///
    /// `None` until a delete carries one. The purge worker reads it here rather than from a
    /// server policy: the window is *signed*, so no configuration shortens it.
    pub retention_until: Option<Timestamp>,
    /// When the row was reserved.
    pub created_at: Timestamp,
    /// When it last changed.
    pub updated_at: Timestamp,
}

/// One change's number in each of the two sequences it has one in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedPosition {
    /// In the owner's sequence. Told to the owner only.
    pub owner: u64,
    /// In the album's sequence.
    pub album: u64,
}

impl FeedPosition {
    /// The number `reader`, the owner or not, is told.
    #[must_use]
    pub fn told_to(self, reader_owns_it: bool) -> u64 {
        if reader_owns_it {
            self.owner
        } else {
            self.album
        }
    }
}

/// Which sequence a page is read over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sequence {
    /// The owner's own feed.
    Owner,
    /// One album's page.
    Album,
}

impl AssetRow {
    /// The row's position in both sequences, once it has been published.
    pub fn position(&self) -> Option<FeedPosition> {
        Some(FeedPosition {
            owner: self.sync_seq?,
            album: self.album_seq?,
        })
    }

    /// Take `minted` as the row's newest position, and as its first when it had none.
    pub(crate) fn publish_at(&mut self, minted: FeedPosition) {
        self.move_to(minted);
        self.first_seq.get_or_insert(minted.owner);
        self.album_first_seq.get_or_insert(minted.album);
    }

    /// Take `minted` as the row's newest position.
    pub(crate) fn move_to(&mut self, minted: FeedPosition) {
        self.sync_seq = Some(minted.owner);
        self.album_seq = Some(minted.album);
    }

    /// The address of the single blob holding `role`, if the asset holds one.
    ///
    /// Meaningful only for the singular roles — [`BlobRole::Original`], [`BlobRole::Metadata`],
    /// [`BlobRole::Provenance`]. A bundle may hold many derivatives, so
    /// [`Self::derivatives`] is the accessor for those.
    pub fn address_for(&self, role: BlobRole) -> Option<&ContentAddress> {
        self.blobs
            .iter()
            .find(|blob| blob.role == role)
            .map(|blob| &blob.address)
    }

    /// Every derivative the asset holds, in address order.
    pub fn derivatives(&self) -> impl Iterator<Item = &BlobRef> {
        self.blobs
            .iter()
            .filter(|blob| blob.role == BlobRole::Derivative)
    }

    /// Every address the row references: its blobs, and the manifests its chain moved past.
    pub(crate) fn references(&self) -> impl Iterator<Item = &ContentAddress> {
        self.blobs
            .iter()
            .map(|blob| &blob.address)
            .chain(&self.superseded)
    }

    /// The asset's provenance chain as it is held, oldest first and the head last.
    pub(crate) fn chain(&self) -> impl Iterator<Item = &ContentAddress> {
        self.superseded
            .iter()
            .chain(self.address_for(BlobRole::Provenance))
    }

    /// Whether the original blob has landed — the `original_held` completeness fact, derived
    /// here rather than stored so it cannot disagree with the blob rows it summarises.
    pub fn original_held(&self) -> bool {
        crate::upload::visibility::derive_original_held(
            self.address_for(BlobRole::Original).is_some(),
        )
    }

    /// Whether the bundle's index tier is complete.
    pub fn is_publishable(&self) -> bool {
        crate::upload::visibility::bundle_is_publishable(self.blobs.iter().map(|blob| blob.role))
    }
}

/// What reserving a pending row did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reservation {
    /// The row is new.
    Created(Box<AssetRow>),
    /// A row already existed and agrees with the declaration: this is a second session of the
    /// same bundle, which is the normal case — a bundle is several uploads.
    Joined(Box<AssetRow>),
    /// A row exists under a different owner, album or protocol pin.
    ///
    /// Deliberately carries **nothing**. A caller that hits this is by definition not the party
    /// the existing row belongs to, so handing back the row would answer a guessed asset id
    /// with another account's album — the same disclosure argument that governs the
    /// `409 duplicate_blob`'s `existing_asset`, in the one place where the guess costs the
    /// attacker nothing.
    Conflict,
}

/// One blob finalization, as reported to the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobRecord {
    /// The blob's role.
    pub role: BlobRole,
    /// Its content address.
    pub address: ContentAddress,
    /// Its size in bytes.
    pub size: u64,
    /// SHA-256 over the blob's bytes, for a `provenance` blob.
    ///
    /// `None` for every other role, and the asymmetry is the point: this is the asset's
    /// **chain position** — `prior_provenance_hash` is defined as a SHA-256 over the signed
    /// manifest, whatever digest the crypto suite chose for content addressing — so it is
    /// carried here as its own value rather than re-derived from the address. Finalization
    /// computes it over the bytes it just committed, which is what keeps the chain head a fact
    /// the server established rather than one it inferred from a coincidence between two digests.
    pub manifest_sha256: Option<Hash32>,
    /// The album-key epoch the manifest was written under, for a `provenance` blob — invariant
    /// 18's subject, mirrored onto the row as [`AssetRow::amk_version`].
    ///
    /// `None` for every other role, exactly as [`Self::manifest_sha256`] is. A create's manifest
    /// is the asset's first accepted manifest, so its epoch lands on the row with its chain head;
    /// a row left at `0` would disagree with the manifest it publishes — the integrity scrub's
    /// mirrored-fact check reports exactly that — and would understate the album's high-water
    /// mark, which is the maximum over its rows.
    pub amk_version: Option<u64>,
    /// The blobs the manifest names, for a `provenance` blob, mirrored onto the row as
    /// [`AssetRow::named`]. `None` for every other role.
    pub named: Option<NamedBlobs>,
    /// When finalization committed it.
    pub finalized_at: Timestamp,
}

/// What recording a finalized blob did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobOutcome {
    /// The blob is now held.
    Recorded {
        /// The asset as it now stands.
        row: Box<AssetRow>,
        /// The sequence number this minted, or `None` when the asset is still pending — a blob
        /// landing on an incomplete bundle changes nothing any client can observe, so it takes
        /// no number and produces no feed entry.
        minted: Option<u64>,
    },
    /// The blob was already held at this exact address: a retried finalization.
    ///
    /// Idempotent by address rather than by role, so a genuine retry is free and a *different*
    /// address for a singular role is a [`BlobOutcome::Conflict`] rather than a silent
    /// re-point.
    AlreadyHeld(Box<AssetRow>),
    /// The role is singular and the asset already holds a different address for it.
    ///
    /// Refused rather than overwritten: the original and the metadata blob are named by the
    /// signed manifest, so letting a later session re-point them would let an authorized device
    /// swap the bytes under a signature that still verifies against the old ones.
    Conflict,
    /// The blob is a create's manifest, and the album-key epoch it was written under is below
    /// the album's high-water mark — invariant 18, refused for a create exactly as
    /// [`OpOutcome::AmkRegressed`] refuses it for a lifecycle write. Nothing was written.
    ///
    /// Decided at the moment the manifest lands, in the same per-album critical section
    /// [`AssetIndex::apply_op`] reads the mark in, because that is the write that would publish
    /// the epoch: a create at a retired epoch — from a removed writer still holding an old
    /// write-tier key — would otherwise publish an asset the album had already moved past.
    AmkRegressed {
        /// The album's high-water mark the manifest fell below.
        stored: u64,
    },
    /// The manifest and the blob in this role disagree: one of the two was already held and the
    /// other is the blob being recorded. Nothing was written.
    ///
    /// Decided in the critical section the blob is recorded in, so of a manifest and a blob
    /// racing each other the second to commit is compared with the first.
    NotNamed(BlobRole),
    /// The write's authority no longer holds ([`WritePrecondition`], invariant 15). Nothing was
    /// written.
    Unauthorized(AuthorityFault),
    /// There is no row for this asset — it was never reserved, or it was purged.
    NotFound,
}

/// The custody receipt a finalization asks the index to write with its rows (#693).
///
/// The draft and the attestation key, never a pre-signed receipt: a receipt's chain position is
/// inside its signed core, so it can only be signed where the position is allocated, and that is
/// inside the index's own critical section (see [`crate::attestation`]).
#[derive(Debug, Clone, Copy)]
pub struct Custody<'a> {
    /// What the server established about the write.
    pub draft: &'a ReceiptDraft,
    /// The attestation key that signs it.
    pub signer: &'a dyn ReceiptSigner,
    /// The authority the write is made under, decided again inside the same critical section.
    pub authority: &'a WritePrecondition,
}

/// An index outcome, with the custody receipt committed alongside it.
///
/// `receipt` is `Some` exactly when the outcome leaves the blob held — recorded, already held,
/// applied or replayed — and `None` when the index refused, in which case nothing was written.
/// The two are one commit: an adapter never returns `Some` for rows it did not commit, nor
/// commits rows whose receipt it could not write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipted<T> {
    /// What the index did.
    pub outcome: T,
    /// The receipt that committed with it.
    ///
    /// `None` as well for a retry whose receipt already moved to the owner ledger.
    pub receipt: Option<CustodyReceipt>,
}

impl BlobOutcome {
    /// Whether the asset holds the blob once this outcome stands — the outcomes a custody
    /// receipt is written for.
    pub fn holds_the_blob(&self) -> bool {
        matches!(self, Self::Recorded { .. } | Self::AlreadyHeld(_))
    }
}

impl OpOutcome {
    /// Whether the op stands applied once this outcome stands — the outcomes a custody receipt
    /// is written for.
    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Applied { .. } | Self::Replayed { .. })
    }
}

/// What a feed entry is, relative to the reader asking for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ChangeKind {
    /// The reader has never seen this asset: its first publication is above the reader's
    /// cursor.
    Created,
    /// The reader has seen it before and something about it has changed since.
    Updated,
    /// It is deleted. Emitted even to a reader that never saw the asset, which no-ops on it;
    /// the alternative — suppressing tombstones for readers below `first_seq` — would make a
    /// page's size depend on who is reading it for no benefit either side can observe.
    Deleted,
}

impl ChangeKind {
    /// The stable wire token.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Updated => "updated",
            Self::Deleted => "deleted",
        }
    }
}

/// What the index knows about one content address, for the serving path.
///
/// The lookup that produces it is deliberately **not** owner-scoped, unlike
/// [`AssetIndex::find_by_address`], and the asymmetry is the point rather than an oversight.
/// That lookup answers "which asset of *yours* holds these bytes" and hands the client an asset
/// id; this one answers "what is this address", and it answers it to the *server*. The scoping
/// happens above, in [`crate::serve`], which compares [`Self::owner_id`] against the caller and
/// tells a stranger nothing — asking the index an unscoped question and refusing on the answer
/// is what lets the refusal be uniform, and it keeps this port from having to know who is asking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobReference {
    /// The asset the reference belongs to.
    pub asset_id: AssetId,
    /// The album that asset belongs to.
    ///
    /// What the read authority asks the membership store about, from the same read that found
    /// the reference, for the reason [`Self::owner_id`] rides here.
    pub album_id: AlbumId,
    /// The account that asset is filed under.
    ///
    /// The fact the read authority decides on. Carried on the reference for the same reason
    /// [`Self::hold`] is: the serving path must decide from the *same read* that found the
    /// reference, or there is a window in which ownership and the decision disagree.
    pub owner_id: OwnerId,
    /// The role the address holds in that asset's bundle.
    pub role: BlobRole,
    /// The asset's lifecycle state — `Tombstoned`, once its retention window has closed, is
    /// what turns a reference into a `410` ([`Self::readable_at`]).
    pub state: AssetState,
    /// Whether that asset's original has landed, which is what tells a missing original apart
    /// from a dangling reference.
    pub original_held: bool,
    /// The serving hold on the asset the reference belongs to, if any.
    ///
    /// Carried on the reference rather than looked up separately, so the serving path decides
    /// a takedown from the *same read* that found the reference — one round trip, and no window
    /// in which a hold applied between the two reads is missed.
    pub hold: Option<ServingHold>,
    /// The deadline the asset's `delete` left on it ([`AssetRow::retention_until`]),
    /// if it carries one.
    ///
    /// Carried for the reason [`Self::hold`] is: whether a trashed asset's blobs are still
    /// readable is decided from the same read that found the reference.
    pub retention_until: Option<Timestamp>,
}

impl BlobReference {
    /// Whether the asset's lifecycle lets an entitled reader fetch the address at `now`: the
    /// asset is visible, or it is in trash and its retention window is still open (#1192).
    ///
    /// Trash is a signed delete restorable until `retention_until`, and a device that first
    /// sees the asset at its `delete` needs the asset's records, live metadata blob and
    /// original to adopt it and sign the `trash-restore`. So the window that admits the
    /// restore is the window that serves the bytes, decided by the one definition
    /// [`restore_window_closed`] gives — no instant serves a blob of an asset whose restore it
    /// would refuse. A purged asset holds no reference at all, so it never reaches here.
    ///
    /// Says nothing about **who** may read: the read authority is asked first, and this is a
    /// fact about the asset only an entitled reader is told.
    #[must_use]
    pub fn readable_at(&self, now: Timestamp) -> bool {
        match self.state {
            AssetState::Visible => true,
            AssetState::Tombstoned => {
                restore_window_closed(self.state, self.retention_until, false, now).is_none()
            }
            AssetState::Pending => false,
        }
    }
}

/// A lifecycle write that does not move blob bytes.
///
/// The closed set is the authorization doc's: everything a `POST /albums/{id}/ops` may carry.
/// `create` and `replace` are absent because they move bytes and are therefore uploads —
/// `create` and `replace` ride the upload surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OpAction {
    /// Soft-delete: the asset is tombstoned and recoverable until its retention window closes.
    Delete,
    /// The inverse of a delete, before that window closes.
    TrashRestore,
    /// A new encrypted metadata blob for an asset that keeps its bytes.
    MetadataUpdate,
    /// A derivative whose bytes the server already holds is attached, or re-pointed.
    Derivative,
    /// The asset's bytes are replaced: a new original, a new metadata blob and a new manifest,
    /// applied as one act.
    ///
    /// **Not reachable from `POST /albums/{id}/ops`.** A write that moves blob bytes is an
    /// upload by definition, so this arrives from `crate::upload::finalize` and the lifecycle
    /// route's own gate refuses it. It is an [`OpAction`] anyway because it needs exactly what
    /// the other four need — invariant 17 against the stored head, invariant 18 against the
    /// album's epoch, the provenance re-point, and one sequence number — decided in one critical
    /// section. A second operation would be a second copy of that.
    Replace,
}

impl OpAction {
    /// The stable wire token.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Delete => "delete",
            Self::TrashRestore => "trash-restore",
            Self::MetadataUpdate => "metadata-update",
            Self::Derivative => "derivative",
            Self::Replace => "replace",
        }
    }
}

/// A blob a lifecycle op points a singular role at: its address, and its size in bytes.
///
/// The size rides the op because the op's producer is the one that learned it — the ops route
/// holds the bytes it stored, and a replace's finalization measured each member it names — and
/// the index must not learn it any other way: re-`stat`ing the store from here would make the
/// index depend on the store. A row's [`BlobRef::size`] is what the sync feed serves for a
/// client to budget a fetch by, so it is never `0` for a blob that has bytes (#1128).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpBlob {
    /// Its ciphertext content address.
    pub address: ContentAddress,
    /// Its size in bytes, as the op's producer measured it.
    pub size: u64,
}

/// One accepted lifecycle write, as the index applies it.
///
/// Every field is a fact the gate has already checked. The index decides the two *stateful*
/// invariants it alone can answer — 17's chain and 18's epoch — and applies the change with its
/// sequence number in one critical section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleOp {
    /// The asset the manifest names.
    pub asset_id: AssetId,
    /// The caller, so the index checks ownership rather than trusting it.
    pub owner_id: OwnerId,
    /// The album the op was addressed to.
    pub album_id: AlbumId,
    /// What is being done.
    pub action: OpAction,
    /// The content hash of the manifest being applied. Becomes the new chain head, and is the
    /// idempotency key — a byte-identical resubmission has the same hash.
    pub manifest_hash: Hash32,
    /// What the manifest claims its predecessor's hash was — invariant 17's subject.
    pub prior_provenance_hash: Option<Hash32>,
    /// The album epoch it was written under — invariant 18's subject.
    pub amk_version: u64,
    /// The stored provenance blob holding the signed manifest, so the feed serves those exact
    /// bytes for a lifecycle write as it does for an upload.
    pub provenance: OpBlob,
    /// The stored metadata blob, when the action carries one.
    pub metadata: Option<OpBlob>,
    /// The stored **original** blob, when the action carries one.
    ///
    /// Only a [`OpAction::Replace`] does. The other four leave the asset's bytes alone by
    /// definition, which is what makes them expressible on a route that never sees a byte.
    pub original: Option<OpBlob>,
    /// The records this write releases, when it is a checkpoint
    /// ([`crate::upload::checkpoint::judge`]).
    pub releases: Option<Released>,
    /// The end of the retention window the manifest asked for, counted from [`Self::at`], when it
    /// asked for one.
    ///
    /// Meaningful on a `delete`, where [`Self::terms`] may move it later. A `trash-restore` clears
    /// the deadline, because an asset back in the live set has no window to run out.
    pub retention_until: Option<Timestamp>,
    /// Who the write is by, and how long the album keeps a deleted asset.
    pub terms: DeleteTerms,
    /// When the server accepted it.
    pub at: Timestamp,
}

/// What an accepted checkpoint releases, and the head it was judged against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Released {
    /// The row's chain head when it was judged. Every write moves the head, so a row that still has
    /// it holds the chain that was judged.
    pub onto: Hash32,
    /// The records it releases. One that could not be judged is not among them.
    pub records: Vec<ContentAddress>,
    /// The records of its run that the store has and the row, being behind, does not name, oldest
    /// first. A row under a hold takes them up.
    pub missed: Vec<ContentAddress>,
}

/// Invariant 17: whether `op` extends the chain `row` holds. It names the head as its prior, or, a
/// checkpoint, was judged against that head.
///
/// The one definition both adapters decide by, inside the write's critical section.
#[must_use]
pub fn extends_chain(row: &AssetRow, op: &LifecycleOp) -> bool {
    let onto = match &op.releases {
        Some(released) => Some(released.onto),
        None => op.prior_provenance_hash,
    };
    onto == row.chain_head
}

/// Move `row` past the records an accepted checkpoint stands for.
///
/// The asset is live after it: a row at a delete the checkpoint replaced was behind the restore.
/// What it releases leaves the chain, and the adapters hand what no row references any more to the
/// collector. An asset under a hold keeps all of it, and takes up the records of the run that it had
/// not reached, which nothing else would refer to: a hold deletes nothing.
pub(crate) fn release(row: &mut AssetRow, op: &LifecycleOp) {
    let Some(released) = &op.releases else { return };
    if row.state == AssetState::Tombstoned {
        row.state = AssetState::Visible;
        row.retention_until = None;
        tracing::info!(asset = %row.asset_id, "a checkpoint past a delete and its restore brought the asset back");
    }
    if row.hold.is_some() {
        for missed in &released.missed {
            if !row.superseded.contains(missed) {
                row.superseded.push(missed.clone());
            }
        }
        tracing::info!(asset = %row.asset_id, "a checkpoint of a held asset releases nothing");
        return;
    }
    row.superseded
        .retain(|held| !released.records.contains(held));
    tracing::info!(asset = %row.asset_id, released = released.records.len(), "a checkpoint released earlier records");
}

/// What a retention purge did to one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PurgeOutcome {
    /// The row was a tombstone past its retention deadline; its references are gone.
    Purged(Box<AssetRow>),
    /// The row is no longer a tombstone — a restore landed after it was listed. Nothing changed.
    NotTombstoned,
    /// The row is a tombstone whose retention deadline is absent or not yet reached at the
    /// purge's `now`. Nothing changed.
    Retained,
    /// No row with that id.
    Unknown,
}

/// Why `row` may not be purged at `now`, or `None` when it may.
///
/// The one definition both adapters re-check under the row lock, and the one the purge worker
/// selects with, so the listing and the write cannot disagree about what "purgeable" means.
/// Absent retention is never "immediately": that reading would purge exactly the assets whose
/// delete manifest the server failed to project a field out of.
#[must_use]
pub fn purge_refusal(row: &AssetRow, now: Timestamp) -> Option<PurgeOutcome> {
    if row.state != AssetState::Tombstoned {
        return Some(PurgeOutcome::NotTombstoned);
    }
    match row.retention_until {
        Some(retention_until) if now >= retention_until => None,
        _ => Some(PurgeOutcome::Retained),
    }
}

/// The retention deadline a `trash-restore` accepted at `at` comes too late for, or `None`
/// while the asset is still restorable.
///
/// A restore recovers an asset only *within* its retention window (design/organization.md
/// § Retention Window). The window is closed when [`purge_refusal`] would let a purge at `at`
/// proceed — a tombstone whose deadline is present and reached — so no instant admits both a
/// restore and a purge. Absent retention never closes the window, as it never makes a row
/// purgeable.
///
/// It is also closed once a purge has committed (`purged`), whatever `at` says. `at` is the
/// server's clock when the route accepted the op, read before the op reaches the row lock, so a
/// restore stamped inside the window can arrive after a purge whose `now` was past it; the
/// purged row is what refuses it. A purge needs the floor present, so a purged row always has
/// one to report.
///
/// `at` is never a client's clock: a device with a slow clock must not be able to reach back
/// into a window the server has already closed. The refusal is fail-safe — it writes nothing,
/// and the asset's bytes stay until the purge.
#[must_use]
pub fn restore_window_closed(
    state: AssetState,
    retention_until: Option<Timestamp>,
    purged: bool,
    at: Timestamp,
) -> Option<Timestamp> {
    match (state, retention_until) {
        (AssetState::Tombstoned, Some(retention_until)) if purged || at >= retention_until => {
            Some(retention_until)
        }
        _ => None,
    }
}

/// Whether a purge has emptied `row`: a tombstone holding no blob and no superseded reference,
/// the shape [`AssetIndex::purge`] leaves and [`AssetIndex::tombstoned`] stops listing.
#[must_use]
pub fn is_purged(row: &AssetRow) -> bool {
    row.state == AssetState::Tombstoned && row.blobs.is_empty() && row.superseded.is_empty()
}

/// Why `op` may not be applied to `row` because the retention window has closed, or `None`
/// when it may.
///
/// The one definition both adapters check under the row lock, beside [`purge_refusal`]. Only an op
/// that returns a tombstone to the live set is refused. A [`OpAction::TrashRestore`] is, once its
/// window has closed. A checkpoint stands for a restore this index missed, and nothing here says
/// when that one was made, so only a purge that has run refuses it.
#[must_use]
pub fn restore_refusal(row: &AssetRow, op: &LifecycleOp) -> Option<OpOutcome> {
    let at = match op.action {
        OpAction::TrashRestore => op.at,
        _ if op.releases.is_some() => Timestamp::MIN,
        _ => return None,
    };
    restore_window_closed(row.state, row.retention_until, is_purged(row), at)
        .map(|retention_until| OpOutcome::RetentionElapsed { retention_until })
}

/// What applying a lifecycle write did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpOutcome {
    /// Applied, with the feed position it minted.
    Applied {
        /// The row as it now stands.
        row: Box<AssetRow>,
        /// The sequence number this change occupies.
        sync_seq: u64,
    },
    /// This exact manifest has already been applied. Nothing was written, and the number is the
    /// one the original application minted.
    ///
    /// Which is what makes the response byte-identical without remembering any bytes: the body
    /// is a pure function of `(asset_id, action, sync_seq)` and all three are stored facts. The
    /// retired implementation kept the serialized response in a table — a second copy of
    /// something derivable, and therefore a second thing that can be wrong.
    Replayed {
        /// The sequence number the first application minted.
        sync_seq: u64,
        /// The album sequence number minted with it; `0` for one applied before albums had one.
        album_seq: u64,
    },
    /// Invariant 17: `prior_provenance_hash` is not this asset's chain head.
    StaleChain {
        /// What the head actually is, so the owner can re-read and rebase rather than retry a
        /// losing manifest forever. Reached only by the asset's owner, so it discloses nothing.
        head: Option<Hash32>,
    },
    /// Invariant 18: the epoch regresses against the album's high-water mark.
    AmkRegressed {
        /// The album's highest accepted epoch.
        stored: u64,
    },
    /// A `trash-restore` arrived at or after the tombstone's retention deadline, or after a
    /// purge emptied the row ([`restore_refusal`]). Nothing was written and no number was
    /// minted.
    ///
    /// Decided after invariants 17 and 18, so a stale or regressed manifest is answered as such
    /// first; and after the replay check, so a restore applied inside the window and retried
    /// after it is still `Replayed`.
    RetentionElapsed {
        /// The floor the restore came too late for. Reached only by the asset's owner, whose
        /// own signed delete fixed it, so it discloses nothing.
        retention_until: Timestamp,
    },
    /// The write's authority no longer holds ([`WritePrecondition`], invariant 15). Nothing was
    /// written. Decided after the replay check, so a retry of an applied op is still
    /// [`OpOutcome::Replayed`].
    Unauthorized(AuthorityFault),
    /// No such asset, not this caller's, or not in that album.
    ///
    /// One value for all three, as [`Reservation::Conflict`] is: the asset id is client-chosen,
    /// so a guess must buy nothing.
    NotFound,
}

/// One entry of the sync feed.
///
/// Carries addresses, never bytes. The route that serves a page reads the provenance blob
/// through [`crate::blob::BlobStore`] and emits those bytes verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedEntry {
    /// The asset that changed.
    pub asset_id: AssetId,
    /// The album it belongs to. The client's anti-rewind high-water mark is kept per album.
    pub album_id: AlbumId,
    /// The album's pinned protocol date, which the client checks against its own maximum
    /// before applying anything.
    pub protocol_version: String,
    /// The entry's position: in the owner's sequence on the owner's own feed, in the album's on
    /// an album page. Strictly increasing within a page, and within any album the page touches.
    pub sync_seq: u64,
    /// What this is to the reader who asked.
    pub change: ChangeKind,
    /// The address of the provenance blob holding the signed manifest, when the asset has one.
    pub provenance: Option<ContentAddress>,
    /// The address of the encrypted metadata blob, when the asset has one.
    pub metadata: Option<ContentAddress>,
    /// The original and derivative blobs the asset holds.
    pub blobs: Vec<BlobRef>,
    /// The addresses of the asset's signed derivative manifests, in address order (#556).
    ///
    /// Kept apart from [`Self::blobs`] rather than listed in it under a new role: the wire
    /// inlines these bytes the way it inlines the asset manifest, and a client that predates the
    /// role must never meet it in a list it decodes strictly.
    pub derivative_manifests: Vec<ContentAddress>,
    /// Whether the original has landed — `false` is the derived `awaiting-original` state.
    pub original_held: bool,
    /// Whether a retention purge has emptied the row ([`is_purged`]), which ends the asset:
    /// the same fact that refuses a late `trash-restore` ([`restore_refusal`]).
    pub purged: bool,
    /// When the asset may be purged, for one in the trash ([`AssetRow::retention_until`]).
    pub retention_until: Option<Timestamp>,
    /// When the change happened.
    pub at: Timestamp,
}

/// The durable asset index.
pub trait AssetIndex: std::fmt::Debug + Send + Sync {
    /// Reserve `asset`'s row, or join the one a sibling session already reserved.
    ///
    /// Idempotent on the asset id, which is what lets every session of a bundle call it
    /// unconditionally at creation without the client having to elect one to go first.
    fn reserve(&self, asset: PendingAsset) -> IndexFuture<'_, Reservation>;

    /// The row for `asset`, whatever its state.
    fn read<'a>(&'a self, asset: &'a AssetId) -> IndexFuture<'a, Option<AssetRow>>;

    /// Record that `blob` finalized against `asset`, minting the owner's next sequence number
    /// in the same operation when the change is one a client can observe.
    ///
    /// One call, because the blob row, the state transition and the sequence number describe
    /// one event — the same reason [`crate::store::UploadSessionStore::record_range`] is one
    /// call. Splitting them is how the retired server could publish an asset whose sequence
    /// number had not been minted yet.
    ///
    /// Decides no authority: no request reaches it. A request's write is
    /// [`record_blob_with_receipt`](Self::record_blob_with_receipt).
    fn record_blob<'a>(
        &'a self,
        asset: &'a AssetId,
        blob: BlobRecord,
    ) -> IndexFuture<'a, BlobOutcome>;

    /// [`record_blob`](Self::record_blob), with the custody receipt appended in the same
    /// critical section (#693).
    ///
    /// Finalization's one durable write. The rows and the receipt commit together or neither
    /// does, which is invariant 33's "no indexed blob without a receipt, no receipt without
    /// custody" made a property of one call rather than of an order between two. A receipt is
    /// written for [`BlobOutcome::Recorded`] and [`BlobOutcome::AlreadyHeld`] — a retry of a
    /// committed finalization returns the receipt it already has — and for nothing else.
    fn record_blob_with_receipt<'a>(
        &'a self,
        asset: &'a AssetId,
        blob: BlobRecord,
        custody: Custody<'a>,
    ) -> IndexFuture<'a, Receipted<BlobOutcome>>;

    /// Tombstone `asset`, minting a sequence number so the deletion reaches every device.
    ///
    /// Tombstoning a still-pending row publishes nothing: nobody ever saw it, so there is
    /// nothing to retract. The row still becomes [`AssetState::Tombstoned`] so its id cannot be
    /// reserved back into life.
    fn tombstone<'a>(
        &'a self,
        asset: &'a AssetId,
        at: Timestamp,
    ) -> IndexFuture<'a, Option<AssetRow>>;

    /// The asset already holding `address` under `(owner, album)`, if there is one.
    ///
    /// The signature **is** the idempotency key the validation doc fixes for session creation —
    /// `(owner_id, hash, album_id)` — rather than a convention a caller is trusted to apply.
    /// Both scopes are load-bearing and for different reasons:
    ///
    /// - **Owner** is the disclosure boundary. The blob store could say whether *anyone* holds
    ///   a ciphertext, and answering the `existing_asset` member from that would tell one account
    ///   what another holds — which content addressing makes a real cross-tenant leak.
    /// - **Album** is the merge contract. A `409 duplicate_blob` is the *client's merge
    ///   trigger*: it means "you already have these bytes here, reconcile the two assets
    ///   locally". Across two albums there is nothing to merge: a photo in both has an asset in
    ///   each. The upload surface looks for its original there itself, through
    ///   [`Self::find_references`], since that needs write access to the other album.
    fn find_by_address<'a>(
        &'a self,
        owner: &'a OwnerId,
        album: &'a AlbumId,
        address: &'a ContentAddress,
    ) -> IndexFuture<'a, Option<AssetId>>;

    /// Every reference the index holds to `address`, for the serving path — see
    /// [`BlobReference`].
    ///
    /// **Pending rows do not count as references.** An asset whose index tier has not landed is
    /// in nobody's feed, so nothing can legitimately have learned its addresses; treating it as
    /// unknown keeps a half-finished upload from being fetchable before it is published.
    ///
    /// **Visible references come first, then tombstoned ones**, each group in asset-id byte
    /// order. Content addressing means two assets share a thumbnail, so deleting one of them
    /// must not take the other's bytes with it. The retired implementation took the *newest*
    /// reference and would have answered `410` for a blob a live asset still holds.
    ///
    /// **Every holder, not the first (#462).** The same ciphertext can be referenced by assets
    /// of unrelated owners in unrelated albums, and a caller is entitled through exactly one of
    /// them. A single row chosen by sort order judged the caller against whichever owner sorted
    /// first — a `404` for an entitled member, or a `403` for a member who happened to have
    /// been removed from the *other* album. The serving path folds its authority over all of
    /// them instead.
    ///
    /// **A superseded manifest is a reference (#1188).** An asset whose
    /// [`AssetRow::superseded`] chain names `address` holds it in the
    /// [`BlobRole::Provenance`] role, exactly as it holds its current manifest, so the record a
    /// later one names by `prior_provenance_hash` is served under the same read authority as the
    /// live record. That is how a device that first sees an asset past its `create` walks the
    /// chain back to it. Where the asset also holds the address in a current role, that role is
    /// reported. A purge clears the chain with the bytes, so the record stops being served
    /// exactly when it stops being retained.
    ///
    /// **A tombstone's reference carries its retention floor (#1192)**, so the serving path
    /// decides from this read whether a trashed asset is still inside the window its restore
    /// is admitted in ([`BlobReference::readable_at`]).
    fn find_references<'a>(
        &'a self,
        address: &'a ContentAddress,
    ) -> IndexFuture<'a, Vec<BlobReference>>;

    /// The first of [`find_references`](Self::find_references): a visible reference if any
    /// asset still holds `address`, else a tombstoned one.
    ///
    /// A convenience for callers that ask *whether* an address is referenced and by what. The
    /// serving path must not use it to decide access — see `find_references`.
    fn find_reference<'a>(
        &'a self,
        address: &'a ContentAddress,
    ) -> IndexFuture<'a, Option<BlobReference>> {
        Box::pin(async move { Ok(self.find_references(address).await?.into_iter().next()) })
    }

    /// Apply one lifecycle write, with the two stateful invariants and the sequence mint in one
    /// critical section.
    ///
    /// They are decided **here** rather than by the caller for the reason
    /// [`crate::directory`]'s monotonic guard is: a caller that reads the chain head, compares
    /// and then writes has a window in which a concurrent op lands, and two ops racing through
    /// it can both chain onto the same head — which is the double-apply invariant 17 exists to
    /// catch. An adapter owes atomicity across the whole sequence.
    ///
    /// The retention window ([`restore_refusal`]) is decided in the same critical section, for
    /// the same reason the purge re-checks [`purge_refusal`] under the row lock: a restore and
    /// a purge of one tombstone serialize on that lock, so each sees the other's outcome.
    ///
    /// Decides no authority: no request reaches it. A request's op is
    /// [`apply_op_under`](Self::apply_op_under).
    fn apply_op(&self, op: LifecycleOp) -> IndexFuture<'_, OpOutcome>;

    /// [`apply_op`](Self::apply_op), with `authority` decided in the same critical section
    /// (invariant 15): an op whose device, album or write membership changed since the route
    /// read them is [`OpOutcome::Unauthorized`].
    fn apply_op_under<'a>(
        &'a self,
        op: LifecycleOp,
        authority: &'a WritePrecondition,
    ) -> IndexFuture<'a, OpOutcome>;

    /// Append a custody receipt for a blob that takes no index row of its own — a `replace`
    /// member other than its manifest — with the authority decided in the same critical section.
    fn issue_receipt<'a>(
        &'a self,
        custody: Custody<'a>,
    ) -> IndexFuture<'a, Result<Option<CustodyReceipt>, AuthorityFault>>;

    /// [`apply_op`](Self::apply_op), with the custody receipt appended in the same critical
    /// section (#693).
    ///
    /// The finalization of a `replace` bundle's manifest, which applies the bundle as
    /// one op. A receipt is written for [`OpOutcome::Applied`] and [`OpOutcome::Replayed`] and
    /// for nothing else, on the terms of
    /// [`record_blob_with_receipt`](Self::record_blob_with_receipt).
    fn apply_op_with_receipt<'a>(
        &'a self,
        op: LifecycleOp,
        custody: Custody<'a>,
    ) -> IndexFuture<'a, Receipted<OpOutcome>>;

    /// Place, replace or lift `asset`'s serving hold.
    ///
    /// `None` lifts. A hold is a property of the asset rather than of its blobs, because
    /// content addressing means two assets can share a thumbnail and taking one down must not
    /// take the other's bytes with it — the same reason
    /// [`AssetIndex::find_references`] lists a live reference before a tombstoned one.
    ///
    /// The bytes are never touched. design/moderation.md: a takedown is a serving constraint,
    /// not a destruction, and is reversible by default.
    fn set_hold<'a>(
        &'a self,
        asset: &'a AssetId,
        hold: Option<ServingHold>,
    ) -> IndexFuture<'a, HoldOutcome>;

    /// Record `size` for `asset`'s `role` reference to `address`, **only** where that reference
    /// is recorded at size `0`.
    ///
    /// The `capsule-server repair-sizes` pass's one write, for rows a lifecycle op re-pointed
    /// before ops carried their blobs' sizes (#1128). Narrow by construction: it never changes
    /// an address, a role, a non-zero size, or any other column, and a `size` of `0` writes
    /// nothing — so running the pass twice, or alongside a live server that re-points the same
    /// role, can only ever fill in a size that was missing. A reference the row no longer holds
    /// (an op re-pointed it after the pass listed it) is [`SizeRepair::Unchanged`].
    ///
    /// The write holds the asset row's lock like every other writer, so a concurrent op cannot
    /// write its earlier read of the row back over the repaired size. A repaired row that is on
    /// the feed takes the owner's next sequence number, so a device that already synced it at
    /// size `0` is sent it again; an unpublished row takes none. Nothing else about the row
    /// changes.
    fn repair_blob_size<'a>(
        &'a self,
        asset: &'a AssetId,
        role: BlobRole,
        address: &'a ContentAddress,
        size: u64,
    ) -> IndexFuture<'a, SizeRepair>;

    /// Record that the blob at `address` is lost, and publish every feed entry that names it again
    /// without it, in one transaction (#1370).
    ///
    /// While the loss is open, an entry lists the blob under no role and derives `original_held`
    /// without it. Two names stay, because the manifest binds them and a fetch of either already
    /// answers that its bytes are gone: the metadata blob's and the provenance blob's.
    fn record_loss<'a>(
        &'a self,
        address: &'a ContentAddress,
        at: Timestamp,
    ) -> IndexFuture<'a, LossRecord>;

    /// Record that the lost blob at `address` is stored again, and publish the entries that name
    /// it. `false` when it was not lost.
    fn record_repair<'a>(
        &'a self,
        address: &'a ContentAddress,
        at: Timestamp,
    ) -> IndexFuture<'a, bool>;

    /// Drop the record of `address`, whatever its state. `true` if there was one.
    fn forget_loss<'a>(&'a self, address: &'a ContentAddress) -> IndexFuture<'a, bool>;

    /// Every loss on record, repaired or not, in address order.
    fn losses(&self) -> IndexFuture<'_, Vec<Loss>>;

    /// How many asset rows reference `address`.
    ///
    /// A **query**, which is the contract: a blob's reference count is derived from the rows
    /// that name it and is never a separately-maintained number. A counter is a second copy of
    /// a derivable fact, and a counter that drifts low deletes a live blob.
    ///
    /// Tombstoned rows count. Deleting is not purging — a deleted asset's bytes stay until the
    /// retention window it signed has passed, which is what makes trash recoverable.
    fn reference_count<'a>(&'a self, address: &'a ContentAddress) -> IndexFuture<'a, u64>;

    /// Whether an asset row referenced `address` and let it go (#1372).
    ///
    /// Written by every operation that drops a reference, in the operation itself, and never
    /// cleared: a purge, and a write that replaces a blob. So a caller that finds no reference and
    /// then asks this learns whether there ever was one, whatever was purged in between. A share
    /// link's own record is served and kept without an asset behind it, and an address answered
    /// `true` here is no link's record.
    ///
    /// It says nothing of an address still referenced: another asset may hold what one let go.
    fn let_go<'a>(&'a self, address: &'a ContentAddress) -> IndexFuture<'a, bool>;

    /// Remember that an asset referenced each of `addresses` and let it go, where that is not known.
    ///
    /// For an index rebuild, whose replay drops what the lost index had: the ledger names it, and no
    /// write here ever will ([`let_go`](Self::let_go)). It changes no row and no reference.
    fn record_let_go<'a>(&'a self, addresses: &'a BTreeSet<ContentAddress>) -> IndexFuture<'a, ()>;

    /// Up to `limit` rows in asset-id order, after `after`.
    ///
    /// The integrity scrub's walk. Paged and ordered so a store too large to hold in memory can
    /// still be checked, and so an interrupted pass resumes where it stopped rather than
    /// starting over — which for a store worth scrubbing is the difference between a check that
    /// finishes and one that never does.
    ///
    /// Every row, whatever its state. A scrub that skipped pending or tombstoned rows would
    /// skip exactly the rows a half-finished write leaves behind.
    fn rows<'a>(
        &'a self,
        after: Option<&'a AssetId>,
        limit: usize,
    ) -> IndexFuture<'a, Vec<AssetRow>>;

    /// Up to `limit` tombstoned rows that still hold a blob or superseded reference, oldest
    /// change first.
    ///
    /// The purge worker's input. Ordered so a bounded pass makes progress on the oldest
    /// deletions rather than revisiting the same page — which is also why a row a purge has
    /// already emptied is **not** listed: purged tombstones are the oldest, and a listing that
    /// kept them would re-report them on every pass and fill a bounded page with them.
    fn tombstoned(&self, limit: usize) -> IndexFuture<'_, Vec<AssetRow>>;

    /// Drop `asset`'s blob references, keeping the tombstone — if it is still purgeable at
    /// `now`.
    ///
    /// The row **stays**. A client that has not synced since the delete still has to learn
    /// about it, so removing the row would make the deletion invisible rather than final —
    /// and the feed entry a tombstone produces already carries no byte references, so the
    /// purge changes nothing a reader can see.
    ///
    /// Purgeability is **re-checked under the row's lock** ([`purge_refusal`]), not taken from
    /// the [`tombstoned`](Self::tombstoned) listing the caller worked from: a `TrashRestore`
    /// that commits between the two would otherwise have its blob references cleared and its
    /// bytes swept by the next collection.
    fn purge<'a>(&'a self, asset: &'a AssetId, now: Timestamp) -> IndexFuture<'a, PurgeOutcome>;

    /// Up to `limit` feed entries for `owner` after sequence number `after`, in sequence order.
    ///
    /// `after` is exclusive and `0` is "from the beginning", which is why sequence numbers start
    /// at 1: a fresh client's cursor and "I have seen nothing" are the same value, so a client
    /// needs no special first-call shape.
    fn feed_page<'a>(
        &'a self,
        owner: &'a OwnerId,
        after: u64,
        limit: usize,
    ) -> IndexFuture<'a, Vec<FeedEntry>>;

    /// The highest sequence number `owner`'s feed has minted, or `0` for an empty library.
    ///
    /// What lets a page report whether the client is caught up without asking for another page
    /// that would come back empty.
    fn head_seq<'a>(&'a self, owner: &'a OwnerId) -> IndexFuture<'a, u64>;

    /// Up to `limit` feed entries in `album` after sequence number `after`, in sequence order.
    ///
    /// The **album's** sequence: `after` is a position in it, every entry carries one, and
    /// nothing outside the album consumes one. A member of the album reads this page; the route decides who is one, and hands over the album's owner from
    /// the album record so the query is bound to the rows that owner filed — the `(owner,
    /// album)` pair is what the index is keyed on, and a row another account filed under the
    /// same album id is not this album's.
    fn album_feed_page<'a>(
        &'a self,
        owner: &'a OwnerId,
        album: &'a AlbumId,
        after: u64,
        limit: usize,
    ) -> IndexFuture<'a, Vec<FeedEntry>>;

    /// The highest album sequence number any entry in `album` carries, or `0` for none.
    ///
    /// The album page's caught-up mark. Not the owner's allocator: a member who has seen the
    /// album's last entry is caught up whatever the owner has minted in other albums since.
    fn album_head_seq<'a>(&'a self, owner: &'a OwnerId, album: &'a AlbumId)
    -> IndexFuture<'a, u64>;

    /// `owner`'s sync epoch: `0` until an index rebuild could not prove the owner's sequence
    /// complete ([Server Filesystem § Sync Epoch]).
    ///
    /// Bound into every cursor the feed mints, so a cursor from before a bump is refused with a
    /// typed error rather than resumed against numbers that may have been re-issued.
    ///
    /// [Server Filesystem § Sync Epoch]: https://github.com/Capsulsaurus/Capsule/blob/master/capsule-docs/src/content/docs/design/filesystem/server.md#sync-epoch-and-client-re-announce
    fn sync_epoch<'a>(&'a self, owner: &'a OwnerId) -> IndexFuture<'a, u64>;

    /// Move `owner` to its next sync epoch and return it.
    ///
    /// Only an index rebuild calls this, when an owner's ledger breaks or loses its tail. It
    /// never goes backwards: an epoch a client has seen must never be reachable again, or a
    /// cursor from it would be accepted against numbers it never saw.
    fn bump_sync_epoch<'a>(&'a self, owner: &'a OwnerId) -> IndexFuture<'a, u64>;

    /// The head of `owner`'s ledger as last recorded, or `None` when nothing was
    /// ([Server Filesystem § The Owner Ledger]).
    ///
    /// The anchor rebuild and the scrub verify the ledger against: a ledger that ends below it
    /// lost a tail cut at an entry boundary, which the chain cannot show on its own.
    ///
    /// [Server Filesystem § The Owner Ledger]: https://github.com/Capsulsaurus/Capsule/blob/master/capsule-docs/src/content/docs/design/filesystem/server.md#the-owner-ledger
    fn ledger_head<'a>(&'a self, owner: &'a OwnerId) -> IndexFuture<'a, Option<LedgerHead>>;

    /// Every owner with a recorded ledger head, in ascending order.
    ///
    /// Rebuild and the scrub walk these beside the owners the ledger lists: an owner whose
    /// ledger lost every entry has no ledger to list, and only its anchor says it ever had one.
    fn anchored_owners(&self) -> IndexFuture<'_, Vec<OwnerId>>;

    /// Record `head` as `owner`'s ledger head if it is past the one recorded.
    ///
    /// `recorded_at` is the instant the entry carries. The newest one is kept, whatever order the
    /// clock gave them in: it is what [`Self::newest_recorded`] answers.
    ///
    /// Raise-only, in one critical section: appends for one owner may record out of order, and
    /// a lower head arriving late must not pull the anchor back below an entry the ledger
    /// durably holds. A head at the recorded position is ignored, so a second entry claiming
    /// that position cannot replace the first one's hash.
    fn record_ledger_head<'a>(
        &'a self,
        owner: &'a OwnerId,
        head: LedgerHead,
        recorded_at: Timestamp,
    ) -> IndexFuture<'a, ()>;

    /// The newest instant any owner's ledger or receipt recorded, or `None` when nothing did.
    ///
    /// What the server's clock is checked against at boot ([`crate::clock`]).
    fn newest_recorded(&self) -> IndexFuture<'_, Option<Timestamp>>;

    /// Accept that `recorded` was stamped by a wrong clock: keep a record of it, and answer no
    /// recorded instant past `now` again.
    ///
    /// The entries themselves keep what they say. Only the comparison moves.
    fn acknowledge_recorded(&self, recorded: Timestamp, now: Timestamp) -> IndexFuture<'_, ()>;

    /// Set `owner`'s ledger head to `head`, lower or not; `None` clears it.
    ///
    /// Only an index rebuild under `--apply` calls this, after it has reported a ledger that
    /// ends below its anchor and moved the owner to a new sync epoch: the loss is acknowledged,
    /// and the anchor follows the ledger that is left so the next append is not judged against
    /// entries that are gone.
    fn reset_ledger_head<'a>(
        &'a self,
        owner: &'a OwnerId,
        head: Option<LedgerHead>,
    ) -> IndexFuture<'a, ()>;

    /// Insert `row`, reconstructed by an index rebuild, unless a row for its asset exists.
    ///
    /// **Never overwrites.** A row the index already holds is returned for the caller to
    /// compare ([`RestoreOutcome::Present`]): a rebuild run alongside a restored backup reports
    /// a disagreement and leaves the row as it is, because the ledger and the backup are two
    /// witnesses and the rebuild does not adjudicate between them.
    ///
    /// The row keeps the numbers it carries, so clients' cursors stay valid, and the owner's and
    /// the album's allocators are raised to at least that number in the same operation, so the next
    /// publication cannot re-issue it.
    ///
    /// A row that is not pending and carries **no** `sync_seq` — one whose number the ledger
    /// could not prove — is numbered by the owner's allocator in the same critical section, as
    /// a publication is, and its `first_seq` with it. A number read from the head beforehand
    /// and written later could be minted again by a server still accepting writes between the
    /// two; the allocator cannot.
    fn restore(&self, row: AssetRow) -> IndexFuture<'_, RestoreOutcome>;

    /// [`restore`](Self::restore) on behalf of a client, with `authority` decided in the same
    /// critical section (invariant 15).
    fn restore_under<'a>(
        &'a self,
        row: AssetRow,
        authority: &'a WritePrecondition,
    ) -> IndexFuture<'a, RestoreOutcome>;
}

/// What restoring a rebuilt row did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// There was no row for the asset; the rebuilt one is now held.
    Restored,
    /// A row for the asset already exists, unchanged. Here for the caller to compare.
    Present(Box<AssetRow>),
    /// The write's authority no longer holds ([`WritePrecondition`]). Nothing was written.
    Unauthorized(AuthorityFault),
}

/// The roles an asset may hold exactly one of.
///
/// The manifest, the metadata blob and the original are each named by the signed manifest, so a
/// second address under one of these roles is a contradiction rather than an addition.
/// Derivatives, their signed manifests and backups are plural by nature — an asset has a
/// thumbnail *and* a preview, and a manifest for each.
///
/// Free function beside [`entry_for`] rather than a method on an adapter, and for the same
/// reason: two adapters that disagreed about which roles are singular would disagree about when
/// [`BlobOutcome::Conflict`] is the answer, which is a security property (`record_blob` refuses
/// to re-point a role a signature names) and not a formatting detail.
pub(crate) fn is_singular(role: BlobRole) -> bool {
    matches!(
        role,
        BlobRole::Original | BlobRole::Metadata | BlobRole::Provenance
    )
}

/// The album-key epoch recording `blob` against `row` would publish, if it is a create's
/// manifest landing — the one case [`AssetIndex::record_blob`] decides invariant 18 for.
///
/// A create's manifest is a provenance blob carrying its chain position, recorded on a row that
/// has no chain head yet: exactly the condition under which both adapters set the head and the
/// epoch. Shared so the two cannot disagree about which recordings are checked against the
/// album's high-water mark, which would be a disagreement about whether a retired epoch can
/// still publish.
pub(crate) fn create_epoch(row: &AssetRow, blob: &BlobRecord) -> Option<u64> {
    let lands_a_create_manifest = blob.role == BlobRole::Provenance
        && row.chain_head.is_none()
        && blob.manifest_sha256.is_some();
    blob.amk_version.filter(|_| lands_a_create_manifest)
}

/// The role recording `blob` against `row` would leave naming one blob and holding another, if
/// there is one.
///
/// Shared by both adapters, and asked for a create's manifest (against what the row holds) and
/// for an original or metadata blob (against what the row's manifest names).
pub(crate) fn unnamed_role(row: &AssetRow, blob: &BlobRecord) -> Option<BlobRole> {
    let lands_a_create_manifest = blob.role == BlobRole::Provenance && row.chain_head.is_none();
    let unnamed = if lands_a_create_manifest {
        let named = blob.named.as_ref()?;
        row.blobs
            .iter()
            .find(|held| !named.admit(held.role, &held.address))
            .map(|held| held.role)
    } else {
        let named = row.named.as_ref()?;
        (!named.admit(blob.role, &blob.address)).then_some(blob.role)
    };
    if let Some(role) = unnamed {
        tracing::info!(
            asset = %row.asset_id,
            role = role.as_str(),
            landing = blob.role.as_str(),
            "a blob was refused: the asset's manifest names another one in that role"
        );
    }
    unnamed
}

/// Move `row`'s names to the blobs `op` points it at.
pub(crate) fn rename(row: &mut AssetRow, op: &LifecycleOp) {
    if op.original.is_none() && op.metadata.is_none() {
        return;
    }
    // A row whose names are unknown learns them only from an op that names both.
    let mut named = match (&row.named, &op.original, &op.metadata) {
        (Some(named), _, _) => named.clone(),
        (None, Some(_), Some(_)) => NamedBlobs::default(),
        (None, _, _) => return,
    };
    if let Some(original) = &op.original {
        named.original = Some(original.address.clone());
    }
    if let Some(metadata) = &op.metadata {
        named.metadata = Some(metadata.address.clone());
    }
    row.named = Some(named);
}

/// Point `role` at `address`, replacing whatever it held.
///
/// The one place a singular role legitimately moves. [`AssetIndex::record_blob`] refuses to
/// re-point one because an upload doing so would swap bytes under a signature that still
/// verifies against the old ones; a lifecycle op is the *authorized* form of the same change,
/// and it arrives with a manifest chaining onto the one it supersedes.
///
/// Shared by every adapter for the reason [`entry_for`] is: the retention rule below —
/// a superseded *manifest* is kept referenced rather than dropped — is exactly the kind of thing
/// two implementations drift on, and the drift reclaims the server's own rebuttal evidence.
pub(crate) fn set_singular(row: &mut AssetRow, role: BlobRole, blob: &OpBlob) {
    let address = &blob.address;
    // Retention rule: only the provenance role. The other singular roles are ciphertext, and
    // the old bytes of a replaced original are exactly what the collector is for.
    if role == BlobRole::Provenance
        && let Some(previous) = row.address_for(BlobRole::Provenance).cloned()
        && &previous != address
        && !row.superseded.contains(&previous)
    {
        row.superseded.push(previous);
    }
    row.blobs.retain(|blob| blob.role != role);
    row.blobs.push(BlobRef {
        role,
        address: address.clone(),
        // The op's producer measured it; see [`OpBlob`].
        size: blob.size,
    });
    row.blobs
        .sort_by(|a, b| (a.role, a.address.as_str()).cmp(&(b.role, b.address.as_str())));
}

/// Build the feed entry a row presents to a reader sitting at `after`.
///
/// Free function rather than a method so every adapter renders an entry identically: the
/// [`ChangeKind`] rule in particular is the kind of thing two adapters would drift on.
///
/// A blob in `lost` is left out ([`AssetIndex::record_loss`]).
pub(crate) fn entry_for(
    row: &AssetRow,
    after: u64,
    over: Sequence,
    lost: &BTreeSet<ContentAddress>,
) -> Option<FeedEntry> {
    let (seq, first_seq) = match over {
        Sequence::Owner => (row.sync_seq, row.first_seq),
        Sequence::Album => (row.album_seq, row.album_first_seq),
    };
    let sync_seq = seq?;
    let change = match row.state {
        AssetState::Tombstoned => ChangeKind::Deleted,
        // A pending row has no `sync_seq`, so it never reaches here.
        AssetState::Pending | AssetState::Visible => {
            if first_seq.is_some_and(|first| first > after) {
                ChangeKind::Created
            } else {
                ChangeKind::Updated
            }
        }
    };

    Some(FeedEntry {
        asset_id: row.asset_id.clone(),
        album_id: row.album_id.clone(),
        protocol_version: row.protocol_version.clone(),
        sync_seq,
        change,
        provenance: row.address_for(BlobRole::Provenance).cloned(),
        metadata: row.address_for(BlobRole::Metadata).cloned(),
        blobs: row
            .blobs
            .iter()
            .filter(|blob| matches!(blob.role, BlobRole::Original | BlobRole::Derivative))
            .filter(|blob| !lost.contains(&blob.address))
            .cloned()
            .collect(),
        derivative_manifests: row
            .blobs
            .iter()
            .filter(|blob| blob.role == BlobRole::DerivativeManifest)
            .filter(|blob| !lost.contains(&blob.address))
            .map(|blob| blob.address.clone())
            .collect(),
        original_held: row.original_held()
            && row
                .address_for(BlobRole::Original)
                .is_none_or(|address| !lost.contains(address)),
        purged: is_purged(row),
        retention_until: row
            .retention_until
            .filter(|_| row.state == AssetState::Tombstoned),
        at: row.updated_at,
    })
}

//! Share links — the public serve path, and what a key-free server can enforce on it.
//!
//! # The one thing this path must never do
//!
//! A share link is the only surface on this server that serves bytes to a caller with **no
//! account**. Everything here is shaped by that: the opaque id is the whole credential, so
//! every refusal is indistinguishable, and the set of blobs a link can reach is enumerated by
//! the link record rather than derived from an album.
//!
//! # The privacy strip cannot happen here, and pretending otherwise would be worse
//!
//! design/share-links.md says *"the serve path **always** applies the boundary-crossing
//! strip"*. **A key-free server cannot.** The metadata a share serves is ciphertext sealed
//! under material the server does not hold — the fragment secret never leaves the client — so
//! there is nothing here to read, let alone redact. design/metadata.md is the one that is
//! consistent with the architecture: *"Stripping happens at the moment of export"* — in the
//! issuing client. No strip is implemented anywhere yet: the
//! core module that claimed to be one had no callers and is gone, and nothing owns writing
//! the real one.
//!
//! So the strip is the **issuing client's**, and what this server enforces is the property that
//! makes it stick: a link serves **only the addresses its own record enumerates**, never the
//! album's ordinary blobs. A client that seals a stripped metadata blob and points the link at
//! it gets a stripped share; a link cannot be walked sideways into the unstripped one, because
//! the serve path has no path from an opaque id to an album's contents. That is checkable, and
//! [`ShareRecord::serves`] is where it is checked. The contradiction is left
//! standing rather than resolved by writing a strip that cannot run.
//!
//! # Refusals are one answer
//!
//! Not found, revoked, and expired are the same `404` with the same body. Never `410` — which
//! would confirm a link once existed — and never a distinguishing code. The catalog specifies a
//! *bodyless* 404; what is served is a **constant** problem document with no extension members,
//! which carries the same property (all three render byte-identically) through a framework
//! whose error type always has a body.
//!
//! # An opaque id is issued once
//!
//! The id comes from the issuing client, and every recipient of the URL knows it. So issuing
//! under an id already held is refused ([`IssueOutcome::Conflict`]) rather than replacing the
//! record: a replace would let any account that holds the URL take the link over, re-point what
//! it serves, and un-revoke it (#553). The refusal is one answer whoever holds the id, so the
//! issue route is no oracle over whose a known id is.
//!
//! # Requests and bytes are rate limited, and the id does not rely on it
//!
//! Every public request charges the source address and then the opaque id
//! ([`budgets::SHARE_SOURCE`], [`budgets::SHARE_LINK`]), and served ciphertext charges the two
//! kibibyte budgets beside them; a spent one answers `429`. The structural defense is
//! *independent of rate limiting*: 128 bits of opaque id, so enumeration is not a matter of
//! throttling.
//!
//! # The revocation cache is a no-op here, by the contract's own words
//!
//! *"A single-process deployment reads revocation state directly and the cache is a no-op."*
//! This port resolves authoritatively on every request, so the 60-second fail-closed cache has
//! nothing to be stale about. It becomes real with the first multi-replica deployment, and the
//! fail-closed rule is what it must be written to.
//!
//! # Adapters
//!
//! [`InMemoryShares`] is the deterministic double and [`PostgresShares`] the durable adapter;
//! both pass the one suite in [`conformance`].

pub mod conformance;
pub mod postgres;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use capsule_core::sharing::{OPAQUE_ID_LEN, ShareScope};
use jiff::Timestamp;

pub use self::postgres::PostgresShares;
use crate::blob::ContentAddress;
use crate::counter::{Budget, budgets};
use crate::store::{StoreFuture, UserId};

/// The opaque id as it travels in a URL: lowercase hex over 128 bits.
pub const OPAQUE_ID_HEX_LEN: usize = OPAQUE_ID_LEN * 2;

/// The largest sealed metadata record `POST /v1/shares` accepts inline, decoded (#653), and the
/// largest wrapped secret.
///
/// A share metadata record carries a few hundred bytes of key-free parameters per covered
/// asset, so 8 MiB holds an album link over tens of thousands of assets. Its base64 is under
/// 11 MiB, inside the 32 MiB backstop the issue route's group carries
/// ([`crate::limits::MAX_REQUEST_BODY_BYTES`]), so the cap is this check's and not a `413`.
pub const MAX_SHARE_METADATA_BYTES: usize = capsule_core::sharing::MAX_SHARE_RECORD_LEN;

/// One share link, as the serving path needs it.
///
/// Deliberately **not** `capsule_core::sharing::ShareLinkRecord`: that is the *issuer's* record
/// and carries `wrapped_scope` plus the scope material's shape, which is the client's business.
/// What the server needs is narrower — who owns it, what it may serve, when it stops — and
/// keeping it narrow is what stops the serve path from growing a route into an album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareRecord {
    /// The URL path component: 32 lowercase hex characters over the CSPRNG's 128 bits.
    pub opaque_id: String,
    /// The account that issued it. Never disclosed on the public path.
    pub owner_id: UserId,
    /// What it points at, for the owner's own listing. Never disclosed publicly either — the
    /// contract is explicit that the URL leaks nothing about what it points to, and a serve
    /// response that named an album id would leak it after one fetch.
    pub scope: ShareScope,
    /// Every address this link may serve, and nothing else.
    ///
    /// Enumerated rather than derived. This is the enforceable half of the privacy strip: a
    /// client points the link at the blobs it prepared for a boundary crossing, and the server
    /// has no path from an opaque id to anything outside this set.
    pub serves: BTreeSet<ContentAddress>,
    /// The metadata blob a viewer starts from. Always a member of [`Self::serves`].
    pub metadata: ContentAddress,
    /// The passphrase-wrapped scope material, when the link is passphrase-protected.
    ///
    /// Opaque. The passphrase never reaches this server — unwrap is client-side — so this is
    /// bytes to hand back and nothing more.
    pub wrapped_secret: Option<Vec<u8>>,
    /// When it stops being live, if ever.
    pub expires_at: Option<Timestamp>,
    /// When it was revoked, if it was.
    pub revoked_at: Option<Timestamp>,
}

impl ShareRecord {
    /// Whether the link may serve at `now`.
    pub fn is_live_at(&self, now: Timestamp) -> bool {
        if self.revoked_at.is_some() {
            return false;
        }
        self.expires_at.is_none_or(|expiry| now < expiry)
    }

    /// Whether this link may serve `address`.
    ///
    /// Membership, never derivation. A link that resolved an album and served whatever it held
    /// would serve the *unstripped* metadata the user never meant to export.
    pub fn serves(&self, address: &ContentAddress) -> bool {
        self.serves.contains(address)
    }
}

/// Whether an opaque id could be one this server issued.
///
/// Checked before any lookup, so the serve path is not an oracle over arbitrary strings — the
/// same discipline [`crate::serve`] applies to a content address.
pub fn is_opaque_id(raw: &str) -> bool {
    raw.len() == OPAQUE_ID_HEX_LEN
        && raw
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// What issuing a link did.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueOutcome {
    /// The link was recorded.
    Issued,
    /// The opaque id is already held. Nothing was written.
    ///
    /// Whoever holds it — another account or the caller itself. A re-issue is refused even
    /// from the owner: it would clear `revoked_at` and so un-revoke a revoked link, and a
    /// distinct answer for "it is yours" would let a caller learn whose a known id is.
    Conflict,
}

/// The most links one page of [`ShareStore::live_of`] holds.
pub const LIVE_PAGE_LINKS: usize = 100;

/// How many addresses a page of [`ShareStore::live_of`] holds before it takes no further link.
///
/// A link is never split over two pages, so a page is at most this and one link more, and what one
/// link serves is bounded by the request that issued it.
pub const LIVE_PAGE_ADDRESSES: usize = 20_000;

/// One live link as its owner sees it listed (#2164).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveShare {
    /// The URL path component.
    pub opaque_id: String,
    /// Every address of a shared file the link names: [`ShareRecord::serves`] without the link's
    /// own record, which is no file of the owner's.
    pub files: BTreeSet<ContentAddress>,
    /// Whether the link has a wrapped secret. The secret itself is not listed.
    pub is_passphrase_protected: bool,
    /// When it stops being live, if ever.
    pub expires_at: Option<Timestamp>,
}

/// One page of an owner's live links, in the order of their opaque ids.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LivePage {
    /// The links.
    pub links: Vec<LiveShare>,
    /// What to ask the next page with, or `None` when this is the last.
    pub next: Option<String>,
}

/// Cut `links`, which are in order and may hold one more than a page does, to one page.
fn page_of(mut links: Vec<LiveShare>) -> LivePage {
    let mut addresses = 0;
    let fits = links
        .iter()
        .take(LIVE_PAGE_LINKS)
        .take_while(|link| {
            let is_first = addresses == 0;
            addresses += link.files.len().max(1);
            is_first || addresses <= LIVE_PAGE_ADDRESSES
        })
        .count();
    let has_more = links.len() > fits;
    links.truncate(fits);
    let next = links
        .last()
        .filter(|_| has_more)
        .map(|link| link.opaque_id.clone());
    LivePage { links, next }
}

/// Where share links live.
pub trait ShareStore: std::fmt::Debug + Send + Sync {
    /// Record a link the owner's client issued, if its opaque id is not already held.
    ///
    /// The check and the write are one operation. A store that looked the id up and then wrote
    /// would let a concurrent issue land between the two, and the later write would replace
    /// the record — owner, serve set and all — which is the overwrite this refuses (#553).
    fn issue(&self, record: ShareRecord) -> StoreFuture<'_, IssueOutcome>;

    /// The link `opaque_id` names, whatever its state.
    ///
    /// Returns revoked and expired links too, and deliberately: the *route* collapses all three
    /// into one answer, and a store that pre-collapsed them would leave the owner's own listing
    /// unable to show a link they revoked.
    fn resolve<'a>(&'a self, opaque_id: &'a str) -> StoreFuture<'a, Option<ShareRecord>>;

    /// Revoke `opaque_id` if it is `owner`'s, returning whether anything changed.
    ///
    /// Scoped to the owner inside the operation rather than checked by a caller: revocation is
    /// the one write on this record, and a read-then-write would let two revocations race into
    /// one being lost — which for a revocation is the direction that keeps a link alive.
    fn revoke<'a>(
        &'a self,
        owner: &'a UserId,
        opaque_id: &'a str,
        at: Timestamp,
    ) -> StoreFuture<'a, bool>;

    /// One page of the links of `owner` that are live at `now`, those after the opaque id `after`.
    ///
    /// Scoped to the owner inside the operation, as [`Self::revoke`] is. Revoked and expired links
    /// serve nobody, so they are left out.
    fn live_of<'a>(
        &'a self,
        owner: &'a UserId,
        now: Timestamp,
        after: Option<&'a str>,
    ) -> StoreFuture<'a, LivePage>;

    /// Whether a link that is live at `now` names `address` as its own metadata record (#653).
    ///
    /// The collector's question. A share's sealed metadata record has no asset row, so
    /// [`crate::index::AssetIndex::reference_count`] answers zero for it, and without this the
    /// collector would sweep the one blob every viewer starts from. A revoked or expired link
    /// holds nothing, so once the last live link naming a record is gone the blob is collectable
    /// on the collector's ordinary mark-then-sweep terms.
    ///
    /// The rest of the serve set is not asked about. Those blobs are served only through an asset
    /// that references them ([`crate::serve::shareable`]), so the asset is what keeps them, and a
    /// link outlives no purge (#1372). Neither does a record that was an asset's blob: the
    /// collector asks [`crate::index::AssetIndex::let_go`] beside this.
    fn holds_record<'a>(
        &'a self,
        address: &'a ContentAddress,
        now: Timestamp,
    ) -> StoreFuture<'a, bool>;
}

/// A deterministic in-memory adapter.
#[derive(Debug, Default)]
pub struct InMemoryShares {
    links: Mutex<BTreeMap<String, ShareRecord>>,
}

impl InMemoryShares {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }
}

/// Take the lock, recovering from a poisoned mutex.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl ShareStore for InMemoryShares {
    fn issue(&self, record: ShareRecord) -> StoreFuture<'_, IssueOutcome> {
        Box::pin(async move {
            let mut links = lock(&self.links);
            let std::collections::btree_map::Entry::Vacant(slot) =
                links.entry(record.opaque_id.clone())
            else {
                tracing::info!(
                    owner = %record.owner_id,
                    "a share link was refused: its opaque id is already held"
                );
                return Ok(IssueOutcome::Conflict);
            };
            tracing::info!(
                owner = %record.owner_id,
                serves = record.serves.len(),
                "a share link was issued"
            );
            slot.insert(record);
            Ok(IssueOutcome::Issued)
        })
    }

    fn resolve<'a>(&'a self, opaque_id: &'a str) -> StoreFuture<'a, Option<ShareRecord>> {
        Box::pin(async move { Ok(lock(&self.links).get(opaque_id).cloned()) })
    }

    fn revoke<'a>(
        &'a self,
        owner: &'a UserId,
        opaque_id: &'a str,
        at: Timestamp,
    ) -> StoreFuture<'a, bool> {
        Box::pin(async move {
            let mut links = lock(&self.links);
            let Some(record) = links.get_mut(opaque_id) else {
                return Ok(false);
            };
            if &record.owner_id != owner || record.revoked_at.is_some() {
                return Ok(false);
            }
            record.revoked_at = Some(at);
            tracing::info!(%owner, "a share link was revoked");
            Ok(true)
        })
    }

    fn live_of<'a>(
        &'a self,
        owner: &'a UserId,
        now: Timestamp,
        after: Option<&'a str>,
    ) -> StoreFuture<'a, LivePage> {
        Box::pin(async move {
            let links = lock(&self.links)
                .values()
                .filter(|record| &record.owner_id == owner && record.is_live_at(now))
                .filter(|record| after.is_none_or(|after| record.opaque_id.as_str() > after))
                .take(LIVE_PAGE_LINKS + 1)
                .map(|record| LiveShare {
                    opaque_id: record.opaque_id.clone(),
                    files: record
                        .serves
                        .iter()
                        .filter(|address| **address != record.metadata)
                        .cloned()
                        .collect(),
                    is_passphrase_protected: record.wrapped_secret.is_some(),
                    expires_at: record.expires_at,
                })
                .collect();
            Ok(page_of(links))
        })
    }

    fn holds_record<'a>(
        &'a self,
        address: &'a ContentAddress,
        now: Timestamp,
    ) -> StoreFuture<'a, bool> {
        Box::pin(async move {
            Ok(lock(&self.links)
                .values()
                .any(|record| record.is_live_at(now) && &record.metadata == address))
        })
    }
}

/// The share module's collaborators.
#[derive(Debug, Clone)]
pub struct ShareContext {
    shares: Arc<dyn ShareStore>,
    blobs: Arc<dyn crate::blob::BlobStore>,
    clock: Arc<dyn crate::store::Clock>,
    served: ServedBudgets,
}

/// How many bytes the public share path serves, in kibibytes an hour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServedBudgets {
    /// To one source address, across every link.
    pub per_source: Budget,
    /// Through one link, to every source.
    pub per_link: Budget,
}

impl Default for ServedBudgets {
    fn default() -> Self {
        Self {
            per_source: budgets::SHARE_SOURCE_KIBIBYTES,
            per_link: budgets::SHARE_LINK_KIBIBYTES,
        }
    }
}

impl ShareContext {
    /// Assembles the module.
    pub fn new(
        shares: Arc<dyn ShareStore>,
        blobs: Arc<dyn crate::blob::BlobStore>,
        clock: Arc<dyn crate::store::Clock>,
    ) -> Self {
        Self {
            shares,
            blobs,
            clock,
            served: ServedBudgets::default(),
        }
    }

    /// The same module serving as many bytes as `served` allows.
    #[must_use]
    pub fn with_served_budgets(mut self, served: ServedBudgets) -> Self {
        self.served = served;
        self
    }

    /// How many bytes the public path may serve.
    pub fn served_budgets(&self) -> ServedBudgets {
        self.served
    }

    /// Where links live.
    pub fn shares(&self) -> &dyn ShareStore {
        self.shares.as_ref()
    }

    /// The blob store a share serves ciphertext from.
    pub fn blobs(&self) -> &dyn crate::blob::BlobStore {
        self.blobs.as_ref()
    }

    /// A handle on the store, for a source that outlives the request borrow.
    pub fn blob_handle(&self) -> Arc<dyn crate::blob::BlobStore> {
        Arc::clone(&self.blobs)
    }

    /// The clock liveness is decided against.
    pub fn clock(&self) -> &dyn crate::store::Clock {
        self.clock.as_ref()
    }
}

#[cfg(test)]
mod tests;

//! Key-free ranged blob serving — the read side of the store.
//!
//! Resolves a bare **content address** to a serve decision. The server holds no key, so it
//! serves opaque ciphertext octets and never plaintext; what it decides is not *what* the bytes
//! are but whether they may be handed over at all, composed from the same facts storage
//! verification tracks: `indexed ∧ live ∧ present`.
//!
//! # The status taxonomy is the contract
//!
//! | Resolution | Status | Meaning to a client |
//! | --- | --- | --- |
//! | [`ServeResolution::Serve`] | `200`, or `206` for a range | present ∧ indexed ∧ retrievable ∧ the caller's |
//! | [`ServeResolution::AwaitingUpload`] | `409` | nothing references the address **yet** — the caller's own device has an upload of exactly these bytes in flight. **Transient**, so the client waits |
//! | [`ServeResolution::NotFound`] | `404` | no live reference names the address, or it is malformed |
//! | [`ServeResolution::Gone`] | `410` | referenced but not retrievable per policy — **permanent**, so the client degrades to a lower representation |
//! | [`ServeResolution::ScopeInsufficient`] | `403` | a peer's capability does not cover this blob's role |
//!
//! Three distinct facts collapse into that one `410` — a deleted asset whose retention window
//! has closed, a blob awaiting collection, and a moderation hold — and they collapse
//! deliberately. The client's action is
//! identical in all three (stop asking, degrade), and a status that told an anonymous fetcher
//! *which* it was would turn this path into a moderation oracle: whether a given asset was
//! taken down is exactly what a takedown does not owe a peer. The distinction is in the log
//! line and, for the owner, in the audit record — not on the wire.
//!
//! # Where the transient `409` comes from, and where it deliberately does not
//!
//! An original that is legitimately still uploading is `409` and **transient**, explicitly not
//! the permanent `410`, so a client waits instead of degrading to a thumbnail forever. The port
//! could not render it at first, because the index learns a blob's address at **finalization**:
//! a reference that exists always has its bytes, and bytes that are missing have no reference —
//! "served" and "unknown", never "still coming". It was deleted rather than declared and left
//! dark, which is the rule that a status is declared only when the server can produce it.
//!
//! **The declaration turned out to be somewhere it already was.** The obvious fix was to record
//! a *declared* original in the asset index at reservation. That is the Salvo schema, and it
//! is worse than it looks:
//!
//! - an abandoned session would leave a reference promising an original forever, turning the
//!   transient `409` into a permanent one — the precise failure the `409`/`410` split exists to
//!   prevent — so it would need a lifetime and a reconciliation of its own;
//! - and every in-flight upload would become a **reference with no bytes**, which is exactly
//!   what the integrity scrub is built to report as a dangling reference. The fix
//!   would have made a normal Tuesday afternoon look like corruption.
//!
//! An active upload session declaring that hash already *is* the promise. It already carries a
//! bounded lifetime (24 hours, `LIFETIME_CAP`), is already reconciled by the discard worker, and
//! is already removed when the upload is abandoned. So the resolution asks
//! [`UploadSessionStore::pending_for_address`](crate::store::UploadSessionStore::pending_for_address)
//! when nothing references an address, and the promise cannot outlive the thing that made it.
//!
//! **It is scoped to the caller's own uploads.** Unscoped, the `409` would tell any
//! authenticated caller who can name a hash that *somebody, somewhere* is uploading those exact
//! bytes. That is a small cross-account signal for no gain: the case the transient answer exists
//! for is a second device of the **same account** fetching an original the first one is still
//! sending, having learned its address from the signed manifest. So it is keyed on the session's
//! **uploader** rather than on the owner it is filed under (#462): a writer member's session is
//! filed under the album owner, and it is the member's other device that waits on it. Everyone
//! else — the album owner, a sharee, a federated peer — gets the `404` and waits for the feed's
//! `original_held` to flip instead.
//!
//! # Resolution order, and why it is an order
//!
//! A malformed address is unknown **before any read**, so this path is not an oracle over
//! arbitrary strings. A reference is looked up **before** the store is touched, so a fetch for
//! an address nothing references never reaches the bytes. Only then is presence asked about.
//!
//! # What is disclosed, stated plainly
//!
//! **An account fetches the blobs of its own assets and of the albums it is currently a member
//! of, and nothing else.** An earlier contract let any authenticated account fetch any live
//! address it could name, defended as a capability model — a content address is the hash of
//! ciphertext, so producing one without holding the bytes is producing a preimage. The defence
//! is not wrong and it is not the contract, and it stacks badly besides: an address that leaks
//! once is a permanent capability, because the address never changes.
//!
//! The decision is [`ReadAuthority`]'s, asked **first**, and asked of **every** reference the
//! index holds to the address (#462): the same ciphertext can be held by unrelated owners, and
//! the caller is entitled through whichever holder grants it, not through whichever sorts first.
//! A former member of the album — an account the owner's roster once named and no
//! longer does — is answered [`ServeResolution::Forbidden`], the `403` the download contract
//! describes as an authorization change; everyone else with no relationship is told exactly
//! what a caller naming an unknown address is told. See [`crate::serve::authority`] for why the
//! `403`/`404` boundary is drawn there and not one step further out, and [`crate::membership`]
//! for where the fact behind the `403` comes from.
//!
//! # A peer reads through the same path
//!
//! A federated peer presenting a capability on `GET /v1/blob/{hash}` resolves here too, as
//! [`ReadPrincipal::Peer`], and every rule above holds unchanged: the authority is asked first,
//! so a takedown `410` is still only legible to a reader entitled to the bytes. Two things
//! differ, and both are the principal's rather than the path's. The transient `409` is not
//! offered to a peer — it reports the *caller's own device* still sending the bytes, and a peer
//! has no device here — so a peer gets the `404` an unreferenced address gets and waits for the
//! feed's `original_held` to flip. And the authority may answer a fourth way,
//! [`ServeResolution::ScopeInsufficient`], when the grant's scope does not cover the blob's
//! role.
//!
//! Non-accounts are not locked out of shared content either: `/s/{id}/blob/{hash}` serves
//! exactly the addresses a share link enumerates, and the drop surface serves its own. A share
//! link asks [`shareable`] whether its issuer could still read the blob; the drop surface does not
//! route through here.
//!
//! # Trash is readable until its window closes (#1192)
//!
//! A `delete` moves an asset to trash, recoverable by a `trash-restore` until the
//! `retention_until` its signed record fixed. Until then the asset's blobs — its records, the
//! superseded ones included, its live metadata blob, its original and its derivatives — serve to
//! exactly the readers the live asset served, because a device that first sees the asset at its
//! `delete` must fetch them to adopt the asset and restore it. The window is
//! [`BlobReference::readable_at`], the one definition the restore is refused by, so no instant
//! serves a blob of an asset whose restore it would refuse. Past the window the asset's blobs are
//! the tombstone `410` until a purge drops their references, after which the address is unknown.
//! The authority is still asked first: a stranger is told `404` and a former member `403`,
//! whether the asset is live, in trash or past its window.
//!
//! # What is missing, and owned elsewhere
//!
//! - **Moderation takedown** is served: an asset under a
//!   [`ServingHold`](crate::index::ServingHold) is refused `410` before any byte is touched.
//!   The bytes stay exactly where they are — a takedown is a serving constraint and not a
//!   destruction — so this answer can only come from the index, never from the store.
//! - **GC state** is served: a blob the collector has marked is refused `410` while
//!   its bytes are still on disk, because those bytes are on their way out and a client that
//!   fetched them would be caching something about to vanish. Checked *before* the store is
//!   touched, so a marked blob's bytes are never read.
//!
//! A **quarantined** blob needs no check here and gets none: [`crate::blob::BlobStore::quarantine`]
//! moves the bytes out of the store, so a quarantined address presents as a reference with no
//! bytes and resolves to `Gone` through the dangling-reference arm. One less thing to keep in
//! step, and it is a property of the port rather than a coincidence.

use std::sync::Arc;

use bytes::Bytes;
use capsule_core::crypto::encryption::{
    BlobHeader, BlobKind, CIPHERTEXT_CHUNK, HEADER_LEN, chunk_hash,
};
use kynos::response::range::source::ByteSource;

pub mod authority;

pub use self::authority::{
    BlobReadAccess, MembershipAuthority, ReadAuthority, ReadAuthorityError, ReadAuthorityFuture,
    ReadPrincipal, membership_reads,
};
use crate::blob::{BlobError, BlobStore, ContentAddress};
use crate::index::{AssetIndex, AssetState, BlobReference};
use crate::loss::ReadFailures;
use crate::share::ShareRecord;
use crate::store::{Clock, OwnerId, StoreError, UserId};

/// The media serving module's collaborators, as one injectable value.
///
/// The **same** index the feed reads and the upload path writes: a feed entry names an address
/// and this is what turns that name into bytes, so two indexes would mean a feed that points at
/// blobs this surface calls unknown.
#[derive(Debug, Clone)]
pub struct ServeContext {
    index: Arc<dyn AssetIndex>,
    blobs: Arc<dyn BlobStore>,
    marks: Arc<dyn crate::gc::CollectionStore>,
    uploads: Arc<dyn crate::store::UploadSessionStore>,
    authority: Arc<dyn ReadAuthority>,
    clock: Arc<dyn Clock>,
    failures: ReadFailures,
}

impl ServeContext {
    /// Assembles the module from its collaborators.
    ///
    /// `clock` is the server's, and it is what decides whether a trashed asset's retention
    /// window is still open — the same clock the lifecycle route stamps a `trash-restore` with,
    /// so a fetch and a restore at one instant agree about the window.
    pub fn new(
        index: Arc<dyn AssetIndex>,
        blobs: Arc<dyn BlobStore>,
        marks: Arc<dyn crate::gc::CollectionStore>,
        uploads: Arc<dyn crate::store::UploadSessionStore>,
        authority: Arc<dyn ReadAuthority>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            failures: ReadFailures::new(index.clone(), blobs.clone(), clock.clone()),
            index,
            blobs,
            marks,
            uploads,
            authority,
            clock,
        }
    }

    /// The server's clock, which a trashed asset's retention window is judged against.
    pub fn clock(&self) -> &dyn Clock {
        self.clock.as_ref()
    }

    /// The asset index the reference lookup reads.
    pub fn index(&self) -> &dyn AssetIndex {
        self.index.as_ref()
    }

    /// The blob store the bytes come from.
    pub fn blobs(&self) -> &dyn BlobStore {
        self.blobs.as_ref()
    }

    /// The collector's marks.
    pub fn marks(&self) -> &dyn crate::gc::CollectionStore {
        self.marks.as_ref()
    }

    /// The upload sessions, which are where an unfinalized blob's promise lives.
    ///
    /// The **same** store the upload routes open sessions in, for the same reason the index is
    /// the same one the feed reads: two stores would mean a transient answer about an upload
    /// nobody is making.
    pub fn uploads(&self) -> &dyn crate::store::UploadSessionStore {
        self.uploads.as_ref()
    }

    /// Who may read a blob.
    pub fn authority(&self) -> &dyn ReadAuthority {
        self.authority.as_ref()
    }

    /// A handle to the store, for a [`BlobSource`] that outlives the request borrow.
    pub fn blob_handle(&self) -> Arc<dyn BlobStore> {
        Arc::clone(&self.blobs)
    }

    /// Where a read that failed is reported (#1370).
    pub fn failures(&self) -> &ReadFailures {
        &self.failures
    }
}

/// What the server decided about one content address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeResolution {
    /// Present ∧ indexed ∧ retrievable — serve these bytes, ranged.
    Serve {
        /// The address to read from.
        address: ContentAddress,
        /// Its complete length, which every `Range` offset is relative to.
        size: u64,
        /// The account the holder it is served through is filed under — whose blob it is, for
        /// the activity event a peer's fetch records. Never put on the wire.
        owner: crate::store::OwnerId,
    },
    /// Nothing references the address **yet**, and the caller has an upload of exactly these
    /// bytes in flight.
    ///
    /// Transient. The client waits and retries rather than degrading, which is the whole reason
    /// this is not folded into [`Self::NotFound`].
    AwaitingUpload {
        /// The session that promised the bytes, for the log line. Never put on the wire: it is
        /// another device's upload identifier and the fetcher has no use for it.
        upload: crate::store::UploadId,
    },
    /// No live reference names the address, it is not an address at all, or the caller has no
    /// relationship to the asset that holds it.
    NotFound,
    /// The caller once had access to the album that holds it and does not now.
    ///
    /// The one refusal that discloses the address is live, and it discloses it only to an
    /// account the server holds a revoked membership row for. Decided **before** every policy
    /// refusal below, so a former member learns nothing about holds or deletions either.
    Forbidden,
    /// The reader is entitled to the album but its grant does not cover this blob's role.
    ///
    /// Only a peer under a capability reaches it. Decided in the same place as
    /// [`Self::Forbidden`] and for the same reason: it is an authorization answer, and it is
    /// given only to a reader that already knows the asset is there.
    ScopeInsufficient,
    /// Referenced but not retrievable per policy: a deleted asset past its retention window, a
    /// held one, a blob awaiting collection, or a dangling reference.
    Gone,
}

/// A collaborator could not answer, so nothing was decided.
#[derive(Debug, thiserror::Error)]
#[error("the blob could not be resolved: {0}")]
pub struct ServeUnavailable(String);

/// Resolve `hash` to a serve decision.
///
/// # Errors
///
/// Returns [`ServeUnavailable`] when the index or the blob store could not answer — never for a
/// blob that is simply absent, which is a decision rather than a failure.
#[tracing::instrument(skip(context), fields(hash = %hash, reader = %principal))]
pub async fn resolve(
    context: &ServeContext,
    principal: ReadPrincipal<'_>,
    hash: &str,
) -> Result<ServeResolution, ServeUnavailable> {
    // A string that is not a content address can address no committed blob. Answered as
    // unknown before any lookup, so this is not an oracle over arbitrary input.
    let Ok(address) = ContentAddress::parse(hash) else {
        tracing::trace!("a malformed content address is unknown, not a bad request");
        return Ok(ServeResolution::NotFound);
    };

    let references = context
        .index()
        .find_references(&address)
        .await
        .map_err(|error| {
            tracing::error!(%error, "the asset index could not resolve a content address");
            ServeUnavailable("the index could not answer".to_owned())
        })?;

    if references.is_empty() {
        // Nothing references it. Before answering "unknown", ask whether the caller's own
        // account is in the middle of putting it there — the difference between
        // "never heard of it" and "your other device is still sending it" is the difference
        // between a client degrading permanently and a client waiting. Asked only for an
        // account: a peer has no upload here, and offering it the answer would report on
        // somebody else's transfer.
        //
        // Keyed on the **uploader**, not on the owner the session is filed under (#462): a
        // writer member's session is filed under the album owner, and the device waiting on it
        // is the member's own, not the owner's.
        if let Some(account) = principal.own_account()
            && let Some(upload) = context
                .uploads()
                .pending_for_address(&UserId::new(account.as_str()), hash)
                .await
                .map_err(|error| {
                    tracing::error!(%error, "the upload sessions could not be asked about an address");
                    ServeUnavailable("the upload sessions could not answer".to_owned())
                })?
        {
            tracing::debug!(%upload, "the address is not referenced yet: an upload is in flight");
            return Ok(ServeResolution::AwaitingUpload { upload });
        }
        tracing::debug!("no live reference names the address");
        return Ok(ServeResolution::NotFound);
    }

    // Who is asking. **First among the refusals**, and the order is the security
    // property: every answer below this line — the takedown `410`, the tombstone `410`, the
    // collection `410`, the dangling `410` — is a fact about somebody's asset, and a caller with
    // no relationship to it must not be able to read any of them off the status line. Deciding
    // ownership last would have turned this path into an oracle that reports on other accounts'
    // deletions.
    //
    // `now` is read once, so the fold and the tombstone check below judge every holder's
    // retention window at the same instant.
    let now = context.clock().now();
    let reference = match decide_over_holders(context, principal, references, now).await? {
        Ok(reference) => reference,
        Err(refusal) => return Ok(refusal),
    };

    // Moderation takedown. First among the refusals and **before any read**: a held
    // asset's bytes are on disk and completely intact — the hold is a serving constraint, not a
    // destruction — so nothing about the store can produce this answer and it has to come from
    // the index. `410` rather than `404` is the moderation doc's explicit per-surface rule:
    // capability-URL serving answers `404` because it must not confirm a URL ever existed,
    // while a takedown signals removal of content the fetcher already knows about.
    if let Some(hold) = reference.hold {
        tracing::info!(
            asset = %reference.asset_id,
            hold = hold.as_str(),
            "a blob under a serving hold was refused; its bytes are untouched"
        );
        return Ok(ServeResolution::Gone);
    }

    // A deleted asset whose retention window has closed is gone, not unknown: the client that
    // already has the asset must learn to stop asking, and `410` is what tells it to. Inside the
    // window the asset is in trash, a signed delete its reader can still undo (#1192), so its
    // blobs serve on to the readers entitled to it: a device that first sees the asset at its
    // `delete` fetches the records, the live metadata blob and the original it needs to adopt
    // the asset and sign the `trash-restore`. A purged asset holds no reference, so it was
    // answered as unknown above.
    if reference.state == AssetState::Tombstoned {
        if !reference.readable_at(now) {
            tracing::info!(
                asset = %reference.asset_id,
                retention_until = ?reference.retention_until,
                "a deleted asset's blob was refused: its retention window has closed"
            );
            return Ok(ServeResolution::Gone);
        }
        tracing::debug!(
            asset = %reference.asset_id,
            role = reference.role.as_str(),
            retention_until = ?reference.retention_until,
            "a trashed asset's blob is served inside its retention window"
        );
    }

    // Mid-collection. Decided before the store is touched, so a marked blob's bytes
    // are never read — the bytes are still there, and that is exactly why the check has to come
    // from the mark rather than from their presence.
    if context
        .marks()
        .marked_since(&address)
        .await
        .map_err(|error| {
            tracing::error!(%error, "the collector's marks could not be read");
            ServeUnavailable("the collection marks could not be read".to_owned())
        })?
        .is_some()
    {
        tracing::info!(asset = %reference.asset_id, "a blob awaiting collection was refused");
        return Ok(ServeResolution::Gone);
    }

    let stat = context.blobs().stat(&address).await.map_err(|error| {
        tracing::error!(%error, "the blob store could not stat an address");
        ServeUnavailable("the blob store could not answer".to_owned())
    })?;

    if let Some(stat) = stat {
        tracing::trace!(
            role = reference.role.as_str(),
            size = stat.size,
            "serving ciphertext"
        );
        return Ok(ServeResolution::Serve {
            address,
            size: stat.size,
            owner: reference.owner_id,
        });
    }

    // No bytes behind a live reference, and this stays `Gone` unconditionally. A reference is
    // written at finalization, *after* the bytes commit, so a reference without bytes means the
    // bytes were removed — never that they have not arrived. That is why the transient
    // "still arriving" answer is decided in the no-reference arm above and not here: putting it
    // here would require the index to hold references to bytes that do not exist yet, which is
    // the shape the integrity scrub reports as corruption.
    tracing::warn!(
        asset = %reference.asset_id,
        role = reference.role.as_str(),
        original_held = reference.original_held,
        "a referenced blob is missing from the store: dangling reference"
    );
    crate::loss::missing(context.index(), context.blobs(), &address, now)
        .await
        .map_err(|error| {
            tracing::error!(%error, %address, "a missing blob could not be recorded as lost");
            ServeUnavailable("the loss could not be recorded".to_owned())
        })?;
    Ok(ServeResolution::Gone)
}

/// Whether an asset references `address`, or did until it was purged or replaced (#1372).
///
/// Such an address is never a share link's own record: its bytes are served through an asset or not
/// at all. The references are read first. A purge drops them and records that it did in one write,
/// so whichever side of a purge this falls on, one of the two reads sees the asset.
///
/// # Errors
///
/// Propagates the index's failure.
pub async fn is_an_assets(
    index: &dyn AssetIndex,
    address: &ContentAddress,
) -> Result<bool, StoreError> {
    Ok(index.reference_count(address).await? > 0 || index.let_go(address).await?)
}

/// Whether the share link `link` may serve `address` now (#1372).
///
/// The issuer cannot lend out more than it could read: an address is served only while the issuer
/// is entitled to an asset that references it, is under no serving hold and is live, or in trash
/// inside its window. An address **no** asset references is refused, with one exception: the link's
/// own sealed metadata record, which is no asset's and never was. The issuing client chooses what
/// it names as its record, so an address an asset let go of is refused there too: a purge does not
/// bring back what a takedown or a closed window took away.
///
/// # Errors
///
/// Returns [`ServeUnavailable`] when the index or the authority could not answer.
#[tracing::instrument(skip_all, fields(issuer = %link.owner_id, %address))]
pub async fn shareable(
    context: &ServeContext,
    link: &ShareRecord,
    address: &ContentAddress,
) -> Result<bool, ServeUnavailable> {
    let references = context
        .index()
        .find_references(address)
        .await
        .map_err(|error| {
            tracing::error!(%error, "the asset index could not resolve a shared address");
            ServeUnavailable("the index could not answer".to_owned())
        })?;
    if references.is_empty() {
        // Asked after the references, so a purge between the two reads is seen here.
        let own_record = *address == link.metadata
            && !context.index().let_go(address).await.map_err(|error| {
                tracing::error!(%error, "the asset index could not say whether an asset let a shared address go");
                ServeUnavailable("the index could not answer".to_owned())
            })?;
        if !own_record {
            tracing::info!("a shared blob that no asset references any more was refused");
        }
        return Ok(own_record);
    }
    let now = context.clock().now();
    let issuer = OwnerId::new(link.owner_id.as_str());
    let decided =
        decide_over_holders(context, ReadPrincipal::Account(&issuer), references, now).await?;
    let serves =
        decided.is_ok_and(|reference| reference.hold.is_none() && reference.readable_at(now));
    if !serves {
        tracing::info!("a shared blob is held, deleted or no longer the issuer's to read");
    }
    Ok(serves)
}

/// Fold the read authority over every holder of an address (#462).
///
/// The same ciphertext can be held by assets of unrelated owners in unrelated albums, and the
/// caller is entitled — or not — through each one separately. Judging only the holder that
/// sorted first answered an entitled member `404`, and a member who had once been removed from
/// the *other* album `403`. So every holder is asked, in the index's order (live before
/// tombstoned), and the strongest answer wins:
///
/// 1. a [`BlobReadAccess::Granted`] holder that is **servable** — under no serving hold, and
///    live or in trash inside its retention window ([`BlobReference::readable_at`] at `now`) —
///    serves at once. A granted holder that is held, or tombstoned past its window, is
///    remembered and the fold reads on, because a takedown or a closed window is a fact about
///    *that* asset: a caller also entitled through another servable holder is served from it,
///    exactly as every other reader of that asset is;
/// 2. else, if any holder's authority failed, an outage — see below;
/// 3. else the first granted holder, whose own `hold` and `state` then decide the `410`s, so an
///    owner fetching their deleted asset past its window still learns it is gone while a
///    stranger's live copy exists;
/// 4. else any [`BlobReadAccess::ScopeInsufficient`] — the reader is entitled to that album, so
///    a scope answer is truer than a revocation from some other album;
/// 5. else any [`BlobReadAccess::Revoked`] is [`ServeResolution::Forbidden`];
/// 6. else [`ServeResolution::NotFound`], byte-identical to an unknown address.
///
/// No holder's lifecycle facts are read before a grant, so the authority-first ordering holds
/// across holders exactly as it did for one. A collaborator failure is **deferred**, not
/// returned on the spot: an owner whose own copy sorts after another owner's must still be
/// served during a roster outage, because the owner's grant never asks the roster. Once no
/// holder grants servably, a failure on any holder is an outage and never a refusal — a `404`
/// because the second holder's roster was unreachable would be the outage-as-revocation
/// confusion [`ReadAuthorityError`] exists to prevent, and a permanent `410` from a held holder
/// would be wrong too when the unreachable holder might have served.
async fn decide_over_holders(
    context: &ServeContext,
    principal: ReadPrincipal<'_>,
    references: Vec<BlobReference>,
    now: jiff::Timestamp,
) -> Result<Result<BlobReference, ServeResolution>, ServeUnavailable> {
    let holders = references.len();
    let mut scope_insufficient = false;
    let mut revoked = false;
    let mut failed = false;
    let mut unservable_grant: Option<BlobReference> = None;
    for reference in references {
        let access = match context
            .authority()
            .blob_read_access(principal, &reference)
            .await
        {
            Ok(access) => access,
            Err(error) => {
                tracing::error!(
                    %error,
                    asset = %reference.asset_id,
                    "the read authority could not decide one holder of a blob fetch"
                );
                failed = true;
                continue;
            }
        };
        match access {
            BlobReadAccess::Granted if reference.hold.is_none() && reference.readable_at(now) => {
                tracing::trace!(
                    holders,
                    asset = %reference.asset_id,
                    "the caller is entitled through this holder"
                );
                return Ok(Ok(reference));
            }
            BlobReadAccess::Granted => {
                tracing::trace!(
                    holders,
                    asset = %reference.asset_id,
                    "the caller is entitled through a held or expired holder; reading on"
                );
                unservable_grant.get_or_insert(reference);
            }
            BlobReadAccess::ScopeInsufficient => scope_insufficient = true,
            BlobReadAccess::Revoked => revoked = true,
            BlobReadAccess::Unrelated => {}
        }
    }
    if failed {
        return Err(ServeUnavailable(
            "the read authority could not decide".to_owned(),
        ));
    }
    if let Some(reference) = unservable_grant {
        return Ok(Ok(reference));
    }
    let refusal = if scope_insufficient {
        ServeResolution::ScopeInsufficient
    } else if revoked {
        ServeResolution::Forbidden
    } else {
        ServeResolution::NotFound
    };
    tracing::debug!(
        holders,
        ?refusal,
        "no holder of the address grants the caller"
    );
    Ok(Err(refusal))
}

/// One blob, as a source Kynos can range over.
///
/// A [`ByteSource`] rather than a path, which is
/// what keeps ranged serving on the blob **port** instead of on the filesystem: an object-store
/// adapter serves resumable ranges with nothing above it changing, and a test serves them out
/// of a `BTreeMap`. Nothing here reads a whole blob into memory — the span asked for is the
/// span read.
#[derive(Debug)]
pub struct BlobSource {
    blobs: Arc<dyn BlobStore>,
    address: ContentAddress,
    size: u64,
    failures: Option<ReadFailures>,
}

impl BlobSource {
    /// A source over `address`, whose complete length has already been established.
    ///
    /// The length is passed in rather than re-`stat`ed because the resolution above already
    /// asked, and asking twice would let the two answers disagree.
    pub fn new(blobs: Arc<dyn BlobStore>, address: ContentAddress, size: u64) -> Self {
        Self {
            blobs,
            address,
            size,
            failures: None,
        }
    }

    /// Report a read that errors or comes up short to `failures`.
    #[must_use]
    pub fn reporting(mut self, failures: ReadFailures) -> Self {
        self.failures = Some(failures);
        self
    }
}

impl ByteSource for BlobSource {
    type Error = BlobError;

    async fn complete_length(&self) -> Result<u64, Self::Error> {
        Ok(self.size)
    }

    async fn read_span(&self, first: u64, last: u64) -> Result<Bytes, Self::Error> {
        // Both offsets are within the length just reported, so the span is the store's window
        // clamp away from being safe — `read_at` clamps rather than refusing.
        let span =
            usize::try_from(last.saturating_sub(first).saturating_add(1)).unwrap_or(usize::MAX);
        let read = self.blobs.read_at(&self.address, first, span).await;
        let whole = matches!(&read, Ok(Some(bytes)) if bytes.len() == span);
        if !whole && let Some(failures) = &self.failures {
            tracing::warn!(address = %self.address, first, last, "a read of a stored blob failed or came up short");
            failures.report(&self.address);
        }
        let bytes = read?
            // The blob was there when it was stat'd and is not there now — a delete or a GC
            // sweep raced this read. Reported as the store failing to read, which is what it
            // is; the response is already committed to a status by then.
            .ok_or_else(|| BlobError::Backend {
                operation: "read a span of a blob that vanished mid-response",
                detail: format!("{} is no longer present", self.address),
            })?;
        Ok(Bytes::from(bytes))
    }
}

/// The leaf hashes of a STREAM file's ciphertext chunks as a ranged source, derived from the
/// stored bytes as they are asked for. Answering a range reads only the chunks it covers.
pub struct ChunkHashSource {
    blob: BlobSource,
    chunks: u64,
}

impl ChunkHashSource {
    /// The bytes of one leaf.
    const LEAF: u64 = 32;

    /// The hashes of the file `blob` serves, or `None` when it is no file of chunks: a metadata
    /// blob, a manifest, or bytes this build cannot read the header of.
    ///
    /// # Errors
    ///
    /// The store's own failure to read the header.
    pub async fn open(blob: BlobSource) -> Result<Option<Self>, BlobError> {
        let body = blob.size.saturating_sub(HEADER_LEN as u64);
        if body == 0 {
            return Ok(None);
        }
        let first = blob.read_span(0, HEADER_LEN as u64 - 1).await?;
        let is_file = BlobHeader::parse(&first).is_ok_and(|header| header.kind == BlobKind::Stream);
        Ok(is_file.then(|| Self {
            blob,
            chunks: body.div_ceil(CIPHERTEXT_CHUNK as u64),
        }))
    }
}

impl ByteSource for ChunkHashSource {
    type Error = BlobError;

    async fn complete_length(&self) -> Result<u64, Self::Error> {
        Ok(self.chunks * Self::LEAF)
    }

    async fn read_span(&self, first: u64, last: u64) -> Result<Bytes, Self::Error> {
        let (from, to) = (first / Self::LEAF, last / Self::LEAF);
        let mut leaves = Vec::new();
        for index in from..=to {
            let start = HEADER_LEN as u64 + index * CIPHERTEXT_CHUNK as u64;
            let end = (start + CIPHERTEXT_CHUNK as u64).min(self.blob.size) - 1;
            let chunk = self.blob.read_span(start, end).await?;
            leaves.extend_from_slice(&chunk_hash(&chunk).0);
        }
        let skip = usize::try_from(first - from * Self::LEAF).unwrap_or(usize::MAX);
        let len = usize::try_from(last - first + 1).unwrap_or(usize::MAX);
        Ok(Bytes::from(leaves).slice(skip..skip + len))
    }
}

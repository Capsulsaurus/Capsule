//! The master-key escrow — the one blob a server holds that can reconstruct a
//! library, and cannot read.
//!
//! # What is stored, and what the server knows about it
//!
//! The account master key, wrapped under a key derived from the user's recovery secret, and the
//! account's sealed identity, which that master key opens. The server never derives, never
//! unwraps, and cannot tell a real wrap from random noise of the same length. The entropy floor
//! design/backup-recovery.md sets on the recovery secret is enforced *client-side*.
//!
//! What the server does judge is **who stores**, because a store destroys what was there. Each
//! one carries a signed statement ([`capsule_core::crypto::escrow_write`]) naming the slot, the
//! blob's hash and the next generation, and [`authority`] decides whether it takes effect at
//! once, waits out [`ESCROW_LOCK`](authority::ESCROW_LOCK) or is refused.
//!
//! # Single active escrow, and why replacement is one operation
//!
//! There is exactly one escrow per account, and storing a new one **deletes the old in the same
//! operation**. That is the guided re-wrap contract: after a failed-verification threshold a
//! client mints a fresh recovery secret, re-wraps the *same* master key, and replaces the blob —
//! and the whole point is that the lost secret then unwraps nothing. A store that kept both, or
//! that deleted-then-wrote, would leave a window in which the old secret still works, or worse,
//! a window in which neither does and the account has no recovery path at all.
//!
//! So [`EscrowStore::store_root`] is a replace, not an insert plus a delete, and every adapter
//! owes atomicity across it. The wrapped master key and the identity it opens are one record for
//! the same reason: after a crash, neither may be found without the one that fits it.
//!
//! # It is not versioned, and that is deliberate
//!
//! Keeping the previous escrow "just in case" sounds prudent and is the opposite: rotation
//! happens precisely when the user believes the old secret is lost or compromised, and a server
//! that retained the blob it unwraps would preserve exactly the artifact the rotation exists to
//! destroy. Recovery from a bad rotation is the backup *artifact*, which the user holds.
//!
//! A change that waits is held beside the escrow in force until it takes effect or the recovery
//! key overrides it. Nothing runs when the wait ends: [`RootSlot::settle`] is applied at each
//! read and each store, so the answer depends on the clock alone.
//!
//! # Album keys ride beside it, one slot per album (#741)
//!
//! The master key and the identity open a recovered library as the account, but its albums'
//! content keys (AMKs) are random per album and epoch, so a library holding only those two can
//! open none of the account's assets. Each album's whole key state — every epoch's AMK, its
//! signing seeds and its authority — is therefore held here as well, sealed by the client under
//! the master key ([`EscrowStore::store_album_keys`], [`EscrowStore::list_album_keys`]).
//!
//! It is no second root: whoever can open one could open the escrow
//! already. There is one slot **per album**, not per account, because albums are created
//! and rotated independently and one device rewriting a single blob for every album would drop
//! the albums another device had escrowed since. Each slot is still replaced by one operation,
//! never versioned, and opaque; a device signs the store, and a client re-stores an album's slot whenever its state changes.
//!
//! # Adapters
//!
//! [`InMemoryEscrow`] is the deterministic double and [`PostgresEscrow`] the durable adapter;
//! both pass the one suite in [`conformance`].

pub mod authority;
pub mod conformance;
pub mod postgres;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use capsule_core::crypto::escrow_write::follows;
use jiff::Timestamp;

pub use self::postgres::PostgresEscrow;
use crate::store::{AlbumId, StoreFuture, UserId};

/// The largest escrow blob this server will accept.
///
/// A wrapped 32-byte master key with a KDF header and an AEAD tag is a few hundred bytes; 64 KiB
/// is orders of magnitude past any version of that and still small enough that storing one
/// costs nothing. Coarse on purpose — a tight bound would be a format check, and the server has
/// no business knowing the format.
pub const MAX_ESCROW_BYTES: usize = 64 * 1024;

/// The largest album key escrow this server will accept.
///
/// Larger than [`MAX_ESCROW_BYTES`] because an album's escrow grows with its history: each
/// epoch adds an AMK, a hybrid write-tier key and an admin signature over it, a few KiB in all,
/// so 512 KiB holds on the order of a hundred epochs. Still coarse — the server does not know
/// the format — and below the bounded body cap the store route is mounted under, so a breach
/// is this module's coded `400` rather than the transport's uncoded `413`.
pub const MAX_ALBUM_KEY_ESCROW_BYTES: usize = 512 * 1024;

const _: () = assert!(
    (MAX_ALBUM_KEY_ESCROW_BYTES as u64) < crate::limits::MAX_BOUNDED_BODY_BYTES,
    "an album key escrow at the ceiling must fit under the bounded body cap"
);

/// The most album key escrows one account may hold.
///
/// Album key slots are never deleted (a delete would be a way to remove an album's last
/// recovery path with a stolen session token), so without a bound an account could grow its
/// rows without limit, one canonical album id at a time. Far past any personal library's album
/// count; a store that would open slot `MAX_ESCROWED_ALBUMS + 1` is refused, while replacing an
/// existing slot never is on count.
pub const MAX_ESCROWED_ALBUMS: usize = 4096;

/// The most bytes one account's album key escrows may hold together.
///
/// Bounds the listing a client fetches before every push as well as the storage: 32 MiB of blobs
/// is about 43 MiB of base64 JSON, and a typical album escrow is a few KiB, so a library reaches
/// it only with thousands of long-lived, often-rotated albums. Counted after the store — the
/// slot being replaced counts at its new size, so shrinking one always fits.
pub const MAX_ALBUM_KEY_ESCROW_TOTAL_BYTES: usize = 32 * 1024 * 1024;

/// Whether an account whose **other** album key slots number `other_slots` and hold
/// `other_bytes` may store a slot of `new_bytes`: the count and total after the store stay
/// within [`MAX_ESCROWED_ALBUMS`] and [`MAX_ALBUM_KEY_ESCROW_TOTAL_BYTES`].
pub fn album_keys_fit(other_slots: usize, other_bytes: usize, new_bytes: usize) -> bool {
    other_slots < MAX_ESCROWED_ALBUMS
        && other_bytes.saturating_add(new_bytes) <= MAX_ALBUM_KEY_ESCROW_TOTAL_BYTES
}

/// What storing an album key escrow did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlbumKeysStored {
    /// The slot holds the new blob; whether it displaced an earlier one.
    Stored(Replaced),
    /// Refused, with nothing written: the account's album key escrows would pass
    /// [`MAX_ESCROWED_ALBUMS`] or [`MAX_ALBUM_KEY_ESCROW_TOTAL_BYTES`].
    Full,
    /// Refused, with nothing written: the slot is at this generation, and the one submitted does
    /// not follow it.
    Conflict(u64),
}

/// The wrapped master key and the sealed identity of one account, as one store left them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootRecord {
    /// The account it belongs to.
    pub user_id: UserId,
    /// The [`RootEscrow`](capsule_core::crypto::escrow_write::RootEscrow), exactly as the client
    /// sent it.
    pub escrow: Vec<u8>,
    /// The generation its statement names; 0 for one stored before stores were signed.
    pub generation: u64,
    /// When the server accepted it.
    ///
    /// Served back so a client can tell whether its cached copy is the current one — the
    /// stale-cache rule in design/backup-recovery.md, which exists because a rotation from
    /// another device would otherwise manufacture false verification failures on this one.
    pub stored_at: Timestamp,
}

/// A change that waits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRoot {
    /// What will be in force.
    pub record: RootRecord,
    /// From when.
    pub effective_at: Timestamp,
}

/// An account's root slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootSlot {
    /// The escrow in force.
    pub current: RootRecord,
    /// The change that waits to replace it.
    pub pending: Option<PendingRoot>,
}

impl RootSlot {
    /// The slot as it stands at `now`: a change whose wait is over is the escrow in force, and
    /// what it replaced is gone.
    #[must_use]
    pub fn settle(self, now: Timestamp) -> Self {
        match self.pending {
            Some(pending) if pending.effective_at <= now => {
                tracing::info!(
                    user = %pending.record.user_id,
                    generation = pending.record.generation,
                    "an escrow change that waited is in force"
                );
                Self {
                    current: pending.record,
                    pending: None,
                }
            }
            _ => self,
        }
    }
}

/// What storing the root slot did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootStored {
    /// The new escrow is in force.
    Stored {
        /// Whether it displaced an earlier one.
        replaced: Replaced,
        /// Whether it overrode a change that was waiting.
        cancelled: bool,
    },
    /// The new escrow waits, in place of any that waited before it.
    Locked,
    /// Refused, with nothing written: the slot is at this generation, and the one submitted does
    /// not follow it.
    Conflict(u64),
}

/// Why an escrow was refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MalformedEscrow {
    /// An empty body is not a blob.
    #[error("an escrow blob cannot be empty")]
    Empty,
    /// Past the coarse ceiling.
    #[error("the escrow blob is {size} bytes, past the {ceiling}-byte ceiling")]
    TooLarge {
        /// How large it was.
        size: usize,
        /// The ceiling it was held to.
        ceiling: usize,
    },
}

/// Check the one thing the server is entitled to check.
///
/// # Errors
///
/// Returns [`MalformedEscrow`] for an empty body or one past [`MAX_ESCROW_BYTES`].
pub fn admissible(blob: &[u8]) -> Result<(), MalformedEscrow> {
    admissible_under(blob, MAX_ESCROW_BYTES)
}

/// [`admissible`] for an album key escrow, under [`MAX_ALBUM_KEY_ESCROW_BYTES`].
///
/// # Errors
///
/// Returns [`MalformedEscrow`] for an empty body or one past [`MAX_ALBUM_KEY_ESCROW_BYTES`].
pub fn admissible_album_keys(blob: &[u8]) -> Result<(), MalformedEscrow> {
    admissible_under(blob, MAX_ALBUM_KEY_ESCROW_BYTES)
}

/// Refuse an empty blob or one past `ceiling`.
fn admissible_under(blob: &[u8], ceiling: usize) -> Result<(), MalformedEscrow> {
    if blob.is_empty() {
        return Err(MalformedEscrow::Empty);
    }
    if blob.len() > ceiling {
        return Err(MalformedEscrow::TooLarge {
            size: blob.len(),
            ceiling,
        });
    }
    Ok(())
}

/// One album's key escrow: the album's whole key state, sealed by the client under the
/// account's master key. Opaque here, like every blob this module holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumKeyRecord {
    /// The account it belongs to.
    pub user_id: UserId,
    /// The album it is the keys of, as a canonical lowercase hyphenated UUID.
    pub album_id: AlbumId,
    /// The [`AlbumEscrow`](capsule_core::crypto::escrow_write::AlbumEscrow), exactly as the client
    /// sent it, or the sealed keys alone at generation 0.
    pub blob: Vec<u8>,
    /// The generation its statement names; 0 for one stored before stores were signed.
    pub generation: u64,
    /// When the server accepted it.
    pub stored_at: Timestamp,
}

/// Where escrowed master keys live.
pub trait EscrowStore: std::fmt::Debug + Send + Sync {
    /// Store `record` in the account's root slot, if the slot at `now` is still at `after`, the
    /// generation the caller judged it over (`None` for an empty slot), and `record` is above it.
    /// Which generation above it may be is [`authority::judge_root`]'s to say.
    ///
    /// Without `effective_at` it is in force at once: it replaces what was there and drops any
    /// change that waited. With it, it waits until then, replacing any change that waited before
    /// it, and what is in force stays.
    ///
    /// **One operation**, the generation check and the settling at `now` included. An adapter that
    /// deleted and then inserted would leave a window with no escrow at all, and one that inserted
    /// before deleting would leave a window in which the secret the user is rotating *away from*
    /// still works. Either is a recovery path the user did not ask for.
    fn store_root(
        &self,
        record: RootRecord,
        after: Option<u64>,
        now: Timestamp,
        effective_at: Option<Timestamp>,
    ) -> StoreFuture<'_, RootStored>;

    /// The account's root slot as it stands at `now`, or `None` where nothing is stored.
    fn fetch_root<'a>(
        &'a self,
        user: &'a UserId,
        now: Timestamp,
    ) -> StoreFuture<'a, Option<RootSlot>>;

    /// Store `record` as the key escrow of its album, replacing whatever that album's slot held,
    /// and report whether one was replaced. Its generation must follow the slot's
    /// ([`follows`]).
    ///
    /// The same one-operation replace, generation check included, that
    /// [`store_root`](Self::store_root) owes, in a slot per `(user, album)`: it never touches
    /// another album's slot or the root slot.
    ///
    /// Bounded per account: a store that would take the account's slots past
    /// [`album_keys_fit`] is [`AlbumKeysStored::Full`] and writes nothing. The bound is checked
    /// and the slot written in one critical section per account, so two concurrent stores cannot
    /// both pass a check only one of them fits.
    fn store_album_keys(&self, record: AlbumKeyRecord) -> StoreFuture<'_, AlbumKeysStored>;

    /// Every album key escrow held for `user`, sorted by album id; empty when there is none.
    fn list_album_keys<'a>(&'a self, user: &'a UserId) -> StoreFuture<'a, Vec<AlbumKeyRecord>>;
}

/// Whether storing an escrow displaced an earlier one.
///
/// Reported because the two are different events for a client: the first escrow completes
/// account setup, and a later one completes a *rotation* whose whole meaning is that the
/// previous secret has stopped working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replaced {
    /// This account had no escrow before.
    No,
    /// An earlier escrow was displaced and is gone.
    Yes,
}

/// What `slot`, already settled, becomes when `record` is stored in it, and what that did. The
/// slot is `None` when nothing is to be written.
fn place(
    slot: Option<RootSlot>,
    record: RootRecord,
    after: Option<u64>,
    effective_at: Option<Timestamp>,
) -> (Option<RootSlot>, RootStored) {
    let user = record.user_id.clone();
    let generation = record.generation;
    let held = slot.as_ref().map(|slot| slot.current.generation);
    let at = held.unwrap_or(0);
    if held != after || generation <= at {
        tracing::info!(%user, at, submitted = generation, ?after, "an escrow was refused: the slot moved on");
        return (None, RootStored::Conflict(at));
    }
    match (slot, effective_at) {
        (Some(slot), Some(effective_at)) => {
            tracing::warn!(%user, generation, %effective_at, restarted = slot.pending.is_some(), "an escrow change waits");
            let pending = Some(PendingRoot {
                record,
                effective_at,
            });
            (Some(RootSlot { pending, ..slot }), RootStored::Locked)
        }
        // Nothing is stored that a wait could protect.
        (None, _) => {
            tracing::info!(%user, generation, "an escrow was stored for the first time");
            let slot = RootSlot {
                current: record,
                pending: None,
            };
            let stored = RootStored::Stored {
                replaced: Replaced::No,
                cancelled: false,
            };
            (Some(slot), stored)
        }
        // The previous record is dropped here and nowhere retained. A "previous escrow" table
        // would preserve exactly the artifact a rotation exists to destroy.
        (Some(before), None) => {
            let cancelled = before.pending.is_some();
            tracing::info!(%user, generation, cancelled, "an escrow was replaced; the previous wrapped master key is gone");
            let slot = RootSlot {
                current: record,
                pending: None,
            };
            let stored = RootStored::Stored {
                replaced: Replaced::Yes,
                cancelled,
            };
            (Some(slot), stored)
        }
    }
}

/// A deterministic in-memory adapter.
///
/// One mutex over the whole map, which is what makes the replace atomic. A Postgres adapter gets
/// the same property from a single upsert — never a delete followed by an insert.
#[derive(Debug, Default)]
pub struct InMemoryEscrow {
    held: Mutex<BTreeMap<UserId, RootSlot>>,
    album_keys: Mutex<BTreeMap<(UserId, String), AlbumKeyRecord>>,
}

impl InMemoryEscrow {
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

impl EscrowStore for InMemoryEscrow {
    fn store_root(
        &self,
        record: RootRecord,
        after: Option<u64>,
        now: Timestamp,
        effective_at: Option<Timestamp>,
    ) -> StoreFuture<'_, RootStored> {
        Box::pin(async move {
            let mut held = lock(&self.held);
            let slot = held
                .get(&record.user_id)
                .cloned()
                .map(|slot| slot.settle(now));
            let (slot, stored) = place(slot, record, after, effective_at);
            if let Some(slot) = slot {
                held.insert(slot.current.user_id.clone(), slot);
            }
            Ok(stored)
        })
    }

    fn fetch_root<'a>(
        &'a self,
        user: &'a UserId,
        now: Timestamp,
    ) -> StoreFuture<'a, Option<RootSlot>> {
        Box::pin(async move {
            Ok(lock(&self.held)
                .get(user)
                .cloned()
                .map(|slot| slot.settle(now)))
        })
    }

    fn store_album_keys(&self, record: AlbumKeyRecord) -> StoreFuture<'_, AlbumKeysStored> {
        Box::pin(async move {
            let mut album_keys = lock(&self.album_keys);
            let user = record.user_id.clone();
            let album = record.album_id.as_str().to_owned();
            let bytes = record.blob.len();
            let (other_slots, other_bytes) = album_keys
                .iter()
                .filter(|((owner, slot), _)| *owner == user && *slot != album)
                .fold((0, 0), |(slots, total), (_, held)| {
                    (slots + 1, total + held.blob.len())
                });
            let at = album_keys
                .get(&(user.clone(), album.clone()))
                .map_or(0, |held| held.generation);
            if !follows(at, record.generation) {
                tracing::info!(%user, %album, at, submitted = record.generation, "an album key escrow was refused: it is not the next generation");
                return Ok(AlbumKeysStored::Conflict(at));
            }
            if !album_keys_fit(other_slots, other_bytes, bytes) {
                tracing::warn!(
                    %user,
                    %album,
                    bytes,
                    other_slots,
                    other_bytes,
                    "an album key escrow was refused: the account's slots are full"
                );
                return Ok(AlbumKeysStored::Full);
            }
            if album_keys
                .insert((user.clone(), album.clone()), record)
                .is_some()
            {
                tracing::info!(%user, %album, bytes, "an album key escrow was replaced");
                return Ok(AlbumKeysStored::Stored(Replaced::Yes));
            }
            tracing::info!(%user, %album, bytes, "an album key escrow was stored for the first time");
            Ok(AlbumKeysStored::Stored(Replaced::No))
        })
    }

    fn list_album_keys<'a>(&'a self, user: &'a UserId) -> StoreFuture<'a, Vec<AlbumKeyRecord>> {
        Box::pin(async move {
            // Keyed `(user, album)`, so one account's slots are contiguous and in album order.
            Ok(lock(&self.album_keys)
                .iter()
                .filter(|((owner, _), _)| owner == user)
                .map(|(_, record)| record.clone())
                .collect())
        })
    }
}

/// The escrow module's collaborators.
#[derive(Debug, Clone)]
pub struct EscrowContext {
    escrows: Arc<dyn EscrowStore>,
    clock: Arc<dyn crate::store::Clock>,
}

impl EscrowContext {
    /// Assembles the module.
    pub fn new(escrows: Arc<dyn EscrowStore>, clock: Arc<dyn crate::store::Clock>) -> Self {
        Self { escrows, clock }
    }

    /// Where escrows live.
    pub fn escrows(&self) -> &dyn EscrowStore {
        self.escrows.as_ref()
    }

    /// The clock a stored escrow is stamped from.
    pub fn clock(&self) -> &dyn crate::store::Clock {
        self.clock.as_ref()
    }
}

#[cfg(test)]
mod tests;

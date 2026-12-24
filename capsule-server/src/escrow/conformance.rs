//! The one suite every [`EscrowStore`] adapter must pass.
//!
//! # The rules the suite exists to protect
//!
//! - **One escrow per account.** A second store replaces the first and reports
//!   [`Replaced::Yes`]; the displaced record is gone, not retained beside the new one.
//! - **The bytes are opaque.** What is fetched is exactly what was stored, byte for byte,
//!   whatever it contains — including bytes no record format would produce.
//! - **A store is made over the slot its caller judged**, and above it, or it changes nothing.
//! - **A change that waits changes nothing until its instant**, and from that instant on it is the
//!   escrow in force, with nothing left of the earlier one. A store that takes effect at once
//!   drops it, and another that waits replaces it.
//! - **Accounts do not see each other.** Storing or replacing one account's escrow leaves every
//!   other account's untouched.
//! - **Album keys are one slot per album (#741).** A second store for one album replaces it,
//!   another album's is a slot of its own, the listing is per account in album order, and none
//!   of it touches the root slot.
//! - **The instant reads back as the instant.** `stored_at` is what a client compares its cached
//!   copy against, so an adapter may drop sub-microsecond precision but must never move it.
//!
//! The atomicity of the replace — no window with zero escrows, none with two — is structural
//! (one mutex in memory, one upsert in Postgres); a single-process suite cannot exhibit the race,
//! so it asserts the consequence: after any sequence of stores exactly one blob is held.
//!
//! # Reusing a harness
//!
//! Every case scopes its own account ids, so cases may share one store and [`run_all`] does.

use capsule_core::crypto::escrow_write::MAX_FIRST_GENERATION;
use jiff::{SignedDuration, Timestamp};

use super::{
    AlbumKeyRecord, AlbumKeysStored, EscrowStore, PendingRoot, Replaced, RootRecord, RootSlot,
    RootStored,
};
use crate::store::{AlbumId, StoreError, UserId};

/// The store under test.
pub trait Harness: Send + Sync {
    /// The escrow store under test.
    fn escrows(&self) -> &dyn EscrowStore;
}

/// Unwrap a store result, failing with the operation that was expected to work.
#[track_caller]
fn ok<T>(result: Result<T, StoreError>, doing: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("a conforming escrow store must succeed at {doing}: {error}"),
    }
}

/// `case`'s account `name`.
fn user(case: &str, name: &str) -> UserId {
    UserId::new(format!("{case}-{name}"))
}

/// A whole-second instant `secs` after a fixed base, so equality is exact on every adapter.
fn at(secs: i64) -> Timestamp {
    Timestamp::UNIX_EPOCH + SignedDuration::from_secs(1_700_000_000 + secs)
}

/// `user`'s escrow `bytes` as `generation`, stored at `at`.
fn root(user: &UserId, generation: u64, bytes: &[u8], at: Timestamp) -> RootRecord {
    RootRecord {
        user_id: user.clone(),
        escrow: bytes.to_vec(),
        generation,
        stored_at: at,
    }
}

/// Store `record` at its own instant over the slot as it then stands, to wait until `effective_at`
/// where one is given.
async fn store(h: &dyn Harness, record: RootRecord, effective_at: Option<Timestamp>) -> RootStored {
    let after = fetch(h, &record.user_id, record.stored_at)
        .await
        .map(|slot| slot.current.generation);
    store_over(h, record, after, effective_at).await
}

/// [`store`], judged over a slot at `after`.
async fn store_over(
    h: &dyn Harness,
    record: RootRecord,
    after: Option<u64>,
    effective_at: Option<Timestamp>,
) -> RootStored {
    let now = record.stored_at;
    ok(
        h.escrows()
            .store_root(record, after, now, effective_at)
            .await,
        "store an escrow",
    )
}

/// What `user`'s slot is at `now`.
async fn fetch(h: &dyn Harness, user: &UserId, now: Timestamp) -> Option<RootSlot> {
    ok(h.escrows().fetch_root(user, now).await, "fetch an escrow")
}

/// A slot with nothing waiting.
fn only(current: RootRecord) -> Option<RootSlot> {
    Some(RootSlot {
        current,
        pending: None,
    })
}

const FIRST: RootStored = RootStored::Stored {
    replaced: Replaced::No,
    cancelled: false,
};
const AGAIN: RootStored = RootStored::Stored {
    replaced: Replaced::Yes,
    cancelled: false,
};

// ===========================================================================================
// Cases
// ===========================================================================================

/// An account with nothing stored fetches `None`.
pub async fn an_account_with_no_escrow_fetches_none(h: &dyn Harness) {
    assert_eq!(fetch(h, &user("none", "alice"), at(0)).await, None);
}

/// The first store reports nothing replaced, and a second one leaves only itself, byte for byte.
pub async fn a_second_escrow_replaces_the_first_and_the_old_one_is_gone(h: &dyn Harness) {
    let alice = user("replace", "alice");
    let mut noise: Vec<u8> = (0..=255_u8).collect();
    noise.extend([0, 0, 0xff, 0]);
    let first = root(&alice, 1, &noise, at(1));
    assert_eq!(store(h, first.clone(), None).await, FIRST);
    assert_eq!(fetch(h, &alice, at(1)).await, only(first));
    let rotated = root(&alice, 2, &vec![0xa5; super::MAX_ESCROW_BYTES], at(2));
    assert_eq!(store(h, rotated.clone(), None).await, AGAIN);
    assert_eq!(
        fetch(h, &alice, at(2)).await,
        only(rotated),
        "after a rotation the previous wrap must unwrap nothing this store holds"
    );
}

/// A store judged over another slot than the one held, or not above it, answers with the generation
/// in force and changes nothing.
pub async fn an_escrow_over_a_slot_that_moved_on_is_refused(h: &dyn Harness) {
    let alice = user("generation", "alice");
    assert_eq!(
        store_over(h, root(&alice, 2, b"early", at(1)), Some(1), None).await,
        RootStored::Conflict(0)
    );
    assert_eq!(fetch(h, &alice, at(1)).await, None);
    let held = root(&alice, 3, b"held", at(1));
    store(h, held.clone(), None).await;
    for (after, generation) in [
        (None, 4),
        (Some(2), 4),
        (Some(4), 5),
        (Some(3), 0),
        (Some(3), 3),
    ] {
        for effective_at in [None, Some(at(9))] {
            let other = root(&alice, generation, b"other", at(2));
            assert_eq!(
                store_over(h, other, after, effective_at).await,
                RootStored::Conflict(3),
                "generation {generation} over {after:?}"
            );
        }
    }
    assert_eq!(fetch(h, &alice, at(2)).await, only(held));
}

/// A slot the server lost takes its escrow back at the generation it had, and a newer copy over
/// an older one.
pub async fn a_lost_escrow_comes_back_at_its_generation(h: &dyn Harness) {
    let alice = user("lost", "alice");
    let older = root(&alice, 4, b"older", at(1));
    assert_eq!(store(h, older.clone(), None).await, FIRST);
    assert_eq!(fetch(h, &alice, at(1)).await, only(older));
    let newer = root(&alice, 7, b"newer", at(2));
    assert_eq!(store(h, newer.clone(), None).await, AGAIN);
    assert_eq!(fetch(h, &alice, at(2)).await, only(newer));
}

/// A change waits beside the escrow in force, takes its place at its instant and not before, and
/// moves the generation then.
pub async fn a_waiting_escrow_takes_effect_at_its_instant(h: &dyn Harness) {
    let alice = user("waits", "alice");
    let held = root(&alice, 1, b"held", at(1));
    store(h, held.clone(), None).await;
    let next = root(&alice, 2, b"next", at(10));
    assert_eq!(
        store(h, next.clone(), Some(at(20))).await,
        RootStored::Locked
    );
    let waiting = RootSlot {
        current: held,
        pending: Some(PendingRoot {
            record: next.clone(),
            effective_at: at(20),
        }),
    };
    assert_eq!(fetch(h, &alice, at(10)).await, Some(waiting.clone()));
    assert_eq!(fetch(h, &alice, at(19)).await, Some(waiting));
    assert_eq!(fetch(h, &alice, at(20)).await, only(next));
    // The same settling happens on a store, whether or not anybody read in between.
    let late = root(&alice, 2, b"late", at(21));
    assert_eq!(
        store_over(h, late, Some(1), None).await,
        RootStored::Conflict(2)
    );
    let last = root(&alice, 3, b"last", at(22));
    assert_eq!(store(h, last.clone(), None).await, AGAIN);
    assert_eq!(fetch(h, &alice, at(22)).await, only(last));
}

/// A store that takes effect at once drops a change that waits, and one that waits replaces it
/// with its own instant.
pub async fn a_waiting_escrow_can_be_replaced_and_cancelled(h: &dyn Harness) {
    let alice = user("cancels", "alice");
    store(h, root(&alice, 1, b"held", at(1)), None).await;
    store(h, root(&alice, 2, b"thief", at(2)), Some(at(20))).await;
    let again = root(&alice, 2, b"thief again", at(10));
    assert_eq!(
        store(h, again.clone(), Some(at(30))).await,
        RootStored::Locked
    );
    let slot = fetch(h, &alice, at(25)).await.expect("held");
    assert_eq!(slot.current.escrow, b"held", "the first wait is void");
    assert_eq!(slot.pending.expect("waits").record, again);
    let owner = root(&alice, 2, b"owner", at(26));
    assert_eq!(
        store(h, owner.clone(), None).await,
        RootStored::Stored {
            replaced: Replaced::Yes,
            cancelled: true,
        }
    );
    assert_eq!(fetch(h, &alice, at(99)).await, only(owner));
}

/// One account's escrow, stored, replaced or waiting, never touches another's.
pub async fn escrows_do_not_leak_between_accounts(h: &dyn Harness) {
    let alice = user("isolated", "alice");
    let bob = user("isolated", "bob");
    let bobs = root(&bob, 1, b"bob's", at(1));
    store(h, bobs.clone(), None).await;
    assert_eq!(
        store(h, root(&alice, 1, b"alice's", at(2)), None).await,
        FIRST
    );
    store(h, root(&alice, 2, b"alice's next", at(3)), Some(at(4))).await;
    assert_eq!(fetch(h, &bob, at(9)).await, only(bobs));
    assert_eq!(fetch(h, &user("isolated", "carol"), at(9)).await, None);
}

/// `stored_at` reads back unmoved: never later than written, and within a microsecond of it.
///
/// An adapter that keeps the instant at a coarser grain than its writer would hand a client a
/// `stored_at` that disagrees with the one it cached, which manufactures exactly the false
/// stale-cache verdict the field exists to prevent.
pub async fn the_stored_instant_reads_back_at_microsecond_precision(h: &dyn Harness) {
    let alice = user("precise", "alice");
    let written = Timestamp::from_nanosecond(1_700_000_000_123_456_789).expect("an instant");
    store(h, root(&alice, 1, b"wrap", written), None).await;
    let held = fetch(h, &alice, written)
        .await
        .expect("held")
        .current
        .stored_at;
    assert!(held <= written, "{held} is later than {written}");
    assert!(
        written.duration_since(held) < SignedDuration::from_micros(1),
        "{held} lost more than sub-microsecond precision from {written}"
    );
}

/// Album `n`, as a canonical UUID so it is one the route would admit.
fn album(n: u128) -> AlbumId {
    AlbumId::new(uuid::Uuid::from_u128(n).to_string())
}

/// `album`'s key escrow for `user`, holding `blob`, stored at `at`.
fn album_keys(
    user: &UserId,
    album: &AlbumId,
    generation: u64,
    blob: &[u8],
    at: Timestamp,
) -> AlbumKeyRecord {
    AlbumKeyRecord {
        user_id: user.clone(),
        album_id: album.clone(),
        blob: blob.to_vec(),
        generation,
        stored_at: at,
    }
}

/// Store `record` as an album key escrow, expecting it to be stored.
async fn store_album_keys(h: &dyn Harness, record: AlbumKeyRecord) -> Replaced {
    match try_store_album_keys(h, record).await {
        AlbumKeysStored::Stored(replaced) => replaced,
        refused => panic!("an album key escrow within the bound was refused: {refused:?}"),
    }
}

/// Store `record` as an album key escrow, whatever the answer.
async fn try_store_album_keys(h: &dyn Harness, record: AlbumKeyRecord) -> AlbumKeysStored {
    ok(
        h.escrows().store_album_keys(record).await,
        "store an album key escrow",
    )
}

/// An account's album key escrows are bounded in total bytes: slots fill up to the bound, the
/// next new slot is refused with nothing written, a replacement that keeps the total within the
/// bound is still stored, and another account is unaffected.
pub async fn album_keys_are_bounded_per_account(h: &dyn Harness) {
    let alice = user("album-keys-bounded", "alice");
    let largest = vec![0x3c; super::MAX_ALBUM_KEY_ESCROW_BYTES];
    let fill = super::MAX_ALBUM_KEY_ESCROW_TOTAL_BYTES / super::MAX_ALBUM_KEY_ESCROW_BYTES;
    for n in 0..fill {
        store_album_keys(
            h,
            album_keys(&alice, &album(0x1000 + n as u128), 1, &largest, at(1)),
        )
        .await;
    }
    let past = album(0x1000 + fill as u128);
    assert_eq!(
        try_store_album_keys(h, album_keys(&alice, &past, 1, b"one byte too many", at(2))).await,
        AlbumKeysStored::Full
    );
    assert_eq!(
        list_album_keys(h, &alice).await.len(),
        fill,
        "nothing was written"
    );
    assert_eq!(
        try_store_album_keys(h, album_keys(&alice, &album(0x1000), 2, b"shrunk", at(3))).await,
        AlbumKeysStored::Stored(Replaced::Yes),
        "replacing a slot counts it at its new size"
    );
    let bob = user("album-keys-bounded", "bob");
    assert_eq!(
        store_album_keys(h, album_keys(&bob, &past, 1, b"bob's keys", at(4))).await,
        Replaced::No
    );
}

/// Every album key escrow held for `user`.
async fn list_album_keys(h: &dyn Harness, user: &UserId) -> Vec<AlbumKeyRecord> {
    ok(
        h.escrows().list_album_keys(user).await,
        "list album key escrows",
    )
}

/// An account with no album key escrow lists none, whatever else it has stored.
pub async fn an_account_with_no_album_keys_lists_none(h: &dyn Harness) {
    let alice = user("no-album-keys", "alice");
    assert!(list_album_keys(h, &alice).await.is_empty());
    store(h, root(&alice, 1, b"wrap", at(1)), None).await;
    assert!(
        list_album_keys(h, &alice).await.is_empty(),
        "the root slot holds no album's keys"
    );
}

/// One slot per album: a second store for the same album replaces it, a store for another
/// album is a first, and the listing is sorted by album id and byte for byte.
pub async fn album_keys_replace_per_album_and_list_in_album_order(h: &dyn Harness) {
    let alice = user("album-keys", "alice");
    let (first, second) = (album(0xB), album(0xA));
    let mut noise: Vec<u8> = (0..=255_u8).collect();
    noise.extend([0, 0, 0xff]);
    assert_eq!(
        store_album_keys(h, album_keys(&alice, &first, 1, &noise, at(1))).await,
        Replaced::No
    );
    let rotated = album_keys(&alice, &first, 2, b"after a rotation", at(2));
    assert_eq!(store_album_keys(h, rotated.clone()).await, Replaced::Yes);
    let other = album_keys(
        &alice,
        &second,
        1,
        &vec![0x5a; super::MAX_ALBUM_KEY_ESCROW_BYTES],
        at(3),
    );
    assert_eq!(
        store_album_keys(h, other.clone()).await,
        Replaced::No,
        "another album's slot is its own"
    );
    assert_eq!(
        list_album_keys(h, &alice).await,
        vec![other, rotated],
        "one record per album, the newest, in album order"
    );
}

/// An album slot takes only the next generation, an empty one any up to the bound, and a refusal
/// leaves it alone.
pub async fn album_keys_that_do_not_follow_the_slot_are_refused(h: &dyn Harness) {
    let alice = user("album-keys-generation", "alice");
    let slot = album(0xE);
    for generation in [0, MAX_FIRST_GENERATION + 1, u64::MAX] {
        assert_eq!(
            try_store_album_keys(h, album_keys(&alice, &slot, generation, b"x", at(1))).await,
            AlbumKeysStored::Conflict(0)
        );
    }
    let held = album_keys(&alice, &slot, 6, b"held", at(1));
    assert_eq!(store_album_keys(h, held.clone()).await, Replaced::No);
    for generation in [0, 1, 6, 8, u64::MAX] {
        assert_eq!(
            try_store_album_keys(h, album_keys(&alice, &slot, generation, b"x", at(2))).await,
            AlbumKeysStored::Conflict(6)
        );
    }
    assert_eq!(list_album_keys(h, &alice).await, vec![held]);
    let next = album_keys(&alice, &slot, 7, b"next", at(3));
    assert_eq!(store_album_keys(h, next.clone()).await, Replaced::Yes);
    assert_eq!(list_album_keys(h, &alice).await, vec![next]);
}

/// Album key escrows never cross accounts, and never touch the root slot.
pub async fn album_keys_do_not_leak_and_leave_the_other_slots_alone(h: &dyn Harness) {
    let alice = user("album-keys-isolated", "alice");
    let bob = user("album-keys-isolated", "bob");
    let shared = album(0xC);
    let wrap = root(&alice, 1, b"wrap", at(1));
    store(h, wrap.clone(), None).await;
    let bobs = album_keys(&bob, &shared, 1, b"bob's keys", at(3));
    store_album_keys(h, bobs.clone()).await;
    assert_eq!(
        store_album_keys(h, album_keys(&alice, &shared, 1, b"alice's keys", at(4))).await,
        Replaced::No,
        "the same album id under another account is another slot"
    );
    assert_eq!(list_album_keys(h, &bob).await, vec![bobs]);
    assert_eq!(fetch(h, &alice, at(5)).await, only(wrap));
    assert!(
        list_album_keys(h, &user("album-keys-isolated", "carol"))
            .await
            .is_empty()
    );
}

/// An album key escrow's `stored_at` reads back at microsecond precision.
pub async fn the_album_keys_instant_reads_back_at_microsecond_precision(h: &dyn Harness) {
    let alice = user("album-keys-precise", "alice");
    let written = Timestamp::from_nanosecond(1_700_000_000_555_444_333).expect("an instant");
    store_album_keys(h, album_keys(&alice, &album(0xD), 1, b"keys", written)).await;
    let held = list_album_keys(h, &alice)
        .await
        .pop()
        .expect("held")
        .stored_at;
    assert!(held <= written, "{held} is later than {written}");
    assert!(
        written.duration_since(held) < SignedDuration::from_micros(1),
        "{held} lost more than sub-microsecond precision from {written}"
    );
}

// ===========================================================================================
// The whole suite
// ===========================================================================================

/// Run every case above against one harness, in order.
pub async fn run_all(h: &dyn Harness) {
    an_account_with_no_escrow_fetches_none(h).await;
    a_second_escrow_replaces_the_first_and_the_old_one_is_gone(h).await;
    an_escrow_over_a_slot_that_moved_on_is_refused(h).await;
    a_lost_escrow_comes_back_at_its_generation(h).await;
    a_waiting_escrow_takes_effect_at_its_instant(h).await;
    a_waiting_escrow_can_be_replaced_and_cancelled(h).await;
    escrows_do_not_leak_between_accounts(h).await;
    the_stored_instant_reads_back_at_microsecond_precision(h).await;
    an_account_with_no_album_keys_lists_none(h).await;
    album_keys_replace_per_album_and_list_in_album_order(h).await;
    album_keys_that_do_not_follow_the_slot_are_refused(h).await;
    album_keys_do_not_leak_and_leave_the_other_slots_alone(h).await;
    the_album_keys_instant_reads_back_at_microsecond_precision(h).await;
    album_keys_are_bounded_per_account(h).await;
}

#[cfg(test)]
mod tests;

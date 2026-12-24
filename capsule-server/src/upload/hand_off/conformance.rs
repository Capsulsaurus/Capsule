//! The suite every [`HandOffStore`] adapter passes. Each case has accounts of its own, so all of
//! them may share one store.

use capsule_core::crypto::hash::hash_bytes;
use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

use super::{HandOffRecord, HandOffState, HandOffStore, RETENTION, Registered};
use crate::blob::ContentAddress;
use crate::store::{AssetId, StoreError, UserId};

/// The store under test.
pub trait Harness: Send + Sync {
    /// The hand-off store under test.
    fn hand_offs(&self) -> &dyn HandOffStore;
}

#[track_caller]
fn ok<T>(result: Result<T, StoreError>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("a conforming hand-off store must answer: {error}"),
    }
}

/// `minutes` after a fixed instant.
#[must_use]
pub fn at(minutes: i64) -> Timestamp {
    Timestamp::UNIX_EPOCH
        + SignedDuration::from_secs(1_700_000_000)
        + SignedDuration::from_mins(minutes)
}

/// The address of `name`'s bytes.
#[must_use]
pub fn address(name: &str) -> ContentAddress {
    ContentAddress::from_digest(&hash_bytes(name.as_bytes()))
}

/// A hand-off registered at minute 0, to be started by minute 10 and live for 5 minutes at a time,
/// with the members `a` and `b`.
#[must_use]
pub fn record(user: &str, id: u128) -> HandOffRecord {
    HandOffRecord {
        user_id: UserId::new(user),
        hand_off_id: Uuid::from_u128(id),
        registration: hash_bytes(&id.to_be_bytes()),
        asset_id: AssetId::new("asset"),
        origin: Uuid::from_u128(1),
        courier: Uuid::from_u128(2),
        address: address("bundle"),
        members: 2,
        remaining: vec![address("a"), address("b")],
        start_by: at(10),
        liveness: SignedDuration::from_mins(5),
        progress_at: at(0),
        state: HandOffState::Registered,
    }
}

async fn register(h: &dyn Harness, record: &HandOffRecord) -> Registered {
    ok(h.hand_offs().register(record.clone(), 10, at(0)).await)
}

async fn find(h: &dyn Harness, record: &HandOffRecord, now: Timestamp) -> Option<HandOffRecord> {
    ok(h.hand_offs()
        .find(&record.user_id, record.hand_off_id, now)
        .await)
}

async fn held(h: &dyn Harness, record: &HandOffRecord, member: &str, now: Timestamp) -> u64 {
    ok(h.hand_offs()
        .member_held(&record.user_id, &record.asset_id, &address(member), now)
        .await)
}

/// A registration reads back whole, is repeated without effect, and is its account's alone.
pub async fn a_registration_is_recorded_once(h: &dyn Harness) {
    let first = record("once", 1);
    assert_eq!(register(h, &first).await, Registered::New);
    assert_eq!(register(h, &first).await, Registered::Same);
    assert_eq!(find(h, &first, at(1)).await, Some(first.clone()));

    let mut other = first.clone();
    other.registration = hash_bytes(b"another");
    assert_eq!(register(h, &other).await, Registered::Conflict);
    assert_eq!(find(h, &first, at(1)).await, Some(first));
    assert_eq!(find(h, &record("once-other", 1), at(1)).await, None);
}

/// The limit is the account's.
pub async fn an_account_is_held_to_its_limit(h: &dyn Harness) {
    let store = h.hand_offs();
    for (user, id, expected) in [
        ("limit", 1, Registered::New),
        ("limit", 2, Registered::Full),
        ("limit", 1, Registered::Same),
        ("limit-other", 2, Registered::New),
    ] {
        assert_eq!(
            ok(store.register(record(user, id), 1, at(0)).await),
            expected
        );
    }
    // What has expired does not count.
    let late = at(10) + RETENTION;
    assert_eq!(
        ok(store.register(record("limit", 3), 1, late).await),
        Registered::New
    );
}

/// A move happens only from what was read.
pub async fn a_replacement_loses_to_what_happened_first(h: &dyn Harness) {
    let registered = record("race", 1);
    register(h, &registered).await;
    let started = registered.moved(HandOffState::Started, at(1));
    let withdrawn = registered.moved(HandOffState::Withdrawn, at(1));
    assert!(ok(h.hand_offs().replace(&registered, &started).await));
    assert!(!ok(h.hand_offs().replace(&registered, &withdrawn).await));

    // Progress moves nothing but the clock, and still defeats a judgement made before it.
    assert_eq!(held(h, &started, "a", at(2)).await, 1);
    let forfeited = started.moved(HandOffState::Forfeited, at(6));
    assert!(!ok(h.hand_offs().replace(&started, &forfeited).await));
}

/// Members are taken off one by one, each once, and the last completes the hand-off.
pub async fn the_last_member_completes_a_started_hand_off(h: &dyn Harness) {
    let registered = record("members", 1);
    register(h, &registered).await;
    assert_eq!(held(h, &registered, "a", at(1)).await, 0, "not started");

    let started = registered.moved(HandOffState::Started, at(1));
    assert!(ok(h.hand_offs().replace(&registered, &started).await));
    assert_eq!(held(h, &started, "c", at(2)).await, 0, "no member");
    let stranger = record("members-other", 1);
    assert_eq!(held(h, &stranger, "a", at(2)).await, 0, "another account");
    assert_eq!(held(h, &started, "a", at(3)).await, 1);
    assert_eq!(held(h, &started, "a", at(4)).await, 0, "already held");

    let found = find(h, &started, at(4)).await.expect("the hand-off");
    assert_eq!(found.state, HandOffState::Started);
    assert_eq!(found.progress_at, at(3));
    assert_eq!(found.remaining, vec![address("b")]);

    assert_eq!(held(h, &started, "b", at(5)).await, 1);
    let found = find(h, &started, at(5)).await.expect("the hand-off");
    assert_eq!(found.state, HandOffState::Completed);
    assert!(found.remaining.is_empty());
}

/// A record goes thirty days after its end, or after it would have lapsed.
pub async fn a_record_expires_after_its_end(h: &dyn Harness) {
    let just_before = SignedDuration::from_secs(-1);
    let registered = record("expiry", 1);
    register(h, &registered).await;
    let gone = at(10) + RETENTION;
    assert!(find(h, &registered, gone + just_before).await.is_some());
    assert!(find(h, &registered, gone).await.is_none());

    let started = registered.moved(HandOffState::Started, at(2));
    assert!(ok(h.hand_offs().replace(&registered, &started).await));
    held(h, &started, "a", at(4)).await;
    let gone = at(9) + RETENTION;
    assert!(find(h, &started, gone + just_before).await.is_some());
    assert!(find(h, &started, gone).await.is_none());

    held(h, &started, "b", at(6)).await;
    let gone = at(6) + RETENTION;
    assert!(find(h, &started, gone + just_before).await.is_some());
    assert!(find(h, &started, gone).await.is_none());
}

/// Every case, on one store.
pub async fn run_all(h: &dyn Harness) {
    a_registration_is_recorded_once(h).await;
    an_account_is_held_to_its_limit(h).await;
    a_replacement_loses_to_what_happened_first(h).await;
    the_last_member_completes_a_started_hand_off(h).await;
    a_record_expires_after_its_end(h).await;
}

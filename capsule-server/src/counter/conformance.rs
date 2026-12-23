//! The one suite every counter adapter must pass.
//!
//! The property that matters is that charging and deciding are one operation. A single-threaded
//! sequence cannot exhibit the race that makes read-then-write wrong — the same limit the index
//! conformance note records — so most of what is asserted here is the *observable consequence*:
//! the n-th hit inside a window is refused, and no sequence of calls admits more than the budget.
//! [`concurrent_hits_admit_exactly_the_budget`] is the one case that does race, on a
//! multi-threaded runtime, and it is the case an adapter built on read-then-increment fails.
//!
//! Like [`crate::store::conformance`], this lives in `src/` because it is part of the contract:
//! the in-memory double is a legitimate stand-in for Postgres only to the extent it passes the
//! same cases the container-backed adapter does.
//!
//! # Time
//!
//! [`CounterStore::hit`] takes `at`, so the suite moves time by passing later instants rather
//! than through a harness clock. That is a property of the port worth keeping: the window a
//! limit measures is a fact about the caller's clock, and an adapter that measured it with a
//! clock of its own would be a second clock for one fact.
//!
//! # Reusing a store
//!
//! Every case scopes its key to itself and resets it first, so cases may share one store — and
//! [`run_all`] does — and may be re-run against a server that still holds the previous run.

use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};

use super::{Backoff, Budget, Charged, CounterKey, CounterStore, Verdict};
use crate::store::{StoreError, UserId, deadline};

/// Unwrap a store result, failing with the operation that was expected to work.
fn ok<T>(result: Result<T, StoreError>, operation: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("a conforming adapter must succeed at {operation}: {error}"),
    }
}

/// A key scoped to one case.
fn key(case: &str) -> CounterKey {
    CounterKey::DeepVerify(UserId::new(format!("counter-conformance-{case}")))
}

/// Three hits per ten minutes.
fn budget() -> Budget {
    Budget::new(3, SignedDuration::from_mins(10))
}

/// `mins` minutes after the epoch.
fn at(mins: i64) -> Timestamp {
    deadline(Timestamp::UNIX_EPOCH, SignedDuration::from_mins(mins))
}

/// A fresh key for `case`: reset, so a store that remembers a previous run starts clean.
async fn fresh(counters: &dyn CounterStore, case: &str) -> CounterKey {
    let key = key(case);
    ok(counters.reset(&key).await, "reset");
    key
}

/// A window admits exactly its budget, then refuses and says when to come back.
pub async fn a_window_admits_exactly_its_budget_and_then_refuses(counters: &dyn CounterStore) {
    let key = fresh(counters, "budget").await;

    for expected_remaining in [2, 1, 0] {
        assert_eq!(
            ok(counters.hit(&key, budget(), at(0)).await, "hit"),
            Verdict::Admitted {
                remaining: expected_remaining
            }
        );
    }

    assert_eq!(
        ok(counters.hit(&key, budget(), at(0)).await, "hit"),
        Verdict::Limited {
            retry_after: at(10)
        },
        "the fourth hit is refused, and is told when to come back"
    );
}

/// A refused hit does not extend the window.
///
/// Otherwise an attacker who keeps hitting a limited key holds it limited forever, which turns a
/// rate limit into a denial of service against the legitimate user.
pub async fn a_refused_hit_does_not_extend_the_window(counters: &dyn CounterStore) {
    let key = fresh(counters, "no-extend").await;
    for _ in 0..3 {
        ok(counters.hit(&key, budget(), at(0)).await, "hit");
    }
    for minute in 1..8 {
        assert!(
            !ok(counters.hit(&key, budget(), at(minute)).await, "hit").admits(),
            "still limited at minute {minute}"
        );
    }

    assert!(
        ok(counters.hit(&key, budget(), at(11)).await, "hit").admits(),
        "the window still ends ten minutes after it opened, not ten after the last attempt"
    );
}

/// A window is measured from its first hit, and a fresh window is a fresh budget.
pub async fn a_window_measures_from_its_first_hit(counters: &dyn CounterStore) {
    let key = fresh(counters, "first-hit").await;
    ok(counters.hit(&key, budget(), at(0)).await, "hit");
    ok(counters.hit(&key, budget(), at(9)).await, "hit");

    assert!(
        ok(counters.hit(&key, budget(), at(11)).await, "hit").admits(),
        "a fresh window opens once the first one passes"
    );
    for _ in 0..2 {
        assert!(ok(counters.hit(&key, budget(), at(11)).await, "hit").admits());
    }
    assert!(
        !ok(counters.hit(&key, budget(), at(11)).await, "hit").admits(),
        "and that fresh window is a fresh budget, not a continuation"
    );
}

/// One account's failed sign-ins are not another's.
pub async fn counters_are_scoped_to_their_key(counters: &dyn CounterStore) {
    let key = fresh(counters, "scoped-a").await;
    let other = fresh(counters, "scoped-b").await;
    for _ in 0..3 {
        ok(counters.hit(&key, budget(), at(0)).await, "hit");
    }

    assert!(
        ok(counters.hit(&other, budget(), at(0)).await, "hit").admits(),
        "one account's failed sign-ins are not another's"
    );
    assert!(
        !ok(counters.hit(&key, budget(), at(0)).await, "hit").admits(),
        "and the first is still limited"
    );
}

/// A reset ends the run: what a successful sign-in does to a failed-attempt counter.
pub async fn a_reset_ends_the_run(counters: &dyn CounterStore) {
    let key = fresh(counters, "reset").await;
    for _ in 0..3 {
        ok(counters.hit(&key, budget(), at(0)).await, "hit");
    }
    assert!(!ok(counters.hit(&key, budget(), at(0)).await, "hit").admits());

    ok(counters.reset(&key).await, "reset");
    assert_eq!(
        ok(counters.hit(&key, budget(), at(0)).await, "hit"),
        Verdict::Admitted { remaining: 2 }
    );
}

/// Peeking charges nothing and answers a verdict, not a number.
pub async fn peeking_charges_nothing_and_answers_a_verdict(counters: &dyn CounterStore) {
    let key = fresh(counters, "peek").await;
    for _ in 0..5 {
        assert_eq!(
            ok(counters.peek(&key, budget(), at(0)).await, "peek"),
            Verdict::Admitted { remaining: 3 },
            "peeking does not spend the budget"
        );
    }

    for _ in 0..3 {
        ok(counters.hit(&key, budget(), at(0)).await, "hit");
    }
    assert_eq!(
        ok(counters.peek(&key, budget(), at(0)).await, "peek"),
        Verdict::Limited {
            retry_after: at(10)
        }
    );
    assert!(
        ok(counters.peek(&key, budget(), at(10)).await, "peek").admits(),
        "a peek past the window sees a fresh budget"
    );
}

/// No sequence of calls admits more than the budget, however peeks are interleaved.
pub async fn no_sequence_of_calls_admits_more_than_the_budget(counters: &dyn CounterStore) {
    let key = fresh(counters, "sequence").await;
    let mut admitted = 0;
    for _ in 0..50 {
        ok(counters.peek(&key, budget(), at(0)).await, "peek");
        if ok(counters.hit(&key, budget(), at(0)).await, "hit").admits() {
            admitted += 1;
        }
    }
    assert_eq!(admitted, 3);
}

/// Racing hits admit exactly the budget — the property read-then-write does not have.
///
/// Every task charges the same key at the same instant. An adapter that read the count, compared
/// it and then incremented would let a burst read the same under-limit value and admit them all;
/// one that charges and decides in one critical section (a mutex, a Lua script) admits three.
/// Meaningful on a multi-threaded runtime; on a single thread it degrades to the sequence case.
pub async fn concurrent_hits_admit_exactly_the_budget(counters: Arc<dyn CounterStore>) {
    let key = fresh(&*counters, "concurrent").await;
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..24 {
        let counters = Arc::clone(&counters);
        let key = key.clone();
        tasks.spawn(async move { ok(counters.hit(&key, budget(), at(0)).await, "hit") });
    }
    let mut admitted = 0;
    while let Some(verdict) = tasks.join_next().await {
        if verdict.expect("a hit task completes").admits() {
            admitted += 1;
        }
    }
    assert_eq!(admitted, 3, "racing hits must admit exactly the budget");
}

/// A weighted charge spends its weight, and one that would overrun an open window is refused
/// whole without charging anything (#476).
pub async fn a_weighted_charge_is_all_or_nothing(counters: &dyn CounterStore) {
    let key = fresh(counters, "weighted").await;
    let budget = Budget::new(10, SignedDuration::from_mins(10));

    assert_eq!(
        ok(counters.charge(&key, 4, budget, at(0)).await, "charge"),
        Verdict::Admitted { remaining: 6 }
    );
    assert_eq!(
        ok(counters.charge(&key, 7, budget, at(1)).await, "charge"),
        Verdict::Limited {
            retry_after: at(10)
        },
        "a charge past the limit is refused, and told when the window ends"
    );
    assert_eq!(
        ok(counters.charge(&key, 6, budget, at(2)).await, "charge"),
        Verdict::Admitted { remaining: 0 },
        "the refused charge spent nothing, so exactly the remainder still fits"
    );
    assert!(
        !ok(counters.hit(&key, budget, at(3)).await, "hit").admits(),
        "a hit is a charge of one, against the same window"
    );
}

/// A fresh window admits any charge, however large, and is then spent until it ends.
///
/// The rule that keeps one unit of work bigger than the whole budget servable once a window
/// rather than never.
pub async fn a_fresh_window_admits_a_charge_larger_than_its_limit(counters: &dyn CounterStore) {
    let key = fresh(counters, "oversized").await;
    let budget = Budget::new(10, SignedDuration::from_mins(10));

    assert_eq!(
        ok(counters.charge(&key, 25, budget, at(0)).await, "charge"),
        Verdict::Admitted { remaining: 0 }
    );
    assert_eq!(
        ok(counters.charge(&key, 1, budget, at(5)).await, "charge"),
        Verdict::Limited {
            retry_after: at(10)
        }
    );
    assert_eq!(
        ok(counters.charge(&key, 25, budget, at(10)).await, "charge"),
        Verdict::Admitted { remaining: 0 },
        "the next window takes it again"
    );
}

/// A clock stepped backwards inside a window admits nothing the window had refused, and does not
/// move the instant it ends.
///
/// A deployment's clock is corrected while windows are open (threat-model/risks, "Server clock
/// jumps"). The budget is what must survive it: an adapter that read an instant before the
/// window's start as "no window" would hand out a fresh budget on every correction.
pub async fn a_clock_stepped_back_admits_nothing_more(counters: &dyn CounterStore) {
    let key = fresh(counters, "stepped-back").await;
    let ends = at(30);
    ok(counters.hit(&key, budget(), at(20)).await, "hit");
    ok(counters.hit(&key, budget(), at(21)).await, "hit");
    assert_eq!(
        ok(counters.hit(&key, budget(), at(5)).await, "hit"),
        Verdict::Admitted { remaining: 0 },
        "a hit before the window's own start is charged to it"
    );
    for earlier in [21, 5, 0] {
        assert_eq!(
            ok(counters.hit(&key, budget(), at(earlier)).await, "hit"),
            Verdict::Limited { retry_after: ends },
            "minute {earlier}"
        );
    }
    assert!(
        ok(counters.hit(&key, budget(), ends).await, "hit").admits(),
        "and the window still ends when it was to end"
    );
}

/// A charge of zero units writes nothing and answers what a peek answers.
pub async fn a_zero_charge_writes_nothing(counters: &dyn CounterStore) {
    let key = fresh(counters, "zero").await;
    for _ in 0..5 {
        assert_eq!(
            ok(counters.charge(&key, 0, budget(), at(0)).await, "charge"),
            Verdict::Admitted { remaining: 3 }
        );
    }
    for _ in 0..3 {
        ok(counters.hit(&key, budget(), at(0)).await, "hit");
    }
    assert_eq!(
        ok(counters.charge(&key, 0, budget(), at(0)).await, "charge"),
        ok(counters.peek(&key, budget(), at(0)).await, "peek")
    );
}

/// Racing weighted charges admit exactly what fits — the property a loop of hits does not have.
pub async fn concurrent_charges_admit_exactly_what_fits(counters: Arc<dyn CounterStore>) {
    let key = fresh(&*counters, "concurrent-weighted").await;
    let budget = Budget::new(100, SignedDuration::from_mins(10));
    // The first charge opens the window, so every racing charge below meets an open one.
    ok(counters.charge(&key, 10, budget, at(0)).await, "charge");
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..24 {
        let counters = Arc::clone(&counters);
        let key = key.clone();
        tasks.spawn(async move { ok(counters.charge(&key, 7, budget, at(0)).await, "charge") });
    }
    let mut admitted = 0;
    while let Some(verdict) = tasks.join_next().await {
        if verdict.expect("a charge task completes").admits() {
            admitted += 1;
        }
    }
    assert_eq!(
        admitted, 12,
        "ninety units left in sevens admit exactly twelve charges"
    );
}

/// Two free failures, then one, two and four minutes, and at most four.
const BACKOFF: Backoff = Backoff {
    free: 2,
    first: SignedDuration::from_mins(1),
    cap: SignedDuration::from_mins(4),
    quiet: SignedDuration::from_mins(60),
};

/// The free failures cost nothing, then the wait doubles to its cap, and an attempt made before
/// its time is neither admitted nor counted.
pub async fn a_run_of_failures_makes_each_next_attempt_wait_longer(counters: &dyn CounterStore) {
    let key = fresh(counters, "run").await;
    for remaining in [1, 0, 0] {
        assert_eq!(
            ok(counters.back_off(&key, BACKOFF, at(0)).await, "back off"),
            Verdict::Admitted { remaining }
        );
    }
    let mut now = 0;
    for wait in [1, 2, 4, 4] {
        for early in now..now + wait {
            assert_eq!(
                ok(
                    counters.back_off(&key, BACKOFF, at(early)).await,
                    "back off"
                ),
                Verdict::Limited {
                    retry_after: at(now + wait)
                },
                "hammering at minute {early} does not move the instant"
            );
        }
        now += wait;
        assert!(
            ok(counters.back_off(&key, BACKOFF, at(now)).await, "back off").admits(),
            "the attempt at minute {now} is on time"
        );
    }
}

/// A run nothing adds to is forgotten, and a success ends one at once.
pub async fn a_run_is_forgotten_after_a_quiet_period_and_ended_by_a_reset(
    counters: &dyn CounterStore,
) {
    let key = fresh(counters, "quiet").await;
    for _ in 0..3 {
        ok(counters.back_off(&key, BACKOFF, at(0)).await, "back off");
    }
    assert_eq!(
        ok(counters.back_off(&key, BACKOFF, at(60)).await, "back off"),
        Verdict::Admitted { remaining: 1 },
        "an hour of quiet starts a new run"
    );
    for _ in 0..2 {
        ok(counters.back_off(&key, BACKOFF, at(60)).await, "back off");
    }
    assert!(!ok(counters.back_off(&key, BACKOFF, at(60)).await, "back off").admits());
    ok(counters.reset(&key).await, "reset");
    assert_eq!(
        ok(counters.back_off(&key, BACKOFF, at(60)).await, "back off"),
        Verdict::Admitted { remaining: 1 }
    );
}

/// A charge of one unit against a [`Budget`], as a refund names it.
fn hit_at(key: &CounterKey, at: Timestamp) -> Charged {
    Charged {
        key: key.clone(),
        at,
        backoff: None,
    }
}

/// A refund gives back the one charge it names: what a full window then admits is one hit, and a
/// window with nothing left in it is no window.
pub async fn a_refund_takes_back_one_charge_and_no_other(counters: &dyn CounterStore) {
    let key = fresh(counters, "refund").await;
    for minute in 0..3 {
        ok(counters.hit(&key, budget(), at(minute)).await, "hit");
    }
    assert!(ok(counters.refund(&hit_at(&key, at(2))).await, "refund"));
    assert!(ok(counters.hit(&key, budget(), at(3)).await, "hit").admits());
    assert_eq!(
        ok(counters.hit(&key, budget(), at(3)).await, "hit"),
        Verdict::Limited {
            retry_after: at(10)
        },
        "the window still counts the others, from where it began"
    );

    let key = fresh(counters, "refund-only").await;
    ok(counters.hit(&key, budget(), at(0)).await, "hit");
    assert!(ok(counters.refund(&hit_at(&key, at(0))).await, "refund"));
    assert!(!ok(counters.refund(&hit_at(&key, at(0))).await, "refund"));
    for _ in 0..3 {
        assert!(ok(counters.hit(&key, budget(), at(5)).await, "hit").admits());
    }
    assert_eq!(
        ok(counters.hit(&key, budget(), at(5)).await, "hit"),
        Verdict::Limited {
            retry_after: at(15)
        }
    );
}

/// A refund that comes after its window ended, or after a reset, changes nothing: the charges in
/// the window that is there now are somebody else's.
pub async fn a_late_refund_forgives_no_later_charge(counters: &dyn CounterStore) {
    let key = fresh(counters, "refund-late").await;
    ok(counters.hit(&key, budget(), at(0)).await, "hit");
    for _ in 0..3 {
        ok(counters.hit(&key, budget(), at(10)).await, "hit");
    }
    assert!(!ok(counters.refund(&hit_at(&key, at(0))).await, "refund"));
    assert!(!ok(counters.hit(&key, budget(), at(10)).await, "hit").admits());

    let key = fresh(counters, "refund-reset").await;
    ok(counters.hit(&key, budget(), at(0)).await, "hit");
    ok(counters.reset(&key).await, "reset");
    for _ in 0..3 {
        ok(counters.hit(&key, budget(), at(1)).await, "hit");
    }
    assert!(!ok(counters.refund(&hit_at(&key, at(0))).await, "refund"));
    assert!(!ok(counters.hit(&key, budget(), at(1)).await, "hit").admits());
}

/// Refunding an attempt of a run leaves the run as it was before it: the attempt may be made
/// again at once, and the wait after it is neither longer nor shorter. An attempt somebody has
/// followed stays counted.
pub async fn a_refunded_attempt_leaves_the_run_as_it_was(counters: &dyn CounterStore) {
    let attempt_at = |key: &CounterKey, at| Charged {
        key: key.clone(),
        at,
        backoff: Some(BACKOFF),
    };
    let key = fresh(counters, "refund-run").await;
    for _ in 0..3 {
        ok(counters.back_off(&key, BACKOFF, at(0)).await, "back off");
    }
    for _ in 0..5 {
        assert!(
            ok(counters.back_off(&key, BACKOFF, at(1)).await, "back off").admits(),
            "the wait before the attempt is over, however often it is taken back"
        );
        assert!(ok(
            counters.refund(&attempt_at(&key, at(1))).await,
            "refund"
        ));
    }
    ok(counters.back_off(&key, BACKOFF, at(1)).await, "back off");
    assert_eq!(
        ok(counters.back_off(&key, BACKOFF, at(1)).await, "back off"),
        Verdict::Limited { retry_after: at(3) },
        "the fourth failure costs what a fourth failure costs"
    );

    ok(counters.back_off(&key, BACKOFF, at(3)).await, "back off");
    assert!(
        !ok(counters.refund(&attempt_at(&key, at(1))).await, "refund"),
        "a later attempt is not the one refunded"
    );
    assert_eq!(
        ok(counters.back_off(&key, BACKOFF, at(3)).await, "back off"),
        Verdict::Limited { retry_after: at(7) }
    );

    let key = fresh(counters, "refund-run-only").await;
    ok(counters.back_off(&key, BACKOFF, at(0)).await, "back off");
    assert!(ok(
        counters.refund(&attempt_at(&key, at(0))).await,
        "refund"
    ));
    assert_eq!(
        ok(counters.back_off(&key, BACKOFF, at(0)).await, "back off"),
        Verdict::Admitted { remaining: 1 }
    );
}

/// Racing attempts admit exactly the free failures and the one that starts the wait.
pub async fn racing_attempts_cannot_get_past_the_wait(counters: Arc<dyn CounterStore>) {
    let key = fresh(&*counters, "racing-run").await;
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..24 {
        let counters = Arc::clone(&counters);
        let key = key.clone();
        tasks.spawn(async move { ok(counters.back_off(&key, BACKOFF, at(0)).await, "back off") });
    }
    let verdicts = tasks.join_all().await;
    assert_eq!(
        verdicts
            .into_iter()
            .filter(|verdict| verdict.admits())
            .count(),
        3
    );
}

/// The partition ceiling every case above leaves alone, with its own key space.
pub const CEILING: usize = 3;

/// A full partition refuses a **new** key in that partition only, and only while it is full.
///
/// `counters` must be built with every partition bounded at [`CEILING`] — the adapter's
/// `with_ceiling` affordance — because the production ceilings are thousands of keys. The
/// contract is the one [the module docs](super) state: past its ceiling a key with no window yet
/// is refused with the error [`is_at_capacity`](super::is_at_capacity) recognises, a key already
/// being counted keeps counting, another variant's partition is not affected, and the partition
/// has room again once the windows filling it end.
///
/// Its instants sit far past every other case's, so the windows those cases left in the same
/// partition have all ended by the time this one hits — which is also what lets it run against a
/// server that still holds the previous run.
pub async fn a_full_partition_refuses_only_a_new_key_in_that_partition(
    counters: &dyn CounterStore,
) {
    let link = |n: usize| CounterKey::ShareLink(format!("counter-conformance-ceiling-{n}"));
    let other = CounterKey::DropLink("counter-conformance-ceiling-other".to_owned());
    for n in 0..=CEILING + 1 {
        ok(counters.reset(&link(n)).await, "reset");
    }
    ok(counters.reset(&other).await, "reset");
    let start = at(1_000_000);

    for n in 0..CEILING {
        assert!(
            ok(counters.hit(&link(n), budget(), start).await, "hit").admits(),
            "key {n} fits under the ceiling"
        );
    }

    match counters.hit(&link(CEILING), budget(), start).await {
        Err(error) => assert!(
            super::is_at_capacity(&error),
            "a full partition refuses as at-capacity, not as a broken store: {error}"
        ),
        Ok(verdict) => panic!("a new key past the ceiling must be refused, got {verdict:?}"),
    }
    assert_eq!(
        ok(counters.hit(&link(0), budget(), start).await, "hit"),
        Verdict::Admitted { remaining: 1 },
        "a key already being counted keeps counting in a full partition"
    );
    assert!(
        ok(counters.hit(&other, budget(), start).await, "hit").admits(),
        "another variant's partition is not this one's to fill"
    );

    ok(counters.reset(&link(1)).await, "reset");
    assert!(
        ok(counters.hit(&link(CEILING), budget(), start).await, "hit").admits(),
        "a reset gives its place in the partition back"
    );

    let later = deadline(start, budget().window);
    assert!(
        ok(
            counters.hit(&link(CEILING + 1), budget(), later).await,
            "hit"
        )
        .admits(),
        "once the windows filling it end, the partition has room again"
    );

    for n in 0..=CEILING + 1 {
        ok(counters.reset(&link(n)).await, "reset");
    }
    ok(counters.reset(&other).await, "reset");
}

/// Run every case above against one store, in order — all but
/// [`a_full_partition_refuses_only_a_new_key_in_that_partition`], which needs a store built
/// with the [`CEILING`] override and so is driven on one of its own.
///
/// The entry point for a backend where standing up a store is expensive. A unit-tier adapter
/// should prefer one test per case, so a failure names the property that broke.
pub async fn run_all(counters: Arc<dyn CounterStore>) {
    a_window_admits_exactly_its_budget_and_then_refuses(&*counters).await;
    a_refused_hit_does_not_extend_the_window(&*counters).await;
    a_window_measures_from_its_first_hit(&*counters).await;
    counters_are_scoped_to_their_key(&*counters).await;
    a_reset_ends_the_run(&*counters).await;
    peeking_charges_nothing_and_answers_a_verdict(&*counters).await;
    no_sequence_of_calls_admits_more_than_the_budget(&*counters).await;
    a_weighted_charge_is_all_or_nothing(&*counters).await;
    a_fresh_window_admits_a_charge_larger_than_its_limit(&*counters).await;
    a_clock_stepped_back_admits_nothing_more(&*counters).await;
    a_zero_charge_writes_nothing(&*counters).await;
    a_run_of_failures_makes_each_next_attempt_wait_longer(&*counters).await;
    a_run_is_forgotten_after_a_quiet_period_and_ended_by_a_reset(&*counters).await;
    a_refund_takes_back_one_charge_and_no_other(&*counters).await;
    a_late_refund_forgives_no_later_charge(&*counters).await;
    a_refunded_attempt_leaves_the_run_as_it_was(&*counters).await;
    racing_attempts_cannot_get_past_the_wait(counters.clone()).await;
    concurrent_charges_admit_exactly_what_fits(counters.clone()).await;
    concurrent_hits_admit_exactly_the_budget(counters).await;
}

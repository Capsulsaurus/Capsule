use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::{CONCURRENT_HASHES, CredentialError, Credentials, WAITING_HASHES};

/// One instance for the whole module: `Credentials::new` pays for an Argon2id hash, and
/// paying for it once per test is the difference between a fast suite and a slow one.
fn credentials() -> Credentials {
    Credentials::new().expect("the platform hashes")
}

#[tokio::test]
async fn the_password_it_hashed_is_the_password_it_accepts() {
    let credentials = credentials();
    let stored = credentials
        .hash("correct horse battery staple")
        .await
        .expect("it hashes");
    assert!(
        credentials
            .verify("correct horse battery staple", &stored)
            .await
            .expect("it reads")
    );
}

#[tokio::test]
async fn a_wrong_password_is_a_refusal_and_not_an_error() {
    // The distinction the port is built on: a refused credential is an answer, so a route
    // cannot accidentally `?` it into a 500.
    let credentials = credentials();
    let stored = credentials
        .hash("correct horse battery staple")
        .await
        .expect("it hashes");
    assert!(
        !credentials
            .verify("Correct Horse Battery Staple", &stored)
            .await
            .expect("it reads")
    );
}

#[tokio::test]
async fn the_stored_hash_is_a_phc_string_naming_argon2id_and_never_the_password() {
    let credentials = credentials();
    let stored = credentials
        .hash("a password worth protecting")
        .await
        .expect("it hashes");
    assert!(stored.starts_with("$argon2id$"), "{stored}");
    assert!(!stored.contains("a password worth protecting"), "{stored}");
}

#[tokio::test]
async fn two_accounts_with_one_password_do_not_share_a_hash() {
    // A fresh salt per hash, which is what stops one offline attack from covering both.
    let credentials = credentials();
    let first = credentials.hash("shared").await.expect("it hashes");
    let second = credentials.hash("shared").await.expect("it hashes");
    assert_ne!(first, second);
    assert!(
        credentials
            .verify("shared", &first)
            .await
            .expect("it reads")
    );
    assert!(
        credentials
            .verify("shared", &second)
            .await
            .expect("it reads")
    );
}

#[tokio::test]
async fn a_corrupted_stored_hash_is_a_fault_and_not_a_refusal() {
    // It must not read as "your password is wrong", which would send somebody round a loop
    // that cannot succeed.
    let credentials = credentials();
    assert!(
        credentials
            .verify("anything", "not a PHC string")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn absorbing_a_miss_costs_what_a_verification_costs() {
    // Not a timing assertion — those are flaky by nature. What is asserted is that the
    // decoy is a real hash the verifier reads, so the work actually happens: a decoy that
    // failed to parse would return in microseconds and leak the account oracle the port
    // exists to close.
    let credentials = credentials();
    credentials
        .absorb_miss("anything at all")
        .await
        .expect("the pool is idle");
    assert!(
        !credentials
            .verify("anything at all", &credentials.decoy)
            .await
            .expect("the decoy parses")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn verification_leaves_the_async_worker_free() {
    // The property #510 is about, observed rather than timed: on a single-threaded runtime
    // a verification that ran inline would hold the only worker, so once the spawned task
    // had been polled at all it would already be finished. Off the runtime, it is polled,
    // parks on the blocking pool, and this task gets the worker back with the hash still in
    // flight.
    let credentials = credentials();
    let stored = credentials.hash("in flight").await.expect("it hashes");
    let started = Arc::new(AtomicBool::new(false));
    let verifying = tokio::spawn({
        let credentials = credentials.clone();
        let started = Arc::clone(&started);
        async move {
            started.store(true, Ordering::SeqCst);
            credentials.verify("in flight", &stored).await
        }
    });
    for _ in 0..100 {
        if started.load(Ordering::SeqCst) {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        started.load(Ordering::SeqCst),
        "the verifying task was polled"
    );
    assert!(
        !verifying.is_finished(),
        "a verification must not hold the async worker for the length of a hash"
    );
    assert!(
        verifying
            .await
            .expect("the task finished")
            .expect("it reads")
    );
}

#[tokio::test]
async fn the_production_constructor_keeps_the_documented_argon2id_parameters() {
    let stored = Credentials::new()
        .expect("the platform hashes")
        .hash("pw")
        .await
        .expect("it hashes");
    assert!(
        stored.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"),
        "{stored}"
    );
}

#[tokio::test]
async fn the_reduced_cost_constructor_is_cheaper_and_still_verifies() {
    let credentials = Credentials::with_reduced_cost().expect("the platform hashes");
    let stored = credentials.hash("pw").await.expect("it hashes");
    assert!(
        stored.starts_with("$argon2id$v=19$m=8,t=1,p=1$"),
        "{stored}"
    );
    assert!(credentials.verify("pw", &stored).await.expect("it reads"));
    assert!(!credentials.verify("no", &stored).await.expect("it reads"));
}

/// Hashes written by argon2 0.5.3, the release before password-hash 0.6 replaced `SaltString`.
///
/// A stored hash outlives the library that wrote it: an upgrade that stopped verifying these
/// would lock out every account, which is the data loss the system invariants forbid. Both the
/// production parameters and the reduced-cost ones, each over a fixed 16-byte salt of `0x07`.
const HASHES_FROM_ARGON2_0_5: [&str; 2] = [
    "$argon2id$v=19$m=8,t=1,p=1$BwcHBwcHBwcHBwcHBwcHBw$bZ1M0r8EjB8UIoeoCxBdhfhot1tOFfUbojxRPx/7TLE",
    "$argon2id$v=19$m=19456,t=2,p=1$BwcHBwcHBwcHBwcHBwcHBw$eZ8SueF3EIJEgtgpg1rLafWpNVv3dMTwc0KCOxG5CSg",
];

#[tokio::test]
async fn a_hash_stored_by_the_previous_argon2_release_still_verifies() {
    // Verification reads its parameters from the PHC string, so the reduced-cost instance
    // checks the production-cost hash too.
    let credentials = Credentials::with_reduced_cost().expect("the platform hashes");
    for stored in HASHES_FROM_ARGON2_0_5 {
        assert!(
            credentials
                .verify("correct horse battery staple", stored)
                .await
                .expect("it reads"),
            "{stored}"
        );
        assert!(
            !credentials
                .verify("Correct Horse Battery Staple", stored)
                .await
                .expect("it reads"),
            "{stored}"
        );
    }
}

#[test]
fn debug_names_the_algorithm_and_prints_no_hash() {
    let credentials = credentials();
    let rendered = format!("{credentials:?}");
    assert!(rendered.contains("argon2id"), "{rendered}");
    assert!(!rendered.contains('$'), "{rendered}");
}

#[tokio::test]
async fn a_full_pool_refuses_a_check_and_a_miss_alike() {
    // Alike, or the refusal would say which addresses exist.
    let credentials = Credentials::with_reduced_cost().expect("the platform hashes");
    let stored = credentials.hash("known").await.expect("it hashes");
    let full = credentials.fill_pool();

    assert!(matches!(
        credentials.clone().verify("known", &stored).await,
        Err(CredentialError::Busy)
    ));
    assert!(matches!(
        credentials.absorb_miss("unknown").await,
        Err(CredentialError::Busy)
    ));

    drop(full);
    assert!(
        credentials
            .verify("known", &stored)
            .await
            .expect("there is a place again")
    );
}

#[tokio::test]
async fn no_more_than_the_pool_runs_at_once() {
    // A burst of twice what the pool admits: the ones beyond it are refused at once, and never
    // more than the concurrency limit are running.
    let credentials = Credentials::with_reduced_cost().expect("the platform hashes");
    let running = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let places = CONCURRENT_HASHES + WAITING_HASHES;
    let mut burst = tokio::task::JoinSet::new();
    for _ in 0..places * 2 {
        let (credentials, running, peak) = (credentials.clone(), running.clone(), peak.clone());
        burst.spawn(async move {
            credentials
                .off_runtime("test", move || {
                    peak.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    running.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                })
                .await
        });
    }
    let outcomes = burst.join_all().await;
    let refused = outcomes.iter().filter(|outcome| outcome.is_err()).count();

    assert_eq!(refused, places, "everyone beyond the places is refused");
    assert!(peak.load(Ordering::SeqCst) <= CONCURRENT_HASHES);
}

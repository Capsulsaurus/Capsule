use std::sync::Arc;

use jiff::SignedDuration;

use super::*;
use crate::auth::account_key::ACCOUNT_KEY_LEN;
use crate::counter::InMemoryCounters;
use crate::store::Clock as _;
use crate::store::memory::ManualClock;

struct Door {
    keys: AccountKey,
    counters: CounterContext,
    clock: Arc<ManualClock>,
}

impl Door {
    fn new() -> Self {
        let clock = Arc::new(ManualClock::default());
        Self {
            keys: AccountKey::new(&[1; ACCOUNT_KEY_LEN]),
            counters: CounterContext::new(Arc::new(InMemoryCounters::new()), clock.clone()),
            clock,
        }
    }

    async fn attempt(&self, address: &str, token: Option<&str>) -> Result<Attempt, Refusal> {
        let address = self.keys.hash_address(address);
        charge_address(
            &self.counters,
            &self.keys,
            &address,
            token,
            self.clock.now(),
        )
        .await
    }

    /// Fail at `address` until the next attempt has to wait.
    async fn slow(&self, address: &str) {
        for _ in 0..=budgets::SIGN_IN_ADDRESS.free {
            let _failed = self.attempt(address, None).await.expect("admitted");
        }
        assert!(matches!(
            self.attempt(address, None).await,
            Err(Refusal::Limited { .. })
        ));
    }
}

const OWNER: &str = "somebody@example.test";

#[tokio::test]
async fn failures_at_one_address_slow_that_address_alone() {
    let door = Door::new();
    door.slow(OWNER).await;
    let _other = door
        .attempt("nobody@example.test", None)
        .await
        .expect("another address has a run of its own");
    door.clock.advance(SignedDuration::from_secs(1));
    let _later = door.attempt(OWNER, None).await.expect("the wait is over");
}

#[tokio::test]
async fn a_device_that_signed_in_before_does_not_wait_for_strangers() {
    let door = Door::new();
    let address = door.keys.hash_address(OWNER);
    let token = door.keys.mint_device_token(&address, door.clock.now());
    door.slow(OWNER).await;

    for _ in 0..budgets::SIGN_IN_DEVICE.limit {
        let _failed = door
            .attempt(OWNER, Some(&token))
            .await
            .expect("its own budget");
    }
    assert!(
        matches!(
            door.attempt(OWNER, Some(&token)).await,
            Err(Refusal::Limited { .. })
        ),
        "a stolen token buys a bounded number of guesses"
    );
}

#[tokio::test]
async fn a_token_that_is_not_good_here_leaves_an_ordinary_attempt() {
    let door = Door::new();
    let elsewhere = door.keys.hash_address("other@example.test");
    let foreign = door.keys.mint_device_token(&elsewhere, door.clock.now());
    door.slow(OWNER).await;
    for token in [foreign.as_str(), "", "garbage"] {
        assert!(
            matches!(
                door.attempt(OWNER, Some(token)).await,
                Err(Refusal::Limited { .. })
            ),
            "{token:?}"
        );
    }
}

#[tokio::test]
async fn a_success_ends_every_run_it_was_charged_to() {
    let door = Door::new();
    let address = door.keys.hash_address(OWNER);
    let token = door.keys.mint_device_token(&address, door.clock.now());
    door.slow(OWNER).await;
    let attempt = door.attempt(OWNER, Some(&token)).await.expect("admitted");
    succeeded(&door.counters, attempt).await;
    door.slow(OWNER).await;
}

#[tokio::test]
async fn one_session_guesses_a_bounded_number_of_times() {
    let door = Door::new();
    let session = SessionId::new("s1");
    for _ in 0..budgets::SESSION_REAUTH.limit {
        let _failed = charge_session(&door.counters, &session)
            .await
            .expect("admitted");
    }
    assert!(charge_session(&door.counters, &session).await.is_err());
    let _other = charge_session(&door.counters, &SessionId::new("s2"))
        .await
        .expect("another session is not slowed");
}

#[tokio::test]
async fn a_check_with_no_decision_costs_no_run_and_forgives_no_failure() {
    let door = Door::new();
    let address = door.keys.hash_address(OWNER);
    let token = door.keys.mint_device_token(&address, door.clock.now());
    let session = SessionId::new("s1");
    door.slow(OWNER).await;
    door.clock.advance(SignedDuration::from_secs(1));

    // However long the outage, the owner may try again at once.
    for _ in 0..50 {
        let by_address = door.attempt(OWNER, None).await.expect("on time");
        undecided(&door.counters, by_address).await;
        let by_device = door.attempt(OWNER, Some(&token)).await.expect("unspent");
        undecided(&door.counters, by_device).await;
        let by_session = charge_session(&door.counters, &session)
            .await
            .expect("unspent");
        undecided(&door.counters, by_session).await;
    }

    // The failures before the outage still count: the next one waits two seconds, not one.
    let _failed = door.attempt(OWNER, None).await.expect("on time");
    door.clock.advance(SignedDuration::from_secs(1));
    assert!(matches!(
        door.attempt(OWNER, None).await,
        Err(Refusal::Limited { .. })
    ));
}

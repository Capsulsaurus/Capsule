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

    async fn attempt(
        &self,
        address: &str,
        token: Option<&str>,
    ) -> Result<Vec<CounterKey>, Refusal> {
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
            self.attempt(address, None).await.expect("admitted");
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
    door.attempt("nobody@example.test", None)
        .await
        .expect("another address has a run of its own");
    door.clock.advance(SignedDuration::from_secs(1));
    door.attempt(OWNER, None).await.expect("the wait is over");
}

#[tokio::test]
async fn a_device_that_signed_in_before_does_not_wait_for_strangers() {
    let door = Door::new();
    let address = door.keys.hash_address(OWNER);
    let token = door.keys.mint_device_token(&address, door.clock.now());
    door.slow(OWNER).await;

    for _ in 0..budgets::SIGN_IN_DEVICE.limit {
        door.attempt(OWNER, Some(&token))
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
    let charged = door.attempt(OWNER, Some(&token)).await.expect("admitted");
    succeeded(&door.counters, &charged).await;
    door.slow(OWNER).await;
}

#[tokio::test]
async fn one_session_guesses_a_bounded_number_of_times() {
    let door = Door::new();
    let session = SessionId::new("s1");
    for _ in 0..budgets::SESSION_REAUTH.limit {
        charge_session(&door.counters, &session)
            .await
            .expect("admitted");
    }
    assert!(charge_session(&door.counters, &session).await.is_err());
    charge_session(&door.counters, &SessionId::new("s2"))
        .await
        .expect("another session is not slowed");
}

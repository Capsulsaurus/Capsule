use std::sync::Arc;

use super::{
    Harness, a_block_closes_the_blockers_albums_until_it_is_lifted,
    a_suspended_owner_publishes_only_rosters_that_grant_nothing, ok, roster, run_all, suspend,
    user,
};
use crate::membership::{InMemoryMembership, MemberRole, MembershipStore, RosterOutcome};
use crate::moderation::{InMemoryModeration, ModerationStore as _, Standing, StandingFacts};
use crate::store::{StoreError, UserId};

/// The deterministic store.
#[derive(Debug, Default)]
struct MemoryHarness {
    members: InMemoryMembership,
}

impl Harness for MemoryHarness {
    fn members(&self) -> &dyn MembershipStore {
        &self.members
    }
}

/// Declares one `#[tokio::test]` per conformance case, on a fresh store each.
macro_rules! conformance_cases {
    ($($case:ident),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $case() {
                super::$case(&MemoryHarness::default()).await;
            }
        )+
    };
}

conformance_cases! {
    the_first_roster_is_applied_and_its_members_are_members,
    the_returned_record_is_the_record_the_next_read_produces,
    the_same_bytes_again_are_a_replay,
    a_stale_version_is_refused_and_changes_nothing,
    a_version_leap_is_refused_and_the_album_still_takes_its_next_roster,
    the_version_window_binds_an_albums_first_roster,
    an_epoch_regression_is_refused_and_changes_nothing,
    a_removal_that_does_not_advance_the_epoch_is_refused_and_changes_nothing,
    one_application_revokes_continues_and_admits,
    an_account_listed_twice_is_taken_once_last_entry_winning,
    an_omitted_member_is_revoked_at_the_rosters_version_and_epoch,
    a_re_admitted_member_gets_a_fresh_grant,
    a_continuing_members_role_changes_and_their_grant_does_not,
    an_unlisted_account_is_never_a_member,
    membership_does_not_leak_between_albums,
}

/// The whole suite, in one pass on one store — the entry point the container case uses.
#[tokio::test]
async fn the_in_memory_store_conforms() {
    run_all(&MemoryHarness::default()).await;
}

/// The double decides an owner's roster on the moderation store it was built over.
#[tokio::test]
async fn the_in_memory_store_decides_an_owners_roster_on_their_standing() {
    let moderation = Arc::new(InMemoryModeration::new());
    let harness = MemoryHarness {
        members: InMemoryMembership::new().with_standing(moderation.clone()),
    };
    a_suspended_owner_publishes_only_rosters_that_grant_nothing(&harness, moderation.as_ref())
        .await;
}

#[tokio::test]
async fn the_in_memory_store_keeps_a_block() {
    let moderation = Arc::new(InMemoryModeration::new());
    let harness = MemoryHarness {
        members: InMemoryMembership::new().with_standing(moderation),
    };
    a_block_closes_the_blockers_albums_until_it_is_lifted(&harness).await;
    super::an_accounts_blocks_are_bounded(&harness).await;
}

/// A store given no standing has nothing to decide an owner's roster on, so it refuses.
#[tokio::test]
async fn a_store_given_no_standing_refuses_an_owners_roster() {
    let store = InMemoryMembership::new();
    let outcome = store
        .apply_roster_by(&user("bare", "owner"), roster("bare", 1, 1, ""), vec![])
        .await;
    assert!(outcome.is_err(), "{outcome:?}");
}

/// A suspension started while a roster is being decided, on another thread.
#[derive(Debug)]
struct SuspendsMidway {
    moderation: Arc<InMemoryModeration>,
    owner: UserId,
    started: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl StandingFacts for SuspendsMidway {
    fn while_held(
        &self,
        user: &UserId,
        write: &mut dyn FnMut(&Standing),
    ) -> Result<(), StoreError> {
        self.moderation.while_held(user, &mut |standing| {
            let mut started = self.started.lock().expect("no case panics holding it");
            if started.is_none() {
                let (moderation, owner) = (self.moderation.clone(), self.owner.clone());
                let (entered, waits) = std::sync::mpsc::channel();
                *started = Some(std::thread::spawn(move || {
                    entered.send(()).expect("the roster is listening");
                    tokio::runtime::Builder::new_current_thread()
                        .build()
                        .expect("a runtime")
                        .block_on(suspend(moderation.as_ref(), &owner));
                }));
                waits.recv().expect("the suspension starts");
                std::thread::sleep(std::time::Duration::from_millis(50));
                let finished = started
                    .as_ref()
                    .is_some_and(std::thread::JoinHandle::is_finished);
                assert!(!finished, "the suspension waits for the roster");
            }
            write(standing);
        })
    }
}

/// A suspension that arrives while a roster is being decided waits for it, and the next roster
/// sees it: nothing that grants access commits after it.
#[tokio::test]
async fn a_suspension_waits_for_an_in_memory_roster_in_flight() {
    let moderation = Arc::new(InMemoryModeration::new());
    let owner = user("midway", "owner");
    let facts = Arc::new(SuspendsMidway {
        moderation: moderation.clone(),
        owner: owner.clone(),
        started: std::sync::Mutex::new(None),
    });
    let store = InMemoryMembership::new().with_standing(facts.clone());
    let bob = user("midway", "bob");
    let publish = async |version, members| {
        ok(
            store
                .apply_roster_by(&owner, roster("midway", version, version, ""), members)
                .await,
            "publish a roster",
        )
    };
    let granted = publish(1, vec![(bob.clone(), MemberRole::Reader)]).await;
    assert!(matches!(granted, RosterOutcome::Applied(_)), "{granted:?}");
    let suspension = facts.started.lock().expect("held by nobody").take();
    suspension.expect("started").join().expect("it commits");
    assert!(!ok(moderation.standing(&owner).await, "read").may_write());
    let raised = vec![(bob, MemberRole::Writer)];
    *facts.started.lock().expect("held by nobody") = Some(std::thread::spawn(|| {}));
    assert_eq!(publish(2, raised).await, RosterOutcome::Suspended);
}

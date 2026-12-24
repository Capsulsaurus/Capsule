//! The one suite every [`MembershipStore`] adapter must pass.
//!
//! # The rules the suite exists to protect
//!
//! - **One critical section.** A roster at the held version with different bytes is `Stale`,
//!   not applied; a single-process suite cannot exhibit the race itself, so it asserts the
//!   consequence — the loser of a version tie changes nothing — and the structural guarantee
//!   stays in the adapter (one mutex here, one transaction lock in Postgres).
//! - **Removal is a stored fact.** A member omitted from a later roster answers
//!   [`Membership::Revoked`] with the version and epoch at which they vanished, never
//!   [`Membership::Never`]. That is what the blob route's `403` is rendered from.
//! - **A refusal changes nothing.** `Stale`, `VersionLeap`, `EpochRegressed` and
//!   `EpochNotAdvanced` leave both the roster and every member row exactly as they were.
//! - **A removal rides a rotation.** A roster that omits a live member at the held epoch is
//!   refused; the same removal at a higher epoch applies.
//! - **No publish can wedge the album.** A version far above the held one is refused, and the
//!   next legitimate roster still applies — the counter is bounded above as well as below.
//!
//! # Reusing a harness
//!
//! Every case scopes its own album ids, so cases may share one store and [`run_all`] does.

use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

use super::{
    Block, BlockOutcome, Listing, MAX_BLOCKS, MemberRole, Membership, MembershipStore, Revocation,
    RosterOutcome, RosterRecord,
};
use crate::moderation::{ModerationAction, ModerationEvent, ModerationStore, Standing};
use crate::store::{AlbumId, StoreError, UserId};

/// The store under test.
pub trait Harness: Send + Sync {
    /// The membership store under test.
    fn members(&self) -> &dyn MembershipStore;
}

/// Unwrap a store result, failing with the operation that was expected to work.
#[track_caller]
fn ok<T>(result: Result<T, StoreError>, doing: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("a conforming membership store must succeed at {doing}: {error}"),
    }
}

/// `case`'s own album.
fn album(case: &str) -> AlbumId {
    AlbumId::new(format!("{case}-album"))
}

/// `case`'s account `name`.
fn user(case: &str, name: &str) -> UserId {
    UserId::new(format!("{case}-{name}"))
}

/// A roster record for `case` at `version` and `epoch`, whose bytes differ per version and per
/// `variant` so a "same version, different bytes" case can be written.
fn roster(case: &str, version: u64, epoch: u64, variant: &str) -> RosterRecord {
    RosterRecord {
        album_id: album(case),
        roster_version: version,
        amk_epoch: epoch,
        attested_by_device: Uuid::from_u128(0xD1),
        received_at: Timestamp::UNIX_EPOCH + SignedDuration::from_secs(1_700_000_000),
        document: format!("{case}/v{version}/e{epoch}/{variant}").into_bytes(),
    }
}

/// Apply `roster` naming `members`, expecting it to be accepted.
async fn apply(
    h: &dyn Harness,
    roster: RosterRecord,
    members: Vec<(UserId, MemberRole)>,
) -> RosterOutcome {
    ok(
        h.members().apply_roster(roster, members).await,
        "apply a roster",
    )
}

/// What the store says `user` is to `case`'s album.
async fn membership(h: &dyn Harness, case: &str, user: &UserId) -> Membership {
    ok(
        h.members().membership(&album(case), user).await,
        "read a membership",
    )
}

// ===========================================================================================
// Applying rosters
// ===========================================================================================

/// The first roster is applied and its members are members, with the roster's epoch.
pub async fn the_first_roster_is_applied_and_its_members_are_members(h: &dyn Harness) {
    let case = "first";
    let bob = user(case, "bob");
    let outcome = apply(
        h,
        roster(case, 1, 1, ""),
        vec![(bob.clone(), MemberRole::Writer)],
    )
    .await;
    let RosterOutcome::Applied(record) = outcome else {
        panic!("the first roster must be applied, got {outcome:?}");
    };
    assert_eq!(record.roster_version, 1);
    assert_eq!(
        membership(h, case, &bob).await,
        Membership::Member {
            role: MemberRole::Writer,
            granted_epoch: 1,
        }
    );
    let held = ok(
        h.members().current_roster(&album(case)).await,
        "read the current roster",
    )
    .expect("a roster is held");
    assert_eq!(
        held, record,
        "current_roster returns what apply_roster returned"
    );
}

/// The held record is the stored record, instant included.
///
/// An adapter that keeps sub-microsecond precision in Rust and drops it in the column would hand
/// `apply_roster`'s caller a record the next `current_roster` does not produce.
pub async fn the_returned_record_is_the_record_the_next_read_produces(h: &dyn Harness) {
    let case = "precise";
    let mut precise = roster(case, 1, 1, "");
    precise.received_at =
        Timestamp::from_nanosecond(1_700_000_000_123_456_789).expect("an instant");
    let RosterOutcome::Applied(returned) = apply(h, precise, vec![]).await else {
        panic!("applied");
    };
    let held = ok(
        h.members().current_roster(&album(case)).await,
        "read the current roster",
    )
    .expect("a roster is held");
    assert_eq!(held.received_at, returned.received_at);
    assert_eq!(held.document, returned.document);
}

/// The same bytes again are a replay: the held record comes back and nothing changes.
pub async fn the_same_bytes_again_are_a_replay(h: &dyn Harness) {
    let case = "replay";
    let bob = user(case, "bob");
    let first = roster(case, 1, 1, "");
    let RosterOutcome::Applied(record) =
        apply(h, first.clone(), vec![(bob.clone(), MemberRole::Writer)]).await
    else {
        panic!("applied");
    };
    // The member list is deliberately *different* on the replay: a replay is decided on the
    // document's bytes, which the route derived the list from, not on the list itself.
    assert_eq!(
        apply(h, first, vec![]).await,
        RosterOutcome::Replayed(record),
        "identical bytes at the held version are a replay"
    );
    assert_eq!(
        membership(h, case, &bob).await,
        Membership::Member {
            role: MemberRole::Writer,
            granted_epoch: 1,
        },
        "a replay changes nothing"
    );
}

/// A version at or below the held one with different bytes is stale, and changes nothing.
pub async fn a_stale_version_is_refused_and_changes_nothing(h: &dyn Harness) {
    let case = "stale";
    let bob = user(case, "bob");
    let carol = user(case, "carol");
    apply(
        h,
        roster(case, 1, 1, ""),
        vec![(bob.clone(), MemberRole::Writer)],
    )
    .await;

    // Same version, different bytes: the loser of a concurrent publish.
    assert_eq!(
        apply(
            h,
            roster(case, 1, 1, "other"),
            vec![(carol.clone(), MemberRole::Writer)]
        )
        .await,
        RosterOutcome::Stale { current_version: 1 }
    );
    // A lower version: a client that is behind.
    assert_eq!(
        apply(
            h,
            roster(case, 0, 1, ""),
            vec![(carol.clone(), MemberRole::Writer)]
        )
        .await,
        RosterOutcome::Stale { current_version: 1 }
    );
    assert_eq!(membership(h, case, &carol).await, Membership::Never);
    assert_eq!(
        membership(h, case, &bob).await,
        Membership::Member {
            role: MemberRole::Writer,
            granted_epoch: 1,
        }
    );
    assert_eq!(
        ok(
            h.members().current_roster(&album(case)).await,
            "read the current roster"
        )
        .expect("held")
        .roster_version,
        1
    );
    // And the album is not left locked by the refusals: the next real version applies. An
    // adapter whose early return leaked its critical section would hang here, visibly.
    assert!(matches!(
        apply(h, roster(case, 2, 1, ""), vec![(bob, MemberRole::Writer)]).await,
        RosterOutcome::Applied(_)
    ));
}

/// A version far above the held one is refused, and the album still takes its next roster.
///
/// The wedge this exists to deny: accept one publish at the top of the counter and no later
/// roster can ever be strictly greater, so the album's membership is frozen for good. The case
/// therefore asserts both halves — the absurd version changes nothing, *and* the legitimate
/// successor still applies.
pub async fn a_version_leap_is_refused_and_the_album_still_takes_its_next_roster(h: &dyn Harness) {
    let case = "leap";
    let bob = user(case, "bob");
    let carol = user(case, "carol");
    apply(
        h,
        roster(case, 1, 1, ""),
        vec![(bob.clone(), MemberRole::Writer)],
    )
    .await;

    assert_eq!(
        apply(
            h,
            roster(case, u64::MAX, 1, ""),
            vec![(carol.clone(), MemberRole::Writer)]
        )
        .await,
        RosterOutcome::VersionLeap {
            current_version: 1,
            max_version: 1 + super::MAX_ROSTER_VERSION_STEP,
        }
    );
    assert_eq!(membership(h, case, &carol).await, Membership::Never);
    assert_eq!(
        ok(
            h.members().current_roster(&album(case)).await,
            "read the current roster"
        )
        .expect("held")
        .roster_version,
        1
    );

    // The whole point: the next legitimate roster is still accepted.
    assert!(matches!(
        apply(
            h,
            roster(case, 2, 1, ""),
            vec![
                (bob, MemberRole::Writer),
                (carol.clone(), MemberRole::Reader)
            ]
        )
        .await,
        RosterOutcome::Applied(_)
    ));
    assert_eq!(
        membership(h, case, &carol).await,
        Membership::Member {
            role: MemberRole::Reader,
            granted_epoch: 1,
        }
    );
}

/// A first roster is bounded too: an empty album is a held version of zero.
pub async fn the_version_window_binds_an_albums_first_roster(h: &dyn Harness) {
    let case = "leap-first";
    let bob = user(case, "bob");
    assert_eq!(
        apply(
            h,
            roster(case, u64::MAX, 1, ""),
            vec![(bob.clone(), MemberRole::Writer)]
        )
        .await,
        RosterOutcome::VersionLeap {
            current_version: 0,
            max_version: super::MAX_ROSTER_VERSION_STEP,
        }
    );
    assert!(
        ok(
            h.members().current_roster(&album(case)).await,
            "read the current roster"
        )
        .is_none(),
        "a refused first roster leaves the album with none"
    );
    assert!(matches!(
        apply(h, roster(case, 1, 1, ""), vec![(bob, MemberRole::Writer)]).await,
        RosterOutcome::Applied(_)
    ));
}

/// A newer version carrying a lower epoch is a regression, and changes nothing.
pub async fn an_epoch_regression_is_refused_and_changes_nothing(h: &dyn Harness) {
    let case = "regress";
    let bob = user(case, "bob");
    apply(
        h,
        roster(case, 1, 1, ""),
        vec![(bob.clone(), MemberRole::Writer)],
    )
    .await;
    assert_eq!(
        apply(h, roster(case, 2, 0, ""), vec![]).await,
        RosterOutcome::EpochRegressed {
            current_version: 1,
            stored: 1
        }
    );
    assert_eq!(
        membership(h, case, &bob).await,
        Membership::Member {
            role: MemberRole::Writer,
            granted_epoch: 1,
        },
        "the member was not revoked by a refused roster"
    );
    assert_eq!(
        ok(
            h.members().current_roster(&album(case)).await,
            "read the current roster"
        )
        .expect("held")
        .roster_version,
        1
    );
    assert!(
        matches!(
            apply(h, roster(case, 2, 1, ""), vec![(bob, MemberRole::Writer)]).await,
            RosterOutcome::Applied(_)
        ),
        "the refusal released the album for the next version"
    );
}

/// A newer roster that drops a live member at the held epoch is refused, and changes nothing.
///
/// Removal is a key rotation, so the roster recording it must advance `amk_epoch`. The case
/// asserts all three halves: the refusal names the held version and epoch, the member stays a
/// member with their original grant, and the same removal at an advanced epoch then applies —
/// which is also the proof that a roster reading the live set under the lock released it.
pub async fn a_removal_that_does_not_advance_the_epoch_is_refused_and_changes_nothing(
    h: &dyn Harness,
) {
    let case = "no-advance";
    let bob = user(case, "bob");
    let carol = user(case, "carol");
    apply(
        h,
        roster(case, 1, 1, ""),
        vec![
            (bob.clone(), MemberRole::Writer),
            (carol.clone(), MemberRole::Reader),
        ],
    )
    .await;
    // A role change at the same epoch drops nobody and is applied.
    assert!(matches!(
        apply(
            h,
            roster(case, 2, 1, ""),
            vec![
                (bob.clone(), MemberRole::Reader),
                (carol.clone(), MemberRole::Reader)
            ]
        )
        .await,
        RosterOutcome::Applied(_)
    ));

    assert_eq!(
        apply(
            h,
            roster(case, 3, 1, ""),
            vec![(carol.clone(), MemberRole::Reader)]
        )
        .await,
        RosterOutcome::EpochNotAdvanced {
            current_version: 2,
            stored: 1,
            removed: 1,
        }
    );
    assert_eq!(
        membership(h, case, &bob).await,
        Membership::Member {
            role: MemberRole::Reader,
            granted_epoch: 1,
        },
        "a refused removal revokes nobody"
    );
    assert_eq!(
        ok(
            h.members().current_roster(&album(case)).await,
            "read the current roster"
        )
        .expect("held")
        .roster_version,
        2
    );

    assert!(matches!(
        apply(
            h,
            roster(case, 3, 2, ""),
            vec![(carol.clone(), MemberRole::Reader)]
        )
        .await,
        RosterOutcome::Applied(_)
    ));
    assert_eq!(
        membership(h, case, &bob).await,
        Membership::Revoked(Revocation {
            at_version: 3,
            at_epoch: 2,
        })
    );
    // A member already revoked is not live, so a later roster at the same epoch that still
    // omits them removes nobody and is applied.
    assert!(matches!(
        apply(h, roster(case, 4, 2, ""), vec![(carol, MemberRole::Writer)]).await,
        RosterOutcome::Applied(_)
    ));
}

/// One application revokes, continues and admits at once.
///
/// The case that runs the adapters' set arithmetic with more than one name on each side: the
/// omitted member is revoked, the continuing one keeps their grant, the new one gets a fresh
/// grant — in one operation, from one list.
pub async fn one_application_revokes_continues_and_admits(h: &dyn Harness) {
    let case = "mixed";
    let bob = user(case, "bob");
    let carol = user(case, "carol");
    let dave = user(case, "dave");
    apply(
        h,
        roster(case, 1, 1, ""),
        vec![
            (bob.clone(), MemberRole::Writer),
            (carol.clone(), MemberRole::Reader),
        ],
    )
    .await;
    apply(
        h,
        roster(case, 2, 2, ""),
        vec![
            (carol.clone(), MemberRole::Writer),
            (dave.clone(), MemberRole::Reader),
        ],
    )
    .await;
    assert_eq!(
        membership(h, case, &bob).await,
        Membership::Revoked(Revocation {
            at_version: 2,
            at_epoch: 2,
        })
    );
    assert_eq!(
        membership(h, case, &carol).await,
        Membership::Member {
            role: MemberRole::Writer,
            granted_epoch: 1,
        }
    );
    assert_eq!(
        membership(h, case, &dave).await,
        Membership::Member {
            role: MemberRole::Reader,
            granted_epoch: 2,
        }
    );
}

/// An account listed twice is taken once, the last entry winning.
///
/// The route refuses such a document, so this is the port's promise rather than a wire case —
/// and it is asserted because an adapter that folded the list into one multi-row statement would
/// fail it loudly rather than diverge quietly.
pub async fn an_account_listed_twice_is_taken_once_last_entry_winning(h: &dyn Harness) {
    let case = "twice";
    let bob = user(case, "bob");
    apply(
        h,
        roster(case, 1, 1, ""),
        vec![
            (bob.clone(), MemberRole::Writer),
            (bob.clone(), MemberRole::Reader),
        ],
    )
    .await;
    assert_eq!(
        membership(h, case, &bob).await,
        Membership::Member {
            role: MemberRole::Reader,
            granted_epoch: 1,
        }
    );
}

// ===========================================================================================
// Membership over time
// ===========================================================================================

/// A member omitted from a later roster is revoked at that roster's version and epoch.
///
/// The `403` case: the row is retained and marked, never deleted, or a former member would be
/// indistinguishable from a stranger.
pub async fn an_omitted_member_is_revoked_at_the_rosters_version_and_epoch(h: &dyn Harness) {
    let case = "revoke";
    let bob = user(case, "bob");
    apply(
        h,
        roster(case, 1, 1, ""),
        vec![(bob.clone(), MemberRole::Writer)],
    )
    .await;
    apply(h, roster(case, 2, 2, ""), vec![]).await;
    assert_eq!(
        membership(h, case, &bob).await,
        Membership::Revoked(Revocation {
            at_version: 2,
            at_epoch: 2,
        })
    );
    // And a *further* roster that still omits them does not move the revocation.
    apply(h, roster(case, 3, 3, ""), vec![]).await;
    assert_eq!(
        membership(h, case, &bob).await,
        Membership::Revoked(Revocation {
            at_version: 2,
            at_epoch: 2,
        }),
        "the revocation records the first omission, not the latest roster"
    );
}

/// A re-admitted member is a member again, with a fresh grant at the re-admitting epoch.
pub async fn a_re_admitted_member_gets_a_fresh_grant(h: &dyn Harness) {
    let case = "readmit";
    let bob = user(case, "bob");
    apply(
        h,
        roster(case, 1, 1, ""),
        vec![(bob.clone(), MemberRole::Writer)],
    )
    .await;
    apply(h, roster(case, 2, 2, ""), vec![]).await;
    apply(
        h,
        roster(case, 3, 3, ""),
        vec![(bob.clone(), MemberRole::Reader)],
    )
    .await;
    assert_eq!(
        membership(h, case, &bob).await,
        Membership::Member {
            role: MemberRole::Reader,
            granted_epoch: 3,
        }
    );
}

/// A continuing member's role follows the roster and their grant does not move.
pub async fn a_continuing_members_role_changes_and_their_grant_does_not(h: &dyn Harness) {
    let case = "continue";
    let bob = user(case, "bob");
    apply(
        h,
        roster(case, 1, 1, ""),
        vec![(bob.clone(), MemberRole::Writer)],
    )
    .await;
    apply(
        h,
        roster(case, 2, 2, ""),
        vec![(bob.clone(), MemberRole::Reader)],
    )
    .await;
    assert_eq!(
        membership(h, case, &bob).await,
        Membership::Member {
            role: MemberRole::Reader,
            granted_epoch: 1,
        },
        "the grant is the epoch this continuous membership began at"
    );
}

/// An account never listed is `Never`, and so is any account on an album with no roster.
pub async fn an_unlisted_account_is_never_a_member(h: &dyn Harness) {
    let case = "never";
    let bob = user(case, "bob");
    let carol = user(case, "carol");
    assert_eq!(membership(h, case, &carol).await, Membership::Never);
    assert_eq!(
        ok(
            h.members().current_roster(&album(case)).await,
            "read the current roster"
        ),
        None
    );
    apply(h, roster(case, 1, 1, ""), vec![(bob, MemberRole::Reader)]).await;
    assert_eq!(membership(h, case, &carol).await, Membership::Never);
}

/// Membership is per album: the same account on two albums has two independent answers.
pub async fn membership_does_not_leak_between_albums(h: &dyn Harness) {
    let case = "isolated";
    let other = "isolated-other";
    let bob = user(case, "bob");
    apply(
        h,
        roster(case, 1, 1, ""),
        vec![(bob.clone(), MemberRole::Writer)],
    )
    .await;
    apply(
        h,
        roster(other, 1, 1, ""),
        vec![(bob.clone(), MemberRole::Reader)],
    )
    .await;
    // Revoking on one album leaves the other untouched.
    apply(h, roster(case, 2, 2, ""), vec![]).await;
    assert_eq!(
        membership(h, case, &bob).await,
        Membership::Revoked(Revocation {
            at_version: 2,
            at_epoch: 2,
        })
    );
    assert_eq!(
        membership(h, other, &bob).await,
        Membership::Member {
            role: MemberRole::Reader,
            granted_epoch: 1,
        }
    );
}

/// An account's listings are every album it is or was on, and no other account's.
pub async fn an_accounts_listings_keep_the_albums_it_left(h: &dyn Harness) {
    let (left, stays) = ("listings-a", "listings-b");
    let bob = user(left, "bob");
    let carol = user(left, "carol");
    let listings = async |user: &UserId| ok(h.members().listings(user).await, "list albums");
    assert_eq!(listings(&bob).await, vec![]);
    for case in [left, stays] {
        apply(
            h,
            roster(case, 1, 1, ""),
            vec![(bob.clone(), MemberRole::Reader)],
        )
        .await;
    }
    apply(h, roster(left, 2, 2, ""), vec![]).await;
    assert_eq!(
        listings(&bob).await,
        vec![
            Listing {
                album: album(left),
                live: false,
            },
            Listing {
                album: album(stays),
                live: true,
            },
        ]
    );
    assert_eq!(listings(&carol).await, vec![]);
}

// ===========================================================================================
// The owner's standing
// ===========================================================================================

/// A suspension of `owner` now in force.
pub(crate) async fn suspend(moderation: &dyn ModerationStore, owner: &UserId) {
    let since = Timestamp::UNIX_EPOCH;
    let event = ModerationEvent {
        user_id: owner.clone(),
        action: ModerationAction::Suspended,
        asset_id: None,
        at: since,
        reason: None,
    };
    let suspended = Standing::Suspended { since };
    ok(
        moderation
            .apply(
                event,
                Some(suspended),
                &crate::moderation::conformance::signer(),
            )
            .await,
        "suspend an account",
    );
}

/// A suspended owner's roster applies when it only withdraws access and is refused, changing
/// nothing, when it gives any; the version rules answer first, and another owner is unaffected.
///
/// Apart from [`run_all`] because it needs the moderation store the adapter decides on.
pub async fn a_suspended_owner_publishes_only_rosters_that_grant_nothing(
    h: &dyn Harness,
    moderation: &dyn ModerationStore,
) {
    let case = "standing";
    let (owner, bob, carol) = (user(case, "owner"), user(case, "bob"), user(case, "carol"));
    let (reader, writer) = (MemberRole::Reader, MemberRole::Writer);
    let publish = async |version: u64, members: Vec<(UserId, MemberRole)>| {
        ok(
            h.members()
                .apply_roster_by(&owner, roster(case, version, version, ""), members)
                .await,
            "publish a roster",
        )
    };
    let both = vec![(bob.clone(), writer), (carol.clone(), reader)];
    let first = publish(1, both.clone()).await;
    assert!(matches!(first, RosterOutcome::Applied(_)), "{first:?}");
    suspend(moderation, &owner).await;

    let before = ok(h.members().current_roster(&album(case)).await, "read");
    for granting in [
        vec![(bob.clone(), writer), (carol.clone(), writer)],
        vec![(user(case, "dave"), reader)],
    ] {
        assert_eq!(publish(2, granting).await, RosterOutcome::Suspended);
    }
    let after = ok(h.members().current_roster(&album(case)).await, "read");
    assert_eq!(after, before);
    let dave = membership(h, case, &user(case, "dave")).await;
    assert_eq!(dave, Membership::Never);

    let replayed = publish(1, both.clone()).await;
    assert!(
        matches!(replayed, RosterOutcome::Replayed(_)),
        "{replayed:?}"
    );
    let lowered = vec![(bob.clone(), reader), (carol.clone(), reader)];
    for (version, withdrawing) in [(2, lowered), (3, vec![(bob.clone(), reader)]), (4, vec![])] {
        let outcome = publish(version, withdrawing).await;
        assert!(matches!(outcome, RosterOutcome::Applied(_)), "{outcome:?}");
    }
    // What was removed is not held any more, so listing it again gives access.
    assert_eq!(
        publish(5, vec![(bob.clone(), reader)]).await,
        RosterOutcome::Suspended
    );

    let other = ok(
        h.members()
            .apply_roster_by(
                &user(case, "other"),
                roster("standing-other", 1, 1, ""),
                vec![(bob, reader)],
            )
            .await,
        "publish another owner's roster",
    );
    assert!(matches!(other, RosterOutcome::Applied(_)), "{other:?}");
}

// ===========================================================================================
// Blocks
// ===========================================================================================

/// The album of `case` that [`a_block_closes_the_blockers_albums_until_it_is_lifted`] publishes to,
/// and its owner. A store that reads the owner from the album's own row needs one first.
pub(crate) fn blocked_albums() -> [(AlbumId, UserId); 3] {
    [
        (album("block"), user("block", "ada")),
        (album("block-bobs"), user("block", "bob")),
        (album("block-carols"), user("block", "carol")),
    ]
}

/// A block shuts the account out of the blocker's albums at once, and only those, and lets neither
/// give the other access. Lifting it restores what the rosters say.
///
/// Apart from [`run_all`] because it needs the owners' standing and their albums.
pub async fn a_block_closes_the_blockers_albums_until_it_is_lifted(h: &dyn Harness) {
    let [(adas, ada), (_, bob), (_, carol)] = blocked_albums();
    let writer = MemberRole::Writer;
    let publish = async |owner: &UserId, case: &str, version: u64, members: &[&UserId]| {
        let members = members.iter().map(|user| ((*user).clone(), writer));
        let roster = roster(case, version, version, "");
        let outcome = h
            .members()
            .apply_roster_by(owner, roster, members.collect());
        ok(outcome.await, "publish a roster")
    };
    let block = async |since: Timestamp| {
        ok(
            h.members().set_block(&ada, &bob, since).await,
            "block an account",
        )
    };
    for (owner, case, members) in [
        (&ada, "block", [&bob, &carol]),
        (&carol, "block-carols", [&bob, &ada]),
    ] {
        let first = publish(owner, case, 1, &members).await;
        assert!(matches!(first, RosterOutcome::Applied(_)), "{first:?}");
    }

    let since = Timestamp::from_microsecond(1_700_000_000_000_001).expect("an instant");
    let blocked = BlockOutcome::Blocked {
        since,
        albums: vec![adas.clone()],
    };
    assert_eq!(block(since).await, blocked);
    let later = since + SignedDuration::from_secs(60);
    assert_eq!(
        block(later).await,
        blocked,
        "a second request moves nothing"
    );
    let listed = vec![Block {
        user: bob.clone(),
        since,
    }];
    assert_eq!(ok(h.members().blocks_of(&ada).await, "read"), listed);
    assert_eq!(ok(h.members().blocks_of(&bob).await, "read"), vec![]);

    let member = Membership::Member {
        role: writer,
        granted_epoch: 1,
    };
    let shut_out = Membership::Revoked(Revocation {
        at_version: 1,
        at_epoch: 1,
    });
    assert_eq!(membership(h, "block", &bob).await, shut_out);
    assert_eq!(membership(h, "block", &carol).await, member);
    assert_eq!(membership(h, "block-carols", &bob).await, member);
    let live: Vec<bool> = ok(h.members().listings(&bob).await, "read listings")
        .into_iter()
        .map(|listing| listing.live)
        .collect();
    assert_eq!(live, [false, true]);

    // Listing who is listed already gives nothing new. Neither may give the other access.
    let same = publish(&ada, "block", 2, &[&bob, &carol]).await;
    assert!(matches!(same, RosterOutcome::Applied(_)), "{same:?}");
    let refused = publish(&bob, "block-bobs", 1, &[&carol, &ada]).await;
    assert_eq!(refused, RosterOutcome::Blocked { user: ada.clone() });
    let removed = publish(&ada, "block", 3, &[&carol]).await;
    assert!(matches!(removed, RosterOutcome::Applied(_)), "{removed:?}");
    let refused = publish(&ada, "block", 4, &[&carol, &bob]).await;
    assert_eq!(refused, RosterOutcome::Blocked { user: bob.clone() });

    assert!(ok(h.members().lift_block(&ada, &bob).await, "unblock"));
    assert!(!ok(h.members().lift_block(&ada, &bob).await, "unblock"));
    let again = publish(&ada, "block", 4, &[&carol, &bob]).await;
    assert!(matches!(again, RosterOutcome::Applied(_)), "{again:?}");
    let member = Membership::Member {
        role: writer,
        granted_epoch: 4,
    };
    assert_eq!(membership(h, "block", &bob).await, member);
}

/// One account's list has an end, and a full one still answers for who is on it.
pub async fn an_accounts_blocks_are_bounded(h: &dyn Harness) {
    let blocker = user("bounded", "blocker");
    let since = Timestamp::UNIX_EPOCH;
    let block = async |n: usize| {
        let blocked = user("bounded", &format!("{n:05}"));
        let outcome = h.members().set_block(&blocker, &blocked, since).await;
        ok(outcome, "block an account")
    };
    for n in 0..MAX_BLOCKS {
        assert_ne!(block(n).await, BlockOutcome::Full);
    }
    assert_eq!(block(MAX_BLOCKS).await, BlockOutcome::Full);
    assert_ne!(block(0).await, BlockOutcome::Full);
}

// ===========================================================================================
// The whole suite
// ===========================================================================================

/// Run every case above against one harness, in order.
pub async fn run_all(h: &dyn Harness) {
    the_first_roster_is_applied_and_its_members_are_members(h).await;
    the_returned_record_is_the_record_the_next_read_produces(h).await;
    the_same_bytes_again_are_a_replay(h).await;
    a_stale_version_is_refused_and_changes_nothing(h).await;
    a_version_leap_is_refused_and_the_album_still_takes_its_next_roster(h).await;
    the_version_window_binds_an_albums_first_roster(h).await;
    an_epoch_regression_is_refused_and_changes_nothing(h).await;
    a_removal_that_does_not_advance_the_epoch_is_refused_and_changes_nothing(h).await;
    one_application_revokes_continues_and_admits(h).await;
    an_account_listed_twice_is_taken_once_last_entry_winning(h).await;

    an_omitted_member_is_revoked_at_the_rosters_version_and_epoch(h).await;
    a_re_admitted_member_gets_a_fresh_grant(h).await;
    a_continuing_members_role_changes_and_their_grant_does_not(h).await;
    an_unlisted_account_is_never_a_member(h).await;
    membership_does_not_leak_between_albums(h).await;
    an_accounts_listings_keep_the_albums_it_left(h).await;
}

#[cfg(test)]
mod tests;

/// The suite, against a real Postgres.
mod postgres_conformance {
    use sea_orm::{ConnectionTrait as _, DbBackend, Statement, TransactionTrait as _, Value};

    use super::super::PostgresMembership;
    use crate::membership::MembershipStore;
    use crate::membership::conformance::{self, Harness};
    use crate::postgres::testing;

    /// A store over one container.
    #[derive(Debug)]
    struct PostgresHarness {
        members: PostgresMembership,
    }

    impl Harness for PostgresHarness {
        fn members(&self) -> &dyn MembershipStore {
            &self.members
        }
    }

    use crate::membership::{
        BlockOutcome, MAX_BLOCKS, MemberRole, Membership, RosterOutcome, RosterRecord,
    };
    use crate::moderation::{ModerationStore as _, PostgresModeration};
    use crate::store::{AlbumId, UserId};

    #[tokio::test]
    async fn the_postgres_membership_store_conforms() {
        let Some(database) = testing::start("the Postgres membership store").await else {
            return;
        };
        let harness = PostgresHarness {
            members: PostgresMembership::new(database.connection().clone()),
        };
        conformance::run_all(&harness).await;
    }

    /// The two stores one database's rosters are decided on.
    fn stores(database: &testing::TestDatabase) -> (PostgresHarness, PostgresModeration) {
        let connection = || database.connection().clone();
        (
            PostgresHarness {
                members: PostgresMembership::new(connection()),
            },
            PostgresModeration::new(connection()),
        )
    }

    fn roster_of(album: &str, version: u64) -> RosterRecord {
        RosterRecord {
            album_id: AlbumId::new(album),
            roster_version: version,
            amk_epoch: version,
            attested_by_device: uuid::Uuid::nil(),
            received_at: jiff::Timestamp::UNIX_EPOCH,
            document: format!("{album}/v{version}").into_bytes(),
        }
    }

    const STANDING_SHARED: &str = "%lock_shared(hashtext('moderation_standing%";
    const STANDING_EXCLUSIVE: &str = "%xact_lock(hashtext('moderation_standing%";

    #[tokio::test]
    async fn the_postgres_store_decides_an_owners_roster_on_their_standing() {
        let Some(database) = testing::start("the Postgres roster standing").await else {
            return;
        };
        let (harness, moderation) = stores(&database);
        conformance::a_suspended_owner_publishes_only_rosters_that_grant_nothing(
            &harness,
            &moderation,
        )
        .await;
    }

    #[tokio::test]
    async fn the_postgres_store_keeps_a_block() {
        let Some(database) = testing::start("the Postgres user blocks").await else {
            return;
        };
        let (harness, _) = stores(&database);
        let run = async |sql: &str, values: Vec<Value>| {
            let statement = Statement::from_sql_and_values(DbBackend::Postgres, sql, values);
            let done = database.connection().execute_raw(statement).await;
            done.expect("the row is written");
        };
        for (album, owner) in conformance::blocked_albums() {
            run(
                "INSERT INTO albums (album_id, owner_id, protocol_version, created_at) \
                 VALUES ($1, $2, '2026-01-01', 0)",
                vec![
                    Value::from(album.as_str().to_owned()),
                    Value::from(owner.as_str().to_owned()),
                ],
            )
            .await;
        }
        conformance::a_block_closes_the_blockers_albums_until_it_is_lifted(&harness).await;

        run(
            "INSERT INTO user_blocks (blocker, blocked, since) \
             SELECT 'full', 'n' || n, 0 FROM generate_series(1, $1) AS n",
            vec![Value::from(i64::try_from(MAX_BLOCKS).expect("a small cap"))],
        )
        .await;
        let block = async |user: &str| {
            let (full, user) = (UserId::new("full"), UserId::new(user));
            let since = jiff::Timestamp::UNIX_EPOCH;
            let outcome = harness.members.set_block(&full, &user, since).await;
            outcome.expect("the store answers")
        };
        assert_eq!(block("one-more").await, BlockOutcome::Full);
        assert_ne!(block("n1").await, BlockOutcome::Full);
    }

    /// A suspension that is committing when a roster arrives is waited for and refuses it, and
    /// one that rolls back does not.
    ///
    /// The owner has no standing row yet, so nothing but the suspension's own lock orders them.
    #[tokio::test]
    async fn a_suspension_in_flight_is_waited_for_and_refuses_a_granting_roster() {
        let Some(database) = testing::start("the Postgres suspension race").await else {
            return;
        };
        let (harness, moderation) = stores(&database);
        let (owner, bob) = (UserId::new("race-owner"), UserId::new("race-bob"));
        for commits in [false, true] {
            let album = AlbumId::new(format!("race-{commits}"));
            let suspension = database.connection().begin().await.expect("begin");
            for (sql, values) in [
                (
                    "SELECT pg_advisory_xact_lock(hashtext('moderation_standing:' || $1))",
                    vec![Value::from(owner.as_str().to_owned())],
                ),
                (
                    "INSERT INTO moderation_standing (user_id, suspended_since) VALUES ($1, $2)",
                    vec![Value::from(owner.as_str().to_owned()), Value::from(0_i64)],
                ),
            ] {
                suspension
                    .execute_raw(Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        sql,
                        values,
                    ))
                    .await
                    .expect("suspend, uncommitted");
            }
            let (outcome, ()) = tokio::join!(
                harness.members.apply_roster_by(
                    &owner,
                    roster_of(album.as_str(), 1),
                    vec![(bob.clone(), MemberRole::Reader)],
                ),
                async {
                    testing::until_waiting(&database, STANDING_SHARED).await;
                    if commits {
                        suspension.commit().await.expect("commit");
                    } else {
                        suspension.rollback().await.expect("roll back");
                    }
                }
            );
            let outcome = outcome.expect("the store answers");
            let held = harness
                .members
                .membership(&album, &bob)
                .await
                .expect("the store answers");
            if commits {
                assert_eq!(outcome, RosterOutcome::Suspended);
                assert_eq!(held, Membership::Never);
            } else {
                assert!(matches!(outcome, RosterOutcome::Applied(_)), "{outcome:?}");
                assert!(matches!(held, Membership::Member { .. }));
            }
        }
        let standing = moderation.standing(&owner).await.expect("reads");
        assert!(!standing.may_write());
    }

    /// The store's own suspension waits for a roster that is already being decided, so no
    /// granting roster commits after it; and of two rosters of a suspended owner, the one that
    /// lists again what the first removes is judged on what the first left.
    #[tokio::test]
    async fn a_suspension_waits_for_a_roster_in_flight() {
        let Some(database) = testing::start("the Postgres roster order").await else {
            return;
        };
        let (harness, moderation) = stores(&database);
        let (owner, bob) = (UserId::new("order-owner"), UserId::new("order-bob"));
        let album = "order-album";
        let publish = async |version, members| {
            harness
                .members
                .apply_roster_by(&owner, roster_of(album, version), members)
                .await
                .expect("the store answers")
        };
        let hold_album = async || {
            let holder = database.connection().begin().await.expect("begin");
            holder
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT pg_advisory_xact_lock(hashtext($1))",
                    [Value::from(album.to_owned())],
                ))
                .await
                .expect("hold the album's roster lock");
            holder
        };

        // The roster has decided the standing and waits for the album; the suspension arrives.
        let holder = hold_album().await;
        let (granted, (), ()) = tokio::join!(
            publish(1, vec![(bob.clone(), MemberRole::Reader)]),
            async {
                testing::until_waiting(&database, "%xact_lock(hashtext($1))%").await;
                conformance::suspend(&moderation, &owner).await;
            },
            async {
                testing::until_waiting(&database, STANDING_EXCLUSIVE).await;
                holder.commit().await.expect("release the album");
            }
        );
        assert!(matches!(granted, RosterOutcome::Applied(_)), "{granted:?}");
        let standing = moderation.standing(&owner).await.expect("reads");
        assert!(!standing.may_write(), "the suspension committed after it");

        // Both rosters were sent while bob was held: a removal, then one listing bob again.
        let holder = hold_album().await;
        let (removed, readded, ()) = tokio::join!(
            publish(2, vec![]),
            async {
                testing::until_waiting(&database, "%xact_lock(hashtext($1))%").await;
                publish(3, vec![(bob.clone(), MemberRole::Reader)]).await
            },
            async {
                testing::until_waiting_for(&database, "%xact_lock(hashtext($1))%", 2).await;
                holder.commit().await.expect("release the album");
            }
        );
        assert!(matches!(removed, RosterOutcome::Applied(_)), "{removed:?}");
        assert_eq!(readded, RosterOutcome::Suspended);
        let held = harness
            .members
            .membership(&AlbumId::new(album), &bob)
            .await
            .expect("reads");
        assert!(matches!(held, Membership::Revoked(_)), "{held:?}");
    }
}

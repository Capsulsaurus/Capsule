use super::*;

/// Every table migration `000031` added carries an expiry the sweeper reads. A state table not
/// listed here would grow forever with nothing reporting it.
#[test]
fn every_state_table_is_swept() {
    let migration = include_str!("../../../migration/src/m20260902_000031_volatile_state.rs");
    let created: Vec<&str> = migration
        .lines()
        .filter_map(|line| line.trim().strip_prefix("CREATE TABLE "))
        .filter_map(|rest| rest.split_whitespace().next())
        .collect();
    let swept: Vec<&str> = SWEPT_TABLES.iter().map(|(table, _)| *table).collect();
    for table in &created {
        // The mailbox has no expiry of its own; it is deleted with its channel.
        if *table == "enrollment_mailbox" {
            continue;
        }
        assert!(swept.contains(table), "`{table}` is never swept");
    }
    // Two came later: replays, which the chain answers after the row, and hand-offs.
    let later = ["applied_manifests", "upload_hand_offs"];
    for table in swept.iter().filter(|table| !later.contains(table)) {
        assert!(
            created.contains(table),
            "`{table}` is swept but not created by 000031"
        );
    }
}

#[test]
fn a_report_totals_its_tables() {
    let mut report = SweepReport::default();
    assert_eq!(report.total(), 0);
    report.removed.insert("auth_sessions", 3);
    report.removed.insert("rate_counters", 4);
    assert_eq!(report.total(), 7);
}

/// The sweep, against a real Postgres.
mod postgres_conformance {
    use std::sync::Arc;

    use jiff::{SignedDuration, Timestamp};
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    use super::super::ExpirySweeper;
    use crate::postgres::testing;
    use crate::store::memory::ManualClock;
    use crate::store::postgres::PostgresStores;
    use crate::store::{
        AuthStateStore, ChallengeStore, ChallengeToken, Clock, RevokeAllChallenge, SessionId,
        SessionRecord, UserId,
    };

    async fn count(database: &testing::TestDatabase, table: &str) -> i64 {
        let row = database
            .connection()
            .query_one_raw(Statement::from_string(
                DbBackend::Postgres,
                format!("SELECT count(*) AS n FROM {table}"),
            ))
            .await
            .expect("counts")
            .expect("a row");
        row.try_get("", "n").expect("a count")
    }

    fn session(id: &str, at: Timestamp) -> SessionRecord {
        SessionRecord {
            session_id: SessionId::new(id),
            user_id: UserId::new("sweep-user"),
            lineage: crate::store::LineageId::new(id),
            rotated_from: None,
            created_at: at,
            authenticated_at: at,
            signed_in_at: at,
            last_active_at: at,
            user_agent: None,
            ip_address: None,
            cohort_hash: None,
            device_id: None,
        }
    }

    async fn run(database: &testing::TestDatabase, sql: &str) {
        database
            .connection()
            .execute_unprepared(sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }

    /// Seven days after registering, an account that published nothing goes with its rows and
    /// frees its address. Every other kind of account stays, whatever its age.
    #[tokio::test]
    async fn only_an_account_that_registered_a_key_and_never_published_is_deleted() {
        let Some(database) = testing::start("the sweep of unpublished accounts").await else {
            return;
        };
        let clock = ManualClock::default();
        let created = crate::postgres::time::to_micros(clock.now());
        for (user, key, issuer) in [
            ("unpublished", "'k'", "NULL"),
            ("published", "'k'", "NULL"),
            ("linked", "'k'", "'https://idp.example'"),
            ("provider", "NULL", "'https://idp.example'"),
            ("before-anchors", "NULL", "NULL"),
            ("holds-a-link", "'k'", "NULL"),
        ] {
            run(
                &database,
                &format!(
                    "INSERT INTO accounts (user_id, email, credential, created_at, updated_at, \
                       identity_key, oidc_issuer, oidc_subject) \
                     VALUES ('{user}', '{user}@example.test', 'c', {created}, {created}, {key}, \
                       {issuer}, CASE WHEN {issuer} IS NULL THEN NULL ELSE '{user}' END)"
                ),
            )
            .await;
            run(
                &database,
                &format!(
                    "INSERT INTO albums (album_id, owner_id, protocol_version, created_at) \
                     VALUES ('album-{user}', '{user}', 'p', {created}); \
                     INSERT INTO escrows (user_id, escrow, stored_at) \
                     VALUES ('{user}', 'b', {created})"
                ),
            )
            .await;
        }
        run(
            &database,
            &format!(
                "INSERT INTO device_directories \
                   (user_id, directory_version, document, identity_key, published_at) \
                 VALUES ('published', 1, 'd', 'k', {created}); \
                 INSERT INTO shares (opaque_id, owner_id, scope_kind, scope_id, metadata, \
                   wrapped_secret) \
                 VALUES ('s', 'holds-a-link', 'album', 'a', sha256('m'), sha256('w'))"
            ),
        )
        .await;
        let sweeper = ExpirySweeper::new(database.connection().clone(), Arc::new(clock.clone()));

        clock.advance(super::super::UNPUBLISHED_ACCOUNT_TTL - SignedDuration::from_secs(1));
        assert_eq!(sweeper.sweep().await.expect("sweeps").total(), 0);
        clock.advance(SignedDuration::from_secs(1));
        let report = sweeper.sweep().await.expect("sweeps");
        assert_eq!(report.removed.get("accounts"), Some(&1));
        for table in ["accounts", "albums", "escrows"] {
            assert_eq!(count(&database, table).await, 5, "{table}");
        }
        assert_eq!(sweeper.sweep().await.expect("sweeps").total(), 0);
    }

    /// The two orders of a publish and the sweep: a publish that holds the account's lock first
    /// keeps the account.
    #[tokio::test]
    async fn a_publish_under_way_keeps_its_account() {
        use sea_orm::TransactionTrait as _;

        let Some(database) = testing::start("the sweep against a publish").await else {
            return;
        };
        let clock = ManualClock::default();
        run(
            &database,
            "INSERT INTO accounts (user_id, email, credential, created_at, updated_at, \
               identity_key) VALUES ('racing', 'racing@example.test', 'c', 0, 0, 'k')",
        )
        .await;
        clock.advance(SignedDuration::from_hours(24 * 365 * 100));
        let publish = database.connection().begin().await.expect("begins");
        publish
            .execute_unprepared(
                "SELECT pg_advisory_xact_lock(hashtext('device_directories:racing')); \
                 INSERT INTO device_directories \
                   (user_id, directory_version, document, identity_key, published_at) \
                 VALUES ('racing', 1, 'd', 'k', 0)",
            )
            .await
            .expect("publishes");
        let sweeper = ExpirySweeper::new(database.connection().clone(), Arc::new(clock.clone()));
        let sweep = tokio::spawn(async move { sweeper.sweep().await });
        // The sweep is waiting for the lock, or has not asked for it yet. Either way the publish
        // was first.
        tokio::task::yield_now().await;
        publish.commit().await.expect("commits");
        let report = sweep.await.expect("joins").expect("sweeps");
        assert_eq!(report.removed.get("accounts"), None);
        assert_eq!(count(&database, "accounts").await, 1);
    }

    /// Expired rows go, in batches smaller than the backlog; live rows stay.
    #[tokio::test]
    async fn a_sweep_deletes_only_expired_rows_in_bounded_batches() {
        let Some(database) = testing::start("the Postgres expiry sweep").await else {
            return;
        };
        let clock = ManualClock::default();
        let shared: Arc<dyn Clock> = Arc::new(clock.clone());
        let stores = PostgresStores::with_uniform_ttl(
            database.connection().clone(),
            Arc::clone(&shared),
            SignedDuration::from_mins(1),
        );
        let auth = stores.auth();
        let challenges = stores.challenges();
        for n in 0..7 {
            auth.open_session(session(&format!("old-{n}"), clock.now()))
                .await
                .expect("opens");
        }
        challenges
            .issue(
                &ChallengeToken::new("old-challenge"),
                RevokeAllChallenge {
                    user_id: UserId::new("sweep-user"),
                    issued_at: clock.now(),
                },
            )
            .await
            .expect("issues");
        clock.advance(SignedDuration::from_mins(2));
        auth.open_session(session("new", clock.now()))
            .await
            .expect("opens");

        let sweeper = ExpirySweeper::new(database.connection().clone(), shared).with_batch(3);
        let report = sweeper.sweep().await.expect("sweeps");
        assert_eq!(report.removed.get("auth_sessions"), Some(&7));
        assert_eq!(report.removed.get("revoke_all_challenges"), Some(&1));
        assert_eq!(report.total(), 8);
        assert_eq!(count(&database, "auth_sessions").await, 1);
        assert!(
            auth.read_session(&SessionId::new("new"))
                .await
                .expect("reads")
                .is_some(),
            "a live session survives the sweep"
        );

        let again = sweeper.sweep().await.expect("sweeps");
        assert_eq!(again.total(), 0, "a second sweep finds nothing");
    }
}

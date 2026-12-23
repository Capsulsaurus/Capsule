/// The suite, against a real Postgres.
mod postgres_conformance {
    use std::sync::Arc;

    use sea_orm::{ConnectionTrait as _, DbBackend, Statement};

    use super::super::{PostgresTotp, SealReport};
    use crate::auth::AccountKey;
    use crate::auth::totp::TotpStore;
    use crate::auth::totp::conformance::{self, Harness};
    use crate::postgres::testing;
    use crate::store::UserId;

    /// A store over one container.
    #[derive(Debug)]
    struct PostgresHarness {
        enrollments: PostgresTotp,
    }

    impl Harness for PostgresHarness {
        fn enrollments(&self) -> &dyn TotpStore {
            &self.enrollments
        }
    }

    #[tokio::test]
    async fn the_postgres_totp_store_conforms() {
        let Some(database) = testing::start("the Postgres TOTP store").await else {
            return;
        };
        let harness = PostgresHarness {
            enrollments: PostgresTotp::new(
                database.connection().clone(),
                Arc::new(AccountKey::new(&[1; 32])),
            ),
        };
        conformance::run_all(&harness).await;

        let row = database
            .connection()
            .query_one_raw(Statement::from_string(
                DbBackend::Postgres,
                "SELECT count(*) AS plain FROM totp_enrollments WHERE secret NOT LIKE 'v1:%'",
            ))
            .await
            .expect("reads")
            .expect("one row");
        assert_eq!(
            row.try_get::<i64>("", "plain").expect("a count"),
            0,
            "no enrollment reached the table as text"
        );
    }

    #[tokio::test]
    async fn a_secret_an_earlier_server_wrote_as_text_is_sealed_once() {
        let Some(database) = testing::start("sealing old TOTP secrets").await else {
            return;
        };
        database
            .connection()
            .execute_raw(Statement::from_string(
                DbBackend::Postgres,
                "INSERT INTO totp_enrollments (user_id, secret, state, enrolled_at) \
                 VALUES ('alice', 'JBSWY3DPEHPK3PXP', 'active', 0)",
            ))
            .await
            .expect("an earlier server's row");
        let store = |byte| {
            PostgresTotp::new(
                database.connection().clone(),
                Arc::new(AccountKey::new(&[byte; 32])),
            )
        };
        let alice = UserId::new("alice");
        store(1)
            .read(&alice)
            .await
            .expect_err("text is refused until it is sealed");

        let report = |sealed, unopenable| SealReport { sealed, unopenable };
        assert_eq!(store(1).seal_legacy().await.expect("seals"), report(1, 0));
        assert_eq!(store(1).seal_legacy().await.expect("seals"), report(0, 0));
        let held = store(1).read(&alice).await.expect("reads").expect("held");
        assert_eq!(held.secret.expose_base32(), "JBSWY3DPEHPK3PXP");

        // Another key opens nothing, says so, and changes nothing.
        assert_eq!(store(2).seal_legacy().await.expect("seals"), report(0, 1));
        store(2).read(&alice).await.expect_err("the wrong key");
        store(1).read(&alice).await.expect("still there");
    }
}

/// The suite, against a real Postgres.
mod postgres_conformance {
    use std::sync::Arc;

    use sea_orm::{ConnectionTrait as _, DbBackend, Statement};

    use super::super::{PostgresSecondFactorRemoval, PostgresTotp, SealReport};
    use crate::auth::AccountKey;
    use crate::auth::totp::conformance::{self, Harness};
    use crate::auth::totp::{
        EnrollmentState, SecondFactorRemoval as _, TotpEnrollment, TotpSecret, TotpStore,
    };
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

    /// The operator removes a factor whose secret this host has no key to open.
    #[tokio::test]
    async fn an_operator_removes_a_factor_without_the_key() {
        let Some(database) = testing::start("removing a second factor").await else {
            return;
        };
        let user = UserId::new("lost-authenticator");
        let enrollments = PostgresTotp::new(
            database.connection().clone(),
            Arc::new(AccountKey::new(&[1; 32])),
        );
        enrollments
            .begin(TotpEnrollment {
                user_id: user.clone(),
                secret: TotpSecret::new("JBSWY3DPEHPK3PXP".to_owned()),
                state: EnrollmentState::Pending,
                last_step: None,
                enrolled_at: jiff::Timestamp::UNIX_EPOCH,
                activated_at: None,
            })
            .await
            .expect("begins");
        let operator = PostgresSecondFactorRemoval::new(database.connection().clone());
        let state = operator.state(&user).await.expect("reads");
        assert_eq!(state, Some(EnrollmentState::Pending));
        assert!(operator.remove(&user).await.expect("removes"));
        assert_eq!(operator.state(&user).await.expect("reads"), None);
        assert!(!operator.remove(&user).await.expect("removes"));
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

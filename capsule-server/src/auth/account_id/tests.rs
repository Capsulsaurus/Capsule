use std::sync::Arc;

use super::conformance::{Harness, run_all};
use super::*;
use crate::auth::{AccountRegistry, Credentials, InMemoryAccounts, InMemoryTotp};
use crate::directory::InMemoryDeviceDirectory;
use crate::escrow::InMemoryEscrow;
use crate::store::memory::{InMemoryAuthState, ManualClock};

#[derive(Debug)]
struct MemoryHarness {
    ids: InMemoryAccountIds,
    accounts: Arc<InMemoryAccounts>,
    stores: InMemoryAccountStores,
}

impl Harness for MemoryHarness {
    fn ids(&self) -> &dyn AccountIds {
        &self.ids
    }
    fn registry(&self) -> &dyn AccountRegistry {
        self.accounts.as_ref()
    }
    fn directories(&self) -> &dyn DeviceDirectoryStore {
        self.stores.directories.as_ref()
    }
    fn escrows(&self) -> &dyn EscrowStore {
        self.stores.escrows.as_ref()
    }
    fn totp(&self) -> &dyn TotpStore {
        self.stores.totp.as_ref()
    }
}

#[tokio::test]
async fn the_memory_adapter_conforms() {
    let accounts = Arc::new(InMemoryAccounts::new(
        Credentials::new().expect("a verifier"),
    ));
    let clock = Arc::new(ManualClock::new(Timestamp::UNIX_EPOCH));
    let stores = InMemoryAccountStores {
        accounts: accounts.clone(),
        sessions: Arc::new(InMemoryAuthState::new(
            clock,
            jiff::SignedDuration::from_secs(60),
        )),
        totp: Arc::new(InMemoryTotp::new()),
        directories: Arc::new(InMemoryDeviceDirectory::new()),
        escrows: Arc::new(InMemoryEscrow::new()),
    };
    run_all(&MemoryHarness {
        ids: InMemoryAccountIds::new(stores.clone()),
        accounts,
        stores,
    })
    .await;
}

mod postgres_conformance {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    use super::super::conformance::{Harness, run_all};
    use super::super::{AccountIds, AdoptOutcome, Adoption, PostgresAccountIds};
    use super::*;
    use crate::auth::{AccountKey, PostgresAccounts, PostgresTotp};
    use crate::directory::postgres::PostgresDeviceDirectory;
    use crate::escrow::PostgresEscrow;
    use crate::postgres::testing;

    #[derive(Debug)]
    struct PostgresHarness {
        ids: PostgresAccountIds,
        accounts: PostgresAccounts,
        directories: PostgresDeviceDirectory,
        escrows: PostgresEscrow,
        totp: PostgresTotp,
    }

    impl Harness for PostgresHarness {
        fn ids(&self) -> &dyn AccountIds {
            &self.ids
        }
        fn registry(&self) -> &dyn AccountRegistry {
            &self.accounts
        }
        fn directories(&self) -> &dyn DeviceDirectoryStore {
            &self.directories
        }
        fn escrows(&self) -> &dyn EscrowStore {
            &self.escrows
        }
        fn totp(&self) -> &dyn TotpStore {
            &self.totp
        }
    }

    fn harness(database: &testing::TestDatabase) -> PostgresHarness {
        let key = Arc::new(AccountKey::new(&[7; 32]));
        let db = || database.connection().clone();
        PostgresHarness {
            ids: PostgresAccountIds::new(db(), key.clone()),
            accounts: PostgresAccounts::new(
                db(),
                Credentials::new().expect("a verifier"),
                Arc::new(ManualClock::new(Timestamp::UNIX_EPOCH)),
            ),
            directories: PostgresDeviceDirectory::new(db()),
            escrows: PostgresEscrow::new(db()),
            totp: PostgresTotp::new(db(), key),
        }
    }

    #[tokio::test]
    async fn the_postgres_adapter_conforms() {
        let Some(database) = testing::start("account ids").await else {
            return;
        };
        run_all(&harness(&database)).await;
    }

    async fn run(database: &testing::TestDatabase, sql: &str) {
        database
            .connection()
            .execute_unprepared(sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }

    async fn answer(database: &testing::TestDatabase, sql: &str) -> i64 {
        database
            .connection()
            .query_one_raw(Statement::from_string(DbBackend::Postgres, sql))
            .await
            .expect("answers")
            .expect("a row")
            .try_get("", "n")
            .expect("a count")
    }

    /// An operator's decisions about an account, and the account's own history, go with it: a
    /// change of id is no way out of a suspension. Its sessions do not.
    #[tokio::test]
    async fn a_suspension_and_a_history_follow_the_account() {
        let Some(database) = testing::start("account id follows").await else {
            return;
        };
        let h = harness(&database);
        run(
            &database,
            "INSERT INTO accounts (user_id, email, credential, created_at, updated_at) \
               VALUES ('old', 'o@example.test', 'c', 0, 0); \
             INSERT INTO moderation_standing (user_id, suspended_since) VALUES ('old', 1); \
             INSERT INTO quota_usage (user_id, suspended_since, soft_limit, hard_limit, grace_micros) VALUES ('old', 1, 4, 5, 6); \
             INSERT INTO device_cohorts (user_id, cohort_hash, first_seen, last_seen) \
               VALUES ('old', 'c', 0, 0)",
        )
        .await;
        let adopt = |from: &'static str, to: &'static str| Adoption {
            from: UserId::new(from),
            to: UserId::new(to),
            identity_key: vec![1],
            at: Timestamp::UNIX_EPOCH,
        };
        assert_eq!(
            h.ids.adopt(&adopt("old", "new")).await.expect("answers"),
            AdoptOutcome::Adopted
        );
        for (table, expected) in [
            ("accounts", 1),
            ("moderation_standing", 1),
            ("quota_usage", 1),
            ("device_cohorts", 1),
        ] {
            for (id, count) in [("new", expected), ("old", 0)] {
                let sql = format!("SELECT count(*) AS n FROM {table} WHERE user_id = '{id}'");
                assert_eq!(answer(&database, &sql).await, count, "{sql}");
            }
        }
    }
}

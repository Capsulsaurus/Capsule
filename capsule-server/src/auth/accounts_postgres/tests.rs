/// The suite, against a real Postgres.
mod postgres_conformance {
    use std::sync::Arc;

    use super::super::PostgresAccounts;
    use crate::auth::administration::{AccountLinks, PostgresAccountLinks};
    use crate::auth::conformance::{self, Harness};
    use crate::auth::credential::Credentials;
    use crate::auth::directory::AccountDirectory;
    use crate::auth::oidc::FederatedAccounts;
    use crate::auth::profile::{AccountProfiles, PasswordChange};
    use crate::auth::registry::AccountRegistry;
    use crate::postgres::testing;
    use crate::store::memory::ManualClock;

    /// One adapter over one container.
    #[derive(Debug)]
    struct PostgresHarness {
        accounts: PostgresAccounts,
        links: PostgresAccountLinks,
    }

    impl Harness for PostgresHarness {
        fn registry(&self) -> &dyn AccountRegistry {
            &self.accounts
        }

        fn directory(&self) -> &dyn AccountDirectory {
            &self.accounts
        }

        fn profiles(&self) -> &dyn AccountProfiles {
            &self.accounts
        }

        fn passwords(&self) -> &dyn PasswordChange {
            &self.accounts
        }

        fn federated(&self) -> &dyn FederatedAccounts {
            &self.accounts
        }

        fn links(&self) -> &dyn AccountLinks {
            &self.links
        }
    }

    #[tokio::test]
    async fn the_postgres_account_store_conforms() {
        let Some(database) = testing::start("the Postgres account store").await else {
            return;
        };
        let harness = PostgresHarness {
            accounts: PostgresAccounts::new(
                database.connection().clone(),
                Credentials::with_reduced_cost().expect("the platform hashes"),
                Arc::new(ManualClock::default()),
            ),
            links: PostgresAccountLinks::new(database.connection().clone()),
        };
        conformance::run_all(&harness).await;
    }
}

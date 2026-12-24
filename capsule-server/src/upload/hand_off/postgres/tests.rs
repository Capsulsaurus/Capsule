use super::PostgresHandOffs;
use crate::postgres::testing;
use crate::upload::hand_off::HandOffStore;
use crate::upload::hand_off::conformance::{self, Harness};

#[derive(Debug)]
struct PostgresHarness(PostgresHandOffs);

impl Harness for PostgresHarness {
    fn hand_offs(&self) -> &dyn HandOffStore {
        &self.0
    }
}

#[tokio::test]
async fn the_postgres_hand_off_store_conforms() {
    let Some(database) = testing::start("the Postgres hand-off store").await else {
        return;
    };
    let store = PostgresHandOffs::new(database.connection().clone());
    conformance::run_all(&PostgresHarness(store)).await;
}

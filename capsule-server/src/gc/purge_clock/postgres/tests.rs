/// The suite, against a real Postgres.
mod postgres_conformance {
    use std::sync::Arc;

    use super::super::PostgresPurgeReadings;
    use crate::gc::purge_clock::conformance;
    use crate::postgres::testing;

    #[tokio::test]
    async fn the_postgres_purge_readings_conform() {
        let Some(database) = testing::start("the Postgres purge clock").await else {
            return;
        };
        let readings = PostgresPurgeReadings::new(database.connection().clone());
        conformance::the_last_saved_reading_is_read_back(&readings).await;
        conformance::a_clock_that_jumped_admits_no_pass_until_it_agrees_or_is_acknowledged(
            Arc::new(readings),
        )
        .await;
    }
}

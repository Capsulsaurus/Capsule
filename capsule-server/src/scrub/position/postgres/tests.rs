/// The suite, against a real Postgres.
mod postgres_conformance {
    use super::super::PostgresScrubPositions;
    use crate::postgres::testing;
    use crate::scrub::position::conformance;

    #[tokio::test]
    async fn the_postgres_positions_conform() {
        let Some(database) = testing::start("the Postgres scrub position").await else {
            return;
        };
        let positions = PostgresScrubPositions::new(database.connection().clone());
        conformance::the_last_saved_position_is_read_back(&positions).await;
    }
}

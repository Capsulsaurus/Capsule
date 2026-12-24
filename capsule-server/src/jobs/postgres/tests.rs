/// The suite, against a real Postgres.
mod postgres_conformance {
    use super::super::PostgresJobRuns;
    use crate::jobs::conformance;
    use crate::postgres::testing;

    #[tokio::test]
    async fn the_postgres_runs_conform() {
        let Some(database) = testing::start("the Postgres job runs").await else {
            return;
        };
        let runs = PostgresJobRuns::new(database.connection().clone());
        conformance::the_latest_success_of_each_job_is_kept(&runs).await;
    }
}

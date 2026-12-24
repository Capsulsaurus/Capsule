//! When each scheduled job last succeeded, so `capsule-server doctor` can say that one has
//! stopped running (#1384).

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // One row for each job, so it does not grow.
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE job_runs ( \
                   job TEXT PRIMARY KEY, \
                   succeeded_at BIGINT NOT NULL)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE job_runs")
            .await?;
        Ok(())
    }
}

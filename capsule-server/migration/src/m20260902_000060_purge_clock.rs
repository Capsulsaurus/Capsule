//! The wall clock and the time since boot at the last retention purge, which the next one checks
//! its clock against (#1739).

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // One row, so it does not grow.
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE purge_clock ( \
                   only_row BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (only_row), \
                   wall_at BIGINT NOT NULL, \
                   boot_id TEXT NOT NULL, \
                   since_boot_micros BIGINT NOT NULL)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE purge_clock")
            .await?;
        Ok(())
    }
}

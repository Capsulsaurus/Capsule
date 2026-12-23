//! Which blobs the server lost, and where the deep scrub stopped (#1370, #1407).

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // `lost_blobs` is asked by every feed page, for the addresses open in it, and is empty on
        // a healthy server. `scrub_position` holds one row or none.
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE lost_blobs ( \
                   address TEXT PRIMARY KEY, \
                   found_at BIGINT NOT NULL, \
                   repaired_at BIGINT); \
                 CREATE TABLE scrub_position ( \
                   only_row BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (only_row), \
                   after_address TEXT, \
                   round_started_at BIGINT NOT NULL)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE scrub_position; DROP TABLE lost_blobs")
            .await?;
        Ok(())
    }
}

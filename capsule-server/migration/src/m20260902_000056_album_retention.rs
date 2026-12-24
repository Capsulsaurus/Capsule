//! How long an album keeps a deleted photo by default, in seconds (#1697). It is fixed when the
//! album is provisioned and never under 30 days, which every album so far has.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE albums ADD COLUMN retention_secs BIGINT NOT NULL DEFAULT 2592000 \
                     CHECK (retention_secs >= 2592000)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE albums DROP COLUMN retention_secs")
            .await?;
        Ok(())
    }
}

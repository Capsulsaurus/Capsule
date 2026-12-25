//! A pending enrollment names the channel it will open (#1582), so that the device that issued the
//! code can be told it. A code pending at the upgrade is dropped: it lives ten minutes, and its
//! issuer was never told a channel.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "DELETE FROM enrollment_codes; \
                 ALTER TABLE enrollment_codes ADD COLUMN channel_id TEXT NOT NULL",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE enrollment_codes DROP COLUMN channel_id")
            .await?;
        Ok(())
    }
}

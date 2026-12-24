//! A subscription records when its album's pulls began to fail (#1611), so an album whose home
//! server has been gone for a month can be marked degraded. The pull worker's own schedule
//! forgets a job a week after its last attempt.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE federation_subscriptions ADD COLUMN failing_since BIGINT",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE federation_subscriptions DROP COLUMN failing_since")
            .await?;
        Ok(())
    }
}

//! How long an applied lifecycle manifest is answered from its own row (#1598). After that an
//! exact replay is answered from the asset's chain, and the expiry sweep deletes the row.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // When a row already here was applied is not recorded, so each gets the whole 30 days.
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE applied_manifests ADD COLUMN answered_until BIGINT NOT NULL \
                   DEFAULT (extract(epoch FROM now() + INTERVAL '30 days') * 1000000)::BIGINT; \
                 ALTER TABLE applied_manifests ALTER COLUMN answered_until DROP DEFAULT; \
                 CREATE INDEX idx_applied_manifests_answered_until \
                   ON applied_manifests (answered_until)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE applied_manifests DROP COLUMN answered_until")
            .await?;
        Ok(())
    }
}

//! The identity key a deleted account's id is kept for (#1720).
//!
//! An account that never published a directory is deleted, and the library that took its id, or
//! that began with it, still signs under it. The key says who may have the id again. Null for an
//! id nobody may.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE used_account_ids ADD COLUMN kept_for BYTEA")
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE used_account_ids DROP COLUMN kept_for")
            .await?;
        Ok(())
    }
}

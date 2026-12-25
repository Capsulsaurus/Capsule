//! The account that made each asset (#1578): beside the album's owner, the only one whose delete may
//! ask for less than the album's retention window. `NULL` for a row from before, whose creator
//! nothing here records.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE assets ADD COLUMN created_by TEXT NULL")
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE assets DROP COLUMN created_by")
            .await?;
        Ok(())
    }
}

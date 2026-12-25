//! The account ids this server has used and no longer does (#1720).
//!
//! An account may take the id of a library that began offline, once. The id it leaves, and the id
//! of an account that is deleted, stay here so that nobody can take either.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE used_account_ids ( \
                   user_id     TEXT   PRIMARY KEY, \
                   replaced_by TEXT   UNIQUE, \
                   used_until  BIGINT NOT NULL)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE used_account_ids")
            .await?;
        Ok(())
    }
}

//! The signed entry of each moderation action, and its number in the account's record (#1456).
//! `NULL` for an action from before entries were signed.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE moderation_events \
                   ADD COLUMN account_seq BIGINT, \
                   ADD COLUMN entry BYTEA, \
                   ADD CONSTRAINT moderation_events_entry \
                     CHECK ((account_seq IS NULL) = (entry IS NULL)), \
                   ADD CONSTRAINT moderation_events_account_seq UNIQUE (user_id, account_seq)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE moderation_events \
                   DROP CONSTRAINT moderation_events_account_seq, \
                   DROP CONSTRAINT moderation_events_entry, \
                   DROP COLUMN entry, \
                   DROP COLUMN account_seq",
            )
            .await?;
        Ok(())
    }
}

//! An upload link no longer records the public half of its Drop Key (#1639). It reaches a guest in
//! the fragment of the link and nowhere else, and nothing on the server read it.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE drop_links DROP COLUMN drop_pubkey")
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE drop_links ADD COLUMN drop_pubkey BYTEA NOT NULL DEFAULT ''; \
                 ALTER TABLE drop_links ALTER COLUMN drop_pubkey DROP DEFAULT",
            )
            .await?;
        Ok(())
    }
}

//! An index on the links of one owner that are not revoked (#2164), in the order their list is paged
//! in, so a page reads its own links and not every link of the server.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE INDEX shares_unrevoked_by_owner \
                   ON shares (owner_id, opaque_id COLLATE \"C\") WHERE revoked_at IS NULL",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP INDEX shares_unrevoked_by_owner")
            .await?;
        Ok(())
    }
}

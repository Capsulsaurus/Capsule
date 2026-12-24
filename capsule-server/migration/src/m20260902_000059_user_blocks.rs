//! The accounts a user blocked (#1457).

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE user_blocks ( \
                   blocker TEXT NOT NULL, \
                   blocked TEXT NOT NULL, \
                   since BIGINT NOT NULL, \
                   PRIMARY KEY (blocker, blocked) \
                 ); \
                 CREATE INDEX user_blocks_blocked ON user_blocks (blocked)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE user_blocks")
            .await?;
        Ok(())
    }
}

//! What the server's clock is judged against at boot (#1480): the newest instant each owner's
//! ledger recorded, and the recorded instants an operator said were wrong.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Nullable rather than backfilled: the instants are inside the ledgers' signed entries,
        // which SQL cannot read. The next append of each owner records one, and until any has,
        // the newest receipt stands in.
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE owner_ledger_heads ADD COLUMN recorded_at BIGINT; \
                 CREATE TABLE clock_acknowledgements ( \
                   recorded_at BIGINT NOT NULL, \
                   acknowledged_at BIGINT NOT NULL, \
                   PRIMARY KEY (recorded_at, acknowledged_at))",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "DROP TABLE clock_acknowledgements; \
                 ALTER TABLE owner_ledger_heads DROP COLUMN recorded_at",
            )
            .await?;
        Ok(())
    }
}

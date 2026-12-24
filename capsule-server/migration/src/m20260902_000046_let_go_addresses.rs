//! Every address an asset referenced and dropped, so that no share link serves one as its own
//! record once the asset is gone (#1372).
//!
//! What was dropped before this was recorded nowhere but in the two blobs a purged row's manifest
//! named, which the row keeps. Those are carried over.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE asset_let_go (address BYTEA PRIMARY KEY); \
                 INSERT INTO asset_let_go (address) \
                   SELECT DISTINCT n.address FROM assets a \
                   CROSS JOIN LATERAL (VALUES (a.named_original), (a.named_metadata)) \
                     AS n (address) \
                   WHERE a.state = 'tombstoned' AND n.address IS NOT NULL \
                     AND NOT EXISTS (SELECT 1 FROM asset_blobs b WHERE b.asset_id = a.asset_id)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE asset_let_go")
            .await?;
        Ok(())
    }
}

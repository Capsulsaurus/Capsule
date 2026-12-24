//! Which device of an account uploads another's bundle, for how long, and what it has still to
//! send (#1481).

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE upload_hand_offs ( \
                   user_id TEXT NOT NULL, \
                   hand_off_id TEXT NOT NULL, \
                   registration BYTEA NOT NULL CHECK (octet_length(registration) = 32), \
                   asset_id TEXT NOT NULL, \
                   origin TEXT NOT NULL, \
                   courier TEXT NOT NULL, \
                   address BYTEA NOT NULL CHECK (octet_length(address) = 32), \
                   members INTEGER NOT NULL, \
                   remaining BYTEA[] NOT NULL, \
                   start_by BIGINT NOT NULL, \
                   liveness_secs BIGINT NOT NULL, \
                   progress_at BIGINT NOT NULL, \
                   state TEXT NOT NULL, \
                   expires_at BIGINT NOT NULL, \
                   PRIMARY KEY (user_id, hand_off_id)); \
                 CREATE INDEX upload_hand_offs_started ON upload_hand_offs (user_id, asset_id) \
                   WHERE state = 'started'; \
                 CREATE INDEX upload_hand_offs_expiry ON upload_hand_offs (expires_at)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE upload_hand_offs")
            .await?;
        Ok(())
    }
}

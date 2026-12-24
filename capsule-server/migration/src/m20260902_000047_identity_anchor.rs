//! The identity key an account registers with, on the account's own row (#1441).
//!
//! Null for a provider-created account, which its first directory publish anchors, and for an
//! account registered before this. The sweep of accounts that never published reads the null as
//! "not to be swept", so no earlier account is deleted.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE accounts ADD COLUMN identity_key BYTEA")
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE accounts DROP COLUMN identity_key")
            .await?;
        Ok(())
    }
}

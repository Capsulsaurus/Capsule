//! The quota ledger's per-account limits (#1466): what an operator set in place of the
//! deployment's defaults.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // All three or none: a row with half an override would leave a reader to invent the
        // rest. `NULL` is an account on the deployment's defaults, which every existing one is.
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE quota_usage \
                   ADD COLUMN soft_limit BIGINT, \
                   ADD COLUMN hard_limit BIGINT, \
                   ADD COLUMN grace_micros BIGINT, \
                   ADD CONSTRAINT quota_usage_override_whole \
                     CHECK (num_nulls(soft_limit, hard_limit, grace_micros) IN (0, 3)), \
                   ADD CONSTRAINT quota_usage_override_ordered \
                     CHECK (soft_limit >= 0 AND soft_limit <= hard_limit AND grace_micros >= 0)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE quota_usage \
                   DROP COLUMN soft_limit, \
                   DROP COLUMN hard_limit, \
                   DROP COLUMN grace_micros",
            )
            .await?;
        Ok(())
    }
}

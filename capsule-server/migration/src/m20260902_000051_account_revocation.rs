//! The certificate that ends an account, beside its device directory (#1584).

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE device_directories ADD COLUMN revocation BYTEA")
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // An account that was ended would come back, so a rollback refuses.
        manager
            .get_connection()
            .execute_unprepared(
                "DO $$ BEGIN \
                   IF EXISTS (SELECT 1 FROM device_directories WHERE revocation IS NOT NULL) THEN \
                     RAISE EXCEPTION 'an account was ended, which cannot be taken back'; \
                   END IF; \
                 END $$; \
                 ALTER TABLE device_directories DROP COLUMN revocation",
            )
            .await?;
        Ok(())
    }
}

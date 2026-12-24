//! The album an owner pointed their imports at (#1620). An owner without a row uses the default
//! album their devices derive. The reference keeps the album for as long as it is pointed at.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE owner_default_albums ( \
                     owner_id TEXT PRIMARY KEY, \
                     album_id TEXT NOT NULL REFERENCES albums (album_id) \
                 )",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE owner_default_albums")
            .await?;
        Ok(())
    }
}

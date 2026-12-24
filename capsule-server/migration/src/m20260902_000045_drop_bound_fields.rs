//! A drop keeps every field its key wrap binds, and a link keeps its sealed Drop Key (#1511, #1473,
//! #1637).
//!
//! - `drop_pending` and `drop_inbox` gain the descriptor's `plaintext_size`, `chunk_size` and
//!   `nonce_prefix`, without which the owner cannot open the key, and lose `suggested_filename`,
//!   which now travels sealed.
//! - `drop_links` gains the sealed private half of the Drop Key and the time it was provisioned.
//!
//! Links provisioned before this never had their private half stored anywhere a later session
//! could read it, and no drop through one can be opened. They are revoked, so that no guest sends
//! another, and their passphrase verifiers, which were made under another rule, go. Drops already
//! in an inbox stay for their owner to discard, with zeroes where the descriptor was not kept.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let connection = manager.get_connection();
        for table in ["drop_pending", "drop_inbox"] {
            connection
                .execute_unprepared(&format!(
                    "ALTER TABLE {table} \
                       ADD COLUMN plaintext_size BIGINT NOT NULL DEFAULT 0, \
                       ADD COLUMN chunk_size BIGINT NOT NULL DEFAULT 0, \
                       ADD COLUMN nonce_prefix BYTEA NOT NULL DEFAULT '\\x00000000000000', \
                       DROP COLUMN suggested_filename; \
                     ALTER TABLE {table} \
                       ALTER COLUMN plaintext_size DROP DEFAULT, \
                       ALTER COLUMN chunk_size DROP DEFAULT, \
                       ALTER COLUMN nonce_prefix DROP DEFAULT"
                ))
                .await?;
        }
        connection
            .execute_unprepared(
                "ALTER TABLE drop_links \
                   ADD COLUMN sealed_drop_key BYTEA NULL, \
                   ADD COLUMN created_at BIGINT NOT NULL \
                     DEFAULT (EXTRACT(EPOCH FROM now()) * 1000000)::BIGINT; \
                 ALTER TABLE drop_links ALTER COLUMN created_at DROP DEFAULT; \
                 UPDATE drop_links SET \
                   revoked_at = COALESCE(revoked_at, created_at), \
                   passphrase_verifier = NULL; \
                 CREATE INDEX IF NOT EXISTS idx_drop_links_owner \
                   ON drop_links (owner_id, created_at)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let connection = manager.get_connection();
        connection
            .execute_unprepared(
                "DROP INDEX IF EXISTS idx_drop_links_owner; \
                 ALTER TABLE drop_links DROP COLUMN sealed_drop_key, DROP COLUMN created_at",
            )
            .await?;
        for table in ["drop_pending", "drop_inbox"] {
            connection
                .execute_unprepared(&format!(
                    "ALTER TABLE {table} \
                       DROP COLUMN plaintext_size, \
                       DROP COLUMN chunk_size, \
                       DROP COLUMN nonce_prefix, \
                       ADD COLUMN suggested_filename TEXT NULL"
                ))
                .await?;
        }
        Ok(())
    }
}

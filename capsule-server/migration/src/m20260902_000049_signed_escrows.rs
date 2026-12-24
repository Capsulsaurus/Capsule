//! Escrow stores are signed and numbered (#1361, #1444).
//!
//! The wrapped master key and the sealed identity it opens become one record, kept with the change
//! that waits to replace it. A row from before is rewritten as the unsigned record a client reads
//! as generation 0: the canonical CBOR of `{blobs: {wrapped_master, sealed_identity}}`, whose
//! identity is empty where none was stored. A sealed identity with no escrow beside it is dropped:
//! nothing the server holds could open it, and the device that stored it still has it.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE FUNCTION pg_temp.cbor_bytes(b BYTEA) RETURNS BYTEA LANGUAGE sql AS $$ \
                   SELECT CASE \
                     WHEN octet_length(b) < 24 THEN set_byte('\\x40', 0, 64 + octet_length(b)) \
                     WHEN octet_length(b) < 256 \
                       THEN '\\x58'::BYTEA || substring(int4send(octet_length(b)) FROM 4) \
                     WHEN octet_length(b) < 65536 \
                       THEN '\\x59'::BYTEA || substring(int4send(octet_length(b)) FROM 3) \
                     ELSE '\\x5a'::BYTEA || int4send(octet_length(b)) END || b $$; \
                 ALTER TABLE escrows RENAME COLUMN blob TO escrow; \
                 ALTER TABLE escrows \
                   ADD COLUMN generation           BIGINT NOT NULL DEFAULT 0, \
                   ADD COLUMN pending_escrow       BYTEA, \
                   ADD COLUMN pending_generation   BIGINT, \
                   ADD COLUMN pending_stored_at    BIGINT, \
                   ADD COLUMN pending_effective_at BIGINT, \
                   ADD CONSTRAINT escrows_pending_whole CHECK ( \
                     num_nulls(pending_escrow, pending_generation, pending_stored_at, \
                               pending_effective_at) IN (0, 4)); \
                 UPDATE escrows SET escrow = \
                   '\\xa165'::BYTEA || convert_to('blobs', 'UTF8') || \
                   '\\xa26e'::BYTEA || convert_to('wrapped_master', 'UTF8') || \
                   pg_temp.cbor_bytes(escrow) || \
                   '\\x6f'::BYTEA || convert_to('sealed_identity', 'UTF8') || \
                   pg_temp.cbor_bytes(coalesce( \
                     (SELECT blob FROM sealed_identities s WHERE s.user_id = escrows.user_id), \
                     ''::BYTEA)); \
                 DROP FUNCTION pg_temp.cbor_bytes(BYTEA); \
                 DROP TABLE sealed_identities; \
                 ALTER TABLE album_key_escrows \
                   ADD COLUMN generation BIGINT NOT NULL DEFAULT 0",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // A signed record cannot be split back into the blobs it holds, so a rollback refuses
        // rather than lose the accounts' only recovery path.
        manager
            .get_connection()
            .execute_unprepared(
                "DO $$ BEGIN \
                   IF EXISTS (SELECT 1 FROM escrows) THEN \
                     RAISE EXCEPTION 'signed escrows are stored and cannot be converted back'; \
                   END IF; \
                 END $$; \
                 ALTER TABLE album_key_escrows DROP COLUMN generation; \
                 CREATE TABLE sealed_identities ( \
                   user_id   TEXT   PRIMARY KEY, \
                   blob      BYTEA  NOT NULL, \
                   stored_at BIGINT NOT NULL); \
                 ALTER TABLE escrows \
                   DROP CONSTRAINT escrows_pending_whole, \
                   DROP COLUMN generation, \
                   DROP COLUMN pending_escrow, \
                   DROP COLUMN pending_generation, \
                   DROP COLUMN pending_stored_at, \
                   DROP COLUMN pending_effective_at; \
                 ALTER TABLE escrows RENAME COLUMN escrow TO blob",
            )
            .await?;
        Ok(())
    }
}

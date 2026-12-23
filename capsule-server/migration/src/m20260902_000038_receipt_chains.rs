//! Per-owner custody-receipt chains (#1242), and one durable copy of a receipt's bytes (#1602).
//!
//! A row keeps where the receipt stands and its hash. Its bytes are dropped once the owner ledger
//! holds them, which is the one update the table takes.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

const UP: &str = "
ALTER TABLE custody_receipts DISABLE TRIGGER custody_receipts_no_update_or_delete;
ALTER TABLE custody_receipts
    ADD COLUMN owner_id TEXT,
    ADD COLUMN receipt_version SMALLINT,
    ADD COLUMN receipt_hash BYTEA,
    ADD COLUMN ledger_seq BIGINT,
    ALTER COLUMN receipt DROP NOT NULL;
UPDATE custody_receipts AS r SET
    receipt_version = 1,
    receipt_hash = sha256(r.receipt),
    owner_id = (SELECT a.owner_id FROM assets a WHERE a.asset_id = r.asset_id);
ALTER TABLE custody_receipts
    DROP CONSTRAINT custody_receipts_pkey,
    ALTER COLUMN receipt_version SET NOT NULL,
    ALTER COLUMN receipt_hash SET NOT NULL,
    ADD PRIMARY KEY (receipt_hash),
    ADD CONSTRAINT custody_receipts_hash_length CHECK (octet_length(receipt_hash) = 32),
    ADD CONSTRAINT custody_receipts_owned CHECK (receipt_version = 1 OR owner_id IS NOT NULL),
    ADD CONSTRAINT custody_receipts_kept CHECK (receipt IS NOT NULL OR ledger_seq IS NOT NULL);
CREATE UNIQUE INDEX uq_custody_receipts_chain
    ON custody_receipts (owner_id, receipt_version, receipt_seq);
CREATE UNIQUE INDEX uq_custody_receipts_server_chain
    ON custody_receipts (receipt_seq) WHERE receipt_version = 1;
CREATE INDEX idx_custody_receipts_unledgered
    ON custody_receipts (owner_id) WHERE receipt IS NOT NULL;
CREATE TABLE custody_receipt_heads (
    owner_id TEXT PRIMARY KEY,
    receipt_seq BIGINT NOT NULL,
    receipt_hash BYTEA CHECK (octet_length(receipt_hash) = 32),
    CHECK ((receipt_seq = 0) = (receipt_hash IS NULL))
);
CREATE OR REPLACE FUNCTION custody_receipts_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF OLD.receipt IS NOT NULL AND NEW.receipt IS NULL
            AND OLD.ledger_seq IS NULL AND NEW.ledger_seq IS NOT NULL
            AND ROW(NEW.receipt_seq, NEW.upload_id, NEW.asset_id, NEW.owner_id,
                    NEW.receipt_version, NEW.receipt_hash)
                IS NOT DISTINCT FROM
                ROW(OLD.receipt_seq, OLD.upload_id, OLD.asset_id, OLD.owner_id,
                    OLD.receipt_version, OLD.receipt_hash)
        THEN
            RETURN NEW;
        END IF;
    END IF;
    RAISE EXCEPTION 'custody_receipts is append-only: % is refused', TG_OP;
END;
$$;
ALTER TABLE custody_receipts ENABLE TRIGGER custody_receipts_no_update_or_delete;
";

/// Refused once a receipt exists that the old schema cannot hold: dropping it would lose evidence.
const DOWN: &str = "
DO $$ BEGIN
    IF EXISTS (SELECT 1 FROM custody_receipts WHERE receipt_version <> 1 OR receipt IS NULL) THEN
        RAISE EXCEPTION 'custody_receipts holds receipts the previous schema cannot: restore a backup instead';
    END IF;
END $$;
DROP TABLE custody_receipt_heads;
ALTER TABLE custody_receipts
    DROP CONSTRAINT custody_receipts_pkey,
    DROP COLUMN owner_id,
    DROP COLUMN receipt_version,
    DROP COLUMN receipt_hash,
    DROP COLUMN ledger_seq,
    ALTER COLUMN receipt SET NOT NULL,
    ADD PRIMARY KEY (receipt_seq);
CREATE OR REPLACE FUNCTION custody_receipts_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'custody_receipts is append-only: % is refused', TG_OP;
END;
$$;
";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(DOWN).await?;
        Ok(())
    }
}

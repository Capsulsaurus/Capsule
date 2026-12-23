//! Every content address is stored as its 32 raw bytes, and the database checks the length
//! (#1600). An address was 64 hex characters of text, and nothing checked them.
//!
//! In place and without loss: each column is converted by its own `decode`, which rebuilds the
//! indexes and keys over it. A value that is not 64 lowercase hex characters stops the whole
//! migration before anything changed, naming its table and column, because no address the server
//! wrote looks like that and dropping one would drop a reference to a blob. Every table named here
//! is locked meanwhile, so the server is stopped first, as for every upgrade.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

/// The columns that held an address as hex text.
const HEX: [(&str, &str); 17] = [
    ("asset_blobs", "address"),
    ("asset_superseded", "address"),
    ("assets", "named_metadata"),
    ("assets", "named_original"),
    ("collection_marks", "address"),
    ("drop_inbox", "address"),
    ("federation_accepted_entries", "metadata_blob"),
    ("federation_accepted_entry_blobs", "address"),
    ("federation_pulled_assets", "metadata_blob"),
    ("federation_pulled_metadata_blobs", "address"),
    ("lost_blobs", "address"),
    ("quota_attributions", "address"),
    ("quota_pulled_holdings", "address"),
    ("scrub_position", "after_address"),
    ("share_serves", "address"),
    ("shares", "metadata"),
    ("upload_sessions", "expected_hash"),
];

/// The columns that already held a hash as bytes, of no checked length.
const UNCHECKED: [(&str, &str); 5] = [
    ("applied_manifests", "manifest_hash"),
    ("assets", "chain_head"),
    ("federation_accepted_entries", "head"),
    ("federation_pulled_assets", "head"),
    ("federation_rejected_hashes", "hash"),
];

/// The triggers whose conditions read a converted column, which PostgreSQL refuses to convert
/// while they stand.
const TRIGGERS: [(&str, &str, &str); 2] = [
    (
        "quota_pulled_blob_rekeyed",
        "federation_pulled_metadata_blobs",
        "OLD.peer_id IS DISTINCT FROM NEW.peer_id OR OLD.album_id IS DISTINCT FROM NEW.album_id \
         OR OLD.address IS DISTINCT FROM NEW.address OR OLD.size IS DISTINCT FROM NEW.size",
    ),
    (
        "quota_pulled_attribution_rekeyed",
        "quota_attributions",
        "OLD.address IS DISTINCT FROM NEW.address OR OLD.user_id IS DISTINCT FROM NEW.user_id",
    ),
];

/// The name of the length check on `column`.
fn check(table: &str, column: &str) -> String {
    format!("{table}_{column}_is_32_bytes")
}

/// Drop the triggers, run `conversions`, and put the triggers back.
async fn without_triggers(
    connection: &impl ConnectionTrait,
    conversions: Vec<String>,
) -> Result<(), DbErr> {
    let drops = TRIGGERS.map(|(name, table, _)| format!("DROP TRIGGER {name} ON {table}"));
    let creates = TRIGGERS.map(|(name, table, when)| {
        format!(
            "CREATE TRIGGER {name} BEFORE UPDATE ON {table} FOR EACH ROW WHEN ({when}) \
             EXECUTE FUNCTION quota_pulled_refuse_rekey()"
        )
    });
    for statement in drops.into_iter().chain(conversions).chain(creates) {
        connection.execute_unprepared(&statement).await?;
    }
    Ok(())
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let connection = manager.get_connection();
        for (table, column) in HEX {
            connection
                .execute_unprepared(&format!(
                    "DO $$ BEGIN \
                       IF EXISTS (SELECT 1 FROM {table} WHERE {column} !~ '^[0-9a-f]{{64}}$') THEN \
                         RAISE EXCEPTION '{table}.{column} holds a value that is not a content \
                                          address; nothing was changed'; \
                       END IF; \
                     END $$"
                ))
                .await?;
        }
        let mut conversions: Vec<String> = HEX
            .iter()
            .map(|(table, column)| {
                format!(
                    "ALTER TABLE {table} ALTER COLUMN {column} TYPE BYTEA \
                       USING decode({column}, 'hex')"
                )
            })
            .collect();
        conversions.extend(HEX.iter().chain(&UNCHECKED).map(|(table, column)| {
            format!(
                "ALTER TABLE {table} ADD CONSTRAINT {} CHECK (octet_length({column}) = 32)",
                check(table, column)
            )
        }));
        without_triggers(connection, conversions).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut conversions: Vec<String> = HEX
            .iter()
            .chain(&UNCHECKED)
            .map(|(table, column)| {
                format!(
                    "ALTER TABLE {table} DROP CONSTRAINT {}",
                    check(table, column)
                )
            })
            .collect();
        conversions.extend(HEX.iter().map(|(table, column)| {
            format!(
                "ALTER TABLE {table} ALTER COLUMN {column} TYPE TEXT \
                   USING encode({column}, 'hex')"
            )
        }));
        without_triggers(manager.get_connection(), conversions).await
    }
}

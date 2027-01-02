//! The Postgres adapters' shared half: the pool, the error mapping, the instant conversion, and
//! the container harness the conformance suites run against (#402).
//!
//! # Why the adapters are not in here
//!
//! Only the cross-cutting machinery lives in this module. Each adapter lives beside the port it
//! implements — `index/postgres.rs`, `auth/accounts_postgres.rs`, `store/cohorts_postgres.rs`,
//! `quota/postgres.rs`, `membership/postgres.rs` — because contract ownership is assigned
//! per *behaviour module* rather than per backend, and the tree already does it that way for the blob store
//! (`blob/fs.rs`, `blob/memory.rs`). A `postgres/` tree holding every adapter would make one
//! directory the co-owner of every durable contract in the crate.
//!
//! Nothing forces the alternative either: no invariant in these ports needs a transaction
//! spanning two of them. The sequence mint is inside `record_blob`, the attribution check is
//! inside `QuotaStore::charge`, and the account row is one table.
//!
//! # Migrations are applied by a separate binary, and `serve` refuses to run without them
//!
//! `capsule-server` takes `capsule-server-migration` as a **dev-dependency only**, so
//! `Migrator::up` is not reachable from the server binary at all: a server that migrated on
//! start would migrate once per replica during a rolling deploy. What the server does instead is
//! [`assert_schema_current`]: it reads
//! `seaql_migrations` and refuses to boot unless every ordinal it was built against has been
//! applied, naming the command an operator has to run — and reads the migration crate's
//! checksum ledger beside it, refusing an applied ordinal whose source has changed since it ran
//! (#524).
//!
//! That is also the safer rollout. A server that migrates on start runs the migration once per
//! replica during a rolling deploy — a schema change racing itself — and gives every replica
//! the privileges a DDL statement needs.

pub(crate) mod address;
pub mod error;
pub mod time;

#[cfg(test)]
pub(crate) mod testing;

use std::time::Duration;

use sea_orm::{ConnectOptions, Database, DatabaseConnection, DbBackend, Statement};

/// One migration this binary was built against: its name and the checksum of its source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpectedMigration {
    /// The ordinal's name, as `seaql_migrations.version` records it.
    pub name: &'static str,
    /// The lowercase hex SHA-256 of the migration's source, as the migration crate's
    /// `checksum` computes it and its checksum ledger records it.
    pub checksum: &'static str,
}

/// The migrations this binary was built against, oldest first, each with its checksum.
///
/// Compiled in rather than read from the migration crate, which `capsule-server` cannot link.
/// `postgres::tests::the_expected_migrations_are_the_migrations_that_exist` compares the two
/// under `cfg(test)`, where the migration crate *is* available — so neither a name nor a
/// checksum can drift from the crate that defines it without a red test. That test prints the
/// list to paste here when a migration is added.
pub const EXPECTED_MIGRATIONS: &[ExpectedMigration] = &[
    ExpectedMigration {
        name: "m20260902_000001_asset_index",
        checksum: "e593dd1fe8e19373d2ef82235413efcba58ffc0a4410200b868e88d7dbc3e9f2",
    },
    ExpectedMigration {
        name: "m20260902_000002_accounts",
        checksum: "0570068d319fc6e76ab91858eb5420cf9a79e57d4fcae1528d06c6bbb7395330",
    },
    ExpectedMigration {
        name: "m20260902_000003_cohorts",
        checksum: "7537434811f3cc1d7fe120808612f58dd9b2414b2ec8c9753df55790989eef97",
    },
    ExpectedMigration {
        name: "m20260902_000004_quota",
        checksum: "d813a6c6f8267dae80d28ad082eba3b2a9bb4edf691a89eb07ea77d35883f335",
    },
    ExpectedMigration {
        name: "m20260902_000005_album_membership",
        checksum: "274c5b01aff0c0f15a7e039788aca4ef9e563f547e8bd2d8f52f7ea28740bd8c",
    },
    ExpectedMigration {
        name: "m20260902_000006_federation",
        checksum: "243991f1a776bcff1a6525ed8e01f228b8eef4b179537a654c637db0782dde6c",
    },
    ExpectedMigration {
        name: "m20260902_000007_albums",
        checksum: "b70c13d6c2202dec7495cce071c304d78b1a4fd2673c6c75f7933586b1c6bbd2",
    },
    ExpectedMigration {
        name: "m20260902_000008_device_directories",
        checksum: "dd6256a4de3e5b4b662956fb376c28c117942201cfa7eecf11c0f8bfb6d0e124",
    },
    ExpectedMigration {
        name: "m20260902_000009_moderation",
        checksum: "6536a1cbe51fc767b5243fb396f72c096cf4c95884b09225292b620421340da1",
    },
    ExpectedMigration {
        name: "m20260902_000010_shares",
        checksum: "8446e6f8a253dc4374325c52e4d3f903907c25ad5fadac5e554a3fdd6bf024e3",
    },
    ExpectedMigration {
        name: "m20260902_000011_drops",
        checksum: "bae39984f5da2b0426b220145ed120b20864fdee0c0287f33bd8dd9408be4138",
    },
    ExpectedMigration {
        name: "m20260902_000012_escrow",
        checksum: "6a84a3ccc0f15cbdab7a86a5307f5d372e76c320cedd25da44e5d8e6967e3ffc",
    },
    ExpectedMigration {
        name: "m20260902_000013_collection_marks",
        checksum: "8cd759757f04ea3241fde1c30e70f75a30ba965e04f0e3e65922d72c4bba2a64",
    },
    ExpectedMigration {
        name: "m20260902_000014_receipts",
        checksum: "72fbd3c1019bb3cf5cb72dc499f25f8d1fabf9eab27956e7756e4a269233fcbb",
    },
    ExpectedMigration {
        name: "m20260902_000015_totp",
        checksum: "72af8506da7cee5dae68dce4e118b80dd9d5db767d298553661b725fe3cb3352",
    },
    ExpectedMigration {
        name: "m20260902_000016_federated_accounts",
        checksum: "a164872db69e744781ae9b61c6ada7fafa638182cc2980bdc9f1daf6f54831f7",
    },
    ExpectedMigration {
        name: "m20260902_000017_migration_checksums",
        checksum: "17b223eb1808b4225b0ba34ff4050479a9bb4831ae30e1720420cc2518561b4a",
    },
    ExpectedMigration {
        name: "m20260902_000018_sealed_identities",
        checksum: "d9187cb622fa496c5eb6adea98dd6313c8b4b45a2521e3edfba2c56bea8acbb9",
    },
    ExpectedMigration {
        name: "m20260902_000019_share_serves_address_index",
        checksum: "b811a0fe63b0b4cb56fde0fddfc02deeb83282fb48adc262d05fe2aea5fbdf2e",
    },
    ExpectedMigration {
        name: "m20260902_000020_quota_suspended",
        checksum: "ab053248a4e16b8c8077be11cea28861d726c1d4d6f07b7fa5566cdff6156020",
    },
    ExpectedMigration {
        name: "m20260902_000021_owner_sync_epochs",
        checksum: "09189a91cf219a53db34c8d0a87a9487adb5c5aa188ae31e2a9b1bd1753ed3a2",
    },
    ExpectedMigration {
        name: "m20260902_000022_owner_ledger_heads",
        checksum: "cd50fc0244c5839915f2e4f302b4e345799369dd56c4c6b5e5d32382d1b8a238",
    },
    ExpectedMigration {
        name: "m20260902_000023_album_key_escrows",
        checksum: "06357c61b5e6dafbd8a1c8ebd0b90884b1bd91a11ea62af0d13fd22900739b7b",
    },
    ExpectedMigration {
        name: "m20260902_000024_activity_log",
        checksum: "d2ff4f49eba9bf4575d0eb39dce7a1963bab5100211745b5e1327d07d207fca1",
    },
    ExpectedMigration {
        name: "m20260902_000025_federation_subscriptions",
        checksum: "1e54bb2dd7acc24fa3b07ab3f56180a4fd30e790113c170aa86343634a341d33",
    },
    ExpectedMigration {
        name: "m20260902_000026_activity_events_at_index",
        checksum: "9bae6d6933662825b0078f9c6a9b29a4f1db9214446d41c11958e2c27fd7a80a",
    },
    ExpectedMigration {
        name: "m20260902_000027_upload_reservations",
        checksum: "476e419f899a991cabe33db0f213c35208bbf2eb61d5113ce55c19670f939d1b",
    },
    ExpectedMigration {
        name: "m20260902_000028_federation_pulled_albums",
        checksum: "08d856e544a5eae810f9224f9ddbdc35e7efcfbedddf77d105a628eb70ed14bf",
    },
    ExpectedMigration {
        name: "m20260902_000029_federation_rejected_hashes",
        checksum: "ce98bf2d6e32b9bfcec8d6afba5afe50bc668c50bbd6cf675d2c1c00ed0962f4",
    },
    ExpectedMigration {
        name: "m20260902_000030_quota_pulled_holdings",
        checksum: "795624559ec2649b17981cc1614eee6d3fcc7b7332db39dbcbc84eacef6cad08",
    },
    ExpectedMigration {
        name: "m20260902_000031_volatile_state",
        checksum: "b7a2b7611b2c610672d2339e43e726f90961c5b69b09a9de5b1b597015196819",
    },
    ExpectedMigration {
        name: "m20260902_000032_quota_pulled_total_in_writers",
        checksum: "88b78427093b9a00b6c9bf87e04d0a3943709251f23635124599940a8f9f092d",
    },
    ExpectedMigration {
        name: "m20260902_000033_asset_named_blobs",
        checksum: "aa30ff840cfb67645eec618aaf27cef7e853596b003130d7fe51fd3537481d6b",
    },
    ExpectedMigration {
        name: "m20260902_000034_album_sequences",
        checksum: "bde8247c00c36d43c2d006698f0b6afe6a96f849d6b1342e5e08a813fa0073c1",
    },
    ExpectedMigration {
        name: "m20260902_000035_sign_in_state",
        checksum: "c72b50373859161b3cbb56979b49b350a8c10b3dd9715cb950f17c669eacc1d0",
    },
    ExpectedMigration {
        name: "m20260902_000036_quota_overrides",
        checksum: "2ed6c433e35a1de91b935fa5b04c56c145f2540fbc9843ce9b542db8ec1c0140",
    },
    ExpectedMigration {
        name: "m20260902_000037_recorded_instants",
        checksum: "7b4cc030f9d27d9ad74cb73358eb390eb5a37c7c27b8dfe8b157c8f477f5cf00",
    },
    ExpectedMigration {
        name: "m20260902_000038_receipt_chains",
        checksum: "1ac0daf758c225d59c461b3c5c58a6aed266afa5f0edaf40f67499607eb39982",
    },
    ExpectedMigration {
        name: "m20260902_000039_inbox_by_address",
        checksum: "ccf331701d16b15b4687f5c08bf14f4ba0b76e4195b46dfe536a2fed9020e142",
    },
    ExpectedMigration {
        name: "m20260902_000040_lost_blobs",
        checksum: "e435d72891e1389d9905e027f1082b77e77700bb65614bcbf53971a41000ebc2",
    },
    ExpectedMigration {
        name: "m20260902_000041_applied_manifest_age",
        checksum: "968078b96780d823eec2e8a1f6f527171734f06148becdbc0b1ca07dad82cc9a",
    },
    ExpectedMigration {
        name: "m20260902_000042_binary_addresses",
        checksum: "a15b3714dcbc65fa62b950e6b3d39fbd2ba072e3125a5fd6cf234597841110b0",
    },
    ExpectedMigration {
        name: "m20260902_000043_drop_link_key",
        checksum: "a0d5a54e74cd739d581cb8847ccd80d05ced85d4dafc765f3b315d688f61265a",
    },
    ExpectedMigration {
        name: "m20260902_000044_subscription_failing_since",
        checksum: "ced4897483ef02490d6366504483cac9c1713bbebf046c773b79eb90ddb812d3",
    },
    ExpectedMigration {
        name: "m20260902_000045_drop_bound_fields",
        checksum: "90bb67ee6f9cd61e2f8532f822b54563f406d4bafb56e46adbffcb37b5e8d490",
    },
    ExpectedMigration {
        name: "m20260902_000046_let_go_addresses",
        checksum: "c498ed09f2844a2ebbfac2da2d54472d43a4c56b467a6e720f1a9fb626491006",
    },
    ExpectedMigration {
        name: "m20260902_000047_identity_anchor",
        checksum: "da4c411fda4273a1d7f73237266be7081b5d8c3fca499251fb0278b667a68ea3",
    },
    ExpectedMigration {
        name: "m20260902_000048_used_account_ids",
        checksum: "eff758733ddd21e08d9116aaba9226b611bee8b10ecd0881a09a310d88009494",
    },
    ExpectedMigration {
        name: "m20260902_000049_signed_escrows",
        checksum: "b6b3c7df7080f5e92598c2a094ea7fb49a749c9fa2a00c04f4e4959e2fa5f804",
    },
    ExpectedMigration {
        name: "m20260902_000050_enrollment_channel",
        checksum: "12475948f7b71450ae661fcfe22df84cc780e29ffee8463755d6aca18871fd90",
    },
    ExpectedMigration {
        name: "m20260902_000051_account_revocation",
        checksum: "a7e965f3e8b052438070e9003006a8fc1846afd602fa11a747d020794836e80c",
    },
    ExpectedMigration {
        name: "m20260902_000052_released_account_ids",
        checksum: "e50f96d63442b0a500b4c39b84603617e731d777478f4b5f0ebffd131ebe3040",
    },
    ExpectedMigration {
        name: "m20260902_000053_upload_hand_offs",
        checksum: "41947a9f0da864cd7b45cbe3c4fba774cccfc4d7f23f9069da59ee3561f0d19b",
    },
    ExpectedMigration {
        name: "m20260902_000054_job_runs",
        checksum: "39e12ceafd28fb94411d26f36bed363d9ab7d8884defcff332faba400ba67c80",
    },
    ExpectedMigration {
        name: "m20260902_000055_owner_default_albums",
        checksum: "418c37346783fce995d42f21607a216cfa3ce83d2f55f55370fa8c81a811e046",
    },
    ExpectedMigration {
        name: "m20260902_000056_album_retention",
        checksum: "3c38a798658d3430a4234a00ffd0b00839a851e93432011484ab9128af158282",
    },
    ExpectedMigration {
        name: "m20260902_000057_asset_creator",
        checksum: "42476dea6c79d4ea4e7f30e3cfada988bb600d50e72480def7d961512e058ff4",
    },
    ExpectedMigration {
        name: "m20260902_000058_moderation_entries",
        checksum: "d8b1b34c6d58314dea1ec3467670bf4fc07f7b5ceb985aae5734817b00dd6be1",
    },
    ExpectedMigration {
        name: "m20260902_000059_user_blocks",
        checksum: "c7db4b14d03eaea2232bae57034160aec389fe490a85f20c16488f5904f38e40",
    },
    ExpectedMigration {
        name: "m20260902_000060_share_owner_index",
        checksum: "a77fdc3ae2fea97ad93747d69cda85ebc5137d43e4a871e45b9a238ec4118ca8",
    },
];

/// The command an operator runs to apply them.
const MIGRATION_COMMAND: &str = "capsule-server-migration up";

/// The migration crate's companion ledger of applied checksums.
///
/// The name is `server_migration::CHECKSUM_LEDGER`'s; a test holds the two equal.
const CHECKSUM_LEDGER: &str = "capsule_migration_checksums";

/// Why a Postgres-backed process could not start.
///
/// A **startup** failure in both variants. Neither ever carries the connection URL: a
/// `DATABASE_URL` holds a password, and a startup error is the most-copied line in any incident
/// channel.
#[derive(Debug, thiserror::Error)]
pub enum PostgresError {
    /// The pool could not be opened.
    #[error("the Postgres connection could not be opened: {detail}")]
    Connect {
        /// The driver's own description. Never the URL.
        detail: String,
    },
    /// The schema is not the one this binary was built against.
    #[error("the database schema is not current: {detail}; run `{MIGRATION_COMMAND}`")]
    Schema {
        /// Which ordinals are missing, or why the ledger could not be read.
        detail: String,
    },
    /// An applied migration is not the migration this binary was built against: it was edited
    /// after it ran, or its checksum was never recorded.
    ///
    /// Distinct from [`PostgresError::Schema`] because running the migration command does not
    /// fix it — nothing is pending — so the message must not send an operator there.
    #[error(
        "the database schema has drifted from this binary: {detail}; an applied migration must \
         never be edited — restore its original source and ship the change as a new migration"
    )]
    SchemaDrift {
        /// Which ordinals differ, with the checksum recorded and the one expected.
        detail: String,
    },
}

/// Open the pool `serve` and the operator workers share.
///
/// The numbers are a deployment default rather than a tuning surface, and each one is a
/// consequence of what this server does:
///
/// - `max_connections(32)` — the durable ports are on the request path but not the *byte* path;
///   a chunk append costs one asynchronously committed update of its session row
///   (`store::postgres`) and nothing else here. Thirty-two is comfortably
///   above the concurrency a finalization-bound workload reaches and well under a default
///   `max_connections = 100` shared with the migration binary and an operator's `psql`.
/// - `connect_timeout(5s)` / `acquire_timeout(10s)` — a request that waits longer than this has
///   already lost; failing it as `Unavailable` is what lets the route answer rather than hang.
/// - `idle_timeout(10m)` / `max_lifetime(30m)` — a connection that outlives a rolling restart of
///   the database is a connection that discovers it is dead inside somebody's transaction.
/// - `sqlx_logging(false)` — `tracing` owns the log line. sqlx's own would double every query
///   *and* print bound parameters, which here means an email address and an Argon2id PHC string.
///
/// # Errors
///
/// Returns [`PostgresError::Connect`] if the pool cannot be opened.
pub async fn connect(database_url: &str) -> Result<DatabaseConnection, PostgresError> {
    let mut options = ConnectOptions::new(database_url.to_owned());
    options
        .max_connections(32)
        .min_connections(2)
        .connect_timeout(Duration::from_secs(5))
        .acquire_timeout(Duration::from_secs(10))
        .idle_timeout(Duration::from_mins(10))
        .max_lifetime(Duration::from_mins(30))
        .sqlx_logging(false);

    let connection = Database::connect(options)
        .await
        .map_err(|error| PostgresError::Connect {
            detail: error.to_string(),
        })?;
    tracing::info!("opened the Postgres connection pool");
    Ok(connection)
}

/// Refuse to continue unless every migration in [`EXPECTED_MIGRATIONS`] has been applied, and
/// applied as the text this binary was built against.
///
/// Reads `seaql_migrations` — the ledger `server_migration::migrator` maintains — and the migration
/// crate's checksum ledger beside it, and compares both against the compiled-in list:
///
/// - A **missing** ordinal is fatal ([`PostgresError::Schema`]): the binary would query a table
///   or a column that does not exist, and the first symptom would be a 500 on whichever request
///   reached it first.
/// - An applied ordinal whose recorded checksum differs from the expected one, or that has no
///   recorded checksum at all, is fatal too ([`PostgresError::SchemaDrift`]). Comparing names
///   alone would pass a migration that was edited after it ran (#524): the database would hold
///   whatever the old text built, and the binary would assume what the new text builds.
///
/// An ordinal the database holds and this binary does not know about is **not** fatal, and
/// neither is its checksum checked, and that asymmetry is the rolling-deploy contract: during a
/// deploy the migration runs first and the old replicas keep serving, so a newer schema
/// underneath an older binary is the normal state for the length of the rollout. A migration
/// that removes something an older binary reads is a migration that has to be split in two,
/// which is a property of the migration rather than something this check can enforce.
///
/// # Errors
///
/// Returns [`PostgresError::Schema`] if a ledger cannot be read or an expected ordinal is
/// absent, and [`PostgresError::SchemaDrift`] if an applied ordinal's checksum is not the
/// expected one.
pub async fn assert_schema_current(connection: &DatabaseConnection) -> Result<(), PostgresError> {
    let found = verify_schema(connection).await?;
    tracing::info!(
        applied = found.applied,
        expected = EXPECTED_MIGRATIONS.len(),
        checksums = found.checksums,
        "the database schema is current"
    );
    Ok(())
}

/// What [`verify_schema`] read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaFound {
    /// How many migrations the database records as applied.
    pub applied: usize,
    /// How many of them it holds a checksum row for.
    pub checksums: usize,
}

/// [`assert_schema_current`] without its log line, for the readiness probe that asks repeatedly.
///
/// # Errors
///
/// As [`assert_schema_current`].
pub async fn verify_schema(connection: &DatabaseConnection) -> Result<SchemaFound, PostgresError> {
    let applied = read_ledger(
        connection,
        "SELECT version FROM seaql_migrations",
        "seaql_migrations",
    )
    .await?
    .into_iter()
    .map(|(version, _)| version)
    .collect::<Vec<_>>();
    // The applied set is checked first, so a database migrated before the checksum ledger
    // existed is told to run the migration that creates it rather than that it has drifted.
    check_applied(EXPECTED_MIGRATIONS, &applied)?;
    let recorded = read_ledger(
        connection,
        &format!("SELECT version, checksum FROM {CHECKSUM_LEDGER}"),
        CHECKSUM_LEDGER,
    )
    .await?;
    check_checksums(EXPECTED_MIGRATIONS, &recorded)?;

    Ok(SchemaFound {
        applied: applied.len(),
        checksums: recorded.len(),
    })
}

/// Read `(version, checksum)` rows from one ledger; `checksum` is `None` where the query does
/// not select one.
async fn read_ledger(
    connection: &DatabaseConnection,
    query: &str,
    table: &str,
) -> Result<Vec<(String, Option<String>)>, PostgresError> {
    use sea_orm::ConnectionTrait as _;

    let rows = connection
        .query_all_raw(Statement::from_string(
            DbBackend::Postgres,
            query.to_owned(),
        ))
        .await
        .map_err(|error| PostgresError::Schema {
            detail: format!("`{table}` could not be read ({error})"),
        })?;
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let version: String =
            row.try_get("", "version")
                .map_err(|error| PostgresError::Schema {
                    detail: format!("`{table}.version` could not be read ({error})"),
                })?;
        let checksum: Option<String> = row.try_get("", "checksum").ok();
        entries.push((version, checksum));
    }
    tracing::debug!(table, rows = entries.len(), "read a migration ledger");
    Ok(entries)
}

/// Every expected ordinal is in the applied set.
fn check_applied(expected: &[ExpectedMigration], applied: &[String]) -> Result<(), PostgresError> {
    let missing: Vec<&str> = expected
        .iter()
        .map(|migration| migration.name)
        .filter(|name| !applied.iter().any(|held| held == name))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(PostgresError::Schema {
            detail: format!("{} has not been applied", missing.join(", ")),
        })
    }
}

/// Every expected ordinal has a recorded checksum, and it is the expected one.
///
/// A recorded row for an ordinal this binary does not know is ignored, for the reason
/// [`assert_schema_current`] gives.
fn check_checksums(
    expected: &[ExpectedMigration],
    recorded: &[(String, Option<String>)],
) -> Result<(), PostgresError> {
    let drifted: Vec<String> = expected
        .iter()
        .filter_map(|migration| {
            let held = recorded
                .iter()
                .find(|(version, _)| version == migration.name)
                .and_then(|(_, checksum)| checksum.as_deref());
            match held {
                Some(held) if held == migration.checksum => None,
                Some(held) => Some(format!(
                    "{} was applied with checksum {held}, this binary expects {}",
                    migration.name, migration.checksum
                )),
                None => Some(format!(
                    "{} has no recorded checksum in `{CHECKSUM_LEDGER}`",
                    migration.name
                )),
            }
        })
        .collect();
    if drifted.is_empty() {
        Ok(())
    } else {
        for line in &drifted {
            tracing::error!(drift = %line, "an applied migration is not the one this binary expects");
        }
        Err(PostgresError::SchemaDrift {
            detail: drifted.join("; "),
        })
    }
}

#[cfg(test)]
mod tests;

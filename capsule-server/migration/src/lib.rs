//! The server's PostgreSQL schema, one migration per ordinal.
//!
//! # What the ordinals cover
//!
//! One ordinal per durable port, landed with the adapter that reads it, so a migration never
//! describes a table nothing reads:
//!
//! - `000001`–`000004` (#402): the asset index, the account cluster, the device-cohort map and
//!   the quota ledger;
//! - `000005`: album membership (`S-C51`, #405);
//! - `000006`: federation's capabilities, revocation list and peers (`S-E2`, #406);
//! - `000007`–`000015` (#446): albums, device directories, moderation, share links, drops,
//!   escrow, the collector's marks, custody receipts and TOTP enrolments;
//! - `000016` (#460): federated accounts on the account table — a nullable credential and
//!   address, and the `(issuer, subject)` link;
//! - `000017` (#524): the checksum ledger's backfill (below);
//! - `000018` (#544): the sealed user identity key beside the escrow;
//! - `000019` (#659): an index on `share_serves (address)`, for the collector's live-link check;
//! - `000020` (#705): `quota_usage.suspended_since`, the quota ledger's suspended state;
//! - `000021` (#697): `owner_sync_epochs`, the per-owner sync epoch a rebuild bumps;
//! - `000022` (#757): `owner_ledger_heads`, the per-owner ledger head rebuild and the scrub
//!   verify an owner ledger against;
//! - `000023` (#741): `album_key_escrows`, each album's keys sealed under the master key beside
//!   the escrow.
//! - `000024` (#1003): `activity_events`, the account activity log.
//! - `000025` (#1035): `federation_subscriptions`, the albums this server pulls from peers for
//!   its own members.
//! - `000026` (#1112): an index on `activity_events (at)`, for the operator's sweep of expired
//!   activity events.
//! - `000027` (#1059): `quota_attributions.reserved_until`, the reservation state an upload
//!   session's charge carries until a finalization settles it or the reservation sweep
//!   releases it.
//! - `000028` (#1124): `federation_pulled_albums` and its children, the federation pull's
//!   accepted entries, asset heads and held metadata blobs, per job.
//! - `000029` (#1157): `federation_rejected_hashes`, the bounded soft-fail table, and an index
//!   on `federation_accepted_entries (peer_id, album_id, asset_id, position)` for the breadcrumb
//!   index's latest-entry-per-asset read.
//! - `000030` (#1171): `quota_pulled_holdings` and `quota_usage.pulled`, the quota ledger's
//!   per-account pulled total, kept by triggers on the subscriptions, the pulled metadata blobs
//!   and the attributions, and backfilled from them.
//! - `000031` (ADR-0015): the state Valkey held — `auth_sessions`, `upload_sessions`, the
//!   ceremony tables, `rate_counters` and the federation pull schedule — each row carrying its
//!   own `expires_at`.
//! - `000032`: `000030`'s maintenance triggers and functions are dropped; the writers keep the
//!   pulled total themselves (`capsule_server::quota::pulled_total`). The re-key guards stay.
//! - `000033`: `assets.named_original` and `assets.named_metadata`, the blobs the accepted
//!   manifest names.
//! - `000034` (#1498): `album_sequences`, `assets.album_seq` and `assets.album_first_seq`, the
//!   position an album page carries.
//! - `000035` (#1540): `auth_sessions.lineage`, the sign-in a session descends from, and
//!   `oidc_authorizations.reauthenticates`, the lineage a provider ceremony proves again.
//! - `000036` (#1466): `quota_usage.soft_limit`, `hard_limit` and `grace_micros`, the limits an
//!   operator set for one account.
//! - `000037` (#1480): `owner_ledger_heads.recorded_at` and `clock_acknowledgements`, what the
//!   server's clock is judged against at boot.
//! - `000038` (#1242, #1602): `custody_receipts` gains its owner, version, hash and ledger position,
//!   and may drop its bytes; `custody_receipt_heads`, the row each owner's chain is locked on.
//! - `000039` (#1366): an index on `drop_inbox.address`, for the collector's reference check.
//! - `000040` (#1370, #1407): `lost_blobs`, the blobs the server lost and when each was repaired,
//!   and `scrub_position`, where the deep scrub stopped.
//! - `000041` (#1598): `applied_manifests.answered_until`, after which the expiry sweep deletes the
//!   row and a replay is answered from the asset's chain.
//! - `000042` (#1600): every content address and hash column becomes 32 raw bytes of checked length.
//! - `000043` (#1639): `drop_links` loses `drop_pubkey`, which only the link's fragment carries.
//! - `000044` (#1611): `federation_subscriptions` gains `failing_since`, when an album's pulls
//!   began to fail.
//! - `000045` (#1511, #1473, #1637): a drop keeps every field its key wrap binds and loses its
//!   readable file name, and `drop_links` gains the sealed private half of the Drop Key.
//! - `000046` (#1372): `asset_let_go`, every address an asset referenced and dropped. It carries over
//!   the two blobs a purged row names. Its source says that nothing else was recorded of earlier
//!   drops, and that is wrong: the owner ledgers name them, and `capsule-server rebuild --apply`
//!   records them from there. The file keeps the sentence, because its checksum covers it.
//! - `000047` (#1441): `accounts.identity_key`, the key an account registered with.
//! - `000048` (#1720): `used_account_ids`, the ids an account left or was deleted under.
//! - `000049` (#1361, #1444): `escrows` holds the wrapped master key and the sealed identity as one
//!   signed, numbered record, with the change that waits to replace it.
//! - `000050` (#1582): `enrollment_codes` names the relay channel each code will open.
//! - `000051` (#1584): `device_directories` holds the certificate that ended an account.
//! - `000052` (#1720): `used_account_ids.kept_for`, the key that may have a deleted account's id
//!   again.
//! - `000053` (#1481): `upload_hand_offs`, which device uploads another's bundle and until when.
//! - `000054` (#1384): `job_runs`, when each scheduled job last succeeded.
//! - `000055` (#1620): `owner_default_albums`, the album each owner pointed their imports at.
//! - `000056` (#1697): `albums.retention_secs`, how long an album keeps a deleted photo by default.
//! - `000057` (#1578): `assets.created_by`, the account that made each asset.
//! - `000058` (#1456): the signed entry of each moderation action, and its number.
//! - `000059` (#1457): the accounts a user blocks.
//!
//! # Every instant is a `BIGINT` of microseconds since the Unix epoch
//!
//! Not `TIMESTAMPTZ`. Binding one needs one of sea-orm's datetime features, each of which brings
//! a second datetime crate beside `jiff`; one of those crates is unmaintained in every version
//! (RUSTSEC-2026-0543), which `deny.toml` refuses. `capsule_server::postgres::time` converts at
//! the adapter boundary. What that costs is SQL date arithmetic; every expiry and retention
//! comparison in these tables is an ordering on one column, and integers order identically.

//!
//! # Every applied migration records a checksum of its source (#524)
//!
//! `seaql_migrations` holds a name and a timestamp, so a migration that was renamed or edited
//! after it was applied is indistinguishable from the one that ran. [`CHECKSUM_LEDGER`] is the
//! companion ledger that closes that: one row per applied migration, holding the SHA-256 of the
//! migration's source file ([`checksum`]). Every migration [`Migrator`] lists is wrapped so that
//! applying it writes its row and rolling it back deletes it, inside the transaction the
//! [`migrator`] opens around that migration — the two ledgers cannot disagree about which
//! migrations are applied.
//!
//! `capsule_server::postgres::assert_schema_current` reads the ledger and refuses to boot when a
//! recorded checksum differs from the one the server was built against. The consequence is a
//! rule: **an applied migration is never edited, not even its comments**. A change to the
//! schema is a new ordinal.
//!
//! `000017` is the ledger's backfill for a database migrated before the ledger existed: it
//! records the checksums of the migrations already applied, as this build knows them.
//!
//! `000017` is the one applied migration edited since it ran, before the format freeze: sea-orm
//! 2 renamed `ConnectionTrait::execute` for a raw `Statement` to `execute_raw` (#669), so its
//! source no longer compiled unchanged. A database that applied it earlier is refused at boot
//! for that checksum, which is a refusal and not a loss; its ledger row is corrected with
//! `UPDATE capsule_migration_checksums SET checksum = '<the checksum EXPECTED_MIGRATIONS
//! lists>' WHERE version = 'm20260902_000017_migration_checksums'`.

//!
//! # The runner is this crate's own
//!
//! [`migrator`] applies and rolls back migrations; it replaced `sea-orm-migration` (its docs say
//! why) and keeps that crate's ledger. The migration files still open with
//! `use sea_orm_migration::prelude::*`, because editing an applied migration changes its
//! checksum: the crate names itself `sea_orm_migration` below, so that path is [`prelude`], and
//! the `DeriveMigrationName` derive finds [`MigrationName`] and [`util`] where it expects them.

extern crate self as sea_orm_migration;

pub mod cli;
pub mod migrator;

pub use migrator::MigrationStatus;
pub use prelude::*;
pub use sea_orm;
use sea_orm::Statement;
use sha2::{Digest as _, Sha256};

/// What every migration file glob-imports, under the paths `sea-orm-migration`'s prelude used.
pub mod prelude {
    pub use async_trait;
    pub use sea_orm::sea_query::{self, *};
    pub use sea_orm::{self, ConnectionTrait, DbErr, DeriveIden, DeriveMigrationName};

    pub use crate::migrator::{MigrationName, MigrationTrait, MigratorTrait, SchemaManager};
}

/// The path `DeriveMigrationName` expands to.
pub mod util {
    /// A migration's name: the stem of the file `file!()` names.
    ///
    /// # Panics
    ///
    /// A path with no UTF-8 file stem, which `file!()` of a `.rs` source never is.
    #[must_use]
    pub fn get_file_stem(path: &str) -> &str {
        std::path::Path::new(path)
            .file_stem()
            .and_then(std::ffi::OsStr::to_str)
            .expect("a migration's source file has a UTF-8 stem")
    }
}

/// The companion ledger: `version` (the migration's name) and `checksum` (its [`checksum`]).
pub const CHECKSUM_LEDGER: &str = "capsule_migration_checksums";

/// Declare every migration once: its module, and its source for the checksum.
///
/// One list rather than a `mod` list and a `vec!` beside it, so a migration cannot be added to
/// the migrator without its source being the one hashed — the file is named by the module.
macro_rules! migrations {
    ($($module:ident),+ $(,)?) => {
        $(mod $module;)+

        /// Every migration with the text of the file that defines it, oldest first.
        fn sources() -> Vec<(Box<dyn MigrationTrait>, &'static str)> {
            vec![$((
                Box::new($module::Migration) as Box<dyn MigrationTrait>,
                include_str!(concat!(stringify!($module), ".rs")),
            )),+]
        }
    };
}

migrations![
    m20260902_000001_asset_index,
    m20260902_000002_accounts,
    m20260902_000003_cohorts,
    m20260902_000004_quota,
    m20260902_000005_album_membership,
    m20260902_000006_federation,
    m20260902_000007_albums,
    m20260902_000008_device_directories,
    m20260902_000009_moderation,
    m20260902_000010_shares,
    m20260902_000011_drops,
    m20260902_000012_escrow,
    m20260902_000013_collection_marks,
    m20260902_000014_receipts,
    m20260902_000015_totp,
    m20260902_000016_federated_accounts,
    m20260902_000017_migration_checksums,
    m20260902_000018_sealed_identities,
    m20260902_000019_share_serves_address_index,
    m20260902_000020_quota_suspended,
    m20260902_000021_owner_sync_epochs,
    m20260902_000022_owner_ledger_heads,
    m20260902_000023_album_key_escrows,
    m20260902_000024_activity_log,
    m20260902_000025_federation_subscriptions,
    m20260902_000026_activity_events_at_index,
    m20260902_000027_upload_reservations,
    m20260902_000028_federation_pulled_albums,
    m20260902_000029_federation_rejected_hashes,
    m20260902_000030_quota_pulled_holdings,
    m20260902_000031_volatile_state,
    m20260902_000032_quota_pulled_total_in_writers,
    m20260902_000033_asset_named_blobs,
    m20260902_000034_album_sequences,
    m20260902_000035_sign_in_state,
    m20260902_000036_quota_overrides,
    m20260902_000037_recorded_instants,
    m20260902_000038_receipt_chains,
    m20260902_000039_inbox_by_address,
    m20260902_000040_lost_blobs,
    m20260902_000041_applied_manifest_age,
    m20260902_000042_binary_addresses,
    m20260902_000043_drop_link_key,
    m20260902_000044_subscription_failing_since,
    m20260902_000045_drop_bound_fields,
    m20260902_000046_let_go_addresses,
    m20260902_000047_identity_anchor,
    m20260902_000048_used_account_ids,
    m20260902_000049_signed_escrows,
    m20260902_000050_enrollment_channel,
    m20260902_000051_account_revocation,
    m20260902_000052_released_account_ids,
    m20260902_000053_upload_hand_offs,
    m20260902_000054_job_runs,
    m20260902_000055_owner_default_albums,
    m20260902_000056_album_retention,
    m20260902_000057_asset_creator,
    m20260902_000058_moderation_entries,
    m20260902_000059_user_blocks,
];

/// The content checksum of one migration's source: lowercase hex SHA-256.
///
/// Line endings are normalised to `\n` first, so a checkout that converts them (a Windows
/// `core.autocrlf`) builds the same checksum as the one that applied the migration.
#[must_use]
pub fn checksum(source: &str) -> String {
    let normalised = source.replace("\r\n", "\n");
    hex::encode(Sha256::digest(normalised.as_bytes()))
}

/// Every migration's name and [`checksum`], oldest first.
///
/// What `capsule-server`'s compiled-in `EXPECTED_MIGRATIONS` is a copy of; its test compares the
/// two.
#[must_use]
pub fn checksums() -> Vec<(String, String)> {
    sources()
        .into_iter()
        .map(|(migration, source)| (migration.name().to_owned(), checksum(source)))
        .collect()
}

/// Create [`CHECKSUM_LEDGER`] if it is not there yet.
///
/// Idempotent, and called before every ledger write rather than by one migration, because the
/// first migrations on a fresh database run before `000017` does.
async fn ensure_ledger(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .get_connection()
        .execute_unprepared(&format!(
            "CREATE TABLE IF NOT EXISTS {CHECKSUM_LEDGER} \
               (version TEXT PRIMARY KEY, checksum TEXT NOT NULL)"
        ))
        .await?;
    Ok(())
}

/// Record `checksum` as the applied checksum of `version`, replacing any earlier row.
async fn record(manager: &SchemaManager<'_>, version: &str, checksum: &str) -> Result<(), DbErr> {
    ensure_ledger(manager).await?;
    let connection = manager.get_connection();
    connection
        .execute_raw(Statement::from_sql_and_values(
            connection.get_database_backend(),
            format!(
                "INSERT INTO {CHECKSUM_LEDGER} (version, checksum) VALUES ($1, $2) \
                 ON CONFLICT (version) DO UPDATE SET checksum = EXCLUDED.checksum"
            ),
            [version.into(), checksum.into()],
        ))
        .await?;
    Ok(())
}

/// A migration that keeps [`CHECKSUM_LEDGER`] in step with `seaql_migrations`.
struct Checksummed {
    inner: Box<dyn MigrationTrait>,
    checksum: String,
}

impl MigrationName for Checksummed {
    fn name(&self) -> &str {
        self.inner.name()
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Checksummed {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        self.inner.up(manager).await?;
        record(manager, self.inner.name(), &self.checksum).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        self.inner.down(manager).await?;
        ensure_ledger(manager).await?;
        let connection = manager.get_connection();
        connection
            .execute_raw(Statement::from_sql_and_values(
                connection.get_database_backend(),
                format!("DELETE FROM {CHECKSUM_LEDGER} WHERE version = $1"),
                [self.inner.name().into()],
            ))
            .await?;
        Ok(())
    }
}

/// The server's migrator.
pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        sources()
            .into_iter()
            .map(|(inner, source)| {
                Box::new(Checksummed {
                    inner,
                    checksum: checksum(source),
                }) as Box<dyn MigrationTrait>
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;

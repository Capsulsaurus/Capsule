//! [`ExpirySweeper`] — deletes the rows the state tables' own reads already treat as absent.
//!
//! # Why deleting is housekeeping, not correctness
//!
//! Every state adapter on Postgres ([`super::postgres`], [`crate::counter::postgres`],
//! [`crate::federation::pull::postgres`]) decides liveness on read against its clock, so a
//! row past its `expires_at` is already invisible the moment it expires. This sweeper only
//! reclaims the space: a missed pass leaves dead rows nobody can observe, never a live one
//! that should have died. That is also why it may run on every replica at once — two sweepers
//! deleting the same expired rows race to the same end state.
//!
//! # Bounded batches
//!
//! Each table is swept in batches of at most `batch` rows, each its own statement, so no
//! statement holds row locks on more than one batch and a backlog after downtime drains without
//! one long transaction blocking the request path.
//!
//! # The one sweep that does delete something live
//!
//! An account that registered with an identity key and published no directory within
//! [`UNPUBLISHED_ACCOUNT_TTL`] is deleted, which frees its address (SSoT: [Authentication — The
//! Identity Anchor], I6). It can hold no asset, since a write needs a published device. Each
//! account goes in its own transaction under the lock a publish takes, so a publish that is
//! first keeps the account and one that is second finds none.
//!
//! [Authentication — The Identity Anchor]: https://docs/design/authentication/#the-identity-anchor

use std::collections::BTreeMap;
use std::sync::Arc;

use jiff::SignedDuration;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement, TransactionTrait, Value};

use super::{Clock, StoreError};
use crate::postgres::error::Port;
use crate::postgres::time::to_micros;

const PORT: Port = Port {
    store: "expiry sweep",
    record: "expired row",
};

/// Every table the sweeper reclaims, with the column that holds its rows' expiry.
///
/// One list, so a new state table that is not added here shows up as a test failure
/// (`every_state_table_is_swept`) rather than as a table that grows forever.
pub const SWEPT_TABLES: [(&str, &str); 12] = [
    ("auth_sessions", "expires_at"),
    ("revoke_all_challenges", "expires_at"),
    ("enrollment_codes", "expires_at"),
    // The relay mailbox goes with its channel, by the foreign key's cascade.
    ("enrollment_channels", "expires_at"),
    ("oidc_authorizations", "expires_at"),
    ("oidc_device_authorizations", "expires_at"),
    ("upload_sessions", "expires_at"),
    ("rate_counters", "expires_at"),
    ("federation_pull_schedules", "expires_at"),
    ("federation_pull_circuits", "open_until"),
    // An older replay is answered from the asset's chain (#1598).
    ("applied_manifests", "answered_until"),
    ("upload_hand_offs", "expires_at"),
];

/// How long an account may stay without a published directory.
pub const UNPUBLISHED_ACCOUNT_TTL: SignedDuration = SignedDuration::from_hours(7 * 24);

/// An account row `a` that registered with a key and never published. One that took its library's
/// id counts from then: until it has, its client cannot publish.
///
/// Not one a provider created or an operator linked, which its first publish anchors whenever it
/// comes, and not one from before registration carried a key. An account that holds an asset, a
/// share or a drop link is left, whatever the rest says: this deletes accounts, never content.
const UNPUBLISHED: &str = "a.identity_key IS NOT NULL AND a.oidc_issuer IS NULL \
    AND a.created_at <= $1 \
    AND NOT EXISTS (SELECT 1 FROM used_account_ids u \
      WHERE u.replaced_by = a.user_id AND u.used_until > $1) \
    AND NOT EXISTS (SELECT 1 FROM device_directories d WHERE d.user_id = a.user_id) \
    AND NOT EXISTS (SELECT 1 FROM assets s WHERE s.owner_id = a.user_id) \
    AND NOT EXISTS (SELECT 1 FROM shares s WHERE s.owner_id = a.user_id) \
    AND NOT EXISTS (SELECT 1 FROM drop_links l WHERE l.owner_id = a.user_id)";

/// What goes with a swept account: everything a client can store before it publishes.
///
/// `albums` is among them because a client derives its default album's id from its master key,
/// and would find it taken by nobody when it registered again. The two standings and the accounts it
/// blocks are because the id may come back with another account, which brings its own. Who blocks it
/// stays: that is theirs.
const ACCOUNT_ROWS: [(&str, &str); 14] = [
    ("auth_sessions", "user_id"),
    ("revoke_all_challenges", "user_id"),
    ("enrollment_codes", "user_id"),
    ("totp_enrollments", "user_id"),
    ("device_cohorts", "user_id"),
    ("activity_events", "user_id"),
    ("escrows", "user_id"),
    ("album_key_escrows", "user_id"),
    ("album_members", "user_id"),
    // Before the albums, one of which it names.
    ("owner_default_albums", "owner_id"),
    ("albums", "owner_id"),
    ("quota_usage", "user_id"),
    ("moderation_standing", "user_id"),
    ("user_blocks", "blocker"),
];

/// The default batch: large enough to drain a day's backlog in a few hundred statements, small
/// enough that one statement's locks are never noticeable.
pub const DEFAULT_SWEEP_BATCH: u64 = 1_000;

/// How often `serve` runs a sweep.
pub const SWEEP_TICK: std::time::Duration = std::time::Duration::from_mins(5);

/// What one sweep removed, per table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Rows deleted from each table, keyed by table name; tables with none are absent.
    pub removed: BTreeMap<&'static str, u64>,
}

impl SweepReport {
    /// Rows deleted across every table.
    pub fn total(&self) -> u64 {
        self.removed.values().sum()
    }
}

/// Deletes expired rows from every state table.
#[derive(Debug, Clone)]
pub struct ExpirySweeper {
    connection: DatabaseConnection,
    clock: Arc<dyn Clock>,
    batch: u64,
}

impl ExpirySweeper {
    /// A sweeper over `connection` that reads expiry against `clock`, in batches of
    /// [`DEFAULT_SWEEP_BATCH`].
    pub fn new(connection: DatabaseConnection, clock: Arc<dyn Clock>) -> Self {
        Self {
            connection,
            clock,
            batch: DEFAULT_SWEEP_BATCH,
        }
    }

    /// The same sweeper deleting at most `batch` rows per statement.
    #[must_use]
    pub fn with_batch(mut self, batch: u64) -> Self {
        self.batch = batch.max(1);
        self
    }

    /// Delete every row expired as of the clock's `now`, table by table.
    ///
    /// # Errors
    ///
    /// The first statement that fails; the tables already swept stay swept.
    pub async fn sweep(&self) -> Result<SweepReport, StoreError> {
        let now = to_micros(self.clock.now());
        let batch = i64::try_from(self.batch).unwrap_or(i64::MAX);
        let mut report = SweepReport::default();
        for (table, column) in SWEPT_TABLES {
            let mut removed = 0u64;
            loop {
                let result = self
                    .connection
                    .execute_raw(Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        format!(
                            "DELETE FROM {table} WHERE ctid IN \
                               (SELECT ctid FROM {table} WHERE {column} <= $1 LIMIT $2)"
                        ),
                        [Value::from(now), Value::from(batch)],
                    ))
                    .await
                    .map_err(PORT.failing("deleting expired rows"))?;
                let deleted = result.rows_affected();
                removed += deleted;
                tracing::trace!(table, deleted, "swept a batch of expired rows");
                if deleted < self.batch {
                    break;
                }
            }
            if removed > 0 {
                tracing::debug!(table, removed, "swept expired rows");
                report.removed.insert(table, removed);
            }
        }
        let accounts = self.sweep_unpublished_accounts().await?;
        if accounts > 0 {
            report.removed.insert("accounts", accounts);
        }
        tracing::info!(removed = report.total(), "expired state swept");
        Ok(report)
    }

    /// Delete the accounts that registered longer than [`UNPUBLISHED_ACCOUNT_TTL`] ago and never
    /// published a directory. At most one batch a sweep.
    async fn sweep_unpublished_accounts(&self) -> Result<u64, StoreError> {
        let before = to_micros(super::deadline(self.clock.now(), -UNPUBLISHED_ACCOUNT_TTL));
        let due = self
            .connection
            .query_all_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                format!("SELECT a.user_id FROM accounts a WHERE {UNPUBLISHED} LIMIT $2"),
                [
                    Value::from(before),
                    Value::from(i64::try_from(self.batch).unwrap_or(i64::MAX)),
                ],
            ))
            .await
            .map_err(PORT.failing("listing accounts that never published"))?;
        let mut removed = 0;
        for row in due {
            let user: String = row
                .try_get("", "user_id")
                .map_err(PORT.failing("reading an account that never published"))?;
            removed += u64::from(self.delete_unpublished(&user, before).await?);
        }
        Ok(removed)
    }

    /// Delete `user` with its rows, unless it has published meanwhile.
    async fn delete_unpublished(&self, user: &str, before: i64) -> Result<bool, StoreError> {
        let failed = PORT.failing("deleting an account that never published");
        let transaction = self.connection.begin().await.map_err(&failed)?;
        // The lock `DeviceDirectoryStore::publish` takes.
        transaction
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT pg_advisory_xact_lock(hashtext('device_directories:' || $1))",
                [Value::from(user.to_owned())],
            ))
            .await
            .map_err(&failed)?;
        let Some(deleted) = transaction
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                format!(
                    "DELETE FROM accounts a WHERE {UNPUBLISHED} AND a.user_id = $2 \
                     RETURNING a.identity_key"
                ),
                [Value::from(before), Value::from(user.to_owned())],
            ))
            .await
            .map_err(&failed)?
        else {
            tracing::debug!(user, "an account published before it was swept");
            return Ok(false);
        };
        let key: Vec<u8> = deleted.try_get("", "identity_key").map_err(&failed)?;
        for (table, column) in ACCOUNT_ROWS {
            transaction
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    format!("DELETE FROM {table} WHERE {column} = $1"),
                    [Value::from(user.to_owned())],
                ))
                .await
                .map_err(&failed)?;
        }
        // The id a library was created with, or took, is kept for the key that library signs
        // under, and for nobody else (`auth::account_id`). What it was before is no account's now.
        for (sql, values) in [
            (
                "UPDATE used_account_ids SET replaced_by = NULL WHERE replaced_by = $1",
                vec![Value::from(user.to_owned())],
            ),
            (
                "INSERT INTO used_account_ids (user_id, used_until, kept_for) \
                 VALUES ($1, $2, $3)",
                vec![
                    Value::from(user.to_owned()),
                    Value::from(to_micros(self.clock.now())),
                    Value::from(key),
                ],
            ),
        ] {
            transaction
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    sql,
                    values,
                ))
                .await
                .map_err(&failed)?;
        }
        transaction.commit().await.map_err(&failed)?;
        tracing::info!(user, "deleted an account that never published a directory");
        Ok(true)
    }
}

#[cfg(test)]
mod tests;

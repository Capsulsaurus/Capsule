//! [`PostgresAccountIds`] — an account's change of id, as one transaction.

use std::sync::Arc;

use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, Statement,
    TransactionTrait, Value,
};

use super::{AccountIds, AdoptOutcome, Adoption};
use crate::auth::account_key::{AccountKey, is_sealed};
use crate::postgres::error::Port;
use crate::postgres::time::to_micros;
use crate::store::{StoreError, StoreFuture};

const PORT: Port = Port {
    store: "account_id",
    record: "Adoption",
};

/// Whether the account `$1` holds anything, or was moved before.
const HOLDS_SOMETHING: &str = "SELECT \
    EXISTS (SELECT 1 FROM used_account_ids WHERE replaced_by = $1) \
    OR EXISTS (SELECT 1 FROM device_directories WHERE user_id = $1) \
    OR EXISTS (SELECT 1 FROM assets WHERE owner_id = $1) \
    OR EXISTS (SELECT 1 FROM shares WHERE owner_id = $1) \
    OR EXISTS (SELECT 1 FROM drop_links WHERE owner_id = $1) \
    OR EXISTS (SELECT 1 FROM escrows WHERE user_id = $1) \
    OR EXISTS (SELECT 1 FROM album_key_escrows WHERE user_id = $1) \
    OR EXISTS (SELECT 1 FROM albums WHERE owner_id = $1) \
    OR EXISTS (SELECT 1 FROM album_members WHERE user_id = $1) \
    OR EXISTS (SELECT 1 FROM quota_attributions WHERE user_id = $1) AS answer";

/// Whether the id `$1` is or was somebody's: a live account, one that is gone, or one that left
/// something behind. An id kept for the key `$2` is free to it: the account that had it published
/// nothing, so a ledger it left holds at most a directory no store took.
const USED: &str = "SELECT \
    EXISTS (SELECT 1 FROM accounts WHERE user_id = $1) \
    OR EXISTS (SELECT 1 FROM device_directories WHERE user_id = $1) \
    OR EXISTS (SELECT 1 FROM assets WHERE owner_id = $1) \
    OR EXISTS (SELECT 1 FROM albums WHERE owner_id = $1) \
    OR EXISTS (SELECT 1 FROM album_members WHERE user_id = $1) \
    OR (NOT EXISTS (SELECT 1 FROM used_account_ids WHERE user_id = $1 AND kept_for = $2) \
      AND (EXISTS (SELECT 1 FROM used_account_ids WHERE user_id = $1) \
        OR EXISTS (SELECT 1 FROM owner_ledger_heads WHERE owner_id = $1))) AS answer";

/// What an account that holds nothing still keeps, and takes with it: its history, its known
/// devices, what an operator decided about it, and who blocks whom.
///
/// A signed moderation entry names the old id, so it is no evidence in the new account's record:
/// the event follows without it, and the record numbers its entries from 1 again.
const FOLLOWS: [&str; 7] = [
    "UPDATE device_cohorts SET user_id = $2 WHERE user_id = $1",
    "UPDATE activity_events SET user_id = $2 WHERE user_id = $1",
    "UPDATE quota_usage SET user_id = $2 WHERE user_id = $1",
    "UPDATE moderation_standing SET user_id = $2 WHERE user_id = $1",
    "UPDATE moderation_events SET user_id = $2, account_seq = NULL, entry = NULL \
      WHERE user_id = $1",
    "UPDATE user_blocks SET blocker = $2 WHERE blocker = $1",
    "UPDATE user_blocks b SET blocked = $2 WHERE blocked = $1 AND NOT EXISTS \
      (SELECT 1 FROM user_blocks o WHERE o.blocker = b.blocker AND o.blocked = $2)",
];

/// What was opened under the old id and ends with it.
const ENDS: [&str; 3] = [
    "DELETE FROM auth_sessions WHERE user_id = $1",
    "DELETE FROM revoke_all_challenges WHERE user_id = $1",
    "DELETE FROM enrollment_codes WHERE user_id = $1",
];

/// Account ids in Postgres.
#[derive(Debug, Clone)]
pub struct PostgresAccountIds {
    connection: DatabaseConnection,
    key: Arc<AccountKey>,
}

impl PostgresAccountIds {
    /// An adapter over `connection`. `key` seals second-factor secrets, which are bound to the
    /// account's id.
    pub fn new(connection: DatabaseConnection, key: Arc<AccountKey>) -> Self {
        Self { connection, key }
    }

    async fn move_totp(
        &self,
        transaction: &DatabaseTransaction,
        from: &str,
        to: &str,
    ) -> Result<(), StoreError> {
        let failed = PORT.failing("moving a second factor");
        let Some(row) = transaction
            .query_one_raw(statement(
                "SELECT secret FROM totp_enrollments WHERE user_id = $1 FOR UPDATE",
                [from.into()],
            ))
            .await
            .map_err(&failed)?
        else {
            return Ok(());
        };
        let stored: String = row.try_get("", "secret").map_err(&failed)?;
        let unsealable =
            |error| PORT.undecodable(format!("a second factor cannot be moved: {error}"));
        let secret = if is_sealed(&stored) {
            self.key.open_totp(from, &stored).map_err(unsealable)?
        } else {
            stored
        };
        let sealed = self.key.seal_totp(to, &secret).map_err(unsealable)?;
        transaction
            .execute_raw(statement(
                "UPDATE totp_enrollments SET user_id = $2, secret = $3 WHERE user_id = $1",
                [from.into(), to.into(), sealed.into()],
            ))
            .await
            .map_err(&failed)?;
        Ok(())
    }

    async fn adopt_inner(&self, adoption: &Adoption) -> Result<AdoptOutcome, StoreError> {
        let failed = PORT.failing("changing an account's id");
        let (from, to) = (adoption.from.as_str(), adoption.to.as_str());
        let transaction = self.connection.begin().await.map_err(&failed)?;
        // The lock `DeviceDirectoryStore::publish` takes, for both ids and in one order, so no
        // directory is published for either while this decides.
        let mut locked = [from, to];
        locked.sort_unstable();
        for id in locked {
            transaction
                .execute_raw(statement(
                    "SELECT pg_advisory_xact_lock(hashtext('device_directories:' || $1))",
                    [id.into()],
                ))
                .await
                .map_err(&failed)?;
        }
        let Some(row) = transaction
            .query_one_raw(statement(
                "SELECT identity_key FROM accounts WHERE user_id = $1 FOR UPDATE",
                [from.into()],
            ))
            .await
            .map_err(&failed)?
        else {
            return Ok(AdoptOutcome::NoSuchAccount);
        };
        let registered: Option<Vec<u8>> = row.try_get("", "identity_key").map_err(&failed)?;
        if registered.is_some_and(|key| key != adoption.identity_key) {
            return Ok(AdoptOutcome::AnotherKey);
        }
        let key = || Value::from(adoption.identity_key.clone());
        for (question, outcome) in [
            (
                statement(HOLDS_SOMETHING, [from.into()]),
                AdoptOutcome::NotEmpty,
            ),
            (statement(USED, [to.into(), key()]), AdoptOutcome::IdUsed),
        ] {
            let yes: bool = transaction
                .query_one_raw(question)
                .await
                .map_err(&failed)?
                .ok_or_else(|| PORT.undecodable("a question was not answered"))?
                .try_get("", "answer")
                .map_err(&failed)?;
            if yes {
                return Ok(outcome);
            }
        }
        // The key that proved the id is the account's from here on, a provider-created one's too.
        transaction
            .execute_raw(statement(
                "UPDATE accounts SET user_id = $2, identity_key = $3, updated_at = $4 \
                 WHERE user_id = $1",
                [from.into(), to.into(), key(), to_micros(adoption.at).into()],
            ))
            .await
            .map_err(&failed)?;
        for sql in FOLLOWS {
            transaction
                .execute_raw(statement(sql, [from.into(), to.into()]))
                .await
                .map_err(&failed)?;
        }
        self.move_totp(&transaction, from, to).await?;
        for sql in ENDS {
            transaction
                .execute_raw(statement(sql, [from.into()]))
                .await
                .map_err(&failed)?;
        }
        transaction
            .execute_raw(statement(
                "DELETE FROM used_account_ids WHERE user_id = $1",
                [to.into()],
            ))
            .await
            .map_err(&failed)?;
        transaction
            .execute_raw(statement(
                "INSERT INTO used_account_ids (user_id, replaced_by, used_until) \
                 VALUES ($1, $2, $3)",
                [from.into(), to.into(), to_micros(adoption.at).into()],
            ))
            .await
            .map_err(&failed)?;
        transaction.commit().await.map_err(&failed)?;
        tracing::info!(from, to, "an account took the id of its library");
        Ok(AdoptOutcome::Adopted)
    }
}

fn statement<const N: usize>(sql: &str, values: [Value; N]) -> Statement {
    Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

impl AccountIds for PostgresAccountIds {
    fn adopt<'a>(&'a self, adoption: &'a Adoption) -> StoreFuture<'a, AdoptOutcome> {
        Box::pin(self.adopt_inner(adoption))
    }
}

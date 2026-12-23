//! [`PostgresCounters`] — the counter port on `rate_counters`, one row per live window.
//!
//! # One transaction per hit, serialized per key
//!
//! A hit takes a transaction-scoped advisory lock on its key before it reads the window, so two
//! hits on one key are one after the other and neither reads a count the other is about to
//! change — the read-then-write the port forbids. Opening a **new** window additionally takes
//! the key's partition lock and counts the partition's live windows, which is how the ceiling
//! holds under racing first hits. The order is always key lock, then partition lock, and nothing
//! takes them the other way round, so no two hits can deadlock.
//!
//! Every counter here is security-relevant or low-rate: replay nonces, enrollment, TOTP, OIDC,
//! registration, share and drop links, federation budgets, and the per-create upload budgets.
//! The two per-chunk throughput budgets are routed past this adapter by
//! [`super::split::SplitCounters`] (ADR-0015), so commits here stay synchronous.

use jiff::{SignedDuration, Timestamp};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement, TransactionTrait, Value};

use super::{Backoff, Budget, COUNTER_STORE, Charged, CounterKey, CounterStore, Verdict};
use crate::postgres::error::Port;
use crate::postgres::time::{from_micros, to_micros};
use crate::store::{StoreError, StoreFuture, deadline};

/// The name driver failures are reported under.
///
/// Deliberately **not** [`COUNTER_STORE`]: [`super::is_at_capacity`] reads that name as "the
/// partition is full", and a dropped connection must not be rendered to a client as `429`.
const PORT: Port = Port {
    store: "counter windows",
    record: "Window",
};

/// The PostgreSQL [`CounterStore`].
#[derive(Debug, Clone)]
pub struct PostgresCounters {
    connection: DatabaseConnection,
    ceiling_override: Option<usize>,
}

impl PostgresCounters {
    /// Counters over `connection`, each variant bounded by its own [`CounterKey::ceiling`].
    pub fn new(connection: DatabaseConnection) -> Self {
        Self {
            connection,
            ceiling_override: None,
        }
    }

    /// The same counters with **every** partition bounded at `ceiling` instead.
    #[must_use]
    pub fn with_ceiling(mut self, ceiling: usize) -> Self {
        self.ceiling_override = Some(ceiling);
        self
    }

    fn ceiling_for(&self, key: &CounterKey) -> usize {
        self.ceiling_override.unwrap_or_else(|| key.ceiling())
    }

    /// Refuse a `key` with no live row when its partition is full.
    ///
    /// Takes the partition's lock for the rest of the transaction, so racing first hits cannot
    /// pass the ceiling together.
    async fn room_for(
        &self,
        transaction: &impl ConnectionTrait,
        key: &CounterKey,
        at: Timestamp,
    ) -> Result<(), StoreError> {
        transaction
            .execute_raw(statement(
                "SELECT pg_advisory_xact_lock(hashtext('rate_counter_partition'), \
                                              hashtext($1))",
                [Value::from(key.as_str().to_owned())],
            ))
            .await
            .map_err(PORT.failing("locking a counter partition"))?;
        let ceiling = self.ceiling_for(key);
        let occupancy = transaction
            .query_one_raw(statement(
                "SELECT count(*) AS live FROM rate_counters \
                 WHERE kind = $1 AND scope <> $2 AND expires_at > $3",
                [
                    Value::from(key.as_str().to_owned()),
                    Value::from(key.scope().to_owned()),
                    Value::from(to_micros(at)),
                ],
            ))
            .await
            .map_err(PORT.failing("counting a partition's windows"))?
            .map(|row| row.try_get::<i64>("", "live"))
            .transpose()
            .map_err(PORT.failing("reading a partition's occupancy"))?
            .unwrap_or(0);
        if usize::try_from(occupancy).unwrap_or(usize::MAX) >= ceiling {
            tracing::warn!(
                counter = key.as_str(),
                windows = occupancy,
                ceiling,
                "a counter partition is full; a hit was refused rather than counted"
            );
            return Err(StoreError::Rejected {
                store: COUNTER_STORE,
                detail: format!(
                    "{ceiling} open windows is the ceiling for `{}`",
                    key.as_str()
                ),
            });
        }
        Ok(())
    }
}

fn statement(sql: &str, values: impl IntoIterator<Item = Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

fn key_values(key: &CounterKey) -> [Value; 2] {
    [
        Value::from(key.as_str().to_owned()),
        Value::from(key.scope().to_owned()),
    ]
}

/// A key's live row.
struct Live {
    hits: i64,
    opened_at: Timestamp,
}

/// The row `key` holds, if it was opened less than `window` before `at`.
async fn open_window(
    connection: &impl ConnectionTrait,
    key: &CounterKey,
    window: SignedDuration,
    at: Timestamp,
) -> Result<Option<Live>, StoreError> {
    let row = connection
        .query_one_raw(statement(
            "SELECT opened_at, hits FROM rate_counters WHERE kind = $1 AND scope = $2",
            key_values(key),
        ))
        .await
        .map_err(PORT.failing("reading a counter window"))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let opened: i64 = row
        .try_get("", "opened_at")
        .map_err(PORT.failing("reading a window's start"))?;
    let hits: i64 = row
        .try_get("", "hits")
        .map_err(PORT.failing("reading a window's hits"))?;
    let opened_at = from_micros(opened)
        .ok_or_else(|| PORT.undecodable(format!("{opened}µs is not a representable instant")))?;
    Ok((at < deadline(opened_at, window)).then_some(Live { hits, opened_at }))
}

/// Take `key`'s lock for the rest of the transaction.
async fn lock_key(transaction: &impl ConnectionTrait, key: &CounterKey) -> Result<(), StoreError> {
    transaction
        .execute_raw(statement(
            "SELECT pg_advisory_xact_lock(hashtext('rate_counter'), \
                                          hashtext($1 || ':' || $2))",
            key_values(key),
        ))
        .await
        .map_err(PORT.failing("locking a counter key"))?;
    Ok(())
}

/// Write `key`'s row as `hits` counted from `at`, collectable at `expires_at`.
async fn put_window(
    transaction: &impl ConnectionTrait,
    key: &CounterKey,
    hits: i64,
    at: Timestamp,
    expires_at: Timestamp,
) -> Result<(), StoreError> {
    transaction
        .execute_raw(statement(
            "INSERT INTO rate_counters (kind, scope, opened_at, hits, expires_at) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (kind, scope) DO UPDATE SET opened_at = EXCLUDED.opened_at, \
               hits = EXCLUDED.hits, expires_at = EXCLUDED.expires_at",
            [
                Value::from(key.as_str().to_owned()),
                Value::from(key.scope().to_owned()),
                Value::from(to_micros(at)),
                Value::from(hits),
                Value::from(to_micros(expires_at)),
            ],
        ))
        .await
        .map_err(PORT.failing("opening a counter window"))?;
    Ok(())
}

fn admitted(limit: u32, hits: i64) -> Verdict {
    Verdict::Admitted {
        remaining: limit.saturating_sub(u32::try_from(hits).unwrap_or(u32::MAX)),
    }
}

impl CounterStore for PostgresCounters {
    fn charge<'a>(
        &'a self,
        key: &'a CounterKey,
        units: u32,
        budget: Budget,
        at: Timestamp,
    ) -> StoreFuture<'a, Verdict> {
        if units == 0 {
            return self.peek(key, budget, at);
        }
        Box::pin(async move {
            let transaction = self
                .connection
                .begin()
                .await
                .map_err(PORT.failing("beginning a counter hit"))?;
            lock_key(&transaction, key).await?;

            if let Some(live) = open_window(&transaction, key, budget.window, at).await? {
                let (hits, ends) = (live.hits, deadline(live.opened_at, budget.window));
                if hits + i64::from(units) > i64::from(budget.limit) {
                    tracing::info!(counter = key.as_str(), units, retry_after = %ends, "a rate limit engaged");
                    return Ok(Verdict::Limited { retry_after: ends });
                }
                let row = transaction
                    .query_one_raw(statement(
                        "UPDATE rate_counters SET hits = hits + $3 \
                         WHERE kind = $1 AND scope = $2 RETURNING hits",
                        [
                            Value::from(key.as_str().to_owned()),
                            Value::from(key.scope().to_owned()),
                            Value::from(i64::from(units)),
                        ],
                    ))
                    .await
                    .map_err(PORT.failing("charging a counter window"))?
                    .ok_or_else(|| StoreError::Rejected {
                        store: PORT.store,
                        detail: "a locked window vanished".to_owned(),
                    })?;
                let hits: i64 = row
                    .try_get("", "hits")
                    .map_err(PORT.failing("reading a charged window"))?;
                transaction
                    .commit()
                    .await
                    .map_err(PORT.failing("committing a counter hit"))?;
                tracing::trace!(counter = key.as_str(), units, hits, "charged a counter");
                return Ok(admitted(budget.limit, hits));
            }

            // A new window: the partition's ceiling decides whether it may open.
            self.room_for(&transaction, key, at).await?;
            put_window(
                &transaction,
                key,
                i64::from(units),
                at,
                deadline(at, budget.window),
            )
            .await?;
            transaction
                .commit()
                .await
                .map_err(PORT.failing("committing a counter hit"))?;
            tracing::trace!(counter = key.as_str(), units, "opened a counter window");
            Ok(admitted(budget.limit, i64::from(units)))
        })
    }

    fn back_off<'a>(
        &'a self,
        key: &'a CounterKey,
        backoff: Backoff,
        at: Timestamp,
    ) -> StoreFuture<'a, Verdict> {
        Box::pin(async move {
            let transaction = self
                .connection
                .begin()
                .await
                .map_err(PORT.failing("beginning a counted attempt"))?;
            lock_key(&transaction, key).await?;
            // The row opens again at every failure, so its start is when the last one was.
            let failures =
                if let Some(run) = open_window(&transaction, key, backoff.quiet, at).await? {
                    let failures = u32::try_from(run.hits).unwrap_or(u32::MAX);
                    if let Some(retry_after) = backoff.not_before(failures, run.opened_at, at) {
                        tracing::info!(counter = key.as_str(), %retry_after, "a delay engaged");
                        return Ok(Verdict::Limited { retry_after });
                    }
                    failures.saturating_add(1)
                } else {
                    self.room_for(&transaction, key, at).await?;
                    1
                };
            put_window(
                &transaction,
                key,
                i64::from(failures),
                at,
                deadline(at, backoff.quiet),
            )
            .await?;
            transaction
                .commit()
                .await
                .map_err(PORT.failing("committing a counted attempt"))?;
            tracing::trace!(
                counter = key.as_str(),
                failures,
                "counted an attempt in a run"
            );
            Ok(admitted(backoff.free, i64::from(failures)))
        })
    }

    fn peek<'a>(
        &'a self,
        key: &'a CounterKey,
        budget: Budget,
        at: Timestamp,
    ) -> StoreFuture<'a, Verdict> {
        Box::pin(async move {
            match open_window(&self.connection, key, budget.window, at).await? {
                None => Ok(admitted(budget.limit, 0)),
                Some(live) if live.hits >= i64::from(budget.limit) => Ok(Verdict::Limited {
                    retry_after: deadline(live.opened_at, budget.window),
                }),
                Some(live) => Ok(admitted(budget.limit, live.hits)),
            }
        })
    }

    fn reset<'a>(&'a self, key: &'a CounterKey) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            let removed = self
                .connection
                .execute_raw(statement(
                    "DELETE FROM rate_counters WHERE kind = $1 AND scope = $2",
                    key_values(key),
                ))
                .await
                .map_err(PORT.failing("clearing a counter window"))?;
            if removed.rows_affected() > 0 {
                tracing::debug!(counter = key.as_str(), "a counter window was cleared");
            }
            Ok(())
        })
    }

    fn refund<'a>(&'a self, charged: &'a Charged) -> StoreFuture<'a, bool> {
        Box::pin(async move {
            let key = &charged.key;
            // The row holds microseconds, so the charge is compared in them.
            let charged = Charged {
                at: from_micros(to_micros(charged.at)).unwrap_or(charged.at),
                ..charged.clone()
            };
            let transaction = self
                .connection
                .begin()
                .await
                .map_err(PORT.failing("beginning a refund"))?;
            lock_key(&transaction, key).await?;
            // Whatever the row's window is: nothing reads one that has ended.
            let held = open_window(&transaction, key, SignedDuration::MAX, charged.at).await?;
            let Some((hits, opened_at)) = held.and_then(|held| {
                let hits = u32::try_from(held.hits).unwrap_or(u32::MAX);
                charged.undone(hits, held.opened_at)
            }) else {
                tracing::debug!(counter = key.as_str(), "a charge was not refunded");
                return Ok(false);
            };
            let [kind, scope] = key_values(key);
            let written = if hits == 0 {
                statement(
                    "DELETE FROM rate_counters WHERE kind = $1 AND scope = $2",
                    [kind, scope],
                )
            } else {
                // The row may be collected as long after its start as it could before.
                statement(
                    "UPDATE rate_counters SET hits = $3, opened_at = $4, \
                       expires_at = expires_at - opened_at + $4 \
                     WHERE kind = $1 AND scope = $2",
                    [
                        kind,
                        scope,
                        Value::from(i64::from(hits)),
                        Value::from(to_micros(opened_at)),
                    ],
                )
            };
            transaction
                .execute_raw(written)
                .await
                .map_err(PORT.failing("refunding a charge"))?;
            transaction
                .commit()
                .await
                .map_err(PORT.failing("committing a refund"))?;
            tracing::debug!(counter = key.as_str(), hits, "a charge was refunded");
            Ok(true)
        })
    }
}

#[cfg(test)]
mod tests;

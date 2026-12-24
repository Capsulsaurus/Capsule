//! [`PostgresHandOffs`]: the durable hand-offs.
//!
//! Each change is one statement, so a courier's progress and an origin's withdrawal that meet are
//! put in an order by the row. Registering counts the account's records first, under a lock of the
//! account's own.

use capsule_core::crypto::hash::Hash32;
use jiff::{SignedDuration, Timestamp};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, QueryResult, Statement, TransactionTrait, Value,
};
use uuid::Uuid;

use super::{HandOffRecord, HandOffState, HandOffStore, RETENTION, Registered};
use crate::blob::ContentAddress;
use crate::postgres::address;
use crate::postgres::error::Port;
use crate::postgres::time::{from_micros, to_micros};
use crate::store::{AssetId, StoreError, StoreFuture, UserId};

const PORT: Port = Port {
    store: "upload hand-off",
    record: "HandOffRecord",
};

/// The durable store.
#[derive(Debug, Clone)]
pub struct PostgresHandOffs {
    connection: DatabaseConnection,
}

fn statement<const N: usize>(sql: &str, values: [Value; N]) -> Statement {
    Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

fn user_value(user: &UserId) -> Value {
    Value::from(user.as_str().to_owned())
}

fn id_value(id: Uuid) -> Value {
    Value::from(id.to_string())
}

impl PostgresHandOffs {
    /// A store over `connection`.
    pub fn new(connection: DatabaseConnection) -> Self {
        Self { connection }
    }

    async fn insert(
        &self,
        record: HandOffRecord,
        limit: u64,
        now: Timestamp,
    ) -> Result<Registered, StoreError> {
        const DOING: &str = "registering a hand-off";
        let user = || user_value(&record.user_id);
        let transaction = self.connection.begin().await.map_err(PORT.failing(DOING))?;
        transaction
            .execute_raw(statement(
                "SELECT pg_advisory_xact_lock(hashtext('upload_hand_offs:' || $1))",
                [user()],
            ))
            .await
            .map_err(PORT.failing(DOING))?;
        transaction
            .execute_raw(statement(
                "DELETE FROM upload_hand_offs WHERE user_id = $1 AND expires_at <= $2",
                [user(), Value::from(to_micros(now))],
            ))
            .await
            .map_err(PORT.failing(DOING))?;
        let existing = transaction
            .query_one_raw(statement(
                "SELECT registration FROM upload_hand_offs WHERE user_id = $1 AND hand_off_id = $2",
                [user(), id_value(record.hand_off_id)],
            ))
            .await
            .map_err(PORT.failing(DOING))?;
        if let Some(row) = existing {
            let registration: Vec<u8> = row
                .try_get("", "registration")
                .map_err(PORT.failing(DOING))?;
            return Ok(if registration == record.registration.0 {
                Registered::Same
            } else {
                Registered::Conflict
            });
        }
        let inserted = transaction
            .execute_raw(statement(
                "INSERT INTO upload_hand_offs (user_id, hand_off_id, registration, asset_id, \
                   origin, courier, address, members, remaining, start_by, liveness_secs, \
                   progress_at, state, expires_at) \
                 SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14 \
                 WHERE (SELECT count(*) FROM upload_hand_offs WHERE user_id = $1) < $15",
                [
                    user(),
                    id_value(record.hand_off_id),
                    Value::from(record.registration.0.to_vec()),
                    Value::from(record.asset_id.as_str().to_owned()),
                    id_value(record.origin),
                    id_value(record.courier),
                    Value::from(&record.address),
                    Value::from(i32::try_from(record.members).unwrap_or(i32::MAX)),
                    address::array(&record.remaining),
                    Value::from(to_micros(record.start_by)),
                    Value::from(record.liveness.as_secs()),
                    Value::from(to_micros(record.progress_at)),
                    Value::from(record.state.as_str()),
                    Value::from(to_micros(record.expires_at())),
                    Value::from(i64::try_from(limit).unwrap_or(i64::MAX)),
                ],
            ))
            .await
            .map_err(PORT.failing(DOING))?
            .rows_affected();
        transaction.commit().await.map_err(PORT.failing(DOING))?;
        Ok(if inserted == 0 {
            Registered::Full
        } else {
            Registered::New
        })
    }
}

fn read(user: &UserId, row: &QueryResult) -> Result<HandOffRecord, StoreError> {
    let failed = PORT.failing("reading a hand-off");
    let instant = |micros: i64| {
        from_micros(micros)
            .ok_or_else(|| PORT.undecodable(format!("{micros}µs is not a representable instant")))
    };
    let id = |column: &str| {
        let id: String = row.try_get("", column).map_err(&failed)?;
        id.parse::<Uuid>()
            .map_err(|_| PORT.undecodable(format!("`{column}` is not a uuid")))
    };
    let state: String = row.try_get("", "state").map_err(&failed)?;
    let registration: ContentAddress = row.try_get("", "registration").map_err(&failed)?;
    let remaining: Vec<Vec<u8>> = row.try_get("", "remaining").map_err(&failed)?;
    let remaining = remaining
        .into_iter()
        .map(|bytes| {
            <[u8; 32]>::try_from(bytes)
                .map(|digest| ContentAddress::from_digest(&Hash32(digest)))
                .map_err(|_| PORT.undecodable("a member is not an address".to_owned()))
        })
        .collect::<Result<_, _>>()?;
    let members: i32 = row.try_get("", "members").map_err(&failed)?;
    Ok(HandOffRecord {
        user_id: user.clone(),
        hand_off_id: id("hand_off_id")?,
        registration: registration.digest(),
        asset_id: AssetId::new(row.try_get::<String>("", "asset_id").map_err(&failed)?),
        origin: id("origin")?,
        courier: id("courier")?,
        address: row.try_get("", "address").map_err(&failed)?,
        members: members.unsigned_abs(),
        remaining,
        start_by: instant(row.try_get("", "start_by").map_err(&failed)?)?,
        liveness: SignedDuration::from_secs(row.try_get("", "liveness_secs").map_err(&failed)?),
        progress_at: instant(row.try_get("", "progress_at").map_err(&failed)?)?,
        state: HandOffState::parse(&state)
            .ok_or_else(|| PORT.undecodable(format!("`{state}` is not a state")))?,
    })
}

impl HandOffStore for PostgresHandOffs {
    fn register(
        &self,
        record: HandOffRecord,
        limit: u64,
        now: Timestamp,
    ) -> StoreFuture<'_, Registered> {
        Box::pin(self.insert(record, limit, now))
    }

    fn find<'a>(
        &'a self,
        user: &'a UserId,
        id: Uuid,
        now: Timestamp,
    ) -> StoreFuture<'a, Option<HandOffRecord>> {
        Box::pin(async move {
            self.connection
                .query_one_raw(statement(
                    "SELECT * FROM upload_hand_offs \
                     WHERE user_id = $1 AND hand_off_id = $2 AND expires_at > $3",
                    [user_value(user), id_value(id), Value::from(to_micros(now))],
                ))
                .await
                .map_err(PORT.failing("reading a hand-off"))?
                .map(|row| read(user, &row))
                .transpose()
        })
    }

    fn replace<'a>(
        &'a self,
        from: &'a HandOffRecord,
        to: &'a HandOffRecord,
    ) -> StoreFuture<'a, bool> {
        Box::pin(async move {
            let changed = self
                .connection
                .execute_raw(statement(
                    "UPDATE upload_hand_offs SET state = $1, progress_at = $2, expires_at = $3 \
                     WHERE user_id = $4 AND hand_off_id = $5 AND state = $6 AND progress_at = $7",
                    [
                        Value::from(to.state.as_str()),
                        Value::from(to_micros(to.progress_at)),
                        Value::from(to_micros(to.expires_at())),
                        user_value(&from.user_id),
                        id_value(from.hand_off_id),
                        Value::from(from.state.as_str()),
                        Value::from(to_micros(from.progress_at)),
                    ],
                ))
                .await
                .map_err(PORT.failing("moving a hand-off"))?;
            Ok(changed.rows_affected() > 0)
        })
    }

    fn member_held<'a>(
        &'a self,
        user: &'a UserId,
        asset: &'a AssetId,
        member: &'a ContentAddress,
        at: Timestamp,
    ) -> StoreFuture<'a, u64> {
        Box::pin(async move {
            let changed = self
                .connection
                .execute_raw(statement(
                    "UPDATE upload_hand_offs SET \
                       remaining = array_remove(remaining, $3), \
                       progress_at = $4, \
                       state = CASE WHEN remaining <@ ARRAY[$3] THEN 'completed' ELSE state END, \
                       expires_at = $4 + $5 + CASE WHEN remaining <@ ARRAY[$3] THEN 0 \
                         ELSE liveness_secs * 1000000 END \
                     WHERE user_id = $1 AND asset_id = $2 AND state = 'started' \
                       AND $3 = ANY (remaining)",
                    [
                        user_value(user),
                        Value::from(asset.as_str().to_owned()),
                        Value::from(member),
                        Value::from(to_micros(at)),
                        Value::from(RETENTION.as_secs() * 1_000_000),
                    ],
                ))
                .await
                .map_err(PORT.failing("recording a hand-off's progress"))?;
            Ok(changed.rows_affected())
        })
    }
}

#[cfg(test)]
mod tests;

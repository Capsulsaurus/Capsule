//! [`PostgresEscrow`] — the durable master-key escrow (#446) and the album key escrows beside it.
//!
//! # A store is one transaction
//!
//! `escrows` holds one row per account: the escrow in force, and the change that waits to replace
//! it. A store reads the row under a lock on the account, decides with the same function as the
//! in-memory adapter (`super::place`) and writes the whole row back in one upsert, so there is
//! no instant at which the account has no escrow, and none at which the secret being rotated away
//! from still unwraps anything this table holds. The lock is an advisory one, because a first
//! store has no row to lock.
//!
//! `album_key_escrows` (#741) holds one row per `(user_id, album_id)` and is written by the same
//! statement shape over that composite key, inside a transaction holding a per-account advisory
//! lock of its own, so the per-account bound ([`super::album_keys_fit`]) is checked against the rows the
//! upsert lands beside.

use capsule_core::crypto::escrow_write::follows;
use jiff::Timestamp;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement, TransactionTrait, Value};

use super::{
    AlbumKeyRecord, AlbumKeysStored, EscrowStore, PendingRoot, Replaced, RootRecord, RootSlot,
    RootStored, album_keys_fit, place,
};
use crate::postgres::error::Port;
use crate::postgres::time::{from_micros, to_micros};
use crate::store::{AlbumId, StoreError, StoreFuture, UserId};

/// Which port is speaking, for every error this adapter raises.
const PORT: Port = Port {
    store: "escrow",
    record: "RootRecord",
};

/// The durable escrow store.
#[derive(Debug, Clone)]
pub struct PostgresEscrow {
    connection: DatabaseConnection,
}

impl PostgresEscrow {
    /// A store over `connection`.
    pub fn new(connection: DatabaseConnection) -> Self {
        Self { connection }
    }
}

/// A generation as its column holds it.
fn generation_column(generation: u64) -> Result<i64, StoreError> {
    i64::try_from(generation).map_err(|_| StoreError::Rejected {
        store: PORT.store,
        detail: format!("generation {generation} is past what a BIGINT column holds"),
    })
}

/// The instant a column holds.
fn instant(micros: i64) -> Result<Timestamp, StoreError> {
    from_micros(micros)
        .ok_or_else(|| PORT.undecodable(format!("{micros}µs is not a representable instant")))
}

/// The generation a column holds.
fn generation_of(column: i64) -> Result<u64, StoreError> {
    u64::try_from(column).map_err(|_| PORT.undecodable(format!("generation {column} is negative")))
}

/// The row of `user`, unsettled.
async fn select_root(
    connection: &impl ConnectionTrait,
    user: &UserId,
) -> Result<Option<RootSlot>, StoreError> {
    let failed = PORT.failing("reading an escrow");
    let Some(row) = connection
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT escrow, generation, stored_at, pending_escrow, pending_generation, \
                    pending_stored_at, pending_effective_at \
             FROM escrows WHERE user_id = $1",
            [Value::from(user.as_str().to_owned())],
        ))
        .await
        .map_err(&failed)?
    else {
        return Ok(None);
    };
    let record = |escrow: Vec<u8>, generation: i64, stored_at: i64| {
        Ok::<_, StoreError>(RootRecord {
            user_id: user.clone(),
            escrow,
            generation: generation_of(generation)?,
            stored_at: instant(stored_at)?,
        })
    };
    let current = record(
        row.try_get("", "escrow").map_err(&failed)?,
        row.try_get("", "generation").map_err(&failed)?,
        row.try_get("", "stored_at").map_err(&failed)?,
    )?;
    let pending: Option<Vec<u8>> = row.try_get("", "pending_escrow").map_err(&failed)?;
    let pending = match pending {
        None => None,
        Some(escrow) => Some(PendingRoot {
            record: record(
                escrow,
                row.try_get("", "pending_generation").map_err(&failed)?,
                row.try_get("", "pending_stored_at").map_err(&failed)?,
            )?,
            effective_at: instant(row.try_get("", "pending_effective_at").map_err(&failed)?)?,
        }),
    };
    Ok(Some(RootSlot { current, pending }))
}

/// Write `slot` as the whole row of its account.
async fn upsert_root(connection: &impl ConnectionTrait, slot: RootSlot) -> Result<(), StoreError> {
    let RootSlot { current, pending } = slot;
    let pending_generation = pending
        .as_ref()
        .map(|pending| generation_column(pending.record.generation))
        .transpose()?;
    let pending_stored_at = pending
        .as_ref()
        .map(|pending| to_micros(pending.record.stored_at));
    let pending_effective_at = pending
        .as_ref()
        .map(|pending| to_micros(pending.effective_at));
    connection
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "INSERT INTO escrows (user_id, escrow, generation, stored_at, pending_escrow, \
               pending_generation, pending_stored_at, pending_effective_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
             ON CONFLICT (user_id) DO UPDATE SET \
               escrow = EXCLUDED.escrow, generation = EXCLUDED.generation, \
               stored_at = EXCLUDED.stored_at, pending_escrow = EXCLUDED.pending_escrow, \
               pending_generation = EXCLUDED.pending_generation, \
               pending_stored_at = EXCLUDED.pending_stored_at, \
               pending_effective_at = EXCLUDED.pending_effective_at",
            [
                Value::from(current.user_id.as_str().to_owned()),
                Value::from(current.escrow),
                Value::from(generation_column(current.generation)?),
                Value::from(to_micros(current.stored_at)),
                Value::from(pending.map(|pending| pending.record.escrow)),
                Value::from(pending_generation),
                Value::from(pending_stored_at),
                Value::from(pending_effective_at),
            ],
        ))
        .await
        .map_err(PORT.failing("storing an escrow"))?;
    Ok(())
}

impl PostgresEscrow {
    /// Settle, check and write the root slot under one lock on the account.
    async fn place_root(
        &self,
        record: RootRecord,
        after: Option<u64>,
        now: Timestamp,
        effective_at: Option<Timestamp>,
    ) -> Result<RootStored, StoreError> {
        let transaction = self
            .connection
            .begin()
            .await
            .map_err(PORT.failing("opening a transaction"))?;
        transaction
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT pg_advisory_xact_lock(hashtext('escrows:' || $1))",
                [Value::from(record.user_id.as_str().to_owned())],
            ))
            .await
            .map_err(PORT.failing("locking an account's escrow"))?;
        let held = select_root(&transaction, &record.user_id)
            .await?
            .map(|slot| slot.settle(now));
        let (slot, stored) = place(held, record, after, effective_at);
        if let Some(slot) = slot {
            upsert_root(&transaction, slot).await?;
        }
        transaction
            .commit()
            .await
            .map_err(PORT.failing("committing a transaction"))?;
        Ok(stored)
    }
}

impl PostgresEscrow {
    /// Upsert one album's key escrow into `album_key_escrows`, keyed `(user_id, album_id)`, by
    /// the same one-statement replace as the per-account slots.
    async fn upsert_album_keys(
        &self,
        record: AlbumKeyRecord,
    ) -> Result<AlbumKeysStored, StoreError> {
        const DOING: &str = "storing an album key escrow";
        let user = record.user_id.clone();
        let album = record.album_id.as_str().to_owned();
        let bytes = record.blob.len();
        let transaction = self
            .connection
            .begin()
            .await
            .map_err(PORT.failing("opening a transaction"))?;

        // The account's critical section starts here and ends with the transaction, so the
        // bound below is read and the slot written as one step against every concurrent store
        // for the same account.
        transaction
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT pg_advisory_xact_lock(hashtext('album_key_escrows:' || $1))",
                [Value::from(user.as_str().to_owned())],
            ))
            .await
            .map_err(PORT.failing("locking an account's album key escrows"))?;
        let held = transaction
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT count(*) FILTER (WHERE album_id <> $2) AS slots, \
                   coalesce(sum(octet_length(blob)) FILTER (WHERE album_id <> $2), 0)::BIGINT \
                     AS bytes, \
                   coalesce(max(generation) FILTER (WHERE album_id = $2), 0) AS generation \
                 FROM album_key_escrows WHERE user_id = $1",
                [
                    Value::from(user.as_str().to_owned()),
                    Value::from(album.clone()),
                ],
            ))
            .await
            .map_err(PORT.failing(DOING))?
            .ok_or_else(|| PORT.undecodable("an aggregate returned no row".to_owned()))?;
        let other_slots: i64 = held.try_get("", "slots").map_err(PORT.failing(DOING))?;
        let other_bytes: i64 = held.try_get("", "bytes").map_err(PORT.failing(DOING))?;
        let other_slots = usize::try_from(other_slots).unwrap_or(usize::MAX);
        let other_bytes = usize::try_from(other_bytes).unwrap_or(usize::MAX);
        let at = generation_of(
            held.try_get("", "generation")
                .map_err(PORT.failing(DOING))?,
        )?;
        if !follows(at, record.generation) {
            tracing::info!(%user, %album, at, submitted = record.generation, "album key escrow refused: it is not the next generation");
            return Ok(AlbumKeysStored::Conflict(at));
        }
        if !album_keys_fit(other_slots, other_bytes, bytes) {
            tracing::warn!(
                %user,
                %album,
                bytes,
                other_slots,
                other_bytes,
                "album key escrow refused: the account's slots are full"
            );
            return Ok(AlbumKeysStored::Full);
        }

        let row = transaction
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "INSERT INTO album_key_escrows (user_id, album_id, blob, stored_at, generation) \
                 VALUES ($1, $2, $3, $4, $5) \
                 ON CONFLICT (user_id, album_id) DO UPDATE SET \
                   blob = EXCLUDED.blob, stored_at = EXCLUDED.stored_at, \
                   generation = EXCLUDED.generation \
                 RETURNING (xmax = 0) AS inserted",
                [
                    Value::from(user.as_str().to_owned()),
                    Value::from(album.clone()),
                    Value::from(record.blob),
                    Value::from(to_micros(record.stored_at)),
                    Value::from(generation_column(record.generation)?),
                ],
            ))
            .await
            .map_err(PORT.failing(DOING))?
            .ok_or_else(|| PORT.undecodable("an upsert returned no row".to_owned()))?;
        let inserted: bool = row.try_get("", "inserted").map_err(PORT.failing(DOING))?;
        transaction
            .commit()
            .await
            .map_err(PORT.failing("committing a transaction"))?;
        if inserted {
            tracing::info!(%user, %album, bytes, "album key escrow stored for the first time");
            Ok(AlbumKeysStored::Stored(Replaced::No))
        } else {
            tracing::info!(%user, %album, bytes, "album key escrow replaced");
            Ok(AlbumKeysStored::Stored(Replaced::Yes))
        }
    }

    /// Every album key escrow `user` holds, in album order.
    async fn select_album_keys(&self, user: &UserId) -> Result<Vec<AlbumKeyRecord>, StoreError> {
        const DOING: &str = "listing album key escrows";
        let rows = self
            .connection
            .query_all_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT album_id, blob, stored_at, generation FROM album_key_escrows \
                 WHERE user_id = $1 ORDER BY album_id COLLATE \"C\"",
                [Value::from(user.as_str().to_owned())],
            ))
            .await
            .map_err(PORT.failing(DOING))?;
        let failed = PORT.failing(DOING);
        rows.into_iter()
            .map(|row| {
                let album_id: String = row.try_get("", "album_id").map_err(&failed)?;
                let blob: Vec<u8> = row.try_get("", "blob").map_err(&failed)?;
                let stored_at: i64 = row.try_get("", "stored_at").map_err(&failed)?;
                let generation: i64 = row.try_get("", "generation").map_err(&failed)?;
                Ok(AlbumKeyRecord {
                    user_id: user.clone(),
                    album_id: AlbumId::new(album_id),
                    blob,
                    stored_at: instant(stored_at)?,
                    generation: generation_of(generation)?,
                })
            })
            .collect()
    }
}

impl EscrowStore for PostgresEscrow {
    fn store_root(
        &self,
        record: RootRecord,
        after: Option<u64>,
        now: Timestamp,
        effective_at: Option<Timestamp>,
    ) -> StoreFuture<'_, RootStored> {
        Box::pin(self.place_root(record, after, now, effective_at))
    }

    fn fetch_root<'a>(
        &'a self,
        user: &'a UserId,
        now: Timestamp,
    ) -> StoreFuture<'a, Option<RootSlot>> {
        Box::pin(async move {
            Ok(select_root(&self.connection, user)
                .await?
                .map(|slot| slot.settle(now)))
        })
    }

    fn store_album_keys(&self, record: AlbumKeyRecord) -> StoreFuture<'_, AlbumKeysStored> {
        Box::pin(self.upsert_album_keys(record))
    }

    fn list_album_keys<'a>(&'a self, user: &'a UserId) -> StoreFuture<'a, Vec<AlbumKeyRecord>> {
        Box::pin(self.select_album_keys(user))
    }
}

#[cfg(test)]
mod tests;

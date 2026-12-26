//! The PostgreSQL [`PurgeReadings`]: one row.

use jiff::SignedDuration;
use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbBackend, Statement, Value};

use super::{BootTime, PurgeReading, PurgeReadings};
use crate::postgres::error::Port;
use crate::postgres::time::{from_micros, to_micros};
use crate::store::StoreFuture;

const PORT: Port = Port {
    store: "purge clock",
    record: "PurgeReading",
};

/// The reading, in PostgreSQL.
#[derive(Debug, Clone)]
pub struct PostgresPurgeReadings {
    connection: DatabaseConnection,
}

impl PostgresPurgeReadings {
    /// Over `connection`.
    pub fn new(connection: DatabaseConnection) -> Self {
        Self { connection }
    }
}

impl PurgeReadings for PostgresPurgeReadings {
    fn read(&self) -> StoreFuture<'_, Option<PurgeReading>> {
        Box::pin(async move {
            let found = self
                .connection
                .query_one_raw(Statement::from_string(
                    DbBackend::Postgres,
                    "SELECT wall_at, boot_id, since_boot_micros FROM purge_clock",
                ))
                .await
                .map_err(PORT.failing("reading the purge clock"))?;
            let Some(row) = found else { return Ok(None) };
            let failed = PORT.failing("decoding the purge clock");
            let wall: i64 = row.try_get("", "wall_at").map_err(&failed)?;
            let boot_id: String = row.try_get("", "boot_id").map_err(&failed)?;
            let elapsed: i64 = row.try_get("", "since_boot_micros").map_err(&failed)?;
            Ok(Some(PurgeReading {
                wall: from_micros(wall)
                    .ok_or_else(|| PORT.undecodable(format!("{wall}µs is not an instant")))?,
                boot: BootTime {
                    boot_id,
                    elapsed: SignedDuration::from_micros(elapsed),
                },
            }))
        })
    }

    fn save(&self, reading: PurgeReading) -> StoreFuture<'_, ()> {
        Box::pin(async move {
            let elapsed = i64::try_from(reading.boot.elapsed.as_micros()).unwrap_or(i64::MAX);
            self.connection
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "INSERT INTO purge_clock (wall_at, boot_id, since_boot_micros) \
                     VALUES ($1, $2, $3) \
                     ON CONFLICT (only_row) DO UPDATE SET \
                       wall_at = excluded.wall_at, \
                       boot_id = excluded.boot_id, \
                       since_boot_micros = excluded.since_boot_micros",
                    [
                        Value::from(to_micros(reading.wall)),
                        Value::from(reading.boot.boot_id),
                        Value::from(elapsed),
                    ],
                ))
                .await
                .map_err(PORT.failing("saving the purge clock"))?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests;

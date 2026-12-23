//! The PostgreSQL [`ScrubPositions`]: one row.

use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbBackend, Statement, Value};

use super::{DeepPosition, ScrubPositions};
use crate::blob::ContentAddress;
use crate::postgres::error::Port;
use crate::postgres::time::{from_micros, to_micros};
use crate::store::StoreFuture;

const PORT: Port = Port {
    store: "scrub position",
    record: "DeepPosition",
};

/// The position, in PostgreSQL.
#[derive(Debug, Clone)]
pub struct PostgresScrubPositions {
    connection: DatabaseConnection,
}

impl PostgresScrubPositions {
    /// Over `connection`.
    pub fn new(connection: DatabaseConnection) -> Self {
        Self { connection }
    }
}

impl ScrubPositions for PostgresScrubPositions {
    fn read(&self) -> StoreFuture<'_, Option<DeepPosition>> {
        Box::pin(async move {
            let found = self
                .connection
                .query_one_raw(Statement::from_string(
                    DbBackend::Postgres,
                    "SELECT after_address, round_started_at FROM scrub_position",
                ))
                .await
                .map_err(PORT.failing("reading the scrub position"))?;
            let Some(row) = found else { return Ok(None) };
            let failed = PORT.failing("decoding the scrub position");
            let after: Option<String> = row.try_get("", "after_address").map_err(&failed)?;
            let started: i64 = row.try_get("", "round_started_at").map_err(&failed)?;
            Ok(Some(DeepPosition {
                after: after
                    .map(|text| ContentAddress::parse(&text))
                    .transpose()
                    .map_err(|error| PORT.undecodable(format!("a malformed address ({error})")))?,
                round_started: from_micros(started)
                    .ok_or_else(|| PORT.undecodable(format!("{started}µs is not an instant")))?,
            }))
        })
    }

    fn save(&self, position: DeepPosition) -> StoreFuture<'_, ()> {
        Box::pin(async move {
            self.connection
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "INSERT INTO scrub_position (after_address, round_started_at) VALUES ($1, $2) \
                     ON CONFLICT (only_row) DO UPDATE SET \
                       after_address = excluded.after_address, \
                       round_started_at = excluded.round_started_at",
                    [
                        Value::from(position.after.map(|address| address.as_str().to_owned())),
                        Value::from(to_micros(position.round_started)),
                    ],
                ))
                .await
                .map_err(PORT.failing("saving the scrub position"))?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests;

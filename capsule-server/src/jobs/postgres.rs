//! The PostgreSQL [`JobRuns`]: one row for each job.

use jiff::Timestamp;
use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbBackend, Statement, Value};

use super::{Job, JobRuns};
use crate::postgres::error::Port;
use crate::postgres::time::{from_micros, to_micros};
use crate::store::StoreFuture;

const PORT: Port = Port {
    store: "job runs",
    record: "JobRun",
};

/// The last successes, in PostgreSQL.
#[derive(Debug, Clone)]
pub struct PostgresJobRuns {
    connection: DatabaseConnection,
}

impl PostgresJobRuns {
    /// Over `connection`.
    pub fn new(connection: DatabaseConnection) -> Self {
        Self { connection }
    }
}

impl JobRuns for PostgresJobRuns {
    fn succeeded(&self, job: Job, at: Timestamp) -> StoreFuture<'_, ()> {
        Box::pin(async move {
            self.connection
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "INSERT INTO job_runs (job, succeeded_at) VALUES ($1, $2) \
                     ON CONFLICT (job) DO UPDATE SET \
                       succeeded_at = GREATEST(job_runs.succeeded_at, excluded.succeeded_at)",
                    [Value::from(job.as_str()), Value::from(to_micros(at))],
                ))
                .await
                .map_err(PORT.failing("recording a job's success"))?;
            Ok(())
        })
    }

    fn last(&self, job: Job) -> StoreFuture<'_, Option<Timestamp>> {
        Box::pin(async move {
            let found = self
                .connection
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT succeeded_at FROM job_runs WHERE job = $1",
                    [Value::from(job.as_str())],
                ))
                .await
                .map_err(PORT.failing("reading a job's last success"))?;
            let Some(row) = found else { return Ok(None) };
            let micros: i64 = row
                .try_get("", "succeeded_at")
                .map_err(PORT.failing("decoding a job's last success"))?;
            from_micros(micros)
                .map(Some)
                .ok_or_else(|| PORT.undecodable(format!("{micros}µs is not an instant")))
        })
    }
}

#[cfg(test)]
mod tests;

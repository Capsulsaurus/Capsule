//! When each scheduled job last succeeded (#1384).
//!
//! The jobs run from the operator's own timer, so nothing in the server notices when that timer
//! stops. Each job records its success here, and `capsule-server doctor` compares the instants with
//! how long the job may be away (SSoT: failure matrix, Scheduling).

use std::collections::BTreeMap;
use std::sync::Mutex;

use jiff::{SignedDuration, Timestamp};

use crate::store::StoreFuture;

pub mod conformance;
pub mod postgres;

/// A job the operator schedules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Job {
    /// `scrub`, with or without `--deep`.
    Scrub,
    /// `gc --apply`.
    Collection,
    /// `purge --apply`.
    Purge,
}

impl Job {
    /// Every job.
    pub const ALL: [Self; 3] = [Self::Scrub, Self::Collection, Self::Purge];

    /// The name it is stored under.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Scrub => "scrub",
            Self::Collection => "gc",
            Self::Purge => "purge",
        }
    }

    /// What an operator runs.
    #[must_use]
    pub const fn command(self) -> &'static str {
        match self {
            Self::Scrub => "capsule-server scrub",
            Self::Collection => "capsule-server gc --apply",
            Self::Purge => "capsule-server purge --apply",
        }
    }

    /// How long it may be since the last success.
    #[must_use]
    pub const fn may_be_away(self) -> SignedDuration {
        match self {
            Self::Scrub => SignedDuration::from_hours(48),
            Self::Collection | Self::Purge => SignedDuration::from_hours(72),
        }
    }
}

/// Keeps the last success of each job.
pub trait JobRuns: std::fmt::Debug + Send + Sync {
    /// `job` succeeded at `at`. A later success is never replaced by an earlier one.
    fn succeeded(&self, job: Job, at: Timestamp) -> StoreFuture<'_, ()>;

    /// When `job` last succeeded, or `None` if it never has.
    fn last(&self, job: Job) -> StoreFuture<'_, Option<Timestamp>>;
}

/// The last successes, in memory.
#[derive(Debug, Default)]
pub struct InMemoryJobRuns {
    runs: Mutex<BTreeMap<Job, Timestamp>>,
}

impl JobRuns for InMemoryJobRuns {
    fn succeeded(&self, job: Job, at: Timestamp) -> StoreFuture<'_, ()> {
        Box::pin(async move {
            let mut runs = self
                .runs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let last = runs.entry(job).or_insert(at);
            *last = at.max(*last);
            Ok(())
        })
    }

    fn last(&self, job: Job) -> StoreFuture<'_, Option<Timestamp>> {
        Box::pin(async move {
            Ok(self
                .runs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&job)
                .copied())
        })
    }
}

#[cfg(test)]
mod tests;

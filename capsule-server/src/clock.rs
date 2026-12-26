//! Finding a wrong clock before it decides anything (design/filesystem/operations.md, Server
//! Clock).
//!
//! The server's clock stamps receipts and ledger entries and decides retention and expiry, so one
//! that is behind what it has already recorded is wrong now or was wrong then. At boot
//! [`check_recorded`] refuses it (CK3) until an operator names the recorded instant that is wrong
//! (CK4). While the server runs, [`StepWatch`] reports a step backward (CK5). A clock that is
//! ahead cannot be told from a server that was stopped for a while, except by a retention purge,
//! which compares it with the last one (CK6, [`crate::gc::purge_clock`]).

use std::sync::Arc;
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};

use crate::index::AssetIndex;
use crate::store::{Clock, StoreError};

/// How far behind the newest recorded instant the clock may be at boot.
pub const BEHIND_TOLERANCE: SignedDuration = SignedDuration::from_mins(5);

/// The largest backward step that is not reported.
pub const STEP_TOLERANCE: SignedDuration = SignedDuration::from_secs(1);

/// How often the running clock is looked at.
const WATCH_TICK: Duration = Duration::from_secs(5);

/// The setting that acknowledges a recorded instant.
pub const ACKNOWLEDGE_KEY: &str = "CLOCK_ACKNOWLEDGE_RECORDED";

/// Why the server's clock cannot be served under.
#[derive(Debug, thiserror::Error)]
pub enum ClockError {
    /// The clock is behind something this server already recorded.
    #[error(
        "the clock says {now}, but this server has already recorded {recorded}: one of the two is \
         wrong. Correct the clock. If the recorded instant is the wrong one, start once with \
         {ACKNOWLEDGE_KEY}={recorded}{}",
        .refused.map_or_else(String::new, |given| format!(" (it is set to {given}, which is not it)"))
    )]
    Behind {
        /// What the clock says.
        now: Timestamp,
        /// The newest instant recorded.
        recorded: Timestamp,
        /// The acknowledgement that named another instant, if one was given.
        refused: Option<Timestamp>,
    },
    /// The recorded instants could not be read or acknowledged.
    #[error("the recorded instants could not be checked against the clock: {0}")]
    Index(#[from] StoreError),
}

/// Refuse a clock that is behind the newest instant recorded, unless `acknowledged` names exactly
/// that instant.
///
/// An acknowledgement is stored and moves the comparison to `now`, so it works once: the next
/// fault is a different instant, and a setting left in place refuses it like any other.
///
/// # Errors
///
/// [`ClockError::Behind`], naming both instants.
pub async fn check_recorded(
    index: &dyn AssetIndex,
    now: Timestamp,
    acknowledged: Option<Timestamp>,
) -> Result<(), ClockError> {
    let Some(recorded) = index.newest_recorded().await? else {
        tracing::debug!(%now, "nothing is recorded to check the clock against");
        return Ok(());
    };
    if recorded.duration_since(now) <= BEHIND_TOLERANCE {
        if let Some(acknowledged) = acknowledged {
            tracing::warn!(
                %acknowledged,
                "{ACKNOWLEDGE_KEY} is set and there is nothing to acknowledge; remove it"
            );
        }
        tracing::info!(%now, %recorded, "the clock is not behind what this server recorded");
        return Ok(());
    }
    if acknowledged != Some(recorded) {
        return Err(ClockError::Behind {
            now,
            recorded,
            refused: acknowledged,
        });
    }
    index.acknowledge_recorded(recorded, now).await?;
    tracing::warn!(
        %now,
        %recorded,
        "an operator acknowledged a recorded instant as wrong; the clock is trusted from now on"
    );
    Ok(())
}

/// Compares the wall clock with the monotonic one, which only ever goes forward.
#[derive(Debug, Clone, Copy)]
pub struct StepWatch {
    wall: Timestamp,
    monotonic: Instant,
}

impl StepWatch {
    /// Watch from this pair of readings.
    pub fn new(wall: Timestamp, monotonic: Instant) -> Self {
        Self { wall, monotonic }
    }

    /// Take a later pair of readings and answer how far the wall clock stepped back between the
    /// two, if it did by more than [`STEP_TOLERANCE`].
    pub fn observe(&mut self, wall: Timestamp, monotonic: Instant) -> Option<SignedDuration> {
        let elapsed = SignedDuration::try_from(monotonic.duration_since(self.monotonic))
            .unwrap_or(SignedDuration::MAX);
        let expected = self.wall.saturating_add(elapsed).unwrap_or(Timestamp::MAX);
        *self = Self::new(wall, monotonic);
        let back = expected.duration_since(wall);
        (back > STEP_TOLERANCE).then_some(back)
    }
}

/// Watch `clock` for the life of the process.
pub fn spawn_watch(clock: Arc<dyn Clock>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut watch = StepWatch::new(clock.now(), Instant::now());
        let mut ticks = tokio::time::interval(WATCH_TICK);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let now = clock.now();
            if let Some(back) = watch.observe(now, Instant::now()) {
                tracing::error!(
                    %now,
                    step_ms = i64::try_from(back.as_millis()).unwrap_or(i64::MAX),
                    "the server's clock stepped backward; receipts, retention and expiry follow it"
                );
            }
        }
    })
}

#[cfg(test)]
mod tests;

//! Whether a retention purge may trust the clock it judges retention on (#1739).
//!
//! A purge cannot be undone, and a clock that jumped forward ends every retention window early. A
//! clock ahead looks like a server that was stopped for a while, so one reading proves nothing. Two
//! readings do: the host also counts the time since it booted, asleep or not, and no change of the
//! wall clock moves that count. Each applied pass keeps both ([`PurgeReading`]), and the next one
//! runs only when both moved by the same amount since, to within [`JUMP_TOLERANCE`].
//!
//! A pass that is refused keeps the reading it was refused against. So passes stay refused until
//! the clock is corrected and agrees again, or until an operator names that reading's instant in
//! [`ACKNOWLEDGE_PURGE_KEY`], which the pass it admits then replaces.
//!
//! The count starts over at a boot, so the first pass after one has nothing to compare with. It
//! runs, with a warning, and so does the first pass of all. A clock that jumped before that pass is
//! not found.

use std::sync::{Arc, Mutex};

use jiff::{SignedDuration, Timestamp};

use super::Mode;
use crate::store::{StoreError, StoreFuture};

pub mod conformance;
pub mod postgres;

/// How far apart the two elapsed times may be.
pub const JUMP_TOLERANCE: SignedDuration = SignedDuration::from_mins(1);

/// The setting that acknowledges a reading.
pub const ACKNOWLEDGE_PURGE_KEY: &str = "CLOCK_ACKNOWLEDGE_PURGE";

/// How long the host has been up, and in which boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootTime {
    /// Names the boot. Two counts compare only within one.
    pub boot_id: String,
    /// The time since that boot, the time the host slept included.
    pub elapsed: SignedDuration,
}

/// The host's count of the time since it booted.
pub trait BootClock: std::fmt::Debug + Send + Sync {
    /// The count now, or `None` on a platform that has none this server can read.
    ///
    /// # Errors
    ///
    /// When the platform has one and it could not be read.
    fn boot_time(&self) -> std::io::Result<Option<BootTime>>;
}

/// The host this process runs on.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemBootClock;

impl BootClock for SystemBootClock {
    #[cfg(target_os = "linux")]
    fn boot_time(&self) -> std::io::Result<Option<BootTime>> {
        let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
            .trim()
            .to_owned();
        if boot_id.is_empty() {
            return Err(std::io::Error::other("the boot id is empty"));
        }
        let elapsed = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
        let elapsed = std::time::Duration::try_from(elapsed)
            .map_err(|_| std::io::Error::other("the time since boot is not a duration"))?;
        let elapsed = SignedDuration::try_from(elapsed).map_err(std::io::Error::other)?;
        Ok(Some(BootTime { boot_id, elapsed }))
    }

    #[cfg(not(target_os = "linux"))]
    fn boot_time(&self) -> std::io::Result<Option<BootTime>> {
        Ok(None)
    }
}

/// Both clocks as an applied pass read them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgeReading {
    /// The wall clock the pass judged retention on.
    pub wall: Timestamp,
    /// The time since boot at the same moment.
    pub boot: BootTime,
}

/// Keeps the reading of the last pass that ran.
pub trait PurgeReadings: std::fmt::Debug + Send + Sync {
    /// The reading, or `None` before the first pass.
    fn read(&self) -> StoreFuture<'_, Option<PurgeReading>>;

    /// Replace the reading.
    fn save(&self, reading: PurgeReading) -> StoreFuture<'_, ()>;
}

/// The reading, in memory.
#[derive(Debug, Default)]
pub struct InMemoryPurgeReadings {
    reading: Mutex<Option<PurgeReading>>,
}

impl PurgeReadings for InMemoryPurgeReadings {
    fn read(&self) -> StoreFuture<'_, Option<PurgeReading>> {
        Box::pin(async move {
            Ok(self
                .reading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone())
        })
    }

    fn save(&self, reading: PurgeReading) -> StoreFuture<'_, ()> {
        Box::pin(async move {
            *self
                .reading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(reading);
            Ok(())
        })
    }
}

/// Why a purge pass did not run, or stopped.
#[derive(Debug, thiserror::Error)]
pub enum PurgeError {
    /// The wall clock and the time since boot moved apart since the last pass.
    #[error(
        "the clock says {now}. Since the last purge, at {previous}, it moved by {wall_elapsed:#}, \
         but the host counted {boot_elapsed:#}, so the clock was changed, or the host was paused \
         or restored. Nothing was purged. Correct the clock and run the purge again. If the clock \
         is right now, run it once with {ACKNOWLEDGE_PURGE_KEY}={previous}{}",
        .refused.map_or_else(String::new, |given| format!(" (it is set to {given}, which is not it)"))
    )]
    ClockJumped {
        /// What the clock says.
        now: Timestamp,
        /// What it said at the last pass.
        previous: Timestamp,
        /// How far the wall clock moved between the two.
        wall_elapsed: SignedDuration,
        /// How far the time since boot moved between the two.
        boot_elapsed: SignedDuration,
        /// The acknowledgement that named another instant, if one was given.
        refused: Option<Timestamp>,
    },
    /// The host's time since boot could not be read, so nothing checks the clock.
    #[error(
        "the host's time since boot could not be read, so the clock cannot be checked and nothing \
         was purged: {0}"
    )]
    BootTime(#[source] std::io::Error),
    /// A store could not answer.
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// What a purge pass checks its clock with.
#[derive(Debug, Clone)]
pub struct PurgeClock {
    readings: Arc<dyn PurgeReadings>,
    boot: Arc<dyn BootClock>,
}

impl PurgeClock {
    /// Compares `boot` with what `readings` kept of the last pass.
    pub fn new(readings: Arc<dyn PurgeReadings>, boot: Arc<dyn BootClock>) -> Self {
        Self { readings, boot }
    }

    /// Admit a pass that judges retention at `now`, and keep this reading when `mode` applies.
    ///
    /// The reading is kept before anything is purged, so a pass that stops part-way still leaves
    /// one to compare with.
    ///
    /// # Errors
    ///
    /// [`PurgeError::ClockJumped`] when the two clocks moved apart since the last pass and
    /// `acknowledged` does not name that pass's instant, and [`PurgeError::BootTime`] when the
    /// host's count could not be read.
    pub(super) async fn admit(
        &self,
        now: Timestamp,
        acknowledged: Option<Timestamp>,
        mode: Mode,
    ) -> Result<(), PurgeError> {
        let boot = self.boot.boot_time().map_err(|error| {
            tracing::error!(%error, "the time since boot could not be read; no purge runs");
            PurgeError::BootTime(error)
        })?;
        let Some(boot) = boot else {
            tracing::warn!(
                %now,
                "this platform has no time since boot to read; the purge trusts its clock unchecked"
            );
            return Ok(());
        };
        let reading = PurgeReading {
            // What the database gives back, so an operator can name it exactly.
            wall: crate::postgres::time::stored(now),
            boot,
        };
        let previous = self.readings.read().await?;
        let needed_acknowledgement = compare(previous.as_ref(), &reading, acknowledged)?;
        if !needed_acknowledgement && let Some(acknowledged) = acknowledged {
            tracing::warn!(
                %acknowledged,
                "{ACKNOWLEDGE_PURGE_KEY} is set and there is nothing to acknowledge; remove it"
            );
        }
        if mode.applies() {
            self.readings.save(reading).await?;
        }
        Ok(())
    }
}

/// Whether `reading` may follow `previous`, and whether it took `acknowledged` to say so.
fn compare(
    previous: Option<&PurgeReading>,
    reading: &PurgeReading,
    acknowledged: Option<Timestamp>,
) -> Result<bool, PurgeError> {
    let now = reading.wall;
    let Some(previous) = previous else {
        tracing::warn!(%now, "no earlier purge to check the clock against; the purge trusts it");
        return Ok(false);
    };
    if previous.boot.boot_id != reading.boot.boot_id {
        tracing::warn!(
            %now,
            previous = %previous.wall,
            "the host booted since the last purge, so nothing shows whether its clock jumped; the \
             purge trusts it"
        );
        return Ok(false);
    }
    let wall_elapsed = now.duration_since(previous.wall);
    let boot_elapsed = reading.boot.elapsed.saturating_sub(previous.boot.elapsed);
    let apart = wall_elapsed.saturating_sub(boot_elapsed);
    if apart.unsigned_abs() <= JUMP_TOLERANCE.unsigned_abs() {
        tracing::info!(
            %now,
            previous = %previous.wall,
            %wall_elapsed,
            %boot_elapsed,
            "the clock moved as far as the time since boot since the last purge"
        );
        return Ok(false);
    }
    if acknowledged == Some(previous.wall) {
        tracing::warn!(
            %now,
            previous = %previous.wall,
            %wall_elapsed,
            %boot_elapsed,
            "an operator acknowledged that the clock was changed since the last purge; the purge \
             trusts it"
        );
        return Ok(true);
    }
    tracing::error!(
        %now,
        previous = %previous.wall,
        %wall_elapsed,
        %boot_elapsed,
        "the clock and the time since boot moved apart since the last purge; no purge runs"
    );
    Err(PurgeError::ClockJumped {
        now,
        previous: previous.wall,
        wall_elapsed,
        boot_elapsed,
        refused: acknowledged,
    })
}

#[cfg(test)]
mod tests;

//! What every [`PurgeReadings`] does, and what a purge clock over one decides.

use std::sync::{Arc, Mutex};

use jiff::{SignedDuration, Timestamp};

use super::{BootClock, BootTime, PurgeClock, PurgeError, PurgeReading, PurgeReadings};
use crate::gc::Mode;

/// A host whose time since boot is set by hand.
#[derive(Debug)]
struct SetBootClock(Mutex<BootTime>);

impl SetBootClock {
    fn set(&self, boot_id: &str, elapsed: SignedDuration) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = BootTime {
            boot_id: boot_id.to_owned(),
            elapsed,
        };
    }
}

impl BootClock for SetBootClock {
    fn boot_time(&self) -> std::io::Result<Option<BootTime>> {
        Ok(Some(
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        ))
    }
}

fn at(seconds: i64) -> Timestamp {
    Timestamp::UNIX_EPOCH + SignedDuration::from_secs(1_700_000_000 + seconds)
}

/// The reading is absent until one is saved, and then the last one saved, to the microsecond.
///
/// # Panics
///
/// When it is not, or the store cannot answer.
pub async fn the_last_saved_reading_is_read_back(readings: &dyn PurgeReadings) {
    assert_eq!(readings.read().await.expect("read"), None);
    for (boot_id, seconds) in [("boot-a", 1_000), ("boot-b", 5)] {
        let reading = PurgeReading {
            wall: at(seconds) + SignedDuration::from_micros(7),
            boot: BootTime {
                boot_id: boot_id.to_owned(),
                elapsed: SignedDuration::from_micros(seconds * 1_000_000 + 3),
            },
        };
        readings.save(reading.clone()).await.expect("save");
        assert_eq!(readings.read().await.expect("read"), Some(reading));
    }
}

/// A pass whose clock moved more than a minute apart from the time since boot is refused, in
/// both directions, and leaves the reading it was refused against. The clock agreeing again admits
/// the next one, and so does naming the reading's instant, once.
///
/// # Panics
///
/// When a pass is admitted or refused wrongly, or the store cannot answer.
pub async fn a_clock_that_jumped_admits_no_pass_until_it_agrees_or_is_acknowledged(
    readings: Arc<dyn PurgeReadings>,
) {
    let seconds = SignedDuration::from_secs;
    let boot = Arc::new(SetBootClock(Mutex::new(BootTime {
        boot_id: "boot-jump".to_owned(),
        elapsed: seconds(100),
    })));
    let clock = PurgeClock::new(readings.clone(), boot.clone());
    let kept = || async {
        readings
            .read()
            .await
            .expect("read")
            .expect("a reading")
            .wall
    };

    // Whatever was kept before belongs to another boot, so this pass runs and replaces it.
    clock
        .admit(at(0), None, Mode::Apply)
        .await
        .expect("the first pass of a boot runs");
    assert_eq!(kept().await, at(0));

    boot.set("boot-jump", seconds(200));
    for now in [at(161), at(39)] {
        let refused = clock.admit(now, None, Mode::Apply).await;
        assert!(
            matches!(
                refused,
                Err(PurgeError::ClockJumped { previous, boot_elapsed, .. })
                    if previous == at(0) && boot_elapsed == seconds(100)
            ),
            "{refused:?}"
        );
        assert_eq!(kept().await, at(0), "a refused pass keeps the old reading");
    }

    // A minute apart is not a jump, and corrected clocks agree again.
    clock
        .admit(at(160), None, Mode::Apply)
        .await
        .expect("exactly the tolerance is admitted");
    assert_eq!(kept().await, at(160));

    // An hour's jump. Another instant acknowledges nothing, and a dry run uses nothing up.
    boot.set("boot-jump", seconds(210));
    let now = at(3_770);
    let refused = clock.admit(now, Some(at(159)), Mode::Apply).await;
    assert!(
        matches!(refused, Err(PurgeError::ClockJumped { refused: Some(given), .. }) if given == at(159)),
        "{refused:?}"
    );
    for mode in [Mode::DryRun, Mode::Apply] {
        clock
            .admit(now, Some(at(160)), mode)
            .await
            .expect("the reading's own instant acknowledges it");
    }
    assert_eq!(kept().await, now);

    // The next jump is another one, so the setting left in place does not cover it.
    let refused = clock.admit(at(9_000), Some(at(160)), Mode::Apply).await;
    assert!(
        matches!(refused, Err(PurgeError::ClockJumped { previous, .. }) if previous == now),
        "{refused:?}"
    );

    // Nothing compares across a boot, so the first pass after one runs.
    boot.set("boot-next", seconds(1));
    clock
        .admit(at(9_000), None, Mode::Apply)
        .await
        .expect("the first pass after a boot runs");
    assert_eq!(kept().await, at(9_000));
}

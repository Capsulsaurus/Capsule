use super::*;

#[tokio::test]
async fn the_memory_readings_conform() {
    conformance::the_last_saved_reading_is_read_back(&InMemoryPurgeReadings::default()).await;
}

#[tokio::test]
async fn a_clock_that_jumped_admits_no_pass_until_it_agrees_or_is_acknowledged() {
    conformance::a_clock_that_jumped_admits_no_pass_until_it_agrees_or_is_acknowledged(Arc::new(
        InMemoryPurgeReadings::default(),
    ))
    .await;
}

fn reading(wall: i64, elapsed: i64) -> PurgeReading {
    PurgeReading {
        wall: Timestamp::from_second(wall).expect("an instant"),
        boot: BootTime {
            boot_id: "boot".to_owned(),
            elapsed: SignedDuration::from_secs(elapsed),
        },
    }
}

#[test]
fn a_host_restored_to_an_earlier_moment_of_the_same_boot_is_refused() {
    // The boot id comes back with the snapshot, and the count since boot goes back with it.
    let refused = compare(Some(&reading(10_000, 5_000)), &reading(20_000, 4_000), None);
    assert!(
        matches!(
            refused,
            Err(PurgeError::ClockJumped { boot_elapsed, .. })
                if boot_elapsed == SignedDuration::from_secs(-1_000)
        ),
        "{refused:?}"
    );
}

#[test]
fn a_refusal_names_both_clocks_and_the_setting_that_admits_it() {
    let given = Timestamp::from_second(9).expect("an instant");
    let message = compare(
        Some(&reading(10_000, 5_000)),
        &reading(13_600, 5_060),
        Some(given),
    )
    .expect_err("an hour against a minute")
    .to_string();
    for part in [
        "1970-01-01T03:46:40Z",
        "moved by 1h",
        "counted 1m",
        "CLOCK_ACKNOWLEDGE_PURGE=1970-01-01T02:46:40Z",
        "it is set to 1970-01-01T00:00:09Z",
    ] {
        assert!(message.contains(part), "{part}: {message}");
    }
}

/// A host whose time since boot is unreadable, or that has none.
#[derive(Debug)]
struct NoBootClock {
    fails: bool,
}

impl BootClock for NoBootClock {
    fn boot_time(&self) -> std::io::Result<Option<BootTime>> {
        if self.fails {
            Err(std::io::Error::other("injected"))
        } else {
            Ok(None)
        }
    }
}

#[tokio::test]
async fn a_count_that_cannot_be_read_refuses_and_a_platform_without_one_does_not() {
    let readings = Arc::new(InMemoryPurgeReadings::default());
    let admit = async |fails| {
        PurgeClock::new(readings.clone(), Arc::new(NoBootClock { fails }))
            .admit(Timestamp::UNIX_EPOCH, None, Mode::Apply)
            .await
    };
    assert!(matches!(admit(true).await, Err(PurgeError::BootTime(_))));
    admit(false).await.expect("nothing to check the clock with");
    assert_eq!(readings.read().await.expect("read"), None);
}

#[cfg(target_os = "linux")]
#[test]
fn the_host_names_its_boot_and_counts_since_it() {
    let read = || {
        SystemBootClock
            .boot_time()
            .expect("the count reads")
            .expect("Linux has one")
    };
    let (first, second) = (read(), read());
    assert!(!first.boot_id.is_empty());
    assert_eq!(first.boot_id, second.boot_id);
    assert!(first.elapsed > SignedDuration::ZERO);
    assert!(second.elapsed >= first.elapsed);
}

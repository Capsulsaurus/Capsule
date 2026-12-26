use super::*;

fn noon() -> ZonedDateTime {
    "2026-12-26T12:00:00+01:00[Europe/Paris]"
        .parse()
        .expect("a time")
}

/// The line names the server, the time by the local clock, and why.
#[test]
fn a_wait_names_the_server_the_time_and_the_reason() {
    let reason = reason(507, Some("error.drop.storage_full"));
    assert_eq!(
        line(
            "https://photos.example.org",
            &reason,
            &noon(),
            Duration::from_mins(5)
        ),
        format!("Waiting for https://photos.example.org until 12:05:00. {reason}")
    );
    assert!(!reason.contains("error."), "{reason}");
}

/// An answer with no code still says what happened.
#[test]
fn a_wait_without_a_code_says_what_is_known() {
    assert_eq!(reason(503, None), "It answered HTTP 503.");
    assert_eq!(reason(0, None), "It did not answer.");
}

const SECOND: Duration = Duration::from_secs(1);

/// Eight transfers a full disk puts off together, a moment apart, are one wait to a person, and
/// the time they share counts once.
#[test]
fn transfers_that_wait_together_give_one_line() {
    let mut log = WaitLog::default();
    let told = (0..8u32)
        .filter(|nth| {
            let now = *nth * Duration::from_millis(100);
            log.begin(now, 507, Some("error.upload.storage_full"), 300 * SECOND)
        })
        .count();
    assert_eq!(told, 1);
    assert_eq!(
        log.seen,
        [ServerWaits {
            status: 507,
            code: Some("error.upload.storage_full".to_owned()),
            waits: 8,
            waited_ms: 300_700,
        }]
    );
    // The disk is still full afterwards: the person hears of the new wait.
    assert!(log.begin(
        301 * SECOND,
        507,
        Some("error.upload.storage_full"),
        300 * SECOND
    ));
}

/// One short pause is not worth a line, and a run of them is once they add up.
#[test]
fn short_waits_are_told_once_they_add_up() {
    let mut log = WaitLog::default();
    let told: Vec<bool> = (0..6)
        .map(|nth| log.begin(10 * nth * SECOND, 503, None, 2 * SECOND))
        .collect();
    assert_eq!(told, [false, false, true, false, false, true]);
}

/// Each reason has its own entry in the report.
#[test]
fn a_report_keeps_the_reasons_apart() {
    let mut log = WaitLog::default();
    log.begin(Duration::ZERO, 503, None, SECOND);
    log.begin(SECOND, 429, Some("error.upload.rate_limited"), SECOND);
    log.begin(2 * SECOND, 503, None, SECOND);
    let seen: Vec<_> = log.seen.iter().map(|s| (s.status, s.waits)).collect();
    assert_eq!(seen, [(503, 2), (429, 1)]);
}

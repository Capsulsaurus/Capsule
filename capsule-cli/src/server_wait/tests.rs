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

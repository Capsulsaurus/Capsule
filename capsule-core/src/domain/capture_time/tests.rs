use super::*;

fn read(text: &str) -> CaptureTime {
    text.parse().unwrap_or_else(|_| panic!("{text}"))
}

#[test]
fn every_form_is_given_back_as_it_was_written() {
    for text in [
        "2024-07-15T10:30:00Z",
        "2024-07-15T10:30:00+09:00",
        "2024-07-15T10:30:00-05:30",
        "2024-07-15T10:30:00+00:00",
        "2024-07-15T10:30:00",
        "2024-07-15T10:30:00.25Z",
    ] {
        assert_eq!(read(text).to_string(), text);
    }
}

#[test]
fn an_offset_moves_the_instant_and_a_floating_time_has_none() {
    let utc = read("2024-07-15T10:30:00Z");
    let tokyo = read("2024-07-15T10:30:00+09:00");
    let floating = read("2024-07-15T10:30:00");
    let clock = utc.order().as_second();
    assert_eq!(utc.instant_seconds(), Some(clock));
    assert_eq!(tokyo.instant_seconds(), Some(clock - 9 * 3600));
    assert_eq!(floating.instant_seconds(), None);
    for time in [utc, tokyo, floating] {
        assert_eq!(time.local_seconds(), clock, "{time}");
    }
    assert_eq!(floating.order(), utc.order());
}

#[test]
fn what_is_no_date_and_time_is_refused() {
    for text in [
        "",
        "2024-07-15",
        "10:30:00",
        "2024-13-01T00:00:00",
        "2024-07-15T10:30:00 ",
    ] {
        assert!(text.parse::<CaptureTime>().is_err(), "{text:?}");
    }
}

fn time(text: &str) -> CaptureTime {
    text.parse().unwrap()
}

/// A shift moves the clock and keeps what is known of it.
#[test]
fn a_shift_keeps_the_offset_or_its_absence() {
    let hour_back = SignedDuration::from_mins(-90);
    for (before, after) in [
        ("2021-07-04T01:00:00+05:30", "2021-07-03T23:30:00+05:30"),
        ("2021-07-04T01:00:00Z", "2021-07-03T23:30:00Z"),
        ("2021-07-04T01:00:00", "2021-07-03T23:30:00"),
    ] {
        assert_eq!(time(before).shifted(hour_back).unwrap().to_string(), after);
    }
    assert_eq!(
        time("2021-07-04T01:00:00Z").shifted(SignedDuration::MAX),
        None
    );
}

/// Setting a zone keeps the wall clock, except where the moment is all that is known.
#[test]
fn a_zone_keeps_the_wall_clock() {
    let berlin = TimeZone::get("Europe/Berlin").unwrap();
    for (before, after) in [
        // The camera was left on Tokyo's clock.
        ("2021-07-04T18:30:00+09:00", "2021-07-04T18:30:00+02:00"),
        ("2021-01-04T18:30:00", "2021-01-04T18:30:00+01:00"),
        ("2021-07-04T18:30:00Z", "2021-07-04T20:30:00+02:00"),
        // 02:30 came twice, and never.
        ("2021-10-31T02:30:00", "2021-10-31T02:30:00+02:00"),
        ("2021-03-28T02:30:00", "2021-03-28T03:30:00+02:00"),
    ] {
        assert_eq!(time(before).in_zone(&berlin).unwrap().to_string(), after);
    }
    let fixed = TimeZone::fixed(Offset::constant(-7));
    assert_eq!(
        time("2021-07-04T18:30:00+09:00")
            .in_zone(&fixed)
            .unwrap()
            .to_string(),
        "2021-07-04T18:30:00-07:00"
    );
}

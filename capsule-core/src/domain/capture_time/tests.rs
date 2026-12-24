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

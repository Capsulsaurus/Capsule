use super::*;

fn at(second: i64) -> Timestamp {
    Timestamp::from_second(second).expect("an instant")
}

#[test]
fn a_length_survives_the_trip_to_a_clock_that_is_wrong() {
    for now in [at(0), at(1_000_000_000), at(4_000_000_000)] {
        let expiry = shown_after(now, 3600);
        assert_eq!(seconds_until(&expiry, now).expect("reads"), 3600);
    }
}

#[test]
fn what_no_clock_holds_is_clamped_and_what_passed_is_zero() {
    assert_eq!(instant_after(at(0), u64::MAX), Timestamp::MAX);
    assert_eq!(
        seconds_until("1970-01-01T00:00:01Z", at(2)).expect("reads"),
        0
    );
    assert!(seconds_until("next tuesday", at(0)).is_err());
}

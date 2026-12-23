//! The freshness gate and the instants it is measured from.

use jiff::{SignedDuration, Timestamp};

use super::*;

fn at(mins: i64) -> Timestamp {
    crate::store::deadline(Timestamp::MIN, SignedDuration::from_mins(1_000_000 + mins))
}

#[test]
fn a_recent_credential_opens_the_window_and_an_old_one_does_not() {
    assert!(is_fresh(at(0), at(0)));
    assert!(is_fresh(at(0), at(4)));
    assert!(
        is_fresh(at(0), at(5)),
        "the window is a permission, not a margin to be conservative inside"
    );
    assert!(!is_fresh(at(0), at(6)));
}

#[test]
fn a_future_authentication_is_still_fresh() {
    // Refusing a legitimate operation over clock skew is worse than honouring one a few seconds
    // early, and a negative duration is under any positive bound anyway.
    assert!(is_fresh(at(10), at(0)));
}

#[test]
fn a_provider_answer_without_auth_time_is_never_fresh() {
    let proved = provider_instant(None, at(0));
    assert_eq!(proved, NEVER_PROVED);
    assert!(!is_fresh(proved, at(0)));
}

#[test]
fn a_provider_answer_is_as_old_as_its_auth_time_and_never_from_the_future() {
    assert_eq!(provider_instant(Some(at(-60)), at(0)), at(-60));
    assert!(!is_fresh(provider_instant(Some(at(-60)), at(0)), at(0)));
    assert_eq!(provider_instant(Some(at(3)), at(0)), at(0));
}

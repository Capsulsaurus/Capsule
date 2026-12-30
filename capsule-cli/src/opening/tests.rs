use super::*;

fn reading(done: usize) -> OpenProgress {
    OpenProgress::Reading { done, of: 1_000 }
}

fn secs(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

#[test]
fn a_short_open_says_nothing() {
    let mut opening = Opening::default();
    let listing = OpenProgress::Listing { done: 0, of: 3_000 };
    assert!(opening.lines(listing, secs(0)).is_empty());
    assert!(opening.lines(reading(0), secs(1)).is_empty());
    assert!(opening.lines(reading(1_000), secs(2)).is_empty());
}

#[test]
fn a_long_open_says_how_far_it_is_now_and_then_and_how_to_stop_it_once() {
    let mut opening = Opening::default();
    let listing = OpenProgress::Listing {
        done: 40,
        of: 3_000,
    };
    assert_eq!(
        opening.lines(listing, secs(4)),
        ["Opening the library: looked at 40 of 3000 files."]
    );
    // The 100 that the copy had count as done and not as speed.
    assert!(opening.lines(reading(100), secs(5)).is_empty());
    assert_eq!(
        opening.lines(reading(300), secs(15)),
        [
            HINT,
            "Opening the library: 300 of 1000 photos, 20 each second."
        ]
    );
    assert!(opening.lines(reading(400), secs(20)).is_empty());
    assert_eq!(
        opening.lines(reading(500), secs(25)),
        ["Opening the library: 500 of 1000 photos, 20 each second."]
    );
}

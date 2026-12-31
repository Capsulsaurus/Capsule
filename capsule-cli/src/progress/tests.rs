use std::path::PathBuf;

use capsule_library::progress::Amount;

use super::*;

fn checking(files: u64, bytes: u64) -> Snapshot {
    Snapshot {
        phase: Phase::Checking,
        turn: 1,
        done: Amount { files, bytes },
        total: Some(Amount {
            files: 5188,
            bytes: 10 << 30,
        }),
        current: Some(PathBuf::from("/photos/2024/IMG_0042.HEIC")),
    }
}

fn listing(files: u64) -> Snapshot {
    Snapshot {
        phase: Phase::Listing,
        turn: 0,
        done: Amount { files, bytes: 0 },
        total: None,
        current: Some(PathBuf::from("/photos/2024")),
    }
}

#[test]
fn a_live_line_shows_at_once_what_is_done_of_what_and_the_file_in_hand() {
    let start = Instant::now();
    let mut screen = Screen::new(How::Live, start);
    assert_eq!(
        screen.text(&listing(12), start, 200).unwrap(),
        "/ Listing files · 12 files · 2024"
    );
    screen.text(&checking(0, 0), start, 200).unwrap();
    let now = start + Duration::from_secs(10);
    assert_eq!(
        screen.text(&checking(1297, 5 << 29), now, 200).unwrap(),
        "\\ Checking files [#####---------------] 25% · 1297 of 5188 files · 2.50 GiB of 10 GiB · \
         256 MiB/s · about 30 s left · IMG_0042.HEIC"
    );
}

#[test]
fn a_live_line_fits_the_window_and_does_not_let_a_name_move_the_cursor() {
    let start = Instant::now();
    let mut screen = Screen::new(How::Live, start);
    for width in [0, 1, 2, 20, 60, 90] {
        let line = screen.text(&checking(1, 1), start, width).unwrap();
        assert!(line.width() < width.max(1), "{width}: {line}");
    }
    assert_eq!(fitting("a\r\x1b[2Kb\n", 40), "a[2Kb");
    // Each of these takes two columns.
    assert_eq!(fitting("写真写真", 6), "写真…");
}

#[test]
fn without_a_terminal_a_short_run_says_nothing_and_a_long_one_a_sentence_now_and_then() {
    let start = Instant::now();
    let after = |secs| start + Duration::from_secs(secs);
    let mut screen = Screen::new(How::Sentences, start);
    assert_eq!(screen.text(&listing(1), after(1), 80), None);
    assert_eq!(
        screen.text(&listing(900), after(4), 80).unwrap(),
        "Listing files: 900 files, at /photos/2024"
    );
    assert_eq!(screen.text(&checking(1, 1), after(8), 80), None);
    assert!(screen.text(&checking(2, 2), after(14), 80).is_some());
}

#[test]
fn events_are_json_lines_one_for_each_phase_and_second() {
    let start = Instant::now();
    let mut screen = Screen::new(How::Events, start);
    let event = screen.text(&listing(3), start, 80).unwrap();
    assert!(!event.contains('\n'));
    let event: serde_json::Value = serde_json::from_str(&event).unwrap();
    assert_eq!(event["event"], "progress");
    assert_eq!(event["phase"], "listing");
    assert_eq!(event["done"]["files"], 3);
    assert!(event["total"].is_null() && event["seconds_left"].is_null());
    assert!(screen.text(&listing(4), start, 80).is_none());
    assert!(screen.text(&checking(0, 0), start, 80).is_some());
    let later = start + EVENT;
    assert!(screen.text(&checking(0, 0), later, 80).is_some());
}

#[test]
fn the_time_left_is_said_in_the_unit_that_fits() {
    let said = [0, 59, 60, 61, 5399, 5400, 90_061];
    let said = said.map(|secs| roughly(Duration::from_secs(secs)));
    assert_eq!(
        said,
        [
            "1 s",
            "59 s",
            "1 min",
            "2 min",
            "90 min",
            "1 h 30 min",
            "25 h 1 min"
        ]
    );
}

use super::*;

fn amount(files: u64, bytes: u64) -> Amount {
    Amount { files, bytes }
}

#[test]
fn a_task_that_did_not_begin_shows_nothing() {
    let progress = Progress::default();
    progress.at(Path::new("a.jpg"));
    assert_eq!(progress.snapshot(), None);
}

#[test]
fn a_clone_shows_the_file_in_hand_and_what_is_done() {
    let progress = Progress::default();
    let shown = progress.clone();
    progress.begin(Phase::Checking, Some(amount(2, 30)));
    progress.at(Path::new("a.jpg"));
    let mut whole = Vec::new();
    let mut file = progress.reading(&[7_u8; 10][..]);
    file.by_ref().take(4).read_to_end(&mut whole).unwrap();
    let snapshot = shown.snapshot().unwrap();
    assert_eq!(snapshot.done, amount(0, 4));
    assert_eq!(snapshot.total, Some(amount(2, 30)));
    assert_eq!(snapshot.current.as_deref(), Some(Path::new("a.jpg")));

    // It counts with the size that the total has for it, whatever was read.
    file.read_to_end(&mut whole).unwrap();
    drop(file);
    progress.done(1, 12);
    assert_eq!(shown.snapshot().unwrap().done, amount(1, 12));
}

#[test]
fn a_phase_begins_at_nothing() {
    let progress = Progress::default();
    progress.begin(Phase::Listing, None);
    progress.at(Path::new("a.jpg"));
    progress.done(5, 50);
    let listed = progress.snapshot().unwrap();
    progress.begin(Phase::Checking, Some(amount(5, 50)));
    let checked = progress.snapshot().unwrap();
    assert_eq!((checked.done, checked.current), (amount(0, 0), None));
    assert_ne!(checked.turn, listed.turn);
}

fn at(done: Amount, total: Option<Amount>) -> Snapshot {
    Snapshot {
        phase: Phase::Checking,
        turn: 0,
        done,
        total,
        current: None,
    }
}

#[test]
fn the_time_left_goes_by_bytes_and_needs_some_seconds() {
    let start = Instant::now();
    let after = |secs| start + Duration::from_secs(secs);
    let total = Some(amount(100, 10_000));
    let mut pace = Pace::default();
    pace.see(&at(amount(0, 0), total), start);
    let early = at(amount(50, 400), total);
    pace.see(&early, after(4));
    assert_eq!(pace.left(&early, after(4)), None);
    let later = at(amount(60, 1_000), total);
    pace.see(&later, after(10));
    assert_eq!(pace.bytes_per_second(&later, after(10)), Some(100));
    assert_eq!(pace.left(&later, after(10)), Some(Duration::from_secs(90)));
    // A file that hangs makes it slower, and never gives a time that is over.
    assert_eq!(pace.bytes_per_second(&later, after(20)), Some(50));
}

#[test]
fn a_phase_without_a_size_goes_by_files_and_another_phase_begins_anew() {
    let start = Instant::now();
    let total = Some(amount(100, 0));
    let mut pace = Pace::default();
    pace.see(&at(amount(0, 0), total), start);
    let now = start + Duration::from_secs(10);
    let half = at(amount(50, 0), total);
    pace.see(&half, now);
    assert_eq!(pace.bytes_per_second(&half, now), None);
    assert_eq!(pace.left(&half, now), Some(Duration::from_secs(10)));
    let next = Snapshot { turn: 1, ..half };
    pace.see(&next, now);
    assert_eq!(pace.left(&next, now), None);
}

#[test]
fn what_is_read_ahead_counts_when_the_file_has_its_turn() {
    let progress = Progress::default();
    progress.begin(Phase::Importing, Some(amount(4, 110)));
    let done = || progress.snapshot().unwrap().done;
    let [video, photo, known] = ["a.mp4", "b.jpg", "c.jpg"].map(PathBuf::from);
    progress.read(&video, 10);
    progress.read(&photo, 10);
    assert_eq!(done(), amount(0, 0), "no file has its turn");
    progress.at(&video);
    assert_eq!(done(), amount(0, 10));
    progress.read(&video, 60);
    assert_eq!(done(), amount(0, 60), "it moves while a large file is read");
    // It could not be kept, and is read again in its turn.
    progress.read(&video, 5);
    assert_eq!(done(), amount(0, 60));
    // It counts with the size that the total has for it, once.
    progress.finished([&video], 1, 80);
    assert_eq!(done(), amount(1, 80));

    // Nothing was left to read of this one, and nothing is read of one from an earlier run.
    progress.at(&photo);
    assert_eq!(done(), amount(1, 90));
    progress.finished([&photo], 1, 10);
    progress.at(&known);
    assert_eq!(done(), amount(2, 90));
    // Two files that are one photo are done together.
    progress.finished([&known, &PathBuf::from("c.mov")], 2, 20);
    assert_eq!(done(), amount(4, 110));
}

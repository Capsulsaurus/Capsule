use super::*;

fn state() -> (tempfile::TempDir, State) {
    let dir = tempfile::tempdir().unwrap();
    let state = State::at(dir.path().to_path_buf()).unwrap();
    (dir, state)
}

#[test]
fn clean_removes_what_the_manifest_names_and_nothing_else() {
    let (_dir, state) = state();
    let mine = state.claim(state.path("runs/1/guests/a/data.raw")).unwrap();
    fs::write(&mine, b"disk").unwrap();
    let theirs = state.path("runs/1/notes.txt");
    fs::write(&theirs, b"a person's").unwrap();
    let outside = state.path("../outside.txt");
    fs::write(&outside, b"not ours").unwrap();
    let mut manifest = OpenOptions::new()
        .append(true)
        .open(state.path("runs/.made"))
        .unwrap();
    // What a hostile guest that got into the container could write there.
    writeln!(manifest, "../outside.txt").unwrap();
    writeln!(manifest, "link/theirs.txt").unwrap();
    let person = tempfile::tempdir().unwrap();
    fs::write(person.path().join("theirs.txt"), b"not ours").unwrap();
    std::os::unix::fs::symlink(person.path(), state.path("runs/link")).unwrap();

    let removed = state.clean().unwrap();

    assert_eq!(removed, ["runs/1/guests/a/data.raw"]);
    assert!(!state.path("runs/1/guests").exists());
    assert!(theirs.exists() && outside.exists());
    assert!(person.path().join("theirs.txt").exists());
    fs::remove_file(outside).unwrap();
}

#[test]
fn a_claim_is_recorded_before_the_file_is_there() {
    let (_dir, state) = state();
    let path = state.claim(state.path("snapshots/x/a.raw")).unwrap();
    assert!(!path.exists());
    let manifest = fs::read_to_string(state.path("snapshots/.made")).unwrap();
    assert_eq!(manifest, "x/a.raw\n");
}

#[test]
fn a_claim_outside_the_state_directory_is_refused() {
    let (_dir, state) = state();
    assert!(state.claim(PathBuf::from("/etc/passwd")).is_err());
    for place in ["tool/capsule-sandbox", "runs", "runs/../tool/x", "manifest"] {
        assert!(state.claim(state.path(place)).is_err(), "{place}");
    }
}

#[test]
fn a_directory_without_the_sandboxs_mark_is_refused() {
    let (_dir, state) = state();
    assert_eq!(state.check_marked().unwrap_err().reason, Reason::StateDir);
    fs::write(state.path(MARKER.0), "something else\n").unwrap();
    assert!(state.check_marked().is_err());
    fs::write(state.path(MARKER.0), format!("{}\n", MARKER.1)).unwrap();
    state.check_marked().unwrap();
}

#[test]
fn a_whole_tree_of_the_tools_is_counted_and_removed() {
    let (_dir, state) = state();
    let copy = state.path("judge-server-a/copy");
    fs::create_dir_all(copy.join("pg")).unwrap();
    state.claim_tree(&copy).unwrap();
    fs::write(copy.join("pg/one"), vec![1; 100_000]).unwrap();
    assert!(state.used().unwrap() >= 100_000);
    assert_eq!(state.clean().unwrap(), ["judge-server-a/copy/"]);
    assert!(!copy.exists());
}

#[test]
fn a_long_stream_goes_to_a_file_and_the_document_stays_small() {
    let (_dir, state) = state();
    let run = RunDir::new(&state, state.path("runs/1"));
    let long = "line of text\n".repeat(10_000);
    let shown = run.stream("stdout", long.as_bytes()).unwrap();
    assert!(shown["text"].as_str().unwrap().len() <= INLINE);
    assert_eq!(shown["bytes"], long.len());
    let file = shown["file"].as_str().unwrap();
    let relative = file.strip_prefix("$CAPSULE_SANDBOX_DIR/").unwrap();
    assert_eq!(fs::read_to_string(state.path(relative)).unwrap(), long);

    let short = run.stream("stdout", b"ok").unwrap();
    assert_eq!(short, json!({ "text": "ok", "bytes": 2 }));
}

#[test]
fn a_stream_cut_inside_a_character_is_still_text() {
    let (_dir, state) = state();
    let run = RunDir::new(&state, state.path("runs/1"));
    let long = "\u{1f4f7}".repeat(INLINE);
    let shown = run.stream("stdout", long.as_bytes()).unwrap();
    assert!(
        shown["text"]
            .as_str()
            .unwrap()
            .chars()
            .all(|c| c == '\u{1f4f7}')
    );
}

#[test]
fn the_journal_reads_back_in_order() {
    let (_dir, state) = state();
    let run = RunDir::new(&state, state.path("runs/1"));
    for n in 0..3 {
        run.journal(&json!({ "n": n })).unwrap();
    }
    let read: Vec<_> = run.entries().unwrap();
    assert_eq!(read, [json!({"n": 0}), json!({"n": 1}), json!({"n": 2})]);
}

#[test]
fn too_little_free_space_and_too_much_used_are_refused() {
    assert!(judge_space(FREE_FLOOR, DISK_CEILING, STARTING).is_ok());
    for (free, used) in [(FREE_FLOOR - 1, 0), (FREE_FLOOR, DISK_CEILING + 1)] {
        let refused = judge_space(free, used, STARTING).unwrap_err();
        assert_eq!(refused.reason, Reason::NoSpace);
    }
}

#[test]
fn what_running_guests_write_is_seen_before_the_ceiling() {
    let (_dir, state) = state();
    let log = state
        .claim(state.path("runs/1/guests/a/writes.log"))
        .unwrap();
    fs::write(&log, b"").unwrap();
    let ceiling = HEADROOM + 1_000_000;
    let look = || state.about_full_with(RUNNING_FLOOR, ceiling).unwrap();
    assert!(look().is_none());
    fs::write(&log, vec![1; 2_000_000]).unwrap();
    assert_eq!(look().unwrap().reason, Reason::NoSpace);
    // Over the ceiling, whatever this machine has free.
    let full = state.about_full(ceiling).unwrap().unwrap();
    assert_eq!(full.reason, Reason::NoSpace);
}

#[test]
fn a_disk_below_its_floor_stops_running_guests() {
    let (_dir, state) = state();
    let look = |free| state.about_full_with(free, DISK_CEILING).unwrap();
    assert!(look(RUNNING_FLOOR).is_none());
    assert_eq!(look(RUNNING_FLOOR - 1).unwrap().reason, Reason::NoSpace);
}

#[test]
fn files_that_no_manifest_names_count_and_what_cannot_be_measured_is_an_error() {
    use std::os::unix::fs::PermissionsExt as _;
    let (dir, state) = state();
    let copy = dir.path().join("judge-server-a");
    fs::create_dir_all(&copy).unwrap();
    // The attack: whoever writes there writes the manifest as well.
    fs::write(copy.join(MADE), [0xff, b'\n']).unwrap();
    fs::write(copy.join("fill"), vec![1; 2_000_000]).unwrap();
    assert!(state.used().unwrap() >= 2_000_000);

    fs::set_permissions(&copy, fs::Permissions::from_mode(0o0)).unwrap();
    assert!(state.used().is_err() && state.about_full(DISK_CEILING).is_err());
    fs::set_permissions(&copy, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn a_manifest_that_is_a_pipe_is_refused_and_not_waited_for() {
    use rustix::fs::{CWD, FileType, Mode, mknodat};
    let (dir, state) = state();
    fs::create_dir_all(dir.path().join("runs")).unwrap();
    let pipe = dir.path().join("runs").join(MADE);
    mknodat(CWD, &pipe, FileType::Fifo, Mode::RUSR, 0).unwrap();
    let refused = state.claim(state.path("runs/1/x")).unwrap_err();
    assert_eq!(refused.reason, Reason::StateDir);
}

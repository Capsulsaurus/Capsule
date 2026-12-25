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
        .open(state.path("manifest"))
        .unwrap();
    writeln!(manifest, "../outside.txt").unwrap();

    let removed = state.clean().unwrap();

    assert_eq!(removed, ["runs/1/guests/a/data.raw"]);
    assert!(!state.path("runs/1/guests").exists());
    assert!(theirs.exists() && outside.exists());
    fs::remove_file(outside).unwrap();
}

#[test]
fn a_claim_is_recorded_before_the_file_is_there() {
    let (_dir, state) = state();
    let path = state.claim(state.path("snapshots/x/a.raw")).unwrap();
    assert!(!path.exists());
    let manifest = fs::read_to_string(state.path("manifest")).unwrap();
    assert_eq!(manifest, "snapshots/x/a.raw\n");
}

#[test]
fn a_claim_outside_the_state_directory_is_refused() {
    let (_dir, state) = state();
    assert!(state.claim(PathBuf::from("/etc/passwd")).is_err());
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
    assert!(judge_space(FREE_FLOOR, DISK_CEILING).is_ok());
    for (free, used) in [(FREE_FLOOR - 1, 0), (FREE_FLOOR, DISK_CEILING + 1)] {
        assert_eq!(judge_space(free, used).unwrap_err().reason, Reason::NoSpace);
    }
}

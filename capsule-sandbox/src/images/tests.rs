use super::*;

#[test]
fn a_corpus_is_claimed_file_by_file_and_never_over_somebodys_files() {
    use std::os::unix::ffi::OsStrExt as _;
    let (dir, made) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let state = State::at(dir.path().to_path_buf()).unwrap();
    let odd = Path::new(std::ffi::OsStr::from_bytes(b"sets/names/a\n\xff%41.jpg"));
    fs::create_dir_all(made.path().join("sets/names")).unwrap();
    fs::write(made.path().join(odd), b"photo").unwrap();
    fs::write(made.path().join("manifest.json"), b"{}").unwrap();
    let corpus = state.path("corpus");
    fs::create_dir(&corpus).unwrap();
    let theirs = corpus.join("holiday.jpg");
    fs::write(&theirs, b"a person's").unwrap();

    let refused = place(&state, made.path(), &corpus).unwrap_err();
    assert_eq!(refused.reason, Reason::StateDir);
    assert!(state.clean().unwrap().is_empty());
    assert!(theirs.exists());

    fs::rename(&theirs, dir.path().join("holiday.jpg")).unwrap();
    place(&state, made.path(), &corpus).unwrap();
    assert!(corpus.join(odd).exists());
    // Again after a crash that left a part of it.
    fs::remove_file(corpus.join("manifest.json")).unwrap();
    place(&state, made.path(), &corpus).unwrap();
    assert_eq!(state.clean().unwrap().len(), 2);
    assert!(!corpus.join("sets").exists());
}

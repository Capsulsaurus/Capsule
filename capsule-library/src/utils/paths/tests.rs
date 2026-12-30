use super::*;

#[test]
fn tmp_path_appends_the_suffix_without_touching_the_extension() {
    // Not `set_extension`: a chain is `{uuid}.provenance.cbor`, and its temp file must be
    // `{uuid}.provenance.cbor.tmp`, never `{uuid}.provenance.tmp` — otherwise two different files for the
    // same asset would collide on one temp path.
    assert_eq!(
        tmp_path(Path::new("/a/b/c.cbor")),
        PathBuf::from("/a/b/c.cbor.tmp")
    );
}

#[test]
fn tmp_path_handles_a_path_with_no_extension() {
    assert_eq!(tmp_path(Path::new("/a/b/c")), PathBuf::from("/a/b/c.tmp"));
}

#[test]
fn a_durable_write_replaces_the_file_whole_and_leaves_no_temporary() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("account.cbor");
    write_durable(&path, b"a longer first version").unwrap();
    write_durable(&path, b"second").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"second");
    assert!(!tmp_path(&path).exists());
}

/// The old bytes are untouched until the new ones are complete.
#[test]
fn a_durable_write_that_cannot_stage_leaves_the_old_file() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("receipts.cbor");
    std::fs::write(&path, b"old").unwrap();
    std::fs::create_dir(tmp_path(&path)).unwrap();
    assert!(write_durable(&path, b"new").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"old");
}

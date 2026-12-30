use super::faults::{BROKEN, FULL, fail};
use super::*;

fn library() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join(".library")).unwrap();
    dir
}

/// A volume that takes the trial is not at fault, and nothing of the trial stays.
#[test]
fn a_volume_is_tried_by_a_write() {
    let dir = library();
    assert_eq!(trouble(dir.path()), None);
    let left = fs::read_dir(dir.path().join(".library")).unwrap().count();
    assert_eq!(left, 0);
    for (code, found) in [(FULL, Trouble::Full), (BROKEN, Trouble::Gone)] {
        fail(dir.path(), code, 0);
        assert_eq!(trouble(dir.path()), Some(found));
    }
}

/// The folder a volume was mounted on is empty once it is gone, and is not written to.
#[test]
fn an_empty_mount_point_is_a_library_that_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(trouble(dir.path()), Some(Trouble::Gone));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn a_refused_permission_says_nothing_of_the_volume() {
    assert_eq!(of(&ErrorKind::PermissionDenied.into()), None);
}

#[test]
fn a_full_volume_is_known_by_what_is_left_of_its_error() {
    let system = format!("write a.cbor: {}", io::Error::from_raw_os_error(FULL));
    let sqlite = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL);
    let sqlite = rusqlite::Error::SqliteFailure(sqlite, Some("database or disk is full".into()));
    assert!(says_full(&system) && says_full(&sqlite.to_string()));
    assert!(!says_full(
        &io::Error::from_raw_os_error(BROKEN).to_string()
    ));
}

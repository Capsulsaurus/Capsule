use tempfile::TempDir;

use super::*;
use crate::sidecar_io::read_library_version;

#[test]
fn test_init_creates_skeleton_dirs() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("mylib");

    let lib = init_library(&root, "My Library").expect("init should succeed");

    for dir in SKELETON_DIRS {
        assert!(root.join(dir).is_dir(), "missing skeleton dir: {dir}");
    }

    // version.cbor is readable
    let ver = read_library_version(&root.join(".library/version.cbor")).unwrap();
    assert_eq!(ver.version, CURRENT_LIBRARY_VERSION);

    // SQLite has the correct schema version
    assert_eq!(
        lib.db.schema_version().unwrap(),
        crate::db::schema::SCHEMA_VERSION
    );

    // Config has the correct library name
    assert_eq!(lib.config().library_name, "My Library");

    // Lock file exists
    assert!(root.join(".library/lock").exists());
}

#[test]
fn test_init_fails_on_nonempty_dir() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("existing_file.txt"), b"hi").unwrap();

    let result = init_library(tmp.path(), "test");
    assert!(
        matches!(result, Err(LibraryError::DirectoryNotEmpty)),
        "expected DirectoryNotEmpty"
    );
}

#[test]
fn test_init_on_nonexistent_dir() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("a/b/c");

    let lib = init_library(&root, "Deep").expect("should create nested dirs");
    assert!(root.join("media").is_dir());
    drop(lib); // releases lock
}

#[test]
fn test_init_lock_released_on_drop() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");
    {
        let _lib = init_library(&root, "test").unwrap();
        assert!(root.join(".library/lock").exists());
    }
    crate::library::lock::LibraryLock::try_acquire(&root).expect("released on drop");
}

/// An initialiser that found no root, and by the time it goes on finds what another made there.
fn lose(root: &Path) -> Result<Library, LibraryError> {
    let made = root.with_extension("made");
    fs::rename(root, &made).unwrap();
    init_with(root, "loser", |root| {
        fs::rename(&made, root).unwrap();
        make_skeleton(root)
    })
}

/// A failure before the lock is held proves nothing about whose directory it is.
#[test]
fn a_failure_before_the_lock_is_held_removes_nothing() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");
    let failed = init_with(&root, "loser", |root| {
        init_library(root, "winner")?.close()?;
        Err(LibraryError::Io(std::io::Error::other("a full disk")))
    });
    assert!(matches!(failed, Err(LibraryError::Io(_))));
    let library = crate::library::open_library(&root).unwrap();
    assert_eq!(library.config().library_name, "winner");
}

/// One after it is this call's own, and leaves nothing half made.
#[test]
fn a_failure_under_the_lock_removes_what_was_made() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");
    let failed = init_with(&root, "unlucky", |root| {
        make_skeleton(root)?;
        // Where the database goes.
        fs::create_dir(root.join("index/library.sqlite")).map_err(LibraryError::Io)
    });
    assert!(matches!(failed, Err(LibraryError::Db(_))));
    assert!(!root.exists());
}

/// Two processes creating one library: the one that finds it made, or being made, leaves it be.
#[test]
fn losing_the_race_to_create_a_library_leaves_the_winners_alone() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");
    let winner = init_library(&root, "winner").unwrap();
    assert!(matches!(lose(&root), Err(LibraryError::Locked { .. })));
    winner.close().unwrap();
    assert!(matches!(lose(&root), Err(LibraryError::AlreadyExists(_))));
    let library = crate::library::open_library(&root).unwrap();
    assert_eq!(library.config().library_name, "winner");
}

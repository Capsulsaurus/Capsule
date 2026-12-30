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
    init_with(root, "loser", Filesystem::Unidentified, |root| {
        fs::rename(&made, root).unwrap();
        make_skeleton(root)
    })
}

/// A failure before the lock is held proves nothing about whose directory it is.
#[test]
fn a_failure_before_the_lock_is_held_removes_nothing() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");
    let failed = init_with(&root, "loser", Filesystem::Unidentified, |root| {
        init_library(root, "winner")?.close()?;
        Err(LibraryError::Io(std::io::Error::other("a full disk")))
    });
    assert!(matches!(failed, Err(LibraryError::Io(_))));
    let library = crate::library::open_library(&root).unwrap();
    assert_eq!(library.config().library_name, "winner");
}

/// An `init` that fails once it holds the lock, after `meanwhile` was done to its folders.
#[cfg(unix)]
fn fail_under_the_lock(root: &Path, meanwhile: impl FnOnce()) {
    use std::os::unix::fs::PermissionsExt as _;

    let failed = init_with(root, "unlucky", Filesystem::Unidentified, |root| {
        make_skeleton(root)?;
        meanwhile();
        // Where the database goes, and no file can be made.
        let sealed = fs::Permissions::from_mode(0o555);
        fs::set_permissions(root.join("index"), sealed).map_err(LibraryError::Io)
    });
    assert!(matches!(failed, Err(LibraryError::Db(_))));
}

/// One after it is this call's own, and leaves nothing half made.
#[cfg(unix)]
#[test]
fn a_failure_under_the_lock_removes_what_was_made() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");
    fail_under_the_lock(&root, || {});
    assert!(!root.exists());
}

#[cfg(unix)]
#[test]
fn a_failure_under_the_lock_leaves_what_another_program_put_there() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");
    let others = ["notes.txt", "media/holiday.jpg", ".library/other"];
    fail_under_the_lock(&root, || {
        for other in others {
            fs::write(root.join(other), b"kept").unwrap();
        }
    });
    for other in others {
        assert_eq!(fs::read(root.join(other)).unwrap(), b"kept", "{other}");
    }
    assert!(!root.join("index").exists());
    assert!(!root.join(".library/lock").exists());
}

/// Nor is a file with the catalog's name, which this call did not make.
#[test]
fn a_catalog_that_came_in_meanwhile_is_left() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");
    let failed = init_with(&root, "late", Filesystem::Unidentified, |root| {
        make_skeleton(root)?;
        fs::write(root.join("index/library.sqlite"), b"my notes").map_err(LibraryError::Io)
    });
    assert!(matches!(failed, Err(LibraryError::DirectoryNotEmpty)));
    let notes = fs::read(root.join("index/library.sqlite")).unwrap();
    assert_eq!(notes, b"my notes");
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

/// Refused before anything is written, and whether or not the root is there.
#[test]
fn a_library_is_not_created_on_a_network_filesystem() {
    let tmp = TempDir::new().unwrap();
    let absent = tmp.path().join("lib");
    for root in [absent.as_path(), tmp.path()] {
        let refused = init_with(
            root,
            "remote",
            Filesystem::Network("cifs".to_owned()),
            make_skeleton,
        );
        let Err(error @ LibraryError::NetworkFilesystem { .. }) = refused else {
            panic!("expected NetworkFilesystem");
        };
        let message = error.to_string();
        assert!(message.contains(&root.display().to_string()), "{message}");
        assert!(message.contains("network filesystem (cifs)"), "{message}");
    }
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
}

#[test]
fn a_library_is_created_on_any_other_filesystem_and_on_one_nobody_identified() {
    let tmp = TempDir::new().unwrap();
    for (name, filesystem) in [
        ("local", Filesystem::Other("ext4".to_owned())),
        ("unknown", Filesystem::Unidentified),
    ] {
        init_with(&tmp.path().join(name), name, filesystem, make_skeleton)
            .expect("nothing says this is a network filesystem");
    }
}

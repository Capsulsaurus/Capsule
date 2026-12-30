use tempfile::TempDir;

use super::*;
use crate::library::init::init_library;
use crate::test_warnings::warnings_of;

#[test]
fn test_open_initialized_library() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");

    // Init, then close to release the lock.
    let lib = init_library(&root, "Test").unwrap();
    let name = lib.config().library_name.clone();
    lib.close().unwrap();

    // Open
    let lib2 = open_library(&root).expect("open should succeed");
    assert_eq!(lib2.config().library_name, name);
}

#[test]
fn a_library_that_lost_its_version_file_is_refused() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");

    // Something no unfinished library has.
    init_library(&root, "T").unwrap().close().unwrap();
    std::fs::write(root.join(".library/account.cbor"), b"keys").unwrap();
    std::fs::remove_file(root.join(".library/version.cbor")).unwrap();

    let result = open_library(&root);
    assert!(
        matches!(result, Err(LibraryError::VersionMissing(_))),
        "expected VersionMissing"
    );
}

#[test]
fn test_open_updates_last_opened_at() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");

    let lib = init_library(&root, "T").unwrap();
    let t0 = lib.config().last_opened_at;
    lib.close().unwrap();

    let lib2 = open_library_at(
        &root,
        t0 + 5,
        &Filesystem::Unidentified,
        IndexFolder::Needed,
    )
    .unwrap();
    assert_eq!(lib2.config().last_opened_at, t0 + 5);
    let written = read_library_config(&root.join(".library/config.cbor")).unwrap();
    assert_eq!(written.last_opened_at, t0 + 5, "on disk too");
}

#[test]
fn test_open_lock_released_on_drop() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");

    let lib = init_library(&root, "T").unwrap();
    lib.close().unwrap();

    {
        let _lib2 = open_library(&root).unwrap();
    }
    crate::library::lock::LibraryLock::try_acquire(&root).expect("released on drop");
}

/// **Newer-catalog refusal.** A catalog stamped by a newer build is refused with a typed
/// error naming both versions — never downgraded, never opened, and never flattened into
/// the generic `Db` arm a client can only print. The file is left byte-for-byte untouched
/// and the lock is released, so the user's *current* build can still open it after an
/// update.
#[test]
fn test_open_refuses_a_catalog_newer_than_this_build_untouched() {
    use crate::db::schema::SCHEMA_VERSION;

    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");
    init_library(&root, "T").unwrap().close().unwrap();

    let db_path = root.join("index/library.sqlite");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(&format!("PRAGMA user_version = {};", SCHEMA_VERSION + 1))
            .unwrap();
    }
    let before = std::fs::read(&db_path).unwrap();

    match open_library(&root) {
        Err(LibraryError::CatalogTooNew { found, supported }) => {
            assert_eq!(found, SCHEMA_VERSION + 1);
            assert_eq!(supported, SCHEMA_VERSION);
        }
        Err(other) => panic!("expected CatalogTooNew, got {other:?}"),
        Ok(_) => panic!("a too-new catalog must not open"),
    }
    assert_eq!(
        std::fs::read(&db_path).unwrap(),
        before,
        "a refused catalog must not be written to"
    );
    crate::library::lock::LibraryLock::try_acquire(&root)
        .expect("the lock is released on a refused open");
    // And the same library opens fine once the stamp is back within range.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))
            .unwrap();
    }
    assert!(open_library(&root).is_ok());
}

/// A library that is already on a network filesystem still opens, and the log says what is wrong.
#[test]
fn only_a_library_on_a_network_filesystem_opens_with_a_warning() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");
    init_library(&root, "T").unwrap().close().unwrap();

    let warnings_on = |filesystem: Filesystem| {
        warnings_of(|| {
            open_library_at(&root, now_secs(), &filesystem, IndexFolder::Needed)
                .expect("it opens")
                .close()
                .unwrap();
        })
        .1
    };

    let said = warnings_on(Filesystem::Network("nfs4".to_owned()));
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("network filesystem"), "{said:?}");
    assert!(said[0].contains("nfs4"), "{said:?}");
    for quiet in [
        Filesystem::Other("ext4".to_owned()),
        Filesystem::Unidentified,
    ] {
        assert_eq!(warnings_on(quiet), Vec::<String>::new());
    }
}

fn config_of(root: &Path) -> std::path::PathBuf {
    root.join(".library/config.cbor")
}

/// A library in use, so that nothing takes it for an unfinished one.
fn used_library(tmp: &TempDir) -> std::path::PathBuf {
    let root = tmp.path().join("lib");
    init_library(&root, "T").unwrap().close().unwrap();
    std::fs::write(root.join(".library/account.cbor"), b"keys").unwrap();
    root
}

#[test]
fn a_library_without_its_config_says_so_and_opens_once_it_is_written_again() {
    let tmp = TempDir::new().unwrap();
    let root = used_library(&tmp);
    let lost: [(&str, Option<&[u8]>); 3] = [
        ("is missing", None),
        ("is empty", Some(b"")),
        ("is damaged", Some(&[0; 40])),
    ];
    for (why, left) in lost {
        std::fs::remove_file(config_of(&root)).unwrap();
        if let Some(bytes) = left {
            std::fs::write(config_of(&root), bytes).unwrap();
        }
        let Err(refused) = open_library(&root) else {
            panic!("{why}: it opened");
        };
        assert!(
            matches!(refused, LibraryError::ConfigUnreadable { .. }),
            "{why}: {refused:?}"
        );
        assert!(refused.to_string().contains(why), "{refused}");
        assert_eq!(std::fs::read(config_of(&root)).ok().as_deref(), left);

        repair_config(&root, "Found again").unwrap();
        let library = open_library(&root).unwrap();
        assert_eq!(library.config().library_name, "Found again");
    }
}

#[test]
fn a_sound_config_and_a_newer_one_are_left_alone() {
    let tmp = TempDir::new().unwrap();
    let root = used_library(&tmp);
    let sound = std::fs::read(config_of(&root)).unwrap();
    assert!(matches!(
        repair_config(&root, "Other"),
        Err(LibraryError::ConfigSound(_))
    ));
    assert_eq!(std::fs::read(config_of(&root)).unwrap(), sound);

    let mut newer = read_library_config(&config_of(&root)).unwrap();
    newer.schema_version = 9;
    write_library_config(&config_of(&root), &newer).unwrap();
    let newer = std::fs::read(config_of(&root)).unwrap();
    let catalog = std::fs::read(root.join("index/library.sqlite")).unwrap();
    assert!(matches!(
        open_library(&root),
        Err(LibraryError::ConfigTooNew { found: 9, .. })
    ));
    assert!(matches!(
        repair_config(&root, "Other"),
        Err(LibraryError::ConfigTooNew { found: 9, .. })
    ));
    assert_eq!(std::fs::read(config_of(&root)).unwrap(), newer);
    assert_eq!(
        std::fs::read(root.join("index/library.sqlite")).unwrap(),
        catalog
    );
}

#[test]
fn opening_keeps_the_config_entries_it_does_not_know() {
    let tmp = TempDir::new().unwrap();
    let root = used_library(&tmp);
    let mut config = read_library_config(&config_of(&root)).unwrap();
    config.unknown = vec![("colour".into(), "blue".into())];
    write_library_config(&config_of(&root), &config).unwrap();

    open_library(&root).unwrap().close().unwrap();

    let after = read_library_config(&config_of(&root)).unwrap();
    assert_eq!(after.unknown, config.unknown);
}

#[test]
fn a_folder_without_a_library_is_told_to_have_none() {
    let tmp = TempDir::new().unwrap();
    for root in [tmp.path().to_path_buf(), tmp.path().join("nowhere")] {
        assert!(matches!(
            open_library(&root),
            Err(LibraryError::NoLibrary(_))
        ));
        assert!(matches!(
            repair_config(&root, "None"),
            Err(LibraryError::NoLibrary(_))
        ));
    }
}

/// Only a rebuild makes the index folder, and only in a library it may open: a refused one and a
/// locked one stay as they are.
#[test]
fn only_a_rebuild_of_a_library_it_may_open_makes_the_index_folder() {
    let tmp = TempDir::new().unwrap();
    let root = used_library(&tmp);
    let index = root.join(INDEX_DIR);
    std::fs::remove_dir_all(&index).unwrap();

    assert!(matches!(
        open_library(&root),
        Err(LibraryError::IndexMissing(_))
    ));
    let version = root.join(".library/version.cbor");
    let sound = std::fs::read(&version).unwrap();
    std::fs::write(&version, b"torn").unwrap();
    assert!(matches!(
        open_library_to_rebuild(&root),
        Err(LibraryError::CorruptVersion(_))
    ));
    std::fs::write(&version, sound).unwrap();
    let lock = LibraryLock::try_acquire(&root).unwrap();
    assert!(matches!(
        open_library_to_rebuild(&root),
        Err(LibraryError::Locked { .. })
    ));
    assert!(!index.exists());
    drop(lock);
    drop(open_library_to_rebuild(&root).unwrap());
    assert!(open_library(&root).is_ok());
}

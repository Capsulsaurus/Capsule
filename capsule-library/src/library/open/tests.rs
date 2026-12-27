use tempfile::TempDir;

use super::*;
use crate::library::init::init_library;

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
fn test_open_missing_version_returns_corrupt() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");

    // Create minimal dir structure but no version.cbor
    std::fs::create_dir_all(root.join(".library")).unwrap();

    let result = open_library(&root);
    assert!(
        matches!(result, Err(LibraryError::CorruptVersion(_))),
        "expected CorruptVersion"
    );
}

#[test]
fn test_open_updates_last_opened_at() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");

    let lib = init_library(&root, "T").unwrap();
    let t0 = lib.config().last_opened_at;
    lib.close().unwrap();

    let lib2 = open_library_at(&root, t0 + 5, &Filesystem::Unidentified).unwrap();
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

/// Keeps the text of every warning.
#[derive(Clone, Default)]
struct Warnings(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        use std::fmt::Write as _;

        struct Text(String);
        impl tracing::field::Visit for Text {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                write!(self.0, "{field}={value:?} ").unwrap();
            }
        }
        let mut text = Text(String::new());
        event.record(&mut text);
        self.0.lock().unwrap().push(text.0);
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

/// A library that is already on a network filesystem still opens, and the log says what is wrong.
#[test]
fn only_a_library_on_a_network_filesystem_opens_with_a_warning() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");
    init_library(&root, "T").unwrap().close().unwrap();

    let warnings_on = |filesystem: Filesystem| {
        let warnings = Warnings::default();
        tracing::subscriber::with_default(warnings.clone(), || {
            open_library_at(&root, now_secs(), &filesystem)
                .expect("it opens")
                .close()
                .unwrap();
        });
        std::mem::take(&mut *warnings.0.lock().unwrap())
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

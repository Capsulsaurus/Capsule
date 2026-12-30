use tempfile::TempDir;

use super::*;
use crate::library::error::LibraryError;
use crate::library::{init_library, open_library};

/// Every file and folder under `root`, but for what SQLite keeps only while the catalog is open.
fn made_by_init(root: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(root)
        .min_depth(1)
        .sort_by_file_name()
        .into_iter()
        .map(|entry| entry.unwrap().into_path())
        .collect()
}

fn library(tmp: &TempDir) -> PathBuf {
    let root = tmp.path().join("lib");
    init_library(&root, "First").unwrap().close().unwrap();
    root
}

fn finishes(root: &Path, left: &str) {
    assert_eq!(Remains::at(root).unwrap(), Remains::Unfinished, "{left}");
    let Err(refused) = open_library(root) else {
        panic!("{left}: it opened");
    };
    let is_told = if root.join(".library").is_dir() {
        matches!(refused, LibraryError::Unfinished(_))
    } else {
        matches!(refused, LibraryError::NoLibrary(_))
    };
    assert!(is_told, "{left}: {refused:?}");
    init_library(root, "Second")
        .unwrap_or_else(|error| panic!("{left}: {error}"))
        .close()
        .unwrap();
    let opened = open_library(root).unwrap();
    assert_eq!(opened.config().library_name, "Second", "{left}");
}

/// A cut can leave any of the files out, or empty, or half written under its temporary name.
#[test]
fn whatever_a_cut_leaves_of_a_new_library_is_finished() {
    let whole = TempDir::new().unwrap();
    let made = made_by_init(&library(&whole));
    assert!(made.iter().any(|path| path.ends_with("version.cbor")));
    for lost in &made {
        let name = lost.strip_prefix(whole.path().join("lib")).unwrap();
        if name.ends_with("version.cbor") {
            continue;
        }
        for emptied in [false, true] {
            let tmp = TempDir::new().unwrap();
            let root = library(&tmp);
            fs::remove_file(root.join(".library/version.cbor")).unwrap();
            fs::write(root.join(".library/version.cbor.tmp"), b"").unwrap();
            let path = root.join(name);
            if path.is_dir() {
                fs::remove_dir_all(&path).unwrap();
            } else if emptied {
                fs::write(&path, b"").unwrap();
            } else {
                fs::remove_file(&path).unwrap();
            }
            finishes(&root, &format!("{} emptied={emptied}", name.display()));
        }
    }
}

/// Earlier builds wrote the version before the config.
#[test]
fn a_new_library_with_a_version_and_no_config_is_finished() {
    let tmp = TempDir::new().unwrap();
    let root = library(&tmp);
    fs::remove_file(root.join(".library/config.cbor")).unwrap();
    finishes(&root, "no config");
}

#[test]
fn a_catalog_of_zeros_is_made_again() {
    let tmp = TempDir::new().unwrap();
    let root = library(&tmp);
    fs::remove_file(root.join(".library/version.cbor")).unwrap();
    fs::write(root.join("index/library.sqlite"), [0; 8192]).unwrap();
    finishes(&root, "zeros");
}

/// Anything that `init` does not write keeps the folder from being taken for its own.
#[test]
fn a_folder_with_anything_else_in_it_is_left_alone() {
    let others = [
        "media/2024/2024-01/0190.jpg",
        "media/notes.txt",
        "index/other",
        ".library/account.cbor",
        ".library/account.cbor.tmp",
        ".library/albums.cbor",
        ".library/device_signer.cbor",
        ".library/imports/0190.cborl",
        ".library/quarantine/x/reason.cbor",
        "holiday.jpg",
    ];
    for other in others {
        for lost in ["version.cbor", "config.cbor"] {
            let tmp = TempDir::new().unwrap();
            let root = library(&tmp);
            let path = root.join(other);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"kept").unwrap();
            fs::remove_file(root.join(".library").join(lost)).unwrap();
            let before = made_by_init(&root);

            assert!(!is_unfinished(&root), "{other}");
            let Err(refused) = init_library(&root, "Second") else {
                panic!("{other}: it was taken for an unfinished library");
            };
            let is_told = match lost {
                "version.cbor" => matches!(refused, LibraryError::DirectoryNotEmpty { .. }),
                _ => matches!(refused, LibraryError::AlreadyExists(_)),
            };
            assert!(is_told, "{other}: {refused:?}");
            assert!(!matches!(
                open_library(&root),
                Err(LibraryError::Unfinished(_))
            ));
            assert_eq!(fs::read(&path).unwrap(), b"kept");
            assert_eq!(made_by_init(&root), before, "{other}");
        }
    }
}

/// The photos may be on a disk that is not there now.
#[test]
fn a_catalog_that_lists_a_photo_is_not_an_unfinished_librarys() {
    let tmp = TempDir::new().unwrap();
    let root = library(&tmp);
    let catalog = root.join("index/library.sqlite");
    Connection::open(&catalog)
        .unwrap()
        .execute(
            "INSERT INTO assets (uuid, asset_type, import_timestamp, hash_sha256) \
             VALUES ('one', 'photo', 0, '')",
            [],
        )
        .unwrap();
    fs::remove_file(root.join(".library/version.cbor")).unwrap();
    assert_eq!(Remains::at(&root).unwrap(), Remains::Foreign(catalog));
}

#[test]
fn a_whole_library_and_one_of_another_version_are_libraries() {
    let tmp = TempDir::new().unwrap();
    let root = library(&tmp);
    assert_eq!(Remains::at(&root).unwrap(), Remains::Library);
    let newer = capsule_core::sidecar::LibraryVersionCbor {
        version: CURRENT_LIBRARY_VERSION + 1,
    };
    let version = root.join(".library/version.cbor");
    crate::sidecar_io::write_library_version(&version, &newer).unwrap();
    fs::remove_file(root.join(".library/config.cbor")).unwrap();
    assert_eq!(Remains::at(&root).unwrap(), Remains::Library);
    assert_eq!(
        Remains::at(&tmp.path().join("nowhere")).unwrap(),
        Remains::Nothing
    );
}

/// Every file at `root` with its bytes.
fn bytes_at(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let files = made_by_init(root).into_iter().filter(|path| path.is_file());
    files
        .map(|path| (path.clone(), fs::read(path).unwrap()))
        .collect()
}

/// `init` refuses `root` because of `found`, and changes no byte of it.
fn is_left_alone(root: &Path, found: &str, what: &str) {
    let before = bytes_at(root);
    let found = root.join(found);
    assert_eq!(
        Remains::at(root).unwrap(),
        Remains::Foreign(found),
        "{what}"
    );
    let refused = init_library(root, "Second").err();
    assert!(
        matches!(refused, Some(LibraryError::DirectoryNotEmpty { .. })),
        "{what}: {refused:?}"
    );
    assert_eq!(bytes_at(root), before, "{what}");
}

/// The bytes of a database that `write` filled, in the journal mode of most programs.
fn database(write: &str) -> Vec<u8> {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("other.sqlite");
    let database = Connection::open(&path).unwrap();
    database.execute_batch(write).unwrap();
    drop(database);
    fs::read(path).unwrap()
}

#[test]
fn a_catalog_that_is_not_proven_to_be_new_is_left_alone() {
    let whole = TempDir::new().unwrap();
    let new = fs::read(library(&whole).join("index/library.sqlite")).unwrap();
    let mut damaged = new.clone();
    damaged[..64].fill(0xFF);
    let cut = new[..new.len() / 2].to_vec();
    let others = [
        ("a text", b"my notes".to_vec()),
        ("another program's", database("CREATE TABLE notes (text)")),
        (
            "one with a table called as Capsule's",
            database("CREATE TABLE assets (uuid TEXT)"),
        ),
        (
            "a stamped one without a table",
            database("PRAGMA user_version = 9999"),
        ),
        ("a damaged one", damaged),
        ("half of one", cut),
    ];
    for (what, bytes) in others {
        // By itself in the folder, and in what an `init` left.
        for lost in ["version.cbor", ""] {
            let tmp = TempDir::new().unwrap();
            let root = library(&tmp);
            fs::remove_file(root.join(".library/version.cbor")).unwrap();
            if lost.is_empty() {
                fs::remove_dir_all(root.join(".library")).unwrap();
                fs::remove_dir_all(root.join("media")).unwrap();
            }
            fs::write(root.join("index/library.sqlite"), &bytes).unwrap();
            is_left_alone(&root, "index/library.sqlite", what);
        }
    }
}

/// The catalog of a library that has photos, damaged, and with its photos only in the log.
#[test]
fn the_catalog_of_a_used_library_is_left_alone() {
    let tmp = TempDir::new().unwrap();
    let root = library(&tmp);
    let catalog = root.join("index/library.sqlite");
    let used = Connection::open(&catalog).unwrap();
    used.execute(
        "INSERT INTO assets (uuid, asset_type, import_timestamp, hash_sha256) \
         VALUES ('one', 'photo', 0, '')",
        [],
    )
    .unwrap();
    // While it is open, the photo is in the log alone.
    let copied = tmp.path().join("copied");
    fs::create_dir_all(copied.join("index")).unwrap();
    for file in ["library.sqlite", "library.sqlite-wal"] {
        fs::copy(
            root.join("index").join(file),
            copied.join("index").join(file),
        )
        .unwrap();
    }
    is_left_alone(&copied, "index/library.sqlite", "a photo in the log");
    fs::write(copied.join("index/library.sqlite"), b"").unwrap();
    is_left_alone(
        &copied,
        "index/library.sqlite",
        "a log with its catalog blank",
    );

    fs::copy(&catalog, copied.join("index/library.sqlite")).unwrap();
    let log = copied.join("index/library.sqlite-wal");
    let sound = fs::read(&log).unwrap();
    // In the header of the log, and in its first page.
    for at in [16, 100] {
        let mut bytes = sound.clone();
        bytes[at] ^= 0xFF;
        fs::write(&log, bytes).unwrap();
        is_left_alone(&copied, "index/library.sqlite", "a damaged log");
    }

    drop(used);
    fs::remove_file(root.join(".library/version.cbor")).unwrap();
    is_left_alone(&root, "index/library.sqlite", "one that lists a photo");
    let mut bytes = fs::read(&catalog).unwrap();
    bytes[..64].fill(0);
    fs::write(&catalog, bytes).unwrap();
    is_left_alone(&root, "index/library.sqlite", "a damaged one");
}

#[test]
fn a_file_with_the_name_of_a_log_is_left_alone() {
    for name in ["-wal", "-shm", "-journal"] {
        let tmp = TempDir::new().unwrap();
        let root = library(&tmp);
        fs::remove_file(root.join(".library/version.cbor")).unwrap();
        let path = root.join(format!("index/library.sqlite{name}"));
        fs::write(path, b"my notes").unwrap();
        is_left_alone(&root, "index/library.sqlite", name);
    }
}

/// What a kill leaves before the first page of the catalog is written, as seen of the real binary.
#[test]
fn a_catalog_with_only_the_header_of_its_journal_is_finished() {
    let mut journal = vec![0; 512];
    journal[12..16].fill(0xA5);
    journal[20..28].copy_from_slice(&[0, 0, 2, 0, 0, 0, 16, 0]);
    let begun = [0xD9, 0xD5, 0x05, 0xF9, 0x20, 0xA1, 0x63, 0xD7];
    for magic in [[0; 8], begun] {
        journal[..8].copy_from_slice(&magic);
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("lib");
        fs::create_dir_all(root.join("index")).unwrap();
        fs::create_dir_all(root.join(".library")).unwrap();
        fs::write(root.join("index/library.sqlite"), b"").unwrap();
        fs::write(root.join("index/library.sqlite-journal"), &journal).unwrap();
        finishes(&root, "only the header of the journal");

        // The journal of a catalog that had 7 pages.
        let mut other = journal.clone();
        other[19] = 7;
        fs::remove_file(root.join(".library/version.cbor")).unwrap();
        fs::write(root.join("index/library.sqlite"), b"").unwrap();
        fs::write(root.join("index/library.sqlite-journal"), &other).unwrap();
        is_left_alone(&root, "index/library.sqlite", "a journal of a used one");
    }
}

/// What a kill leaves as the catalog is first opened with a log, as seen of the real binary.
#[test]
fn a_catalog_whose_shared_memory_was_only_begun_is_finished() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");
    fs::create_dir_all(root.join("index")).unwrap();
    fs::create_dir_all(root.join(".library")).unwrap();
    let empty = database("PRAGMA journal_mode = WAL");
    fs::write(root.join("index/library.sqlite"), empty).unwrap();
    fs::write(root.join("index/library.sqlite-wal"), b"").unwrap();
    fs::write(root.join("index/library.sqlite-shm"), [0; 3]).unwrap();
    finishes(&root, "the shared memory begun");
}

/// A power cut can keep the log of a new catalog and not the catalog.
#[test]
fn a_new_catalog_with_only_its_log_is_finished() {
    let tmp = TempDir::new().unwrap();
    let making = tmp.path().join("making");
    let held = init_library(&making, "First").unwrap();
    for blank in [Vec::new(), vec![0; 4096]] {
        let root = tmp.path().join(format!("blank-{}", blank.len()));
        fs::create_dir_all(root.join("index")).unwrap();
        fs::create_dir_all(root.join(".library")).unwrap();
        let log = "index/library.sqlite-wal";
        fs::copy(making.join(log), root.join(log)).unwrap();
        fs::write(root.join("index/library.sqlite"), &blank).unwrap();
        finishes(&root, "only the log");
    }
    drop(held);
}

/// The tables are made one after another, so a cut can leave the first of them.
#[test]
fn a_catalog_with_a_part_of_its_tables_is_finished() {
    let tmp = TempDir::new().unwrap();
    let root = library(&tmp);
    fs::remove_file(root.join(".library/version.cbor")).unwrap();
    let catalog = Connection::open(root.join("index/library.sqlite")).unwrap();
    let last = "SELECT name FROM sqlite_master WHERE name = 'search_recent'";
    let last: String = catalog.query_row(last, [], |row| row.get(0)).unwrap();
    catalog
        .execute_batch(&format!("DROP TABLE {last}; PRAGMA user_version = 0"))
        .unwrap();
    drop(catalog);
    finishes(&root, "a part of the tables");
}

/// `init` puts these in place whole, so one that is neither whole nor blank is not its work.
#[test]
fn a_version_or_a_config_that_does_not_read_is_left_alone() {
    for name in ["version.cbor", "config.cbor"] {
        let tmp = TempDir::new().unwrap();
        let root = library(&tmp);
        fs::remove_file(root.join(".library/version.cbor")).unwrap();
        fs::write(root.join(".library").join(name), b"torn").unwrap();
        is_left_alone(&root, &format!(".library/{name}"), name);
    }
}

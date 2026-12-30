use tempfile::TempDir;

use super::*;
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

use std::path::PathBuf;

use tempfile::TempDir;

use super::*;
use crate::library::{init_library, open_library};

/// Every path under `root`, with the bytes of each file.
fn content(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    walkdir::WalkDir::new(root)
        .sort_by_file_name()
        .into_iter()
        .map(|entry| entry.unwrap().into_path())
        .map(|path| (path.clone(), fs::read(path).ok()))
        .collect()
}

/// A new library without its version file, in `tmp`.
fn cut_off(tmp: &TempDir) -> PathBuf {
    let root = tmp.path().join("lib");
    init_library(&root, "First").unwrap().close().unwrap();
    fs::remove_file(root.join(".library/version.cbor")).unwrap();
    root
}

/// What `init` and an open say of `root`. Neither changes a byte.
fn refusals(root: &Path) -> [LibraryError; 2] {
    let before = content(root);
    let refused = [init_library(root, "Second"), open_library(root)].map(|made| match made {
        Ok(_) => panic!("a library was made or opened"),
        Err(refused) => refused,
    });
    assert_eq!(content(root), before);
    refused
}

/// A cut can leave any of the files out, or empty.
#[test]
fn whatever_a_cut_leaves_of_a_new_library_is_explained_and_left_alone() {
    let whole = TempDir::new().unwrap();
    let made = content(&cut_off(&whole));
    for (lost, bytes) in &made[1..] {
        // The lock is there before any other file.
        if lost.ends_with(".library") || lost.ends_with("lock") {
            continue;
        }
        for is_emptied in [false, true] {
            let tmp = TempDir::new().unwrap();
            let root = cut_off(&tmp);
            let path = root.join(lost.strip_prefix(&made[0].0).unwrap());
            if bytes.is_none() {
                fs::remove_dir_all(&path).unwrap();
            } else if is_emptied {
                fs::write(&path, b"").unwrap();
            } else {
                fs::remove_file(&path).unwrap();
            }
            for refused in refusals(&root) {
                assert!(
                    matches!(refused, LibraryError::Unfinished(_)),
                    "{}: {refused:?}",
                    path.display()
                );
            }
            fs::remove_dir_all(&root).unwrap();
            init_library(&root, "Second").unwrap().close().unwrap();
        }
    }
}

/// Nobody is told to remove a folder that holds a photo, a key, or anything else.
#[test]
fn a_folder_that_holds_more_is_not_to_be_removed() {
    for other in [
        "media/2024/2024-01/0190.jpg",
        "media/notes.txt",
        "index/other",
        ".library/account.cbor",
        ".library/albums.cbor",
        ".library/imports/0190.cborl",
        "holiday.jpg",
    ] {
        let tmp = TempDir::new().unwrap();
        let root = cut_off(&tmp);
        let path = root.join(other);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"kept").unwrap();
        for refused in refusals(&root) {
            assert!(
                matches!(refused, LibraryError::VersionMissing(_)),
                "{other}: {refused:?}"
            );
            assert!(refused.to_string().contains("Do not delete anything"));
        }
    }
}

/// It may be the index of a used library, or somebody's file: `init` takes the lock before it makes
/// the catalog.
#[test]
fn a_catalog_without_a_lock_is_not_of_a_cut_off_creation() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir(tmp.path().join("index")).unwrap();
    fs::write(tmp.path().join("index/library.sqlite"), b"my notes").unwrap();
    let [made, opened] = refusals(tmp.path());
    assert!(matches!(made, LibraryError::DirectoryNotEmpty), "{made:?}");
    assert!(matches!(opened, LibraryError::NoLibrary(_)), "{opened:?}");

    let tmp = TempDir::new().unwrap();
    let root = cut_off(&tmp);
    fs::remove_file(root.join(".library/lock")).unwrap();
    for refused in refusals(&root) {
        assert!(
            matches!(refused, LibraryError::VersionMissing(_)),
            "{refused:?}"
        );
    }
}

/// A cut before the lock leaves empty folders.
#[test]
fn folders_without_a_file_are_of_a_cut_off_creation() {
    let tmp = TempDir::new().unwrap();
    for folder in ["media", "index"] {
        fs::create_dir(tmp.path().join(folder)).unwrap();
        for refused in refusals(tmp.path()) {
            assert!(
                matches!(refused, LibraryError::Unfinished(_)),
                "{refused:?}"
            );
        }
    }
}

#[test]
fn a_folder_of_something_else_is_not_explained() {
    let tmp = TempDir::new().unwrap();
    assert!(explain(tmp.path()).is_none());
    assert!(explain(&tmp.path().join("nowhere")).is_none());
    fs::write(tmp.path().join("holiday.jpg"), b"kept").unwrap();
    assert!(explain(tmp.path()).is_none());
}

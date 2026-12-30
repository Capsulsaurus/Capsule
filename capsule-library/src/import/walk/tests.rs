use tempfile::TempDir;

use super::*;
use crate::import::steady::faults::{Op, fail, fail_from};

/// Enough for every attempt of one read.
const ALWAYS: u32 = 4;

/// What the walk of `source` tells, with each path below `source`.
fn told(source: &Path) -> Vec<(&'static str, String)> {
    let mut told = Vec::new();
    walk(
        source,
        |folder| !folder.ends_with(".git"),
        |met| {
            let (what, path) = match met {
                Met::Folder(path) => ("folder", path),
                Met::File(path) => ("file", path),
                Met::LinkedFolder(path) => ("link", path),
                Met::Unknown(path, _) => ("unknown", path),
                Met::UnreadFolder(path, _) => ("unread", path),
                Met::PassedFolder(path) => ("passed", path),
                Met::Other(path) => ("other", path),
            };
            let below = path.strip_prefix(source).unwrap();
            told.push((what, below.to_string_lossy().into_owned()));
        },
    )
    .unwrap();
    told
}

fn tree(files: &[&str]) -> TempDir {
    let dir = TempDir::new().unwrap();
    for file in files {
        let path = dir.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, file).unwrap();
    }
    dir
}

#[test]
fn a_walk_goes_by_name_and_passes_over_a_refused_folder() {
    let dir = tree(&["b.jpg", "a/2.jpg", "a/1.jpg", ".git/config"]);
    let expected = [
        ("folder", ""),
        ("passed", ".git"),
        ("folder", "a"),
        ("file", "a/1.jpg"),
        ("file", "a/2.jpg"),
        ("file", "b.jpg"),
    ];
    assert_eq!(told(dir.path()), expected.map(|(w, p)| (w, p.to_owned())));
}

/// A listing that is cut off is begun again, so that no file is told of twice or missed.
#[test]
fn a_folder_that_fails_for_a_moment_is_listed_whole() {
    let dir = tree(&["a/1.jpg", "a/2.jpg", "a/3.jpg"]);
    let whole = told(dir.path());
    fail_from(&dir.path().join("a"), Op::List, 2, ALWAYS - 1);
    assert_eq!(told(dir.path()), whole);
}

#[test]
fn a_folder_that_cannot_be_read_to_its_end_is_told_of_with_the_files_found() {
    let dir = tree(&["a/1.jpg", "a/2.jpg", "b.jpg"]);
    fail_from(&dir.path().join("a"), Op::List, 1, ALWAYS);
    let told = told(dir.path());
    let count = |wanted: &str| told.iter().filter(|(what, _)| *what == wanted).count();
    assert!(told.contains(&("unread", "a".to_owned())), "{told:?}");
    assert!(told.contains(&("file", "b.jpg".to_owned())), "{told:?}");
    assert_eq!(count("file"), 2, "one of the two in the folder: {told:?}");
}

#[cfg(unix)]
#[test]
fn a_link_that_leads_nowhere_is_told_of() {
    use std::os::unix::fs::symlink;
    let dir = tree(&["real/1.jpg"]);
    symlink("real", dir.path().join("folder")).unwrap();
    symlink("real/1.jpg", dir.path().join("photo.jpg")).unwrap();
    symlink("real/2.jpg", dir.path().join("lost.jpg")).unwrap();
    let told = told(dir.path());
    for expected in [
        ("link", "folder"),
        ("file", "photo.jpg"),
        ("unknown", "lost.jpg"),
    ] {
        assert!(
            told.contains(&(expected.0, expected.1.to_owned())),
            "{told:?}"
        );
    }
}

#[test]
fn a_walk_ends_when_its_source_is_gone() {
    let dir = tree(&["a/1.jpg", "b.jpg"]);
    fail(&dir.path().join("a"), Op::List, ALWAYS);
    let met = |met: Met| {
        // The first folder is listed after the source was looked at.
        if matches!(&met, Met::Folder(path) if path.ends_with("a")) {
            fail(dir.path(), Op::Stat, ALWAYS);
        }
    };
    let gone = walk(dir.path(), |_| true, met).unwrap_err();
    assert_eq!(
        gone,
        SourceGone(dir.path().to_path_buf(), Some(dir.path().join("a")))
    );
}

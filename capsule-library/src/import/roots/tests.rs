use std::fs;

use tempfile::TempDir;

use super::*;
use crate::import::steady::faults::{Op, fail};

#[test]
fn a_source_is_gone_when_it_cannot_be_found_or_another_file_system_is_there() {
    let dir = TempDir::new().unwrap();
    let source = dir.path().join("share");
    fs::create_dir(&source).unwrap();
    let photo = source.join("2019/photo.jpg");
    let mut roots = watch(&source);
    assert_eq!(gone(&roots, &photo), None, "only the photo is missing");

    fail(&source, Op::Stat, 4);
    assert_eq!(gone(&roots, &photo), Some(SourceGone(source.clone())));
    assert_eq!(gone(&roots, &photo), None, "the connection is back");

    // What an unmount leaves: the folder the share was mounted on.
    #[cfg(unix)]
    {
        roots[0].device = roots[0].device.map(|device| device + 1);
        assert_eq!(gone(&roots, &photo), Some(SourceGone(source.clone())));
        roots[0].device = roots[0].device.map(|device| device - 1);
    }

    fs::remove_dir(&source).unwrap();
    assert_eq!(gone(&roots, &photo), Some(SourceGone(source)));
    assert_eq!(gone(&roots, Path::new("/elsewhere/photo.jpg")), None);
}

/// A file that is named as a source and deleted is one missing file, and an archive that is
/// deleted takes every file in it along.
#[test]
fn a_file_is_watched_through_its_folder() {
    let dir = TempDir::new().unwrap();
    let archive = dir.path().join("part.zip");
    fs::write(&archive, b"zip").unwrap();
    let roots = watch(&archive);
    fs::remove_file(&archive).unwrap();
    assert_eq!(gone(&roots, &archive), None);
    assert_eq!(
        gone(&roots, &archive.join("photo.jpg")),
        Some(SourceGone(archive))
    );
}

#[test]
fn a_source_that_was_never_there_is_not_watched() {
    let dir = TempDir::new().unwrap();
    assert_eq!(watch(&dir.path().join("typo")), []);
}

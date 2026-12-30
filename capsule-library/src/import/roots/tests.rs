use std::fs;

use tempfile::TempDir;

use super::*;
use crate::import::steady::faults::{Op, break_disk, fail};
use crate::library::volume::faults::BROKEN;

fn missing() -> io::Error {
    ErrorKind::NotFound.into()
}

fn broken() -> io::Error {
    io::Error::from_raw_os_error(BROKEN)
}

#[test]
fn a_source_is_gone_when_it_cannot_be_found_or_another_file_system_is_there() {
    let dir = TempDir::new().unwrap();
    let source = dir.path().join("share");
    fs::create_dir(&source).unwrap();
    let photo = source.join("2019/photo.jpg");
    let mut roots = watch(&source);
    assert_eq!(
        gone(&roots, &photo, &missing()),
        None,
        "only the photo is missing"
    );

    fail(&source, Op::Stat, 4);
    assert_eq!(
        gone(&roots, &photo, &missing()),
        Some(SourceGone(source.clone()))
    );
    assert_eq!(
        gone(&roots, &photo, &missing()),
        None,
        "the connection is back"
    );

    // What an unmount leaves: the folder the share was mounted on.
    #[cfg(unix)]
    {
        roots[0].device = roots[0].device.map(|device| device + 1);
        assert_eq!(
            gone(&roots, &photo, &missing()),
            Some(SourceGone(source.clone()))
        );
        roots[0].device = roots[0].device.map(|device| device - 1);
    }

    fs::remove_dir(&source).unwrap();
    assert_eq!(gone(&roots, &photo, &missing()), Some(SourceGone(source)));
    assert_eq!(
        gone(&roots, Path::new("/elsewhere/photo.jpg"), &missing()),
        None
    );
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
    assert_eq!(gone(&roots, &archive, &missing()), None);
    assert_eq!(
        gone(&roots, &archive.join("photo.jpg"), &missing()),
        Some(SourceGone(archive))
    );
}

#[test]
fn a_source_that_was_never_there_is_not_watched() {
    let dir = TempDir::new().unwrap();
    assert_eq!(watch(&dir.path().join("typo")), []);
}

/// Files in several folders of a source, some of which hold damaged files.
fn disk() -> (TempDir, PathBuf, Vec<PathBuf>) {
    let dir = TempDir::new().unwrap();
    let source = dir.path().join("disk");
    let mut files = Vec::new();
    for folder in ["2018", "2019", "2020"] {
        fs::create_dir_all(source.join(folder)).unwrap();
        for name in ["a.jpg", "b.jpg", "c.jpg"] {
            let file = source.join(folder).join(name);
            fs::write(&file, b"photo").unwrap();
            files.push(file);
        }
    }
    (dir, source, files)
}

/// A disk that died can still be listed from memory. No other file of it reads, so it is gone.
#[test]
fn a_disk_that_reads_no_file_is_gone_though_its_folder_opens() {
    let (_dir, source, files) = disk();
    let roots = watch(&source);
    assert_eq!(gone(&roots, &files[0], &broken()), None);
    break_disk(&source);
    assert!(fs::read_dir(&source).is_ok());
    let found = gone(&roots, &files[0], &broken());
    assert_eq!(found, Some(SourceGone(source)));
    assert_eq!(
        gone(&roots, &files[0], &missing()),
        None,
        "no failure of a disk"
    );
}

/// One damaged file, or a whole damaged folder, does not make the disk one that is gone.
#[test]
fn a_damaged_folder_is_not_a_disk_that_is_gone() {
    let (_dir, source, files) = disk();
    let roots = watch(&source);
    break_disk(&source.join("2019"));
    for file in &files[3..6] {
        assert_eq!(gone(&roots, file, &broken()), None);
    }
}

/// Two files that do not read are two damaged files, where there is no other to tell by.
#[test]
fn a_source_with_few_files_is_not_judged_by_them() {
    let dir = TempDir::new().unwrap();
    for name in ["a.jpg", "b.jpg"] {
        fs::write(dir.path().join(name), b"photo").unwrap();
    }
    let roots = watch(dir.path());
    break_disk(dir.path());
    assert_eq!(gone(&roots, &dir.path().join("a.jpg"), &broken()), None);
}

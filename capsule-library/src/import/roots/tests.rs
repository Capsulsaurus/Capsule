use std::fs;
use std::io::Read as _;

use tempfile::TempDir;

use super::*;
use crate::import::steady::SteadyFile;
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
        Some(SourceGone(source.clone(), Some(photo.clone())))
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
            Some(SourceGone(source.clone(), Some(photo.clone())))
        );
        roots[0].device = roots[0].device.map(|device| device - 1);
    }

    fs::remove_dir(&source).unwrap();
    assert_eq!(
        gone(&roots, &photo, &missing()),
        Some(SourceGone(source, Some(photo)))
    );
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
    let photo = archive.join("photo.jpg");
    let roots = watch(&archive);
    fs::remove_file(&archive).unwrap();
    assert_eq!(gone(&roots, &archive, &missing()), None);
    assert_eq!(
        gone(&roots, &photo, &missing()),
        Some(SourceGone(archive, Some(photo)))
    );
}

#[test]
fn a_source_that_was_never_there_is_not_watched() {
    let dir = TempDir::new().unwrap();
    assert_eq!(watch(&dir.path().join("typo")), []);
}

/// Files in several folders of a source.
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

/// Read `files` as an import does.
fn read(files: &[PathBuf]) {
    for file in files {
        let mut file = SteadyFile::open(file).unwrap();
        assert!(file.read(&mut [0; 16]).unwrap() > 0);
    }
}

/// A disk that died can still be listed from memory. What was read before does not read any more.
#[test]
fn a_disk_that_reads_no_file_is_gone_though_its_folder_opens() {
    let (_dir, source, files) = disk();
    let roots = watch(&source);
    read(&files[4..6]);
    assert_eq!(gone(&roots, &files[0], &broken()), None);
    break_disk(&source);
    assert!(fs::read_dir(&source).is_ok());
    let found = gone(&roots, &files[0], &broken());
    assert_eq!(found, Some(SourceGone(source, Some(files[0].clone()))));
    assert_eq!(
        gone(&roots, &files[0], &missing()),
        None,
        "no failure of a disk"
    );
}

#[test]
fn a_source_that_cannot_be_listed_is_gone() {
    let (_dir, source, files) = disk();
    let roots = watch(&source);
    fail(&source, Op::List, 4);
    assert_eq!(
        gone(&roots, &files[0], &broken()),
        Some(SourceGone(source, Some(files[0].clone())))
    );
    assert_eq!(gone(&roots, &files[0], &broken()), None, "it is back");
}

/// Files that were moved into the library do not take the places of those that are still there.
#[test]
fn files_that_were_moved_away_do_not_hide_a_dead_disk() {
    let (_dir, source, files) = disk();
    let roots = watch(&source);
    let mut read_first = files[..2].to_vec();
    read_first.extend((0..TRIED + 2).map(|n| {
        let file = source.join(format!("{n}.jpg"));
        fs::write(&file, b"photo").unwrap();
        file
    }));
    read(&read_first);
    for file in &read_first[2..] {
        fs::remove_file(file).unwrap();
    }
    break_disk(&source);
    let found = gone(&roots, &files[8], &broken());
    assert_eq!(found, Some(SourceGone(source, Some(files[8].clone()))));
}

/// One file that was read more than once is one file, also when it goes bad.
#[test]
fn one_file_read_twice_is_no_two_witnesses() {
    let (_dir, source, files) = disk();
    let roots = watch(&source);
    for _ in 0..3 {
        read(&files[..1]);
    }
    break_disk(&files[0]);
    assert_eq!(read_well_below(&source, TRIED), files[..1]);
    assert_eq!(gone(&roots, &files[1], &broken()), None);
}

/// However many files are damaged, one that was read before and reads now says that the disk answers.
#[test]
fn damaged_files_are_not_a_disk_that_is_gone() {
    let (_dir, source, files) = disk();
    let roots = watch(&source);
    read(&files[..1]);
    break_disk(&source.join("2019"));
    break_disk(&source.join("2020"));
    for file in &files[3..] {
        assert_eq!(gone(&roots, file, &broken()), None);
    }
}

/// Where no file read, or those that did were moved away, there are only damaged ones to tell by.
#[test]
fn a_source_with_only_damaged_files_left_is_there() {
    let (_dir, source, files) = disk();
    let roots = watch(&source);
    read(&files[..6]);
    for file in &files[..6] {
        fs::remove_file(file).unwrap();
    }
    break_disk(&source);
    for file in &files[6..] {
        assert_eq!(gone(&roots, file, &broken()), None);
    }
}

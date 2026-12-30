use tempfile::TempDir;

use super::*;
use crate::import::steady::faults;

fn staged_files(root: &Path) -> usize {
    fs::read_dir(root.join(".library/staging")).map_or(0, Iterator::count)
}

#[test]
fn a_file_is_copied_and_hashed_in_one_read_and_the_copy_goes_when_dropped() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("a.jpg");
    let bytes = vec![9_u8; 3 * BUFFER + 17];
    fs::write(&src, &bytes).unwrap();
    let staging = Staging::of(dir.path());

    let staged = staging.read(&src, true).unwrap();
    assert_eq!(staged.hash, hash_bytes(&bytes));
    assert_eq!(staged.stat, SourceStat::of(&src).unwrap());
    let copy = staged.copy.unwrap();
    assert_eq!(fs::read(copy.path()).unwrap(), bytes);
    assert_eq!(faults::bytes_read(&src), bytes.len() as u64);
    drop(copy);
    assert_eq!(staged_files(dir.path()), 0);

    let hashed = staging.read(&src, false).unwrap();
    assert_eq!(hashed.hash, hash_bytes(&bytes));
    assert!(hashed.copy.is_err());
    assert_eq!(staged_files(dir.path()), 0);
}

/// A copy somebody took over is theirs to remove.
#[test]
fn a_copy_that_is_given_up_stays() {
    let dir = TempDir::new().unwrap();
    let staged = Staging::of(dir.path()).keep(b"in memory").unwrap();
    assert_eq!(staged.hash, hash_bytes(b"in memory"));
    let Ok(Kept::Copy(copy)) = staged.copy else {
        panic!("no copy");
    };
    let path = copy.into_path();
    assert_eq!(fs::read(path).unwrap(), b"in memory");
}

#[test]
fn a_file_that_changes_or_fails_during_its_read_leaves_no_copy() {
    let dir = TempDir::new().unwrap();
    let staging = Staging::of(dir.path());
    let src = dir.path().join("a.jpg");
    fs::write(&src, b"before").unwrap();
    faults::edit_during_read(&src, b"after it");
    assert!(matches!(staging.read(&src, true), Err(ReadError::Changed)));

    faults::fail_from(&src, faults::Op::Read, 1, 100);
    assert!(matches!(staging.read(&src, true), Err(ReadError::Io(_))));
    assert_eq!(staged_files(dir.path()), 0);
}

/// A duplicate needs no room, so a volume that takes no copy does not end the read.
#[test]
fn a_copy_that_cannot_be_written_leaves_the_hash() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("a.jpg");
    fs::write(&src, b"photo").unwrap();
    // A file where the folder is to be.
    fs::write(dir.path().join(".library"), b"").unwrap();
    let staged = Staging::of(dir.path()).read(&src, true).unwrap();
    assert_eq!(staged.hash, hash_bytes(b"photo"));
    assert!(staged.copy.is_err());
}

#[test]
fn a_file_larger_than_the_free_space_is_not_begun() {
    let dir = TempDir::new().unwrap();
    let error = Staging::of(dir.path()).create(u64::MAX).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::StorageFull);
    assert_eq!(staged_files(dir.path()), 0);
}

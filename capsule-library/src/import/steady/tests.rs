use std::fs;

use tempfile::TempDir;

use super::faults::{Op, fail, fail_from, paused};
use super::*;

/// One attempt and the three after it.
const ATTEMPTS: u32 = 4;

fn file_of(bytes: &[u8]) -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("photo.jpg");
    fs::write(&path, bytes).unwrap();
    (dir, path)
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    SteadyFile::open(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[test]
fn a_read_that_fails_for_a_moment_gives_the_same_bytes() {
    let bytes: Vec<u8> = (0..200_000u32).map(|at| at as u8).collect();
    let (_dir, path) = file_of(&bytes);
    fail(&path, Op::Open, ATTEMPTS - 1);
    fail_from(&path, Op::Read, 1, ATTEMPTS - 1);
    assert_eq!(read(&path).unwrap(), bytes);
}

#[test]
fn a_read_is_given_up_after_the_last_attempt() {
    let (_dir, path) = file_of(b"bytes");
    fail(&path, Op::Read, ATTEMPTS);
    let error = read(&path).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(PASSING_CODES[0]));
    // Exactly that many were made, so the next one works.
    assert_eq!(read(&path).unwrap(), b"bytes");
}

#[test]
fn a_file_that_is_not_there_is_not_tried_again() {
    let mut attempts = 0;
    let missing = retried(Path::new("gone.jpg"), || -> io::Result<()> {
        attempts += 1;
        Err(ErrorKind::NotFound.into())
    });
    assert_eq!(missing.unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(attempts, 1);
}

/// The part read before the failure and the part read after it must be of one version.
#[test]
fn a_file_replaced_during_a_failure_is_not_read_on() {
    let (_dir, path) = file_of(&[1; 100]);
    let mut file = SteadyFile::open(&path).unwrap();
    file.read_exact(&mut [0; 10]).unwrap();
    fs::write(&path, [2; 101]).unwrap();
    fail(&path, Op::Read, 1);
    let error = file.read_to_end(&mut Vec::new()).unwrap_err();
    assert!(error.to_string().contains("changed"), "{error}");
}

/// A connection that fails is given its time. A damaged file is not, once another of its disk reads.
#[test]
fn a_damaged_file_beside_one_that_reads_costs_no_wait() {
    let (_dir, path) = file_of(b"bytes");
    let mut left = READ_WELL.lock().unwrap();
    left.clear();
    GIVEN_UP.store(0, Ordering::Relaxed);
    drop(left);
    fail(&path, Op::Read, ATTEMPTS);
    assert!(read(&path).is_err());
    let full: Duration = WAITS.iter().sum();
    let short: Duration = SHORT_WAITS.iter().sum();
    assert_eq!(paused(&path), full);

    let other = path.with_file_name("other.jpg");
    fs::write(&other, b"other").unwrap();
    read(&other).unwrap();
    fail(&path, Op::Read, ATTEMPTS);
    assert!(read(&path).is_err());
    assert_eq!(paused(&path), full + short);
}

/// Where nothing reads, only the first few files are given that time.
#[test]
fn many_files_in_a_row_that_do_not_read_do_not_each_wait() {
    let dir = TempDir::new().unwrap();
    READ_WELL.lock().unwrap().clear();
    GIVEN_UP.store(0, Ordering::Relaxed);
    let files: Vec<PathBuf> = (0..20).map(|n| dir.path().join(n.to_string())).collect();
    for file in &files {
        fs::write(file, b"bytes").unwrap();
        fail(file, Op::Read, ATTEMPTS);
        assert!(read(file).is_err());
    }
    let waited: Duration = files.iter().map(|file| paused(file)).sum();
    assert!(waited < Duration::from_secs(7 * 5 + 1), "{waited:?}");
}

/// What a run before this one found says nothing of the connection now.
#[test]
fn a_run_begins_with_the_full_wait() {
    let (_dir, path) = file_of(b"bytes");
    READ_WELL.lock().unwrap().clear();
    GIVEN_UP.store(SEVERAL, Ordering::Relaxed);
    begin();
    fail(&path, Op::Read, ATTEMPTS);
    assert!(read(&path).is_err());
    assert_eq!(paused(&path), WAITS.iter().sum());
}

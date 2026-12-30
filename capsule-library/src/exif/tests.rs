use super::*;

#[test]
fn test_extract_exif_nonexistent_file_returns_io_error() {
    let result = extract_exif(Path::new("/nonexistent/path/to/file.jpg"));
    assert!(result.is_err());
}

/// A photo whose capture time could not be read is not one that has none.
#[test]
fn a_read_that_fails_is_not_a_file_without_exif() {
    use crate::import::steady::faults::{Op, fail};

    let dir = tempfile::TempDir::new().expect("temp dir");
    let path = dir.path().join("photo.jpg");
    let photo = capsule_core::exif::live_photo::fixtures::iphone_jpeg("ID");
    std::fs::write(&path, photo).expect("write fixture");
    fail(&path, Op::Read, 100);
    extract_exif(&path).expect_err("the failure is passed on");
}

#[test]
fn a_file_without_exif_extracts_to_nothing() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let path = dir.path().join("plain.bin");
    std::fs::write(&path, b"not an image").expect("write fixture");

    assert_eq!(
        extract_exif(&path).expect("a readable file"),
        ExifExtract::default()
    );
}

/// Import pipeline S10 and S11: the reader looks at a file more than once, and a disk that is gone
/// costs the wait of one read all the same. The error is the system's, which tells that it is gone.
#[test]
fn a_disk_that_dies_costs_the_wait_of_one_read() {
    use std::time::Duration;

    use crate::import::steady::faults::{Op, fail_from, paused};

    let dir = tempfile::TempDir::new().expect("temp dir");
    let path = dir.path().join("photo.tiff");
    let mut tiff = b"II\x2A\0\x08\0\0\0".to_vec();
    tiff.resize(1 << 20, 0);
    std::fs::write(&path, tiff).expect("write fixture");
    fail_from(&path, Op::Read, 1 << 16, u32::MAX);
    let error = extract_exif(&path).expect_err("the failure is passed on");
    assert_eq!(error.raw_os_error(), Some(5));
    assert!(
        paused(&path) <= Duration::from_secs(7),
        "{:?}",
        paused(&path)
    );
}

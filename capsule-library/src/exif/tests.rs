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

/// A read that a signal cut short is asked for again by whoever reads, for as long as it says so. To
/// repeat it from memory would never end.
#[test]
fn an_interrupted_read_goes_on() {
    /// A file whose first read is interrupted, and which fails a test that asks in vain for ever.
    struct Interrupted(io::Cursor<Vec<u8>>, u32);
    impl Read for Interrupted {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.1 += 1;
            if self.1 == 1 {
                // EINTR
                return Err(io::Error::from_raw_os_error(4));
            }
            self.0.read(buf)
        }
    }

    let mut reader = Noting {
        inner: Interrupted(io::Cursor::new(b"a photo".to_vec()), 0),
        failed: None,
    };
    let mut buf = [0; 7];
    let first = reader
        .read(&mut buf)
        .expect_err("the interruption is passed on");
    assert_eq!(first.kind(), io::ErrorKind::Interrupted);
    assert_eq!(reader.read(&mut buf).expect("the next one reads"), 7);
    assert_eq!(&buf, b"a photo");
    assert!(reader.failed.is_none(), "{:?}", reader.failed);
}

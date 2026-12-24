use tempfile::TempDir;

use super::*;

#[test]
fn a_file_over_the_limit_is_refused_and_one_at_it_is_read() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("sidecar.cbor");
    std::fs::write(&path, [7; 64]).unwrap();
    assert_eq!(read_at_most(&path, 64).unwrap(), [7; 64]);
    assert_eq!(
        read_at_most(&path, 63).unwrap_err().kind(),
        io::ErrorKind::FileTooLarge
    );
    assert_eq!(
        read_whole(&dir.path().join("absent")).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

/// The size is checked first: a sparse file of a terabyte is refused without reading it.
#[test]
fn a_huge_file_is_refused_before_it_is_read() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("huge.cbor");
    if File::create(&path).unwrap().set_len(1 << 40).is_err() {
        return; // This filesystem holds no file that large.
    }
    assert_eq!(
        read_whole(&path).unwrap_err().kind(),
        io::ErrorKind::FileTooLarge
    );
}

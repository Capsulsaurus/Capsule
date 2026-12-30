use super::*;

/// Whether each start of `picture` is told from the whole of it.
fn only_the_whole_is(picture: &[u8]) {
    let folder = tempfile::TempDir::new().unwrap();
    let path = folder.path().join("picture");
    let judged = |bytes: &[u8]| {
        std::fs::write(&path, bytes).unwrap();
        is_whole(&path).unwrap()
    };
    assert!(judged(picture));
    // Shorter than this it does not say what it is.
    for length in 8..picture.len() {
        assert!(!judged(&picture[..length]), "{length} of {}", picture.len());
    }
    assert!(!judged(&[]));
}

#[test]
fn a_jpeg_ends_with_its_marker_and_not_with_one_in_its_data() {
    let mut picture = vec![0xFF, 0xD8, 0xFF, 0xE1, 0, 6];
    // A thumbnail's end, in a segment.
    picture.extend([0xFF, 0xD9, 1, 2]);
    picture.extend([0xFF, 0xDA, 0, 3, 0]);
    // A stuffed byte and a restart.
    picture.extend([7, 0xFF, 0x00, 9, 0xFF, 0xD0, 5]);
    // The tables and the data of a second scan.
    picture.extend([0xFF, 0xC4, 0, 4, 1, 1, 0xFF, 0xDA, 0, 2, 3, 4]);
    picture.extend([0xFF, 0xD9]);
    only_the_whole_is(&picture);
}

#[test]
fn a_png_ends_with_its_last_chunk() {
    let mut picture = b"\x89PNG\r\n\x1a\n".to_vec();
    picture.extend(b"\0\0\0\x03IDATabc....");
    picture.extend(b"\0\0\0\0IEND....");
    only_the_whole_is(&picture);
}

#[test]
fn a_tiff_has_its_directory_and_every_strip_in_either_byte_order() {
    let build = |long: fn(u32) -> [u8; 4], short: fn(u16) -> [u8; 2], mark: &[u8]| {
        let entry = |tag, kind, count, value: [u8; 4]| {
            [&short(tag)[..], &short(kind), &long(count), &value].concat()
        };
        // The directory first, then the offsets, then two strips of three bytes.
        let (offsets, data) = (8 + 2 + 24 + 4, 8 + 2 + 24 + 4 + 8);
        let lengths = [short(3), short(3)].concat().try_into().unwrap();
        [
            mark,
            &long(8),
            &short(2),
            &entry(273, 4, 2, long(offsets)),
            &entry(279, 3, 2, lengths),
            &long(0),
            &long(data),
            &long(data + 3),
            b"abcdef",
        ]
        .concat()
    };
    only_the_whole_is(&build(u32::to_le_bytes, u16::to_le_bytes, b"II\x2A\0"));
    only_the_whole_is(&build(u32::to_be_bytes, u16::to_be_bytes, b"MM\0\x2A"));
    // The writer fills in where the directory is at the end.
    let mut unfinished = build(u32::to_le_bytes, u16::to_le_bytes, b"II\x2A\0");
    unfinished[4..8].fill(0);
    let folder = tempfile::TempDir::new().unwrap();
    let path = folder.path().join("a.tif");
    std::fs::write(&path, unfinished).unwrap();
    assert!(!is_whole(&path).unwrap());
}

#[test]
fn a_format_that_is_not_known_counts_as_whole() {
    let folder = tempfile::TempDir::new().unwrap();
    let path = folder.path().join("a.jxl");
    for bytes in [&b"anything"[..], b"\xFF\xD8no marker"] {
        std::fs::write(&path, bytes).unwrap();
        assert!(is_whole(&path).unwrap());
    }
}

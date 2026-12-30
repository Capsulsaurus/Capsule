use std::io::{BufReader, Cursor};

use super::*;

/// A picture of two scans. A segment, the coded data and the fill before a marker each have what
/// looks like the end.
fn picture() -> Vec<u8> {
    let mut jpeg = vec![0xFF, 0xD8];
    jpeg.extend([0xFF, 0xE1, 0, 6, 0xFF, 0xD9, 0xFF, 0xD8]);
    jpeg.extend([0xFF, 0xFF, 0xFF, 0xDA, 0, 3, 9]);
    jpeg.extend([1, 0xFF, 0, 0xD9, 2, 0xFF, 0xD0, 3, 0xFF, 0xFF, 0xD7, 4]);
    jpeg.extend([0xFF, 0xC4, 0, 4, 0xFF, 0xD9]);
    jpeg.extend([0xFF, 0xDA, 0, 2, 5, 6, 0xFF, 0xFF, 0xD9]);
    jpeg
}

/// The end, whatever the size of the reader's buffer.
fn end(bytes: &[u8]) -> Option<u64> {
    let ends = [1, 2, 3, 7, 4096].map(|capacity| {
        jpeg_picture_end(&mut BufReader::with_capacity(capacity, Cursor::new(bytes))).unwrap()
    });
    assert!(ends.iter().all(|end| *end == ends[0]), "{ends:?}");
    ends[0]
}

#[test]
fn the_end_is_that_of_the_picture_and_not_of_what_is_in_it_or_after_it() {
    let mut jpeg = picture();
    let len = jpeg.len() as u64;
    assert_eq!(end(&jpeg), Some(len));
    jpeg.extend(picture());
    jpeg.extend([0xFF, 0xD9, 7]);
    assert_eq!(end(&jpeg), Some(len));
}

#[test]
fn a_file_that_does_not_lead_to_an_end_has_none() {
    let jpeg = picture();
    for cut in 0..jpeg.len() {
        assert_eq!(end(&jpeg[..cut]), None, "cut at {cut}");
    }
    let broken: [&[u8]; 5] = [
        b"II*\0\xFF\xD9",
        &[0xFF, 0xD8, 7, 0xFF, 0xD9],
        &[0xFF, 0xD8, 0xFF, 0xD8, 0xFF, 0xD9],
        &[0xFF, 0xD8, 0xFF, 0, 0xFF, 0xD9],
        &[0xFF, 0xD8, 0xFF, 0xE0, 0, 1, 0xFF, 0xD9],
    ];
    for bytes in broken {
        assert_eq!(end(bytes), None, "{bytes:?}");
    }
}

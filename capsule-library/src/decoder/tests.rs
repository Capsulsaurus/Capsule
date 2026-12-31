use super::*;

/// The start of a PNG of `width` by `height` pixels, as far as a probe reads it.
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut chunk = b"IHDR".to_vec();
    chunk.extend(width.to_be_bytes());
    chunk.extend(height.to_be_bytes());
    chunk.extend([8, 2, 0, 0, 0]);
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0D".to_vec();
    png.extend(&chunk);
    png.extend(crc32(&chunk).to_be_bytes());
    png
}

fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(u32::MAX, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ (0xEDB8_8320 * (crc & 1))
        })
    })
}

/// One large picture is decoded at a time. A usual one never waits, and neither does one that is
/// refused.
#[test]
fn a_large_picture_has_a_turn_and_others_do_not() {
    let turn_of = |width, height| turn(&png(width, height), "png");
    assert!(turn_of(8_000, 6_000).is_none());
    assert!(turn_of(60_000, 60_000).is_none());

    let first = turn_of(12_000, 10_000);
    assert!(first.is_some());
    assert!(LARGE.try_lock().is_err(), "another would wait");
    assert!(turn_of(8_000, 6_000).is_none(), "a usual one does not");
    drop(first);
    assert!(turn_of(12_000, 10_000).is_some(), "the next has its turn");
}

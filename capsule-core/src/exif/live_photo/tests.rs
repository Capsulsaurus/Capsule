use std::io::Cursor;
use std::ops::Range;

use super::fixtures::{iphone_heic, iphone_jpeg, iphone_mov};
use super::*;

const IDENTIFIER: &str = "0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0";

/// `bytes`, and zeros after them up to `len`. A read of a byte in `closed` fails.
struct Source {
    bytes: Vec<u8>,
    len: u64,
    closed: Range<u64>,
    position: u64,
}

impl Source {
    fn new(bytes: Vec<u8>, closed: Range<u64>) -> Self {
        let len = bytes.len() as u64;
        Self {
            bytes,
            len,
            closed,
            position: 0,
        }
    }
}

impl Read for Source {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let end = self.len.min(self.position + buffer.len() as u64);
        let wanted = self.position..end.max(self.position);
        if wanted.start < self.closed.end && self.closed.start < wanted.end {
            return Err(io::Error::other("a closed byte was read"));
        }
        for (at, byte) in wanted.clone().zip(buffer.iter_mut()) {
            *byte = self.bytes.get(at as usize).copied().unwrap_or(0);
        }
        self.position = wanted.end;
        Ok((wanted.end - wanted.start) as usize)
    }
}

impl Seek for Source {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.position = match position {
            SeekFrom::Start(at) => at,
            SeekFrom::End(by) => self.len.saturating_add_signed(by),
            SeekFrom::Current(by) => self.position.saturating_add_signed(by),
        };
        Ok(self.position)
    }
}

#[test]
fn the_identifier_is_the_text_that_the_file_has() {
    for still in [iphone_heic(IDENTIFIER), iphone_jpeg(IDENTIFIER)] {
        let found = still_live_photo_id(Cursor::new(still)).unwrap();
        assert_eq!(found.as_deref(), Some(IDENTIFIER));
    }
    let found = clip_live_photo_id(Cursor::new(iphone_mov(IDENTIFIER))).unwrap();
    assert_eq!(found.as_deref(), Some(IDENTIFIER));
}

#[test]
fn a_file_without_a_valid_identifier_has_none_and_is_no_error() {
    let heic = iphone_heic(IDENTIFIER);
    let mov = iphone_mov(IDENTIFIER);
    for bytes in [
        Vec::new(),
        b"not an image".to_vec(),
        iphone_heic(""),
        iphone_jpeg(""),
        heic[..heic.len() - 60].to_vec(),
        mov.clone(),
    ] {
        assert_eq!(still_live_photo_id(Cursor::new(bytes)).unwrap(), None);
    }
    for bytes in [
        Vec::new(),
        b"not a video".to_vec(),
        iphone_mov(""),
        mov[..mov.len() - 1].to_vec(),
        heic,
    ] {
        assert_eq!(clip_live_photo_id(Cursor::new(bytes)).unwrap(), None);
    }
}

/// The pixels of a photo can be many MiB, and an import asks for the identifier of every photo.
#[test]
fn a_still_is_read_up_to_the_limit() {
    // A JPEG with no EXIF data, whose scan does not end.
    let endless = Source {
        len: u64::MAX / 2,
        ..Source::new(
            b"\xff\xd8\xff\xda\0\x02".to_vec(),
            STILL_READ_LIMIT..u64::MAX / 2,
        )
    };
    assert_eq!(still_live_photo_id(endless).unwrap(), None);
}

#[test]
fn the_media_data_of_a_clip_is_not_read() {
    let mov = iphone_mov(IDENTIFIER);
    let media = mov.windows(4).position(|kind| kind == b"mdat").unwrap() as u64 + 4;
    // The sniff of the container takes the first 64 bytes.
    let source = Source::new(mov, 64.max(media)..media + 64);
    assert_eq!(
        clip_live_photo_id(source).unwrap().as_deref(),
        Some(IDENTIFIER)
    );
}

#[test]
fn a_video_too_large_for_a_clip_is_not_read() {
    let sized = |len, closed| Source {
        len,
        ..Source::new(iphone_mov(IDENTIFIER), closed)
    };
    let found = clip_live_photo_id(sized(CLIP_SIZE_LIMIT, 0..0)).unwrap();
    assert_eq!(found.as_deref(), Some(IDENTIFIER));
    let whole = 0..CLIP_SIZE_LIMIT + 1;
    let found = clip_live_photo_id(sized(CLIP_SIZE_LIMIT + 1, whole)).unwrap();
    assert_eq!(found, None);
}

#[test]
fn a_failed_read_is_an_error() {
    assert!(still_live_photo_id(Source::new(iphone_heic(IDENTIFIER), 0..1)).is_err());
    assert!(clip_live_photo_id(Source::new(iphone_mov(IDENTIFIER), 0..1)).is_err());
}

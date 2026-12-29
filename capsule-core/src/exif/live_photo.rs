//! The identifier that the still and the clip of an Apple Live Photo share.
//!
//! A still has it in Apple's `MakerNote`, and a clip in its QuickTime metadata. Rawshift reads both;
//! this module bounds what is read of a file, because an import asks this of every photo and video
//! it scans, often over a network. The text is as the file has it: two files belong together when
//! theirs are equal.

use std::io::{self, BufReader, Read, Seek, SeekFrom};

use exif::Reader;
use rawshift_image_metadata::exif::ExifParser;
use rawshift_video::{VideoError, VideoFile};

use crate::media::guarded;

#[cfg(any(test, feature = "test-support"))]
pub mod fixtures;

/// The most that is read of a still: 1 MiB. EXIF data stands before the picture, and is at most
/// 64 KiB in a JPEG.
const STILL_READ_LIMIT: u64 = 1 << 20;

/// The largest file that is taken for a Live Photo's clip: 64 MiB. A clip lasts some three seconds
/// and is a few MiB.
///
/// It also bounds the memory: Rawshift lists every sample of a video, and a damaged file can claim as
/// many as it has bytes.
pub const CLIP_SIZE_LIMIT: u64 = 64 << 20;

/// The Live Photo identifier of a still: a HEIC, a JPEG, or any other file with EXIF data.
///
/// `None` if it has none, or is no such file.
///
/// # Errors
///
/// The error of `reader`.
pub fn still_live_photo_id<R: Read + Seek>(reader: R) -> io::Result<Option<String>> {
    let mut reader = BufReader::new(Limited {
        reader,
        left: STILL_READ_LIMIT,
    });
    let exif = match Reader::new().read_from_container(&mut reader) {
        Ok(exif) => exif,
        Err(exif::Error::Io(error)) => return Err(error),
        Err(_) => return Ok(None),
    };
    let metadata = guarded("live photo still", || {
        Ok(ExifParser::parse_exif_blob(exif.buf()))
    });
    Ok(metadata
        .ok()
        .and_then(|metadata| metadata.content_identifier))
}

/// The Live Photo identifier of a clip, a MOV or MP4. Its media data is not read.
///
/// `None` if it has none, or is no such file. A file larger than [`CLIP_SIZE_LIMIT`] is not read at
/// all, and has none.
///
/// # Errors
///
/// The error of `reader`.
pub fn clip_live_photo_id<R>(mut reader: R) -> io::Result<Option<String>>
where
    R: Read + Seek + Send + Sync + 'static,
{
    let size = reader.seek(SeekFrom::End(0))?;
    if size > CLIP_SIZE_LIMIT {
        tracing::trace!(size, "live photo: too large for a clip, not read");
        return Ok(None);
    }
    match guarded("live photo clip", || Ok(VideoFile::open(reader))) {
        Ok(Ok(clip)) => Ok(clip.metadata().common.content_identifier.clone()),
        Ok(Err(VideoError::Io(error))) if error.kind() != io::ErrorKind::UnexpectedEof => {
            Err(error)
        }
        Ok(Err(error)) => {
            tracing::trace!(%error, "live photo: not a clip that can be read");
            Ok(None)
        }
        Err(_) => Ok(None),
    }
}

/// A reader that ends after `left` more bytes, wherever they are read.
struct Limited<R> {
    reader: R,
    left: u64,
}

impl<R: Read> Read for Limited<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.reader.by_ref().take(self.left).read(buffer)?;
        self.left -= read as u64;
        Ok(read)
    }
}

impl<R: Seek> Seek for Limited<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.reader.seek(position)
    }
}

#[cfg(test)]
mod tests;

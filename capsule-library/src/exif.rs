//! File-path EXIF reading over `capsule-core`'s reader-generic extractor.
//!
//! The parse is [`extract_exif_from_reader`], which takes any seekable reader; this module owns
//! only opening the file, and re-exports the rest of `capsule_core::exif` so callers name one
//! path.

use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

pub use capsule_core::exif::*;

use crate::import::archive::SourceFile;

/// Open `path`, on disk or inside an archive, and extract its EXIF fields.
///
/// A file that cannot be opened or read is an error, because a photo imported without the time it
/// has keeps the wrong one. A readable file that is neither an EXIF container nor a still image is
/// an empty [`ExifExtract`], read only as far as the sniffs need.
pub fn extract_exif(path: &Path) -> io::Result<ExifExtract> {
    let mut reader = BufReader::new(Noting {
        inner: SourceFile::open(path)?,
        failed: None,
    });
    let extract = extract_exif_from_reader(&mut reader);
    reader.into_inner().failed.map_or(Ok(extract), Err)
}

/// A reader that keeps the failure of the system the extractor takes for the end of the metadata.
struct Noting<R> {
    inner: R,
    failed: Option<io::Error>,
}

impl<R> Noting<R> {
    fn note<T>(&mut self, result: io::Result<T>) -> io::Result<T> {
        result.map_err(|error| {
            let kind = error.kind();
            // A seek to nowhere is what a damaged file asks for, not a failure to read it.
            if error.raw_os_error().is_none() || kind == io::ErrorKind::InvalidInput {
                return error;
            }
            self.failed = Some(error);
            kind.into()
        })
    }
}

impl<R: Read> Read for Noting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf);
        self.note(read)
    }
}

impl<R: Seek> Seek for Noting<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let sought = self.inner.seek(to);
        self.note(sought)
    }
}

#[cfg(test)]
mod tests;

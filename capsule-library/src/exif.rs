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
/// The file is not asked again after one, because it was tried for seconds and the extractor looks at
/// a file more than once. An interruption is no failure: whoever reads asks again at once.
struct Noting<R> {
    inner: R,
    failed: Option<io::Error>,
}

impl<R> Noting<R> {
    fn note<T>(&mut self, call: impl FnOnce(&mut R) -> io::Result<T>) -> io::Result<T> {
        if let Some(failed) = &self.failed {
            return Err(failed.kind().into());
        }
        call(&mut self.inner).map_err(|error| {
            let kind = error.kind();
            // A seek to nowhere is what a damaged file asks for, not a failure to read it.
            let passes = [io::ErrorKind::InvalidInput, io::ErrorKind::Interrupted];
            if error.raw_os_error().is_none() || passes.contains(&kind) {
                return error;
            }
            self.failed = Some(error);
            kind.into()
        })
    }
}

impl<R: Read> Read for Noting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.note(|inner| inner.read(buf))
    }
}

impl<R: Seek> Seek for Noting<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.note(|inner| inner.seek(to))
    }
}

#[cfg(test)]
mod tests;

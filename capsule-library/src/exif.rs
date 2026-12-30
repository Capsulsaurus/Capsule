//! File-path EXIF reading over `capsule-core`'s reader-generic extractor.
//!
//! The parse is [`extract_exif_from_reader`], which takes any seekable reader; this module owns
//! only opening the file, and re-exports the rest of `capsule_core::exif` so callers name one
//! path.

use std::io::{self, BufReader};
use std::path::Path;

pub use capsule_core::exif::*;

use crate::import::archive::SourceFile;
use crate::import::steady::unless_unread;

/// Open `path`, on disk or inside an archive, and extract its EXIF fields.
///
/// A file that cannot be opened or read is an error, because a photo imported without the time it
/// has keeps the wrong one. A readable file that is neither an EXIF container nor a still image is
/// an empty [`ExifExtract`], read only as far as the sniffs need.
pub fn extract_exif(path: &Path) -> io::Result<ExifExtract> {
    unless_unread(SourceFile::open(path)?, |file| {
        extract_exif_from_reader(&mut BufReader::new(file))
    })
}

#[cfg(test)]
mod tests;

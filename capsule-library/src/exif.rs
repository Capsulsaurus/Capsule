//! File-path EXIF reading over `capsule-core`'s reader-generic extractor.
//!
//! The parse is [`extract_exif_from_reader`], which takes any seekable reader; this module owns
//! only opening the file, and re-exports the rest of `capsule_core::exif` so callers name one
//! path.

use std::io::BufReader;
use std::path::Path;

pub use capsule_core::exif::*;

use crate::import::archive::SourceFile;

/// Open `path`, on disk or inside an archive, and extract its EXIF fields.
///
/// A file that cannot be opened is an error; a readable file that is neither an EXIF container nor
/// a still image is an empty [`ExifExtract`], read only as far as the sniffs need.
pub fn extract_exif(path: &Path) -> Result<ExifExtract, Box<dyn std::error::Error + Send + Sync>> {
    let mut reader = BufReader::new(SourceFile::open(path)?);
    Ok(extract_exif_from_reader(&mut reader))
}

#[cfg(test)]
mod tests;

//! Reads of the files a library holds whole in memory: a signed sidecar, a sealed metadata blob,
//! an album or stack document.
//!
//! Anything can put a file of any size under these names, so its size is checked before a byte of
//! it is allocated. The bound is the sealed payload's own ([`MAX_BLOB_LEN`]).

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use capsule_core::crypto::encryption::MAX_BLOB_LEN;

/// The bytes of the file at `path`, of at most [`MAX_BLOB_LEN`]. A longer one is
/// [`io::ErrorKind::FileTooLarge`].
pub(crate) fn read_whole(path: &Path) -> io::Result<Vec<u8>> {
    read_at_most(path, MAX_BLOB_LEN)
}

fn read_at_most(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    read_open(&File::open(path)?, limit)
}

/// The bytes of the open `file`, of at most `limit`. A longer one is [`io::ErrorKind::FileTooLarge`].
pub(crate) fn read_open(file: &File, limit: usize) -> io::Result<Vec<u8>> {
    let too_large = || {
        io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("the file is over the {limit} byte limit"),
        )
    };
    let size = usize::try_from(file.metadata()?.len()).unwrap_or(usize::MAX);
    if size > limit {
        return Err(too_large());
    }
    let mut bytes = Vec::with_capacity(size);
    // One byte past the limit, so a file that grew since its size was read is caught too.
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(too_large());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests;

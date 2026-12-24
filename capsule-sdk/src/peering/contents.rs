//! [`Contents`]: the bytes of a hand-off, or of one of its members, wherever they are.

use std::borrow::Cow;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use bytes::Bytes;
use capsule_core::crypto::hash::{Hash32, Sha256Hasher};

use crate::upload::{SourceChanged, SourceIdentity, UploadSource};

/// How much of a file is in memory at a time.
const WINDOW: usize = 1024 * 1024;

/// Bytes in memory or in a file, or a part of either. A clone shares them.
#[derive(Debug, Clone)]
pub struct Contents {
    from: Origin,
    start: u64,
    len: u64,
}

#[derive(Debug, Clone)]
enum Origin {
    Memory(Bytes),
    File(Arc<Mutex<File>>),
}

impl<T: Into<Bytes>> From<T> for Contents {
    fn from(bytes: T) -> Self {
        let bytes = bytes.into();
        Self {
            start: 0,
            len: bytes.len() as u64,
            from: Origin::Memory(bytes),
        }
    }
}

fn past_the_end() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "a read past the end")
}

impl Contents {
    /// The file at `path`, held open: it is read and never loaded.
    ///
    /// # Errors
    ///
    /// When it cannot be opened.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        Ok(Self {
            start: 0,
            len: file.metadata()?.len(),
            from: Origin::File(Arc::new(Mutex::new(file))),
        })
    }

    /// How many bytes there are.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The `len` bytes from `start`, or `None` when they reach past the end.
    #[must_use]
    pub fn part(&self, start: u64, len: u64) -> Option<Self> {
        (start.checked_add(len)? <= self.len).then(|| Self {
            from: self.from.clone(),
            start: self.start + start,
            len,
        })
    }

    /// The `len` bytes from `start`, in memory.
    ///
    /// # Errors
    ///
    /// When they reach past the end, or the file cannot be read or has become shorter.
    pub fn read(&self, start: u64, len: usize) -> io::Result<Bytes> {
        let part = self.part(start, len as u64).ok_or_else(past_the_end)?;
        match &part.from {
            Origin::Memory(bytes) => {
                let start = usize::try_from(part.start).map_err(|_| past_the_end())?;
                Ok(bytes.slice(start..start + len))
            }
            Origin::File(file) => {
                let mut read = vec![0; len];
                let mut file = file.lock().unwrap_or_else(PoisonError::into_inner);
                file.seek(SeekFrom::Start(part.start))?;
                file.read_exact(&mut read)?;
                Ok(read.into())
            }
        }
    }

    /// All of it, when it is at most `limit` bytes.
    ///
    /// # Errors
    ///
    /// When there is more, or it cannot be read.
    pub fn read_up_to(&self, limit: usize) -> io::Result<Bytes> {
        match usize::try_from(self.len) {
            Ok(len) if len <= limit => self.read(0, len),
            _ => Err(io::Error::other(format!("longer than {limit} bytes"))),
        }
    }

    /// Give every byte to `take`, a window at a time.
    fn windows(&self, mut take: impl FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
        let mut at = 0;
        while at < self.len {
            let len = usize::try_from(self.len - at).map_or(WINDOW, |left| left.min(WINDOW));
            take(&self.read(at, len)?)?;
            at += len as u64;
        }
        Ok(())
    }

    /// The content address of the bytes.
    ///
    /// # Errors
    ///
    /// When they cannot be read.
    pub fn hash(&self) -> io::Result<Hash32> {
        let mut hasher = Sha256Hasher::new();
        self.windows(|window| {
            hasher.update(window);
            Ok(())
        })?;
        Ok(hasher.finalize())
    }

    /// Write every byte to `out`.
    ///
    /// # Errors
    ///
    /// When they cannot be read, or `out` refuses them.
    pub fn copy_to(&self, out: &mut impl Write) -> io::Result<()> {
        self.windows(|window| out.write_all(window))
    }
}

/// A member of a verified hand-off, as the upload client reads it.
impl UploadSource for Contents {
    fn read_at(&self, offset: u64, len: usize) -> io::Result<Cow<'_, [u8]>> {
        self.read(offset, len).map(|bytes| Cow::Owned(bytes.into()))
    }

    /// These are ciphertext somebody else sealed, and are never sealed again. A file altered under
    /// the upload puts nothing new under a nonce, and the server refuses its hash.
    fn check_unchanged(&self) -> Result<SourceIdentity, SourceChanged> {
        Ok(SourceIdentity::Affirmed)
    }

    fn verifies_rederived(&self) -> bool {
        true
    }
}

/// A writer that hashes what passes through it.
pub(super) struct Hashing<W> {
    out: W,
    hasher: Sha256Hasher,
    written: u64,
}

impl<W: Write> Hashing<W> {
    pub(super) fn new(out: W) -> Self {
        Self {
            out,
            hasher: Sha256Hasher::new(),
            written: 0,
        }
    }

    /// The address and length of what was written.
    pub(super) fn finish(self) -> (Hash32, u64) {
        (self.hasher.finalize(), self.written)
    }
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.out.write(bytes)?;
        self.hasher.update(&bytes[..written]);
        self.written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Copy `source` to `out` a window at a time, returning the hash of what was copied.
pub(super) fn copy_source(
    source: &impl UploadSource,
    size: u64,
    out: &mut impl Write,
) -> io::Result<Hash32> {
    let mut hasher = Sha256Hasher::new();
    let mut at = 0;
    while at < size {
        let len = usize::try_from(size - at).map_or(WINDOW, |left| left.min(WINDOW));
        let window = source.read_at(at, len)?;
        hasher.update(&window);
        out.write_all(&window)?;
        at += len as u64;
    }
    Ok(hasher.finalize())
}

#[cfg(test)]
mod tests;

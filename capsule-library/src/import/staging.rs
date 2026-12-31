//! The one read an import makes of a source file (SSoT: import/pipeline § Staging).
//!
//! A file is copied into `.library/staging` and hashed in the same pass. Everything after that, the
//! duplicate check, the EXIF scan, the decoder and the encryption, reads the copy. A file that is
//! imported has its copy renamed into place, and the copy of any other is removed when it is
//! dropped. One that a killed process left is removed at the next open.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};

use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::media::whole::{Damage, Passing};
use uuid::Uuid;

use crate::import::archive::{FileTimes, SourceFile, SourceStat};
use crate::import::empty::ZeroWatch;
use crate::import::relocate::{InPlace, LeftInPlace, Volume};
use crate::import::suspects::{Looked, judged};
use crate::library::available_bytes;
use crate::library::volume::faults;

/// How much is read at a time.
const BUFFER: usize = 256 * 1024;

/// Why a source file was not read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReadError {
    #[error(transparent)]
    Io(#[from] io::Error),
    /// It has another size or modification time than when it was opened, so what was read may be
    /// parts of two versions.
    #[error("the file changed while it was read")]
    Changed,
    /// It was to be moved in place and cannot be, so it was not read.
    #[error("the file stays where it is: {0}")]
    Left(LeftInPlace),
    /// The scan could not read what would be signed of it
    /// ([`unread`](capsule_core::import::scan::ScanResult::unread)).
    #[error("{reason}")]
    Unknown {
        /// Why.
        reason: String,
        /// Its bytes, where another file of the run may have the same and has to wait too.
        hash: Option<Hash32>,
    },
}

/// A source file that was read once, from its first byte to its last.
#[derive(Debug)]
pub(crate) struct StagedSource {
    pub(crate) hash: Hash32,
    /// Whether it has bytes and each of them is zero.
    pub(crate) only_zeros: bool,
    /// What proves that it is damaged.
    pub(crate) damage: Option<Damage>,
    /// What the read told, for the end of the run. `None` for one that was in memory.
    pub(crate) looked: Option<Looked>,
    /// The file as it was when it was opened.
    pub(crate) stat: SourceStat,
    pub(crate) times: FileTimes,
    /// The bytes to import, or why there are none. The hash is good either way.
    pub(crate) copy: io::Result<Kept>,
}

/// Where the bytes of a file that was read are, for the import to take them from.
#[derive(Debug)]
pub(crate) enum Kept {
    /// In a copy, which goes when this is dropped.
    Copy(StagedCopy),
    /// In the source file itself, which is to be renamed. Dropping this leaves it alone.
    InPlace(InPlace),
}

impl Kept {
    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Copy(copy) => copy.path(),
            Self::InPlace(file) => file.path(),
        }
    }
}

/// A whole copy of a source file in staging, removed when this is dropped.
#[derive(Debug)]
pub(crate) struct StagedCopy(PathBuf);

impl StagedCopy {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    /// Give up the copy to a caller that renames or removes the file.
    pub(crate) fn into_path(mut self) -> PathBuf {
        std::mem::take(&mut self.0)
    }
}

impl Drop for StagedCopy {
    fn drop(&mut self) {
        if self.0.as_os_str().is_empty() {
            return;
        }
        if let Err(error) = fs::remove_file(&self.0) {
            tracing::warn!(path = %self.0.display(), %error, "import: a staged copy stays until the next open");
        }
    }
}

/// Where a library keeps the copies.
#[derive(Debug, Clone)]
pub(crate) struct Staging(PathBuf);

impl Staging {
    pub(crate) fn of(root: &Path) -> Self {
        Self(root.join(".library").join("staging"))
    }

    /// Read `src` once: hash it, and copy it if `keep`. A copy that cannot be written, because the
    /// volume is full or refuses it, does not end the read.
    ///
    /// # Errors
    ///
    /// The file could not be read, or it changed meanwhile.
    pub(crate) fn read(&self, src: &Path, keep: bool) -> Result<StagedSource, ReadError> {
        self.read_until(src, keep, &|_| false)
            .map(|read| read.expect("a read that nothing ends is whole"))
    }

    /// [`read`](Self::read), given up once `over` says so. It is asked before each part of the file,
    /// and told how many bytes were read, so that a run which was stopped does not go on reading videos. `None` is a read that was given
    /// up, and leaves no copy.
    pub(crate) fn read_until(
        &self,
        src: &Path,
        keep: bool,
        over: &dyn Fn(u64) -> bool,
    ) -> Result<Option<StagedSource>, ReadError> {
        let mut file = SourceFile::open(src)?;
        let stat = file.stat();
        let times = file.times();
        let mut copy = if keep {
            self.create(stat.len)
        } else {
            Err(io::Error::other("no copy was asked for"))
        };
        let mut passing = Passing::new(stat.len);
        let mut buffer = vec![0; BUFFER];
        let mut len = 0;
        loop {
            if over(len) {
                tracing::debug!(path = %src.display(), read = len, bytes = stat.len, "import: a read was given up, the run is over");
                return Ok(None);
            }
            let read = match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            };
            len += read as u64;
            passing.see(&buffer[..read]);
            if let Ok((_, out)) = &mut copy
                && let Err(error) = out.write_all(&buffer[..read])
            {
                copy = Err(error);
            }
        }
        if len != stat.len {
            tracing::warn!(path = %src.display(), "import: the file changed while it was read; refusing");
            return Err(ReadError::Changed);
        }
        // To judge a file may take another look at it.
        if over(len) {
            return Ok(None);
        }
        let passed = passing.end();
        // In the copy, if there is one, because the source may be on a slow disk. That a copy does not
        // read says nothing of the source.
        let in_copy = copy.as_ref().ok().and_then(|(copy, _)| {
            let looked = File::open(copy.path())
                .and_then(|mut copy| judged(src, &passed, stat.len, &mut copy));
            looked
                .inspect_err(|error| {
                    tracing::warn!(path = %src.display(), %error, "import: a staged copy does not read; its source is judged");
                })
                .ok()
        });
        let looked = match in_copy {
            Some(looked) => looked,
            None => judged(src, &passed, stat.len, &mut file)?,
        };
        // Where the source cannot be looked at any more, what was read of it is whole all the same.
        let changed = SourceStat::of(src).is_ok_and(|now| now != stat);
        if changed {
            tracing::warn!(path = %src.display(), "import: the file changed while it was read; refusing");
            return Err(ReadError::Changed);
        }
        if keep && let Err(error) = &copy {
            tracing::warn!(path = %src.display(), %error, "import: a file was hashed and not staged");
        }
        tracing::debug!(
            path = %src.display(),
            bytes = len,
            staged = copy.is_ok(),
            "import: source read"
        );
        Ok(Some(StagedSource {
            hash: looked.hash,
            only_zeros: looked.only_zeros,
            damage: looked.damage(),
            looked: Some(looked),
            stat,
            times,
            copy: copy.map(|(copy, _)| Kept::Copy(copy)),
        }))
    }

    /// [`read_until`](Self::read_until) `src` to relocate it: nothing is copied, and what is kept is
    /// the file itself, if `volume` lets it be renamed.
    pub(crate) fn read_in_place(
        &self,
        src: &Path,
        volume: &Volume,
        over: &dyn Fn(u64) -> bool,
    ) -> Result<Option<StagedSource>, ReadError> {
        let file = volume.inspect(src)?;
        let Some(read) = self.read_until(src, false, over)? else {
            return Ok(None);
        };
        // It is the file that was looked at whose bytes were read.
        if !file.is_unchanged()? {
            tracing::warn!(path = %src.display(), "import: the file changed while it was read; refusing");
            return Err(ReadError::Changed);
        }
        Ok(Some(StagedSource {
            copy: Ok(Kept::InPlace(file)),
            ..read
        }))
    }

    /// Stage `bytes` that are in memory already, as a file nothing dates.
    ///
    /// # Errors
    ///
    /// They could not be written.
    pub(crate) fn keep(&self, bytes: &[u8]) -> io::Result<StagedSource> {
        let len = bytes.len() as u64;
        let (copy, mut file) = self.create(len)?;
        file.write_all(bytes)?;
        let mut zeros = ZeroWatch::new();
        zeros.see(bytes);
        Ok(StagedSource {
            hash: hash_bytes(bytes),
            only_zeros: zeros.only_zeros(),
            damage: None,
            looked: None,
            stat: SourceStat {
                len,
                modified: None,
            },
            times: FileTimes::default(),
            copy: Ok(Kept::Copy(copy)),
        })
    }

    /// An empty copy that `len` bytes have room for.
    fn create(&self, len: u64) -> io::Result<(StagedCopy, File)> {
        faults::check(&self.0)?;
        fs::create_dir_all(&self.0)?;
        // Not worth a disk that is filled to the brim first. Where the space cannot be asked for,
        // the write finds out.
        if available_bytes(&self.0).is_ok_and(|available| len > available) {
            return Err(ErrorKind::StorageFull.into());
        }
        let path = self.0.join(Uuid::now_v7().simple().to_string());
        let file = File::create_new(&path)?;
        Ok((StagedCopy(path), file))
    }
}

#[cfg(test)]
mod tests;

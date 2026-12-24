//! Random access to an artifact's entries, verified against its authenticated MANIFEST.
//!
//! The artifact is a source the caller injects (a file, or bytes in memory), never a buffer:
//! [`Entries::index`] reads the headers and seeks past the bodies, and a body is only ever
//! streamed. Until [`Entries::admit`] nothing here is authenticated; after it, every read of a
//! body checks its length and SHA-256 against the MANIFEST, every time, so an artifact that
//! changes between two reads is caught by the second.

use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom};

use super::ManifestCore;
use crate::backup::BackupError;
use crate::crypto::encryption::MAX_BLOB_LEN;
use crate::crypto::hash::{Hash32, Sha256Hasher};

/// The most of an entry's body held at once while it is streamed.
const READ_BUFFER: usize = 64 * 1024;

/// Where an entry's body is, and what the MANIFEST says it hashes to once one is admitted.
struct Located {
    offset: u64,
    size: u64,
    hash: Option<Hash32>,
}

/// An artifact's entries by path.
pub(super) struct Entries<S> {
    source: S,
    index: BTreeMap<String, Located>,
}

fn unreadable(error: &io::Error) -> BackupError {
    BackupError::Format(format!("reading the artifact: {error}"))
}

fn missing(path: &str) -> BackupError {
    BackupError::Corrupt(format!("missing entry {path}"))
}

impl<S: Read + Seek> Entries<S> {
    /// Index `source` from its tar headers alone. A path named twice resolves to its last body.
    /// Anything that is not a regular file is left out: the exporter writes nothing else.
    pub(super) fn index(mut source: S) -> Result<Self, BackupError> {
        source
            .seek(SeekFrom::Start(0))
            .map_err(|e| unreadable(&e))?;
        let mut index = BTreeMap::new();
        let mut archive = tar::Archive::new(&mut source);
        for entry in archive.entries_with_seek().map_err(|e| unreadable(&e))? {
            let entry = entry.map_err(|e| unreadable(&e))?;
            let path = entry
                .path()
                .map_err(|e| unreadable(&e))?
                .to_string_lossy()
                .into_owned();
            if entry.header().entry_type() != tar::EntryType::Regular {
                tracing::warn!(%path, "backup: ignored an entry that is not a regular file");
                continue;
            }
            index.insert(
                path,
                Located {
                    offset: entry.raw_file_position(),
                    size: entry.size(),
                    hash: None,
                },
            );
        }
        tracing::debug!(entries = index.len(), "backup: artifact indexed");
        Ok(Self { source, index })
    }

    /// The bytes of `path` before any MANIFEST vouches for them: how the VERSION and the
    /// MANIFEST themselves are read. No more is allocated than the source really holds.
    pub(super) fn read_unauthenticated(&mut self, path: &str) -> Result<Vec<u8>, BackupError> {
        let mut bytes = Vec::new();
        self.each_chunk(path, |chunk| bytes.extend_from_slice(chunk))?;
        Ok(bytes)
    }

    /// Bind the index to the authenticated `core`: every entry it lists must be here at its
    /// size, and one it does not list is authenticated by nothing, so it is dropped once, here,
    /// rather than at each reader.
    pub(super) fn admit(&mut self, core: &ManifestCore) -> Result<(), BackupError> {
        for entry in &core.entries {
            let located = self
                .index
                .get_mut(&entry.path)
                .ok_or_else(|| missing(&entry.path))?;
            if located.size != entry.size || located.hash.is_some_and(|hash| hash != entry.hash) {
                return Err(BackupError::Corrupt(entry.path.clone()));
            }
            located.hash = Some(entry.hash);
        }
        self.index.retain(|path, located| {
            if located.hash.is_none() && path != "VERSION" && path != "MANIFEST.cbor" {
                tracing::warn!(%path, "backup: dropped a file the manifest does not list");
            }
            located.hash.is_some()
        });
        Ok(())
    }

    /// Whether the artifact carries `path`.
    pub(super) fn holds(&self, path: &str) -> bool {
        self.index.contains_key(path)
    }

    /// The hash the MANIFEST commits `path` to, when it lists it.
    pub(super) fn hash_of(&self, path: &str) -> Option<Hash32> {
        self.index.get(path).and_then(|located| located.hash)
    }

    /// Refuse `path` when it is over the bound of a payload that is held whole, by its size alone.
    pub(super) fn hold_whole(&self, path: &str) -> Result<(), BackupError> {
        match self.index.get(path) {
            Some(located) if located.size > MAX_BLOB_LEN as u64 => Err(BackupError::Corrupt(
                format!("{path} is {} bytes, over the limit", located.size),
            )),
            _ => Ok(()),
        }
    }

    /// Every path, in the order the bodies lie in the source.
    pub(super) fn in_order(&self) -> Vec<String> {
        let mut paths: Vec<(u64, &String)> = self
            .index
            .iter()
            .map(|(path, located)| (located.offset, path))
            .collect();
        paths.sort_unstable();
        paths.into_iter().map(|(_, path)| path.clone()).collect()
    }

    /// Stream `path`'s body through `each`, holding [`READ_BUFFER`] of it at a time, and require
    /// it to be the one the MANIFEST lists. What `each` was given is **unverified** until this
    /// returns `Ok`.
    pub(super) fn stream(
        &mut self,
        path: &str,
        mut each: impl FnMut(&[u8]),
    ) -> Result<(), BackupError> {
        let expected = self.hash_of(path).ok_or_else(|| missing(path))?;
        let mut hasher = Sha256Hasher::new();
        self.each_chunk(path, |chunk| {
            hasher.update(chunk);
            each(chunk);
        })?;
        if hasher.finalize() != expected {
            return Err(BackupError::Corrupt(path.to_owned()));
        }
        Ok(())
    }

    /// `path`'s body, verified. For the small records only, never an original.
    pub(super) fn read(&mut self, path: &str) -> Result<Vec<u8>, BackupError> {
        let mut bytes = Vec::new();
        self.stream(path, |chunk| bytes.extend_from_slice(chunk))?;
        Ok(bytes)
    }

    /// Hand `path`'s body to `each` in pieces; a source that ends inside it is corrupt.
    fn each_chunk(&mut self, path: &str, mut each: impl FnMut(&[u8])) -> Result<(), BackupError> {
        let located = self.index.get(path).ok_or_else(|| missing(path))?;
        let mut left = located.size;
        self.source
            .seek(SeekFrom::Start(located.offset))
            .map_err(|e| unreadable(&e))?;
        let mut buffer = vec![0u8; READ_BUFFER];
        while left > 0 {
            let want = usize::try_from(left).map_or(READ_BUFFER, |left| left.min(READ_BUFFER));
            let read = match self.source.read(&mut buffer[..want]) {
                Ok(0) => return Err(BackupError::Corrupt(path.to_owned())),
                Ok(read) => read,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(unreadable(&e)),
            };
            each(&buffer[..read]);
            left -= read as u64;
        }
        Ok(())
    }
}

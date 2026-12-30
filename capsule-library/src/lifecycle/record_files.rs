//! The record files an open reads of each asset: its provenance chain, its sidecar and its sealed
//! metadata. One walk finds them, and each is read once.

use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use capsule_core::crypto::encryption::MAX_BLOB_LEN;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use walkdir::{DirEntry, WalkDir};

use super::SealedMetadata;
use crate::at_once::at_once;
use crate::bounded::read_open;
use crate::library::media_name::{MediaName, Record, classify_path};

/// What tells one state of a file from any other: a write to it moves its change time, and a file
/// that is put in its place has another inode. No program can set the change time to a value of its
/// choice, so unlike the modification time it also tells a file that was copied over with its dates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Identity {
    size: u64,
    /// In nanoseconds since 1970, as is `changed`.
    modified: i64,
    changed: i64,
    inode: u64,
}

impl Identity {
    #[cfg(unix)]
    fn of(meta: &Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let nanos = |secs: i64, nanos: i64| secs.checked_mul(1_000_000_000)?.checked_add(nanos);
        Some(Self {
            size: meta.size(),
            modified: nanos(meta.mtime(), meta.mtime_nsec())?,
            changed: nanos(meta.ctime(), meta.ctime_nsec())?,
            inode: meta.ino(),
        })
    }

    /// No other platform gives a change time here, so no state of a file is known again there.
    #[cfg(not(unix))]
    fn of(_meta: &Metadata) -> Option<Self> {
        None
    }

    /// The later of its two times.
    pub(super) fn newest(&self) -> i64 {
        self.modified.max(self.changed)
    }
}

/// One thing for each of the three record files of an asset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Each<T> {
    pub(super) chain: T,
    pub(super) sidecar: T,
    pub(super) sealed: T,
}

impl<T> Each<T> {
    fn of(&mut self, record: Record) -> Option<&mut T> {
        match record {
            Record::Chain => Some(&mut self.chain),
            Record::Sidecar => Some(&mut self.sidecar),
            Record::SealedMetadata => Some(&mut self.sealed),
            _ => None,
        }
    }
}

/// The state of each record file. `None` for one that is not there.
pub(super) type Identities = Each<Option<Identity>>;

/// A record file as the walk found it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Seen {
    #[default]
    Absent,
    /// It is there. Its state is not known where the platform does not tell it.
    There(Option<Identity>),
}

impl Seen {
    pub(super) fn is_there(self) -> bool {
        matches!(self, Self::There(_))
    }

    /// Whether the file is still in the state `kept`.
    fn is_still(self, kept: Option<Identity>) -> bool {
        match (self, kept) {
            (Self::Absent, None) => true,
            (Self::There(Some(now)), Some(kept)) => now == kept,
            _ => false,
        }
    }
}

/// The record files of one asset in one folder.
#[derive(Debug)]
pub(super) struct RecordSet {
    pub(super) asset_id: Uuid,
    /// Its place in [`Listed::folders`].
    pub(super) folder: usize,
    pub(super) seen: Each<Seen>,
    /// The inode of the first of its files that was listed: the order files are likely to lie in.
    pub(super) inode: u64,
}

impl RecordSet {
    /// Whether every file is still in its state of `kept`, and none has come or gone.
    pub(super) fn is_still(&self, kept: &Identities) -> bool {
        self.seen.chain.is_still(kept.chain)
            && self.seen.sidecar.is_still(kept.sidecar)
            && self.seen.sealed.is_still(kept.sealed)
    }
}

/// All record files below `media/`.
#[derive(Debug, Default)]
pub(super) struct Listed {
    pub(super) folders: Vec<PathBuf>,
    /// By asset, and then by folder.
    pub(super) sets: Vec<RecordSet>,
    /// Whether every folder could be listed to its end.
    pub(super) is_whole: bool,
}

/// How many files are asked for at a time. A disk that seeks is given several to choose from, so that
/// it goes over them in one sweep and joins those side by side. More than about this many a file
/// system does not hand on.
const READERS: usize = 16;

/// How many files are looked at before it is told.
const LOOKED_AT_ONCE: usize = 4096;

/// List the record files below `media`. Only they are looked at, and in the order of their inodes: a
/// disk that has to seek finds many of them side by side, where the order of a listing can be random.
/// `watch` is told how many were looked at, and of how many.
#[tracing::instrument(skip_all, fields(media = %media.display()))]
pub(super) fn list(media: &Path, mut watch: impl FnMut(usize, usize)) -> Listed {
    let mut listed = Listed {
        is_whole: true,
        ..Listed::default()
    };
    let mut files: Vec<(u64, usize, Uuid, Record)> = Vec::new();
    for entry in WalkDir::new(media) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(%error, "records: a folder could not be listed whole");
                listed.is_whole = false;
                continue;
            }
        };
        let Some((asset_id, MediaName::Record(record))) = classify_path(entry.path()) else {
            continue;
        };
        if !matches!(
            record,
            Record::Chain | Record::Sidecar | Record::SealedMetadata
        ) {
            continue;
        }
        let Some(dir) = entry.path().parent() else {
            continue;
        };
        // The walk goes back to a folder after those in it.
        let known = listed.folders.iter().rposition(|known| known == dir);
        let folder = known.unwrap_or_else(|| {
            listed.folders.push(dir.to_path_buf());
            listed.folders.len() - 1
        });
        files.push((inode_of(&entry), folder, asset_id, record));
    }
    files.sort_unstable_by_key(|(inode, ..)| *inode);

    let mut found: Vec<(Uuid, usize, Record, Seen, u64)> = Vec::with_capacity(files.len());
    watch(0, files.len());
    for some in files.chunks(LOOKED_AT_ONCE) {
        // Through a link, as the file is read.
        let looked = at_once(some, READERS, |(_, folder, asset_id, record)| {
            fs::metadata(record.path_in(&listed.folders[*folder], asset_id))
        });
        for ((inode, folder, asset_id, record), meta) in some.iter().zip(looked) {
            match meta {
                Ok(meta) if meta.is_file() => {
                    let seen = Seen::There(Identity::of(&meta));
                    found.push((*asset_id, *folder, *record, seen, *inode));
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::debug!(%asset_id, ?record, %error, "records: a listed file is not to be seen");
                    listed.is_whole = false;
                }
            }
        }
        watch(found.len(), files.len());
    }
    found.sort_unstable_by_key(|(asset_id, folder, .., inode)| (*asset_id, *folder, *inode));
    for (asset_id, folder, record, seen, inode) in found {
        let is_same = (listed.sets.last())
            .is_some_and(|last| last.asset_id == asset_id && last.folder == folder);
        if !is_same {
            listed.sets.push(RecordSet {
                asset_id,
                folder,
                seen: Each::default(),
                inode,
            });
        }
        if let Some(slot) = listed.sets.last_mut().and_then(|set| set.seen.of(record)) {
            *slot = seen;
        }
    }
    tracing::debug!(
        folders = listed.folders.len(),
        sets = listed.sets.len(),
        is_whole = listed.is_whole,
        "records: listed"
    );
    listed
}

#[cfg(unix)]
fn inode_of(entry: &DirEntry) -> u64 {
    walkdir::DirEntryExt::ino(entry)
}

#[cfg(not(unix))]
fn inode_of(_entry: &DirEntry) -> u64 {
    0
}

/// What the record files of one asset in one folder have.
#[derive(Debug)]
pub(super) struct Records {
    pub(super) chain: io::Result<Vec<u8>>,
    pub(super) sidecar: io::Result<Vec<u8>>,
    /// The sealed metadata stays in its file, so only what is held of it is here.
    pub(super) sealed: io::Result<SealedMetadata>,
}

impl Records {
    /// Read the files of `asset_id` in `dir`.
    pub(super) fn read(dir: &Path, asset_id: &Uuid) -> Self {
        #[cfg(test)]
        counting::count(dir, asset_id);
        Self::read_known(dir, asset_id).0
    }

    /// [`read_known`](Self::read_known) of each of `sets`, several at a time.
    pub(super) fn read_all(sets: &[(&Path, Uuid)]) -> Vec<(Self, Option<Identities>)> {
        #[cfg(test)]
        for (dir, asset_id) in sets {
            counting::count(dir, asset_id);
        }
        at_once(sets, READERS, |(dir, asset_id)| {
            Self::read_known(dir, asset_id)
        })
    }

    /// [`read`](Self::read), with the state each file was in while it was read. `None` when that is
    /// not known of one that is there.
    pub(super) fn read_known(dir: &Path, asset_id: &Uuid) -> (Self, Option<Identities>) {
        let path = |record: Record| record.path_in(dir, asset_id);
        let (chain, of_chain) = read_file(&path(Record::Chain), usize::MAX);
        let (sidecar, of_sidecar) = read_file(&path(Record::Sidecar), MAX_BLOB_LEN);
        let (sealed, of_sealed) = read_file(&path(Record::SealedMetadata), MAX_BLOB_LEN);
        let known = of_chain
            .zip(of_sidecar)
            .zip(of_sealed)
            .map(|((chain, sidecar), sealed)| Each {
                chain,
                sidecar,
                sealed,
            });
        let sealed = sealed.map(|bytes| SealedMetadata::new(bytes).written());
        let records = Self {
            chain,
            sidecar,
            sealed,
        };
        (records, known)
    }
}

/// The bytes of the file at `path`, of at most `limit`, and the state it was in from before the first
/// was read until after the last: `Some(None)` for a file that is not there, and `None` where it is not
/// known.
fn read_file(path: &Path, limit: usize) -> (io::Result<Vec<u8>>, Option<Option<Identity>>) {
    let read = || -> io::Result<(Vec<u8>, Option<Identity>)> {
        let file = File::open(path)?;
        let before = Identity::of(&file.metadata()?);
        let bytes = read_open(&file, limit)?;
        let after = file.metadata().ok().as_ref().and_then(Identity::of);
        let known =
            before.filter(|state| after == Some(*state) && state.size == bytes.len() as u64);
        Ok((bytes, known))
    };
    match read() {
        Ok((bytes, known)) => (Ok(bytes), known.map(Some)),
        Err(error) if error.kind() == ErrorKind::NotFound => (Err(error), Some(None)),
        Err(error) => (Err(error), None),
    }
}

#[cfg(test)]
pub(super) mod counting;

#[cfg(test)]
mod tests;

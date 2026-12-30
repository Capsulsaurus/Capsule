//! A copy of the records an open reads, in one file under `index/` (design/filesystem/client, L23).
//!
//! Opening a library reads the chain, the sidecar and the sealed metadata of every asset. Those are
//! small files that lie all over the disk, and a disk that seeks reads a hundred or two of them each
//! second. The copy has them one after another.
//!
//! It decides nothing. An entry is taken only while each file it was made from is in the very state it
//! was read in ([`Identity`](super::record_files::Identity)), and it gives the bytes that file has, so
//! an open does the same with either. Everything else is read from the files, and is copied then.
//! Nothing here fails an open or a write: whatever goes wrong costs time at the next open.
//!
//! The file is a [header](RecordCopy::header) and then entries, each added at the end. An entry is
//! never flushed by itself: one that a power cut takes, or leaves torn, is read from the files again.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, ErrorKind, Read, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use capsule_core::crypto::hash::{Hash32, SHA256_LEN, Sha256Hasher};
use capsule_core::sidecar::library_version::CURRENT_LIBRARY_VERSION;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;
use uuid::Uuid;

use super::SealedMetadata;
use super::record_files::{Identities, Records};
use crate::library::filesystem::Filesystem;
use crate::utils::paths::tmp_path;

/// The name of the copy under `index/`.
const COPY_FILE: &str = "records.cache";

/// The version of the copy's own layout. A copy of another version is made anew.
const COPY_VERSION: u32 = 1;

const MAGIC: &[u8; 16] = b"capsule-records\n";
const HEADER_LEN: usize = MAGIC.len() + 4 + 4 + 16;

/// What an entry starts with: one that counts, and one that was wiped.
const LIVE: [u8; 4] = *b"live";
const DEAD: [u8; 4] = *b"dead";

/// The mark, the length of what follows, the asset and the checksum.
const HEAD_LEN: usize = 4 + 4 + 16 + SHA256_LEN;

/// How much is gathered before it is written, and read at once.
const BLOCK: usize = 1 << 20;

/// A copy with more wiped bytes than live ones is written anew, once it is worth it.
const WORTH_COMPACTING: u64 = if cfg!(test) { 1 << 10 } else { 16 << 20 };

/// How long a file has to have been left alone before it is copied, in nanoseconds. A file system
/// tells the time of a change in steps, of 10 ms on most and 2 s on some. A file that is changed twice
/// within one step has the same state after both, so what was read in between could pass for it.
const SETTLED: i64 = 2_000_000_000;

/// The file systems that keep no change time or no inode, so that a state may come back with other
/// bytes.
const WITHOUT_STATES: &[&str] = &["vfat", "msdos", "exfat"];

/// One asset's records in one folder, and the state of the files they were read from.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Entry {
    /// The folder, from `media/` on. It is compared and never opened.
    pub(super) folder: String,
    #[serde(skip)]
    pub(super) asset_id: Uuid,
    pub(super) states: Identities,
    chain: ByteBuf,
    sidecar: Option<ByteBuf>,
    sealed: Option<(Hash32, u64)>,
}

impl Entry {
    /// The entry of `asset_id` in `folder`, when all of `records` could be read, in `states` that were
    /// left alone long enough by `now`, and there is a chain.
    fn of(
        folder: &str,
        asset_id: Uuid,
        states: Identities,
        records: &Records,
        now: i64,
    ) -> Option<Self> {
        let files = [states.chain, states.sidecar, states.sealed];
        let is_settled =
            (files.iter().flatten()).all(|file| file.newest().saturating_add(SETTLED) <= now);
        if !is_settled {
            return None;
        }
        Some(Self {
            folder: folder.to_owned(),
            asset_id,
            states,
            chain: ByteBuf::from(records.chain.as_ref().ok()?.as_slice()),
            sidecar: (records.sidecar.as_ref().ok()).map(|bytes| ByteBuf::from(bytes.as_slice())),
            sealed: records.sealed.as_ref().ok().and_then(SealedMetadata::held),
        })
    }

    /// The records as reading their files gives them.
    pub(super) fn into_records(self) -> Records {
        Records {
            chain: Ok(self.chain.into_vec()),
            sidecar: self.sidecar.map(ByteBuf::into_vec).ok_or_else(absent),
            sealed: match self.states.sealed {
                Some(_) => Ok(SealedMetadata::of_held(self.sealed)),
                None => Err(absent()),
            },
        }
    }
}

/// What opening a file that is not there says.
fn absent() -> io::Error {
    /// `ENOENT`, on every platform that tells the state of a file.
    const NO_SUCH_FILE: i32 = 2;
    io::Error::from_raw_os_error(NO_SUCH_FILE)
}

/// The asset of an entry, and where it starts.
type Places = Vec<(Uuid, u64)>;

/// What the reader of a [copy](RecordCopy::read) makes of an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Its files are as they were.
    Taken,
    /// It is of a state that is gone.
    Stale,
}

/// The copy of an open library. One that could not be opened, or that this library has none of, does
/// nothing.
#[derive(Debug, Default)]
pub(super) struct RecordCopy {
    file: Option<File>,
    path: PathBuf,
    /// The library's `media/`.
    media: PathBuf,
    header: Vec<u8>,
    /// Where the next entry goes. What is past it in the file is torn.
    end: u64,
    /// Entries that are not written yet. They go to `end`.
    unwritten: Vec<u8>,
    /// Where each entry that may count is, by asset once `is_sorted`.
    places: Places,
    is_sorted: bool,
    live: u64,
    dead: u64,
    /// The sets of files that were written, with the time, oldest first. They are copied once they are
    /// settled.
    waiting: VecDeque<(i64, PathBuf, Uuid)>,
}

impl RecordCopy {
    /// The copy of the library at `root` that `device` made, empty when there is none that this build
    /// can use.
    pub(super) fn open(root: &Path, device: &Uuid) -> Self {
        let filesystem = Filesystem::of(root);
        if !tells_states(&filesystem) {
            tracing::info!(
                ?filesystem,
                "record copy: this file system does not tell whether a file changed; the records are read from their files"
            );
            return Self::default();
        }
        let mut copy = Self::default();
        copy.path = root.join("index").join(COPY_FILE);
        copy.media = root.join("media");
        copy.header = header(device);
        // Of a compaction that was cut.
        let _ = fs::remove_file(tmp_path(&copy.path));
        match copy.begin() {
            Ok(file) => copy.file = Some(file),
            Err(error) => {
                tracing::warn!(path = %copy.path.display(), %error, "record copy: it cannot be used; the records are read from their files");
            }
        }
        copy
    }

    /// Whether there is one that what is [added](Self::add) goes to.
    pub(super) fn is_kept(&self) -> bool {
        self.file.is_some()
    }

    /// Open the file, or make it anew when it is not of this library and version.
    fn begin(&mut self) -> io::Result<File> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.path)?;
        let mut found = Vec::with_capacity(HEADER_LEN);
        (&file).take(HEADER_LEN as u64).read_to_end(&mut found)?;
        if found != self.header {
            if !found.is_empty() {
                tracing::info!("record copy: it is of another library or version; it is made anew");
            }
            file.set_len(0)?;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&self.header)?;
        }
        self.end = HEADER_LEN as u64;
        Ok(file)
    }

    /// Give each entry that is whole to `visit`, in the order they lie in. One that it finds stale is
    /// wiped where `may_wipe`: a folder that could not be read has not lost its files.
    #[tracing::instrument(skip_all, fields(path = %self.path.display()))]
    pub(super) fn read(&mut self, may_wipe: bool, mut visit: impl FnMut(Entry) -> Verdict) {
        let Some(size) = self.file.as_ref().and_then(|file| file.metadata().ok()) else {
            return;
        };
        let size = size.len();
        let (mut taken, mut stale, mut damaged) = (0usize, 0usize, 0usize);
        // Of its own, so that wiping does not move it.
        let reader = File::open(&self.path).and_then(|mut file| {
            file.seek(SeekFrom::Start(self.end))?;
            Ok(BufReader::with_capacity(BLOCK, file))
        });
        let mut reader = match reader {
            Ok(reader) => reader,
            Err(error) => return self.give_up(&error),
        };
        while self.end < size {
            let next = match read_entry(&mut reader, size - self.end) {
                Ok(next) => next,
                Err(error) => {
                    tracing::info!(at = self.end, of = size, %error, "record copy: the rest is torn and is made anew");
                    break;
                }
            };
            let len = (HEAD_LEN + next.payload.len()) as u64;
            let at = self.end;
            self.end += len;
            if next.head.mark == DEAD {
                self.dead += len;
                continue;
            }
            let entry = next.decode(&self.header);
            damaged += usize::from(entry.is_none());
            match entry.map(&mut visit) {
                Some(Verdict::Taken) => {
                    taken += 1;
                    self.live += len;
                    self.places.push((next.head.asset_id, at));
                }
                Some(Verdict::Stale) if !may_wipe => {
                    stale += 1;
                    self.live += len;
                    self.places.push((next.head.asset_id, at));
                }
                found => {
                    stale += usize::from(found.is_some());
                    self.dead += len;
                    if let Err(error) = self.wipe(at, next.payload.len()) {
                        return self.give_up(&error);
                    }
                }
            }
        }
        if self.end < size
            && let Some(file) = &self.file
            && let Err(error) = file.set_len(self.end)
        {
            return self.give_up(&error);
        }
        tracing::info!(taken, stale, damaged, bytes = self.end, "record copy: read");
    }

    /// Add the records of `asset_id` in `dir` as they were read in `states`, if those are settled.
    pub(super) fn add(
        &mut self,
        dir: &Path,
        asset_id: Uuid,
        states: Option<Identities>,
        records: &Records,
    ) {
        let entry = states
            .filter(|_| self.file.is_some())
            .zip(dir.strip_prefix(&self.media).ok().and_then(Path::to_str))
            .and_then(|(states, folder)| Entry::of(folder, asset_id, states, records, now()));
        let Some(entry) = entry else {
            tracing::trace!(%asset_id, "record copy: not copied; its files changed just now or could not be read whole");
            return;
        };
        let mut payload = Vec::new();
        let encoded = ciborium::into_writer(&entry, &mut payload);
        let (Ok(()), Ok(len)) = (encoded, u32::try_from(payload.len())) else {
            return;
        };
        let at = self.end + self.unwritten.len() as u64;
        self.places.push((asset_id, at));
        self.is_sorted = false;
        self.unwritten.extend_from_slice(&LIVE);
        self.unwritten.extend_from_slice(&len.to_le_bytes());
        self.unwritten.extend_from_slice(asset_id.as_bytes());
        let sum = checksum(&self.header, &asset_id, &payload);
        self.unwritten.extend_from_slice(&sum.0);
        self.unwritten.extend_from_slice(&payload);
        self.live += (HEAD_LEN + payload.len()) as u64;
        if self.unwritten.len() >= BLOCK {
            self.write_out();
        }
    }

    /// Take note that the files of `asset_id` in `dir` were written. They are copied from there once
    /// they are settled, by a later call or when the library is closed. Those written last are left to
    /// the next open.
    pub(super) fn changed(&mut self, dir: PathBuf, asset_id: Uuid) {
        if self.file.is_none() {
            return;
        }
        let now = now();
        self.waiting.push_back((now, dir, asset_id));
        self.copy_settled(now);
    }

    fn copy_settled(&mut self, now: i64) {
        while let Some((_, dir, asset_id)) =
            (self.waiting).pop_front_if(|(at, ..)| at.saturating_add(SETTLED) <= now)
        {
            let (records, states) = Records::read_known(&dir, &asset_id);
            self.add(&dir, asset_id, states, &records);
        }
    }

    /// Wipe every entry of `asset_id`, whose files are removed: nothing of a purged photo stays.
    pub(super) fn forget(&mut self, asset_id: &Uuid) {
        self.write_out();
        if !self.is_sorted {
            self.places.sort_unstable();
            self.is_sorted = true;
        }
        let first = self.places.partition_point(|(id, _)| id < asset_id);
        let of_it: Vec<u64> = (self.places[first..].iter())
            .take_while(|(id, _)| id == asset_id)
            .map(|(_, at)| *at)
            .collect();
        for at in of_it {
            let wiped = self.head_at(at).and_then(|head| {
                if head.mark == LIVE {
                    self.wipe(at, head.len)?;
                }
                Ok(())
            });
            if let Err(error) = wiped {
                return self.give_up(&error);
            }
        }
        self.places.retain(|(id, _)| id != asset_id);
    }

    fn head_at(&self, at: u64) -> io::Result<Head> {
        let mut file = self.file.as_ref().ok_or_else(absent)?;
        file.seek(SeekFrom::Start(at))?;
        Head::read(&mut file)
    }

    /// Overwrite the entry at `at`, which has `len` bytes after its head, so that it is passed over.
    fn wipe(&self, at: u64, len: usize) -> io::Result<()> {
        let mut file = self.file.as_ref().ok_or_else(absent)?;
        let mut wiped = vec![0; HEAD_LEN + len];
        wiped[..4].copy_from_slice(&DEAD);
        wiped[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        file.seek(SeekFrom::Start(at))?;
        file.write_all(&wiped)
    }

    /// Write what was added. Not flushed: what a power cut takes is made again.
    pub(super) fn write_out(&mut self) {
        let Some(mut file) = self.file.as_ref() else {
            return;
        };
        if self.unwritten.is_empty() {
            return;
        }
        let written = file
            .seek(SeekFrom::Start(self.end))
            .and_then(|_| file.write_all(&self.unwritten));
        if let Err(error) = written {
            return self.give_up(&error);
        }
        self.end += self.unwritten.len() as u64;
        // Its room is given back: an open library may be long done with writing.
        self.unwritten = Vec::new();
    }

    /// Write the copy anew without what was wiped, once that is more than the rest.
    pub(super) fn compact(&mut self) {
        if self.file.is_none() || self.dead <= self.live.max(WORTH_COMPACTING) {
            return;
        }
        self.write_out();
        let tmp = tmp_path(&self.path);
        match self.compacted(&tmp) {
            Ok((file, places, end)) => {
                tracing::info!(
                    before = self.end,
                    after = end,
                    "record copy: written anew without what was wiped"
                );
                self.file = Some(file);
                self.places = places;
                self.is_sorted = false;
                self.live = end - HEADER_LEN as u64;
                self.dead = 0;
                self.end = end;
            }
            Err(error) => {
                tracing::warn!(%error, "record copy: not compacted; the next open tries again");
                let _ = fs::remove_file(&tmp);
            }
        }
    }

    fn compacted(&mut self, tmp: &Path) -> io::Result<(File, Places, u64)> {
        let old = self.file.as_ref().ok_or_else(absent)?;
        let mut new = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(tmp)?;
        new.write_all(&self.header)?;
        let mut end = HEADER_LEN as u64;
        let mut places = Vec::with_capacity(self.places.len());
        self.places.sort_unstable_by_key(|(_, at)| *at);
        self.is_sorted = false;
        for (asset_id, at) in &self.places {
            let head = self.head_at(*at)?;
            let mut from = old;
            from.seek(SeekFrom::Start(*at))?;
            let len = (HEAD_LEN + head.len) as u64;
            if io::copy(&mut from.take(len), &mut new)? != len {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            places.push((*asset_id, end));
            end += len;
        }
        fs::rename(tmp, &self.path)?;
        Ok((new, places, end))
    }

    /// Use the copy no more in this session. The next open judges what is in it by itself.
    fn give_up(&mut self, error: &io::Error) {
        tracing::warn!(path = %self.path.display(), %error, "record copy: it is not used any more until the next open");
        self.file = None;
        self.unwritten = Vec::new();
        self.places = Vec::new();
        self.waiting = VecDeque::new();
    }
}

impl Drop for RecordCopy {
    fn drop(&mut self) {
        self.copy_settled(now());
        self.write_out();
    }
}

/// Whether `filesystem` tells by a file's state whether it changed.
fn tells_states(filesystem: &Filesystem) -> bool {
    match filesystem {
        Filesystem::Network(_) => false,
        Filesystem::Other(name) => !WITHOUT_STATES.contains(&name.as_str()),
        Filesystem::Unidentified => true,
    }
}

/// What a copy starts with: which library it is of, by the device that made it, and in what layout.
fn header(device: &Uuid) -> Vec<u8> {
    let mut header = MAGIC.to_vec();
    header.extend_from_slice(&COPY_VERSION.to_le_bytes());
    header.extend_from_slice(&u32::from(CURRENT_LIBRARY_VERSION).to_le_bytes());
    header.extend_from_slice(device.as_bytes());
    header
}

/// The checksum of an entry, which belongs to the library of `header` and to no other asset.
fn checksum(header: &[u8], asset_id: &Uuid, payload: &[u8]) -> Hash32 {
    let mut hasher = Sha256Hasher::new();
    hasher.update(header);
    hasher.update(asset_id.as_bytes());
    hasher.update(payload);
    hasher.finalize()
}

#[derive(Debug, Clone, Copy)]
struct Head {
    mark: [u8; 4],
    len: usize,
    asset_id: Uuid,
    sum: Hash32,
}

impl Head {
    fn read(from: &mut impl Read) -> io::Result<Self> {
        let mut mark = [0; 4];
        let mut len = [0; 4];
        let mut asset_id = [0; 16];
        let mut sum = [0; SHA256_LEN];
        from.read_exact(&mut mark)?;
        from.read_exact(&mut len)?;
        from.read_exact(&mut asset_id)?;
        from.read_exact(&mut sum)?;
        if mark != LIVE && mark != DEAD {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "no entry starts here",
            ));
        }
        Ok(Self {
            mark,
            len: u32::from_le_bytes(len) as usize,
            asset_id: Uuid::from_bytes(asset_id),
            sum: Hash32(sum),
        })
    }
}

/// An entry as it lies in the file.
struct Lying {
    head: Head,
    payload: Vec<u8>,
}

impl Lying {
    fn decode(&self, header: &[u8]) -> Option<Entry> {
        let is_whole = checksum(header, &self.head.asset_id, &self.payload) == self.head.sum;
        let mut entry: Entry = is_whole
            .then(|| ciborium::from_reader(self.payload.as_slice()).ok())
            .flatten()?;
        entry.asset_id = self.head.asset_id;
        Some(entry)
    }
}

/// The entry that starts here, of a file with `left` bytes from here on.
fn read_entry(from: &mut impl Read, left: u64) -> io::Result<Lying> {
    let head = Head::read(from)?;
    if (HEAD_LEN + head.len) as u64 > left {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    let mut payload = vec![0; head.len];
    from.read_exact(&mut payload)?;
    Ok(Lying { head, payload })
}

/// Now, in nanoseconds since 1970.
fn now() -> i64 {
    let now = i64::try_from(Timestamp::now().as_nanosecond()).unwrap_or(i64::MAX);
    #[cfg(test)]
    let now = now.saturating_add(clock::ahead());
    now
}

#[cfg(test)]
pub(super) mod clock;

#[cfg(test)]
mod tests;

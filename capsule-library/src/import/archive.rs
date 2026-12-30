//! Import sources that live inside a ZIP archive (SSoT: design/export § Reading Archives).
//!
//! A file inside `takeout-001.zip` has the source path `…/takeout-001.zip/Takeout/…/a.jpg`: the
//! archive's own path followed by the entry's cleaned name. Everything downstream of the scan —
//! planner, executor, streaming window — keeps handling plain paths, and opens them through
//! [`SourceFile`], which reads the entry in place when a path runs through an archive. Nothing is
//! extracted to disk, and memory is bounded by the archive's directory and one inflate window.
//!
//! **An archive is hostile input.** The names are only ever compared and shown; none reaches the
//! file system. An entry must inflate to exactly the size and CRC-32 its directory declares, and
//! the last bytes of one that does not are never handed out. Two entries of one name, an
//! encrypted entry, a link and an unknown compression method are refused.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Take};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::SystemTime;

use capsule_core::domain::CaptureTime;
use flate2::Crc;
use flate2::read::DeflateDecoder;
use jiff::Timestamp;
use jiff::civil::DateTime;
use zip::extra_fields::ExtendedTimestamp;
use zip::{CompressionMethod, ZipArchive};

use crate::import::steady::{SteadyFile, faults, is_unread, may_pass, retried};

/// The size and modification time of an import source, on disk or in an archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceStat {
    pub(crate) len: u64,
    /// `None` where neither the file system nor the archive records one.
    pub(crate) modified: Option<SystemTime>,
}

impl SourceStat {
    /// Look at `path` without reading its bytes.
    pub(crate) fn of(path: &Path) -> io::Result<Self> {
        let found = retried(path, || {
            faults::check(path, faults::Op::Stat, 0)?;
            std::fs::metadata(path)
        });
        match found {
            Ok(meta) => Ok(Self::of_file(&meta)),
            Err(error) => {
                let (_, entry) = find_entry(path, error)?;
                Ok(entry.stat())
            }
        }
    }

    fn of_file(meta: &std::fs::Metadata) -> Self {
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
        }
    }
}

/// The dates of an import source, as its file system or its archive gives them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FileTimes {
    pub(crate) modified: Option<CaptureTime>,
    pub(crate) created: Option<CaptureTime>,
}

impl FileTimes {
    fn of_file(meta: &std::fs::Metadata) -> Self {
        let instant = |time: io::Result<SystemTime>| {
            let at = Timestamp::try_from(time.ok()?).ok()?;
            Some(CaptureTime::utc(at))
        };
        Self {
            modified: instant(meta.modified()),
            created: instant(meta.created()),
        }
    }

    /// The times of an archive entry: those in the `extra` fields of its local header, which are
    /// moments, else the time it was `written` by a clock whose offset nobody recorded.
    fn of_entry(extra: &[u8], written: Option<DateTime>) -> Self {
        let instant = |seconds: Option<u32>| {
            // The field is a signed number; the crate gives its bits.
            let at = Timestamp::from_second(seconds?.cast_signed().into()).ok()?;
            Some(CaptureTime::utc(at))
        };
        let extended = extended_timestamp(extra);
        let given =
            |time: fn(&ExtendedTimestamp) -> Option<u32>| instant(extended.as_ref().and_then(time));
        Self {
            modified: given(ExtendedTimestamp::mod_time)
                .or_else(|| written.map(CaptureTime::Floating)),
            created: given(ExtendedTimestamp::cr_time),
        }
    }
}

/// The id of the extra field that holds an entry's times in UTC.
const EXTENDED_TIMESTAMP: u16 = 0x5455;

/// The UTC times among the `extra` fields of a local header, if it has any that read.
fn extended_timestamp(mut extra: &[u8]) -> Option<ExtendedTimestamp> {
    while let Some((head, rest)) = extra.split_first_chunk::<4>() {
        let id = u16::from_le_bytes([head[0], head[1]]);
        let len = u16::from_le_bytes([head[2], head[3]]);
        let (mut field, rest) = rest.split_at_checked(len.into())?;
        if id == EXTENDED_TIMESTAMP {
            return ExtendedTimestamp::try_from_reader(&mut field, len, true).ok();
        }
        extra = rest;
    }
    None
}

/// An open import source.
#[derive(Debug)]
pub(crate) enum SourceFile {
    /// A file on disk.
    Disk(Box<SteadyFile>),
    /// A file inside an archive.
    Entry(Box<EntryReader>),
}

impl SourceFile {
    /// Open `path`, wherever it is.
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        match SteadyFile::open(path) {
            Ok(file) => Ok(Self::Disk(Box::new(file))),
            Err(error) => {
                let (archive, entry) = find_entry(path, error)?;
                Ok(Self::Entry(Box::new(EntryReader::open(&archive, entry)?)))
            }
        }
    }

    /// The size of the open file.
    pub(crate) fn len(&self) -> io::Result<u64> {
        match self {
            Self::Disk(file) => Ok(file.metadata().len()),
            Self::Entry(entry) => Ok(entry.entry.size),
        }
    }

    /// The size and the modification time the file had when it was opened.
    pub(crate) fn stat(&self) -> SourceStat {
        match self {
            Self::Disk(file) => SourceStat::of_file(file.metadata()),
            Self::Entry(entry) => entry.entry.stat(),
        }
    }

    /// The dates of the open file. One that nothing gives is absent.
    pub(crate) fn times(&self) -> FileTimes {
        match self {
            Self::Disk(file) => FileTimes::of_file(file.metadata()),
            Self::Entry(entry) => entry.times,
        }
    }
}

impl Read for SourceFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Disk(file) => file.read(buf),
            Self::Entry(entry) => entry.read(buf),
        }
    }
}

impl Seek for SourceFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Disk(file) => file.seek(to),
            Self::Entry(entry) => entry.seek(to),
        }
    }
}

/// Read the whole of a small source, refusing one over `limit` bytes.
pub(crate) fn read_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = SourceFile::open(path)?;
    let len = file.len()?;
    if len > limit {
        return Err(invalid(format!("{len} bytes; at most {limit} are read")));
    }
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The archive `path` runs through, or `None` for a path that is wholly on disk.
pub(crate) fn archive_of(path: &Path) -> Option<&Path> {
    path.ancestors()
        .skip(1)
        .find(|a| a.exists())
        .filter(|a| a.is_file())
}

/// The source paths of every file in the archive at `archive`, sorted. Entries that cannot be
/// read are listed too, and fail when opened, so an import reports them by name.
pub(crate) fn list(archive: &Path) -> io::Result<Vec<PathBuf>> {
    Ok(index(archive)?
        .entries
        .keys()
        .map(|name| archive.join(name))
        .collect())
}

/// Whether the first entry of the archive at `path` is inside `folder`, read from its first bytes
/// alone. That is all a download that was cut short still says about what it is. An archive that a
/// lost connection keeps from saying it may be, so it counts as one that is.
pub(crate) fn starts_inside(path: &Path, folder: &str) -> bool {
    let first = || -> io::Result<bool> {
        let mut file = SteadyFile::open(path)?;
        let mut header = [0u8; 30];
        file.read_exact(&mut header)?;
        let mut name = vec![0u8; folder.len() + 1];
        file.read_exact(&mut name)?;
        Ok(header[..4] == *b"PK\x03\x04"
            && name.strip_prefix(folder.as_bytes()) == Some(b"/".as_slice()))
    };
    first().unwrap_or_else(|error| may_pass(&error))
}

/// Drop every cached archive directory. The next access reads them again.
pub(crate) fn forget() {
    cache().clear();
}

// ── The archive's directory ──────────────────────────────────────────────────

/// What the central directory says about one entry.
#[derive(Debug, Clone)]
struct Entry {
    header_start: u64,
    compressed: u64,
    size: u64,
    crc: u32,
    deflated: bool,
    /// What the clock of the machine that wrote it showed. A DOS time has no zone.
    written: Option<DateTime>,
    /// Why this build does not read it.
    refused: Option<&'static str>,
}

impl Entry {
    fn stat(&self) -> SourceStat {
        SourceStat {
            len: self.size,
            modified: self.written.and_then(modified),
        }
    }
}

/// One archive's entries by cleaned name, and the file they were read from.
#[derive(Debug)]
struct Index {
    stamp: SourceStat,
    entries: BTreeMap<PathBuf, Entry>,
}

/// Directories already read, so opening ten thousand entries does not parse one ten thousand
/// times. It holds no file handle, and an archive that changed on disk is read again.
static CACHE: LazyLock<Mutex<HashMap<PathBuf, Arc<Index>>>> = LazyLock::new(Mutex::default);

fn cache() -> std::sync::MutexGuard<'static, HashMap<PathBuf, Arc<Index>>> {
    CACHE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn index(archive: &Path) -> io::Result<Arc<Index>> {
    let file = SteadyFile::open(archive)?;
    let stamp = SourceStat::of_file(file.metadata());
    if let Some(known) = cache().get(archive).filter(|i| i.stamp == stamp) {
        return Ok(Arc::clone(known));
    }
    let zip = ZipArchive::new(BufReader::new(file)).map_err(invalid)?;
    if zip.has_duplicate_names() {
        return Err(invalid("two of its entries have the same name"));
    }
    let mut entries = BTreeMap::new();
    for i in 0..zip.len() {
        let entry = zip.by_index_data(i).map_err(invalid)?;
        if entry.is_dir() {
            continue;
        }
        // A name without the UTF-8 flag is often UTF-8 all the same.
        let name = match std::str::from_utf8(entry.name_raw()) {
            Ok(name) => name.to_owned(),
            Err(_) => entry.name().map_err(invalid)?.into_owned(),
        };
        let method = entry.compression();
        let refused = if entry.encrypted() {
            Some("the archive encrypts it")
        } else if entry.is_symlink() {
            Some("it is a link, not a file")
        } else if !matches!(
            method,
            CompressionMethod::Stored | CompressionMethod::Deflated
        ) {
            Some("its compression method is not supported")
        } else {
            None
        };
        let name = free_name(&entries, clean_name(&name));
        entries.insert(
            name,
            Entry {
                header_start: entry.header_start(),
                compressed: entry.compressed_size(),
                size: entry.size(),
                crc: entry.crc32(),
                deflated: method == CompressionMethod::Deflated,
                written: entry.last_modified().and_then(|at| civil(&at)),
                refused,
            },
        );
    }
    tracing::debug!(
        archive = %archive.display(),
        entries = entries.len(),
        "import: archive directory read"
    );
    let index = Arc::new(Index { stamp, entries });
    cache().insert(archive.to_path_buf(), Arc::clone(&index));
    Ok(index)
}

/// An entry's name as a relative path of ordinary components. Empty and `.` components go; `..`
/// and anything a platform would read as a prefix or a separator is spelled with `_`.
fn clean_name(name: &str) -> PathBuf {
    let cleaned: PathBuf = name
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .map(|part| {
            if part == ".." {
                return "__".to_owned();
            }
            part.replace(|c: char| c.is_control() || matches!(c, '\\' | ':'), "_")
        })
        .collect();
    if cleaned.as_os_str().is_empty() {
        PathBuf::from("_")
    } else {
        cleaned
    }
}

/// `name`, or the first numbered form of it no earlier entry took, so two names that clean to one
/// stay two files.
fn free_name(taken: &BTreeMap<PathBuf, Entry>, name: PathBuf) -> PathBuf {
    if !taken.contains_key(&name) {
        return name;
    }
    let stem = name.file_stem().map_or_default(|s| s.to_string_lossy());
    let ext = name
        .extension()
        .map_or_default(|e| format!(".{}", e.to_string_lossy()));
    (2..=u32::MAX)
        .map(|n| name.with_file_name(format!("{stem} ({n}){ext}")))
        .find(|candidate| !taken.contains_key(candidate))
        .unwrap_or_else(|| name.clone())
}

/// A DOS time as a date and time, where it is one.
fn civil(at: &zip::DateTime) -> Option<DateTime> {
    DateTime::new(
        i16::try_from(at.year()).ok()?,
        i8::try_from(at.month()).ok()?,
        i8::try_from(at.day()).ok()?,
        i8::try_from(at.hour()).ok()?,
        i8::try_from(at.minute()).ok()?,
        i8::try_from(at.second()).ok()?,
        0,
    )
    .ok()
}

/// The time an entry was `written`, read as UTC. That is good enough to order files.
fn modified(written: DateTime) -> Option<SystemTime> {
    let at = jiff::tz::TimeZone::UTC.to_timestamp(written).ok()?;
    // A DOS date starts in 1980, so the seconds are never negative.
    let secs = u64::try_from(at.as_second()).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(secs))
}

/// The entry `path` names, or `missing`, the error the file system gave, when it names none.
fn find_entry(path: &Path, missing: io::Error) -> io::Result<(PathBuf, Entry)> {
    let Some(archive) = archive_of(path) else {
        return Err(missing);
    };
    let Ok(name) = path.strip_prefix(archive) else {
        return Err(missing);
    };
    match index(archive)?.entries.get(name) {
        Some(entry) => Ok((archive.to_path_buf(), entry.clone())),
        None => Err(missing),
    }
}

fn invalid(reason: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

// ── One entry ────────────────────────────────────────────────────────────────

#[derive(Debug)]
enum Body {
    Stored(Take<SteadyFile>),
    Deflated(DeflateDecoder<Take<SteadyFile>>),
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Stored(body) => body.read(buf),
            Self::Deflated(body) => body.read(buf),
        }
    }
}

/// The plain bytes of one entry, inflated as they are read.
///
/// Seeking is allowed so the EXIF reader works on it, and is lazy: seeking backwards starts the
/// entry again and reads up to the position, which costs time and never memory.
#[derive(Debug)]
pub(crate) struct EntryReader {
    archive: PathBuf,
    entry: Entry,
    times: FileTimes,
    data_start: u64,
    body: Body,
    /// How far `body` has been read.
    read_to: u64,
    /// Where the next read starts.
    position: u64,
    crc: Crc,
}

impl EntryReader {
    fn open(archive: &Path, entry: Entry) -> io::Result<Self> {
        if let Some(reason) = entry.refused {
            return Err(invalid(format!(
                "the archive entry cannot be read: {reason}"
            )));
        }
        // The local header repeats the name at its own length, so only it says where data starts.
        let mut file = SteadyFile::open(archive)?;
        file.seek(SeekFrom::Start(entry.header_start))?;
        let mut header = [0u8; 30];
        file.read_exact(&mut header)?;
        if header[..4] != *b"PK\x03\x04" {
            return Err(invalid("the archive's directory points at no entry"));
        }
        let field = |at: usize| u64::from(u16::from_le_bytes([header[at], header[at + 1]]));
        let data_start = entry.header_start + 30 + field(26) + field(28);
        // Only the local header has the time of creation. Times that make no sense are not worth
        // the file.
        let mut extra = Vec::new();
        let read = file
            .seek(SeekFrom::Current(field(26).cast_signed()))
            .and_then(|_| {
                Read::by_ref(&mut file)
                    .take(field(28))
                    .read_to_end(&mut extra)
            });
        if let Err(error) = read {
            if is_unread(&error) {
                return Err(error);
            }
            tracing::debug!(%error, "import: the extra fields of an archive entry do not read");
            extra.clear();
        }
        let times = FileTimes::of_entry(&extra, entry.written);
        let body = body_at(file, data_start, &entry)?;
        let mut reader = Self {
            archive: archive.to_path_buf(),
            entry,
            times,
            data_start,
            body,
            read_to: 0,
            position: 0,
            crc: Crc::new(),
        };
        // No read reaches the end of an entry that has no bytes, so it is held to them here.
        if reader.entry.size == 0 {
            reader.finish()?;
        }
        Ok(reader)
    }

    /// Refuse an entry whose declared bytes were all read and are not what it declares.
    fn finish(&mut self) -> io::Result<()> {
        if self.body.read(&mut [0u8; 1])? != 0 {
            return Err(invalid("the archive entry is longer than it declares"));
        }
        if self.crc.sum() != self.entry.crc {
            return Err(invalid("the archive entry fails its checksum"));
        }
        Ok(())
    }

    /// Read on from `read_to`, holding the entry to its declared size and checksum.
    fn advance(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.entry.size - self.read_to;
        if left == 0 || buf.is_empty() {
            return Ok(0);
        }
        let want = usize::try_from(left).map_or(buf.len(), |left| left.min(buf.len()));
        let n = self.body.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the archive entry is shorter than it declares",
            ));
        }
        self.crc.update(&buf[..n]);
        let reached = self.read_to + n as u64;
        if reached == self.entry.size {
            self.finish()?;
        }
        self.read_to = reached;
        Ok(n)
    }
}

fn body_at(mut file: SteadyFile, start: u64, entry: &Entry) -> io::Result<Body> {
    file.seek(SeekFrom::Start(start))?;
    let raw = file.take(entry.compressed);
    Ok(if entry.deflated {
        Body::Deflated(DeflateDecoder::new(raw))
    } else {
        Body::Stored(raw)
    })
}

impl Read for EntryReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.position >= self.entry.size {
            return Ok(0);
        }
        if self.position < self.read_to {
            self.body = body_at(
                SteadyFile::open(&self.archive)?,
                self.data_start,
                &self.entry,
            )?;
            self.read_to = 0;
            self.crc = Crc::new();
        }
        let mut skipped = [0u8; 8192];
        while self.read_to < self.position {
            let gap = usize::try_from(self.position - self.read_to)
                .map_or(skipped.len(), |gap| gap.min(skipped.len()));
            self.advance(&mut skipped[..gap])?;
        }
        let n = self.advance(buf)?;
        self.position = self.read_to;
        Ok(n)
    }
}

impl Seek for EntryReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::Current(by) => self.position.checked_add_signed(by),
            SeekFrom::End(by) => self.entry.size.checked_add_signed(by),
        };
        self.position = target.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "a seek before the first byte")
        })?;
        Ok(self.position)
    }
}

#[cfg(test)]
mod tests;

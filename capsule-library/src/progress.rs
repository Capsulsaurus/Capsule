//! How far a long task is, for whoever waits for it
//! ([#2125](https://github.com/Capsulsaurus/Capsule/issues/2125)).
//!
//! The task keeps the numbers and tells nobody. A client that shows them holds a clone and takes a
//! [`Snapshot`] as often as it draws, so a task of 300,000 files costs a few additions for each, and a
//! file that takes long does not look like the end of the work.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// What a task is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// It goes through the folders of a source. How many files there are shows at the end.
    Listing,
    /// It looks which stills and clips are one Live Photo.
    Pairing,
    /// It reads the files, to tell which of them the library has.
    Checking,
    /// It looks at the files that are new, for their dates.
    Dating,
    /// It gets ready to import: which files may be copies of each other.
    Preparing,
    /// It imports.
    Importing,
    /// It reads what the library knows of each photo: a check, or a rebuild of the index.
    Records,
    /// A check looks at the originals, and reads them if it was asked to.
    Originals,
    /// A rebuild writes the index.
    Indexing,
    /// It makes thumbnails and previews.
    Previewing,
    /// It writes an export.
    Exporting,
}

/// How much there is to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub struct Amount {
    /// The files.
    pub files: u64,
    /// Their size.
    pub bytes: u64,
}

impl Amount {
    /// `count` files whose size says nothing of how long they take.
    #[must_use]
    pub const fn of_files(count: usize) -> Self {
        Self {
            files: count as u64,
            bytes: 0,
        }
    }
}

/// Where a task is at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// What it does.
    pub phase: Phase,
    /// How often it began something else. Two snapshots of one turn can be compared for a speed.
    pub turn: u64,
    /// What it did in this phase.
    pub done: Amount,
    /// All there is to do in this phase, once that is known. The size is 0 where it says nothing of
    /// how long the phase takes.
    pub total: Option<Amount>,
    /// The file in hand.
    pub current: Option<PathBuf>,
}

/// The numbers of one task. A clone is the same task.
#[derive(Debug, Clone, Default)]
pub struct Progress(Arc<Inner>);

#[derive(Debug, Default)]
struct Inner {
    stage: Mutex<Option<Stage>>,
    files: AtomicU64,
    /// Of the files that are done.
    bytes: AtomicU64,
    /// Of the one that is read and not done.
    part: AtomicU64,
    /// Of each that is read and not done, for a task that reads files ahead of their turn. Only what is
    /// read of the file in hand counts as done.
    ahead: Mutex<HashMap<PathBuf, u64>>,
}

#[derive(Debug)]
struct Stage {
    phase: Phase,
    turn: u64,
    total: Option<Amount>,
    current: Option<PathBuf>,
}

impl Progress {
    /// Where the task is. `None` before it began.
    #[must_use]
    pub fn snapshot(&self) -> Option<Snapshot> {
        // Under the lock, so that the numbers are those of the phase.
        let stage = self.stage();
        let stage = stage.as_ref()?;
        let ahead = self.ahead();
        let in_hand = stage.current.as_ref().and_then(|path| ahead.get(path));
        let read = |number: &AtomicU64| number.load(Ordering::Relaxed);
        Some(Snapshot {
            phase: stage.phase,
            turn: stage.turn,
            done: Amount {
                files: read(&self.0.files),
                bytes: read(&self.0.bytes) + read(&self.0.part) + in_hand.unwrap_or(&0),
            },
            total: stage.total,
            current: stage.current.clone(),
        })
    }

    /// The task begins `phase`, with `total` to do if that is known.
    pub fn begin(&self, phase: Phase, total: Option<Amount>) {
        let mut stage = self.stage();
        let turn = stage.as_ref().map_or(0, |stage| stage.turn + 1);
        *stage = Some(Stage {
            phase,
            turn,
            total,
            current: None,
        });
        for number in [&self.0.files, &self.0.bytes, &self.0.part] {
            number.store(0, Ordering::Relaxed);
        }
        self.ahead().clear();
        drop(stage);
        tracing::debug!(?phase, ?total, "progress: a phase begins");
    }

    /// The file at `path` is in hand.
    pub fn at(&self, path: &Path) {
        if let Some(stage) = &mut *self.stage() {
            let current = stage.current.get_or_insert_default();
            // The room of the last path is used again.
            current.clear();
            current.push(path);
        }
    }

    /// `files` more are done, of `bytes` together, whatever was read of them.
    pub fn done(&self, files: u64, bytes: u64) {
        self.0.part.store(0, Ordering::Relaxed);
        self.0.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.0.files.fetch_add(files, Ordering::Relaxed);
    }

    /// `bytes` are done by now, for a task that counts them for all its files together.
    pub fn reached(&self, bytes: u64) {
        self.0.bytes.store(bytes, Ordering::Relaxed);
    }

    /// `bytes` of the file at `path` are read so far, for a task that reads files ahead of their turn.
    /// They count while the file is [in hand](Self::at) and not before: the rest of the work on it is
    /// still to come, and a small source is read whole while its first files are imported.
    pub fn read(&self, path: &Path, bytes: u64) {
        let mut ahead = self.ahead();
        if let Some(read) = ahead.get_mut(path) {
            // One that is read a second time does not go back.
            *read = bytes.max(*read);
        } else {
            ahead.insert(path.to_path_buf(), bytes);
        }
    }

    /// The files at `paths` are done, `files` of them for the first time, of `bytes` together, whatever
    /// was [`read`](Self::read) of them.
    pub fn finished<'p>(
        &self,
        paths: impl IntoIterator<Item = &'p PathBuf>,
        files: u64,
        bytes: u64,
    ) {
        // Kept until the end, so that nobody sees these bytes twice or not at all.
        let mut ahead = self.ahead();
        for path in paths {
            ahead.remove(path);
        }
        self.0.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.0.files.fetch_add(files, Ordering::Relaxed);
    }

    /// `file`, the one in hand, with what is read of it counted until it is [`done`](Self::done). For
    /// a task that reads one file at a time.
    pub fn reading<R: Read>(&self, file: R) -> impl Read + use<'_, R> {
        Counted {
            file,
            part: &self.0.part,
        }
    }

    fn stage(&self) -> MutexGuard<'_, Option<Stage>> {
        self.0.stage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn ahead(&self) -> MutexGuard<'_, HashMap<PathBuf, u64>> {
        self.0.ahead.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Counted<'p, R> {
    file: R,
    part: &'p AtomicU64,
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.file.read(buffer)?;
        self.part.fetch_add(read as u64, Ordering::Relaxed);
        Ok(read)
    }
}

/// How far back a speed looks. Files differ in size and photos are decoded, so a short look jumps.
const WINDOW: Duration = Duration::from_secs(60);

/// How long a phase runs before it is guessed how long it takes.
const WARM_UP: Duration = Duration::from_secs(5);

/// How fast a task is, from the snapshots that were taken of it. It goes by bytes, because a video is
/// thousands of photos long, and by files where the total has no size.
#[derive(Debug, Clone, Default)]
pub struct Pace {
    turn: u64,
    by_files: bool,
    /// How much was done at a time, a second apart or more. The first is the last one before the
    /// window, so that there is a speed while one large file is in hand.
    marks: VecDeque<(Instant, u64)>,
}

impl Pace {
    /// Take in `snapshot`, which was taken at `now`.
    pub fn see(&mut self, snapshot: &Snapshot, now: Instant) {
        let by_files = snapshot.total.is_none_or(|total| total.bytes == 0);
        if (self.turn, self.by_files) != (snapshot.turn, by_files) {
            *self = Self {
                turn: snapshot.turn,
                by_files,
                marks: VecDeque::new(),
            };
        }
        let is_due = |(at, _): &(Instant, u64)| now.duration_since(*at) >= Duration::from_secs(1);
        if self.marks.back().is_none_or(is_due) {
            self.marks.push_back((now, self.of(snapshot.done)));
        }
        while let Some((second, _)) = self.marks.get(1)
            && now.duration_since(*second) >= WINDOW
        {
            self.marks.pop_front();
        }
    }

    fn of(&self, amount: Amount) -> u64 {
        if self.by_files {
            amount.files
        } else {
            amount.bytes
        }
    }

    /// The thousandths of a byte, or of a file, in a second.
    fn rate(&self, snapshot: &Snapshot, now: Instant) -> Option<u128> {
        let (from, had) = self.marks.front()?;
        let took = now.duration_since(*from);
        if took < WARM_UP {
            return None;
        }
        let done = self.of(snapshot.done).saturating_sub(*had);
        let rate = u128::from(done) * 1_000_000 / took.as_millis();
        (rate > 0).then_some(rate)
    }

    /// The bytes of a second, as of the last minute. `None` while there is too little to go by, and
    /// where the phase does not go by bytes.
    #[must_use]
    pub fn bytes_per_second(&self, snapshot: &Snapshot, now: Instant) -> Option<u64> {
        let rate = self.rate(snapshot, now).filter(|_| !self.by_files)?;
        u64::try_from(rate / 1000).ok()
    }

    /// How long the rest takes at that speed, where there is a total.
    #[must_use]
    pub fn left(&self, snapshot: &Snapshot, now: Instant) -> Option<Duration> {
        let rest = self
            .of(snapshot.total?)
            .saturating_sub(self.of(snapshot.done));
        let seconds = u128::from(rest) * 1000 / self.rate(snapshot, now)?;
        Some(Duration::from_secs(u64::try_from(seconds).ok()?))
    }
}

#[cfg(test)]
mod tests;

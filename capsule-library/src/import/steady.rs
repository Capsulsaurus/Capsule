//! Reads of an import source that outlast a short failure (SSoT: import/pipeline § Scan & Extract,
//! rule S10).
//!
//! The source of a large import is often a network mount, where a read fails for a moment while the
//! connection is made again. Such a read is tried again, a stated number of times. An answer that
//! will not change, such as a file that is not there, is given at once.
//!
//! Every read of a source goes through here: [`retried`] for one call, and [`SteadyFile`] for the
//! bytes of a file.

use std::collections::VecDeque;
use std::fs::{File, Metadata};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// How long to wait before each further attempt. A read is tried once more than there are waits,
/// so for 7 seconds at the most, beside the time the system itself takes to fail.
const WAITS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
/// How long where the connection is not what fails: another file of the same disk reads, or
/// [`SEVERAL`] files in a row were given up after the full wait.
const SHORT_WAITS: [Duration; 3] = [Duration::from_millis(20); 3];
const SEVERAL: u32 = 5;

/// How many files were given up since one was read.
static GIVEN_UP: AtomicU32 = AtomicU32::new(0);

/// The last files that were read, of any source, newest first, with the file system each is on.
static READ_WELL: Mutex<VecDeque<(PathBuf, Option<u64>)>> = Mutex::new(VecDeque::new());
const REMEMBERED: usize = 32;

/// Forget what the reads before a run say of the connection, which may be another one now.
pub(crate) fn begin() {
    GIVEN_UP.store(0, Ordering::Relaxed);
}

fn read_well() -> MutexGuard<'static, VecDeque<(PathBuf, Option<u64>)>> {
    READ_WELL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Up to `most` files in the folder `source` or below it that were read in this process, newest
/// first, each once. One that is not there any more, as after it was moved into the library, is left
/// out.
pub(crate) fn read_well_below(source: &Path, most: usize) -> Vec<PathBuf> {
    let below: Vec<PathBuf> = read_well()
        .iter()
        .filter(|(path, _)| path.starts_with(source))
        .map(|(path, _)| path.clone())
        .collect();
    let is_there = |path: &PathBuf| {
        !std::fs::symlink_metadata(path).is_err_and(|error| error.kind() == ErrorKind::NotFound)
    };
    below.into_iter().filter(is_there).take(most).collect()
}

/// Read the start of the file at `path` from its disk, once, past what the system has in memory.
/// Returns how much there was.
pub(crate) fn read_from_disk(path: &Path) -> io::Result<usize> {
    faults::check(path, faults::Op::Open, 0)?;
    let mut file = File::open(path)?;
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{Advice, fadvise};
        // Only advice: where it is not taken, a file that was not read yet still tells.
        let _ = fadvise(&file, 0, None, Advice::DontNeed);
    }
    faults::check(path, faults::Op::Read, 0)?;
    file.read(&mut [0; 4096])
}

/// The file system `path` is on, by its nearest folder that can be looked at.
fn device_of(path: &Path) -> Option<u64> {
    path.ancestors()
        .find_map(|at| std::fs::metadata(at).ok())
        .and_then(|metadata| device(&metadata))
}

/// Whether a file that was read before, on the disk of `path`, reads now. Then what fails is `path`.
fn another_reads(path: &Path) -> bool {
    let device = device_of(path);
    let others: Vec<PathBuf> = read_well()
        .iter()
        .filter(|(other, on)| *on == device && other != path)
        .map(|(other, _)| other.clone())
        .collect();
    for other in others {
        match read_from_disk(&other) {
            Ok(_) => return true,
            Err(error) if may_pass(&error) => return false,
            // Moved, or deleted.
            Err(_) => {}
        }
    }
    false
}

fn waits_for(path: &Path) -> [Duration; 3] {
    if GIVEN_UP.load(Ordering::Relaxed) >= SEVERAL || another_reads(path) {
        SHORT_WAITS
    } else {
        WAITS
    }
}

#[cfg(unix)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "not every platform names the file system"
)]
pub(crate) fn device(metadata: &Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    Some(metadata.dev())
}

#[cfg(not(unix))]
pub(crate) fn device(_: &Metadata) -> Option<u64> {
    None
}

/// The system's codes for a failed device or connection that have no [`ErrorKind`] of their own.
#[cfg(windows)]
const PASSING_CODES: &[i32] = &[
    53,   // ERROR_BAD_NETPATH
    59,   // ERROR_UNEXP_NET_ERR
    64,   // ERROR_NETNAME_DELETED
    121,  // ERROR_SEM_TIMEOUT
    1117, // ERROR_IO_DEVICE
];
#[cfg(target_os = "linux")]
const PASSING_CODES: &[i32] = &[
    5,   // EIO
    112, // EHOSTDOWN
    121, // EREMOTEIO
];
#[cfg(not(any(windows, target_os = "linux")))]
const PASSING_CODES: &[i32] = &[
    5,  // EIO
    64, // EHOSTDOWN
];

/// Whether the same read may work a moment later.
pub(crate) fn may_pass(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::TimedOut
            | ErrorKind::WouldBlock
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionRefused
            | ErrorKind::NotConnected
            | ErrorKind::BrokenPipe
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::NetworkDown
            | ErrorKind::StaleNetworkFileHandle
            | ErrorKind::ResourceBusy
    ) || error
        .raw_os_error()
        .is_some_and(|code| PASSING_CODES.contains(&code))
}

/// Do `read`, of the source at `path`, and do it again while it fails in a way that may pass.
///
/// # Errors
///
/// The last failure.
pub(crate) fn retried<T>(path: &Path, read: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    retried_after(path, None, read)
}

/// [`retried`], where the first attempt was made already and failed with `failed`.
fn retried_after<T>(
    path: &Path,
    failed: Option<io::Error>,
    mut read: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let mut last = match failed.map_or_else(&mut read, Err) {
        Err(error) if may_pass(&error) => error,
        settled => return settled,
    };
    for (attempt, wait) in (2..).zip(waits_for(path)) {
        tracing::warn!(
            path = %path.display(),
            error = %last,
            attempt,
            wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            "import: a read of the source failed; trying it again"
        );
        faults::pause(path, wait);
        match read() {
            Err(error) if may_pass(&error) => last = error,
            settled => return settled,
        }
    }
    GIVEN_UP.fetch_add(1, Ordering::Relaxed);
    tracing::error!(path = %path.display(), error = %last, "import: a read of the source was given up");
    Err(last)
}

/// A file on disk whose reads go on over a short failure.
///
/// After one it is opened again, because a handle on a network mount can be dead for good once the
/// connection was lost. It must then have the size and the modification time it had, so that no
/// read is ever put together from two versions of a file.
#[derive(Debug)]
pub(crate) struct SteadyFile {
    path: PathBuf,
    file: File,
    /// As it was when it was first opened.
    metadata: Metadata,
    /// Where the next read starts.
    position: u64,
}

impl SteadyFile {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let (file, metadata) = retried(path, || open(path))?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            metadata,
            position: 0,
        })
    }

    /// What the file system said of the file when it was opened.
    pub(crate) fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    /// Do `read` on the file at the position it is to start from.
    fn steadily<T>(&mut self, mut read: impl FnMut(&mut File) -> io::Result<T>) -> io::Result<T> {
        let first = faults::check(&self.path, faults::Op::Read, self.position)
            .and_then(|()| read(&mut self.file));
        let error = match first {
            Err(error) if may_pass(&error) => error,
            settled => return settled,
        };
        let (path, metadata, position) = (&self.path, &self.metadata, self.position);
        let (file, value) = retried_after(path, Some(error), || {
            let (mut file, now) = open(path)?;
            if now.len() != metadata.len() || now.modified().ok() != metadata.modified().ok() {
                return Err(io::Error::other("it changed while it was read"));
            }
            file.seek(SeekFrom::Start(position))?;
            faults::check(path, faults::Op::Read, position)?;
            let value = read(&mut file)?;
            Ok((file, value))
        })?;
        self.file = file;
        Ok(value)
    }
}

fn open(path: &Path) -> io::Result<(File, Metadata)> {
    faults::check(path, faults::Op::Open, 0)?;
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    Ok((file, metadata))
}

impl Read for SteadyFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.steadily(|file| file.read(buf))?;
        faults::count(&self.path, read);
        if read > 0 {
            GIVEN_UP.store(0, Ordering::Relaxed);
            if self.position == 0 {
                let mut well = read_well();
                well.retain(|(path, _)| *path != self.path);
                well.truncate(REMEMBERED - 1);
                well.push_front((self.path.clone(), device(&self.metadata)));
            }
        }
        self.position += read as u64;
        Ok(read)
    }
}

impl Seek for SteadyFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.position = self.steadily(|file| file.seek(to))?;
        Ok(self.position)
    }
}

/// Whether `error` says that a file could not be read, and not what is wrong with its bytes. Whoever
/// reads asks again after an interruption, and a seek to nowhere is what a damaged file asks for.
pub(crate) fn is_unread(error: &io::Error) -> bool {
    !matches!(
        error.kind(),
        ErrorKind::InvalidData
            | ErrorKind::UnexpectedEof
            | ErrorKind::InvalidInput
            | ErrorKind::Interrupted
    )
}

/// Why a file waits for `other`, which could not be read for `reason`, and what to do about it.
pub(crate) fn waits_on(other: &Path, reason: &str) -> String {
    format!(
        "{} could not be read: {reason}. Run the same command again. If that file never reads, leave \
         it out with --exclude, and this one is imported without it",
        other.display()
    )
}

/// What `parse` makes of `file`, unless a read of the file failed.
///
/// A parser takes a failed read for the end of what there is, or for a damaged file. What it then says
/// is not what the file says, and must not be signed.
///
/// # Errors
///
/// The read that failed.
pub(crate) fn unless_unread<R, T>(file: R, parse: impl FnOnce(Noting<R>) -> T) -> io::Result<T> {
    let failed = Arc::new(Mutex::new(None));
    let parsed = parse(Noting {
        inner: file,
        failed: Arc::clone(&failed),
    });
    let failed = failed.lock().unwrap_or_else(PoisonError::into_inner).take();
    failed.map_or(Ok(parsed), Err)
}

/// A reader that keeps the first failure of [`unless_unread`]. The file is not asked again after one,
/// because it was tried for seconds and a parser looks at a file more than once.
pub(crate) struct Noting<R> {
    inner: R,
    /// Shared, because a parser may take the reader and keep it.
    failed: Arc<Mutex<Option<io::Error>>>,
}

impl<R> Noting<R> {
    fn note<T>(&mut self, call: impl FnOnce(&mut R) -> io::Result<T>) -> io::Result<T> {
        let mut failed = self.failed.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(failed) = &*failed {
            return Err(failed.kind().into());
        }
        call(&mut self.inner).map_err(|error| {
            if !is_unread(&error) {
                return error;
            }
            let kind = error.kind();
            *failed = Some(error);
            kind.into()
        })
    }
}

impl<R: Read> Read for Noting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.note(|inner| inner.read(buf))
    }
}

impl<R: Seek> Seek for Noting<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.note(|inner| inner.seek(to))
    }
}

/// Failures of the source, for the tests to inject. Nothing of it is in a build that is not a test.
#[cfg(not(test))]
pub(crate) mod faults {
    use std::io;
    use std::path::Path;

    #[derive(Clone, Copy)]
    pub(crate) enum Op {
        Open,
        Read,
        List,
        Stat,
    }

    #[inline]
    pub(crate) fn check(_: &Path, _: Op, _: u64) -> io::Result<()> {
        Ok(())
    }

    #[inline]
    pub(crate) fn count(_: &Path, _: usize) {}

    pub(crate) fn pause(_: &Path, wait: std::time::Duration) {
        std::thread::sleep(wait);
    }
}

/// Failures of the source, for the tests to inject. They are found by path, because an import reads
/// on many threads, and each test has a folder of its own.
#[cfg(test)]
pub(crate) mod faults;

#[cfg(test)]
mod tests;

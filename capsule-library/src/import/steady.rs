//! Reads of an import source that outlast a short failure (SSoT: import/pipeline § Scan & Extract,
//! rule S10).
//!
//! The source of a large import is often a network mount, where a read fails for a moment while the
//! connection is made again. Such a read is tried again, a stated number of times. An answer that
//! will not change, such as a file that is not there, is given at once.
//!
//! Every read of a source goes through here: [`retried`] for one call, and [`SteadyFile`] for the
//! bytes of a file.

use std::fs::{File, Metadata};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long to wait before each further attempt. A read is tried once more than there are waits,
/// so for 7 seconds at the most, beside the time the system itself takes to fail.
const WAITS: [Duration; 3] = if cfg!(test) {
    [Duration::ZERO; 3]
} else {
    [
        Duration::from_secs(1),
        Duration::from_secs(2),
        Duration::from_secs(4),
    ]
};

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
    for (attempt, wait) in (2..).zip(WAITS) {
        tracing::warn!(
            path = %path.display(),
            error = %last,
            attempt,
            wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            "import: a read of the source failed; trying it again"
        );
        std::thread::sleep(wait);
        match read() {
            Err(error) if may_pass(&error) => last = error,
            settled => return settled,
        }
    }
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
}

/// Failures of the source, for the tests to inject. They are found by path, because an import reads
/// on many threads, and each test has a folder of its own.
#[cfg(test)]
pub(crate) mod faults;

#[cfg(test)]
mod tests;

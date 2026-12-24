//! Writing a file under a temporary name and giving it its own (rules R2, R3 and R12).
//!
//! A run can be killed between any two steps here, and the next one starts from what is left. So a
//! temporary file is always a new file, which no finished one shares its bytes with, and a file
//! gets its name in one step that replaces nothing, where the system has such a step.

use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::Path;

use sha2::{Digest as _, Sha256};

/// Begin the temporary file at `path`. One that an earlier run left is removed and never written
/// into, because it may be another name of a file that is finished.
pub(super) fn begin(path: &Path) -> io::Result<File> {
    discard(path)?;
    step();
    File::create_new(path)
}

/// Remove a temporary file, if there is one.
pub(super) fn discard(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// A way to move a file to a name that must be free.
type Way = fn(&Path, &Path) -> io::Result<()>;

/// The ways, best first. One the file system does not have fails and the next is tried.
const WAYS: [Way; 3] = [rename_to_free_name, link_and_unlink, look_and_rename];

/// Move `from` to `to` without replacing what is there.
///
/// Only the last way leaves a moment in which a file put at `to` is replaced: a file system with
/// neither a rename that refuses nor links, as exFAT can be.
///
/// # Errors
///
/// [`io::ErrorKind::AlreadyExists`] when there is something at `to`.
pub(super) fn move_to_free_name(from: &Path, to: &Path) -> io::Result<()> {
    let mut last = io::Error::from(io::ErrorKind::Unsupported);
    for way in WAYS.iter().skip(ways_skipped()) {
        match way(from, to) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                tracing::trace!(%error, "export: the destination has no such move");
                last = error;
            }
            ended => return ended,
        }
    }
    Err(last)
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
fn rename_to_free_name(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};

    Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
fn rename_to_free_name(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

fn link_and_unlink(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)?;
    step();
    // The file has its name, whatever comes of the other one, which the next file removes.
    if let Err(error) = fs::remove_file(from) {
        tracing::warn!(%error, "export: the temporary name of a finished file stays for now");
    }
    Ok(())
}

fn look_and_rename(from: &Path, to: &Path) -> io::Result<()> {
    match fs::symlink_metadata(to) {
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::rename(from, to),
        Err(error) => Err(error),
    }
}

/// The SHA-256 of the file at `path`, in hexadecimal.
pub(super) fn digest(path: &Path) -> io::Result<String> {
    let (mut file, mut digest) = (File::open(path)?, Sha256::new());
    let mut held = vec![0; 64 * 1024];
    loop {
        match file.read(&mut held)? {
            0 => return Ok(hex::encode(digest.finalize())),
            read => digest.update(&held[..read]),
        }
    }
}

/// Whether the file `whole` starts with every byte of the file `start`.
pub(super) fn starts_with(whole: &Path, start: &Path) -> io::Result<bool> {
    let (mut whole, mut start) = (File::open(whole)?, File::open(start)?);
    let mut left = start.metadata()?.len();
    if left > whole.metadata()?.len() {
        return Ok(false);
    }
    let (mut ours, mut theirs) = (vec![0; 64 * 1024], vec![0; 64 * 1024]);
    while left > 0 {
        let next = usize::try_from(left).map_or(ours.len(), |left| left.min(ours.len()));
        whole.read_exact(&mut ours[..next])?;
        start.read_exact(&mut theirs[..next])?;
        if ours[..next] != theirs[..next] {
            return Ok(false);
        }
        left -= next as u64;
    }
    Ok(true)
}

/// A point at which a test can kill the run.
#[cfg(not(test))]
#[inline]
pub(super) fn step() {}

#[cfg(not(test))]
fn ways_skipped() -> usize {
    0
}

#[cfg(test)]
pub(super) use self::kill::{step, ways_skipped};

#[cfg(test)]
pub(super) mod kill {
    use std::cell::Cell;

    thread_local! {
        static LEFT: Cell<Option<usize>> = const { Cell::new(None) };
        static SKIPPED: Cell<usize> = const { Cell::new(0) };
    }

    /// What the panic of a killed run says.
    pub(in crate::export) struct Killed;

    pub(in crate::export) fn step() {
        match LEFT.get() {
            Some(0) => {
                LEFT.set(None);
                std::panic::resume_unwind(Box::new(Killed));
            }
            left => LEFT.set(left.map(|left| left - 1)),
        }
    }

    pub(in crate::export) fn ways_skipped() -> usize {
        SKIPPED.get()
    }

    /// Run `run`, which is killed at its step `at` if it has that many. `skipped` ways of moving
    /// a file are not there.
    pub(in crate::export) fn killed_at<T>(
        at: usize,
        skipped: usize,
        run: impl FnOnce() -> T,
    ) -> Option<T> {
        LEFT.set(Some(at));
        SKIPPED.set(skipped);
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
        LEFT.set(None);
        SKIPPED.set(0);
        match ended {
            Ok(ended) => Some(ended),
            Err(why) if why.is::<Killed>() => None,
            Err(why) => std::panic::resume_unwind(why),
        }
    }
}

#[cfg(test)]
mod tests;

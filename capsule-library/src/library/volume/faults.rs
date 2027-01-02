//! Failures that a test puts in the way of every write to a library.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The system's code for a full volume, and for a device that fails.
#[cfg(unix)]
pub(crate) const FULL: i32 = 28;
#[cfg(unix)]
pub(crate) const BROKEN: i32 = 5;
#[cfg(not(unix))]
pub(crate) const FULL: i32 = 112;
#[cfg(not(unix))]
pub(crate) const BROKEN: i32 = 1117;

/// By the folder: the code, and how many writes go through first.
static FAULTS: Mutex<BTreeMap<PathBuf, (i32, u32)>> = Mutex::new(BTreeMap::new());

fn all() -> MutexGuard<'static, BTreeMap<PathBuf, (i32, u32)>> {
    FAULTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Let each write in `root` and below fail with `code` after `passes` that succeed.
pub(crate) fn fail(root: &Path, code: i32, passes: u32) {
    all().insert(root.to_path_buf(), (code, passes));
}

pub(crate) fn check(path: &Path) -> io::Result<()> {
    let mut faults = all();
    let Some(folder) = path.ancestors().find(|folder| faults.contains_key(*folder)) else {
        return Ok(());
    };
    let (code, passes) = faults.get_mut(folder).expect("it was just found");
    if *passes > 0 {
        *passes -= 1;
        return Ok(());
    }
    Err(io::Error::from_raw_os_error(*code))
}

/// The libraries whose temporary files are said to be on another volume.
static APART: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// Say that temporary files are on another volume than the library at `root`. On the disk of a test
/// they are mostly on the same.
pub(crate) fn set_apart(root: &Path) {
    let mut apart = APART.lock().unwrap_or_else(PoisonError::into_inner);
    apart.insert(root.to_path_buf());
}

pub(crate) fn are_apart(root: &Path) -> bool {
    let apart = APART.lock().unwrap_or_else(PoisonError::into_inner);
    apart.contains(root)
}

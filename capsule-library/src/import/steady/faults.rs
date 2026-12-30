//! Failures that a test puts in the way of a read, and the count of what was read.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    Open,
    Read,
    List,
    Stat,
}

struct Fault {
    path: PathBuf,
    op: Op,
    /// Only a read that starts here or later fails.
    from: u64,
    /// How many attempts are let through first.
    passes: u32,
    /// How many more times.
    left: u32,
    /// The source that is gone from the first failure on.
    takes: Option<PathBuf>,
    /// Whether it holds for every file below the path too.
    below: bool,
}

static FAULTS: Mutex<Vec<Fault>> = Mutex::new(Vec::new());

/// How many bytes were read of each file.
static READ: Mutex<BTreeMap<PathBuf, u64>> = Mutex::new(BTreeMap::new());

fn read_counts() -> MutexGuard<'static, BTreeMap<PathBuf, u64>> {
    READ.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn count(path: &Path, bytes: usize) {
    *read_counts().entry(path.to_path_buf()).or_default() += bytes as u64;
    let edit = {
        let mut edits = edits();
        let due = edits.get_mut(path).is_some_and(|(after, _)| {
            let is_due = *after <= bytes as u64;
            *after = after.saturating_sub(bytes as u64);
            is_due
        });
        due.then(|| edits.remove(path)).flatten()
    };
    if let Some((_, edit)) = edit {
        std::fs::write(path, edit).expect("the test edits its file");
    }
}

/// How long the reads of each path would have waited. No test waits.
static PAUSES: Mutex<BTreeMap<PathBuf, Duration>> = Mutex::new(BTreeMap::new());

pub(crate) fn pause(path: &Path, wait: Duration) {
    let mut pauses = PAUSES.lock().unwrap_or_else(PoisonError::into_inner);
    *pauses.entry(path.to_path_buf()).or_default() += wait;
}

/// How long the reads of `path` would have waited so far.
pub(crate) fn paused(path: &Path) -> Duration {
    let pauses = PAUSES.lock().unwrap_or_else(PoisonError::into_inner);
    pauses.get(path).copied().unwrap_or_default()
}

/// What a file is overwritten with, and how many more bytes of it are read before that.
type Edits = BTreeMap<PathBuf, (u64, Vec<u8>)>;

static EDITS: Mutex<Edits> = Mutex::new(BTreeMap::new());

fn edits() -> MutexGuard<'static, Edits> {
    EDITS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Let somebody save `bytes` as the file at `path` while it is read for the next time.
pub(crate) fn edit_during_read(path: &Path, bytes: &[u8]) {
    edit_after(path, 0, bytes);
}

/// [`edit_during_read`], once `after` more bytes of the file were read.
pub(crate) fn edit_after(path: &Path, after: u64, bytes: &[u8]) {
    edits().insert(path.to_path_buf(), (after, bytes.to_vec()));
}

/// How many bytes were read of the file at `path`, those read again included.
pub(crate) fn bytes_read(path: &Path) -> u64 {
    read_counts().get(path).copied().unwrap_or_default()
}

fn all() -> MutexGuard<'static, Vec<Fault>> {
    FAULTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Let the next `times` attempts at `op` on `path` fail as those of a lost connection do.
pub(crate) fn fail(path: &Path, op: Op, times: u32) {
    fail_from(path, op, 0, times);
}

/// [`fail`], for the reads that start at the byte `from` or after it.
pub(crate) fn fail_from(path: &Path, op: Op, from: u64, times: u32) {
    put(path, op, from, 0, times);
}

/// [`fail`], once `passes` attempts succeeded.
pub(crate) fn fail_after(path: &Path, op: Op, passes: u32, times: u32) {
    put(path, op, 0, passes, times);
}

fn put(path: &Path, op: Op, from: u64, passes: u32, times: u32) {
    all().push(Fault {
        path: path.to_path_buf(),
        op,
        from,
        passes,
        left: times,
        takes: None,
        below: false,
    });
}

/// Let `source` go away when `op` on `path`, a file in it, is attempted after `passes` attempts that
/// succeed.
pub(crate) fn lose(source: &Path, path: &Path, op: Op, passes: u32) {
    all().push(Fault {
        path: path.to_path_buf(),
        op,
        from: 0,
        passes,
        left: u32::MAX,
        takes: Some(source.to_path_buf()),
        below: false,
    });
}

/// Let the disk of `source` fail: each file in it opens, as the system has the folder in memory, and
/// none can be read.
pub(crate) fn break_disk(source: &Path) {
    all().push(Fault {
        path: source.to_path_buf(),
        op: Op::Read,
        from: 0,
        passes: 0,
        left: u32::MAX,
        takes: None,
        below: true,
    });
}

pub(crate) fn check(path: &Path, op: Op, at: u64) -> io::Result<()> {
    let mut faults = all();
    let fault = faults.iter_mut().find(|f| {
        let is_it = f.path == path || (f.below && path.starts_with(&f.path));
        is_it && f.op == op && at >= f.from && f.left > 0
    });
    let Some(fault) = fault else {
        return Ok(());
    };
    if fault.passes > 0 {
        fault.passes -= 1;
        return Ok(());
    }
    fault.left -= 1;
    if let Some(source) = fault.takes.take() {
        faults.push(Fault {
            path: source,
            op: Op::Stat,
            from: 0,
            passes: 0,
            left: u32::MAX,
            takes: None,
            below: false,
        });
    }
    Err(io::Error::from_raw_os_error(super::PASSING_CODES[0]))
}

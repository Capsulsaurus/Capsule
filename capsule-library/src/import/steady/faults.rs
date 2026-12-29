//! Failures that a test puts in the way of a read.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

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
    /// How many more times.
    left: u32,
}

static FAULTS: Mutex<Vec<Fault>> = Mutex::new(Vec::new());

fn all() -> MutexGuard<'static, Vec<Fault>> {
    FAULTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Let the next `times` attempts at `op` on `path` fail as those of a lost connection do.
pub(crate) fn fail(path: &Path, op: Op, times: u32) {
    fail_from(path, op, 0, times);
}

/// [`fail`], for the reads that start at the byte `from` or after it.
pub(crate) fn fail_from(path: &Path, op: Op, from: u64, times: u32) {
    all().push(Fault {
        path: path.to_path_buf(),
        op,
        from,
        left: times,
    });
}

pub(crate) fn check(path: &Path, op: Op, at: u64) -> io::Result<()> {
    let mut faults = all();
    let fault = faults
        .iter_mut()
        .find(|f| f.path == path && f.op == op && at >= f.from && f.left > 0);
    let Some(fault) = fault else {
        return Ok(());
    };
    fault.left -= 1;
    Err(io::Error::from_raw_os_error(super::PASSING_CODES[0]))
}

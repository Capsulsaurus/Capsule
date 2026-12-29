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
    /// How many attempts are let through first.
    passes: u32,
    /// How many more times.
    left: u32,
    /// The source that is gone from the first failure on.
    takes: Option<PathBuf>,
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
        passes: 0,
        left: times,
        takes: None,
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
        });
    }
    Err(io::Error::from_raw_os_error(super::PASSING_CODES[0]))
}

//! Which record files were read on this thread.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

thread_local! {
    static READ: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn count(path: &Path) {
    READ.with_borrow_mut(|read| read.push(path.to_path_buf()));
}

/// What `work` gives, and the record files that were read for it and are there.
pub(in crate::lifecycle) fn reads<T>(work: impl FnOnce() -> T) -> (T, Vec<PathBuf>) {
    READ.take();
    let done = work();
    let mut read = READ.take();
    read.retain(|path| path.exists());
    (done, read)
}

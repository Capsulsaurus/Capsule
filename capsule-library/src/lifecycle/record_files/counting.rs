//! Which record files were read for this thread.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::library::media_name::Record;

thread_local! {
    static READ: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn count(dir: &Path, asset_id: &Uuid) {
    let files = [Record::Chain, Record::Sidecar, Record::SealedMetadata]
        .map(|record| record.path_in(dir, asset_id));
    READ.with_borrow_mut(|read| read.extend(files));
}

/// What `work` gives, and the record files that were read for it and are there.
pub(in crate::lifecycle) fn reads<T>(work: impl FnOnce() -> T) -> (T, Vec<PathBuf>) {
    READ.take();
    let done = work();
    let mut read = READ.take();
    read.retain(|path| path.exists());
    (done, read)
}

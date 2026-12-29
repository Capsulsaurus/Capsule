//! How much room a test says there is, by the folder it says it of.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

static ROOM: Mutex<BTreeMap<PathBuf, u64>> = Mutex::new(BTreeMap::new());

fn all() -> MutexGuard<'static, BTreeMap<PathBuf, u64>> {
    ROOM.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Say that `bytes` are free in the folder `root` and below.
pub(crate) fn say(root: &Path, bytes: u64) {
    all().insert(root.to_path_buf(), bytes);
}

pub(super) fn below(path: &Path) -> Option<u64> {
    let said = all();
    path.ancestors()
        .find_map(|folder| said.get(folder).copied())
}

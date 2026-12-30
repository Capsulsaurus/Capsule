//! The originals that lie in a folder, by the asset they are named for.
//!
//! The ending of an original is in no record, so its folder tells it. A folder can have the files of
//! many thousand photos, and to list it for each of them takes the square of their number.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::{fs, io};

use uuid::Uuid;

use super::open::is_foreign;
use crate::library::media_name::{MediaName, classify_path};

/// The endings of the originals in one folder.
type Endings = HashMap<Uuid, Vec<String>>;

/// What the folders asked for hold, each listed once. To be made for one pass over the library and let
/// go after it. Whoever changes a file in between has to [`forget`](Self::forget) what was listed.
///
/// A folder that could not be listed to its end is listed again for the next question, so that a short
/// failure does not take away the originals of all its photos.
#[derive(Debug, Default)]
pub(super) struct OriginalNames {
    folders: RefCell<HashMap<PathBuf, Endings>>,
}

impl OriginalNames {
    /// The ending of every file in `dir` that may be the original of `asset_id`: pictures and videos
    /// first, then by name, whatever order the folder lists them in.
    pub(super) fn endings(&self, dir: &Path, asset_id: &Uuid) -> Vec<String> {
        let of = |endings: &Endings| endings.get(asset_id).cloned().unwrap_or_default();
        let kept = self.folders.borrow().get(dir).map(of);
        let mut found = kept.unwrap_or_else(|| {
            let (endings, whole) = list(dir);
            let found = of(&endings);
            if whole.is_ok() && keeps() {
                let mut folders = self.folders.borrow_mut();
                folders.insert(dir.to_path_buf(), endings);
            }
            found
        });
        found.sort_by_cached_key(|ext| {
            (
                is_foreign(Path::new(&format!("original.{ext}"))),
                ext.clone(),
            )
        });
        found
    }

    /// The first of [`endings`](Self::endings).
    pub(super) fn ending(&self, dir: &Path, asset_id: &Uuid) -> Option<String> {
        self.endings(dir, asset_id).into_iter().next()
    }

    /// Forget every folder, because files were changed.
    pub(super) fn forget(&self) {
        self.folders.borrow_mut().clear();
    }
}

/// The originals in `dir` as far as it could be listed, and whether that was to its end.
fn list(dir: &Path) -> (Endings, io::Result<()>) {
    #[cfg(test)]
    counting::count();
    let mut endings = Endings::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => return (endings, Err(error)),
    };
    let mut whole = Ok(());
    for entry in entries {
        #[cfg(test)]
        let entry = entry.and_then(counting::pass);
        match entry {
            Ok(entry) => {
                if let Some((id, MediaName::Original(ext))) = classify_path(&entry.path()) {
                    endings.entry(id).or_default().push(ext.to_owned());
                }
            }
            Err(error) => whole = Err(error),
        }
    }
    tracing::trace!(dir = %dir.display(), assets = endings.len(), whole = whole.is_ok(), "originals: listed a folder");
    (endings, whole)
}

#[cfg(not(test))]
const fn keeps() -> bool {
    true
}

#[cfg(test)]
use counting::keeps;

#[cfg(test)]
pub(super) mod counting;

#[cfg(test)]
pub(super) mod tests;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use capsule_core::sidecar::LibraryConfigCbor;
use uuid::Uuid;

use crate::library::derivative_root::{DerivativeName, DerivativeRoot, classify_derivative};
use crate::library::error::LibraryError;
use crate::library::media_name::{
    MediaName, Record, asset_of_record, classify_path, unfinished_original,
};
use crate::library::paths::provisional_dir;
use crate::lifecycle::is_lost_original;

const SCRUB_INTERVAL_SECS: i64 = 7 * 86400;
const TMP_AGE_SECS: u64 = 5 * 60;

/// Remove what an interrupted import, or a crash while a video was lent to a player, left in
/// `.library/staging` and `.library/provisional`: plaintext copies and thumbnails that no command
/// lists. Runs on every open and needs no age floor, because the library lock is held, so nothing can
/// be writing there. The copy is scratch: an import's caller holds the bytes, and the library holds a
/// lent video's original.
/// A failure is logged, never a failed open.
pub(crate) fn scrub_import_staging(root: &Path) {
    let left = [root.join(".library").join("staging"), provisional_dir(root)]
        .into_iter()
        .filter_map(|dir| fs::read_dir(dir).ok())
        .flatten();
    for path in left.filter_map(Result::ok).map(|entry| entry.path()) {
        match fs::remove_file(&path) {
            Ok(()) => {
                tracing::info!(path = %path.display(), "scrub: removed a staged plaintext copy");
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "scrub: could not remove a staged copy");
            }
        }
    }
}

/// Run a startup scrub if more than 7 days have passed since the last one.
/// Removes the unfinished writes older than 5 minutes from `media/` and from the derivatives and updates
/// `config.last_scrubbed_at`. `now` is in Unix seconds.
pub(crate) fn startup_scrub(
    root: &Path,
    config: &mut LibraryConfigCbor,
    now: i64,
) -> Result<(), LibraryError> {
    let needs_scrub = match config.last_scrubbed_at {
        None => true,
        Some(last) => (now - last) > SCRUB_INTERVAL_SECS,
    };

    if !needs_scrub {
        return Ok(());
    }

    let stale_cutoff = u64::try_from(now)
        .ok()
        .and_then(|now| now.checked_sub(TMP_AGE_SECS))
        .and_then(|cutoff| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(cutoff)))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let media_dir = root.join("media");
    if media_dir.exists() {
        scrub_unfinished_before(&media_dir, stale_cutoff)?;
    }
    scrub_unfinished_derivatives(&DerivativeRoot::of_library(root), stale_cutoff);

    config.last_scrubbed_at = Some(now);
    Ok(())
}

/// Which files with the name of an unfinished write are the lost original of a photo, by the folder
/// that has the photo's sidecar. The rest of `media/` is listed only when one lies without its sidecar,
/// and once.
#[derive(Default)]
struct LostOriginals(Option<HashMap<Uuid, PathBuf>>);

impl LostOriginals {
    fn has(&mut self, media: &Path, path: &Path) -> bool {
        let Some(asset_id) = unfinished_original(path) else {
            return false;
        };
        let beside = path
            .parent()
            .filter(|dir| Record::Sidecar.path_in(dir, &asset_id).exists());
        let dir = beside.or_else(|| {
            let all = self.0.get_or_insert_with(|| sidecar_folders(media));
            all.get(&asset_id).map(PathBuf::as_path)
        });
        dir.is_some_and(|dir| is_lost_original(path, dir, &asset_id))
    }
}

/// The folder of each sidecar in `media`.
fn sidecar_folders(media: &Path) -> HashMap<Uuid, PathBuf> {
    walkdir::WalkDir::new(media)
        .into_iter()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let id = asset_of_record(entry.path(), Record::Sidecar)?;
            Some((id, entry.path().parent()?.to_path_buf()))
        })
        .collect()
}

/// Removes the unfinished writes whose mtime is before `stale_cutoff`. An original from `x.tmp`, a
/// `.tmp` file that Capsule did not write, and a lost original that was renamed, are none.
pub(crate) fn scrub_unfinished_before(
    dir: &Path,
    stale_cutoff: SystemTime,
) -> Result<(), LibraryError> {
    let mut lost = LostOriginals::default();
    for entry in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
    {
        let path = entry.path();
        // By its name first, which the listing has. To look at every file of a large library takes a
        // disk that seeks many minutes, and the open waits for this.
        if !matches!(classify_path(path), Some((_, MediaName::Unfinished))) || !path.is_file() {
            continue;
        }
        if !is_older(path, stale_cutoff) {
            continue;
        }
        if lost.has(dir, path) {
            tracing::warn!(path = %path.display(), "scrub: this is the lost original of a photo under another name; it stays");
            continue;
        }
        remove_left(path);
    }
    Ok(())
}

/// Removes the unfinished writes of derivatives whose mtime is before `stale_cutoff`, and nothing
/// else. A tree that is not there, or cannot be read, is left to be.
fn scrub_unfinished_derivatives(root: &DerivativeRoot, stale_cutoff: SystemTime) {
    let entries = walkdir::WalkDir::new(root.path())
        .into_iter()
        .filter_map(Result::ok);
    for entry in entries {
        let named = entry.file_name().to_str().and_then(classify_derivative);
        let is_unfinished = matches!(named, Some((_, DerivativeName::Unfinished)));
        if is_unfinished && entry.file_type().is_file() && is_older(entry.path(), stale_cutoff) {
            remove_left(entry.path());
        }
    }
}

fn is_older(path: &Path, cutoff: SystemTime) -> bool {
    let modified = path.metadata().and_then(|meta| meta.modified());
    modified.is_ok_and(|modified| modified < cutoff)
}

fn remove_left(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => tracing::info!(path = %path.display(), "scrub: removed what a write left"),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "scrub: could not remove what a write left");
        }
    }
}

#[cfg(test)]
mod tests;

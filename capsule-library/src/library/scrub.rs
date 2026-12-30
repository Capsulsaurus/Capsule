use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use capsule_core::sidecar::LibraryConfigCbor;

use crate::library::error::LibraryError;
use crate::library::media_name::{MediaName, classify_path};
use crate::library::paths::provisional_dir;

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
/// Removes the unfinished writes older than 5 minutes from `media/` and updates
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

    let media_dir = root.join("media");
    if media_dir.exists() {
        let stale_cutoff = u64::try_from(now)
            .ok()
            .and_then(|now| now.checked_sub(TMP_AGE_SECS))
            .and_then(|cutoff| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(cutoff)))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        scrub_unfinished_before(&media_dir, stale_cutoff)?;
    }

    config.last_scrubbed_at = Some(now);
    Ok(())
}

/// Removes the unfinished writes whose mtime is before `stale_cutoff`. An original from `x.tmp`, and a
/// `.tmp` file that Capsule did not write, are none.
pub(crate) fn scrub_unfinished_before(
    dir: &Path,
    stale_cutoff: SystemTime,
) -> Result<(), LibraryError> {
    for entry in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
    {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if !matches!(classify_path(path), Some((_, MediaName::Unfinished))) {
            continue;
        }
        match path.metadata().and_then(|m| m.modified()) {
            Ok(mtime) if mtime < stale_cutoff => {
                let _ = fs::remove_file(path);
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;

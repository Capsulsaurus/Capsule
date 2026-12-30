use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use capsule_core::sidecar::LibraryConfigCbor;
use uuid::Uuid;

use crate::library::error::LibraryError;
use crate::library::paths::{is_sidecar_file_name, provisional_dir};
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
/// Removes `.tmp` files older than 5 minutes from `media/` and updates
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
        scrub_tmp_files_before(&media_dir, stale_cutoff)?;
    }

    config.last_scrubbed_at = Some(now);
    Ok(())
}

/// Whether `name` is that of an original whose own ending is `.tmp`: `{id}.tmp`. What a write leaves is
/// named after the file it was to become, so it has another ending before that one.
fn is_original_named_tmp(name: &str) -> bool {
    name.strip_suffix(".tmp")
        .is_some_and(|stem| Uuid::parse_str(stem).is_ok())
}

/// Which files with the ending `.tmp` are the lost original of a photo, by the folder that has the
/// photo's sidecar. The rest of `media/` is listed only when one lies without its sidecar, and once.
#[derive(Default)]
struct LostOriginals(Option<HashMap<Uuid, PathBuf>>);

impl LostOriginals {
    fn has(&mut self, media: &Path, path: &Path, name: &str) -> bool {
        let written = name
            .strip_suffix(".tmp")
            .and_then(|name| name.split_once('.'));
        let Some((Ok(asset_id), rest)) = written.map(|(id, rest)| (Uuid::parse_str(id), rest))
        else {
            return false;
        };
        // More than one ending is that of a record or a thumbnail, whose writes these are.
        if rest.contains('.') || rest == "cbor" {
            return false;
        }
        let sidecar = format!("{}.cbor", asset_id.simple());
        let beside = path.parent().filter(|dir| dir.join(sidecar).exists());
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
        .filter(|entry| is_sidecar_file_name(&entry.file_name().to_string_lossy()))
        .filter_map(|entry| {
            let id = Uuid::parse_str(entry.path().file_stem()?.to_str()?).ok()?;
            Some((id, entry.path().parent()?.to_path_buf()))
        })
        .collect()
}

/// Removes `.tmp` files whose mtime is before `stale_cutoff`, and no original.
pub(crate) fn scrub_tmp_files_before(
    dir: &Path,
    stale_cutoff: SystemTime,
) -> Result<(), LibraryError> {
    let mut lost = LostOriginals::default();
    for entry in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
    {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if !name.ends_with(".tmp") {
            continue;
        }
        if is_original_named_tmp(&name) {
            tracing::debug!(path = %path.display(), "scrub: an original has this ending; it stays");
            continue;
        }
        match path.metadata().and_then(|m| m.modified()) {
            Ok(mtime) if mtime < stale_cutoff => {
                if lost.has(dir, path, &name) {
                    tracing::warn!(path = %path.display(), "scrub: this is the lost original of a photo under another name; it stays");
                    continue;
                }
                match fs::remove_file(path) {
                    Ok(()) => {
                        tracing::info!(path = %path.display(), "scrub: removed what a write left");
                    }
                    Err(error) => {
                        tracing::warn!(path = %path.display(), %error, "scrub: could not remove what a write left");
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;

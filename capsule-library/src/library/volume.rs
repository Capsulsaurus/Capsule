//! Whether the volume of a library still takes writes.
//!
//! What a write failed with often reaches the caller as text, after a catalog or a codec had it. So
//! whoever has to know whether to go on writes a file of its own and looks at that.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use thiserror::Error;
use uuid::Uuid;

/// The library was there when the work began and its volume does not take writes now.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "the library {} can no longer be read or written. Connect its disk and run the same command \
     again: what was imported is skipped", .0.display()
)]
pub struct LibraryGone(pub PathBuf);

/// What is wrong with a volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trouble {
    /// It is full, or the user's share of it is.
    Full,
    /// It is gone, broken or no longer writable.
    Gone,
}

/// More than any record or index page, so that a volume with room for less counts as full.
const TRIAL: usize = 1024 * 1024;

/// Write, flush and remove a file in the library at `root`, and say what is wrong if that fails.
/// Nothing is said of a failure that does not tell, such as a refused permission.
pub(crate) fn trouble(root: &Path) -> Option<Trouble> {
    // In the folder every library has. Made anew, it would hide that the volume is not mounted. The
    // name is that of a staged copy, which the next open removes if this process ends first.
    let staging = root.join(".library").join("staging");
    let folder = if staging.is_dir() {
        staging
    } else {
        root.join(".library")
    };
    let path = folder.join(Uuid::now_v7().simple().to_string());
    let tried = try_write(&path);
    let _ = fs::remove_file(&path);
    let error = tried.err()?;
    let found = of(&error);
    tracing::error!(root = %root.display(), %error, ?found, "library: its volume takes no writes");
    found
}

fn try_write(path: &Path) -> io::Result<()> {
    faults::check(path)?;
    let mut file = File::create_new(path)?;
    file.write_all(&vec![0; TRIAL])?;
    file.sync_all()
}

/// What `error`, of a write to a volume, says of it.
fn of(error: &io::Error) -> Option<Trouble> {
    match error.kind() {
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => Some(Trouble::Full),
        ErrorKind::ReadOnlyFilesystem | ErrorKind::NotFound => Some(Trouble::Gone),
        _ => is_of_the_device(error).then_some(Trouble::Gone),
    }
}

/// Whether `error` is of the device or the connection, and not of one file.
pub(crate) fn is_of_the_device(error: &io::Error) -> bool {
    #[cfg(unix)]
    const CODES: &[i32] = &[6, 19]; // ENXIO, ENODEV
    #[cfg(not(unix))]
    const CODES: &[i32] = &[21, 55]; // ERROR_NOT_READY, ERROR_DEV_NOT_EXIST
    crate::import::may_pass(error) || error.raw_os_error().is_some_and(|c| CODES.contains(&c))
}

/// Whether `message` is that of a write to a full volume, for the errors that keep only their text.
pub(crate) fn says_full(message: &str) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const CODES: &[i32] = &[28, 122]; // ENOSPC, EDQUOT
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    const CODES: &[i32] = &[28, 69];
    #[cfg(not(unix))]
    const CODES: &[i32] = &[39, 112]; // ERROR_HANDLE_DISK_FULL, ERROR_DISK_FULL
    // What SQLite says of it.
    message.contains("database or disk is full")
        || message.contains(&io::Error::from(ErrorKind::StorageFull).to_string())
        || CODES
            .iter()
            .any(|code| message.contains(&format!("(os error {code})")))
}

/// Failures of a library's volume, for the tests to inject.
#[cfg(not(test))]
pub(crate) mod faults {
    use std::io;
    use std::path::Path;

    #[inline]
    #[expect(clippy::unnecessary_wraps, reason = "a test makes it fail")]
    pub(crate) fn check(_: &Path) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod faults;

#[cfg(test)]
mod tests;

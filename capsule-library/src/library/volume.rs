//! Whether the volume of a library still takes writes.
//!
//! What a write failed with often reaches the caller as text, after a catalog or a codec had it. So
//! whoever has to know whether to go on writes a file of its own and looks at that.

use std::ffi::OsString;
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

/// More files than the import of one photo makes. What failed gave a few back, so that a volume that
/// takes no new files would take one more.
const TRIAL_FILES: usize = 16;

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
    trouble_in(&folder)
}

/// [`trouble`], of the volume that `folder` is on.
fn trouble_in(folder: &Path) -> Option<Trouble> {
    let paths: Vec<_> = (0..TRIAL_FILES)
        .map(|_| folder.join(Uuid::now_v7().simple().to_string()))
        .collect();
    let tried = try_write(&paths);
    for path in &paths {
        let _ = fs::remove_file(path);
    }
    let error = tried.err()?;
    let found = of(&error);
    tracing::error!(folder = %folder.display(), %error, ?found, "library: a volume takes no writes");
    found
}

fn try_write(paths: &[PathBuf]) -> io::Result<()> {
    let Some((large, small)) = paths.split_first() else {
        return Ok(());
    };
    faults::check(large)?;
    let mut file = File::create_new(large)?;
    file.write_all(&vec![0; TRIAL])?;
    for path in small {
        File::create_new(path)?.write_all(&[0])?;
    }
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

/// Less than what a batch of the index may take, so that where there is not even this much the
/// volume counts as full although a small file finds room.
const LEAST_ROOM: u64 = 16 * 1024 * 1024;

/// What is wrong with the volume of the library at `root`, after something failed with `message` that
/// was to write `next` bytes. The volume is tried first. What failed was removed by then, so there may
/// be room for the trial again. A message of a full disk is then believed, unless the disk may be
/// another and this one has room.
pub(crate) fn trouble_of(root: &Path, message: &str, next: u64) -> Option<Trouble> {
    trouble_given(root, message, next, std::env::var_os)
}

/// [`trouble_of`], where `variable` looks up the environment.
fn trouble_given(
    root: &Path,
    message: &str,
    next: u64,
    variable: impl Fn(&'static str) -> Option<OsString>,
) -> Option<Trouble> {
    trouble(root).or_else(|| {
        let is_full = says_full(message)
            && (says_quota(message)
                || is_low(root, next)
                || !may_be_elsewhere(root, message, temporary_files(variable).as_deref()));
        is_full.then_some(Trouble::Full)
    })
}

/// Whether the write that failed with `message`, of a full disk, may have been to another volume than
/// that of the library at `root`. Capsule writes to the library only. SQLite, which does not say which
/// file it was, also writes `temporary` files, whose folder is not always known.
fn may_be_elsewhere(root: &Path, message: &str, temporary: Option<&Path>) -> bool {
    message.contains(SQLITE_FULL) && !temporary.is_some_and(|folder| is_same_volume(root, folder))
}

/// What SQLite says of a full disk.
const SQLITE_FULL: &str = "database or disk is full";

/// Where SQLite puts its temporary files, if the environment, which `variable` looks up, says where.
fn temporary_files(variable: impl Fn(&'static str) -> Option<OsString>) -> Option<PathBuf> {
    #[cfg(unix)]
    const NAMES: [&str; 2] = ["SQLITE_TMPDIR", "TMPDIR"];
    #[cfg(not(unix))]
    const NAMES: [&str; 2] = ["TMP", "TEMP"];
    NAMES
        .into_iter()
        .filter_map(variable)
        .map(PathBuf::from)
        .find(|folder| folder.is_dir())
}

/// Whether two folders are on one volume. `false` where that cannot be told.
fn is_same_volume(one: &Path, other: &Path) -> bool {
    !faults::are_apart(one) && is_on_one_volume(one, other).unwrap_or(false)
}

/// By the device. The subvolumes of a Btrfs volume are a device each, and are known by their space,
/// which they share to the block.
#[cfg(unix)]
fn is_on_one_volume(one: &Path, other: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;

    if fs::metadata(one)?.dev() == fs::metadata(other)?.dev() {
        return Ok(true);
    }
    let space = |folder: &Path| {
        rustix::fs::statvfs(folder).map(|stat| (stat.f_frsize, stat.f_blocks, stat.f_bfree))
    };
    Ok(space(one)? == space(other)?)
}

/// By the drive or the share.
#[cfg(not(unix))]
fn is_on_one_volume(one: &Path, other: &Path) -> io::Result<bool> {
    let (one, other) = (fs::canonicalize(one)?, fs::canonicalize(other)?);
    Ok(one.components().next() == other.components().next())
}

/// Whether the volume of `folder` has little beside the next `next` bytes.
fn is_low(folder: &Path, next: u64) -> bool {
    super::available_bytes(folder)
        .is_ok_and(|available| available < next.saturating_add(LEAST_ROOM))
}

/// Whether the volume of `folder`, which was found full, shows much more than the next `next` bytes
/// need. Then it is not the space that ran out.
pub(crate) fn shows_room(folder: &Path, next: u64) -> bool {
    super::available_bytes(folder).is_ok() && !is_low(folder, next)
}

/// What to do about a volume that takes no more files and shows `available` bytes free.
pub(crate) fn no_more_files(available: u64) -> String {
    format!(
        "takes no more files, although it shows {} free. It may have no entries left for new files \
         (inodes: 'df -i' shows them), a Btrfs volume may have no room left for its own records \
         ('btrfs filesystem usage' shows it), or your quota may be used up. Freeing a little space \
         may not help: remove files or snapshots there that you do not need",
        readable(available)
    )
}

/// What to tell of a failure with `message` when the disk that is full may not be the library's. It
/// may be that where the catalog puts its temporary files, which is named if it is full. `None` where
/// that is not what happened.
pub(crate) fn elsewhere_full(root: &Path, message: &str, next: u64) -> Option<String> {
    if !says_full(message) || trouble_of(root, message, next).is_some() {
        return None;
    }
    let folder = temporary_files(std::env::var_os);
    tracing::error!(%message, ?folder, "library: a disk is full, and it may not be the library's");
    Some(full_elsewhere(message, folder.as_deref()))
}

/// [`elsewhere_full`], where temporary files are put in `folder`, if that is known.
fn full_elsewhere(message: &str, folder: Option<&Path>) -> String {
    let is_full = |folder: &&Path| is_low(folder, 0) || trouble_in(folder) == Some(Trouble::Full);
    if let Some(folder) = folder.filter(is_full) {
        return format!(
            "the disk for temporary files is full ({}), and not that of the library. Free some \
             space there and run the same command again",
            folder.display()
        );
    }
    format!(
        "a disk is full, and it is not known which ({message}). That of the library shows room and \
         takes files now. It may be the one the system puts temporary files on. Free some space \
         there and run the same command again"
    )
}

/// What to tell of a failure with `message` of work on the library at `root`, such as opening it,
/// when its disk is full, gone or broken. `None` where that is not what happened.
#[must_use]
pub fn volume_failure(root: &Path, message: &str) -> Option<String> {
    let is_of_a_disk = says_full(message)
        || [
            "(os error ",
            "disk I/O error",
            "readonly database",
            // SQLite says no more when it cannot make the files beside the index.
            "unable to open database file",
        ]
        .iter()
        .any(|part| message.contains(part));
    // Without the folder there is no library to try.
    let is_absent =
        fs::metadata(root.join(".library")).is_err_and(|error| error.kind() == ErrorKind::NotFound);
    if !is_of_a_disk || is_absent {
        return None;
    }
    let root_shown = root.display();
    match trouble_of(root, message, 0) {
        Some(Trouble::Full) => {
            let available = super::available_bytes(root).unwrap_or(0);
            if shows_room(root, 0) {
                return Some(format!(
                    "the disk of the library {root_shown} {}. Then run the same command again",
                    no_more_files(available)
                ));
            }
            Some(format!(
                "the disk of the library {root_shown} is full, with {} free. Free at least {} and run \
                 the same command again",
                readable(available),
                readable(ROOM_TO_WORK)
            ))
        }
        Some(Trouble::Gone) => Some(format!(
            "the library {root_shown} cannot be read or written. Connect its disk and run the same \
             command again"
        )),
        None => elsewhere_full(root, message, 0),
    }
}

/// What a library is given to work in once its disk was full.
const ROOM_TO_WORK: u64 = 256 * 1024 * 1024;

/// A byte count for a person: `2 GiB`.
#[must_use]
pub fn readable(bytes: u64) -> String {
    humansize::format_size(bytes, humansize::BINARY)
}

/// Whether `message` is that of a user's share of a volume that is used up. What the volume has free
/// says nothing of it.
fn says_quota(message: &str) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const CODE: i32 = 122; // EDQUOT
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    const CODE: i32 = 69;
    #[cfg(not(unix))]
    const CODE: i32 = 1295; // ERROR_DISK_QUOTA_EXCEEDED
    message.contains(&format!("(os error {CODE})"))
}

/// Whether `message` is that of a write to a full volume, for the errors that keep only their text.
pub(crate) fn says_full(message: &str) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const CODES: &[i32] = &[28, 122]; // ENOSPC, EDQUOT
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    const CODES: &[i32] = &[28, 69];
    #[cfg(not(unix))]
    const CODES: &[i32] = &[39, 112, 1295]; // ERROR_HANDLE_DISK_FULL, ERROR_DISK_FULL, quota
    message.contains(SQLITE_FULL)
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

    #[inline]
    pub(crate) fn are_apart(_: &Path) -> bool {
        false
    }
}

#[cfg(test)]
pub(crate) mod faults;

#[cfg(test)]
mod tests;

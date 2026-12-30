//! Whether an import's sources are still there (SSoT: import/pipeline § Scan & Extract, rule S11).
//!
//! One file that cannot be read is that file's outcome. When the whole source went away, because a
//! share was unmounted, a server went down or a disk was pulled, every file left would fail the same
//! way, so the run stops and says so instead.

use std::fs::Metadata;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use capsule_core::import::scan::SourceRoot;
use thiserror::Error;

use crate::import::steady::{device, faults, read_from_disk, read_well_below, retried};
use crate::library::volume::is_of_the_device;

/// A source that was there when the run began is not there now.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "the source {} is no longer there, or its disk can no longer be read. Connect it and run the \
     same command again: what was imported is skipped{}", .0.display(), .1.as_deref().map_or_default(way_past)
)]
pub struct SourceGone(
    pub PathBuf,
    /// A file or folder in it whose read failed. Files are read ahead on many threads, so the one that
    /// takes the disk away can be another that was read at the same time.
    pub Option<PathBuf>,
);

/// What to do if the source goes away at `file` in every run, as one that a damaged place on a disk
/// takes off the bus does, or near it. No run would come further.
#[must_use]
pub fn way_past(file: &Path) -> String {
    format!(
        ". It went away at or near {}. If it does so every time, leave out that file, or the folder it \
         is in, with --exclude",
        file.display()
    )
}

/// What to look at later to tell whether `source` is still there. A file is watched through its
/// folder, and an archive for the files in it as well. Nothing for a source that is not there now,
/// which is reported as a file that cannot be read.
pub(crate) fn watch(source: &Path) -> Vec<SourceRoot> {
    let Ok(meta) = look(source) else {
        return Vec::new();
    };
    let mut roots = vec![root(source, &meta)];
    if !meta.is_dir()
        && let Some(folder) = source.parent()
        && let Ok(meta) = look(folder)
    {
        roots.push(root(folder, &meta));
    }
    roots
}

/// The source that `path` came from, which failed to be read with `error`, if it is no longer there
/// or its disk no longer reads.
pub(crate) fn gone(roots: &[SourceRoot], path: &Path, error: &io::Error) -> Option<SourceGone> {
    let root = path
        .ancestors()
        .skip(1)
        .find_map(|above| roots.iter().find(|root| root.path == above))?;
    let reason = match look(&root.path) {
        Ok(meta) if device(&meta) == root.device => {
            if !is_of_the_device(error) || !has_failed(&root.path) {
                return None;
            }
            "it cannot be listed, or files that were read before cannot be read now".to_owned()
        }
        Ok(_) => "another file system is in its place".to_owned(),
        // It is there, whoever may read it.
        Err(error) if error.kind() == ErrorKind::PermissionDenied => return None,
        Err(error) => error.to_string(),
    };
    tracing::error!(
        source = %root.path.display(),
        path = %path.display(),
        reason,
        "import: the source is gone"
    );
    Some(SourceGone(root.path.clone(), Some(path.to_path_buf())))
}

/// Give back `read`, what came of reading `path`, unless it failed because the source is gone. For
/// the reads whose failure costs only what they would have told, so that a lost source does not
/// cost the wait of each of them.
///
/// # Errors
///
/// [`SourceGone`], when `read` failed and the source is no longer there.
pub(crate) fn unless_gone<T>(
    roots: &[SourceRoot],
    path: &Path,
    read: io::Result<T>,
) -> Result<io::Result<T>, SourceGone> {
    if let Err(error) = &read
        && let Some(gone) = gone(roots, path, error)
    {
        return Err(gone);
    }
    Ok(read)
}

/// How many of the files that were read before are tried, and how few say nothing.
const TRIED: usize = 8;
const TOO_FEW: usize = 2;

/// Whether the disk of the source at `source`, which is there, has failed as a whole. Files that do
/// not read never say so, however many they are: a disk can be full of damaged ones. It is said by
/// the source itself when it cannot be listed, and by files that were read before and now fail. The
/// system goes on opening a folder it has in memory when the disk is gone, so those are read past
/// that memory. The first that reads settles it.
fn has_failed(source: &Path) -> bool {
    let is_failure = |error: &io::Error| is_of_the_device(error);
    if source.is_file() {
        // An archive, whose files are all in one.
        return read_from_disk(source).is_err_and(|error| is_failure(&error));
    }
    let listed = retried(source, || {
        faults::check(source, faults::Op::List, 0)?;
        std::fs::read_dir(source)?.next().transpose()
    });
    if listed.is_err_and(|error| is_failure(&error)) {
        return true;
    }
    let mut failures = 0;
    for file in read_well_below(source, TRIED) {
        match read_from_disk(&file) {
            Ok(_) => return false,
            Err(error) if is_failure(&error) => failures += 1,
            // Moved into the library, or deleted.
            Err(_) => {}
        }
    }
    tracing::warn!(source = %source.display(), failures, "import: no file that was read before reads now");
    failures >= TOO_FEW
}

fn root(path: &Path, meta: &Metadata) -> SourceRoot {
    SourceRoot {
        path: path.to_path_buf(),
        device: device(meta),
    }
}

/// Look at `path`, which is empty for the folder the program runs in.
fn look(path: &Path) -> io::Result<Metadata> {
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    retried(path, || {
        faults::check(path, faults::Op::Stat, 0)?;
        // Opened first, because looking at a folder does not mount what belongs on it and opening
        // it does.
        #[cfg(unix)]
        if std::fs::metadata(path)?.is_dir() {
            return std::fs::File::open(path)?.metadata();
        }
        std::fs::metadata(path)
    })
}

#[cfg(test)]
mod tests;

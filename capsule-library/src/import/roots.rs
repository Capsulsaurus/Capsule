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

use crate::import::steady::{faults, retried};

/// A source that was there when the run began is not there now.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "the source {} is no longer there. Connect it and run the same command again: what was \
     imported is skipped", .0.display()
)]
pub struct SourceGone(pub PathBuf);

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

/// The source that `path`, which could not be read, came from, if it is no longer there.
pub(crate) fn gone(roots: &[SourceRoot], path: &Path) -> Option<SourceGone> {
    let root = path
        .ancestors()
        .skip(1)
        .find_map(|above| roots.iter().find(|root| root.path == above))?;
    let reason = match look(&root.path) {
        Ok(meta) if device(&meta) == root.device => return None,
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
    Some(SourceGone(root.path.clone()))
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
    if read.is_err()
        && let Some(gone) = gone(roots, path)
    {
        return Err(gone);
    }
    Ok(read)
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

#[cfg(unix)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "not every platform names the file system"
)]
fn device(meta: &Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    Some(meta.dev())
}

#[cfg(not(unix))]
fn device(_: &Metadata) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests;

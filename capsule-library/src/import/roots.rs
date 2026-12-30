//! Whether an import's sources are still there (SSoT: import/pipeline § Scan & Extract, rule S11).
//!
//! One file that cannot be read is that file's outcome. When the whole source went away, because a
//! share was unmounted, a server went down or a disk was pulled, every file left would fail the same
//! way, so the run stops and says so instead.

use std::collections::VecDeque;
use std::fs::Metadata;
use std::io::{self, ErrorKind, Read as _};
use std::path::{Path, PathBuf};

use capsule_core::import::scan::SourceRoot;
use thiserror::Error;

use crate::import::steady::{faults, retried};
use crate::library::volume::is_of_the_device;

/// A source that was there when the run began is not there now.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "the source {} is no longer there, or its disk can no longer be read. Connect it and run the \
     same command again: what was imported is skipped", .0.display()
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

/// The source that `path` came from, which failed to be read with `error`, if it is no longer there
/// or its disk no longer reads.
pub(crate) fn gone(roots: &[SourceRoot], path: &Path, error: &io::Error) -> Option<SourceGone> {
    let root = path
        .ancestors()
        .skip(1)
        .find_map(|above| roots.iter().find(|root| root.path == above))?;
    let reason = match look(&root.path) {
        Ok(meta) if device(&meta) == root.device => {
            if !is_of_the_device(error) || !reads_nothing(&root.path, path) {
                return None;
            }
            "no other file of it can be read either".to_owned()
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
    if let Err(error) = &read
        && let Some(gone) = gone(roots, path, error)
    {
        return Err(gone);
    }
    Ok(read)
}

/// How many files are looked for to try a source by, and in how many folders of it.
const LOOKED_AT: usize = 256;
const FOLDERS: usize = 64;
/// How many of them are tried, and how few say nothing.
const TRIED: usize = 8;
const TOO_FEW: usize = 3;

/// Whether the disk of the source at `source` has failed as a whole: `failed`, a file of it, and
/// others from all over it cannot be read. The system goes on opening a folder it has in memory when
/// the disk is gone, so files are read, past that memory. The first that reads ends it, so one
/// damaged file, or a damaged folder, costs next to nothing.
fn reads_nothing(source: &Path, failed: &Path) -> bool {
    if source.is_file() {
        // An archive, whose files are all in one.
        return read_from_disk(source).is_err_and(|error| is_of_the_device(&error));
    }
    let mut folders = VecDeque::from([source.to_path_buf()]);
    folders.extend(
        failed
            .parent()
            .filter(|at| *at != source)
            .map(Path::to_owned),
    );
    let mut files = Vec::new();
    let mut listed = 0;
    while let Some(folder) = folders.pop_front()
        && listed < FOLDERS
        && files.len() < LOOKED_AT
    {
        listed += 1;
        let entries = faults::check(&folder, faults::Op::List, 0)
            .and_then(|()| std::fs::read_dir(&folder)?.collect::<io::Result<Vec<_>>>());
        match entries {
            Ok(entries) => {
                for entry in entries {
                    match entry.file_type() {
                        Ok(kind) if kind.is_dir() => folders.push_back(entry.path()),
                        Ok(kind) if kind.is_file() && entry.path() != failed => {
                            files.push(entry.path());
                        }
                        _ => {}
                    }
                }
            }
            Err(error) if folder == source && is_of_the_device(&error) => return true,
            Err(_) => {}
        }
    }
    let every = files.len().div_ceil(TRIED).max(1);
    let mut failures = 0;
    for file in files.iter().step_by(every) {
        match read_from_disk(file) {
            Ok(0) => {}
            Ok(_) => return false,
            Err(error) if is_of_the_device(&error) => failures += 1,
            Err(_) => {}
        }
    }
    tracing::warn!(source = %source.display(), failures, "import: other files of the source were tried");
    failures >= TOO_FEW
}

/// Read the start of the file at `path` from its disk, once. Returns how much there was.
fn read_from_disk(path: &Path) -> io::Result<usize> {
    faults::check(path, faults::Op::Open, 0)?;
    let mut file = std::fs::File::open(path)?;
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{Advice, fadvise};
        // Only advice: where it is not taken, a file that was not read yet still tells.
        let _ = fadvise(&file, 0, None, Advice::DontNeed);
    }
    faults::check(path, faults::Op::Read, 0)?;
    file.read(&mut [0; 4096])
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

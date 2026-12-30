//! The walk over the folders of an import source, which tells of everything it could not read
//! (SSoT: import/pipeline § Scan & Extract, rules S1 and S10).

use std::fs::{self, FileType};
use std::io;
use std::path::{Path, PathBuf};

use capsule_core::import::scan::SourceRoot;

use crate::import::roots::{SourceGone, gone, watch};
use crate::import::steady::{faults, retried};

/// What the walk met.
#[derive(Debug)]
pub(crate) enum Met {
    /// A folder whose files come next, the source itself included.
    Folder(PathBuf),
    File(PathBuf),
    /// A symbolic link to a folder, which is not followed.
    LinkedFolder(PathBuf),
    /// Something that could not be looked at, so what it is is not known. A link that leads
    /// nowhere is one.
    Unknown(PathBuf, io::Error),
    /// A folder that `enter` refused. Nothing in it was looked at.
    PassedFolder(PathBuf),
    /// What is neither a file nor a folder, such as a socket.
    Other(PathBuf),
    /// A folder that could not be read to its end. The files that were found in it are told of.
    UnreadFolder(PathBuf, io::Error),
}

/// Go through `source`, a folder or a file, and tell `met` of what is there, each folder in the order
/// of its names. A folder that `enter` refuses is told of and not entered.
///
/// The source may itself be a link, and is followed. No link to a folder below it is. Returned is
/// what to watch to tell later whether the source is still there.
///
/// # Errors
///
/// [`SourceGone`], when something could not be read and the source is no longer there.
pub(crate) fn walk(
    source: &Path,
    enter: impl Fn(&Path) -> bool,
    mut met: impl FnMut(Met),
) -> Result<Vec<SourceRoot>, SourceGone> {
    crate::import::steady::begin();
    let watched = watch(source);
    let mut ahead = vec![(source.to_path_buf(), None)];
    while let Some((path, known)) = ahead.pop() {
        let kind = match kind_of(&path, known, path == source) {
            Ok(kind) => kind,
            Err(error) => {
                gone(&watched, &path, &error).map_or(Ok(()), Err)?;
                met(Met::Unknown(path, error));
                continue;
            }
        };
        match kind {
            Kind::File => met(Met::File(path)),
            Kind::LinkedFolder => met(Met::LinkedFolder(path)),
            Kind::Other => {
                tracing::debug!(path = %path.display(), "import scan: neither a file nor a folder");
                met(Met::Other(path));
            }
            Kind::Folder if !enter(&path) => {
                tracing::debug!(path = %path.display(), "import scan: a folder is passed over");
                met(Met::PassedFolder(path));
            }
            Kind::Folder => {
                met(Met::Folder(path.clone()));
                let (mut entries, failed) = list(&path);
                if let Some(error) = failed {
                    // Asked of a file in it, so that the source itself is looked at too.
                    if let Some(SourceGone(source, _)) = gone(&watched, &path.join("_"), &error) {
                        let folder = (path != source).then_some(path);
                        return Err(SourceGone(source, folder));
                    }
                    met(Met::UnreadFolder(path, error));
                }
                entries.sort_unstable_by(|(a, _), (b, _)| b.cmp(a));
                ahead.append(&mut entries);
            }
        }
    }
    Ok(watched)
}

enum Kind {
    File,
    Folder,
    LinkedFolder,
    Other,
}

/// What is at `path`, where the listing of its folder said that it is of the type `known`. Only a
/// link has to be looked at then, which spares a mount one request for each file.
fn kind_of(path: &Path, known: Option<FileType>, is_source: bool) -> io::Result<Kind> {
    let look = |follow: bool| {
        retried(path, || {
            faults::check(path, faults::Op::Stat, 0)?;
            let meta = if follow {
                fs::metadata(path)
            } else {
                fs::symlink_metadata(path)
            };
            Ok(meta?.file_type())
        })
    };
    let own = match known {
        Some(known) => known,
        None => look(is_source)?,
    };
    let linked = own.is_symlink();
    let kind = if linked { look(true)? } else { own };
    Ok(if kind.is_file() {
        Kind::File
    } else if !kind.is_dir() {
        Kind::Other
    } else if linked {
        Kind::LinkedFolder
    } else {
        Kind::Folder
    })
}

type Entries = Vec<(PathBuf, Option<FileType>)>;

/// What is in `folder`, and why that is not all, when it is not. A listing that fails part way is
/// begun again from its start.
fn list(folder: &Path) -> (Entries, Option<io::Error>) {
    let mut most = Entries::new();
    let listed = retried(folder, || {
        let mut entries = Entries::new();
        let mut read = || -> io::Result<()> {
            faults::check(folder, faults::Op::List, 0)?;
            for entry in fs::read_dir(folder)? {
                let entry = entry?;
                entries.push((entry.path(), entry.file_type().ok()));
                faults::check(folder, faults::Op::List, entries.len() as u64)?;
            }
            Ok(())
        };
        let read = read();
        if entries.len() >= most.len() {
            most = entries;
        }
        read
    });
    (most, listed.err())
}

#[cfg(test)]
mod tests;

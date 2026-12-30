//! What a power cut leaves of the writes to a library, for tests.
//!
//! A test cannot cut the power. It can watch every step that a write makes, and work out from them
//! what a disk may hold when it stops after any one: a file that was not flushed may be empty, and a
//! name whose folder was not flushed may be the old one or the new one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::{fs, io};

/// One step of a write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    /// A new file with these bytes.
    Write(PathBuf, Vec<u8>),
    /// The bytes of a file were flushed.
    Flush(PathBuf),
    /// A file got another name.
    Rename(PathBuf, PathBuf),
    /// A name was removed.
    Remove(PathBuf),
    /// The names in a folder were flushed.
    FlushFolder(PathBuf),
}

impl Kept {
    /// Each of them.
    pub(crate) const EACH: [Self; 4] = [Self::Flushed, Self::LastFolder, Self::Names, Self::All];
}

impl Step {
    fn path(&self) -> &Path {
        match self {
            Self::Write(path, _)
            | Self::Flush(path)
            | Self::Rename(path, _)
            | Self::Remove(path)
            | Self::FlushFolder(path) => path,
        }
    }

    /// Whether it waits for the disk.
    pub(crate) fn is_flush(&self) -> bool {
        matches!(self, Self::Flush(_) | Self::FlushFolder(_))
    }
}

/// The steps by the folder that is watched. Files may be flushed on several threads.
static WATCHED: Mutex<BTreeMap<PathBuf, Vec<Step>>> = Mutex::new(BTreeMap::new());

fn watched() -> MutexGuard<'static, BTreeMap<PathBuf, Vec<Step>>> {
    WATCHED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Remember `step` if somebody watches the folder it is in.
pub(crate) fn note(step: Step) {
    let mut watched = watched();
    let root = step.path().ancestors().find(|at| watched.contains_key(*at));
    if let Some(root) = root.map(Path::to_owned) {
        watched.entry(root).or_default().push(step);
    }
}

/// Do `work` and tell the steps it made in `root`.
pub(crate) fn steps_of<T>(root: &Path, work: impl FnOnce() -> T) -> (T, Vec<Step>) {
    watched().insert(root.to_owned(), Vec::new());
    let done = work();
    let steps = watched().remove(root).unwrap_or_default();
    (done, steps)
}

/// How much more than what was flushed is there after the cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kept {
    /// Nothing.
    Flushed,
    /// Of the folder of the last step the names as they are, and of the others those that were
    /// flushed. A disk may keep a later change of names and lose an earlier one elsewhere.
    LastFolder,
    /// Every name, and no bytes: a file that was not flushed is empty.
    Names,
    /// Everything, as after a kill.
    All,
}

/// The files of a folder with their bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Disk(BTreeMap<PathBuf, Vec<u8>>);

impl Disk {
    /// What is in `root` now.
    pub(crate) fn read(root: &Path) -> io::Result<Self> {
        let mut files = BTreeMap::new();
        for entry in walkdir::WalkDir::new(root) {
            let entry = entry.map_err(io::Error::other)?;
            if entry.file_type().is_file() {
                files.insert(entry.path().to_owned(), fs::read(entry.path())?);
            }
        }
        Ok(Self(files))
    }

    /// What is there when the power fails after `steps`.
    pub(crate) fn after(&self, steps: &[Step], kept: Kept) -> Self {
        /// The bytes that were written, and those that were flushed.
        type Bytes = (Vec<u8>, Vec<u8>);
        let mut bytes: Vec<Bytes> = Vec::new();
        let mut names: BTreeMap<PathBuf, usize> = BTreeMap::new();
        for (path, held) in &self.0 {
            names.insert(path.clone(), bytes.len());
            bytes.push((held.clone(), held.clone()));
        }
        let mut flushed = names.clone();
        for step in steps {
            match step {
                Step::Write(path, held) => {
                    names.insert(path.clone(), bytes.len());
                    bytes.push((held.clone(), Vec::new()));
                }
                Step::Flush(path) => {
                    if let Some(at) = names.get(path) {
                        bytes[*at].1 = bytes[*at].0.clone();
                    }
                }
                Step::Rename(from, to) => {
                    if let Some(at) = names.remove(from) {
                        names.insert(to.clone(), at);
                    }
                }
                Step::Remove(path) => {
                    names.remove(path);
                }
                Step::FlushFolder(folder) => {
                    let is_there = |path: &Path| path.parent() == Some(folder);
                    flushed.retain(|path, _| !is_there(path));
                    let now = names.iter().filter(|(path, _)| is_there(path));
                    flushed.extend(now.map(|(path, at)| (path.clone(), *at)));
                }
            }
        }
        let last = steps.last().and_then(|step| match step {
            Step::FlushFolder(folder) => Some(folder.as_path()),
            Step::Write(path, _)
            | Step::Flush(path)
            | Step::Rename(_, path)
            | Step::Remove(path) => path.parent(),
        });
        let names = match kept {
            Kept::Flushed => flushed,
            Kept::LastFolder => {
                let is_last = |path: &Path| path.parent() == last;
                flushed.retain(|path, _| !is_last(path));
                flushed.extend(names.into_iter().filter(|(path, _)| is_last(path)));
                flushed
            }
            Kept::Names | Kept::All => names,
        };
        let held = names.into_iter().map(|(path, at)| {
            let (written, flushed) = &bytes[at];
            let held = if kept == Kept::All { written } else { flushed };
            (path, held.clone())
        });
        Self(held.collect())
    }

    /// The bytes of the file `path`, if it is there.
    pub(crate) fn get(&self, path: &Path) -> Option<&Vec<u8>> {
        self.0.get(path)
    }

    /// Write these files, read below `from`, into the empty folder `root`.
    pub(crate) fn put(&self, from: &Path, root: &Path) -> io::Result<()> {
        for (path, held) in &self.0 {
            let below = path.strip_prefix(from).map_err(io::Error::other)?;
            let to = root.join(below);
            to.parent().map_or(Ok(()), fs::create_dir_all)?;
            fs::write(to, held)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

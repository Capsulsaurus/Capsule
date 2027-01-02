//! The libraries that an app opened on this computer, the last one first
//! ([Keys — A Library Remembered on a Computer](https://docs/design/cryptography/keys/#a-library-remembered-on-a-computer)).
//!
//! The list has the id of each library and the folder it was in, for whoever wants to open it again. It
//! opens nothing: a key is found by the id ([`remember`](crate::remember)) or the passphrase is asked
//! for. It tells who reads the user's files which libraries there are, so it can be switched off, and
//! neither it nor a folder in it is logged here.

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::{fmt, fs};

use capsule_library::library::tmp_path;
use capsule_library::lifecycle::Workspace;
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

/// A library that was opened before.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// What the library is known by, wherever it is
    /// ([`Workspace::library_id`]).
    pub library_id: Uuid,
    /// The folder it was opened in last.
    pub path: PathBuf,
    /// What a newer version of Capsule wrote beside them.
    #[serde(flatten)]
    unknown: Map<String, Value>,
}

/// Without the folder, which goes into no log.
impl fmt::Debug for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut entry = f.debug_struct("Entry");
        entry.field("library_id", &self.library_id);
        entry.finish_non_exhaustive()
    }
}

/// What is in the folder of an [`Entry`] now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Place {
    /// The library.
    Here,
    /// Another library.
    Another,
    /// No library that can be read, as when its disk is not connected.
    NotHere,
}

impl Entry {
    /// What the library is called: its folder's name.
    #[must_use]
    pub fn name(&self) -> String {
        name_of(&self.path)
    }

    /// What is in its folder now. Reads only, and a disk that does not answer can take long: never call
    /// it on a thread that draws.
    #[must_use]
    pub fn look(&self) -> Place {
        match Workspace::library_id(&self.path) {
            Ok(Some(id)) if id == self.library_id => Place::Here,
            Ok(Some(_)) => Place::Another,
            // One that nobody chose a passphrase for yet has no id.
            Ok(None) if self.path.join(".library/version.cbor").is_file() => Place::Another,
            Ok(None) => Place::NotHere,
            Err(_) => {
                tracing::debug!(library = %self.library_id, "a listed library cannot be read");
                Place::NotHere
            }
        }
    }
}

/// What a library at `path` is called: its folder's name.
#[must_use]
pub fn name_of(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    name.to_string_lossy().into_owned()
}

/// The list and the two choices about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct List {
    /// Whether a library that is opened is added.
    pub keeps: bool,
    /// Whether the app opens the first one when it starts.
    pub opens_last: bool,
    /// The libraries, the one that was opened last first. Each is there once.
    pub libraries: Vec<Entry>,
    /// What a newer version of Capsule wrote beside them.
    #[serde(flatten)]
    unknown: Map<String, Value>,
}

impl Default for List {
    fn default() -> Self {
        Self {
            keeps: true,
            opens_last: false,
            libraries: Vec::new(),
            unknown: Map::new(),
        }
    }
}

/// Where the list is kept: a file that only its user can read. Two programs change it one after the
/// other.
#[derive(Debug, Clone)]
pub struct Recent {
    file: PathBuf,
}

impl Recent {
    /// One that is kept in `file`.
    #[must_use]
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self { file: file.into() }
    }

    /// The one of this user, whichever client asks, or `None` on a system that has no place for it.
    #[must_use]
    pub fn of_this_user() -> Option<Self> {
        let dirs = ProjectDirs::from("com", "Capsule", "Capsule CLI")?;
        Some(Self::new(dirs.data_dir().join("recent-libraries.json")))
    }

    /// The list. One that was never written is empty.
    ///
    /// # Errors
    ///
    /// The file cannot be read, or is no list.
    pub fn read(&self) -> io::Result<List> {
        match fs::read(&self.file) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(List::default()),
            Err(error) => Err(error),
        }
    }

    /// The library that the app opens when it starts, if the user chose that.
    #[must_use]
    pub fn to_open(&self) -> Option<Entry> {
        let list = self.read().inspect_err(unread).ok()?;
        let first = list.libraries.into_iter().next();
        first.filter(|_| list.opens_last)
    }

    /// Put `library`, which was opened at `path`, at the top, unless no list is kept. It is there once,
    /// by its id, so one that was moved has its new folder. Another library that was at `path` before
    /// stays: two disks can take turns there.
    ///
    /// A library is open whether this is noted or not, so a failure is logged and is none of the caller.
    pub fn note(&self, library: Uuid, path: &Path) {
        // However it was reached, and from wherever the app is started the next time.
        let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        let noted = self.change(|list| {
            if !list.keeps {
                return;
            }
            let at = list.libraries.iter().position(|e| e.library_id == library);
            let unknown = at.map(|at| list.libraries.remove(at).unknown);
            let entry = Entry {
                library_id: library,
                path,
                unknown: unknown.unwrap_or_default(),
            };
            list.libraries.insert(0, entry);
        });
        if let Err(error) = noted {
            tracing::warn!(%error, "that a library was opened is not noted");
        }
    }

    /// Take `library` off the list, and say whether it was there.
    ///
    /// # Errors
    ///
    /// The list cannot be read or written.
    pub fn remove(&self, library: Uuid) -> io::Result<bool> {
        let mut was_there = false;
        self.change(|list| {
            let before = list.libraries.len();
            list.libraries.retain(|e| e.library_id != library);
            was_there = list.libraries.len() < before;
        })?;
        Ok(was_there)
    }

    /// Take every library off the list. What is chosen about it stays. A file that is no list is
    /// replaced, because nobody could empty it otherwise.
    ///
    /// # Errors
    ///
    /// The list cannot be written.
    pub fn clear(&self) -> io::Result<()> {
        self.change_from(
            |error| {
                let is_no_list = error.kind() == io::ErrorKind::InvalidData
                    || error.kind() == io::ErrorKind::UnexpectedEof;
                is_no_list.then(List::default)
            },
            |list| list.libraries.clear(),
        )
    }

    /// Keep a list from now on, or keep none. The one there is goes then.
    ///
    /// # Errors
    ///
    /// The list cannot be read or written.
    pub fn keep(&self, keeps: bool) -> io::Result<()> {
        self.change(|list| {
            list.keeps = keeps;
            if !keeps {
                list.libraries.clear();
            }
        })
    }

    /// Have the app open the last library when it starts, or not.
    ///
    /// # Errors
    ///
    /// The list cannot be read or written.
    pub fn open_last(&self, opens: bool) -> io::Result<()> {
        self.change(|list| list.opens_last = opens)
    }

    fn change(&self, change: impl FnOnce(&mut List)) -> io::Result<()> {
        // What cannot be read may be a list of a newer version: it is not written over.
        self.change_from(|_| None, change)
    }

    /// Write the list after `change`, or what `instead` has for one that cannot be read.
    fn change_from(
        &self,
        instead: impl FnOnce(&io::Error) -> Option<List>,
        change: impl FnOnce(&mut List),
    ) -> io::Result<()> {
        if let Some(dir) = self.file.parent() {
            fs::create_dir_all(dir)?;
        }
        // Let go when it is dropped. It is a file of its own, because the list is replaced.
        let turn = File::create(self.file.with_extension("lock"))?;
        turn.lock()?;
        let before = self.read();
        let mut list = match before {
            Ok(list) => list,
            Err(error) => instead(&error).ok_or(error)?,
        };
        change(&mut list);
        let bytes = serde_json::to_vec_pretty(&list)?;
        let temporary = tmp_path(&self.file);
        // One that a killed run left may have other rights.
        let _ = fs::remove_file(&temporary);
        let mut file = private(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, &self.file)
    }
}

/// Say that the list could not be read.
fn unread(error: &io::Error) {
    tracing::warn!(%error, "the list of opened libraries cannot be read");
}

/// A new file at `path` that only the user can read.
fn private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(test)]
mod tests;

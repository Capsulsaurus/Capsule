//! A library as the app meets it: a folder that someone chose.
//!
//! [`next_step`] looks at the folder and changes nothing. [`enter`] takes a second or so, because the
//! passphrase is hardened on purpose: never call it on the thread that draws.

use std::path::{Path, PathBuf};
use std::{fs, io};

use capsule_app::open::{Credential, OpenError, Opener, sync_store_path};
pub use capsule_app::recent::name_of;
use capsule_app::recent::{Entry, Place};
use capsule_app::session::{Event, Session};
use capsule_core::crypto::CryptoError;
use capsule_library::library::{LibraryError, init_library};
use capsule_library::lifecycle::{LifecycleError, Workspace};
use thiserror::Error;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use uuid::Uuid;

use crate::browse::Shelves;

/// The product that every record the app writes names as its author.
pub const CLIENT_ID: &str = "capsule-desktop";

/// What the user came to do with a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    /// Open the library in it.
    Open,
    /// Make a library in it.
    Create,
}

/// What has to be asked before a library can be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The passphrase it has.
    Unlock,
    /// A new passphrase, for a library that is still to be made.
    Create,
    /// A new passphrase, for a library that was made without one, as `capsule library init` does.
    Protect,
}

/// The file of a library that holds its account, sealed under the passphrase.
const ACCOUNT_FILE: &str = ".library/account.cbor";
/// The file of a library that holds the keys of its albums.
const ALBUMS_FILE: &str = ".library/albums.cbor";

/// Why a library is not open.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Refusal {
    /// The passphrase is not the library's.
    #[error("the passphrase does not open this library")]
    WrongPassphrase,
    /// Another window of this app has it open.
    #[error("the library is open in another window")]
    InUseHere,
    /// Another process has it open.
    #[error("the library is open in process {pid} on {host}")]
    InUse {
        /// The process.
        pid: u32,
        /// Its computer.
        host: String,
    },
    /// A library was to be made on a network filesystem.
    #[error("the folder is on a network filesystem ({kind})")]
    NetworkFilesystem {
        /// The filesystem's type, as the system names it.
        kind: String,
    },
    /// A library was to be made in a folder that holds something.
    #[error("the folder is not empty")]
    NotEmpty,
    /// There is no library in the folder.
    #[error("there is no library in the folder")]
    NoLibrary,
    /// A library that was opened before is not in its folder now, or cannot be read there.
    #[error("the library that was opened before cannot be read in its folder")]
    Away {
        /// What it is called.
        name: String,
    },
    /// Another library is in the folder of one that was opened before.
    #[error("another library is in the folder of the one that was opened before")]
    Another {
        /// What the one before is called.
        name: String,
    },
    /// A newer version of Capsule wrote it.
    #[error("a newer version of Capsule wrote the library")]
    Newer,
    /// A file that holds its keys is gone, and there is something they opened.
    #[error("the library's key file {file} is missing")]
    KeysMissing {
        /// The file, below the library's folder.
        file: &'static str,
    },
    /// Anything else, in English.
    #[error("{0}")]
    Other(String),
}

impl From<LibraryError> for Refusal {
    fn from(error: LibraryError) -> Self {
        match error {
            error if error.is_locked_by_this_process() => Self::InUseHere,
            LibraryError::Locked { pid, hostname, .. } => Self::InUse {
                pid,
                host: hostname,
            },
            LibraryError::NetworkFilesystem { kind, .. } => Self::NetworkFilesystem { kind },
            LibraryError::AlreadyExists(_) | LibraryError::DirectoryNotEmpty => Self::NotEmpty,
            LibraryError::NoLibrary(_) | LibraryError::Unfinished(_) => Self::NoLibrary,
            LibraryError::CatalogTooNew { .. } | LibraryError::ConfigTooNew { .. } => Self::Newer,
            LibraryError::VersionMismatch { found, expected } if found > expected => Self::Newer,
            other => Self::Other(other.to_string()),
        }
    }
}

impl From<LifecycleError> for Refusal {
    fn from(error: LifecycleError) -> Self {
        match error {
            LifecycleError::Crypto(CryptoError::Auth(_)) => Self::WrongPassphrase,
            LifecycleError::Library(error) => error.into(),
            LifecycleError::AccountFileMissing(_) => Self::KeysMissing { file: ACCOUNT_FILE },
            LifecycleError::AlbumKeysMissing(_) => Self::KeysMissing { file: ALBUMS_FILE },
            other => Self::Other(other.to_string()),
        }
    }
}

impl From<OpenError> for Refusal {
    fn from(error: OpenError) -> Self {
        match error {
            OpenError::Library(error) => error.into(),
            // The library is unlocked by then, so no failure here is about the passphrase.
            error @ OpenError::DefaultAlbum(_) => Self::Other(error.to_string()),
        }
    }
}

impl From<io::Error> for Refusal {
    fn from(error: io::Error) -> Self {
        Self::Other(error.to_string())
    }
}

/// What has to be asked to do `intent` with the folder at `path`. Reads only.
///
/// # Errors
///
/// [`Refusal`], when the answer cannot change what comes next.
pub fn next_step(path: &Path, intent: Intent) -> Result<Step, Refusal> {
    let step = look(path, intent);
    tracing::info!(path = %path.display(), ?intent, ?step, "a folder was chosen");
    step
}

/// What has to be asked to open a library again that was opened before, and no other in its place. Reads
/// only.
///
/// # Errors
///
/// [`Refusal`], as [`next_step`].
pub fn step_again(entry: &Entry) -> Result<Step, Refusal> {
    let name = || entry.name();
    // Whose library it is comes last, because a disk can be connected between the two.
    match (look(&entry.path, Intent::Open), entry.look()) {
        (_, Place::Another) => Err(Refusal::Another { name: name() }),
        (Err(Refusal::NoLibrary), _) => Err(Refusal::Away { name: name() }),
        // What is wrong with one that cannot be read, opening it says.
        (step, _) => step,
    }
}

fn look(path: &Path, intent: Intent) -> Result<Step, Refusal> {
    let state = path.join(".library");
    if exists(&state.join("version.cbor"))? {
        // A library that is there is opened, also by someone who came to make one: the folder
        // chooser remembers the last folder.
        return if Workspace::has_account(path)? {
            Ok(Step::Unlock)
        } else {
            Ok(Step::Protect)
        };
    }
    match intent {
        Intent::Open => Err(Refusal::NoLibrary),
        Intent::Create if is_vacant(path)? => Ok(Step::Create),
        Intent::Create => Err(Refusal::NotEmpty),
    }
}

/// Whether something is at `path`. A path that leads through a file is of nothing.
fn exists(path: &Path) -> io::Result<bool> {
    match path.try_exists() {
        Err(error) if error.kind() == io::ErrorKind::NotADirectory => Ok(false),
        found => found,
    }
}

/// Whether nothing is at `path`, or an empty folder.
fn is_vacant(path: &Path) -> io::Result<bool> {
    match fs::read_dir(path) {
        Ok(mut entries) => Ok(entries.next().is_none()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotADirectory => Ok(false),
        Err(error) => Err(error),
    }
}

/// A library that is open, and what the first screen says of it.
#[derive(Debug)]
pub struct Opened {
    /// Its owner until the window lets it go.
    pub session: Session,
    /// What the session has to tell, from the start on. Ends with it.
    pub events: UnboundedReceiver<Event>,
    /// Where it is.
    pub path: PathBuf,
    /// What a computer remembers it by, wherever it is.
    pub id: Uuid,
    /// Its photos and albums.
    pub shelves: Shelves,
}

/// Open the library at `path` with the passphrase that `asked` asked for, making it first where that
/// was the question, or with the key that this computer remembers. The folder is looked at again,
/// because it can have changed meanwhile, and because an attempt that stopped half-way left a library
/// that only needs its passphrase.
///
/// # Errors
///
/// [`Refusal`]. A library that was made and not opened stays, and [`next_step`] asks for a
/// passphrase for it the next time.
#[tracing::instrument(skip_all, fields(path = %path.display(), ?asked))]
pub fn enter<'a>(
    path: &Path,
    asked: Step,
    credential: impl Into<Credential<'a>>,
) -> Result<Opened, Refusal> {
    let credential = credential.into();
    let opened = match (asked, look(path, Intent::Create)) {
        (Step::Create, Ok(Step::Create)) => create(path, credential),
        (_, Ok(Step::Unlock)) | (Step::Create | Step::Protect, Ok(Step::Protect)) => {
            unlock(path, credential)
        }
        // The library went away. A passphrase typed to open one never makes one.
        (Step::Unlock, Ok(Step::Protect)) => Err(Refusal::KeysMissing { file: ACCOUNT_FILE }),
        (_, Ok(Step::Create)) => Err(Refusal::NoLibrary),
        (_, Err(refusal)) => Err(refusal),
    };
    match &opened {
        Ok(opened) => tracing::info!(photos = opened.shelves.len(), "library open"),
        Err(refusal) => tracing::warn!(%refusal, "the library did not open"),
    }
    opened
}

/// The two steps of the CLI: `capsule library init`, and the first command to use the library.
fn create(path: &Path, credential: Credential<'_>) -> Result<Opened, Refusal> {
    init_library(path, &name_of(path))?.close()?;
    tracing::info!("library made");
    unlock(path, credential)
}

fn unlock(path: &Path, credential: Credential<'_>) -> Result<Opened, Refusal> {
    let opener = Opener {
        client_id: CLIENT_ID,
        client_version: env!("CARGO_PKG_VERSION"),
        sync_store: sync_store_path(),
    };
    let workspace = opener.open(path, credential)?;
    let id = workspace.device_id();
    let shelves = Shelves::read(&workspace);
    let (tell, events) = unbounded_channel();
    let session = Session::start(workspace, move |event| {
        tracing::debug!(?event, "library session");
        // Nobody listens any more when the window was closed.
        let _ = tell.send(event);
    })?;
    Ok(Opened {
        session,
        events,
        path: path.to_owned(),
        id,
        shelves,
    })
}

#[cfg(test)]
mod tests;

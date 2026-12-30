use std::path::{Path, PathBuf};

use capsule_core::sidecar::LIBRARY_CONFIG_VERSION;
use thiserror::Error;

use crate::library::lock::current_hostname;

#[derive(Debug, Error)]
pub enum LibraryError {
    #[error("library already exists at {0}")]
    AlreadyExists(PathBuf),

    /// A library was to be made where something else is. Nothing was written.
    #[error("{}", occupied(root, found))]
    DirectoryNotEmpty {
        root: PathBuf,
        /// The first thing there that an unfinished `init_library` does not leave.
        found: PathBuf,
    },

    /// There is no library in the folder, or no folder.
    #[error("there is no Capsule library at {}", .0.display())]
    NoLibrary(PathBuf),

    /// Making the library was cut off, and nothing but what that left is there: no photo and no
    /// key. Making it again finishes it.
    #[error(
        "making the library at {} was cut off before it was finished. It holds no photo and no \
         key. Nothing was changed. Create the library there again to finish it",
        .0.display()
    )]
    Unfinished(PathBuf),

    /// A library was to be created on a network filesystem. Nothing was written.
    #[error(
        "{} is on a network filesystem ({kind}), which does not reliably keep the file locks, \
         atomic renames and flushes a library depends on. Create the library on a local disk; \
         photos can still be imported from a network one",
        root.display()
    )]
    NetworkFilesystem {
        root: PathBuf,
        /// The filesystem's type, as the operating system names it.
        kind: String,
    },

    #[error(
        "`.library/version.cbor`, which says how a library is laid out, is missing or damaged \
         ({0}). Nothing was changed. If a library is there, put that file back from a copy of it"
    )]
    CorruptVersion(String),

    /// `.library/config.cbor` cannot be used. No photo and no key is in it, and
    /// [`repair_config`](crate::library::repair_config) writes it again.
    #[error(
        "{} {why}. It holds only the library's name and the dates it was last opened and scrubbed, \
         so no photo is lost. Nothing was changed. It has to be written again before the library \
         opens",
        path.display()
    )]
    ConfigUnreadable {
        path: PathBuf,
        /// What is wrong with it, to go on from its path.
        why: String,
    },

    /// A newer version wrote `.library/config.cbor`. It is left as it is.
    #[error(
        "{} has version {found}, and this Capsule reads version {LIBRARY_CONFIG_VERSION}: a newer \
         Capsule wrote it. Nothing was changed. Update Capsule to open the library",
        path.display()
    )]
    ConfigTooNew { path: PathBuf, found: u64 },

    /// The config was to be written again, and it is sound.
    #[error("{} is sound, so there is nothing to repair. Nothing was changed", .0.display())]
    ConfigSound(PathBuf),

    #[error("library is locked by PID {pid} on {hostname} (locked at {locked_at})")]
    Locked {
        pid: u32,
        hostname: String,
        locked_at: i64,
    },

    /// Another version of Capsule laid the library out. It is left as it is, because its files
    /// would be misread: no layout is migrated yet.
    #[error("{}", other_version(*found, *expected))]
    VersionMismatch { found: u8, expected: u8 },

    /// The catalog (`index/library.sqlite`) was stamped by a newer build than this one.
    ///
    /// A refusal, not a downgrade: the catalog is left byte-for-byte untouched and the lock
    /// is released, because an older binary cannot know what invariants the newer schema
    /// added. The recovery is to update Capsule (SSoT: Versioning — Client Catalog
    /// Migration). Typed here rather than flattened into [`Db`](Self::Db) so a client can
    /// tell the user *which* two versions disagree.
    #[error(
        "catalog schema v{found} is newer than this build supports (v{supported}); \
         update Capsule to open this library"
    )]
    CatalogTooNew { found: u32, supported: u32 },

    /// The folder of the index is gone. Nothing in it is an original or a record.
    #[error(
        "its index/ folder is missing. Your photos are not in it, and it can be made again. Run: \
         capsule library rebuild {}",
        .0.display()
    )]
    IndexMissing(std::path::PathBuf),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),

    #[error("CBOR error: {0}")]
    Cbor(String),
}

/// What stands in the way of a new library at `root`, and what to do about it.
fn occupied(root: &Path, found: &Path) -> String {
    let (root_shown, found) = (root.display(), found.display());
    if root.join(".library").is_dir() {
        return format!(
            "{root_shown} is not empty, and an unfinished library does not explain all of it: it \
             holds {found}. Nothing was changed. If it is a library, put its \
             `.library/version.cbor` back from a copy of it. Otherwise choose a new or an empty \
             folder"
        );
    }
    format!(
        "{root_shown} is not empty: it holds {found}. Nothing was changed. Choose a new or an empty \
         folder"
    )
}

/// Which of the two versions is behind, and what the user can do about it.
fn other_version(found: u8, expected: u8) -> String {
    if found > expected {
        return format!(
            "the library has layout version {found}, and this Capsule reads version {expected}: a \
             newer Capsule wrote it. Nothing was changed. Update Capsule to open it"
        );
    }
    format!(
        "the library has layout version {found}, and this Capsule reads version {expected}: an \
         earlier test version of Capsule wrote it, and nothing converts it. Nothing was changed. \
         Export its photos with the Capsule that wrote it, then import them into a new library"
    )
}

impl LibraryError {
    /// Whether this is [`Locked`](Self::Locked) by the process that asks, so by another part of
    /// the same program. The number alone does not say: another computer has the same ones.
    #[must_use]
    pub fn is_locked_by_this_process(&self) -> bool {
        matches!(
            self,
            Self::Locked { pid, hostname, .. }
                if *pid == std::process::id() && *hostname == current_hostname()
        )
    }
}

#[cfg(test)]
mod tests;

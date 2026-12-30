use thiserror::Error;

use crate::library::lock::current_hostname;

#[derive(Debug, Error)]
pub enum LibraryError {
    #[error("library already exists at {0}")]
    AlreadyExists(std::path::PathBuf),

    #[error("directory is not empty")]
    DirectoryNotEmpty,

    /// A library was to be created on a network filesystem. Nothing was written.
    #[error(
        "{} is on a network filesystem ({kind}), which does not reliably keep the file locks, \
         atomic renames and flushes a library depends on. Create the library on a local disk; \
         photos can still be imported from a network one",
        root.display()
    )]
    NetworkFilesystem {
        root: std::path::PathBuf,
        /// The filesystem's type, as the operating system names it.
        kind: String,
    },

    #[error("corrupt or missing version file: {0}")]
    CorruptVersion(String),

    #[error("library is locked by PID {pid} on {hostname} (locked at {locked_at})")]
    Locked {
        pid: u32,
        hostname: String,
        locked_at: i64,
    },

    #[error("version mismatch: found {found}, expected {expected}")]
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

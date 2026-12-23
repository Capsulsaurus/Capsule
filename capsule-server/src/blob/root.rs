//! Owning a blob root, and what `serve` asks of the filesystem under it before it starts.
//!
//! In-flight range claims, finalization claims and chunk budgets are the memory of one process,
//! and boot recovery takes over every claim it finds. A second server on the same root would make
//! both wrong, so one process holds [`RootLock`] for its lifetime
//! (design/filesystem/server.md, RO1; ADR-0025).
//!
//! [`RootLock::probe`] then checks what can be checked from inside: that the filesystem is not of a kind
//! known to break the contract, that a rename replaces its target across the tree's directories,
//! and that a lock really excludes a second holder (FC5). It cannot see a disk, controller or
//! hypervisor that acknowledges a flush it has not made, so passing it is not a proof of crash
//! safety: only a power-cut drill is.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use super::address::{blobs_dir, incoming_dir, quarantine_dir};

/// Where the server keeps files of its own, under the blob root.
const SERVER_DIR: &str = ".server";

/// The lock's file name in [`SERVER_DIR`].
const LOCK_FILE: &str = "lock";

/// The probe's file name. Fixed, so what a crash leaves is replaced by the next start.
const PROBE_FILE: &str = ".rename-probe";

/// Why a blob root cannot be served from.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RootError {
    /// Another process holds the lock.
    #[error(
        "another capsule-server process owns the blob root {root} (it holds {SERVER_DIR}/{LOCK_FILE}): \
         one process serves a blob root at a time. Stop the other one first"
    )]
    Owned {
        /// The blob root.
        root: String,
    },
    /// The filesystem is of a kind that breaks the contract.
    #[error(
        "the blob root {root} is on {kind}, which does not keep the promises the blob store \
         depends on: atomic renames, honoured flushes and shared locks. Move it to a supported \
         filesystem"
    )]
    Unsupported {
        /// The blob root.
        root: String,
        /// The filesystem, by its usual name.
        kind: &'static str,
    },
    /// A rename did not replace its target whole.
    #[error("the filesystem of the blob root {root} does not rename atomically: {detail}")]
    Rename {
        /// The blob root.
        root: String,
        /// What was observed.
        detail: String,
    },
    /// Two descriptors could hold the lock at once.
    #[error(
        "file locks do not work on the filesystem of the blob root {root}: a second descriptor \
         took a lock the first one holds"
    )]
    Locks {
        /// The blob root.
        root: String,
    },
    /// The filesystem refused an operation.
    #[error("the blob root {root} could not be checked: could not {operation}: {detail}")]
    Io {
        /// The blob root.
        root: String,
        /// What was being attempted.
        operation: &'static str,
        /// The filesystem's own description.
        detail: String,
    },
}

/// The exclusive ownership of a blob root, held until it is dropped or the process ends.
#[derive(Debug)]
#[must_use = "the root is owned only while the lock is held"]
pub struct RootLock {
    root: PathBuf,
    path: PathBuf,
    _file: File,
}

impl RootLock {
    /// Take the lock on `root`, creating the root when it is absent.
    ///
    /// # Errors
    ///
    /// [`RootError::Owned`] when another process holds it.
    pub fn acquire(root: &Path) -> Result<Self, RootError> {
        let fail = |operation| {
            move |error: std::io::Error| RootError::Io {
                root: root.display().to_string(),
                operation,
                detail: error.to_string(),
            }
        };
        let dir = root.join(SERVER_DIR);
        std::fs::create_dir_all(&dir).map_err(fail("create its .server directory"))?;
        let path = dir.join(LOCK_FILE);
        let file = open_lock(&path).map_err(fail("open its lock file"))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(RootError::Owned {
                    root: root.display().to_string(),
                });
            }
            Err(TryLockError::Error(error)) => return Err(fail("lock its lock file")(error)),
        }
        tracing::info!(root = %root.display(), lock = %path.display(), "took ownership of the blob root");
        Ok(Self {
            root: root.to_owned(),
            path,
            _file: file,
        })
    }

    /// Check the filesystem under the root this lock owns.
    ///
    /// # Errors
    ///
    /// The first promise of the filesystem contract seen broken.
    pub fn probe(&self) -> Result<(), RootError> {
        refuse_unsupported(&self.root)?;
        self.probe_lock()?;
        self.probe_rename()?;
        tracing::info!(
            root = %self.root.display(),
            "the blob root's filesystem renames and locks as required; whether it survives a \
             power cut is not something a probe can show"
        );
        Ok(())
    }

    /// A second descriptor must be refused the lock this one holds.
    fn probe_lock(&self) -> Result<(), RootError> {
        let second =
            open_lock(&self.path).map_err(|error| self.io("open its lock file again", &error))?;
        match second.try_lock() {
            Err(TryLockError::WouldBlock) => Ok(()),
            Err(TryLockError::Error(error)) => {
                Err(self.io("lock its lock file a second time", &error))
            }
            Ok(()) => Err(RootError::Locks {
                root: self.root.display().to_string(),
            }),
        }
    }

    /// Rename along the two paths a blob takes, `incoming/` to `blobs/` and `blobs/` to
    /// `quarantine/`, onto a file that is already there and held open.
    fn probe_rename(&self) -> Result<(), RootError> {
        let [incoming, blobs, quarantine] = [
            incoming_dir(&self.root),
            blobs_dir(&self.root),
            quarantine_dir(&self.root),
        ];
        for dir in [&incoming, &blobs, &quarantine] {
            std::fs::create_dir_all(dir)
                .map_err(|error| self.io("create a blob store directory", &error))?;
        }
        for (from, to) in [(&incoming, &blobs), (&blobs, &quarantine)] {
            self.probe_rename_between(&from.join(PROBE_FILE), &to.join(PROBE_FILE))?;
        }
        std::fs::remove_file(quarantine.join(PROBE_FILE))
            .map_err(|error| self.io("remove its rename probe", &error))
    }

    fn probe_rename_between(&self, from: &Path, to: &Path) -> Result<(), RootError> {
        use std::io::Read as _;

        let broken = |detail: String| RootError::Rename {
            root: self.root.display().to_string(),
            detail,
        };
        let write = |path: &Path, bytes: &[u8]| {
            let mut file = File::create(path)?;
            file.write_all(bytes)?;
            file.sync_all()
        };
        write(to, b"old").map_err(|error| self.io("write a rename probe", &error))?;
        write(from, b"new").map_err(|error| self.io("write a rename probe", &error))?;
        let mut held = File::open(to).map_err(|error| self.io("open its rename probe", &error))?;
        std::fs::rename(from, to).map_err(|error| {
            broken(format!(
                "renaming {} over {} failed: {error}",
                from.display(),
                to.display()
            ))
        })?;
        if from.exists() {
            return Err(broken("the source is still there after the rename".into()));
        }
        let mut before = Vec::new();
        held.read_to_end(&mut before)
            .map_err(|error| broken(format!("the replaced file stopped reading: {error}")))?;
        let after = std::fs::read(to).map_err(|error| self.io("read its rename probe", &error))?;
        if before != b"old" || after != b"new" {
            return Err(broken(
                "a reader of the replaced file or of the new one saw the other's bytes".into(),
            ));
        }
        Ok(())
    }

    fn io(&self, operation: &'static str, error: &std::io::Error) -> RootError {
        RootError::Io {
            root: self.root.display().to_string(),
            operation,
            detail: error.to_string(),
        }
    }
}

/// Open the lock file for writing, creating it. For writing because NFS refuses an exclusive lock
/// on a read-only descriptor.
fn open_lock(path: &Path) -> std::io::Result<File> {
    let open = || {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
    };
    match open() {
        Err(error) if error.kind() == ErrorKind::Interrupted => open(),
        other => other,
    }
}

/// Refuse a filesystem known to break the contract.
#[cfg(target_os = "linux")]
fn refuse_unsupported(root: &Path) -> Result<(), RootError> {
    let stat = rustix::fs::statfs(root).map_err(|error| RootError::Io {
        root: root.display().to_string(),
        operation: "read its filesystem type",
        detail: error.to_string(),
    })?;
    // The magic numbers are 32 bits; the field's width and sign differ by architecture.
    let magic = stat.f_type as u32;
    tracing::debug!(root = %root.display(), magic = format_args!("{magic:#x}"), "read the blob root's filesystem type");
    match unsupported_kind(magic) {
        Some(kind) => Err(RootError::Unsupported {
            root: root.display().to_string(),
            kind,
        }),
        None => Ok(()),
    }
}

/// Only Linux names a filesystem by a number this knows.
#[cfg(not(target_os = "linux"))]
fn refuse_unsupported(_root: &Path) -> Result<(), RootError> {
    Ok(())
}

/// The name of a filesystem the self-hosting guide lists as not supported, by its magic number
/// (`statfs(2)`).
#[cfg(any(target_os = "linux", test))]
fn unsupported_kind(magic: u32) -> Option<&'static str> {
    match magic {
        0x517b | 0xff53_4d42 | 0xfe53_4d42 => Some("an SMB/CIFS share"),
        0x6573_5546 => Some("a FUSE filesystem"),
        0x0102_1997 => Some("a 9P share of a virtual machine's host"),
        0x786f_4256 => Some("a VirtualBox shared folder"),
        0x4d44 | 0x2011_bab0 => Some("a FAT filesystem"),
        _ => None,
    }
}

#[cfg(test)]
mod tests;

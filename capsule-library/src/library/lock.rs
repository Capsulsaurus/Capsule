//! One process at a time opens a library (filesystem/client L7), held by an operating-system
//! lock on `.library/lock`.
//!
//! The **lock** is the exclusion, never the file: the file is created once and stays, because
//! deleting a locked file lets the next opener lock a different one of the same name while the
//! first is still held. The operating system drops the lock when its holder ends, however it
//! ends, so nothing has to judge whether a leftover file is stale. The holder writes who it is
//! into the file for the message a refused opener shows, and only for that.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::library::error::LibraryError;

/// Who holds the lock, for a person to read. Never consulted to decide anything.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LockRecord {
    pub pid: u32,
    pub hostname: String,
    pub locked_at: i64,
}

/// The held library lock. Dropping it releases the lock and leaves the file in place.
#[derive(Debug)]
pub(crate) struct LibraryLock {
    file: File,
}

impl LibraryLock {
    /// Take the lock on the library at `root`, or report [`LibraryError::Locked`] with whatever
    /// its holder recorded. Never waits.
    pub(crate) fn try_acquire(root: &Path) -> Result<Self, LibraryError> {
        let path = root.join(".library/lock");
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                // Absent while the holder is still writing it, and unreadable on a platform whose
                // locks are mandatory: the refusal stands either way.
                let mut contents = String::new();
                let holder = file
                    .read_to_string(&mut contents)
                    .ok()
                    .and_then(|_| serde_json::from_str::<LockRecord>(&contents).ok());
                tracing::warn!(path = %path.display(), ?holder, "library lock: held by another opener");
                let holder = holder.unwrap_or(LockRecord {
                    pid: 0,
                    hostname: "unknown".to_owned(),
                    locked_at: 0,
                });
                return Err(LibraryError::Locked {
                    pid: holder.pid,
                    hostname: holder.hostname,
                    locked_at: holder.locked_at,
                });
            }
            Err(TryLockError::Error(e)) => return Err(LibraryError::Io(e)),
        }
        let record = LockRecord {
            pid: std::process::id(),
            hostname: current_hostname(),
            locked_at: now_secs(),
        };
        let json = serde_json::to_vec(&record)
            .map_err(|e| LibraryError::Io(std::io::Error::other(e.to_string())))?;
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&json)?;
        tracing::debug!(path = %path.display(), "library lock: taken");
        Ok(Self { file })
    }
}

impl Drop for LibraryLock {
    fn drop(&mut self) {
        // The record goes first, so no opener is told of a holder that has left. Closing the file
        // would release the lock too; releasing it here does not wait on a duplicated handle.
        let _ = self.file.set_len(0);
        if let Err(e) = self.file.unlock() {
            tracing::warn!(error = %e, "library lock: not released; closing the file releases it");
        }
    }
}

/// The app, as the system names its process.
const APP: &str = "capsule-desktop";

/// The command line, as the system names its process.
const CLI: &str = "capsule";

/// Who has a library open, and what frees it. The record has no name of the program, and the process
/// still runs while its lock holds, so on this computer the system is asked.
pub(crate) fn held_by(pid: u32, hostname: &str) -> String {
    let is_here = hostname != "unknown" && hostname == current_hostname();
    let program = is_here.then(|| program_of(pid)).flatten();
    describe_holder(program.as_deref(), pid, hostname)
}

fn describe_holder(program: Option<&str>, pid: u32, hostname: &str) -> String {
    match program {
        Some(APP) => format!(
            "the library is open in the Capsule app ({APP}, process {pid}). To free it, choose Close \
             Library there, press Ctrl+W, or close the app's window"
        ),
        Some(CLI) => format!(
            "the library is open in another {CLI} command (process {pid}). Wait until it is done, or \
             stop it, and try again"
        ),
        // Its holder is still writing the record, or it cannot be read.
        _ if pid == 0 => {
            "the library is open in another program. Close it there, and try again".to_owned()
        }
        // A container may have this computer's name and numbers of its own. So the name of any other
        // program could be of one that has nothing to do with the library.
        _ => format!(
            "the library is open in another program (process {pid} on {hostname}). Close it there, \
             and try again"
        ),
    }
}

/// What the system calls the process `pid`. `None` where it does not say.
fn program_of(pid: u32) -> Option<String> {
    let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

pub(crate) fn current_hostname() -> String {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/etc/hostname").map_or_else(
            |_| std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".to_string()),
            |s| s.trim().to_string(),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::var("HOSTNAME")
            .or_else(|_| std::env::var("COMPUTERNAME"))
            .unwrap_or_else(|_| "unknown".to_string())
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests;

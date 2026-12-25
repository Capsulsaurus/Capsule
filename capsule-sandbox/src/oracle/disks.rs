//! A snapshot's disks as directories, without asking a guest anything (rule O1).

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::error::{Context as _, Failure, Reason, Result};
use crate::machine::copy_disk;
use crate::process::{self, tool};
use crate::state::State;

/// A directory in the container's memory that goes when this value does.
#[derive(Debug)]
pub struct Scratch(pub PathBuf);

impl Scratch {
    /// Makes one that no other user can read.
    pub fn new(name: &str) -> Result<Self> {
        let path = std::env::temp_dir().join(format!("oracle-{}-{name}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .doing("making a scratch directory")?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Copies the files of a data disk into `to`. The disk is never mounted: a file system made by a
/// hostile guest meets a parser in a container and not the host's kernel.
///
/// The disk may have been cut off in the middle of a write, so its journal is played on a copy of
/// it first. Returns what `e2fsck` had to repair beyond the journal.
pub fn extract(state: &State, disk: &Path, to: &Path) -> Result<Vec<String>> {
    let copy = state.claim(state.path("runs/work/oracle.raw"))?;
    copy_disk(disk, &copy)?;
    let copied = copy.display().to_string();
    let mut journal = Command::new("e2fsck");
    journal.args(["-f", "-y", &copied]);
    let checked = process::run(journal, &[], Duration::from_mins(10))?;
    // 0 is clean and 1 is repaired. Anything else is a disk that cannot be judged.
    if !matches!(checked.code, Some(0 | 1)) {
        let _ = fs::remove_file(&copy);
        return Err(Failure::new(
            Reason::Unchecked,
            format!(
                "the file system cannot be read: e2fsck gave {:?}",
                checked.code
            ),
        ));
    }
    let repaired = repairs(&checked.text());
    let dumped = tool(
        "debugfs",
        &["-R", &format!("rdump / {}", to.display()), &copied],
    );
    fs::remove_file(&copy).doing("removing the oracle's copy of a disk")?;
    dumped?;
    Ok(repaired)
}

/// What `e2fsck` had to repair, with what it said of it. The two free counts in the superblock are
/// left out: ext4 does not journal them, so after any power cut they are stale, and the kernel
/// counts again when it mounts.
fn repairs(report: &str) -> Vec<String> {
    let mut said = "";
    let mut found = Vec::new();
    for line in report.lines().filter(|line| !line.trim().is_empty()) {
        let asked = line.contains("? yes");
        let about = if line.trim_start().starts_with("Fix?") {
            said
        } else {
            line
        };
        if asked
            && !about.starts_with("Free blocks count wrong (")
            && !about.starts_with("Free inodes count wrong (")
            // The oracle's clock is right, and a guest's may have been set ahead.
            && !about.contains("is in the future.")
        {
            found.push(about.trim().to_owned());
        }
        said = line;
    }
    found
}

/// Every regular file under `root`, in no order.
pub fn files_under(root: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut open = vec![root.to_path_buf()];
    while let Some(dir) = open.pop() {
        // A directory the guest closed to its owner is opened again: the copy is ours.
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        for entry in fs::read_dir(&dir).doing(format!("listing {}", dir.display()))? {
            let entry = entry.doing("listing a directory")?;
            let kind = entry.file_type().doing("reading a file's kind")?;
            if kind.is_dir() {
                open.push(entry.path());
            } else if kind.is_file() {
                files.push(entry.path());
            }
        }
    }
    Ok(files)
}

/// Whether the last part of `path` ends with `end`.
pub fn ends_with(path: &Path, end: &str) -> bool {
    path.file_name()
        .map(OsStr::as_bytes)
        .is_some_and(|name| name.ends_with(end.as_bytes()))
}

/// Copies the directories and regular files under `from` into the new directory `to`, and nothing
/// else: a link that a hostile guest made stays behind.
pub fn copy_plain(from: &Path, to: &Path) -> Result<()> {
    let doing = "copying a server's files";
    fs::DirBuilder::new().mode(0o700).create(to).doing(doing)?;
    let _ = fs::set_permissions(from, fs::Permissions::from_mode(0o700));
    for entry in fs::read_dir(from).doing(doing)? {
        let entry = entry.doing(doing)?;
        let kind = entry.file_type().doing(doing)?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_plain(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &target).doing(doing)?;
            // PostgreSQL refuses a data file that its group can write to, and a blob is read-only.
            fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).doing(doing)?;
        }
    }
    Ok(())
}

/// The key a server signs with, from the settings on its disk. Nothing else in them is used.
pub fn attestation_seed(server: &Path) -> Result<[u8; 64]> {
    let file = server.join("server.env");
    // A link would name a file of this container.
    if !fs::symlink_metadata(&file).is_ok_and(|meta| meta.is_file()) {
        return Err(Failure::new(
            Reason::Unchecked,
            "the server has no settings",
        ));
    }
    let settings = fs::read(file).doing("reading the server's settings")?;
    String::from_utf8_lossy(&settings)
        .lines()
        .find_map(|line| line.strip_prefix("ATTESTATION_KEY_SEED="))
        .and_then(|value| STANDARD.decode(value).ok())
        .and_then(|seed| seed.try_into().ok())
        .ok_or_else(|| Failure::new(Reason::Unchecked, "no attestation key of 64 bytes"))
}

#[cfg(test)]
mod tests;

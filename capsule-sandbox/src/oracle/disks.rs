//! A snapshot's disks as directories, without asking a guest anything (rule O1).

use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::Read as _;
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};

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
    tame(to)?;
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

/// Leaves only directories and regular files of what a guest's disk held, all of them open to their
/// owner. A link in it would lead whoever reads the tree to a file of this container, so none is
/// left for any later step to follow.
fn tame(root: &Path) -> Result<()> {
    let doing = "looking through a guest's files";
    let too_much = || Failure::new(Reason::Unchecked, "the disk holds more than is judged");
    let (mut bytes, mut entries) = (0u64, 0u64);
    // `root` is the tool's own new directory, and no link.
    let mut open = vec![root.to_path_buf()];
    while let Some(dir) = open.pop() {
        for entry in fs::read_dir(&dir).doing(doing)? {
            let path = entry.doing(doing)?.path();
            let there = fs::symlink_metadata(&path).doing(doing)?;
            let mode = if there.is_dir() {
                0o700
            } else if there.is_file() {
                0o600
            } else {
                fs::remove_file(&path).doing("removing a guest's link")?;
                continue;
            };
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).doing(doing)?;
            entries += 1;
            // Of a file with holes this counts them as well: whoever reads it has them as zeroes.
            bytes = bytes.saturating_add(if there.is_file() { there.len() } else { 0 });
            if entries > DISK_ROOM.entries || bytes > DISK_ROOM.bytes {
                return Err(too_much());
            }
            if there.is_dir() {
                open.push(path);
            }
        }
    }
    // The space is bounded as well, and `debugfs` goes on after a write that found none.
    let left = rustix::fs::statvfs(root).doing(doing)?;
    if left.f_bavail * left.f_frsize < SPACE_FLOOR || (left.f_files > 0 && left.f_favail == 0) {
        return Err(too_much());
    }
    Ok(())
}

/// Every regular file under `root`, in no order. No link is followed, `root` included.
pub fn files_under(root: &Path) -> Result<Vec<PathBuf>> {
    let there = fs::symlink_metadata(root).doing(format!("listing {}", root.display()))?;
    if !there.is_dir() {
        return Err(Failure::new(
            Reason::Internal,
            format!("{} is no directory", root.display()),
        ));
    }
    let mut files = Vec::new();
    let mut open = vec![root.to_path_buf()];
    while let Some(dir) = open.pop() {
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

/// How much of a guest's a copy may still take.
#[derive(Debug, Clone, Copy)]
pub struct Room {
    /// Bytes of files.
    pub bytes: u64,
    /// Files and directories.
    pub entries: u64,
    /// Directories inside one another.
    pub depth: u32,
}

/// What of one disk is judged.
const DISK_ROOM: Room = Room {
    bytes: 4 << 30,
    entries: 500_000,
    depth: 64,
};

/// What of one server's files a judging container is given. Its own space is twice the bytes
/// (`mise-tasks/sandbox`), since a database that starts writes.
pub const COPY_ROOM: Room = Room {
    bytes: 1 << 30,
    entries: 100_000,
    depth: 32,
};

/// Less free than this after a disk was read means that it did not fit.
const SPACE_FLOOR: u64 = 16 << 20;

/// Opens what `name` is in `at`, and never what a link there leads to.
fn open_plain(at: BorrowedFd<'_>, name: &CStr, kind: OFlags) -> rustix::io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC | kind;
    rustix::fs::openat(at, name, flags, Mode::empty())
}

/// Copies the directories and regular files of `root/part` into the new directory `to`, and nothing
/// else. A link that a hostile guest made is refused when it is `root` or `part`, and stays behind
/// when it is further in. The copy ends where `room` does.
pub fn copy_plain(root: &Path, part: &str, to: &Path, room: &mut Room) -> Result<()> {
    let refused = |_| Failure::new(Reason::Unchecked, format!("its {part} is no directory"));
    let name = CString::new(part).doing("naming a server's files")?;
    let whole = CString::new(root.as_os_str().as_bytes()).doing("naming a server's files")?;
    let root = open_plain(rustix::fs::CWD, &whole, OFlags::DIRECTORY).map_err(refused)?;
    let from = open_plain(root.as_fd(), &name, OFlags::DIRECTORY).map_err(refused)?;
    copy_dir(&from, to, room)
}

fn copy_dir(from: &OwnedFd, to: &Path, room: &mut Room) -> Result<()> {
    let doing = "copying a server's files";
    let too_much = || Failure::new(Reason::Unchecked, "it stores more than is judged");
    room.depth = room.depth.checked_sub(1).ok_or_else(too_much)?;
    fs::DirBuilder::new().mode(0o700).create(to).doing(doing)?;
    for entry in rustix::fs::Dir::read_from(from).doing(doing)? {
        let entry = entry.doing(doing)?;
        let name = entry.file_name();
        if [c".", c".."].contains(&name) {
            continue;
        }
        let there = rustix::fs::statat(from, name, AtFlags::SYMLINK_NOFOLLOW).doing(doing)?;
        let target = to.join(OsStr::from_bytes(name.to_bytes()));
        room.entries = room.entries.checked_sub(1).ok_or_else(too_much)?;
        match FileType::from_raw_mode(there.st_mode) {
            FileType::Directory => {
                let inner = open_plain(from.as_fd(), name, OFlags::DIRECTORY).doing(doing)?;
                copy_dir(&inner, &target, room)?;
            }
            FileType::RegularFile => {
                let file =
                    File::from(open_plain(from.as_fd(), name, OFlags::empty()).doing(doing)?);
                // PostgreSQL refuses a data file that its group can write to.
                let mut copy = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&target)
                    .doing(doing)?;
                let size = there.st_size.unsigned_abs();
                room.bytes = room.bytes.checked_sub(size).ok_or_else(too_much)?;
                std::io::copy(&mut file.take(size), &mut copy).doing(doing)?;
            }
            _ => {}
        }
    }
    room.depth += 1;
    Ok(())
}

/// The key a server signs with, from the settings on its disk. Nothing else in them is used.
pub fn attestation_seed(server: &Path) -> Result<[u8; 64]> {
    let file = server.join("server.env");
    // A link would name a file of this container.
    if !fs::symlink_metadata(&file).is_ok_and(|meta| meta.is_file() && meta.len() < 65536) {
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

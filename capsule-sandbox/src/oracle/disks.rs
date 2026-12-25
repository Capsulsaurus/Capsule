//! A snapshot's disks as directories, and a server's database as a running copy, without asking a
//! guest anything (rule O1).

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::error::{Context as _, Failure, Reason, Result};
use crate::machine::copy_disk;
use crate::process::{self, Output, tool};
use crate::state::State;

const POSTGRES: &str = "/usr/lib/postgresql/18/bin";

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
    let copy = state.claim(state.path("work/oracle.raw"))?;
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

/// The settings a server's operator wrote, from the file on its disk.
pub fn settings(server: &Path) -> Result<Vec<(String, String)>> {
    Ok(fs::read_to_string(server.join("server.env"))
        .doing("reading the server's settings")?
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect())
}

/// A copy of a server's database, running in the container.
#[derive(Debug)]
pub struct Database {
    server: Child,
    socket: Scratch,
}

impl Database {
    /// Starts PostgreSQL on a copied data directory.
    pub fn open(data: &Path) -> Result<Self> {
        files_under(data)?;
        let _ = fs::remove_file(data.join("postmaster.pid"));
        let socket = Scratch::new("socket")?;
        let server = Command::new(format!("{POSTGRES}/postgres"))
            .arg("-D")
            .arg(data)
            .args(["-c", "listen_addresses=", "-c"])
            .arg(format!("unix_socket_directories={}", socket.0.display()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .doing("starting PostgreSQL on a copy")?;
        let database = Self { server, socket };
        let until = Instant::now() + Duration::from_mins(1);
        while database.query("select 1").is_err() {
            if Instant::now() > until {
                return Err(Failure::new(
                    Reason::Unchecked,
                    "the server's database does not open",
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(database)
    }

    /// The URL other programs reach it at.
    pub fn url(&self) -> String {
        format!(
            "postgres://capsule@localhost/capsule?host={}",
            self.socket.0.display()
        )
    }

    fn client(&self, program: &str, args: &[&str]) -> Result<Output> {
        let mut command = Command::new(format!("{POSTGRES}/{program}"));
        command
            .args(["-h", &self.socket.0.display().to_string(), "-U", "capsule"])
            .args(args);
        process::run(command, &[], Duration::from_mins(5))?.success(Reason::Unchecked, program)
    }

    /// The rows of a query, their columns apart.
    pub fn query(&self, sql: &str) -> Result<Vec<Vec<String>>> {
        let args = [
            "-d", "capsule", "-X", "-q", "-A", "-t", "-F", "\t", "-c", sql,
        ];
        Ok(self
            .client("psql", &args)?
            .text()
            .lines()
            .map(|line| line.split('\t').map(str::to_owned).collect())
            .collect())
    }

    /// Writes every row as text. On the disk a long value is compressed, and a search of its bytes
    /// alone would miss what is in it.
    pub fn dump(&self, to: &Path) -> Result<()> {
        let to = to.display().to_string();
        self.client("pg_dump", &["-d", "capsule", "--inserts", "-f", &to])?;
        Ok(())
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

#[cfg(test)]
mod tests;

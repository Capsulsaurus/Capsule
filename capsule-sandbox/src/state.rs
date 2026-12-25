//! The state directory: what the tool made, what is free, and the journal of a run.
//!
//! ```text
//! images/            base.raw, vmlinuz, initrd, image.json      made by `images`
//! corpus/            the synthetic library, and manifest.json   made by `images`
//! builds/<commit>/   capsule, capsule-server, …                 made by `install`
//! runs/<id>/         run.json, journal.jsonl, keys, guests/<name>/, out/, capture/
//! snapshots/<name>/  one disk pair per guest
//! manifest           every path above, one a line: all that `clean` may remove
//! ```

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::error::{Context as _, Failure, Reason, Result};

/// Where the container mounts the state directory.
pub const MOUNT: &str = "/state";

/// The variable that names another place, for tests.
pub const DIR_VAR: &str = "CAPSULE_SANDBOX_STATE";

/// Below this much free space nothing starts and no snapshot is taken (rule B2).
pub const FREE_FLOOR: u64 = 20 << 30;

/// What all guests, snapshots and logs may use together (rule B1).
pub const DISK_CEILING: u64 = 40 << 30;

/// How much of a stream a document carries before the rest goes to a file (rule C2).
pub const INLINE: usize = 4096;

/// The state directory of one developer.
#[derive(Debug, Clone)]
pub struct State {
    root: PathBuf,
}

impl State {
    /// Opens the state directory, refusing root (rule I4).
    pub fn open() -> Result<Self> {
        if rustix::process::geteuid().is_root() {
            return Err(Failure::new(
                Reason::RunsAsRoot,
                "the sandbox refuses to run as root",
            ));
        }
        let root = std::env::var_os(DIR_VAR).map_or_else(|| PathBuf::from(MOUNT), PathBuf::from);
        Self::at(root)
    }

    /// Opens the state directory at `root`.
    pub fn at(root: PathBuf) -> Result<Self> {
        if !root.is_dir() {
            return Err(Failure::new(
                Reason::StateDir,
                format!("{} is not a directory", root.display()),
            ));
        }
        Ok(Self { root })
    }

    /// An absolute path under the state directory.
    pub fn path(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.root.join(relative)
    }

    /// `path` as a document names it: from the state directory, since the host and the container
    /// know it by different names.
    pub fn shown(&self, path: &Path) -> String {
        let relative = path.strip_prefix(&self.root).unwrap_or(path);
        format!("$CAPSULE_SANDBOX_DIR/{}", relative.display())
    }

    /// Records that the tool makes `path`, before it is made, so that a crash leaves nothing
    /// `clean` does not know. Returns the path.
    pub fn claim(&self, path: PathBuf) -> Result<PathBuf> {
        let relative = path
            .strip_prefix(&self.root)
            .doing("claiming a path outside the state directory")?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).doing(format!("making {}", parent.display()))?;
        }
        let known = self.claimed()?;
        let line = relative.display().to_string();
        if !known.contains(&line) {
            let mut manifest = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.path("manifest"))
                .doing("opening the manifest")?;
            writeln!(manifest, "{line}").doing("writing the manifest")?;
        }
        Ok(path)
    }

    fn claimed(&self) -> Result<BTreeSet<String>> {
        match File::open(self.path("manifest")) {
            Ok(file) => BufReader::new(file)
                .lines()
                .collect::<std::io::Result<_>>()
                .doing("reading the manifest"),
            Err(_) => Ok(BTreeSet::new()),
        }
    }

    /// Removes what the manifest names, one file at a time, then the directories that leaves
    /// empty. Anything else in the directory stays (rule B4).
    pub fn clean(&self) -> Result<Vec<String>> {
        let claimed = self.claimed()?;
        let mut removed = Vec::new();
        let mut parents = BTreeSet::new();
        for relative in &claimed {
            let path = self.path(relative);
            // A line that climbs out of the directory was not written by `claim`.
            if Path::new(relative)
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
            {
                continue;
            }
            if fs::symlink_metadata(&path).is_ok() {
                fs::remove_file(&path).doing(format!("removing {}", path.display()))?;
                removed.push(relative.clone());
            }
            parents.extend(
                Path::new(relative)
                    .ancestors()
                    .skip(1)
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .map(Path::to_path_buf),
            );
        }
        // Children sort after their parents, so the reverse order empties from the leaves.
        for parent in parents.iter().rev() {
            // Fails where something else is inside, which then stays.
            let _ = fs::remove_dir(self.path(parent));
        }
        let _ = fs::remove_file(self.path("manifest"));
        Ok(removed)
    }

    /// Free bytes under the state directory.
    pub fn free(&self) -> Result<u64> {
        let stat = rustix::fs::statvfs(&self.root).doing("reading the free space")?;
        Ok(stat.f_bavail * stat.f_frsize)
    }

    /// Refuses when less than [`FREE_FLOOR`] is free, or the tool's own files are over
    /// [`DISK_CEILING`].
    pub fn check_space(&self) -> Result<()> {
        let free = self.free()?;
        if free < FREE_FLOOR {
            return Err(Failure::new(
                Reason::NoSpace,
                format!(
                    "{} GiB free under the state directory; the floor is {}",
                    free >> 30,
                    FREE_FLOOR >> 30
                ),
            ));
        }
        let used = self.used()?;
        if used > DISK_CEILING {
            return Err(Failure::new(
                Reason::NoSpace,
                format!(
                    "the sandbox's files use {} GiB; the ceiling is {}",
                    used >> 30,
                    DISK_CEILING >> 30
                ),
            ));
        }
        Ok(())
    }

    /// The blocks that the files in the manifest take. Copies that share blocks count twice, so
    /// this never says less than the truth.
    pub fn used(&self) -> Result<u64> {
        use std::os::unix::fs::MetadataExt as _;
        Ok(self
            .claimed()?
            .iter()
            .filter_map(|relative| fs::symlink_metadata(self.path(relative)).ok())
            .map(|meta| meta.blocks() * 512)
            .sum())
    }

    /// The run in progress, or the last one.
    pub fn current_run(&self) -> Result<PathBuf> {
        let id = fs::read_to_string(self.path("current"))
            .map_err(|_| Failure::new(Reason::NotUp, "no run yet: `up` starts one"))?;
        Ok(self.path("runs").join(id.trim()))
    }
}

/// The files of one run: its journal and the outputs too long for a document.
#[derive(Debug, Clone)]
pub struct RunDir {
    state: State,
    /// `runs/<id>`.
    pub path: PathBuf,
}

impl RunDir {
    /// The run in `path`.
    pub fn new(state: &State, path: PathBuf) -> Self {
        Self {
            state: state.clone(),
            path,
        }
    }

    /// Appends one action (rule C5).
    pub fn journal(&self, entry: &Value) -> Result<()> {
        let path = self.state.claim(self.path.join("journal.jsonl"))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .doing("opening the journal")?;
        writeln!(file, "{entry}").doing("writing the journal")
    }

    /// Every entry of the journal, in order.
    pub fn entries(&self) -> Result<Vec<Value>> {
        let Ok(file) = File::open(self.path.join("journal.jsonl")) else {
            return Ok(Vec::new());
        };
        BufReader::new(file)
            .lines()
            .map(|line| {
                let line = line.doing("reading the journal")?;
                serde_json::from_str(&line).doing("decoding the journal")
            })
            .collect()
    }

    /// A stream of a guest as a document holds it: whole when short, else its first lines and the
    /// file with all of it. Always inside a field that says who wrote it (rule I6).
    pub fn stream(&self, name: &str, bytes: &[u8]) -> Result<Value> {
        let text = String::from_utf8_lossy(bytes);
        if bytes.len() <= INLINE {
            return Ok(json!({ "text": text, "bytes": bytes.len() }));
        }
        let out = self.path.join("out");
        fs::create_dir_all(&out).doing("making the output directory")?;
        let next = fs::read_dir(&out).doing("listing the outputs")?.count() + 1;
        let path = self.state.claim(out.join(format!("{next:04}-{name}")))?;
        fs::write(&path, bytes).doing("writing an output")?;
        let mut cut = INLINE;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        let head = text[..cut]
            .rsplit_once('\n')
            .map_or(&text[..cut], |(a, _)| a);
        Ok(json!({ "text": head, "bytes": bytes.len(), "file": self.state.shown(&path) }))
    }
}

#[cfg(test)]
mod tests;

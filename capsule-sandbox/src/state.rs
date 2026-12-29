//! The state directory: what the tool made, what is free, and the journal of a run.
//!
//! ```text
//! capsule-sandbox.state     says whose directory it is; without it nothing starts
//! images/                   base.raw, vmlinuz, initrd                 made by `images`
//! corpus/                   the synthetic library, and manifest.json  made by `images`
//! builds/<commit>/          capsule, capsule-server, …                made by the host script
//! runs/<id>/                run.json, journal.jsonl, keys, guests/<name>/, out/, capture/
//! runs/current              the last run's name
//! snapshots/<name>/         one disk pair per guest
//! judge-<server>/           what a judging container is given of one server's disk
//! ```
//!
//! Each is a mount of its own, and a container has only those it needs (rule I8). So each that the
//! tool writes to has a manifest of its own, `.made`: every path the tool made there, one a line,
//! and all that `clean` may remove. `build/` and `tool/` are the host script's, and no container
//! that meets a guest's data can write to them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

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

/// Below this much free space running guests are stopped, so that they never take the machine's
/// last.
const RUNNING_FLOOR: u64 = 5 << 30;

/// What a guest may still write between two looks at the ceiling, which are a second apart.
const HEADROOM: u64 = 2 << 30;

/// More files than this are not counted, and what cannot be counted is too much.
const MOST_ENTRIES: u64 = 2_000_000;

/// The file that says a directory is the sandbox's, and its first line. The host script writes it,
/// into an empty directory only.
pub const MARKER: (&str, &str) = ("capsule-sandbox.state", "capsule-sandbox state 1");

/// The directories the tool writes to.
const TOPS: [&str; 6] = [
    "images",
    "corpus",
    "runs",
    "snapshots",
    "judge-server-a",
    "judge-server-b",
];

/// The manifest in each of [`TOPS`].
const MADE: &str = ".made";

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
        let state = Self::at(root)?;
        state.check_marked()?;
        Ok(state)
    }

    /// Refuses a directory that the host script did not mark: what is in it is somebody else's.
    fn check_marked(&self) -> Result<()> {
        let marker = fs::read_to_string(self.path(MARKER.0)).unwrap_or_default();
        if marker.lines().next() == Some(MARKER.1) {
            return Ok(());
        }
        Err(Failure::new(
            Reason::StateDir,
            "this directory is not the sandbox's: name an empty one",
        ))
    }

    /// Opens the state directory at `root`, whoever's it is.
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
        self.claim_all(std::slice::from_ref(&path))?;
        Ok(path)
    }

    /// [`State::claim`] for many files at once.
    pub fn claim_all(&self, paths: &[PathBuf]) -> Result<()> {
        let mut by_top: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
        for path in paths {
            let (top, rest) = self.place(path)?;
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).doing(format!("making {}", parent.display()))?;
            }
            by_top.entry(top).or_default().push(escaped(rest));
        }
        for (top, lines) in by_top {
            self.record(top, &lines)?;
        }
        Ok(())
    }

    fn record(&self, top: &str, lines: &[String]) -> Result<()> {
        let known = self.made_in(top)?;
        let mut manifest = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path(top).join(MADE))
            .doing("opening a manifest")?;
        for line in lines.iter().filter(|line| !known.contains(*line)) {
            writeln!(manifest, "{line}").doing("writing a manifest")?;
        }
        Ok(())
    }

    /// Records that the tool makes the directory `path` and all there will ever be in it. Only for
    /// one that the tool empties and fills again by itself.
    pub fn claim_tree(&self, path: &Path) -> Result<()> {
        let (top, rest) = self.place(path)?;
        self.record(top, &[format!("{}/", escaped(rest))])
    }

    /// Which of [`TOPS`] a path is in, and its path from there.
    fn place<'a>(&self, path: &'a Path) -> Result<(&'static str, &'a Path)> {
        let refused = || {
            Failure::new(
                Reason::Internal,
                format!("{} is no place the tool writes to", path.display()),
            )
        };
        let relative = path.strip_prefix(&self.root).map_err(|_| refused())?;
        let top = TOPS
            .into_iter()
            .find(|top| relative.starts_with(top))
            .ok_or_else(refused)?;
        let rest = relative.strip_prefix(top).map_err(|_| refused())?;
        if rest.as_os_str().is_empty() || !plain(rest) {
            return Err(refused());
        }
        Ok((top, rest))
    }

    fn made_in(&self, top: &str) -> Result<BTreeSet<String>> {
        let doing = "reading a manifest";
        let path = self.path(top).join(MADE);
        let Some(there) = still_there(fs::symlink_metadata(&path)).doing(doing)? else {
            return Ok(BTreeSet::new());
        };
        // Opening a pipe would wait for whoever writes to it.
        if !there.is_file() {
            return Err(Failure::new(
                Reason::StateDir,
                format!("{top}/{MADE} is no file"),
            ));
        }
        BufReader::new(File::open(path).doing(doing)?)
            .lines()
            .collect::<std::io::Result<_>>()
            .doing(doing)
    }

    /// Whether everything in one of the top directories was made by the tool.
    pub fn is_only_ours(&self, top: &str) -> Result<bool> {
        let made = self.made_in(top)?;
        let dir = self.path(top);
        Ok(crate::oracle::disks::files_under(&dir)?.iter().all(|file| {
            file.strip_prefix(&dir)
                .is_ok_and(|rest| rest == Path::new(MADE) || made.contains(&escaped(rest)))
        }))
    }

    /// Removes what the manifests name, one file at a time, then the directories that leaves
    /// empty. Anything else in the directory stays (rule B4).
    pub fn clean(&self) -> Result<Vec<String>> {
        let mut removed = Vec::new();
        for top in TOPS {
            let Ok(home) = fs::canonicalize(self.path(top)) else {
                continue;
            };
            let mut parents = BTreeSet::new();
            for line in self.made_in(top)? {
                let relative = unescaped(&line);
                // A line that climbs out, or a directory on the way that is a link by now, leads
                // to what the tool did not make.
                let path = home.join(&relative);
                let within = path
                    .parent()
                    .and_then(|parent| fs::canonicalize(parent).ok())
                    .is_some_and(|parent| parent.starts_with(&home) && path.starts_with(&parent));
                if !plain(&relative) || !within {
                    continue;
                }
                if let Ok(there) = fs::symlink_metadata(&path) {
                    if line.ends_with('/') && there.is_dir() {
                        fs::remove_dir_all(&path)
                    } else {
                        fs::remove_file(&path)
                    }
                    .doing(format!("removing {}", path.display()))?;
                    removed.push(format!("{top}/{line}"));
                }
                parents.extend(
                    relative
                        .ancestors()
                        .skip(1)
                        .filter(|parent| !parent.as_os_str().is_empty())
                        .map(|parent| home.join(parent)),
                );
            }
            // Children sort after their parents, so the reverse order empties from the leaves.
            for parent in parents.iter().rev() {
                // Fails where something else is inside, which then stays.
                let _ = fs::remove_dir(parent);
            }
            let _ = fs::remove_file(home.join(MADE));
        }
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
        judge_space(self.free()?, self.used()?, STARTING)
    }

    /// Whether running guests are about to pass `ceiling`, or have taken the disk below its floor.
    pub fn about_full(&self, ceiling: u64) -> Result<Option<Failure>> {
        self.about_full_with(self.free()?, ceiling)
    }

    /// [`Self::about_full`] with `free` bytes left, so that a test does not depend on the machine's
    /// disk.
    pub(crate) fn about_full_with(&self, free: u64, ceiling: u64) -> Result<Option<Failure>> {
        let within = Bounds {
            floor: RUNNING_FLOOR,
            ceiling: ceiling.saturating_sub(HEADROOM),
        };
        Ok(judge_space(free, self.used()?, within).err())
    }

    /// The blocks of every file in the directories the tool writes to. Copies that share blocks
    /// count twice, so this never says less than the truth. It asks no manifest: a file that none
    /// names takes as much. What cannot be looked at is an error, and never nothing.
    pub fn used(&self) -> Result<u64> {
        let doing = "measuring the state directory";
        let (mut used, mut entries) = (0u64, 0u64);
        let mut open: Vec<PathBuf> = TOPS.iter().map(|top| self.path(top)).collect();
        while let Some(dir) = open.pop() {
            // A run that goes on makes files and removes them meanwhile.
            let Some(listed) = still_there(fs::read_dir(&dir)).doing(doing)? else {
                continue;
            };
            for entry in listed {
                let path = entry.doing(doing)?.path();
                let Some(meta) = still_there(fs::symlink_metadata(&path)).doing(doing)? else {
                    continue;
                };
                used = used.saturating_add(meta.blocks().saturating_mul(512));
                entries += 1;
                if entries > MOST_ENTRIES {
                    return Err(Failure::new(
                        Reason::NoSpace,
                        "the state directory has too many files to measure",
                    ));
                }
                if meta.is_dir() {
                    open.push(path);
                }
            }
        }
        Ok(used)
    }

    /// The file that names the last run.
    pub fn current(&self) -> PathBuf {
        self.path("runs/current")
    }

    /// The run in progress, or the last one.
    pub fn current_run(&self) -> Result<PathBuf> {
        let id = fs::read_to_string(self.current())
            .map_err(|_| Failure::new(Reason::NotUp, "no run yet: `up` starts one"))?;
        Ok(self.path("runs").join(id.trim()))
    }
}

/// None for what is gone by now.
fn still_there<T>(found: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match found {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        other => other.map(Some),
    }
}

/// Whether a path has no part that leads elsewhere.
fn plain(relative: &Path) -> bool {
    relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
}

/// A path as one line of text, whatever bytes are in it.
fn escaped(path: &Path) -> String {
    use std::fmt::Write as _;
    let mut line = String::new();
    for byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_graphic() && *byte != b'%' {
            line.push(char::from(*byte));
        } else {
            let _ = write!(line, "%{byte:02x}");
        }
    }
    line
}

/// The path [`escaped`] wrote.
fn unescaped(line: &str) -> PathBuf {
    let mut bytes = Vec::new();
    let mut rest = line.as_bytes();
    while let Some((first, after)) = rest.split_first() {
        rest = after;
        let hex = (*first == b'%').then(|| after.get(..2)).flatten();
        match hex.and_then(|pair| hex::decode(pair).ok()) {
            Some(byte) => {
                bytes.extend(byte);
                rest = &after[2..];
            }
            None => bytes.push(*first),
        }
    }
    PathBuf::from(std::ffi::OsString::from_vec(bytes))
}

/// What has to be free, and what the sandbox's files may take.
#[derive(Debug, Clone, Copy)]
struct Bounds {
    floor: u64,
    ceiling: u64,
}

/// What `up` and `snapshot` ask for.
const STARTING: Bounds = Bounds {
    floor: FREE_FLOOR,
    ceiling: DISK_CEILING,
};

fn judge_space(free: u64, used: u64, within: Bounds) -> Result<()> {
    let Bounds { floor, ceiling } = within;
    let refuse = |what: &str, bytes: u64, limit: &str, bound: u64| {
        let text = format!("{} GiB {what}; the {limit} is {}", bytes >> 30, bound >> 30);
        Err(Failure::new(Reason::NoSpace, text))
    };
    if free < floor {
        return refuse("are free under the state directory", free, "floor", floor);
    }
    if used > ceiling {
        return refuse("are used by the sandbox's files", used, "ceiling", ceiling);
    }
    Ok(())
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

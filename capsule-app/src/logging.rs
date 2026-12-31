//! The log of a run: where every client written in Rust writes what it did.
//!
//! [`start`] opens one file for the run and makes it the process's log. The file is JSON lines,
//! named by the client, the start time and the id of the run, under [`root`]. No other run writes
//! to it, and it is deleted when it is older than [`KEPT_FOR`]. The rules are in
//! [Client logs](https://docs/design/apps/shared/client-logs/).
//!
//! The file holds [`INFO`](LevelFilter::INFO) and above of everything, and what `RUST_LOG` asks
//! for besides. The terminal gets none of it, unless [`Options::shown`] says so.
//!
//! A log is never the reason that something else fails. When its file cannot be opened or written,
//! the client is told once, as a [`Trouble`], and the run goes on.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use capsule_core::client_build::{BUILD_COMMIT, BUILD_DIRTY_SUFFIX};
use directories::{ProjectDirs, UserDirs};
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use tracing::level_filters::LevelFilter;
use tracing::{Level, Subscriber};
use tracing_subscriber::filter::{EnvFilter, FilterExt as _, filter_fn};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::prelude::*;
use uuid::Uuid;

/// How long the log of a run is kept: 365 days.
pub const KEPT_FOR: SignedDuration = SignedDuration::from_hours(365 * 24);

/// How the start time is written in a file name: UTC, and in the order of time when sorted.
const START: &str = "%Y%m%dT%H%M%SZ";

const EXTENSION: &str = ".jsonl";

/// The most that is logged of a dependency that could write a secret or a message as it is on the
/// wire, by its target, whatever `RUST_LOG` asks for. A crate that is given a secret has a line
/// here, unless its events were read and hold none.
const CAPPED: &[(&str, LevelFilter)] = &[
    ("h2", LevelFilter::DEBUG),
    ("h3", LevelFilter::DEBUG),
    ("hyper", LevelFilter::DEBUG),
    ("hyper_util", LevelFilter::DEBUG),
    ("quinn", LevelFilter::DEBUG),
    ("quinn_proto", LevelFilter::DEBUG),
    ("reqwest", LevelFilter::DEBUG),
    ("rustls", LevelFilter::DEBUG),
];

/// A program that keeps a log, each in a folder of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    /// `capsule` with a command.
    Cli,
    /// `capsule` with its screens.
    Tui,
    /// The Linux app.
    Desktop,
}

impl Client {
    const ALL: [Self; 3] = [Self::Cli, Self::Tui, Self::Desktop];

    /// The name of its folder, which each of its files starts with.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Tui => "tui",
            Self::Desktop => "desktop",
        }
    }
}

/// What [`start`] is told of the run.
#[derive(Debug, Clone, Copy)]
pub struct Options<'a> {
    /// Which client runs.
    pub client: Client,
    /// The version of its crate.
    pub version: &'a str,
    /// The command without its arguments, which can hold a link with its secret.
    pub command: &'a str,
    /// When the log goes to stderr as well.
    pub shown: Shown,
}

/// When the log of a run is shown on stderr, beside its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    /// Never: the client draws on the terminal.
    Never,
    /// When `RUST_LOG` is set, which chooses what.
    WhenAsked,
    /// Always: what `RUST_LOG` asks for, or else INFO.
    Always,
}

impl Shown {
    /// The filter of what is shown when `RUST_LOG` is `asked`.
    fn filter(self, asked: Option<&str>) -> Option<&str> {
        match self {
            Self::Never => None,
            Self::WhenAsked => asked,
            Self::Always => asked.or(Some("info")),
        }
    }
}

/// Why a run has no whole log.
#[derive(Debug, thiserror::Error)]
pub enum Trouble {
    /// The file could not be opened, so nothing is written.
    #[error("{}: {error}", path.display())]
    NotOpened {
        /// Where it would be.
        path: PathBuf,
        /// What the system says.
        error: io::Error,
    },
    /// The system names no folder for it.
    #[error("no home folder is known")]
    NoFolder,
    /// A line could not be written. Later ones are still tried.
    #[error("{}: {error}", path.display())]
    CutShort {
        /// The file.
        path: PathBuf,
        /// What the system says.
        error: io::Error,
    },
    /// `RUST_LOG` does not read, and counts as not set.
    #[error("RUST_LOG: {0}")]
    Filter(String),
}

/// What a client does with a [`Trouble`]. It is called while an event is logged, so it logs none.
pub type OnTrouble = Box<dyn Fn(&Trouble) + Send + Sync>;

/// The log of this run, once it is started.
#[derive(Debug)]
pub struct RunLog {
    path: Option<PathBuf>,
    started: Instant,
}

impl RunLog {
    /// The file, or `None` when it could not be opened.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Write how the run ended, with the exit status of the process.
    pub fn end(&self, exit_status: u8) {
        let elapsed_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        tracing::info!(exit_status, elapsed_ms, "the run ended");
    }
}

/// The folder that holds a folder for each [`Client`]: `~/.local/state/capsule/logs` on Linux,
/// `~/Library/Logs/Capsule` on macOS. `None` when the system knows no home folder.
#[must_use]
pub fn root() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        return UserDirs::new().map(|dirs| dirs.home_dir().join("Library/Logs/Capsule"));
    }
    let dirs = ProjectDirs::from("com", "Capsule", "Capsule")?;
    Some(
        dirs.state_dir()
            .unwrap_or_else(|| dirs.data_local_dir())
            .join("logs"),
    )
}

/// Open the log of this run, make it the log of the process, and delete the files that are older
/// than [`KEPT_FOR`]. A panic is logged from here on, too.
///
/// It never fails: what goes wrong is given to `on_trouble`, once for each kind.
pub fn start(options: Options<'_>, on_trouble: OnTrouble) -> RunLog {
    let started = Instant::now();
    let now = Timestamp::now();
    let asked = match asked(std::env::var(EnvFilter::DEFAULT_ENV).ok().as_deref()) {
        Ok(asked) => asked,
        Err(trouble) => {
            on_trouble(&trouble);
            None
        }
    };
    let root = root();
    let run = Uuid::now_v7();
    let (path, writer) = match open(root.as_deref(), options.client, now, run) {
        Ok((path, file)) => (
            Some(path.clone()),
            Some(LogFile::new(path, file, on_trouble)),
        ),
        Err(trouble) => {
            on_trouble(&trouble);
            (None, None)
        }
    };
    // A second log in one process is a test's. The first one stays.
    let _ = tracing::subscriber::set_global_default(subscriber(
        writer,
        asked.as_deref(),
        options.shown,
    ));
    log_panics();
    tracing::info!(
        client = options.client.name(),
        version = options.version,
        commit = %format_args!("{BUILD_COMMIT}{BUILD_DIRTY_SUFFIX}"),
        command = options.command,
        %run,
        pid = std::process::id(),
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        "the run started"
    );
    if let Some(root) = root {
        prune(&root, now);
    }
    RunLog { path, started }
}

/// The filter `RUST_LOG` asks for. One that is empty asks for nothing.
fn asked(value: Option<&str>) -> Result<Option<String>, Trouble> {
    let Some(value) = value.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    match EnvFilter::try_new(value) {
        Ok(_) => Ok(Some(value.to_owned())),
        Err(error) => Err(Trouble::Filter(error.to_string())),
    }
}

/// The log of the process: `file` with INFO of everything and what `asked` adds, and stderr with
/// what is to be `shown`.
fn subscriber(
    file: Option<LogFile>,
    asked: Option<&str>,
    shown: Shown,
) -> impl Subscriber + Send + Sync {
    let filter = |asked: &str| EnvFilter::new(asked);
    let capped = || filter_fn(|event| is_within_cap(event.target(), *event.level()));
    let written = file.map(|file| {
        let floor = asked.map_or_else(|| filter("info"), filter);
        tracing_subscriber::fmt::layer()
            .json()
            .with_current_span(false)
            .with_writer(file)
            .with_filter(LevelFilter::INFO.or(floor).and(capped()))
    });
    let shown = shown.filter(asked).map(|asked| {
        tracing_subscriber::fmt::layer()
            .compact()
            .with_writer(io::stderr)
            .with_filter(filter(asked).and(capped()))
    });
    tracing_subscriber::registry().with(written).with(shown)
}

/// Whether an event of `target` at `level` is within what [`CAPPED`] allows.
fn is_within_cap(target: &str, level: Level) -> bool {
    let krate = target.split("::").next().unwrap_or(target);
    CAPPED
        .iter()
        .find(|(capped, _)| *capped == krate)
        .is_none_or(|(_, most)| level <= *most)
}

/// Log a panic before whatever else is done about it.
fn log_panics() {
    let next = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        let message = panic.payload_as_str().unwrap_or("no message");
        let at = panic.location().map(ToString::to_string);
        tracing::error!(at, message, "a thread panicked");
        next(panic);
    }));
}

/// The name of the file of the run `run` of `client` that started at `start`.
fn file_name(client: Client, start: Timestamp, run: Uuid) -> String {
    format!(
        "{}-{}-{run}{EXTENSION}",
        client.name(),
        start.strftime(START)
    )
}

/// When the run of the file `name` started, or `None` for a file that is none of `client`'s.
fn started_at(client: Client, name: &str) -> Option<Timestamp> {
    let rest = name.strip_prefix(client.name())?.strip_prefix('-')?;
    let (start, run) = rest.strip_suffix(EXTENSION)?.split_once('-')?;
    let start = DateTime::strptime(START, start).ok()?;
    let start = TimeZone::UTC.to_timestamp(start).ok()?;
    let run = Uuid::try_parse(run).ok()?;
    // Only the very name that `file_name` gives.
    (file_name(client, start, run) == name).then_some(start)
}

/// Make the file of a run, which is there for no other. Only the owner can read it, and list the
/// folders that are made for it.
fn open(
    root: Option<&Path>,
    client: Client,
    start: Timestamp,
    run: Uuid,
) -> Result<(PathBuf, File), Trouble> {
    let folder = root.ok_or(Trouble::NoFolder)?.join(client.name());
    let path = folder.join(file_name(client, start, run));
    let opened = private_folder(&folder).and_then(|()| {
        let mut options = OpenOptions::new();
        options.append(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(&path)
    });
    match opened {
        Ok(file) => Ok((path, file)),
        Err(error) => Err(Trouble::NotOpened { path, error }),
    }
}

fn private_folder(folder: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(folder)?;
    // One that was there already may be open to others.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if fs::metadata(folder)?.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(folder, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// Delete the logs under `root` of runs that started, and were last written to, more than
/// [`KEPT_FOR`] before `now`. Whatever has another name than ours stays, and so does a link.
fn prune(root: &Path, now: Timestamp) {
    let oldest = now - KEPT_FOR;
    let (mut deleted, mut failed) = (0_u32, 0_u32);
    for client in Client::ALL {
        let Ok(entries) = fs::read_dir(root.join(client.name())) else {
            continue;
        };
        for entry in entries.flatten() {
            let old = entry
                .file_name()
                .to_str()
                .and_then(|name| started_at(client, name))
                .is_some_and(|start| start < oldest);
            if !old || !written_before(&entry, oldest) {
                continue;
            }
            match fs::remove_file(entry.path()) {
                Ok(()) => deleted += 1,
                // Another run that starts now deletes the same ones.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    failed += 1;
                    tracing::debug!(path = %entry.path().display(), %error, "an old log stays");
                }
            }
        }
    }
    if deleted + failed > 0 {
        tracing::info!(deleted, failed, "logs older than 365 days are deleted");
    }
}

/// Whether `entry` is a file, and no link to one, that was last written to before `oldest`.
fn written_before(entry: &fs::DirEntry, oldest: Timestamp) -> bool {
    // Of the entry itself: a link is not followed.
    let Ok(found) = entry.metadata() else {
        return false;
    };
    found.is_file()
        && found
            .modified()
            .ok()
            .and_then(|at| Timestamp::try_from(at).ok())
            .is_some_and(|at| at < oldest)
}

/// The file of a run, to which each event goes in one write. So a process that is killed loses
/// none that it logged.
#[derive(Clone)]
struct LogFile(Arc<Shared>);

struct Shared {
    path: PathBuf,
    lines: Mutex<Lines<File>>,
    on_trouble: OnTrouble,
}

impl LogFile {
    fn new(path: PathBuf, file: File, on_trouble: OnTrouble) -> Self {
        Self(Arc::new(Shared {
            path,
            lines: Mutex::new(Lines::new(file)),
            on_trouble,
        }))
    }
}

impl Write for LogFile {
    /// Write one event. It never fails: an event that could not be written is lost, and the first
    /// one is told of.
    fn write(&mut self, event: &[u8]) -> io::Result<usize> {
        let first = self
            .0
            .lines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write(event);
        if let Some(error) = first {
            (self.0.on_trouble)(&Trouble::CutShort {
                path: self.0.path.clone(),
                error,
            });
        }
        Ok(event.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for LogFile {
    type Writer = Self;

    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

/// Lines written to `out`, of which some may fail.
struct Lines<W> {
    out: W,
    /// Whether the last line was cut, so the next one starts on a line of its own.
    torn: bool,
    /// Whether a failure was returned already.
    told: bool,
}

impl<W: Write> Lines<W> {
    const fn new(out: W) -> Self {
        Self {
            out,
            torn: false,
            told: false,
        }
    }

    /// Write `line`, and return what went wrong the first time that something does.
    fn write(&mut self, line: &[u8]) -> Option<io::Error> {
        let error = self.try_write(line).err()?;
        (!std::mem::replace(&mut self.told, true)).then_some(error)
    }

    fn try_write(&mut self, line: &[u8]) -> io::Result<()> {
        if self.torn {
            self.out.write_all(b"\n")?;
            self.torn = false;
        }
        let mut left = line;
        while !left.is_empty() {
            match self.out.write(left) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => {
                    left = &left[written..];
                    self.torn = !left.is_empty();
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

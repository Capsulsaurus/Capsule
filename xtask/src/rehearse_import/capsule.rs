//! Runs the real `capsule` binary, one process a step, and measures or kills it.

use std::collections::BTreeSet;
use std::io::{BufRead as _, BufReader, Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{fmt, fs, thread};

use eyre::{Context, ContextCompat as _, Result, bail};
use serde_json::Value;

/// The exit code of a command that did its work and left something out, which it names.
pub(super) const PARTIAL: i32 = 8;

const PASSPHRASE: &str = "a rehearsal holds no real photo";

/// How often the memory of a running process is looked at. The kernel keeps the peak itself, so
/// only what a process takes in its last moments is missed.
const MEMORY_EVERY: Duration = Duration::from_millis(25);

/// The binary, and the home directory it is kept in.
pub(super) struct Capsule {
    binary: PathBuf,
    home: PathBuf,
}

/// What one finished process said and cost.
pub(super) struct Finished {
    /// The JSON document it printed.
    pub document: Value,
    pub took: Duration,
    /// The most memory it held, in bytes. `None` where the system does not tell.
    pub peak: Option<u64>,
}

/// Where in an import to kill it: just after a line of its log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct KillPoint {
    pub name: &'static str,
    /// What the line has. A release build logs nothing below `debug`.
    pub line: &'static str,
    /// Whether the line comes for each file, or seldom.
    pub each_file: bool,
}

/// The points an import is killed at, in the order a file reaches them but for the commit. That one
/// comes while the library is empty, because later the first batch is one of duplicates.
pub(super) const KILL_POINTS: &[KillPoint] = &[
    KillPoint {
        name: "the run's record was begun",
        line: "import record: run started",
        each_file: false,
    },
    KillPoint {
        name: "a batch of the index was committed",
        line: "catalog: batch committed",
        each_file: false,
    },
    KillPoint {
        name: "a source was read",
        line: "import: source read",
        each_file: true,
    },
    KillPoint {
        name: "the metadata of a file was resolved",
        line: "import: sidecar metadata resolved",
        each_file: true,
    },
    KillPoint {
        name: "an original was encrypted",
        line: "import: original encrypted",
        each_file: true,
    },
    KillPoint {
        name: "the files of an asset were in place, and the index did not have it",
        line: "derivatives: persisted with their signed manifest bundle",
        each_file: true,
    },
    KillPoint {
        name: "the index had an asset, and its batch was not committed",
        line: "index: asset row, tags and original representation written",
        each_file: true,
    },
    KillPoint {
        name: "a stack was written",
        line: "import: stack rows written",
        each_file: false,
    },
];

/// One more for an import that moves its files: right before the renames of a file, so that the kill
/// falls among them.
pub(super) const RELOCATING: KillPoint = KillPoint {
    name: "an original was about to be moved",
    line: "import: relocating an original",
    each_file: true,
};

/// Between the rename of an original into the library and that of its chain. The next open has to put
/// the file back, so each kill here is at one chosen file.
pub(super) const MOVED: KillPoint = KillPoint {
    name: "an original was in the library, and its chain was not",
    line: "import: the original is in the library, and its chain is not",
    each_file: true,
};

impl fmt::Display for KillPoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name)
    }
}

impl Capsule {
    /// `home` is made, and holds what the binary keeps outside a library.
    pub(super) fn new(binary: PathBuf, home: PathBuf) -> Result<Self> {
        if !binary.is_file() {
            bail!("{} is not there; build capsule-cli first", binary.display());
        }
        fs::create_dir_all(&home).with_context(|| format!("creating {}", home.display()))?;
        Ok(Self { binary, home })
    }

    fn command(&self, args: &[String], log: &str) -> Command {
        let mut command = Command::new(&self.binary);
        command
            .args(args)
            .env("NO_COLOR", "1")
            .env("RUST_LOG", log)
            .env("LC_ALL", "C.UTF-8")
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("XDG_DATA_HOME", self.home.join("data"))
            .env("XDG_CACHE_HOME", self.home.join("cache"))
            .env("XDG_STATE_HOME", self.home.join("state"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn start(&self, args: &[String], log: &str) -> Result<Child> {
        let mut child = self
            .command(args, log)
            .spawn()
            .with_context(|| format!("starting {}", self.binary.display()))?;
        let mut stdin = child.stdin.take().context("the child has a stdin")?;
        // A command that asks for no passphrase may have ended already.
        let _ = stdin.write_all(format!("{PASSPHRASE}\n").as_bytes());
        Ok(child)
    }

    /// Run `args` with `--json` to its end. A run that fails is an error.
    pub(super) fn run(&self, args: &[String]) -> Result<Finished> {
        self.run_ending(args, 0)
    }

    /// [`Self::run`], for a command that has to end with the exit code `code`.
    pub(super) fn run_ending(&self, args: &[String], code: i32) -> Result<Finished> {
        let args = [args, &["--json".into()]].concat();
        let began = Instant::now();
        let child = self.start(&args, "warn")?;
        let pid = child.id();
        let ended = AtomicBool::new(false);
        let (output, peak) = thread::scope(|scope| {
            let watch = scope.spawn(|| {
                let mut peak = None;
                while !ended.load(Ordering::Relaxed) {
                    peak = peak_memory(pid).max(peak);
                    thread::sleep(MEMORY_EVERY);
                }
                peak
            });
            let output = child.wait_with_output();
            ended.store(true, Ordering::Relaxed);
            (output, watch.join().expect("the watch does not panic"))
        });
        let took = began.elapsed();
        let output = output.context("waiting for capsule")?;
        let shown = args.join(" ");
        if output.status.code() != Some(code) {
            bail!(
                "`capsule {shown}` ended with {} and not with {code}:\n{}",
                output.status,
                tail(&String::from_utf8_lossy(&output.stderr))
            );
        }
        tracing::debug!(command = %shown, ?took, peak, "capsule ran");
        Ok(Finished {
            document: serde_json::from_slice(&output.stdout)
                .with_context(|| format!("reading what `capsule {shown}` printed"))?,
            took,
            peak,
        })
    }

    /// Run the import `args` and kill it when it logs `point` for the `nth` time, counting only the
    /// lines about the source file `of`, if one is given. `stages` is a file for its `--stage-log`,
    /// which is removed after and has to be there.
    ///
    /// Returns the assets it had said were done by then: what may not be lost any more. A run that
    /// ends before it comes to the point is an error, because nothing was tested.
    pub(super) fn kill_at(
        &self,
        args: &[String],
        stages: &Path,
        point: &KillPoint,
        nth: usize,
        of: Option<&Path>,
    ) -> Result<BTreeSet<String>> {
        // The log puts a comma after the path, which may begin that of a file beside it.
        let of = of.map(|path| format!("{}, ", path.display()));
        let is_it = |line: &str| {
            line.contains(point.line) && of.as_ref().is_none_or(|path| line.contains(path))
        };
        let more = ["--stage-log".into(), arg(stages), "--json".into()];
        let mut child = self.start(&[args, &more].concat(), "warn,capsule_library=debug")?;
        let mut stdout = child.stdout.take().context("the child has a stdout")?;
        let stderr = child.stderr.take().context("the child has a stderr")?;
        // The report of a run that was not killed in time must not block it.
        let drain = thread::spawn(move || stdout.read_to_end(&mut Vec::new()));

        let (mut met, mut last) = (0, String::new());
        for line in BufReader::new(stderr).split(b'\n') {
            let line = line.context("reading the log of the import")?;
            let line = String::from_utf8_lossy(&line);
            if met < nth && is_it(&line) {
                met += 1;
                if met == nth {
                    child.kill().context("killing the import")?;
                }
            }
            last = line.into_owned();
        }
        let status = child.wait().context("waiting for the killed import")?;
        let _ = drain.join();
        // A killed process has no exit code.
        if met < nth || status.code().is_some() {
            bail!(
                "the import ended by itself ({status}), so it was not killed when {point}: that \
                 came {met} of {nth} time(s), and its last line is {last}"
            );
        }
        let log = fs::read_to_string(stages).context("reading the log of the stages")?;
        fs::remove_file(stages).context("removing the log of the stages")?;
        Ok(done_assets(&log))
    }
}

/// The assets that a log of the stages says are done: signed, durable and in the index. The kill
/// may have cut its last line.
fn done_assets(log: &str) -> BTreeSet<String> {
    log.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["stage"] == "done")
        .filter_map(|event| event["asset_id"].as_str().map(str::to_owned))
        .collect()
}

/// The most memory the running process `pid` has held, from what Linux tells of it.
fn peak_memory(pid: u32) -> Option<u64> {
    parse_peak(&fs::read_to_string(format!("/proc/{pid}/status")).ok()?)
}

fn parse_peak(status: &str) -> Option<u64> {
    let line = status.lines().find_map(|l| l.strip_prefix("VmHWM:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kib * 1024)
}

/// The last lines of `text`.
fn tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(20)..].join("\n")
}

/// `path` as an argument. The rehearsal makes its own paths, below a folder it was given.
pub(super) fn arg(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests;

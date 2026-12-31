//! What a command says while it works: a live line on a terminal, a sentence now and then without one,
//! or a JSON event every second with `--progress json`. All of it is on stderr.
//!
//! The library keeps the numbers ([`capsule_library::progress`]). A thread of its own looks at them, so
//! a file that takes a minute still shows what is going on.

use std::fmt::Write as _;
use std::io::{self, IsTerminal as _};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use capsule_library::progress::{Pace, Phase, Progress, Snapshot};
use serde_json::json;
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use crate::cli::ProgressArg;
use crate::output::{live, live_done, tell};
use crate::{human_bytes, run_log};

/// How often the live line is drawn.
const FRAME: Duration = Duration::from_millis(100);

/// How often an event is printed.
const EVENT: Duration = Duration::from_secs(1);

/// How long a run without a terminal may take without a word, and how often it says something then.
const QUIET: Duration = Duration::from_secs(3);
const SENTENCE: Duration = Duration::from_secs(10);

/// The turning sign of a live line, so that it is seen to live where no number moves.
const TURNING: [char; 4] = ['|', '/', '-', '\\'];

/// How long the bar is, in characters.
const BAR: usize = 20;

/// How it is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum How {
    Live,
    Sentences,
    Events,
}

/// Shows how far a task is until it is dropped.
#[derive(Debug)]
pub(crate) struct Shown {
    how: How,
    progress: Progress,
    ending: Option<(Sender<()>, JoinHandle<()>)>,
}

impl Shown {
    /// Show what [`progress`](Self::progress) is told from here on.
    pub(crate) fn begin(asked: ProgressArg) -> Self {
        let how = match asked {
            ProgressArg::Json => How::Events,
            // The lines of the log would run through it.
            ProgressArg::Plain if io::stderr().is_terminal() && !run_log::is_shown() => How::Live,
            ProgressArg::Plain => How::Sentences,
        };
        let progress = Progress::default();
        let (end, ended) = mpsc::channel();
        let watched = progress.clone();
        let thread = std::thread::Builder::new().name("progress".to_owned());
        let thread = thread.spawn(move || {
            let mut screen = Screen::new(how, Instant::now());
            while ended.recv_timeout(FRAME) == Err(RecvTimeoutError::Timeout) {
                let Some(snapshot) = watched.snapshot() else {
                    continue;
                };
                if let Some(text) = screen.text(&snapshot, Instant::now(), width()) {
                    if how == How::Live {
                        live(text);
                    } else {
                        tell(text);
                    }
                }
            }
        });
        let ending = thread
            .inspect_err(|error| tracing::warn!(%error, "progress: it is not shown"))
            .ok()
            .map(|thread| (end, thread));
        Self {
            how,
            progress,
            ending,
        }
    }

    /// What the library is given to tell.
    pub(crate) fn progress(&self) -> &Progress {
        &self.progress
    }

    /// Whether there is a live line, which says what a line for each file would.
    pub(crate) fn is_live(&self) -> bool {
        self.how == How::Live && self.ending.is_some()
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        if let Some((end, thread)) = self.ending.take() {
            drop(end);
            // It has nothing to tell when it panicked, and the work is done all the same.
            let _ = thread.join();
        }
        live_done();
    }
}

/// How many characters a line of the terminal has.
fn width() -> usize {
    crossterm::terminal::size().map_or(80, |(columns, _)| match columns {
        // A terminal that does not know its size.
        0 => 80,
        columns => columns.into(),
    })
}

/// What was shown so far.
struct Screen {
    how: How,
    pace: Pace,
    frame: usize,
    /// The turn of the last text, and when it was.
    said: Option<(u64, Instant)>,
    begun: Instant,
}

impl Screen {
    fn new(how: How, now: Instant) -> Self {
        Self {
            how,
            pace: Pace::default(),
            frame: 0,
            said: None,
            begun: now,
        }
    }

    /// What there is to show of `snapshot` at `now` on a terminal of `width` characters, if it is time.
    fn text(&mut self, snapshot: &Snapshot, now: Instant, width: usize) -> Option<String> {
        self.pace.see(snapshot, now);
        let since = self.said.map(|(_, at)| now.duration_since(at));
        let is_due = match self.how {
            How::Live => true,
            How::Events => {
                self.said.is_none_or(|(turn, _)| turn != snapshot.turn)
                    || since.is_none_or(|since| since >= EVENT)
            }
            How::Sentences => since.map_or_else(
                || now.duration_since(self.begun) >= QUIET,
                |since| since >= SENTENCE,
            ),
        };
        if !is_due {
            return None;
        }
        self.said = Some((snapshot.turn, now));
        Some(match self.how {
            How::Live => {
                self.frame = (self.frame + 1) % TURNING.len();
                // One less, because a full line makes some terminals begin another.
                fitting(&self.line(snapshot, now), width.saturating_sub(1))
            }
            How::Sentences => self.sentence(snapshot, now),
            How::Events => self.event(snapshot, now),
        })
    }

    /// The file is last, so that a narrow window cuts it first.
    fn line(&self, snapshot: &Snapshot, now: Instant) -> String {
        let mut line = format!("{} {}", TURNING[self.frame], title(snapshot.phase));
        if let Some(share) = thousandths(snapshot) {
            let full = usize::try_from(share).unwrap_or(0) * BAR / 1000;
            let _ = write!(line, " [{:-<BAR$}] {}%", "#".repeat(full), share / 10);
        }
        for part in self.parts(snapshot, now) {
            line += " · ";
            line += &part;
        }
        if let Some(name) = snapshot
            .current
            .as_deref()
            .and_then(|path| path.file_name())
        {
            line += " · ";
            line += &name.to_string_lossy();
        }
        line
    }

    fn sentence(&self, snapshot: &Snapshot, now: Instant) -> String {
        let parts = self.parts(snapshot, now);
        let mut line = title(snapshot.phase).to_owned();
        if !parts.is_empty() {
            line += ": ";
            line += &parts.join(", ");
        }
        if let Some(path) = &snapshot.current {
            let _ = write!(line, ", at {}", path.display());
        }
        line
    }

    /// The numbers, the most important first.
    fn parts(&self, snapshot: &Snapshot, now: Instant) -> Vec<String> {
        let done = snapshot.done;
        let mut parts = Vec::new();
        match snapshot.total {
            None if done.files > 0 => parts.push(format!("{} files", done.files)),
            None => {}
            Some(total) => {
                parts.push(format!("{} of {} files", done.files, total.files));
                if total.bytes > 0 {
                    let bytes = human_bytes(done.bytes.min(total.bytes));
                    parts.push(format!("{bytes} of {}", human_bytes(total.bytes)));
                }
            }
        }
        if let Some(rate) = self.pace.bytes_per_second(snapshot, now) {
            parts.push(format!("{}/s", human_bytes(rate)));
        }
        if let Some(left) = self.pace.left(snapshot, now) {
            parts.push(format!("about {} left", roughly(left)));
        }
        parts
    }

    fn event(&self, snapshot: &Snapshot, now: Instant) -> String {
        json!({
            "event": "progress",
            "phase": snapshot.phase,
            "done": snapshot.done,
            "total": snapshot.total,
            "current": snapshot.current.as_ref().map(|path| path.to_string_lossy()),
            "bytes_per_second": self.pace.bytes_per_second(snapshot, now),
            "seconds_left": self.pace.left(snapshot, now).map(|left| left.as_secs()),
        })
        .to_string()
    }
}

fn title(phase: Phase) -> &'static str {
    match phase {
        Phase::Listing => "Listing files",
        Phase::Pairing => "Looking for Live Photos",
        Phase::Checking => "Checking files",
        Phase::Dating => "Reading dates",
        Phase::Preparing => "Comparing files",
        Phase::Importing => "Importing",
        Phase::Records => "Checking records",
        Phase::Originals => "Checking originals",
        Phase::Indexing => "Writing the index",
        Phase::Previewing => "Making previews",
        Phase::Exporting => "Exporting",
    }
}

/// How much is done, by bytes where the total has them. Never all of it before it is.
fn thousandths(snapshot: &Snapshot) -> Option<u64> {
    let total = snapshot.total?;
    let (done, total) = if total.bytes > 0 {
        (snapshot.done.bytes, total.bytes)
    } else {
        (snapshot.done.files, total.files)
    };
    let share = u128::from(done.min(total)) * 1000 / u128::from(total.max(1));
    u64::try_from(share).ok()
}

/// `left` in the one unit that says it.
fn roughly(left: Duration) -> String {
    let seconds = left.as_secs();
    match seconds {
        0..60 => format!("{} s", seconds.max(1)),
        60..5400 => format!("{} min", seconds.div_ceil(60)),
        _ => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
    }
}

/// `line` as far as it fits `width`, without what would move the cursor: a file name may hold it.
fn fitting(line: &str, width: usize) -> String {
    let line: String = line.chars().filter(|c| !c.is_control()).collect();
    if line.width() <= width {
        return line;
    }
    let mut taken = 0;
    let fits = line.chars().take_while(|c| {
        taken += c.width().unwrap_or(0);
        // Room for the sign that it goes on.
        taken < width
    });
    let mut cut: String = fits.collect();
    if width > 0 {
        cut.push('…');
    }
    cut
}

#[cfg(test)]
mod tests;

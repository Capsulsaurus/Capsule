//! What a command prints, and the one rule for what its report means for the exit status.
//!
//! A command writes to no stream itself. It hands its text to one of these, which know the stream:
//!
//! - [`say`] and [`say_block`]: what it found or did, for a person, on stdout;
//! - [`tell`]: progress, a warning or a failure, on stderr, with `--json` too;
//! - [`live`]: the one line at the bottom of a terminal that is drawn again and again;
//! - [`finish`] and [`print_json`]: its report, as the `--json` document or in sentences.
//!
//! None of it is the log ([`capsule_app::logging`]), and no line of the log is output.
//!
//! Every document is one JSON object on stdout whose `schema` member is [`SCHEMA`]. A consumer
//! ignores members it does not know, so adding one keeps the number. Removing or renaming a
//! member, or changing what one means, raises it for every command at once: one number is one
//! thing for a script to check.

use std::fmt::Display;
use std::io::{self, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use eyre::{Result, WrapErr as _};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::failure::Failure;

/// The version of every document `capsule --json` prints, the failure line included.
pub(crate) const SCHEMA: u32 = 1;

/// The member that carries [`SCHEMA`].
const SCHEMA_MEMBER: &str = "schema";

/// `value` as the object a command prints, with its `schema` member.
///
/// # Errors
///
/// When `value` does not serialize, or not to an object: an array or a bare value could never
/// gain a member later.
fn document(value: &impl Serialize) -> Result<Value> {
    let Value::Object(mut members) = serde_json::to_value(value)? else {
        return Err(eyre::eyre!("a --json document must be an object"));
    };
    debug_assert!(
        !members.contains_key(SCHEMA_MEMBER),
        "a report may not name a member `{SCHEMA_MEMBER}`"
    );
    members.insert(SCHEMA_MEMBER.to_owned(), Value::from(SCHEMA));
    Ok(Value::Object(members))
}

/// What a command reports when it ran to its end, and the one rule for whether that is a success.
///
/// Every document is a `Report`, so a new one does not compile until it says what it leaves
/// undone. A run falls short when something it was asked to do was not done. Something it set
/// aside on purpose, or found for another command to settle, is reported and no failure.
pub(crate) trait Report: Serialize {
    /// Why this run is not a success, or `None` when all that was asked for is done.
    fn shortfall(&self) -> Option<Failure>;
}

/// A report that never falls short, which [`print_json`] takes. One that can is printed by
/// [`finish`] alone, so neither its document nor its sentences can end in a success it is not.
pub(crate) trait Complete: Report {}

/// Say of each type that its command does all of its work or fails as a whole, so a printed one is
/// always a success.
macro_rules! complete {
    ($($report:ty),* $(,)?) => {
        $(impl $crate::output::Report for $report {
            fn shortfall(&self) -> Option<$crate::failure::Failure> {
                None
            }
        }
        impl $crate::output::Complete for $report {})*
    };
}
pub(crate) use complete;

/// A document that has no type of its own, of a command that does all of its work or fails as a
/// whole.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub(crate) struct Done<T>(pub(crate) T);

impl<T: Serialize> Report for Done<T> {
    fn shortfall(&self) -> Option<Failure> {
        None
    }
}

impl<T: Serialize> Complete for Done<T> {}

/// The outcome of a run that ended with `report`: the one place a report decides an exit status.
///
/// # Errors
///
/// The report's own [shortfall](Report::shortfall).
pub(crate) fn outcome(report: &impl Report) -> Result<()> {
    report.shortfall().map_or(Ok(()), |failure| {
        tracing::debug!(
            kind = failure.kind.as_str(),
            "the run ended and fell short of what was asked"
        );
        Err(eyre::Report::new(failure))
    })
}

/// Print `report`, as its document with `json` and through `lines` without, and return its
/// [`outcome`].
///
/// # Errors
///
/// Those of [`print_json`], and that of the report itself.
pub(crate) fn finish<R: Report>(json: bool, report: &R, lines: impl FnOnce(&R)) -> Result<()> {
    if json {
        write_document(report)?;
    } else {
        lines(report);
    }
    outcome(report)
}

/// Print `report` as the command's one document on stdout.
///
/// # Errors
///
/// Those of [`document`], and when stdout cannot be written.
pub(crate) fn print_json(report: &impl Complete) -> Result<()> {
    write_document(report)
}

fn write_document(report: &impl Serialize) -> Result<()> {
    write_line(&serde_json::to_string_pretty(&document(report)?)?)
}

/// Print `items` as a document whose one member, `name`, holds them: what a listing found, which
/// is never half a success.
///
/// # Errors
///
/// Those of [`print_json`].
pub(crate) fn print_json_list(name: &str, items: &impl Serialize) -> Result<()> {
    let mut members = Map::new();
    members.insert(name.to_owned(), serde_json::to_value(items)?);
    print_json(&Done(members))
}

/// Print one step of a command that talks with its caller, as one line on stdout. The caller
/// reads a line, answers on stdin when the event asks for it, and reads the next.
///
/// # Errors
///
/// Those of [`document`], and when stdout cannot be written: the caller did not hear of the step.
pub(crate) fn print_event(event: &impl Serialize) -> Result<()> {
    write_line(&document(event)?.to_string())
}

/// Whether an event reached the caller. One asked for in the middle of a ceremony has no way to
/// return its error, so it is logged and the ceremony takes it as a no.
pub(crate) fn heard(printed: Result<()>) -> bool {
    printed
        .inspect_err(|error| tracing::error!("an event could not be printed: {error:#}"))
        .is_ok()
}

fn write_line(text: &str) -> Result<()> {
    above_live(|| {
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "{text}")
            .and_then(|()| stdout.flush())
            .wrap_err(NOT_WRITTEN)
    })
}

/// The live line that is on the terminal now, empty when there is none. `None` is that there will be no
/// more of them.
static LIVE: Mutex<Option<String>> = Mutex::new(Some(String::new()));

/// To the start of the line, with nothing on it.
const CLEARED: &str = "\r\x1b[2K";

/// Show `line` on stderr in place of the last live line. It is to fit the width of the terminal, which
/// stderr has to be. What the others print goes above it.
pub(crate) fn live(line: String) {
    let mut live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(last) = &mut *live {
        let _ = write!(io::stderr().lock(), "{CLEARED}{line}");
        *last = line;
    }
}

/// Take the live line away, if there is one.
pub(crate) fn live_done() {
    let mut live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(last) = live.as_mut().filter(|last| !last.is_empty()) {
        let _ = write!(io::stderr().lock(), "{CLEARED}");
        last.clear();
    }
}

/// Whether the process ends now. What is printed from then on waits for no other thread.
static OVER: AtomicBool = AtomicBool::new(false);

/// How long the end of the process waits for a thread that prints. Its reader may never read.
const HELD_UP: Duration = Duration::from_millis(300);

/// [`live_done`], for a process that ends now, whatever its other threads still show or print.
pub(crate) fn live_over() {
    OVER.store(true, Ordering::Relaxed);
    take_away(&LIVE, HELD_UP, || {
        let _ = write!(io::stderr().lock(), "{CLEARED}");
    });
}

/// Let there be no more of the line in `live`, and `clear` the last one. Not if another thread has it
/// for longer than `limit`.
fn take_away(live: &Mutex<Option<String>>, limit: Duration, clear: impl FnOnce()) {
    let begun = Instant::now();
    let mut live = loop {
        match live.try_lock() {
            Ok(live) => break live,
            Err(TryLockError::Poisoned(live)) => break live.into_inner(),
            Err(TryLockError::WouldBlock) if begun.elapsed() >= limit => {
                tracing::debug!("the live line stays: a thread is held up printing");
                return;
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    if live.take().is_some_and(|last| !last.is_empty()) {
        clear();
    }
}

/// Run `print`, which prints whole lines, with the live line out of its way. Also for stdout, which is
/// mostly the same terminal.
fn above_live<T>(print: impl FnOnce() -> T) -> T {
    if OVER.load(Ordering::Relaxed) {
        return print();
    }
    let live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(line) = live.as_deref().filter(|line| !line.is_empty()) else {
        return print();
    };
    let _ = write!(io::stderr().lock(), "{CLEARED}");
    let printed = print();
    let _ = io::stdout().lock().flush();
    let _ = write!(io::stderr().lock(), "{line}");
    printed
}

const NOT_WRITTEN: &str = "The result could not be written to stdout";

/// The first line for a person that stdout did not take.
static UNSAID: OnceLock<io::Error> = OnceLock::new();

/// Print a line of the result on stdout.
///
/// A line that cannot be printed never stops the work. [`said`] fails the command at its end.
pub(crate) fn say(line: impl Display) {
    above_live(|| keep_error(writeln!(io::stdout().lock(), "{line}")));
}

/// Print `text`, which ends its own lines, on stdout.
pub(crate) fn say_block(text: impl Display) {
    above_live(|| keep_error(write!(io::stdout().lock(), "{text}")));
}

/// Print a line of progress, a warning or a failure on stderr. There is nowhere to say that it
/// could not be printed.
pub(crate) fn tell(line: impl Display) {
    above_live(|| {
        let _ = writeln!(io::stderr().lock(), "{line}");
    });
}

/// [`tell`] for a task that has to go on, as one that hears Ctrl-C: the line may have to wait for a
/// thread that is held up printing.
pub(crate) fn tell_aside(line: impl Display) {
    let line = line.to_string();
    let telling = std::thread::Builder::new().name("tell".to_owned());
    if let Err(error) = telling.spawn(move || tell(line)) {
        tracing::warn!(%error, "a line could not be told");
    }
}

fn keep_error(printed: io::Result<()>) {
    if let Err(error) = printed {
        let _ = UNSAID.set(error);
    }
}

/// Whether what reads stdout has ended, so that nobody gets what is [said](say). It shows with the
/// first line that is not taken.
pub(crate) fn reader_is_gone() -> bool {
    let error = UNSAID.get();
    error.is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe)
}

/// Whether stdout took all that was [said](say). A reader that closed the pipe has had enough, as
/// `head` does, which is no failure.
///
/// # Errors
///
/// When it did not.
pub(crate) fn said() -> Result<()> {
    keep_error(io::stdout().lock().flush());
    match UNSAID.get() {
        Some(error) if error.kind() != io::ErrorKind::BrokenPipe => {
            Err(eyre::eyre!("{NOT_WRITTEN}: {error}"))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests;

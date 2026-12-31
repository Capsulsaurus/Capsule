//! The log of this run of `capsule` ([`capsule_app::logging`]), and what is said when there is none.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use capsule_app::logging::{self, Client, Options, RunLog, Shown, Trouble};
use colored::Colorize as _;

use crate::output::tell;

static LOG: OnceLock<RunLog> = OnceLock::new();

/// What is to be said once the TUI has closed. A line on stderr would be drawn over its frame.
static WAITING: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Whether the lines of the log go to stderr, where they would run through a live line.
static IS_SHOWN: AtomicBool = AtomicBool::new(false);

pub(crate) fn is_shown() -> bool {
    IS_SHOWN.load(Ordering::Relaxed)
}

/// Start the log of the run of `command`, which is empty for the TUI. The TUI shows no log.
pub(crate) fn start(command: &str, verbose: bool) {
    let tui = command.is_empty();
    let is_asked =
        std::env::var_os("RUST_LOG").is_some_and(|asked| !asked.is_empty() && asked != "off");
    IS_SHOWN.store(verbose || is_asked, Ordering::Relaxed);
    let options = Options {
        client: if tui { Client::Tui } else { Client::Cli },
        version: env!("CARGO_PKG_VERSION"),
        command: if tui { "tui" } else { command },
        shown: match (tui, verbose) {
            (true, _) => Shown::Never,
            (false, true) => Shown::Always,
            (false, false) => Shown::WhenAsked,
        },
    };
    let log = logging::start(
        options,
        Box::new(move |trouble| {
            let line = sentence(trouble);
            if tui {
                WAITING
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(line);
            } else {
                tell(line.yellow());
            }
        }),
    );
    let _ = LOG.set(log);
}

/// The file of the log, when there is one.
pub(crate) fn path() -> Option<&'static Path> {
    LOG.get().and_then(RunLog::path)
}

/// Log that the run ended with `exit_status`.
pub(crate) fn end(exit_status: u8) {
    if let Some(log) = LOG.get() {
        log.end(exit_status);
    }
}

/// Say what could not be said while the TUI was open.
pub(crate) fn tell_waiting() {
    let waiting = std::mem::take(&mut *WAITING.lock().unwrap_or_else(PoisonError::into_inner));
    for line in waiting {
        tell(line.yellow());
    }
}

fn sentence(trouble: &Trouble) -> String {
    match trouble {
        Trouble::NotOpened { .. } | Trouble::NoFolder => {
            format!("This run writes no log: {trouble}")
        }
        Trouble::CutShort { .. } => format!("The log of this run is incomplete: {trouble}"),
        Trouble::Filter(_) => format!("Ignored: {trouble}"),
    }
}

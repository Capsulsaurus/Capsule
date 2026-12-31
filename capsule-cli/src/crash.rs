//! What is said when `capsule` itself fails: a panic, which is a bug and never an answer to the user.
//!
//! The log has the place, the thread and a backtrace ([`capsule_app::logging`]). The terminal gets a
//! sentence and the path of that log, at the end of the run and where a failure stands: a panic that
//! is caught, as one of a decoder over a damaged photo is, must not write into the middle of the
//! progress. With `RUST_BACKTRACE` set, the report of the panic is printed when it happens too.

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, PanicHookInfo, catch_unwind};
use std::sync::{Mutex, PoisonError};

use tokio::task::JoinError;

use crate::failure::{Kind, of_kind};
use crate::{Ending, run_log};

/// The place in the source of the last panic that was not told yet.
static LAST: Mutex<Option<String>> = Mutex::new(None);

thread_local! {
    /// Whether a panic of this thread is not to be printed, whatever `RUST_BACKTRACE` says.
    static QUIET: Cell<bool> = const { Cell::new(false) };
}

/// Keep the panics of this process off the terminal, for [`guard`] and [`Ending::report`] to tell.
///
/// # Errors
///
/// When a report hook is installed already.
pub fn install() -> eyre::Result<()> {
    let (panics, reports) = color_eyre::config::HookBuilder::default().into_hooks();
    reports.install()?;
    let asked = std::env::var_os("RUST_BACKTRACE").is_some_and(|value| value != "0");
    let print = asked.then(|| panics.into_panic_hook());
    std::panic::set_hook(Box::new(move |panic: &PanicHookInfo<'_>| {
        let place = panic.location().map(ToString::to_string);
        *LAST.lock().unwrap_or_else(PoisonError::into_inner) = place;
        if let Some(print) = print.as_ref().filter(|_| !QUIET.get()) {
            print(panic);
        }
    }));
    Ok(())
}

/// Run `hook`, the hook of a panic, without anything printed: the TUI has the screen.
pub(crate) fn quietly(hook: impl FnOnce()) {
    QUIET.set(true);
    hook();
    QUIET.set(false);
}

/// The ending of `run`, also when it panics.
pub fn guard(run: impl FnOnce() -> Ending) -> Ending {
    // Nothing of what `run` held is used after it.
    catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|_| {
        run_log::tell_waiting();
        let place = take().unwrap_or_else(|| "an unknown place".to_owned());
        Ending {
            json: crate::cli::wants_json(std::env::args_os()),
            failure: Some(of_kind(
                Kind::Failed,
                format!("Capsule stopped because of a fault of its own, in {place}."),
            )),
        }
    })
}

/// What to say at the end of a run that did its work although something in it panicked.
pub(crate) fn notice() -> Option<String> {
    let place = take()?;
    let log = run_log::path().map(|log| format!(" The log of this run is {}", log.display()));
    Some(format!(
        "Capsule had a fault of its own in {place}, and went on.{}",
        log.unwrap_or_default()
    ))
}

/// Why a task did not finish. The error's own text quotes the panic, which can hold a caption.
pub(crate) fn of_task(error: &JoinError) -> &'static str {
    if error.is_panic() {
        "a fault of Capsule's own stopped it; the log says where"
    } else {
        "it was cancelled"
    }
}

fn take() -> Option<String> {
    LAST.lock().unwrap_or_else(PoisonError::into_inner).take()
}

#[cfg(test)]
mod tests;

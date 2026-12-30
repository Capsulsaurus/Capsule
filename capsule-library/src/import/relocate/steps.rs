//! Cutting a relocation at a chosen step: by killing the process, or with an error.

use std::cell::{Cell, RefCell};
use std::io;

/// What is about to be done. Each is reached right before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// Writing and flushing the `importing` line.
    Record,
    /// Flushing the original at its source path.
    Flush,
    /// Writing and flushing a temporary sidecar, blob or chain.
    Stage,
    /// Renaming the sidecar or the blob.
    Records,
    /// Flushing the library's folder after them.
    FlushRecords,
    /// Renaming the original into the library.
    Original,
    /// Flushing the library's folder after it.
    FlushLibrary,
    /// Flushing the source's folder after it.
    FlushSource,
    /// Renaming the chain.
    Chain,
    /// Flushing the library's folder after it.
    FlushChain,
    /// Writing the index rows.
    Index,
    /// Recording what became of the file.
    Settle,
    /// Renaming the original back.
    PutBack,
    /// Removing the library's name of an original that has its old name again, where the two are links.
    Linked,
    /// Flushing the folders after it.
    FlushBack,
    /// Removing a sidecar, a blob or a temporary file of an original that is back.
    RemoveRecords,
}

/// What happens at the step it is set for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cut {
    /// The process gets `SIGKILL`, so that nothing of it runs after.
    Kill,
    /// The step fails once.
    Fail,
    /// It fails, and every later one does too, as on a disk that broke.
    FailFromHere,
}

thread_local! {
    static CUT: Cell<Option<(usize, Cut)>> = const { Cell::new(None) };
    static REACHED: RefCell<Vec<Step>> = const { RefCell::new(Vec::new()) };
    static NO_RENAME: Cell<bool> = const { Cell::new(false) };
}

/// Run `body` with `cut` at the step number `at` of this thread. Returns what it gives and the steps
/// it reached.
pub(crate) fn cut_at<T>(at: usize, cut: Cut, body: impl FnOnce() -> T) -> (T, Vec<Step>) {
    REACHED.take();
    CUT.set(Some((at, cut)));
    let given = body();
    CUT.set(None);
    (given, REACHED.take())
}

/// Run `body` as on a file system whose rename cannot refuse to replace.
pub(crate) fn without_rename_to_free<T>(body: impl FnOnce() -> T) -> T {
    NO_RENAME.set(true);
    let given = body();
    NO_RENAME.set(false);
    given
}

pub(super) fn has_no_rename_to_free() -> bool {
    NO_RENAME.get()
}

pub(crate) fn reach(step: Step) -> io::Result<()> {
    let number = REACHED.with_borrow_mut(|reached| {
        reached.push(step);
        reached.len() - 1
    });
    match CUT.get() {
        Some((at, Cut::Kill)) if at == number => {
            println!("CUT-AT {step:?}");
            let _ = std::process::Command::new("kill")
                .args(["-KILL", &std::process::id().to_string()])
                .status();
            unreachable!("the process was killed");
        }
        Some((at, Cut::Fail)) if at == number => {
            Err(io::Error::other(format!("injected at {step:?}")))
        }
        Some((at, Cut::FailFromHere)) if at <= number => {
            Err(io::Error::other(format!("injected at {step:?}")))
        }
        _ => Ok(()),
    }
}

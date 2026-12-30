//! Cutting an import at a chosen step: by killing the process, or with an error.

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
    /// Writing that an asset is in the stack of files that came in before it.
    Join,
    /// Renaming the original back.
    PutBack,
    /// Removing the library's name of an original that has its old name again, where the two are links.
    Linked,
    /// Flushing the folders after it.
    FlushBack,
    /// Removing a sidecar, a blob or a temporary file of an original that is back.
    RemoveRecords,
    /// Writing and flushing a temporary file of an import that copies.
    Write,
    /// Renaming one into place.
    Publish,
    /// Writing the temporary file of a thumbnail, of a preview, or of a new record of them.
    Picture,
    /// Renaming it into place.
    ShowPicture,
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
    /// The disk is full from here on.
    FullFromHere,
}

/// What goes wrong without being the next thing that is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fault {
    /// The records of the imports cannot be listed.
    Listing,
    /// The rename of an original into the library is done, and reported as failed.
    RenameReports,
    /// Whether an original is in the library cannot be looked at.
    Look,
}

thread_local! {
    static FAULTS: Cell<Option<(Fault, usize)>> = const { Cell::new(None) };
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

/// Run `body` with `fault` the first `times` times it can happen.
pub(crate) fn with_fault<T>(fault: Fault, times: usize, body: impl FnOnce() -> T) -> T {
    FAULTS.set(Some((fault, times)));
    let given = body();
    FAULTS.set(None);
    given
}

pub(crate) fn fails(fault: Fault) -> io::Result<()> {
    match FAULTS.get() {
        Some((set, times)) if set == fault && times > 0 => {
            FAULTS.set(Some((set, times - 1)));
            Err(io::Error::other(format!("injected: {fault:?}")))
        }
        _ => Ok(()),
    }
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
        Some((at, Cut::FullFromHere)) if at <= number => Err(io::ErrorKind::StorageFull.into()),
        _ => Ok(()),
    }
}
